#![allow(clippy::expect_used)]

use super::*;

#[derive(Debug, PartialEq, Eq)]
enum Field {
    Literal(String),
    Annotation(String),
}

// This decoder consumes the actual compact wire grammar, not a copy of
// the encoder. In particular a naked literal continuation becomes a
// generated row, so bypassing the literal constructor breaks round trip.
fn decode(view: &str) -> Vec<Field> {
    let mut result = Vec::new();
    for row in view.split('\n') {
        if row.starts_with(' ') {
            result.push(Field::Literal(decode_row(row).expect("literal encoding")));
        } else if row.starts_with('|') {
            let Some(Field::Literal(value)) = result.last_mut() else {
                panic!("continuation without a literal field");
            };
            value.push('\n');
            value.push_str(&decode_row(row).expect("continuation encoding"));
        } else {
            result.push(Field::Annotation(row.to_owned()));
        }
    }
    result
}

fn encode(fields: &[Field]) -> String {
    fields
        .iter()
        .map(|field| match field {
            Field::Literal(value) => literal(value),
            Field::Annotation(value) => annotation(value),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn literal_fields_and_generated_rows_round_trip_for_arbitrary_content() {
    let annotations = [
        "[cause 2]",
        "[same policy line 1 as cause 2]",
        "[same cause: 2 diagnostics; additional locations]",
        "[2]",
        "[same cause: 2 diagnostics; remaining locations in capture]",
        "[no source span]",
        "[compiler text outside causes]",
        "[duplicate JSON metadata; raw diagnostic follows]",
        "[... diagnostic line shortened; complete line in capture ...]",
        "[... diagnostic block shortened; complete block in capture ...]",
        "[... compiler view shortened; page with task_output ...]",
        "2 more omitted; page with task_output",
        "call list_tools({\"filter\":\"task_output\"}) first, then task_output for the capture",
        "rust: 2 errors, 0 warnings — all shown",
    ];
    let mut fields = Vec::new();
    for spelling in annotations {
        fields.push(Field::Literal(format!(
            "intro\n{spelling}\n\n \t|\r\n\u{1b}[31m\\r\nliteral end\n"
        )));
        fields.push(Field::Annotation(spelling.to_owned()));
        fields.push(Field::Literal(spelling.to_owned()));
    }
    fields.push(Field::Literal(String::new()));
    assert_eq!(decode(&encode(&fields)), fields);
    let alphabet = [
        'a', ' ', '\t', '\r', '\n', '\0', '\u{1b}', '\\', '|', '[', ']', '"', ':', 'é', '中',
        '\u{2028}', '\u{2029}', '\u{7f}',
    ];
    let mut seed = 0xb7a9_381e_f3c4_7d25_u64;
    for n in 0..4096 {
        let mut value = String::new();
        for _ in 0..n % 97 {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            value.push(alphabet[seed as usize % alphabet.len()]);
        }
        let fields = vec![
            Field::Literal(value.clone()),
            Field::Annotation(annotations[n % annotations.len()].to_owned()),
            Field::Literal(format!("{value}\n")),
        ];
        let rendered = encode(&fields);
        assert_eq!(decode(&rendered), fields, "generated input {n}");
        let mut different = fields;
        different[0] = Field::Literal(format!("{value}x"));
        assert_ne!(encode(&different), rendered, "injective input {n}");
        assert_eq!(decode_field(&literal(&value)), Some(value));
    }
}

#[test]
fn a_literal_continuation_is_distinct_from_a_child_note_field() {
    let message = encode(&[Field::Literal("error: cause\nnote: detail".to_owned())]);
    let child = encode(&[
        Field::Literal("error: cause".to_owned()),
        Field::Literal("note: detail".to_owned()),
    ]);
    assert_ne!(message, child);
    assert_ne!(decode(&message), decode(&child));
}
