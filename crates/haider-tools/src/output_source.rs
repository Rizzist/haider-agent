//! Source accounting belongs to the selected source, never to a rendered marker.
use haider_protocol::context::{ElidedText, OutputSavings, provider_request_text_projection_bytes};
use std::ops::Range;

/// One verbatim fragment of a source line in a generated presentation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutputSourceSpan {
    pub range: Range<usize>,
    pub line: usize,
    /// Byte range in the original safe source. Repeated presentations of
    /// the same fragment retain these identities so the union counts it once.
    pub origin: Range<usize>,
}

/// Counts and provenance for a presentation. Generated labels and summaries
/// have no spans. Line numbers identify original lines, including partial ones.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OutputSource {
    /// Rows represented by generated repetition annotations. They retain no
    /// source bytes; separately selected source ranges determine retention.
    pub repetitions: Vec<OutputRepetition>,
    pub bytes: usize,
    pub lines: usize,
    pub spans: Vec<OutputSourceSpan>,
    pub exact: bool,
}

impl OutputSource {
    /// Compact original range unions; no generated presentation bytes count.
    #[must_use]
    pub fn source_ranges(&self) -> haider_protocol::context::OutputSourceRanges {
        haider_protocol::context::OutputSourceRanges {
            bytes: self.bytes,
            lines: self.lines,
            retained_bytes: merge_ranges(
                self.spans.iter().map(|span| span.origin.clone()).collect(),
            ),
            retained_lines: merge_ranges(
                self.spans
                    .iter()
                    .filter(|span| !span.origin.is_empty())
                    .map(|span| span.line..span.line + 1)
                    .collect(),
            ),
            complete: self.exact,
        }
    }

    #[must_use]
    pub fn savings(&self, scope: &str, input_bytes: usize, output_bytes: usize) -> OutputSavings {
        let mut savings =
            OutputSavings::from_provider_request_bytes(scope, input_bytes, output_bytes, 0, false);
        savings.source_ranges = Some(self.source_ranges());
        Self::refresh_savings(&mut savings);
        savings
    }

    /// Derive omission facts only from original ranges, including on replay.
    /// Legacy envelope estimates have no authority to declare an exact count.
    pub fn refresh_savings(savings: &mut OutputSavings) {
        savings.omitted_bytes = 0;
        savings.omitted_bytes_exact = false;
        savings.omitted_items_at_least = None;
        savings.omitted_item_unit = None;
        let Some(source) = &savings.source_ranges else {
            return;
        };
        let valid = |ranges: &[Range<usize>], limit: usize| {
            let mut end = 0;
            ranges.iter().all(|range| {
                let ok = range.start >= end && range.start < range.end && range.end <= limit;
                end = range.end;
                ok
            })
        };
        if !valid(&source.retained_bytes, source.bytes)
            || !valid(&source.retained_lines, source.lines)
        {
            return;
        }
        let retained_bytes: usize = source.retained_bytes.iter().map(Range::len).sum();
        let retained_lines: usize = source.retained_lines.iter().map(Range::len).sum();
        savings.omitted_bytes = source.bytes.saturating_sub(retained_bytes) as u64;
        savings.omitted_bytes_exact = source.complete;
        savings.omitted_items_at_least = Some(source.lines.saturating_sub(retained_lines) as u64);
        savings.omitted_item_unit = Some("lines".into());
    }

