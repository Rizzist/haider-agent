//! Renderer text and structural source selections. A generated label never
//! acquires a source identity, even when a source row has identical text.
use crate::{OutputRepetition, OutputSource, OutputSourceSpan};
use std::ops::{Deref, Range};

#[derive(Clone, Debug)]
pub(crate) struct OutputText {
    pub text: String,
    pub spans: Vec<OutputSourceSpan>,
    ending: Vec<OutputSourceSpan>,
    /// Rows represented by each repetition annotation. A separately retained
    /// source row still counts once in the source union.
    pub repetitions: Vec<OutputRepetition>,
}

impl OutputText {
    pub fn source(text: &str) -> Self {
        Self {
            text: text.to_owned(),
            spans: OutputSource::complete(text).spans,
            ending: Vec::new(),
            repetitions: Vec::new(),
        }
    }

    pub fn generated(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            spans: Vec::new(),
            ending: Vec::new(),
            repetitions: Vec::new(),
        }
    }

    pub fn new() -> Self {
        Self::generated(String::new())
    }
    pub fn as_str(&self) -> &str {
        &self.text
    }

    pub fn slice(&self, range: Range<usize>) -> Self {
        let mut result = Self::generated(self.text[range.clone()].to_owned());
        let first = self
            .spans
            .partition_point(|span| span.range.end <= range.start);
        for span in &self.spans[first..] {
            if span.range.start >= range.end {
                break;
            }
            let start = range.start.max(span.range.start);
            let end = range.end.min(span.range.end);
            if start < end {
                result.spans.push(OutputSourceSpan {
                    range: start - range.start..end - range.start,
                    origin: span.origin.start + start - span.range.start
                        ..span.origin.start + end - span.range.start,
                    line: span.line,
                });
            }
        }
        for record in &self.repetitions {
            let annotation = &record.range;
            let start = range.start.max(annotation.start);
            let end = range.end.min(annotation.end);
            if start < end {
                result.repetitions.push(OutputRepetition {
                    range: start - range.start..end - range.start,
                    source_ranges: record.source_ranges.clone(),
                    source_lines: record.source_lines.clone(),
                });
            }
        }
        if range.end == self.len() {
            result.ending = self.ending.clone();
        }
        result
    }

    /// Select a borrowed substring by its address within this value. This is
    /// a checked slice operation; it never compares text or searches rows.
    pub fn part(&self, part: &str) -> Self {
        let start = (part.as_ptr() as usize).wrapping_sub(self.text.as_ptr() as usize);
        assert!(start <= self.len() && part.len() <= self.len() - start);
        self.slice(start..start + part.len())
    }

    pub fn lines(&self) -> impl Iterator<Item = Self> + '_ {
        self.text.lines().map(|line| {
            let mut row = self.part(line);
            let end = (line.as_ptr() as usize - self.text.as_ptr() as usize) + line.len();
            let newline = if self.text[end..].starts_with("\r\n") {
                end + 1
            } else {
                end
            };
            if self.text.as_bytes().get(newline) == Some(&b'\n') {
                row.ending = self.slice(newline..newline + 1).spans;
            }
            row
        })
    }

    pub fn push_str(&mut self, generated: &str) {
        self.text.push_str(generated);
        if generated.contains('\n') {
            self.ending.clear();
        }
    }
    pub fn push(&mut self, generated: char) {
        self.text.push(generated);
        if generated == '\n' {
            self.ending.clear();
        }
    }
    pub fn append(&mut self, value: &Self) {
        let offset = self.len();
        self.text.push_str(&value.text);
        self.spans
            .extend(value.spans.iter().cloned().map(|mut span| {
                span.range = span.range.start + offset..span.range.end + offset;
                span
            }));
        self.repetitions
            .extend(value.repetitions.iter().cloned().map(|mut record| {
                record.range = record.range.start + offset..record.range.end + offset;
                record
            }));
        self.ending = value.ending.clone();
    }
    pub fn newline(&mut self) {
        let offset = self.len();
        self.text.push('\n');
        self.spans.extend(self.ending.drain(..).map(|mut span| {
            span.range = offset..offset + 1;
            span
        }));
    }
    pub fn repeat_annotation(&mut self, rows: &[Self]) {
        let start = self.len();
        self.push_str(&format!(" [repeated {}×]", rows.len()));
        let source_ranges = crate::output_source::merge_ranges(
            rows.iter()
                .flat_map(|row| {
                    row.spans
                        .iter()
                        .chain(&row.ending)
                        .map(|span| span.origin.clone())
                })
                .collect(),
        );
        let source_lines = crate::output_source::merge_ranges(
            rows.iter()
                .flat_map(|row| {
                    row.spans
                        .iter()
                        .chain(&row.ending)
                        .map(|span| span.line..span.line + 1)
                })
                .collect(),
        );
        self.repetitions.push(OutputRepetition {
            range: start..self.len(),
            source_ranges,
            source_lines,
        });
    }
    pub fn source_map(&self, original: &str) -> OutputSource {
        OutputSource {
            repetitions: self.repetitions.clone(),
            bytes: original.len(),
            lines: original.split_inclusive('\n').count(),
            spans: self.spans.clone(),
            exact: true,
        }
    }
}

impl Deref for OutputText {
    type Target = str;
    fn deref(&self) -> &str {
        &self.text
    }
}
impl std::fmt::Display for OutputText {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.text.fmt(f)
    }
}
impl From<String> for OutputText {
    fn from(text: String) -> Self {
        Self::generated(text)
    }
}
impl From<&str> for OutputText {
    fn from(text: &str) -> Self {
        Self::generated(text)
    }
}
impl PartialEq for OutputText {
    fn eq(&self, other: &Self) -> bool {
        self.text == other.text
    }
}
impl Eq for OutputText {}
impl std::hash::Hash for OutputText {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.text.hash(state);
    }
}

