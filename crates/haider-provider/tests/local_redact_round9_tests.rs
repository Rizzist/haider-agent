#![allow(clippy::expect_used)]
//! Stack frames and number lists, including Astra's unchanged synthetic inputs.
use haider_provider::{
    ProviderError, replay_anthropic_http_error, replay_gemini_http_error, replay_openai_http_error,
};

type Classifier = fn(u16, Option<&str>, &[u8]) -> ProviderError;
const CLASSIFIERS: [Classifier; 3] = [
    replay_anthropic_http_error,
    replay_gemini_http_error,
    replay_openai_http_error,
];

fn local(classify: Classifier, input: &str) -> String {
    let body = serde_json::json!({"error":{"type":"permission_error","message":input}}).to_string();
    let error = classify(403, None, body.as_bytes());
    error
        .provider_raw_detail
        .unwrap_or(error.presentation.detail)
}

fn spellings(value: &str) -> [String; 3] {
    [
        value.to_owned(),
        value.bytes().map(|byte| format!("%{byte:02X}")).collect(),
        value
            .chars()
            .map(|ch| format!("\\u{:04x}", u32::from(ch)))
            .collect(),
    ]
}

#[test]
fn astra_round9_source_and_number_controls() {
    for corpus in [
        include_str!("corpus/astra_round9/fresh-corpus.jsonl"),
        include_str!("corpus/astra_round9/source-siblings.jsonl"),
    ] {
        for line in corpus.lines() {
            let row: serde_json::Value = serde_json::from_str(line).expect("fixture");
            // Address follow-up 974 and observation-only request IDs retain
            // their review treatment. Source and number controls are exact.
            if !matches!(
                row["group"].as_str().expect("group"),
                "source-expression"
                    | "language-frames"
                    | "source-grammar"
                    | "python-frame"
                    | "short-numbers"
            ) {
                continue;
            }
            let input = row["input"].as_str().expect("input");
            let expected = row["expected"].as_str().expect("expected");
            for classify in CLASSIFIERS {
                assert_eq!(local(classify, input), expected, "{}", row["id"]);
            }
        }
    }
}

#[test]
fn source_marks_and_language_separators_are_complete_symbols() {
    for symbol in [
        "core::ops::function::FnOnce::call_once",
        "core::ops::function::FnMut::call_mut",
        "com.synthetic.ProviderDiagnostic$$Lambda$123.handleResponse",
        "Object.#convertProviderResponseToDictionary",
        "$$convertProviderResponseToDictionary",
        "#convertProviderResponseToDictionary",
        "Object.$convertProviderResponseToDictionary$",
        "com.synthetic.ProviderDiagnostic$1.handleResponse",
        "Synthetic.ProviderDiagnostic#handleResponse",
        "synthetic/provider/ConvertResponseToDictionary",
        "ConvertProviderResponseToDictionaryq\u{301}",
    ] {
        for input in spellings(&format!("at {symbol} (provider.swift:42:19)")) {
            for classify in CLASSIFIERS {
                assert_eq!(local(classify, &input), input);
            }
        }
    }
    for symbol in [
        "ConvertProviderResponseToDictionaryहिन्दी",
        "ConvertProviderResponseToDictionaryשָׁלוֹם",
        "ConvertProviderResponseToDictionaryعَرَبِيّ",
    ] {
        for (input, value) in spellings(&format!("at {symbol} (provider.swift:42:19)"))
            .into_iter()
            .zip(spellings(symbol))
        {
            for classify in CLASSIFIERS {
                assert_eq!(
                    local(classify, &input),
                    input.replace(&value, "[REDACTED:high_entropy]")
                );
            }
        }
    }
}

#[test]
fn opaque_tails_and_credential_context_override_source_symbols() {
    for symbol in [
        "core::ops::function::FnOnce::call_once",
        "core::ops::function::FnMut::call_mut",
        "com.synthetic.ProviderDiagnostic$$Lambda$123.handleResponse",
        "Object.#convertProviderResponseToDictionary",
        "$$convertProviderResponseToDictionary",
        "#convertProviderResponseToDictionary",
        "Object.$convertProviderResponseToDictionary$",
        "com.synthetic.ProviderDiagnostic$ResponseHandler.handle",
        "convert_provider_response_to_dictionary!",
        "ConvertProviderResponseToDictionaryq\u{301}",
    ] {
        for value in [
            format!("{symbol}!Qr9Opaque7x"),
            format!("{symbol}$Q7r9V2n8X4m6P3t5Z9k2"),
            format!("Q7r9V2n8X4m6P3t5Z9k2${symbol}"),
        ] {
            for raw in spellings(&value) {
                let input = format!("at {raw} (provider.rs:42:19)");
                for classify in CLASSIFIERS {
                    assert!(!local(classify, &input).contains(&raw), "{input}");
                }
            }
        }
        for label in ["Bearer  ", "Token\t", "password: ", "authorization is "] {
            for raw in spellings(symbol) {
                let input = format!("Denied {label}{raw}; retry.");
                for classify in CLASSIFIERS {
                    assert!(!local(classify, &input).contains(&raw), "{input}");
                }
            }
        }
    }
    for value in [
        "Q7r9V2n8X4m6P3t5Z9k2W8h4",
        "Q7r9V2n8X4m6P3t5Z9k2W8h4$Handler",
    ] {
        for classify in CLASSIFIERS {
            assert!(!local(classify, value).contains(value), "{value}");
        }
    }
}