    /// Compose two structural selections. `selected` names ranges in this
    /// presentation, not source text to search for.
    #[must_use]
    pub fn project(&self, selected: &Self) -> Self {
        let spans = self.project_spans(&selected.spans);
        let mut repetitions: Vec<OutputRepetition> = selected
            .repetitions
            .iter()
            .map(|record| {
                let mut source_ranges = Vec::new();
                let mut source_lines = Vec::new();
                for range in &record.source_ranges {
                    let first = self
                        .spans
                        .partition_point(|span| span.range.end <= range.start);
                    for span in &self.spans[first..] {
                        if span.range.start >= range.end {
                            break;
                        }
                        let start = span.range.start.max(range.start);
                        let end = span.range.end.min(range.end);
                        if start < end {
                            source_ranges.push(
                                span.origin.start + start - span.range.start
                                    ..span.origin.start + end - span.range.start,
                            );
                            source_lines.push(span.line..span.line + 1);
                        }
                    }
                }
                OutputRepetition {
                    range: record.range.clone(),
                    source_ranges: merge_ranges(source_ranges),
                    source_lines: merge_ranges(source_lines),
                }
            })
            .collect();
        // Copying a parent presentation also carries its generated annotation
        // records. They remain generated even when the child copied their text
        // as an input slice.
        for record in &self.repetitions {
            for fragment in &selected.spans {
                let start = fragment.origin.start.max(record.range.start);
                let end = fragment.origin.end.min(record.range.end);
                if start < end {
                    repetitions.push(OutputRepetition {
                        range: fragment.range.start + start - fragment.origin.start
                            ..fragment.range.start + end - fragment.origin.start,
                        source_ranges: record.source_ranges.clone(),
                        source_lines: record.source_lines.clone(),
                    });
                }
            }
        }
        repetitions.sort_unstable_by_key(|record| record.range.start);
        Self {
            repetitions,
            bytes: self.bytes,
            lines: self.lines,
            spans,
            exact: self.exact && selected.exact,
        }
    }

