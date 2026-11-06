//! Preserve exact JSON cause metadata: Value can collapse duplicate
//! members or round distinct numeric literals into the same signature.
//! This scanner only walks JSON already validated by serde_json; it does not
//! change the workspace parser's features or interpret reserved object keys.

use serde_json::Value;
use std::collections::HashSet;

pub(crate) enum Signature {
    Exact(String),
    Ambiguous,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Role {
    Envelope,
    Message,
    Span,
    Expansion,
    Source,
    Metadata,
    Ignored,
}

pub(crate) fn signature(input: &str, event: &Value) -> Option<Signature> {
    let role = if event.get("reason").and_then(Value::as_str) == Some("compiler-message") {
        Role::Envelope
    } else {
        Role::Message
    };
    let mut scanner = Scanner {
        input,
        position: 0,
        path: Vec::new(),
        numbers: Vec::new(),
        ambiguous: false,
    };
    scanner.walk(role, event)?;
    if scanner.ambiguous {
        return Some(Signature::Ambiguous);
    }
    scanner.numbers.sort_by(|left, right| left.0.cmp(&right.0));
    serde_json::to_string(&scanner.numbers)
        .ok()
        .map(Signature::Exact)
}

struct Scanner<'a> {
    input: &'a str,
    position: usize,
    path: Vec<String>,
    numbers: Vec<(Vec<String>, &'a str)>,
    ambiguous: bool,
}

impl Scanner<'_> {
    fn whitespace(&mut self) {
        while self
            .input
            .as_bytes()
            .get(self.position)
            .is_some_and(u8::is_ascii_whitespace)
        {
            self.position += 1;
        }
    }

    fn string(&mut self) -> Option<String> {
        let start = self.position;
        self.position += 1;
        loop {
            match self.input.as_bytes().get(self.position)? {
                b'"' => {
                    self.position += 1;
                    return serde_json::from_str(&self.input[start..self.position]).ok();
                }
                b'\\' => self.position += 2,
                _ => self.position += 1,
            }
        }
    }

    fn walk(&mut self, role: Role, value: &Value) -> Option<()> {
        self.whitespace();
        match self.input.as_bytes().get(self.position)? {
            b'{' => {
                let mut keys = HashSet::new();
                self.position += 1;
                self.whitespace();
                while self.input.as_bytes().get(self.position)? != &b'}' {
                    let key = self.string()?;
                    self.whitespace();
                    self.position += 1; // colon; the input was validated
                    let child = child_role(role, &key, value);
                    // Value keeps only the last member. Earlier values can
                    // contain any type, including unknown cause metadata.
                    // Decoding names also catches escaped key aliases.
                    if !keys.insert(key.clone()) && child != Role::Ignored {
                        self.ambiguous = true;
                    }
                    // Cargo's envelope does not participate in the cause key.
                    let add_path = role != Role::Envelope;
                    if add_path {
                        self.path.push(key.clone());
                    }
                    self.walk(child, &value[&key])?;
                    if add_path {
                        self.path.pop();
                    }
                    self.whitespace();
                    if self.input.as_bytes().get(self.position)? == &b',' {
                        self.position += 1;
                        self.whitespace();
                    }
                }
                self.position += 1;
            }
            b'[' => {
                self.position += 1;
                self.whitespace();
                let mut index = 0;
                let mut source_index = 0;
                while self.input.as_bytes().get(self.position)? != &b']' {
                    // Source-only rows disappear from the normalized cause.
                    // Number paths use the same retained metadata row index.
                    let (child, path_index) = if role == Role::Source {
                        if crate::rust_diagnostic_group::source_has_metadata(&value[index]) {
                            let retained = source_index;
                            source_index += 1;
                            (role, retained)
                        } else {
                            (Role::Ignored, 0)
                        }
                    } else {
                        (role, index)
                    };
                    self.path.push(path_index.to_string());
                    self.walk(child, &value[index])?;
                    self.path.pop();
                    index += 1;
                    self.whitespace();
                    if self.input.as_bytes().get(self.position)? == &b',' {
                        self.position += 1;
                        self.whitespace();
                    }
                }
                self.position += 1;
            }
            b'"' => {
                self.string()?;
            }
            _ => {
                let start = self.position;
                while self
                    .input
                    .as_bytes()
                    .get(self.position)
                    .is_some_and(|byte| {
                        !byte.is_ascii_whitespace() && !matches!(byte, b',' | b'}' | b']')
                    })
                {
                    self.position += 1;
                }
                let literal = &self.input[start..self.position];
                if role != Role::Ignored
                    && literal.starts_with(|c: char| c == '-' || c.is_ascii_digit())
                {
                    self.numbers.push((self.path.clone(), literal));
                }
            }
        }
        Some(())
    }
}

fn child_role(role: Role, key: &str, value: &Value) -> Role {
    match (role, key) {
        (Role::Ignored, _) => Role::Ignored,
        (Role::Envelope, "message") => Role::Message,
        (Role::Envelope, _) | (Role::Message, "rendered") => Role::Ignored,
        (Role::Message, "$message_type") if value[key].as_str() == Some("diagnostic") => {
            Role::Ignored
        }
        (Role::Message, "spans") => Role::Span,
        (Role::Message, "children") => Role::Message,
        (
            Role::Span,
            "file_name" | "byte_start" | "byte_end" | "line_start" | "line_end" | "column_start"
            | "column_end",
        ) => Role::Ignored,
        (Role::Span, "text") => Role::Source,
        (Role::Span, "expansion") => Role::Expansion,
        (Role::Expansion, "span" | "def_site_span") => Role::Span,
        (Role::Source, "text" | "highlight_start" | "highlight_end") => Role::Ignored,
        _ => Role::Metadata,
    }
}
