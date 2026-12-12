#![allow(clippy::expect_used)]
//! Standard identifier membership and independent source/number judgments.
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
fn uax31_identifiers_include_python_edges_and_nfkc() {
    for (ch, starts) in [
        ('_', true),
        ('\u{203f}', false),
        ('\u{2040}', false),
        ('\u{2054}', false),
        ('\u{00b7}', false),
        ('\u{0387}', false),
        ('\u{1369}', false),
        ('\u{19da}', false),
        ('\u{2118}', true),
        ('\u{212e}', true),
        ('\u{2160}', true),
        ('\u{16ee}', true),
        ('\u{2180}', true),
        ('\u{013f}', true),
        ('\u{0140}', true),
        ('\u{0301}', false),
        ('\u{05b0}', false),
        ('\u{093e}', false),
    ] {
        let mut symbols = vec![format!("convertProviderResponseToDictionary{ch}handler")];
        if starts {
            symbols.push(format!("{ch}convertProviderResponseToDictionary"));
        }
        // These are valid Python identifiers, but only stable single-script
        // identifiers qualify for the readable-source rule.
        let mixed = matches!(
            ch,
            '\u{1369}' | '\u{19da}' | '\u{16ee}' | '\u{05b0}' | '\u{093e}'
        );
        for symbol in symbols {
            use unicode_normalization::UnicodeNormalization;
            let clean = !mixed && symbol.nfkc().eq(symbol.chars());
            check_python_symbol(&symbol, clean);
        }
    }
    check_python_symbol(
        "ｃｏｎｖｅｒｔＰｒｏｖｉｄｅｒＲｅｓｐｏｎｓｅＴｏＤｉｃｔｉｏｎａｒｙ",
        false,
    );
}

fn check_python_symbol(symbol: &str, readable: bool) {
    for (input, value) in spellings(&format!("at {symbol} (provider.py:42)"))
        .into_iter()
        .zip(spellings(symbol))
    {
        let expected = if readable {
            input.clone()
        } else {
            input.replace(&value, "[REDACTED:high_entropy]")
        };
        for classify in CLASSIFIERS {
            assert_eq!(local(classify, &input), expected, "{input}");
        }
    }
}

#[test]
fn each_joiner_exposes_opaque_segments_to_masking() {
    for joiner in [
        ".", "::", "$", "#", "/", "+", "-", "@", "_", "~", "\\", "‿", "⁀", "⁔", "·", "·", "፩", "᧚",
    ] {
        for opaque in [
            "qzxvbnmlkjhgfdsp",
            "qzxvbnmlkjhgfdspoiuy",
            "qzxvbnmlkjhgfdspoiuytrewazxcvbnm",
            "zyxwvutsrqponmlkjihgfedcbazyxwvu",
            "Qx7Vr2Mz9Ab4Cd8Ef6Gh3Jk5",
        ] {
            for symbol in [
                format!("ProviderResponse{joiner}{opaque}"),
                format!("{opaque}{joiner}ProviderResponse"),
            ] {
                for (raw, hidden) in spellings(&symbol).into_iter().zip(spellings(opaque)) {
                    let input = format!("Diagnostic {raw}; retry.");
                    for classify in CLASSIFIERS {
                        assert!(!local(classify, &input).contains(&hidden), "{input}");
                    }
                }
            }
        }
    }
    for input in [
        "Token  qzxvbnmlkjhgfdsp",
        "Bearer  qzxvbnmlkjhgfdspoiuy",
        "password: qzxvbnmlkjhgfdspoiuy",
        "Diagnostic requestauthorization; retry.",
    ] {
        for classify in CLASSIFIERS {
            assert_eq!(local(classify, input), input);
        }
    }
}