pub(crate) trait JoinOutputText {
    fn join(&self, separator: &str) -> OutputText;
}
impl JoinOutputText for [OutputText] {
    fn join(&self, separator: &str) -> OutputText {
        let mut result = OutputText::new();
        for (n, part) in self.iter().enumerate() {
            if n > 0 {
                if separator == "\n" {
                    result.newline();
                } else {
                    result.push_str(separator);
                }
            }
            result.append(part);
        }
        result
    }
}

impl OutputText {
    pub fn strip_ansi(&self) -> Self {
        if !self.as_bytes().contains(&0x1b) {
            return self.clone();
        }
        let bytes = self.as_bytes();
        let mut kept = Vec::new();
        let mut selection = OutputSource {
            bytes: self.len(),
            lines: 0,
            spans: Vec::new(),
            repetitions: Vec::new(),
            exact: true,
        };
        let mut index = 0;
        let mut start = 0;
        let append = |from: usize, to: usize, kept: &mut Vec<u8>, selection: &mut OutputSource| {
            if from < to {
                let offset = kept.len();
                kept.extend_from_slice(&bytes[from..to]);
                selection.spans.push(OutputSourceSpan {
                    range: offset..kept.len(),
                    origin: from..to,
                    line: 0,
                });
            }
        };
        while index < bytes.len() {
            if bytes[index] != 0x1b {
                index += 1;
                continue;
            }
            append(start, index, &mut kept, &mut selection);
            index += 1;
            match bytes.get(index) {
                Some(b'[') => {
                    index += 1;
                    while let Some(byte) = bytes.get(index) {
                        index += 1;
                        if (0x40..=0x7e).contains(byte) {
                            break;
                        }
                    }
                }
                Some(b']') => {
                    index += 1;
                    while let Some(byte) = bytes.get(index) {
                        index += 1;
                        if *byte == 7 || *byte == 0x1b && bytes.get(index) == Some(&b'\\') {
                            index += usize::from(*byte == 0x1b);
                            break;
                        }
                    }
                }
                Some(_) => index += 1,
                None => {}
            }
            start = index;
        }
        append(start, bytes.len(), &mut kept, &mut selection);
        let (text, decoded) = OutputSource::from_bytes(&kept);
        let positions = selection.project(&decoded);
        let parent = OutputSource {
            bytes: self.len(),
            lines: 0,
            spans: self.spans.clone(),
            repetitions: Vec::new(),
            exact: true,
        };
        let mut result = Self::generated(text);
        result.spans = parent.project(&positions).spans;
        result.ending = self.ending.clone();
        for record in &self.repetitions {
            for span in &positions.spans {
                let start = span.origin.start.max(record.range.start);
                let end = span.origin.end.min(record.range.end);
                if start < end {
                    let mut selected = record.clone();
                    selected.range = span.range.start + start - span.origin.start
                        ..span.range.start + end - span.origin.start;
                    result.repetitions.push(selected);
                }
            }
        }
        result
    }
}

impl OutputText {
    pub fn set_ending(&mut self, ending: Self) {
        self.ending = ending.spans;
    }
}

impl OutputText {
    pub fn project(&self, mut selected: Self) -> Self {
        let parent = OutputSource {
            repetitions: self.repetitions.clone(),
            bytes: self.len(),
            lines: 0,
            spans: self.spans.clone(),
            exact: true,
        };
        let child = OutputSource {
            repetitions: selected.repetitions,
            bytes: self.len(),
            lines: 0,
            spans: selected.spans,
            exact: true,
        };
        let mapped = parent.project(&child);
        selected.spans = mapped.spans;
        selected.repetitions = mapped.repetitions;
        let ending = OutputSource {
            repetitions: Vec::new(),
            bytes: self.len(),
            lines: 0,
            spans: selected.ending,
            exact: true,
        };
        selected.ending = parent.project(&ending).spans;
        selected
    }
}

impl std::fmt::Write for OutputText {
    fn write_str(&mut self, text: &str) -> std::fmt::Result {
        self.push_str(text);
        Ok(())
    }
}

impl Default for OutputText {
    fn default() -> Self {
        Self::new()
    }
}
impl PartialEq<&str> for OutputText {
    fn eq(&self, other: &&str) -> bool {
        self.text == *other
    }
}

impl OutputText {
    pub fn split_lf(&self) -> impl Iterator<Item = Self> + '_ {
        self.text.split('\n').map(|line| {
            let mut row = self.part(line);
            let end = (line.as_ptr() as usize - self.text.as_ptr() as usize) + line.len();
            if self.as_bytes().get(end) == Some(&b'\n') {
                row.set_ending(self.slice(end..end + 1));
            }
            row
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ansi_normalization_keeps_structural_source_origins() {
        for raw in [
            "plain Ω🙂\n",
            "\x1b[32mcolored Ω🙂\x1b[0m\r\n",
            "before\x1b]hidden\nlabel\x07after\n",
            "before\x1bΩafter\n",
            "trailing\x1b[",
            "two\x1b\x07rows\n",
        ] {
            let selected = OutputText::source(raw).strip_ansi();
            assert_eq!(selected.text, crate::shell::strip_ansi(raw));
            let origins = selected.source_map(raw);
            let cap = origins.cap(&selected, 4096, "ansi_source_test", false);
            let source = origins.after_cap(selected.len(), &cap);
            crate::output_source_test_support::assert_source_segments(raw, &cap.text, &source);
        }
    }
}
