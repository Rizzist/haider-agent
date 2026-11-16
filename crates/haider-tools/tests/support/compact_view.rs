// Independent decoder used by assertions on real reduced compiler views.
#[derive(Debug, PartialEq, Eq)]
pub enum Field {
    Literal(String),
    Generated(String),
}

pub fn decode(view: &str) -> Vec<Field> {
    let mut fields = Vec::new();
    for row in view.split('\n') {
        if let Some(value) = row.strip_prefix(' ') {
            fields.push(Field::Literal(unescape(value)));
        } else if let Some(value) = row.strip_prefix('|') {
            let Some(Field::Literal(field)) = fields.last_mut() else {
                panic!("literal continuation has no field: {view}");
            };
            field.push('\n');
            field.push_str(&unescape(value));
        } else {
            fields.push(Field::Generated(row.to_owned()));
        }
    }
    fields
}

fn unescape(value: &str) -> String {
    let mut result = String::new();
    let mut chars = value.chars();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            result.push(ch);
            continue;
        }
        match chars.next().expect("complete escape") {
            '\\' => result.push('\\'),
            'r' => result.push('\r'),
            't' => result.push('\t'),
            'u' => {
                assert_eq!(chars.next(), Some('{'));
                let hex: String = chars.by_ref().take_while(|ch| *ch != '}').collect();
                let code = u32::from_str_radix(&hex, 16).expect("hex code point");
                result.push(char::from_u32(code).expect("Unicode code point"));
            }
            other => panic!("unknown escape: {other}"),
        }
    }
    result
}

// Older retention assertions compare compiler values with raw fixtures. Keep
// those comparisons after decoding, while byte caps still inspect the wire.
#[allow(dead_code)]
pub fn text(view: &str) -> String {
    if !view.starts_with("rust:") || view.contains("full output shown verbatim") {
        return view.to_owned();
    }
    decode(view)
        .into_iter()
        .map(|field| match field {
            Field::Literal(value) | Field::Generated(value) => value,
        })
        .collect::<Vec<_>>()
        .join("\n")
}
