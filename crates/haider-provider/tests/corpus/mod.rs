//! Shared replay and exact source-name expectations for synthetic diagnostics.
use std::collections::BTreeMap;

use haider_provider::{
    ProviderError, replay_anthropic_http_error, replay_gemini_http_error, replay_openai_http_error,
};

type Classifier = fn(u16, Option<&str>, &[u8]) -> ProviderError;
pub const CLASSIFIERS: [Classifier; 3] = [
    replay_anthropic_http_error,
    replay_gemini_http_error,
    replay_openai_http_error,
];

pub fn local(classify: Classifier, input: &str) -> String {
    let body = serde_json::json!({"error":{"type":"permission_error","message":input}}).to_string();
    let error = classify(403, None, body.as_bytes());
    error
        .provider_raw_detail
        .unwrap_or(error.presentation.detail)
}

/// Keep the reviewer inputs immutable. Only these IDs have different expected
/// text. Percent, Unicode and HTML escapes take the encoded label. For literal
/// names, ignore combining grapheme joiners before judging the spelling.
pub fn source_masks() -> BTreeMap<&'static str, String> {
    #[derive(serde::Deserialize)]
    struct Mask<'a> {
        id: &'a str,
        reason: &'a str,
        expected: String,
    }

    let mut masks = BTreeMap::new();
    let mut counts = BTreeMap::new();
    for line in include_str!("masked-source-names.jsonl").lines() {
        let Mask {
            id,
            reason,
            expected,
        } = serde_json::from_str(line).expect("source name");
        assert_eq!(
            expected.matches("[REDACTED:high_entropy]").count(),
            1,
            "{id}"
        );
        assert!(masks.insert(id, expected).is_none(), "duplicate {id}");
        *counts.entry(reason).or_insert(0) += 1;
    }
    assert_eq!(
        counts,
        BTreeMap::from([
            ("mixed-script", 30),
            ("homoglyph-prefix", 18),
            ("fullwidth", 74),
            ("nfkc-unstable", 18),
            ("encoded-form-of-one-of-these", 92),
        ])
    );
    assert_eq!(masks.len(), 232);
    masks
}