#[test]
fn number_lists_preserve_short_atoms_and_mask_personal_groupings() {
    for value in ["1234567 2345678", "12345678/23456789", "123456789 123456"] {
        for raw in spellings(value) {
            let input = format!("Identifier {raw}; retry.");
            for classify in CLASSIFIERS {
                assert_eq!(
                    local(classify, &input),
                    "Identifier [REDACTED:high_entropy]; retry."
                );
            }
        }
    }
    for text in [
        "Identifier 1 234 567 8901; retry.",
        "Identifier 999 123 456 7890; retry.",
        "Phone numbers: 1 234 567 8901; retry.",
        "phoneNumbers=1 234 567 8901; retry.",
        "CUSTOMER_PHONE_NUMBERS=1 234 567 8901; retry.",
        "customer-phone-numbers: 1 234 567 8901; retry.",
        "Phones: 1 234 567 8901; retry.",
        "MSISDNs: 234 567 8901; retry.",
        "Phone numbers are 234 567 8901; retry.",
    ] {
        for input in spellings(text) {
            for classify in CLASSIFIERS {
                assert!(
                    local(classify, &input).contains("[REDACTED:high_entropy]"),
                    "{input}"
                );
            }
        }
    }
    // A case change inside a word does not start a phone or ID field.
    for text in [
        "customerPhoneNumbers: 1 234 567 8901; retry.",
        "userContactNumbers: 1 234 567 8901; retry.",
        "clientmobileNumbers: 1 234 567 8901; retry.",
        "customerSMSNumbers: 234 567 8901; retry.",
        r#""customerPhoneNumbers": "1 234 567 8901"; retry."#,
    ] {
        for input in spellings(text) {
            for classify in CLASSIFIERS {
                assert_eq!(local(classify, &input), input);
            }
        }
    }
    for separator in [" ", "\t", " / ", ", ", "; "] {
        for (label, close) in [
            ("Batch sizes: ", ""),
            ("Counts: ", ""),
            ("Retry steps: ", ""),
            ("Window widths ", ""),
            ("Microphone counts: ", ""),
            ("Telephone queue sizes: ", ""),
            ("Counts are ", ""),
            ("Batch sizes = ", ""),
            (r#""Counts": ""#, r#"""#),
            ("Counts [", "]"),
            ("Batch sizes (", ")"),
        ] {
            for values in [
                &["128", "256", "512", "1024"][..],
                &["1", "12", "12345", "123456"][..],
                &["128", "256", "1024"][..],
            ] {
                let text = format!("{label}{}{close}; retry.", values.join(separator));
                for input in spellings(&text) {
                    for classify in CLASSIFIERS {
                        assert_eq!(local(classify, &input), input);
                    }
                }
            }
        }
        // Unformatted short groups and checksum-invalid card shapes are lists.
        if matches!(separator, " " | "\t" | " / ") {
            for value in [
                ["372", "84", "9615"].join(separator),
                ["4123", "6789", "4521", "6738"].join(separator),
            ] {
                for raw in spellings(&value) {
                    let input = format!("Counts: {raw}; retry.");
                    for classify in CLASSIFIERS {
                        assert_eq!(local(classify, &input), input);
                    }
                }
            }
        }
    }
}

#[test]
fn astra_round9_sensitive_shapes_remain_masked() {
    for corpus in [
        include_str!("corpus/astra_round9/fresh-corpus.jsonl"),
        include_str!("corpus/astra_round9/source-siblings.jsonl"),
    ] {
        for line in corpus.lines() {
            let row: serde_json::Value = serde_json::from_str(line).expect("fixture");
            if !matches!(
                row["group"].as_str().expect("group"),
                "long-number" | "source-credential-context"
            ) {
                continue;
            }
            let input = row["input"].as_str().expect("input");
            let secret = row["secret"].as_str().expect("secret");
            for classify in CLASSIFIERS {
                let actual = local(classify, input);
                assert!(!actual.contains(secret), "{}: {actual}", row["id"]);
                if row["group"] == "source-credential-context" {
                    assert_eq!(actual, input.replace(secret, "[REDACTED:high_entropy]"));
                }
            }
        }
    }
}

#[test]
fn emitted_markers_preserve_their_original_spelling_and_mask_opaque_neighbours() {
    let opaque = "Q7r9V2n8X4m6P3t5Z9k2W8h4R6c8L2b5";
    let hidden = spellings(opaque);
    for kind in [
        "private_key",
        "private_key_material",
        "aws_access_key",
        "api_key",
        "github_token",
        "slack_token",
        "gitlab_token",
        "npm_token",
        "stripe_api_key",
        "google_api_key",
        "jwt",
        "bearer_token",
        "basic_auth",
        "password",
        "secret_value",
        "high_entropy",
        "sensitive_path",
        "sensitive_file",
    ] {
        let marker = format!("[REDACTED:{kind}]");
        for input in spellings(&format!("Diagnostic {marker}; retry.")) {
            for classify in CLASSIFIERS {
                assert_eq!(local(classify, &input), input);
            }
        }
        for value in [
            format!("{marker}{opaque}"),
            format!("{opaque}{marker}"),
            format!("[REDACTED:{kind}{opaque}]"),
        ] {
            for (encoding, input) in spellings(&format!("Diagnostic {value}; retry."))
                .into_iter()
                .enumerate()
            {
                for classify in CLASSIFIERS {
                    let actual = local(classify, &input);
                    assert!(!actual.contains(&hidden[encoding]), "{input}: {actual}");
                }
            }
        }
    }
}