    fn project_spans(&self, fragments: &[OutputSourceSpan]) -> Vec<OutputSourceSpan> {
        let mut spans = Vec::new();
        for fragment in fragments {
            let first = self
                .spans
                .partition_point(|source| source.range.end <= fragment.origin.start);
            for source in &self.spans[first..] {
                if source.range.start >= fragment.origin.end {
                    break;
                }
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
        spans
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
            repetitions: Vec::new(),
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
            repetitions: Vec::new(),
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

impl OutputSource {
    /// Carry the retained head and tail through this cap, excluding its label.
    #[must_use]
    pub fn after_cap(&self, selected_len: usize, capped: &ElidedText) -> Self {
        let head = capped.savings.retained_head_bytes.unwrap_or(0) as usize;
        let tail = capped.savings.retained_tail_bytes.unwrap_or(0) as usize;
        self.select_ranges(&[
            (0..head, 0),
            (
                selected_len.saturating_sub(tail)..selected_len,
                capped.text.len().saturating_sub(tail),
            ),
        ])
    }
}

impl OutputSource {
    #[must_use]
    pub fn retained_counts(&self) -> (usize, usize) {
        let mut ranges = self
            .spans
            .iter()
            .map(|span| span.origin.clone())
            .collect::<Vec<_>>();
        ranges.sort_unstable_by_key(|range| range.start);
        let mut bytes = 0;
        let mut end = 0;
        for range in ranges {
            bytes += range.end.saturating_sub(end.max(range.start));
            end = end.max(range.end);
        }
        let lines = self
            .spans
            .iter()
            .filter(|span| !span.range.is_empty())
            .map(|span| span.line)
            .collect::<std::collections::HashSet<_>>()
            .len();
        (bytes, lines)
    }
}

impl OutputSource {
    #[must_use]
    pub fn select_ranges(&self, ranges: &[(Range<usize>, usize)]) -> Self {
        let mut selected = Self {
            repetitions: Vec::new(),
            bytes: self.bytes,
            lines: self.lines,
            spans: Vec::new(),
            exact: self.exact,
        };
        for (keep, offset) in ranges {
            for span in &self.spans {
                let start = span.range.start.max(keep.start);
                let end = span.range.end.min(keep.end);
                if start < end {
                    selected.spans.push(OutputSourceSpan {
                        range: offset + start - keep.start..offset + end - keep.start,
                        origin: span.origin.start + start - span.range.start
                            ..span.origin.start + end - span.range.start,
                        line: span.line,
                    });
                }
            }
        }
        for (keep, offset) in ranges {
            for record in &self.repetitions {
                let annotation = &record.range;
                let start = annotation.start.max(keep.start);
                let end = annotation.end.min(keep.end);
                if start < end {
                    selected.repetitions.push(OutputRepetition {
                        range: offset + start - keep.start..offset + end - keep.start,
                        source_ranges: record.source_ranges.clone(),
                        source_lines: record.source_lines.clone(),
                    });
                }
            }
        }
        selected.spans.sort_unstable_by_key(|span| span.range.start);
        selected
    }
}

/// A renderer's complete structural partition of its text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OutputSegment {
    Source {
        range: Range<usize>,
        source_bytes: Range<usize>,
        source_lines: Range<usize>,
    },
    Generated {
        range: Range<usize>,
        repeated_source_lines: usize,
    },
}
impl OutputSource {
    #[must_use]
    pub fn segments(&self, text_len: usize) -> Vec<OutputSegment> {
        let mut segments = Vec::new();
        let mut offset = 0;
        for span in &self.spans {
            if offset < span.range.start {
                segments.push(OutputSegment::Generated {
                    range: offset..span.range.start,
                    repeated_source_lines: self
                        .repetitions
                        .iter()
                        .filter(|record| {
                            record.range.start < span.range.start && record.range.end > offset
                        })
                        .map(OutputRepetition::source_lines)
                        .sum(),
                });
            }
            segments.push(OutputSegment::Source {
                range: span.range.clone(),
                source_bytes: span.origin.clone(),
                source_lines: span.line..span.line + 1,
            });
            offset = span.range.end;
        }
        if offset < text_len {
            segments.push(OutputSegment::Generated {
                range: offset..text_len,
                repeated_source_lines: self
                    .repetitions
                    .iter()
                    .filter(|record| record.range.start < text_len && record.range.end > offset)
                    .map(OutputRepetition::source_lines)
                    .sum(),
            });
        }
        segments
    }
}

/// Provider text and its structural source segments.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RenderedOutput {
    pub text: String,
    pub source: OutputSource,
}

/// Original source represented by a generated repetition annotation. These
/// ranges describe the annotation; they never count as retained source.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutputRepetition {
    pub range: Range<usize>,
    pub source_ranges: Vec<Range<usize>>,
    pub source_lines: Vec<Range<usize>>,
}
impl OutputRepetition {
    #[must_use]
    pub fn source_lines(&self) -> usize {
        self.source_lines.iter().map(Range::len).sum()
    }
}

pub(crate) fn merge_ranges(mut ranges: Vec<Range<usize>>) -> Vec<Range<usize>> {
    ranges.sort_unstable_by_key(|range| range.start);
    let mut merged: Vec<Range<usize>> = Vec::new();
    for range in ranges {
        if let Some(last) = merged.last_mut()
            && range.start <= last.end
        {
            last.end = last.end.max(range.end);
        } else {
            merged.push(range);
        }
    }
    merged
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[allow(clippy::expect_used)]
    fn savings_reject_missing_incomplete_or_invalid_source_ranges() {
        let raw = "original line\n".repeat(500);
        let reduced = crate::reduce_command_output("process_exec", "", &raw, false, 2048);
        let exact = reduced
            .source
            .savings("source-test", raw.len(), reduced.text.len());
        assert_eq!(
            exact.omitted_bytes,
            (raw.len() - "original line\n".len()) as u64
        );
        assert!(exact.omitted_bytes_exact);
        for variant in 0..5 {
            let mut savings = exact.clone();
            match variant {
                0 => savings.source_ranges = None,
                1 => savings.source_ranges.as_mut().expect("ranges").complete = false,
                2 => savings
                    .source_ranges
                    .as_mut()
                    .expect("ranges")
                    .retained_bytes
                    .push(0..1),
                3 => {
                    savings
                        .source_ranges
                        .as_mut()
                        .expect("ranges")
                        .retained_bytes = std::iter::once(0..raw.len() + 1).collect()
                }
                _ => {
                    savings
                        .source_ranges
                        .as_mut()
                        .expect("ranges")
                        .retained_lines = std::iter::once(0..501).collect()
                }
            }
            OutputSource::refresh_savings(&mut savings);
            assert!(!savings.omitted_bytes_exact, "variant {variant}");
        }
    }

    #[test]
    fn source_projection_keeps_generated_repetition_records() {
        let raw = "ordinary repeated source row\n".repeat(100);
        let selected = crate::reduce_command_output("process_exec", "", &raw, false, 65536);
        assert!(!selected.source.repetitions.is_empty());
        let copied = selected
            .source
            .project(&OutputSource::complete(&selected.text));
        assert_eq!(copied, selected.source);
        let generated = copied
            .segments(selected.text.len())
            .into_iter()
            .filter_map(|segment| {
                if let OutputSegment::Generated {
                    repeated_source_lines,
                    ..
                } = segment
                {
                    Some(repeated_source_lines)
                } else {
                    None
                }
            })
            .sum::<usize>();
        assert_eq!(generated, 100);
    }
}
