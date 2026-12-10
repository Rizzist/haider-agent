#![allow(clippy::expect_used)]
//! Astra's synthetic corpus is preserved byte for byte. The additional matrix
//! covers the unified address grammar and the six round-8 family boundaries.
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
    let result = std::panic::catch_unwind(|| classify(403, None, body.as_bytes()));
    assert!(result.is_ok(), "classification must complete: {input}");
    let error = result.expect("classification completed");
    error
        .provider_raw_detail
        .unwrap_or(error.presentation.detail)
}
fn spellings(input: &str) -> [String; 6] {
    let percent = |extra: &[u8]| {
        input
            .bytes()
            .map(|byte| {
                if (byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~'))
                    && !extra.contains(&byte)
                {
                    char::from(byte).to_string()
                } else {
                    format!("%{byte:02X}")
                }
            })
            .collect()
    };
    [
        input.to_owned(),
        input
            .chars()
            .map(|ch| format!("\\u{:04x}", u32::from(ch)))
            .collect(),
        input.bytes().map(|byte| format!("%{byte:02X}")).collect(),
        percent(&[]),
        percent(b"h"),
        percent(b"htps"),
    ]
}
#[test]
fn astra_round8_corpus() {
    let weak_ids = [
        "request-id-length-129",
        "request-id-length-132",
        "request-id-length-180",
    ];
    for line in include_str!("fixtures/astra_round8/corpus.jsonl").lines() {
        let row: serde_json::Value = serde_json::from_str(line).expect("fixture");
        let id = row["id"].as_str().expect("id");
        let input = row["input"].as_str().expect("input");
        // Round 10 requires an explicit phone/ID format or a card checksum.
        // These unlabelled 3-3-3 groups satisfy none of those definitions.
        let short_groups = row["group"] == "long-number"
            && row["secret"].as_str().is_some_and(|value| {
                value
                    .split('-')
                    .map(|part| {
                        part.bytes()
                            .all(|byte| byte.is_ascii_digit())
                            .then_some(part.len())
                    })
                    .eq([Some(3), Some(3), Some(3)])
            });
        for classify in CLASSIFIERS {
            let actual = local(classify, input);
            if short_groups {
                assert_eq!(actual, input, "{id}: round-10 number definition");
            }
            if let Some(expected) = row["expected"].as_str() {
                assert_eq!(actual, expected, "{id}");
            }
            if !weak_ids.contains(&id)
                && !short_groups
                && let Some(secret) = row["secret"].as_str()
            {
                assert!(!actual.contains(secret), "{id}: {actual}");
            }
        }
    }
}
#[test]
fn round8_scheme_whitespace_and_shape() {
    for scheme in ["Token", "Bearer", "Basic"] {
        for separator in [
            " ",
            "  ",
            "\t",
            " \t",
            "\n",
            "\r\n",
            "\u{a0}\u{a0}",
            "\u{2003}\u{2003}",
            "\u{2028}\u{2029}",
        ] {
            for value in [
                "Qr6Nonce9",
                "MyAppConvertToDictionaryValue",
                "&EffectClass::UsageResetApply",
                "&**EffectClass::UsageResetApply",
                "CaféRuntime.NetworkAuthenticationException",
                "CaféRuntimeNetworkAuthenticationException",
                "ΔοκιμήRuntime.NetworkAuthenticationException",
                "ΔοκιμήRuntimeNetworkAuthenticationException",
                "dXNlcjpwYXNz",
                "https://docs.synthetic.example/public",
                "publishers/anthropic/models/claude-opus-4@20250514",
                "packages/client-runtime-network@next.canary",
                "source=packages/client-runtime-network@next.canary",
            ] {
                let input = format!("Denied {scheme}{separator}{value}; retry.");
                for classify in CLASSIFIERS {
                    assert!(!local(classify, &input).contains(value), "{input}");
                }
            }
            for value in ["expired", "realm", "abc", "lowercase"] {
                let input = format!("Denied {scheme}{separator}{value}; retry.");
                for classify in CLASSIFIERS {
                    assert!(local(classify, &input).contains(value), "{input}");
                }
            }
        }
    }
}
#[test]
fn round8_exceptions_own_whole_atoms() {
    for input in [
        "request_id=req_K8vQ2zP9mX4tR7cN6sD3hL5wF0jB1aY8",
        "request_id:req_K8vQ2zP9mX4tR7cN6sD3hL5wF0jB1aY8",
        "model:claude-opus-4-1-20250805",
        "at Object.<anonymous> (/app/node_modules/@anthropic-ai/sdk/core.js:123:45)",
        "at Dispatch (/workspace/packages/@quill-public/client/src/index.ts:12:3)",
        "Request req_K8vQ2zP9mX4tR7cN6sD3hL5wF0jB1aY8... failed.",
        "Contact CaféRuntime.NetworkAuthenticationException at api.example.com",
        "Contact Cafe\u{301}Runtime.NetworkAuthenticationException at api.example.com",
        "Source CaféRuntimeNetworkAuthenticationException failed.",
        "Source ÜbersetzungRuntime.NetworkAuthenticationException failed.",
        "Source ΔοκιμήRuntime.NetworkAuthenticationException failed.",
        "Source 模块Runtime.NetworkAuthenticationException failed.",
        "Pattern &EffectClass::UsageResetApply is not covered.",
        "Pattern &&EffectClass::UsageResetApply is not covered.",
        "Pattern *EffectClass::UsageResetApply is not covered.",
        "Pattern &**EffectClass::UsageResetApply is not covered.",
        "Pattern &CaféRuntime.NetworkAuthenticationException is not covered.",
        "Source CaféRuntime.NetworkAuthenticationException१२३४ failed.",
        "Model publishers/anthropic/models/claude-opus-4@20250514 failed.",
        "Package packages/@quill-public/client-runtime-network@next.canary failed.",
        "Package (packages/@quill-public/client-runtime-network@next.canary) failed.",
        "Package packages/client-runtime-network@1.2.3-alpha.beta failed.",
        "source=packages/@quill-public/client-runtime-network@next.canary",
        "source=packages/client-runtime-network@next.canary",
        "build.source=packages/client-runtime-network@next.canary",
        "πηγή=packages/client-runtime-network@next.canary",
        "Request pkg@1.0.0-alpha.beta failed.",
        "Request gpt-4o@azure.openai failed.",
        "Request @quill/node@next.canary failed.",
        r"Package C:\workspace\packages\@quill-public\client-runtime-network@next.canary failed.",
        "Package releases/public-runtime-network-package@v1.2.3-beta.2 failed.",
        "Package registry.io/docs/app@latest failed.",
    ] {
        for spelling in [
            input.to_owned(),
            input
                .chars()
                .map(|ch| format!("\\u{:04x}", u32::from(ch)))
                .collect(),
            input.bytes().map(|byte| format!("%{byte:02X}")).collect(),
        ] {
            for classify in CLASSIFIERS {
                assert_eq!(local(classify, &spelling), spelling);
            }
        }
    }
    for prefix in [
        "&EffectClass::UsageResetApply",
        "&&EffectClass::UsageResetApply",
        "*EffectClass::UsageResetApply",
        "&**EffectClass::UsageResetApply",
        "&CaféRuntime.NetworkAuthenticationException",
        "pkg@1.0.0-alpha.beta",
        "gpt-4o@azure.openai",
        "packages/@quill-public/client-runtime-network@next.canary",
        "@quill/node@next.canary",
    ] {
        for suffix in [
            "!QvBlue7x",
            ".:QvBlue7x",
            "\u{301}QvBlue7x",
            "\u{338}QvBlue7x",
            "\u{20e3}QvBlue7x",
            "\u{3099}QvBlue7x",
            "!QvBlue7x!reader@synthetic.example",
        ] {
            let input = format!("Request {prefix}{suffix} failed.");
            for (encoding, spelling) in spellings(&input).into_iter().enumerate() {
                for classify in CLASSIFIERS {
                    let output = local(classify, &spelling);
                    for value in [prefix, "QvBlue7x", "reader@synthetic.example"] {
                        assert!(!output.contains(value), "{input}: {output}");
                        assert!(
                            !output.contains(&spellings(value)[encoding]),
                            "{input}: {output}"
                        );
                    }
                }
            }
        }
        let route = haider_provider::OPENAI_OAUTH_USAGE_URL;
        for join in ["", ".."] {
            let input = format!("Request {prefix}!QvBlue7x{join}{route} failed.");
            for (encoding, spelling) in spellings(&input).into_iter().enumerate() {
                for classify in CLASSIFIERS {
                    let output = local(classify, &spelling);
                    assert!(!output.contains("QvBlue7x"), "{input}: {output}");
                    assert!(
                        !output.contains(&spellings("QvBlue7x")[encoding]),
                        "{input}: {output}"
                    );
                    assert!(
                        output.contains(&spellings(route)[encoding]),
                        "{input}: {output}"
                    );
                    // A complete prose encoding layer keeps its ordinary
                    // suffix distinct from the URI's original token.
                    if encoding <= 3 {
                        assert!(
                            output.ends_with(&spellings(" failed.")[encoding]),
                            "{input}: {output}"
                        );
                    }
                }
            }
        }
    }
    // The second address can extend past the first atom through its at/dot
    // separators. Both grammars must see the original text before replacement.
    for address in [
        "r(at)synthetic(dot)example",
        "r (at) synthetic (dot) example",
        "r at synthetic dot example",
        "r-at-synthetic-dot-example",
    ] {
        let input = format!("Request @s/n@next.canary!QvBlue7x!{address} failed.");
        for (encoding, spelling) in spellings(&input).into_iter().enumerate() {
            for classify in CLASSIFIERS {
                let output = local(classify, &spelling);
                for value in ["QvBlue7x", "synthetic", "example"] {
                    assert!(!output.contains(value), "{input}: {output}");
                    assert!(
                        !output.contains(&spellings(value)[encoding]),
                        "{input}: {output}"
                    );
                }
            }
        }
    }
    for input in [
        "email=packages/@quill-public/client-runtime-network@next.canary",
        "email:packages/@quill-public/client-runtime-network@next.canary",
        "contact_email = packages/@quill-public/client-runtime-network@next.canary",
        "contact.email=packages/client-runtime-network@next.canary",
        "contact:email=packages/client-runtime-network@next.canary",
        "contact.email=packages/@quill-public/client-runtime-network@next.canary",
        "contact:email=packages/@quill-public/client-runtime-network@next.canary",
        "Contact packages/@quill-public/robin.quill@next.canary",
        "Contact packages/@quill-public/client-runtime-network@synthetic.example",
        "Contact packages/@quill-public/client-runtime-network@next.canary/extra",
        "Contact packages/@quill-public/client-runtime-network@next.canary\u{301}QvBlue7x",
        "Contact packages/@quill-public/client-runtime-network@next.canary!QvBlue7x",
        "Contact packages/@quill-public/client-runtime-network@next.canary.QvBlue7x",
    ] {
        for spelling in [
            input.to_owned(),
            input
                .chars()
                .map(|ch| format!("\\u{:04x}", u32::from(ch)))
                .collect(),
            input.bytes().map(|byte| format!("%{byte:02X}")).collect(),
        ] {
            for classify in CLASSIFIERS {
                let output = local(classify, &spelling);
                assert_ne!(output, spelling, "{input}");
                assert!(output.contains("[email redacted]"), "{input}: {output}");
                assert!(!output.contains("@next.canary"), "{input}: {output}");
            }
        }
    }
    for prefix in [
        "req_K8vQ2zP9mX4tR7cN6sD3hL5wF0jB1aY8",
        "MyAppConvertToDictionaryValue",
        "&EffectClass::UsageResetApply",
        "&**EffectClass::UsageResetApply",
        "&CaféRuntime.NetworkAuthenticationException",
        "CaféRuntime.NetworkAuthenticationException",
        "ΔοκιμήRuntime.NetworkAuthenticationException",
    ] {
        for suffix in [
            "\u{301}QvBlue7x",
            "\u{338}QvBlue7x",
            "\u{20e3}QvBlue7x",
            "\u{3099}QvBlue7x",
            "!QvBlue7x",
            "=QvBlue7x",
            "..QvBlue7x",
            ".:QvBlue7x",
            "::QvBlue7x",
            "\u{1f7e6}QvBlue7x",
            "१२३४५",
            "RχTåRχTåRχTå",
        ] {
            let value = format!("{prefix}{suffix}");
            for classify in CLASSIFIERS {
                assert_eq!(
                    local(classify, &format!("Request {value} failed.")),
                    "Request [REDACTED:high_entropy] failed.",
                    "{value}"
                );
            }
        }
        let route = haider_provider::OPENAI_OAUTH_USAGE_URL;
        let input = format!("Request {prefix}..{route} failed.");
        for classify in CLASSIFIERS {
            let output = local(classify, &input);
            assert!(!output.contains(prefix), "{input} -> {output}");
            assert!(output.contains(route), "{input} -> {output}");
        }
    }
    let overlong = format!("{}EffectClass::UsageResetApply", "&".repeat(104));
    for (encoding, spelling) in spellings(&overlong).into_iter().enumerate() {
        for classify in CLASSIFIERS {
            let output = local(classify, &spelling);
            assert!(
                output.contains("[REDACTED:high_entropy]"),
                "{spelling}: {output}"
            );
            assert!(
                !output.contains(&spellings("EffectClass::UsageResetApply")[encoding]),
                "{spelling}: {output}"
            );
        }
    }
    // Formatting controls are removed before matching. A complete resulting
    // public ID is a valid control; a source word with an opaque tail is not.
    let request = "req_K8vQ2zP9mX4tR7cN6sD3hL5wF0jB1aY8";
    for resource in [
        "publishers/anthropic/models/claude-opus-4@20250514",
        "packages/@quill-public/client-runtime-network@next.canary",
    ] {
        for suffix in ["\u{301}QvBlue7x", "!QvBlue7x", ".:QvBlue7x", "QvBlue7x"] {
            for classify in CLASSIFIERS {
                let input = format!("Request {resource}{suffix} failed.");
                let output = local(classify, &input);
                assert!(!output.contains(resource), "{input}: {output}");
                assert!(!output.contains("QvBlue7x"), "{input}: {output}");
            }
        }
    }
    for control in ['\u{200b}', '\u{200c}', '\u{200d}', '\u{2060}', '\u{feff}'] {
        for classify in CLASSIFIERS {
            assert_eq!(
                local(
                    classify,
                    &format!("Request {request}{control}QvBlue7x failed.")
                ),
                format!("Request {request}QvBlue7x failed.")
            );
            assert_eq!(
                local(
                    classify,
                    &format!("Request MyAppConvertToDictionaryValue{control}QvBlue7x failed.")
                ),
                "Request [REDACTED:high_entropy] failed."
            );
        }
    }
}
#[test]
fn round8_dictionary_compounds_are_prose() {
    for label in ["key", "auth", "password", "credential"] {
        for value in [
            "rate-limited",
            "read-only",
            "not-found",
            "not-supported",
            "temporarily-unavailable",
            "access-denied",
            "refresh-required",
            "absent-mindedness",
        ] {
            for dash in [
                "-", "\u{2010}", "\u{2011}", "\u{2012}", "\u{2013}", "\u{2014}", "\u{2015}",
                "\u{fe58}", "\u{fe63}", "\u{ff0d}",
            ] {
                let value = value.replace('-', dash);
                for spelling in [
                    value.clone(),
                    value
                        .chars()
                        .map(|ch| format!("\\u{:04x}", u32::from(ch)))
                        .collect(),
                    value.bytes().map(|byte| format!("%{byte:02X}")).collect(),
                ] {
                    let input = format!("{label} is {spelling}; retry.");
                    for classify in CLASSIFIERS {
                        assert_eq!(local(classify, &input), input);
                    }
                }
            }
        }
        for dash in ["-", "\u{2010}", "\u{2011}", "\u{2013}", "\u{2014}"] {
            let value = format!("Qr8Nonce9{dash}Zp7Mixed4");
            let input = format!("{label} is {value}; retry.");
            for classify in CLASSIFIERS {
                assert!(!local(classify, &input).contains(&value), "{input}");
            }
        }
    }
}
#[test]
fn round8_numeric_atoms() {
    for input in [
        "HTTP statuses: 200, 201, 202",
        "Backoff steps: 100 / 200 / 300 ms",
        "Codes: 429 500 503 504",
        "Counts: 100; 200; 300",
        "Counts: 12 345 6789",
        "Counts: 10 / 200 / 3000",
        "Codes: 1234 / 5678 / 9012",
        "Elapsed: +123456.789s",
        "Backoff steps: 100 \u{2212} 200 \u{2212} 300 ms",
    ] {
        for classify in CLASSIFIERS {
            assert_eq!(local(classify, input), input);
        }
    }
    for value in [
        "123456789",
        "123-456-789",
        "123 45 6789",
        "123/45/6789",
        "123 456 7890",
        "123\t456\t7890",
        "123\n456\n7890",
        "123\u{a0}456\u{a0}7890",
        "123\u{2003}456\u{2003}7890",
        "123/456/7890",
        "123 / 456 / 7890",
        "123 - 456 - 7890",
        "123-456 7890",
        "999 123-456 7890",
        "1234 5678 9012 3456",
        "1234\t5678\t9012\t3456",
        "1234\n5678\n9012\n3456",
        "1234/5678/9012/3456",
        "1234 - 5678 - 9012 - 3456",
        "1234-5678 9012 3456",
        "1234 5678 90123",
        "1234 567890 1234",
        "1234 5678 9012 3456 789",
    ] {
        for classify in CLASSIFIERS {
            assert_eq!(
                local(classify, &format!("Identifier {value} denied")),
                "Identifier [REDACTED:high_entropy] denied",
                "{value}"
            );
        }
    }
    for value in [
        "+99 12 3456 7890",
        "+99/12/3456/7890",
        "+999 (12) 3456 7890",
    ] {
        for classify in CLASSIFIERS {
            assert_eq!(
                local(
                    classify,
                    &format!("Identifier {value}, 200, 201, 202 denied")
                ),
                "Identifier +[REDACTED:high_entropy], 200, 201, 202 denied"
            );
        }
    }
    for classify in CLASSIFIERS {
        assert_eq!(
            local(classify, "Codes: 200, 201, 202, 1234 567890 1234 denied"),
            "Codes: 200, 201, 202, 1234 567890 1234 denied"
        );
    }
    for dash in [
        "-", "\u{2010}", "\u{2011}", "\u{2012}", "\u{2013}", "\u{2014}", "\u{2015}", "\u{fe58}",
        "\u{fe63}", "\u{ff0d}",
    ] {
        for value in [
            "123-45-6789",
            "123-456-789",
            "123-456-7890",
            "1234-5678-9012-3456",
        ] {
            let value = value.replace('-', dash);
            for spelling in [
                value.clone(),
                value
                    .chars()
                    .map(|ch| format!("\\u{:04x}", u32::from(ch)))
                    .collect(),
                value.bytes().map(|byte| format!("%{byte:02X}")).collect(),
            ] {
                let input = format!("Identifier {spelling} denied");
                for classify in CLASSIFIERS {
                    assert_eq!(
                        local(classify, &input),
                        "Identifier [REDACTED:high_entropy] denied"
                    );
                }
            }
        }
        let value = "+999 (12) 3456-7890".replace('-', dash);
        for classify in CLASSIFIERS {
            assert_eq!(
                local(classify, &format!("Identifier {value} denied")),
                "Identifier +[REDACTED:high_entropy] denied"
            );
        }
    }
}
#[test]
fn round8_public_routes_keep_original_spelling() {
    // A literal marker between encoded prose spacing and an escaped URI does
    // not create a sentence boundary inside that URI's original token.
    for encoding in [1, 2] {
        for marker in ["%", "&", "％", "\\"] {
            if encoding == 1 && marker == "\\" {
                continue; // C decoding consumes this extra quoting layer.
            }
            let input = format!(
                "{}{}{}",
                spellings("Denied ")[encoding],
                marker,
                spellings("https://files.example.com/path Uv4n5p")[encoding]
            );
            for classify in CLASSIFIERS {
                let output = local(classify, &input);
                assert!(
                    !output.contains(&spellings("Uv4n5p")[encoding]),
                    "{input}: {output}"
                );
            }
        }
    }
    for url in [
        haider_provider::OPENAI_OAUTH_USAGE_URL,
        haider_provider::OPENAI_OAUTH_RESET_CREDITS_URL,
        haider_provider::OPENAI_OAUTH_RESET_CONSUME_URL,
        haider_provider::ANTHROPIC_OAUTH_USAGE_URL,
        haider_provider::KIMI_OAUTH_USAGE_URL,
        haider_provider::UsageMeterEndpoint::GrokOauth.url(),
        haider_provider::ANTHROPIC_OAUTH_PROFILE_URL,
    ] {
        for continuation in [" Uv4n5p", "\"Uv4n5p", "'Uv4n5p", "<Uv4n5p", ">Uv4n5p"] {
            for encoding in 1..6 {
                // Literal outer spacing provides no encoded prose layer. The
                // URI owns its escaped continuation, including a short value.
                let input = format!(
                    "Denied {}",
                    spellings(&format!("{url}{continuation}"))[encoding]
                );
                for classify in CLASSIFIERS {
                    let output = local(classify, &input);
                    assert!(
                        output.contains(&spellings(url)[encoding]),
                        "{input}: {output}"
                    );
                    assert!(
                        !output.contains(&spellings("Uv4n5p")[encoding]),
                        "{input}: {output}"
                    );
                }
            }
        }
        let private = "!$%".repeat(40);
        let input = format!("Endpoint \"{private} {url}\" unavailable.");
        for classify in CLASSIFIERS {
            let output = local(classify, &input);
            assert!(!output.contains(&private), "{output}");
            assert!(output.contains(url), "{output}");
        }
        for value in [
            url.to_owned(),
            url.replacen("https://", "HTTPS://", 1),
            url.trim_start_matches("https://").to_owned(),
            url.replace('/', "\\/"),
            url.bytes().map(|byte| format!("%{byte:02X}")).collect(),
        ] {
            for input in [
                format!("Provider endpoint \"{value}\" unavailable."),
                format!("Provider endpoint \"({value})\" unavailable."),
                format!("Provider endpoint \"[{value}]\" unavailable."),
                format!("error sending request for url ({value}): timeout"),
            ] {
                for classify in CLASSIFIERS {
                    assert_eq!(local(classify, &input), input, "{input}");
                }
            }
        }
    }
}
#[test]
fn round8_address_forms_share_one_dot_grammar() {
    for (input, expected) in [
        (
            "Email a@synthetic.example Robin Quill at alternate dot example.",
            "Email [email redacted] [email redacted].",
        ),
        (
            "Email a@synthetic.example at docs.example.com.",
            "Email [email redacted] at docs.example.com.",
        ),
    ] {
        for (encoding, spelling) in spellings(input).into_iter().enumerate() {
            let expected = expected
                .split("[email redacted]")
                .map(|part| spellings(part)[encoding].clone())
                .collect::<Vec<_>>()
                .join("[email redacted]");
            for classify in CLASSIFIERS {
                assert_eq!(local(classify, &spelling), expected, "{input}");
            }
        }
    }
    for line in include_str!("fixtures/astra_round8/address_extensions.jsonl").lines() {
        let row: serde_json::Value = serde_json::from_str(line).expect("fixture");
        let input = row["input"].as_str().expect("input");
        for classify in CLASSIFIERS {
            assert_eq!(
                local(classify, input),
                "Email [email redacted]; retry.",
                "{input}"
            );
        }
    }
}

// Historical public-API class proof promoted to a committed regression.
#[test]
fn low_entropy_numeric_credential_names_obey_the_prose_digit_threshold() {
    for digit in ['0', '1', '9'] {
        for prefix in ["job", "worker"] {
            for field in ["token", "password", "auth", "secret"] {
                for length in [8, 9, 12] {
                    let digits = digit.to_string().repeat(length);
                    let input = format!("Denied {prefix}{digits}_{field} rejected; retry.");
                    for classify in CLASSIFIERS {
                        let output = local(classify, &input);
                        if length < 9 {
                            assert_eq!(output, input, "{input}");
                        } else {
                            assert!(!output.contains(&digits), "{input} -> {output}");
                            assert!(output.contains("[REDACTED"), "{input} -> {output}");
                        }
                    }
                }
            }
        }
    }
}