#[test]
fn singular_and_plural_number_lists_preserve_separate_atoms() {
    for label in [
        "Batch size",
        "Batch sizes",
        "Allowed batch size",
        "Capacity",
        "Counts",
        "Retry schedule",
        "Valid",
        "Invalid",
        "Grid",
        "GRID",
        "Microphone",
        "Microphones",
        "Headphones",
    ] {
        for delimiter in [": ", " = "] {
            for separator in [" ", "\t", " / ", ", ", "; ", ".", ":"] {
                for values in [
                    "128 16 1024",
                    "1024 2048 4096 8192",
                    "128 256 1024",
                    "200 201 429",
                ] {
                    let text = format!(
                        "{label}{delimiter}{}; retry.",
                        values.replace(' ', separator)
                    );
                    for input in spellings(&text) {
                        for classify in CLASSIFIERS {
                            assert_eq!(local(classify, &input), input);
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn card_groupings_require_a_luhn_checksum() {
    for (valid, invalid) in [
        ("4242424242424242", "4242424242424243"),
        ("378282246310005", "378282246310006"),
        ("4000000000006", "4000000000007"),
        ("4000000000000000006", "4000000000000000007"),
    ] {
        for width in [1, 2, 3, 4, 5, 6] {
            for separator in [" ", "\t", " / ", "-"] {
                for zero in ['0', '٠', '०', '০'] {
                    for (number, masked) in [(valid, true), (invalid, false)] {
                        let value = number
                            .as_bytes()
                            .chunks(width)
                            .map(|part| std::str::from_utf8(part).expect("digits"))
                            .collect::<Vec<_>>()
                            .join(separator)
                            .chars()
                            .map(|ch| {
                                if let Some(digit) = ch.to_digit(10) {
                                    char::from_u32(u32::from(zero) + digit)
                                        .expect("decimal alphabet")
                                } else {
                                    ch
                                }
                            })
                            .collect::<String>();
                        for (raw, hidden) in spellings(&format!("Counts: {value}; retry."))
                            .into_iter()
                            .zip(spellings(&value))
                        {
                            for classify in CLASSIFIERS {
                                let actual = local(classify, &raw);
                                if masked {
                                    assert!(!actual.contains(&hidden), "{raw}: {actual}");
                                } else {
                                    assert_eq!(actual, raw);
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn explicit_phone_id_and_long_number_formats_remain_masked() {
    for uri in [
        "https://rust-lang.github.io/rust-clippy/rust-1.95.0/index.html#needless_borrow",
        "https：／／rust-lang.github.io/rust-clippy/rust-1.95.0/index.html#needless_borrow",
    ] {
        assert!(haider_tools::redact_output_text(uri).contains("[REDACTED"));
    }
    for text in [
        "Phone: 202 555 0148",
        "Phone: 202,555,0148",
        "Personal ID: 372,84,9615",
        "Contact numbers: 202 / 555 / 0148",
        "Personal ID: 372 84 9615",
        "user.ID: 372 84 9615",
        "user‿ID: 372 84 9615",
        "SocialSecurityNumber: 372 84 9615",
        "ID field: 372 84 9615",
        "Phone field: 123 456 789",
        "Diagnostic 372-84-9615",
        "Counts: ٣٧٢-٨٤-٩٦١٥",
        "Counts: ३७२-८४-९६१५",
        "Diagnostic +1 202 555 0148",
        "Diagnostic (202) 555-0148",
        "Diagnostic (05121) 123456",
        "Diagnostic (44 20) 1234 5678",
        "Identifier 4123 6789 4521 6738",
        "Diagnostic 1234567",
        "Project T12:34:56.123+03:60 rejected",
        "Project 2026-02-30 12:34:56.123 rejected",
        "Project 12:34:56.123+03:60 rejected",
        "Counts: 1234567 2345678",
        "Counts: 1234567, 2345678",
        "Diagnostic 1-1234567",
    ] {
        for input in spellings(text) {
            for classify in CLASSIFIERS {
                assert!(local(classify, &input).contains("[REDACTED"), "{input}");
            }
        }
    }
    for (input, hidden) in spellings("Codes: 200, 201, 202, 1234567 denied")
        .into_iter()
        .zip(spellings("1234567"))
    {
        for classify in CLASSIFIERS {
            assert_eq!(
                local(classify, &input),
                input.replace(&hidden, "[REDACTED:high_entropy]")
            );
        }
    }
    for text in [
        // Compact suffixes do not begin a new Unicode word.
        "userId: 372 84 9615",
        "customerID: 372 84 9615",
        "HTTPId: 372 84 9615",
        "用户ID: 372 84 9615",
        "customerPhone: 123 456 789",
        "Diagnostic 4242 4242 4242 4243; retry.",
        "Diagnostic 4242-4242-4242-4243; retry.",
        "Diagnostic: 202.555.0148; retry.",
        "Diagnostic: 202-555-0148; retry.",
        "Diagnostic: 372.84.9615; retry.",
        "Counts: 12:-34-5678; retry.",
        "Counts: 123-4:-5678; retry.",
        "Counts: 123--45-6789; retry.",
        "2026-11-01T12:34:56Z request failed",
        "Project T12:34:56.123+03:30 rejected",
        "Project 2026-02-28 12:34:56.123 rejected",
        "Project 12:34:56.123+03:30 rejected",
        ".finish_usage_reset_approval(",
        "Model publishers/anthropic/models/claude-opus-4@20250514 failed.",
        "Model publishers/anthropic/models/claude-opus-4@20250514, 200 failed.",
        "Length: 1048576, 2000000",
        "Denied job00000000_token rejected; retry.",
        "Expected a string with maximum length 1048576, but got a string with length 2000000 instead.",
        "Image size 8259148 bytes exceeds the limit.",
        "Stack trace:\n   at com.example.verylongnamespace.ServiceClient.performOperation(Client.java:88)",
        "at ProviderResponse.requestauthorization (provider.py:42)",
        "at ProviderResponse.characterization (provider.py:42)",
        "process_exec_output_redaction_v2",
        "worker::g1_todo_runtime_tests::child_tool_pack_excludes_root_authority_tools",
    ] {
        for input in spellings(text) {
            for classify in CLASSIFIERS {
                assert_eq!(local(classify, &input), input);
            }
        }
    }
}

#[test]
fn astra_round10_identifier_and_number_list_corpora() {
    for corpus in [
        include_str!("corpus/astra_round10/round3-corpus.jsonl"),
        include_str!("corpus/astra_round10/supplement-corpus.jsonl"),
    ] {
        for line in corpus.split('\n').filter(|line| !line.is_empty()) {
            let row: serde_json::Value = serde_json::from_str(line).expect("fixture");
            if !matches!(
                row["group"].as_str().expect("group"),
                "source-valid"
                    | "source-r2-derived"
                    | "source-keep"
                    | "operational-list"
                    | "number-keep"
                    | "source-value"
                    | "source-length"
            ) {
                continue;
            }
            let input = row["input"].as_str().expect("input");
            for classify in CLASSIFIERS {
                let actual = local(classify, input);
                if let Some(expected) = row["expected"].as_str() {
                    let expected = haider_protocol::error::neutralize_local_text(expected);
                    assert_eq!(actual, expected, "{}", row["id"]);
                } else {
                    let hidden = row["secret"].as_str().expect("secret");
                    assert!(!actual.contains(hidden), "{}: {actual}", row["id"]);
                }
            }
        }
    }
}
