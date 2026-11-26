#![allow(clippy::expect_used)]
//! Round-6 canonical boundary: all examples use synthetic values, replayed
//! through real provider classifiers rather than private regex helpers.

use haider_provider::{
    ProviderError, replay_anthropic_http_error, replay_gemini_http_error, replay_openai_http_error,
};

type Classifier = fn(u16, Option<&str>, &[u8]) -> ProviderError;
const CLASSIFIERS: [Classifier; 3] = [
    replay_anthropic_http_error,
    replay_gemini_http_error,
    replay_openai_http_error,
];
const MAIL_FIELDS: [&str; 16] = [
    "email",
    "mail",
    "contact",
    "e-mail",
    "mailbox",
    "email_address",
    "user_email",
    "contact_email",
    "emailAddress",
    "userEmail",
    "contactEmail",
    "e_mail",
    "email-address",
    "user-email",
    "contact-email",
    "EMAIL_ADDRESS",
];

fn local(classify: Classifier, text: &str) -> String {
    let body = serde_json::json!({"error":{"type":"permission_error","message":text}}).to_string();
    let error = classify(403, None, body.as_bytes());
    let mut shareable = error.presentation.clone();
    shareable.strip_local_only();
    assert!(
        !serde_json::to_string(&shareable)
            .expect("json")
            .contains("provider_raw_detail")
    );
    error
        .provider_raw_detail
        .unwrap_or(error.presentation.detail)
}

/// These fixture values contain a URI and therefore have credential shape.
/// R8 F1 makes scheme context own that whole value, without URI shielding.
fn scheme_uri_expectation(label: &str, value: &str, truncated: bool) -> Option<String> {
    if !matches!(
        label,
        "Token " | "Bearer " | "Basic " | "Authorization: Bearer "
    ) {
        return None;
    }
    let quote = if value.starts_with('"') {
        "\""
    } else if value.starts_with('\'') {
        "'"
    } else {
        ""
    };
    let suffix = if truncated { "" } else { "; please wait." };
    Some(format!(
        "Denied {label}{quote}[REDACTED:high_entropy]{quote}{suffix}"
    ))
}

#[test]
fn canonical_mail_spans_replace_the_original_encoding() {
    for (input, wanted) in [
        (
            "Contact robin at synthetic dot com",
            "Contact [email redacted]",
        ),
        ("robin at synthetic dot com", "[email redacted]"),
    ] {
        for classify in CLASSIFIERS {
            assert_eq!(local(classify, input), wanted, "{input}");
        }
    }
    // Weak contact instructions at source-like locators stay diagnostics;
    // declared mail fields and spelled domains supply address evidence.
    for host in [
        "utils.py",
        "handler.rs",
        "module.py",
        "main.rs",
        "lib.cc",
        "synthetic.rs",
        "synthetic.py",
    ] {
        for name in ["qe5", "worker3", "pre_post", "report.pdf", "WEIRD_FAILURE"] {
            let input = format!("Contact {name} at {host}");
            let declared = format!("contact = {name} at {host}");
            for classify in CLASSIFIERS {
                assert_eq!(local(classify, &input), input, "{input}");
                assert_eq!(
                    local(classify, &declared),
                    "contact = [email redacted]",
                    "{declared}"
                );
            }
        }
    }
    for endpoint in ["help", "support", "status", "docs"] {
        for name in ["support", "admin", "worker3", "WEIRD_FAILURE"] {
            let input = format!("Contact {name} at {endpoint}.synthetic.example");
            for classify in CLASSIFIERS {
                assert_eq!(local(classify, &input), input, "{input}");
                for field in ["Email ", "contact: "] {
                    let declared = format!("{field}{name} at {endpoint}.synthetic.example");
                    assert_eq!(
                        local(classify, &declared),
                        format!("{field}[email redacted]"),
                        "{declared}"
                    );
                }
            }
        }
    }
    for tld in ["rs", "py", "sh", "cc", "md"] {
        for name in ["qe5", "worker3", "pre_post", "report.pdf", "WEIRD_FAILURE"] {
            let input = format!("Contact {name} at synthetic dot {tld}");
            for classify in CLASSIFIERS {
                assert_eq!(
                    local(classify, &input),
                    "Contact [email redacted]",
                    "{input}"
                );
            }
        }
    }
    for field in ["email=", "contact: "] {
        for name in ["a user", "user admin", "email admin", "Contact robin"] {
            let input = format!("{field}{name} at api.synthetic.example");
            for classify in CLASSIFIERS {
                assert_eq!(
                    local(classify, &input),
                    format!("{field}[email redacted]"),
                    "{input}"
                );
            }
        }
    }
    for tld in ["rs", "py", "sh", "cc", "md"] {
        for name in ["pre_post", "worker3", "report.pdf", "WEIRD_FAILURE"] {
            let input = format!("contact = {name} at synthetic.{tld}");
            for classify in CLASSIFIERS {
                assert_eq!(
                    local(classify, &input),
                    "contact = [email redacted]",
                    "{input}"
                );
            }
        }
        for name in ["worker3", "report.pdf", "WEIRD_FAILURE"] {
            let input = format!("Contact {name} at files.synthetic.{tld}");
            for classify in CLASSIFIERS {
                assert_eq!(local(classify, &input), input, "{input}");
            }
        }
    }
    for (input, expected) in [
        ("email=git@github.com", "email=[email redacted]"),
        ("Email: git@github.com", "Email: [email redacted]"),
        (
            r#"{"email":"git@github.com"}"#,
            r#"{"email":"[email redacted]"}"#,
        ),
        ("git@github.com", "git@github.com"),
    ] {
        for classify in CLASSIFIERS {
            assert_eq!(local(classify, input), expected, "{input}");
        }
    }
    for field in MAIL_FIELDS {
        for name in ["robin", "worker3", "report.pdf", "WEIRD_FAILURE"] {
            for separator in ["@", " at "] {
                let value = format!("{name}{separator}api.synthetic.example");
                for input in [
                    format!(r#"{{"{field}":"{value}"}}"#),
                    format!(r#"{{"note":"retry","{field}" : "{value}"}}"#),
                ] {
                    let expected = input.replace(&value, "[email redacted]");
                    for classify in CLASSIFIERS {
                        assert_eq!(local(classify, &input), expected, "{input}");
                    }
                }
            }
        }
    }
    for field in MAIL_FIELDS {
        for assignment in ["=", " = ", ": ", " : "] {
            for name in ["pre_post", "worker3", "report.pdf", "WEIRD_FAILURE"] {
                for host in ["synthetic.example", "api.synthetic.example"] {
                    for at in ["@", " at ", " (at) ", " [at] "] {
                        for context in ["", "Denied "] {
                            let input = format!("{context}{field}{assignment}{name}{at}{host}");
                            for classify in CLASSIFIERS {
                                assert_eq!(
                                    local(classify, &input),
                                    format!("{context}{field}{assignment}[email redacted]"),
                                    "{input}"
                                );
                            }
                        }
                    }
                }
            }
        }
    }
    for field in MAIL_FIELDS {
        for input in [
            format!("{field}=git@github.com"),
            format!(r#"{{"note":"retry","{field}" : "git@github.com"}}"#),
        ] {
            for classify in CLASSIFIERS {
                assert_eq!(
                    local(classify, &input),
                    input.replace("git@github.com", "[email redacted]"),
                    "{input}"
                );
            }
        }
    }
    for field in [
        "%65mailAddress",
        r"\u0065mailAddress",
        "ｅｍａｉｌＡｄｄｒｅｓｓ",
    ] {
        let input = format!("{field}=pre_post at api.synthetic.example");
        for classify in CLASSIFIERS {
            assert_eq!(
                local(classify, &input),
                format!("{field}=[email redacted]"),
                "{input}"
            );
        }
    }
    for cue in ["contact", "CONTACT", "con_tact", "con-tact"] {
        for value in ["worker3 at module.py", "support at help.synthetic.example"] {
            let input = format!("{cue} {value}");
            for classify in CLASSIFIERS {
                assert_eq!(local(classify, &input), input, "{input}");
            }
        }
    }
    for field in ["emailAddressable", "userEmailStatus", "contactEmailPolicy"] {
        let input = format!("{field}=pre_post at api.synthetic.example");
        for classify in CLASSIFIERS {
            assert_eq!(local(classify, &input), input, "{input}");
        }
    }
    for name in [
        "pre_post",
        "worker3",
        "report.pdf",
        "WEIRD_FAILURE",
        "robin",
    ] {
        let input = format!("Contact {name} at synthetic.example");
        for classify in CLASSIFIERS {
            assert_eq!(
                local(classify, &input),
                "Contact [email redacted]",
                "{input}"
            );
        }
    }
    for code in ["WEIRD_FAILURE", "weird_failure", "rate_limit_exceeded"] {
        for endpoint in ["api", "db", "files", "node", "server", "worker", "proxy"] {
            for at in ["at", "AT"] {
                let input = format!("Contact {code} {at} {endpoint}.synthetic.example");
                for classify in CLASSIFIERS {
                    assert_eq!(local(classify, &input), input, "{input}");
                    for cue in ["Email", "Mail"] {
                        let labelled = format!("{cue} {code} {at} {endpoint}.synthetic.example");
                        assert_eq!(
                            local(classify, &labelled),
                            format!("{cue} [email redacted]"),
                            "{labelled}"
                        );
                    }
                }
            }
        }
    }
    for field in [
        "email", "Email", "EMAIL", "mail", "Mail", "contact", "Contact",
    ] {
        for separator in ["@", "(at)", "[at]", r"\x40", "%2540", "&commat;"] {
            let input = format!("{field}=pre_post{separator}synthetic.example");
            for classify in CLASSIFIERS {
                assert_eq!(
                    local(classify, &input),
                    format!("{field}=[email redacted]"),
                    "{input}"
                );
            }
        }
    }
    for noun in ["Value", "value", "Index", "Property"] {
        for verb in ["is", "are", "was", "were"] {
            for gap in [" ", "\t", "\n"] {
                let input = format!("{noun} at index{gap}dot{gap}notation {verb} invalid");
                for classify in CLASSIFIERS {
                    assert_eq!(local(classify, &input), input);
                    for cue in ["Email", "Contact"] {
                        let labelled = format!("{cue} {input}");
                        assert_eq!(
                            local(classify, &labelled),
                            format!("{cue} [email redacted] {verb} invalid"),
                            "{labelled}"
                        );
                    }
                }
            }
        }
    }
    for classify in CLASSIFIERS {
        let input = "qe8 at index dot notation is invalid";
        assert_eq!(local(classify, input), "[email redacted] is invalid");
    }
    for at in [
        "@", "\\x40", "\\u0040", "%40", "%2540", "%252540", "&#64;", "&#x40;", "&#x40", "&commat;",
        "＠",
    ] {
        for domain in [
            "synthetic.example",
            "syn\u{034f}thetic.example",
            "syn\u{fe0f}thetic.example",
            "syn\u{e0020}thetic.example",
            "synthe\u{301}tic.example",
            "syntheq\u{301}tic.example",
        ] {
            let input =
                format!("Denied cafe\u{301}\\u0020for jose\u{301}.qr6mail{at}{domain}; retry.");
            for classify in CLASSIFIERS {
                assert_eq!(
                    local(classify, &input),
                    "Denied cafe\u{301}\\u0020for [email redacted]; retry.",
                    "{input}"
                );
            }
        }
    }
    for at in [r"\\u0040", r"\\x40", r"\u005Cu0040", r"\x5Cx40"] {
        let input = format!(r#"Denied "robin.qr6mail{at}synthetic.example"; retry."#);
        for classify in CLASSIFIERS {
            assert_eq!(
                local(classify, &input),
                r#"Denied "[email redacted]"; retry."#
            );
        }
    }
    for classify in CLASSIFIERS {
        let input = r#"Denied "jose\\xCC\\x81.qr6mail@synthetic.example"; retry."#;
        assert_eq!(
            local(classify, input),
            r#"Denied "[email redacted]"; retry."#
        );
    }
    for prefix in ["%", r"\x", r"\u00"] {
        let encode = |text: &str| {
            text.bytes()
                .map(|byte| format!("{prefix}{byte:02x}"))
                .collect::<String>()
        };
        let input = encode("Denied for robin.qr6mail@synthetic.example; retry.");
        let expected = format!(
            "{}[email redacted]{}",
            encode("Denied for "),
            encode("; retry.")
        );
        for classify in CLASSIFIERS {
            assert_eq!(local(classify, &input), expected, "{input}");
        }
    }
    for address in [
        "robin%2Eqr6mail%2540synthetic%2Eexample",
        "robin.qr6mail (at) synthetic (dot) example",
        "robin.qr6mail [at] synthetic [dot] example",
        "robin.qr6mail at synthetic dot example",
        "robin.qr6mail at synthetic.example (mon-fri 9:00-17:00)",
        "robin.qr6mail at synthetic.example (https://synthetic.example/)",
        "robin.qr6mail at synthetic.example ()",
        "robin.qr6mail at SYNTHETIC.EXAMPLE ()",
        "robin.qr6mail at synthetic.example:25",
        "robin.qr6mail at synthetic.example (notes.rs:12)",
        "robin.quill at synthetic.example",
        "robin.qr6mail at ns.app.call(file.js:word:2)",
        "robin.qr6mail at ns.app.call(file.js:1:2)",
        "robin.qr6mail at mail.sub.synthetic.example(notes.rs:12)",
        r"robin.qr6mail at ns.app.call(C:\source\file.js:12:3)",
        "robin.qr6mail at notes.rs:12oops",
        "robin.qr6mail\u{2028}@\u{2029}synthetic.example",
        "robin.qr6mail\n@\nsynthetic.example",
        r"robin.qr6mail\n@\nsynthetic.example",
        "robin.qr6mail\nat\nsynthetic.example",
        "robin.qr6mail\u{2028}at\u{2029}synthetic.example",
        r"robin.qr6mail\u2028at\u2029synthetic.example",
    ] {
        for classify in CLASSIFIERS {
            let output = local(classify, &format!("Contact {address}"));
            assert!(!output.contains("qr6mail"), "{output}");
        }
    }
    for classify in CLASSIFIERS {
        let input = r#"Contact "robin\"qr6mail"@synthetic.example"#;
        assert_eq!(
            local(classify, input),
            "Contact [email redacted]",
            "{input}"
        );
    }
    // Full local spans include every ASCII atext punctuation character.
    for punct in "!#$%&'*+/=?^_`{|}~-".chars() {
        for separator in [
            "@", "(at)", "[at]", r"\x40", "%2540", "&commat;", " at ", "-at-",
        ] {
            let input = format!("Contact pre{punct}post{separator}synthetic.example");
            for classify in CLASSIFIERS {
                assert_eq!(
                    local(classify, &input),
                    "Contact [email redacted]",
                    "{input}"
                );
            }
        }
    }
    for tld in ["technology", "internal", "рф", "xn--p1ai"] {
        for separator in [" at ", "-at-"] {
            for gap in [" ", "\t", "\n"] {
                let input = format!("Contact qe8{separator}synthetic{gap}dot{gap}{tld}");
                for classify in CLASSIFIERS {
                    assert_eq!(
                        local(classify, &input),
                        "Contact [email redacted]",
                        "{input}"
                    );
                    let bare = format!("jo{separator}synthetic{gap}dot{gap}{tld}");
                    assert_eq!(local(classify, &bare), "[email redacted]", "{bare}");
                }
            }
        }
    }
    for prefix in ["Contact", "Email"] {
        let input = format!("{prefix} value at position dot notation");
        for classify in CLASSIFIERS {
            assert_eq!(
                local(classify, &input),
                format!("{prefix} [email redacted]"),
                "{input}"
            );
        }
    }
    for local_part in ["jo", "robin", "qe8", "value", "Value"] {
        let input = format!("{local_part} at position dot notation");
        for classify in CLASSIFIERS {
            assert_eq!(local(classify, &input), "[email redacted]", "{input}");
        }
    }
    for (input, expected) in [
        ("Email response.py at gmail.com", "Email [email redacted]"),
        ("jo at synthetic dot com", "[email redacted]"),
        ("ROBIN AT SYNTHETIC DOT COM", "[email redacted]"),
        (
            "Contact jo at synthetic dot com",
            "Contact [email redacted]",
        ),
        (
            "Contact ROBIN AT SYNTHETIC DOT COM",
            "Contact [email redacted]",
        ),
        (
            "Email robin quill at synthetic dot example",
            "Email [email redacted]",
        ),
        (
            "Email qorobin at handler.rs:12",
            "Email [email redacted]:12",
        ),
        (
            "Contact qorobin at handler.rs:12",
            "Contact [email redacted]:12",
        ),
        (
            "Contact qe8 at ns.app.call(file.js:1:2)",
            "Contact [email redacted](file.js:1:2)",
        ),
        (
            "Contact qe8\n   at mail.sub.synthetic.example(notes.rs:12)",
            "Contact [email redacted](notes.rs:12)",
        ),
        (
            "qe8 at synthetic.example(file.js:12)",
            "[email redacted](file.js:12)",
        ),
        (
            "qe8 at mail.sub.synthetic.example(notes.rs:12)",
            "[email redacted](notes.rs:12)",
        ),
        (
            "Email robin.qo12 at ns.app.call(file.js:1:2)",
            "Email [email redacted](file.js:1:2)",
        ),
        (
            "Email robin.alex.Exception at synthetic.example",
            "Email [email redacted]",
        ),
        ("Contact worker3 at gmail.com", "Contact [email redacted]"),
        ("Mail gpt4 at synthetic.example", "Mail [email redacted]"),
        (
            "Email WEIRD_FAILURE at synthetic.example",
            "Email [email redacted]",
        ),
        ("Mail Robin Quill at gmail.com", "Mail [email redacted]"),
        (
            "Email account at synthetic.example",
            "Email [email redacted]",
        ),
        ("error at gmail.com", "[email redacted]"),
        (
            "Email account at mail.synthetic.example()",
            "Email [email redacted]()",
        ),
        (
            "Email response.py at synthetic.example (notes.rs:12)",
            "Email [email redacted] (notes.rs:12)",
        ),
    ] {
        for classify in CLASSIFIERS {
            assert_eq!(local(classify, input), expected, "{input}");
        }
    }
}

#[test]
fn explicit_labels_require_secret_shape_and_cover_encodings() {
    // Independent Unicode 17 property rows, including reserved subranges:
    // https://www.unicode.org/Public/17.0.0/ucd/DerivedCoreProperties.txt
    // Exercise canonical labels through real classifiers with a short value
    // that the entropy fallback cannot mask on its own.
    for (first, last) in [
        (0x00ad, 0x00ad),
        (0x034f, 0x034f),
        (0x061c, 0x061c),
        (0x115f, 0x1160),
        (0x17b4, 0x17b5),
        (0x180b, 0x180d),
        (0x180e, 0x180e),
        (0x180f, 0x180f),
        (0x200b, 0x200f),
        (0x202a, 0x202e),
        (0x2060, 0x2064),
        (0x2065, 0x2065),
        (0x2066, 0x206f),
        (0x3164, 0x3164),
        (0xfe00, 0xfe0f),
        (0xfeff, 0xfeff),
        (0xffa0, 0xffa0),
        (0xfff0, 0xfff8),
        (0x1bca0, 0x1bca3),
        (0x1d173, 0x1d17a),
        (0xe0000, 0xe0000),
        (0xe0001, 0xe0001),
        (0xe0002, 0xe001f),
        (0xe0020, 0xe007f),
        (0xe0080, 0xe00ff),
        (0xe0100, 0xe01ef),
        (0xe01f0, 0xe0fff),
    ] {
        for scalar in [first, last] {
            let ignored = char::from_u32(scalar).expect("Unicode test scalar");
            let input = format!("Note a{ignored}b; to{ignored}ken=Qr6Secret8");
            for classify in CLASSIFIERS {
                assert_eq!(
                    local(classify, &input),
                    "Note ab; token=[REDACTED:high_entropy]",
                    "U+{scalar:04X}"
                );
            }
        }
    }
    for classify in CLASSIFIERS {
        let visible = "Note cafe\u{301} 日本語";
        assert_eq!(local(classify, visible), visible);
    }
    for scheme in [
        "Token", "token", "TOKEN", "Bearer", "bearer", "Basic", "basic",
    ] {
        for value in [
            "Qr6Secret8",
            "abc12345",
            "deadbeef",
            "DEADBEEF",
            "YWJjOjEyMw==",
            "RequestLimit",
        ] {
            for prefix in ["", "Authorization: ", "Authorization: Token ", "Rejected "] {
                for classify in CLASSIFIERS {
                    let input = format!("{prefix}{scheme} {value}; retry.");
                    assert_eq!(
                        local(classify, &input),
                        format!("{prefix}{scheme} [REDACTED:high_entropy]; retry."),
                        "{input}"
                    );
                }
            }
        }
        for value in [
            "abc",
            "realm",
            "expired",
            "rejected",
            "invalid",
            "lowercaseword",
        ] {
            let input = format!("Rejected {scheme} {value}; retry.");
            for classify in CLASSIFIERS {
                assert_eq!(local(classify, &input), input, "{input}");
            }
        }
    }
    for input in ["token is invalid", "API key=abc", "Invalid key Qr6Secret8"] {
        for classify in CLASSIFIERS {
            assert_eq!(local(classify, input), input);
        }
    }
    for label in [
        "key",
        "keys",
        "token",
        "tokens",
        "secret",
        "secrets",
        "password",
        "passwords",
        "credential",
        "credentials",
        "auth",
        "auths",
        "bearer",
        "bearers",
        "api_key",
        "x-api-key",
        "x_api_key",
        "access_token",
        "refresh_token",
        "client_secret",
        "secret_key",
        "secret-key",
        "private_key",
    ] {
        for separator in ["=", ": ", " is "] {
            for classify in CLASSIFIERS {
                let input = format!("Rejected {label}{separator}Qr6Secret8 for request");
                let output = local(classify, &input);
                assert!(!output.contains("Qr6Secret8"), "{input}: {output}");
                assert!(output.ends_with(" for request"), "{output}");
            }
        }
    }
    for classify in CLASSIFIERS {
        let key = "sk-ant-api03-AbCdEfGhIj\u{200b}KlMnOpQrStUvWxYz0123456789AbCdEfGhIjKl";
        let output = local(classify, &format!("Denied {key} for request"));
        assert!(
            !output.contains("AbCdEfGh") && !output.contains("0123456789"),
            "{output}"
        );
        // Round-8 shape ruling: dictionary-word compounds are prose even in
        // scheme context; lack of whole-word registry membership is no secret.
        let input = "Credential Authorization: Bearer opaque-provider-token-value was rejected";
        assert_eq!(local(classify, input), input);
        for label in [
            "ｔｏｋｅｎ＝",
            "to&#107;en=",
            "tok%2565n=",
            r"\u0074oken=",
            r"password\u0020is\u0020",
        ] {
            let input = format!("Rejected {label}Qr6Secret8 for request");
            assert_eq!(
                local(classify, &input),
                format!("Rejected {label}[REDACTED:high_entropy] for request")
            );
        }
        assert!(!local(classify, "Rejected token=[Qr6Secret8]").contains("Qr6Secret8"));
        assert!(
            !local(classify, "Rejected token=[REDACTED:unknown]Qr6Secret8").contains("Qr6Secret8")
        );
        let input = r#"Rejected {\"token\": \"Qr6Secret8\"}"#;
        assert_eq!(
            local(classify, input),
            r#"Rejected {\"token\": \"[REDACTED:high_entropy]\"}"#
        );
        for input in [
            r#"Rejected {"password":"abc\"Qr6Secret8"} for request"#,
            r#"Rejected {"password":"abc\u0022Qr6Secret8"} for request"#,
            r#"Rejected {"password":"abc\x22Qr6Secret8"} for request"#,
            r#"Rejected {"password":"abc&quot;Qr6Secret8"} for request"#,
            r#"Rejected {\"password\":\"abc\\\"Qr6Secret8\"} for request"#,
            r#"Rejected password="abc\"Qr6Secret8" for request"#,
            r#"Rejected password="abc\"Qr6Secret8"#,
            r#"Rejected password="Qr6Secret8\"#,
            "Rejected password=Alpha+Beta",
            "Rejected password=Omega$Gamma",
            "Rejected password=correct$horse%battery^staple",
        ] {
            let output = local(classify, input);
            for secret in ["Qr6Secret8", "Alpha+Beta", "Omega$Gamma", "correct$horse"] {
                assert!(!output.contains(secret), "{input}: {output}");
            }
            assert!(output.contains("[REDACTED:"), "{input}: {output}");
        }
        for value in [
            "(Qr6Secret8)",
            "{Qr6Secret8}",
            "<Qr6Secret8>",
            "[Qr6Secret8]",
            "[[Qr6Secret8]]",
            "(Qr6Secret8",
        ] {
            let input = format!("Rejected password={value}");
            assert!(!local(classify, &input).contains("Qr6Secret8"), "{input}");
        }
        for value in ["(Subscription)", "[Subscription]"] {
            let input = format!("Rejected password={value}");
            assert_eq!(local(classify, &input), input);
        }
        for escape in [r#"\""#, r"\u0022", r"\x22", "&quot;"] {
            let input = format!(r#"Rejected {{"password":"abc{escape}Qr6Secret8"}} for request"#);
            assert_eq!(
                local(classify, &input),
                r#"Rejected {"password":"[REDACTED:high_entropy]"} for request"#
            );
        }
        for value in [
            "=abcdefgh",
            ":abcdefgh",
            "::abcdefgh",
            ":Subscription",
            "=required",
        ] {
            let input = format!("password={value}");
            assert_eq!(local(classify, &input), "password=[REDACTED:high_entropy]");
        }
        let input = r#"password="Qr6Secret8" token="Qr6Secret9""#;
        let output = local(classify, input);
        assert!(!output.contains("Qr6Secret"), "{output}");
        for input in [
            r#"password="a\"b1234""#,
            "password=well-known",
            r#"password="Please \"wait\" 5 seconds""#,
            r#"password="Please don't wait""#,
        ] {
            assert_eq!(local(classify, input), input, "{input}");
        }
        for input in [
            "API key expired. Please renew the API key.",
            "The security token included in the request is invalid.",
            "OAuth token has expired. Please obtain a new token or refresh your existing token.",
            "Access denied due to invalid subscription key or wrong API endpoint.",
            "Incorrect API key provided: xai-****qr6.",
            "Your api key: ****abcd is invalid",
            "Incorrect API key: SK-PROJ-****QR6",
            "Incorrect API key provided: sk-proj-********************************************qr6. Please renew.",
            "Invalid bearer token",
            "password=abc",
            "password=abc1234",
            "secret_key=required",
            "private_key=Subscription",
            "Invalid credential ResponseBody",
            "password: \"Please wait 5 seconds\"",
            "key: Subscription",
            "token is required",
            "tokens: requested",
            "password: common English phrase",
        ] {
            assert_eq!(local(classify, input), input, "{input}");
        }
    }
}

#[test]
fn diagnostic_shapes_do_not_restore_entropy() {
    // Composite identifiers cannot lend their word shape to opaque payloads.
    for prefix in ["msg", "trace", "account", "callback"] {
        for separator in ["_", "-", ".", "::"] {
            let input = format!(
                "Callback failed at {prefix}{separator}qwmzkxtrplvbnfdcisjhaoeuygzrqwmz (timeout)"
            );
            for classify in CLASSIFIERS {
                assert!(
                    !local(classify, &input).contains("qwmzkxtrplvbnfdcisjhaoeuygzrqwmz"),
                    "{input}"
                );
            }
        }
    }
    for input in [
        "Failed at java.base/synthetic.Xk9mQ2vL7pR4sT1vW5yZ8aB3cG.run(Test.java:288)",
        "at node:internal/deps/undici/undici/Xk9mQ2vL7pR4sT1vW5yZ8aB3cG:13502:13",
        "Session expired at sess_Xk9mQ2vL7pR4sT1vW5yZ8aB (re-authenticate)",
        "Session expired at sess_qwmzkxtrplvbnfdcisjhaoeuygzrqwmz (re-authenticate)",
        r"Session expired at s\x65ss_qwmzkxtrplvbnfdcisjhaoeuygzrqwmz (re-authenticate)",
        "Session expired at SESS_qwmzkxtrplvbnfdcisjhaoeuygzrqwmz (re-authenticate)",
        "Session expired at sess_qr6secret88 (re-authenticate)",
        r"Session expired at s\x65ss_qr6secret88 (re-authenticate)",
        "Session expired at SESS_qr6secret88 (re-authenticate)",
        "Raised ToAbCdEfGhIjKlMnOpQrStUvWxYz() failed",
        "Callback failed at Xk9mQ2vL7pR4sT1vW5yZ8aB3cD (timeout)",
        "Invoke hooks.Xk9mQ2vL7pR4sT1vW5yZ8aB3cF() failed",
        "Raised qo.Xk9mQ2vL7pR4sT1vW5yZ8aB3cGError",
        "token rejected at Xk9mQ2vL7pR4sT1vW5yZ8qo15 (expired)",
        "Rejected at Qr8sT9vW2xY3zA4b (expired)",
        "Raised hooks.Qr8sT9vW2xY3zA4b() failed",
        "Rejected at Qr８sT９vW２xY３zA４b (expired)",
        "Callback failed at qwmzkxtrplvbnfdcisjhaoeuygzrqwmz (timeout)",
        "Callback failed at Xk9mQ2vL7pR4sT1vW5yZ8\u{034f}aB3cD (timeout)",
    ] {
        for classify in CLASSIFIERS {
            let output = local(classify, input);
            for marker in [
                "Xk9mQ2vL7pR4s",
                "qwmzkxtrplvbnfdcisjhaoeuygzrqwmz",
                "qr6secret88",
                "Qr8sT9vW",
                "Qr８sT９vW",
                "ToAbCdEfGhIjKlMnOpQrStUvWxYz",
            ] {
                assert!(!output.contains(marker), "{input}: {output}");
            }
        }
    }
    for word in [
        "Am", "An", "As", "At", "Be", "By", "Db", "Do", "Go", "He", "Id", "If", "In", "Io", "Ip",
        "Is", "It", "Me", "My", "No", "Of", "Ok", "On", "Or", "Os", "Rx", "So", "To", "Tv", "Tx",
        "Ui", "Up", "Us", "We",
    ] {
        for input in [
            format!("Contact {word}App.InvalidOperationException at api.example.com"),
            format!("Contact App.Convert{word}DictionaryException at api.example.com"),
        ] {
            for classify in CLASSIFIERS {
                assert_eq!(local(classify, &input), input, "{input}");
            }
        }
    }
    for classify in CLASSIFIERS {
        for input in [
            "Internal server error (request_id: req_011CUoQ8n7GZmxk1QzWkJ7Ve)",
            "Internal server error (request_id: req_482913750264)",
            "Internal server error (request_id: req_Xk9mQ2vL7pR4s482913750264)",
            "Payload Too Large at api.example.com",
            "Contact support at help.openai.com",
            "HTTP AT api DOT com",
            "TLS at api dot com",
            "quota at api dot com",
            "RPC at api dot com",
            "Stack trace:\n   at ns.app.call(file.js:1:2)",
            r"Stack trace: at ns.app.call(C:\source\file.js:12:3)",
            "Error at handler.rs:12",
            "github.com/org/mod@v1.2.3",
            "golang.org/x/tools@latest",
            "Contact MyApp.InvalidOperationException at api.example.com",
            "System.InvalidOperationException: qo12k5\n   at MyApp.Program.Main() in /app/Program.cs:line 12",
            "java.lang.IllegalStateException: qo9k3\n\tat com.example.net.Client.send(Client.java:88)",
            "Look at this dot com bubble",
            "Invalid value at position dot notation",
            "Invalid value at path dot notation",
            "Invalid value at property dot notation",
            "Invalid value at member dot notation",
            "Error at line dot py",
            "Request qadv6 timed out at api.example.com after 30s",
            "Rate limited at api dot com",
            "at java.base/sun.nio.ch.NioSocketImpl.timedRead(NioSocketImpl.java:288)",
            "at java.base/java.lang.Exception.<init>(Exception.java:24)",
            "at java.base/java.lang.Thread.run(Unknown Source)",
            "at java.base/java.lang.Thread.run(Native Method)",
            "at node:internal/deps/undici/undici:13502:13",
            "at node:internal/process/task_queues:105:5",
            "Model claude-opus-4-1-20250805 exceeded output capacity",
            "Detail type.googleapis.com/google.rpc.BadRequest",
            "Metric generativelanguage.googleapis.com/generate_content_free_tier_requests",
            "DeepSeek Reasoner at api.deepseek.com",
            "httpx.ReadTimeout at api.openai.com",
            "Account Suspended qr6code at api.example.com",
            "Quota Exhausted qr8code at synthetic.example",
            "Payload Too Large qr8code at api.example.com",
        ] {
            assert_eq!(local(classify, input), input);
        }
    }
}

#[test]
fn numeric_and_url_variants_share_the_boundary() {
    for field in [
        "timestamp",
        "time",
        "datetime",
        "date",
        "retry_at",
        "retry_after",
        "reset_at",
        "expires_at",
        "retryAt",
        "retryAfter",
        "resetAt",
        "expiresAt",
        "date_time",
        "date-time",
        "RETRY_AT",
        "%72etryAt",
        r"\u0072etryAt",
        "ｒｅｔｒｙＡｔ",
    ] {
        let value = "2026-10-06T12:34:56.123456789Z";
        for separator in ["=", " = ", ": ", " : "] {
            let input = format!("{field}{separator}{value}");
            for classify in CLASSIFIERS {
                assert_eq!(local(classify, &input), input, "{input}");
            }
        }
        for input in [
            format!(r#"{{"{field}":"{value}"}}"#),
            format!(r#"{{"note":"retry","{field}" : "{value}"}}"#),
        ] {
            for classify in CLASSIFIERS {
                assert_eq!(local(classify, &input), input, "{input}");
            }
        }
    }
    for input in [
        "Project 482913750264 has billing disabled",
        "Fetch registry.io/team/app@sha256:0123456789abcdef failed",
        "Model claude-opus-4-1-20250805482913750264 failed",
        "at node:internal/process/task_queues:482913750264:5",
        "Project ４８２９１３７５０２６４ has billing disabled",
        "Fetch files.example.com/d/482/913/750/264 failed",
        "Fetch https:\\/\\/files.example.com\\/d\\/482\\/913\\/750\\/264 failed",
        "Read s3://synthetic/d/482/913/750/264 failed",
        "Read gs://synthetic/d/482/913/750/264 failed",
        "Fetch https://files.example.com:48291/d/750/264 failed",
        "Fetch https://files.example.com:482913750264/d/report failed",
    ] {
        for classify in CLASSIFIERS {
            let output = local(classify, input);
            assert!(!output.contains("750"), "{input}: {output}");
            assert!(!output.contains("0123456789"), "{input}: {output}");
        }
    }
    // Round-8 per-atom ruling: these are separate short numbers, including
    // when their separators are encoded. Phone/card groupings remain covered.
    for input in [
        "Project 111 222.333s rejected",
        "Project 482 913 750 264 has billing disabled",
        "Project 482\t913\t750\t264 has billing disabled",
        "Project 482\n913\n750\n264 has billing disabled",
        r"Project 482\t913\n750\t264 has billing disabled",
        "Project 482%0a913%09750%0a264 has billing disabled",
        "Project 482 - 913 / 750 + 264 has billing disabled",
    ] {
        for classify in CLASSIFIERS {
            assert_eq!(local(classify, input), input, "{input}");
        }
    }
    // A valid date cannot exempt the other digits in a URL capability.
    for suffix in [
        "/download/2026-10-06/1",
        "/download/2026-10-06/123",
        "/download/2026-10-06/v12",
        "/download/2026-10-06?v12=42",
        "/download/2026-10-06#123",
    ] {
        for scheme in ["https", "s3", "gs"] {
            let input = format!("Read {scheme}://files.example.com{suffix} failed");
            for classify in CLASSIFIERS {
                let output = local(classify, &input);
                assert!(!output.contains("2026-10-06"), "{input}: {output}");
                assert!(output.contains("[REDACTED"), "{input}: {output}");
                assert!(output.ends_with(" failed"), "{output}");
            }
        }
    }
    for port in ["1", "443", "11434"] {
        let input = format!("Read https://files.example.com:{port}/download/2026-10-06 failed");
        for classify in CLASSIFIERS {
            let output = local(classify, &input);
            assert!(!output.contains("2026-10-06"), "{input}: {output}");
            assert!(
                output.contains(&format!("files.example.com:{port}/")),
                "{output}"
            );
        }
    }
    for date in [
        "2026-00-06",
        "2026-13-06",
        "2026-19-06",
        "2026-10-00",
        "2026-10-32",
        "2026-04-31",
        "2026-02-29",
        "2026-02-30",
        "0000-10-06",
    ] {
        let input = format!("Read https://files.example.com/download/{date} failed");
        for classify in CLASSIFIERS {
            let output = local(classify, &input);
            assert!(!output.contains(date), "{input}: {output}");
            assert!(output.contains("[REDACTED"), "{input}: {output}");
        }
    }
    for date in ["2026-10-06", "2024-02-29", "2000-02-29"] {
        for scheme in ["https", "s3", "gs"] {
            let input = format!("Read {scheme}://files.example.com/download/{date} failed");
            for classify in CLASSIFIERS {
                assert_eq!(local(classify, &input), input, "{input}");
            }
        }
    }
    for prefix in ["%", r"\x", r"\u00"] {
        let encode = |text: &str| {
            text.bytes()
                .map(|byte| format!("{prefix}{byte:02x}"))
                .collect::<String>()
        };
        let benign = encode("Fetch https://api.anthropic.com/v1/messages failed");
        let secret = encode("Fetch https://files.example.com/download/qrsixprivate failed");
        let expected = format!(
            "{}[REDACTED:high_entropy]{}",
            encode("Fetch https://files.example.com/download/"),
            encode(" failed")
        );
        for classify in CLASSIFIERS {
            assert_eq!(local(classify, &benign), benign);
            assert_eq!(local(classify, &secret), expected);
        }
    }
    for separator in ["%20", "%22", "%3c", r"\x20", r"\u0020", "&#32;"] {
        for scheme in ["https", "s3", "gs"] {
            for classify in CLASSIFIERS {
                let input =
                    format!("Read {scheme}://files.example.com/d/qrsix{separator}private failed");
                let output = local(classify, &input);
                assert!(
                    !output.contains("qrsix") && !output.contains("private"),
                    "{input}: {output}"
                );
                assert!(output.ends_with(" failed"), "{output}");
            }
        }
    }
    for input in [
        "Read https://ai.dev/usage?tab=Qr6Secret8 failed",
        "at java.base/java.lang.Thread.run(Thread.java:288)/Qr6Secret8 failed",
        "at synthetic.base/java.lang.Thread.run(Thread.java:288)/Qr6Secret8 failed",
        "Read type.googleapis.com/google.rpc.BadRequest/Qr6Secret8 failed",
        "Read type.googleapis.com/google.rpc.Qr6Secret8 failed",
        "Read generativelanguage.googleapis.com/generate_content_free_tier_requests/Qr6Secret8 failed",
        "Read golang.org/x/Qr6Secret8@latest failed",
        "Read https://tenant.googleapis.com/v1beta/models/gemini-2.5-pro?alt=Qr6Secret8 failed",
        "Read https://synthetic.openai.azure.com/openai/deployments/gpt-4o/chat/completions?api-version=Qr6Secret8 failed",
        "Read https://platform.openai.com/account/api-keys/Qr6Secret8 failed",
        "Read http://host.example:Qr6Secret8/v1/messages failed",
    ] {
        for classify in CLASSIFIERS {
            let output = local(classify, input);
            assert!(!output.contains("Qr6Secret8"), "{output}");
            assert!(output.ends_with(" failed"), "{output}");
        }
    }
    for invalid in [
        "id11122233.1s",
        "idT12:34:56.789",
        "111.222.333s",
        "11122233.1sk",
        "11122233.1s_extra",
        "11122233.1s\u{20dd}k",
        "T12:34:56.123\u{301}sk",
        "T12:34:56.123\u{20dd}sk",
        "T12:34:56.123Z\u{20dd}k",
        "T12:34:56.789+abc",
        "T12:34:56.789-abc",
        "T12:34:56.789/private",
        "T12:34:56.789.fake",
        "T12:34:56.789:nonce",
        "T111:222:333",
        "T99:99:99.999",
        "T24:00:00.123",
        "T12:60:00.123",
        "T12:34:60.123",
        "T12:34:56.789sk",
        "T12:34:56.123+24:00",
        "T12:34:56.123+03:60",
        "T12:34:56.123+3:30",
        "T12:34:56.123.456",
        "2026-02-30T12:34:56.123",
        "2026-02-30 12:34:56.123",
    ] {
        let input = format!("Project {invalid} rejected");
        for classify in CLASSIFIERS {
            let output = local(classify, &input);
            assert!(output.contains("[REDACTED"), "{input}: {output}");
            assert!(
                output.starts_with("Project ") && output.ends_with(" rejected"),
                "{output}"
            );
        }
    }
    for prefix in [
        "key=",
        "password: ",
        "API key is ",
        "Token ",
        "Bearer ",
        "Basic ",
    ] {
        let value = "2026-10-06T12:34:56.123456789Z";
        let input = format!("{prefix}{value} rejected");
        for classify in CLASSIFIERS {
            let output = local(classify, &input);
            assert!(!output.contains("2026-10-06"), "{input}: {output}");
            assert!(output.ends_with(" rejected"), "{output}");
        }
    }
    for prefix in [
        "Failed ",
        "Invalid key ",
        "Session nonce ",
        "retryAttribution=",
        "resetAttempt=",
        "dateTimeToken=",
        "contactEmail=",
    ] {
        let value = "2026-10-06T12:34:56.123456789Z";
        let input = format!("{prefix}{value} rejected");
        for classify in CLASSIFIERS {
            let output = local(classify, &input);
            assert!(!output.contains("2026-10-06"), "{input}: {output}");
        }
    }
    for gap in [" ", "\t", "\n"] {
        for offset in ["", "+03:30", "-07:00"] {
            let input = format!("Retry at 2026-10-06{gap}12:34:56.123456789{offset}");
            for classify in CLASSIFIERS {
                assert_eq!(local(classify, &input), input, "{input}");
            }
        }
    }
    for input in [
        "Retry in ٤١.٨٦٦٤١٩٧٤٤s.",
        "Retry at 2026-10-06T12:34:56.123456789Z",
        "Retry at 2026-10-06t12:34:56.123456789z",
        "Retry at 2024-02-29T12:34:56.123+03:30",
        "timestamp=2026-10-06T12:34:56.123456789Z",
        "Retry at T12:34:56.123456789Z",
    ] {
        for classify in CLASSIFIERS {
            assert_eq!(local(classify, input), input, "{input}");
        }
    }
    for input in [
        "error sending request for url (https://api.anthropic.com/v1/messages): operation timed out",
        "error sending request for url (http://localhost:11434/api/chat): Connection refused",
        "HTTP 503; retry at 2026-10-06T12:34:56Z",
        "Please retry in 41.866419744s.",
        "Port localhost:11434 refused",
        "Port 192.168.100.100:11434 refused",
        "Port service1234.provider5678.example:11434 refused",
        "Read https://synthetic.openai.azure.com/openai/deployments/gpt-4o/chat/completions?api-version=2024-10-21 failed",
    ] {
        for classify in CLASSIFIERS {
            assert_eq!(local(classify, input), input);
        }
    }
}

#[test]
fn real_provider_prose_negative_controls_are_exact() {
    let rows: Vec<serde_json::Value> =
        serde_json::from_str(include_str!("fixtures/local_redact_round6_controls.json"))
            .expect("controls");
    for row in rows {
        // Prefix prevents a known shareable template from intentionally
        // rendering only a help-link origin instead of retaining raw prose.
        let input = format!(
            "Provider diagnostic: {}",
            row["input"].as_str().expect("input")
        );
        for classify in CLASSIFIERS {
            assert_eq!(local(classify, &input), input, "{}", row["name"]);
        }
    }
}

/// Class: a protected URI (sanitized URL, IP route or Node internal path)
/// inside a labelled quoted or container value never exempts a separate
/// secret-shaped word in that same value. Ordinary field labels keep the URI;
/// HTTP auth schemes instead own the whole shaped value under the R8 ruling.
#[test]
fn labelled_values_beside_protected_uris_mask_secret_words() {
    let labels = [
        "password=",
        "token: ",
        "secret is ",
        "api_keys=",
        "client_secret: ",
        "Token ",
        "Bearer ",
        "Basic ",
        "Authorization: Bearer ",
    ];
    // (URI, visible part that must survive, a secret may touch it directly,
    // the URI may touch a closing bracket)
    let uris = [
        (
            "https://api.anthropic.com/v1/messages",
            "https://api.anthropic.com/v1/messages",
            true,
            true,
        ),
        (
            "http://localhost:11434/api/chat",
            "http://localhost:11434/api/chat",
            true,
            true,
        ),
        (
            "192.168.100.100:11434",
            "192.168.100.100:11434",
            false,
            false,
        ),
        (
            "node:internal/process/task_queues:105:5",
            "node:internal/process/task_queues",
            true,
            true,
        ),
        (
            "api.anthropic.com/v1/messages",
            "api.anthropic.com",
            false,
            true,
        ),
        ("s3://synthetic/d", "s3://", true, true),
        ("gs://synthetic/d", "gs://", true, true),
    ];
    let secrets = ["Qr6Secret9", "Qr6Secr8", "zq7mk2vx9p", "DEADBEEF"];
    for label in labels {
        for (uri, kept, touching, bracketed) in uris {
            for secret in secrets {
                let mut values = vec![
                    (format!("[{uri} {secret}]"), false),
                    (format!("({secret} {uri})"), false),
                    (format!("{{{uri} {secret}}}"), false),
                    (format!("<{secret} {uri}>"), false),
                    (format!("[{uri} {secret}"), true),
                    (format!("\"{uri} {secret}\""), false),
                    (format!("\"{secret} {uri}\""), false),
                    (format!("'{uri} {secret}'"), false),
                    (format!("\"{uri} {secret}"), true),
                    (format!("\"{uri} {uri} {secret}\""), false),
                    (format!("\"see {uri} then {secret} for details\""), false),
                    (format!("\"{uri} password={secret}\""), false),
                    (format!("\"\u{e000}0\u{e001} {uri} {secret}\""), false),
                    (format!("\"{secret}\u{e000}{uri}\""), false),
                ];
                if touching {
                    values.push((format!("\"{secret}{uri}\""), false));
                    values.push((format!("({secret}{uri})"), false));
                }
                if bracketed {
                    values.push((format!("[[{uri}] {secret}]"), false));
                    values.push((format!("[{uri}]{secret}"), false));
                }
                for (value, truncated) in values {
                    // URL syntax may run across `]` into a glued suffix; the URL
                    // sanitizer then owns that segment, so only absence is required.
                    let absorbed = value.ends_with(&format!("]{secret}"));
                    let input = format!("Denied {label}{value}; please wait.");
                    for classify in CLASSIFIERS {
                        let output = local(classify, &input);
                        assert!(!output.contains(secret), "{input} -> {output}");
                        if let Some(expected) = scheme_uri_expectation(label, &value, truncated) {
                            assert_eq!(output, expected, "{input}");
                            continue;
                        }
                        assert!(
                            absorbed
                                || output.contains(kept)
                                || output.contains("[long quoted value omitted]"),
                            "{input} -> {output}"
                        );
                        assert!(
                            output.starts_with("Denied ") && output.ends_with("; please wait."),
                            "{input} -> {output}"
                        );
                    }
                }
            }
        }
    }
    let uri = "http://localhost:11434/api/chat";
    for classify in CLASSIFIERS {
        // Dictionary words beside the URI and the secret stay readable.
        assert_eq!(
            local(
                classify,
                &format!("Denied token: \"see {uri} Qr6Secret9 for details\"; please wait.")
            ),
            format!(
                "Denied token: \"see {uri} [REDACTED:high_entropy] for details\"; please wait."
            )
        );
        assert_eq!(
            local(classify, &format!("Denied password=[{uri} Qr6Secret9]")),
            format!("Denied password=[{uri} [REDACTED:high_entropy]]")
        );
        // JSON key/value and JSON-escaped quoting.
        for input in [
            format!(r#"Denied {{"token": "{uri} Qr6Secret9"}}"#),
            format!(r#"Denied {{\"token\": \"{uri} Qr6Secret9\"}}"#),
        ] {
            let output = local(classify, &input);
            assert!(!output.contains("Qr6Secret9"), "{input} -> {output}");
        }
        // A long random token is masked independently by the entropy scan.
        let output = local(
            classify,
            &format!("Denied token: \"{uri} Xk9mQ2vL7pR4sT1vW5yZ8aB3cGq\"; please wait."),
        );
        assert!(!output.contains("Xk9mQ2vL7pR4sT1vW5yZ8aB3cGq"), "{output}");
    }
    // Ordinary field labels keep these controls byte-identical. URI content
    // in a scheme value still has credential shape and is masked as a whole.
    for (uri, bracketed) in [
        ("https://api.anthropic.com/v1/messages", true),
        ("http://localhost:11434/api/chat", true),
        ("192.168.100.100:11434", false),
    ] {
        for label in labels {
            let mut values = vec![
                format!("\"{uri}\""),
                format!("\"see {uri} for details\""),
                format!("(retry {uri} in 30 seconds)"),
                format!("\"{uri} {uri}\""),
                format!("\"Please check {uri} and try again\""),
                format!("\"{uri} Qr6Sec7\""),
                format!("\"{uri} abc1234\""),
                format!("\"{uri} lowercaseword\""),
                format!("\"{uri} sk-****abcd\""),
                format!("\"{uri} sk-****abcd expired\""),
                format!("\"{uri} [REDACTED:high_entropy]\""),
                format!("\"{uri} [REDACTED:high_entropy] expired\""),
            ];
            if bracketed {
                values.push(format!("[{uri}]"));
            }
            for value in values {
                let input = format!("Denied {label}{value}; please wait.");
                for classify in CLASSIFIERS {
                    let expected = scheme_uri_expectation(label, &value, false)
                        .unwrap_or_else(|| input.clone());
                    assert_eq!(local(classify, &input), expected, "{input}");
                }
            }
        }
    }
    // Line/column numbers after a Node internal path are diagnostics.
    for label in labels {
        for value in [
            "\"node:internal/process/task_queues:105:5 see details\"",
            "(node:internal/process/task_queues:105:5 see details)",
        ] {
            let input = format!("Denied {label}{value}; please wait.");
            for classify in CLASSIFIERS {
                let expected =
                    scheme_uri_expectation(label, value, false).unwrap_or_else(|| input.clone());
                assert_eq!(local(classify, &input), expected, "{input}");
            }
        }
    }
}

/// Valid emitted markers are safe beside an ordinary labelled URI. Scheme
/// context still masks the whole shaped value, including its public URI.
#[test]
fn labelled_uri_values_keep_existing_redaction_markers() {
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
        for label in ["password=", "token: ", "Bearer "] {
            let value = format!("\"http://localhost:11434/api/chat [REDACTED:{kind}]\"");
            let input = format!("Denied {label}{value}; please wait.");
            for classify in CLASSIFIERS {
                let expected =
                    scheme_uri_expectation(label, &value, false).unwrap_or_else(|| input.clone());
                assert_eq!(local(classify, &input), expected, "{input}");
            }
        }
    }
}

/// A fabricated marker kind cannot vouch for a credential-shaped word.
#[test]
fn labelled_uri_values_do_not_trust_unknown_redaction_markers() {
    for secret in ["qrprobe_secret", "opaque_secr", "secret_qrlower"] {
        for marker in [format!("[REDACTED:{secret}]"), format!("REDACTED:{secret}")] {
            for label in ["password=", "token: ", "Bearer ", "Authorization: Bearer "] {
                for value in [
                    format!("\"https://api.anthropic.com/v1/messages {marker}\""),
                    format!("[https://api.anthropic.com/v1/messages {marker}]"),
                ] {
                    let input = format!("Denied {label}{value}; please wait.");
                    for classify in CLASSIFIERS {
                        let output = local(classify, &input);
                        assert!(!output.contains(secret), "{input} -> {output}");
                        if let Some(expected) = scheme_uri_expectation(label, &value, false) {
                            assert_eq!(output, expected, "{input}");
                        } else {
                            assert!(
                                output.contains("https://api.anthropic.com/v1/messages"),
                                "{input} -> {output}"
                            );
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn credential_formats_and_fields_are_classified_before_preserving_context() {
    let mut rows: Vec<serde_json::Value> =
        serde_json::from_str(include_str!("fixtures/local_redact_scanner_order.json"))
            .expect("synthetic scanner-order fixtures");
    rows.extend(
        serde_json::from_str::<Vec<serde_json::Value>>(include_str!(
            "fixtures/local_redact_uri_hosts.json"
        ))
        .expect("synthetic URI host fixtures"),
    );
    rows.extend(
        serde_json::from_str::<Vec<serde_json::Value>>(include_str!(
            "fixtures/local_redact_jwt_headers.json"
        ))
        .expect("synthetic JSON header fixtures"),
    );
    for row in rows {
        let input = row["input"].as_str().expect("input");
        for classify in CLASSIFIERS {
            let output = local(classify, input);
            if row["expect"] == "keep" {
                assert_eq!(output, input, "{}", row["name"]);
                continue;
            }
            if row["expect"] == "exact" {
                assert_eq!(
                    output,
                    row["wanted"].as_str().expect("expected rendering"),
                    "{}",
                    row["name"]
                );
                continue;
            }
            for secret in row["secrets"].as_array().expect("secret spans") {
                assert!(
                    !output.contains(secret.as_str().expect("synthetic value")),
                    "{}: {output:?}",
                    row["name"]
                );
            }
            for part in row["must"].as_array().expect("retained diagnostic spans") {
                assert!(
                    output.contains(part.as_str().expect("diagnostic span")),
                    "{}: {output:?}",
                    row["name"]
                );
            }
        }
    }
}

#[test]
fn request_metadata_and_templates_reject_recognized_credential_formats() {
    for id in [
        "req_sk-Qr6CtxNonceAAAAAAAAAAAAAAAA",
        "req-AKIAQR6CTXNONCE012AB",
        "req_ghp_Qr6CtxNonceAAAAAAAAAAAAAAAA",
        "req_xoxb-Qr6CtxNonceAAAAAAAAAAAAAAAA",
        "req_glpat-Qr6CtxNonceAAAAAAAAAAAAAAAA",
        "req_npm_Qr6CtxNonceAAAAAAAAAAAAAAAAAAAAAAAAA",
        "req_pk_live_Qr6CtxNonceAAAAAAAAAAAAAAAA",
        "req_AIzaQr6CtxNonceAAAAAAAAAAAAAAAAAAAAAAAA",
        "req_sess_aaaaaaaaaaaaaaa",
        "req_SK-aaaaaaaaa",
    ] {
        for message in [
            format!("Request {id} rejected; retry."),
            format!(
                "That model is currently overloaded with other requests. You can retry your request, or contact us through our help center at help.openai.com if the error persists. (Please include the request ID {id} in your message.)"
            ),
        ] {
            let body =
                serde_json::json!({"error":{"type":"server_error","message":message}}).to_string();
            for classify in CLASSIFIERS {
                let error = classify(503, None, body.as_bytes()).with_http_metadata(503, Some(id));
                assert!(error.presentation.provider_request_id.is_none(), "{id}");
                let mut public = error.presentation;
                public.strip_local_only();
                assert!(
                    !serde_json::to_string(&public).expect("json").contains(id),
                    "{id}"
                );
            }
        }
    }
    for id in [
        "req_fixture-403".to_owned(),
        "req_011CSHoEeqs5C35K2UUqR7Fy".to_owned(),
        format!("req_{}", "q".repeat(124)),
    ] {
        let body = br#"{"error":{"type":"server_error","message":"Access denied."}}"#;
        for classify in CLASSIFIERS {
            let error = classify(503, None, body).with_http_metadata(503, Some(&id));
            assert_eq!(
                error.presentation.provider_request_id.as_deref(),
                Some(id.as_str())
            );
        }
    }
}

#[test]
fn url_query_keys_share_the_complete_url_digit_budget() {
    // Each key is otherwise a permitted version atom. Digits in another path,
    // parameter, fragment or port must still determine whether that key stays.
    type Key = (&'static str, &'static str, bool);
    let cases: &[(&str, &[Key])] = &[
        ("/download/v123?v12=3", &[("v12", "v12", false)]),
        ("/download/v123?v12=34", &[("v12", "v12", true)]),
        ("/download/v123?v1=23", &[("v1", "v1", false)]),
        ("/download/v123?v1=234", &[("v1", "v1", true)]),
        (
            "/download?v12=3&v45=6",
            &[("v12", "v12", false), ("v45", "v45", false)],
        ),
        (
            "/download?v12=3&v45=67",
            &[("v12", "v12", true), ("v45", "v45", true)],
        ),
        ("/download?v12.34=12", &[("v12.34", "v12.34", false)]),
        ("/download?v12.34=123", &[("v12.34", "v12.34", true)]),
        ("/download?v1.2.3=123", &[("v1.2.3", "v1.2.3", false)]),
        ("/download?v1.2.3=1234", &[("v1.2.3", "v1.2.3", true)]),
        ("/download?v12-v34=12", &[("v12-v34", "v12-v34", false)]),
        ("/download?v12-v34=123", &[("v12-v34", "v12-v34", true)]),
        ("/download?v12_v34=12", &[("v12_v34", "v12_v34", false)]),
        ("/download?v12_v34=123", &[("v12_v34", "v12_v34", true)]),
        ("/download/v123?V12=3", &[("V12", "V12", false)]),
        ("/download/v123?V12=34", &[("V12", "V12", true)]),
        ("/download/v123?v%31%32=3", &[("v12", "v%31%32", false)]),
        ("/download/v123?v%31%32=34", &[("v12", "v%31%32", true)]),
        (
            "/download/v123?%2576%2531%2532=3",
            &[("v12", "%2576%2531%2532", false)],
        ),
        (
            "/download/v123?%2576%2531%2532=34",
            &[("v12", "%2576%2531%2532", true)],
        ),
        ("/download/v123?ｖ１２=3", &[("v12", "ｖ１２", false)]),
        ("/download/v123?ｖ１２=34", &[("v12", "ｖ１２", true)]),
        ("/download?v12=3#123", &[("v12", "v12", false)]),
        ("/download?v12=3#1234", &[("v12", "v12", true)]),
        (":443/download?v12=3", &[("v12", "v12", false)]),
        (":11434/download?v1=2", &[("v1", "v1", true)]),
        ("/v1/messages?v12=345", &[("v12", "v12", false)]),
        ("/v1/messages?v12=3456", &[("v12", "v12", true)]),
        ("/download/2026-10-06?v12=34", &[("v12", "v12", true)]),
        (
            "/download/v123?download=1234&v1=0",
            &[("download", "download", false), ("v1", "v1", true)],
        ),
    ];
    for &(suffix, keys) in cases {
        for prefix in ["https://", "HTTP://", "s3://", "gs://", ""] {
            // Digits in a routing hostname do not consume the suffix budget.
            for host in ["files.example.com", "files123.example.com"] {
                let input = format!("Read {prefix}{host}{suffix} failed");
                for classify in CLASSIFIERS {
                    let output = local(classify, &input);
                    assert!(output.starts_with("Read ") && output.ends_with(" failed"));
                    assert!(output.contains(host), "{input}: {output}");
                    assert!(output.contains("[REDACTED"), "{input}: {output}");
                    for &(canonical, original, masked) in keys {
                        let spellings = [format!("{canonical}="), format!("{original}=")];
                        let visible = spellings.iter().any(|key| output.contains(key));
                        assert_eq!(visible, !masked, "{input}: {output}");
                    }
                    if suffix.starts_with(':') {
                        let port = suffix.split('/').next().expect("port");
                        assert!(output.contains(&format!("{host}{port}/")), "{output}");
                    }
                }
            }
        }
    }
    // One URL cannot consume another URL's budget.
    let input = "Read https://files.example.com/download/v123?v12=3 and https://files.example.com/download/v123?v12=34 failed";
    for classify in CLASSIFIERS {
        let output = local(classify, input);
        assert_eq!(output.matches("v12=").count(), 1, "{output}");
        assert_eq!(output.matches("/v123?").count(), 1, "{output}");
        assert!(output.starts_with("Read ") && output.ends_with(" failed"));
    }
    // Fixed protocol metadata remains outside the variable capability budget.
    for (port, masked) in [("", false), (":443", true)] {
        let input = format!(
            "Read https://synthetic.openai.azure.com{port}/openai/deployments/gpt-4o/chat/completions?api-version=2026-10-06&v12=3 failed"
        );
        for classify in CLASSIFIERS {
            let output = local(classify, &input);
            assert!(output.contains("api-version=2026-10-06"), "{output}");
            assert_eq!(output.contains("v12="), !masked, "{input}: {output}");
        }
    }
}

#[test]
fn url_query_metadata_and_fragment_boundaries_share_the_digit_budget() {
    // Canonicalization handles escaped and compatibility-width markers too.
    fn marker_forms(tail: &str) -> &'static [&'static str] {
        if tail.contains('#') {
            &["#", "%23", "%2523", "＃"]
        } else {
            &["#"]
        }
    }
    const DATE: &str = "2026-10-06";
    let queries = [
        ("", "?api-version=2026-10-06&v12=3", true, 1),
        ("", "?v12=3&api-version=2026-10-06", true, 1),
        ("", "?api-version=2026-10-06&v12=3#", true, 1),
        ("", "?v12=3&api-version=2026-10-06#", true, 1),
        ("", "?api-version=2026-10-06&v12=3#alpha", true, 1),
        ("", "?v12=3&api-version=2026-10-06#alpha", true, 1),
        ("", "?api-version=2026-10-06&v12=3#12", true, 1),
        ("", "?v12=3&api-version=2026-10-06#12", true, 1),
        ("", "?api-version=2026-10-06&v12=3#123", false, 1),
        ("", "?v12=3&api-version=2026-10-06#123", false, 1),
        ("", "?v12=3#alpha&api-version=2026-10-06", false, 0),
        ("", "?v12=3#alpha?api-version=2026-10-06", false, 0),
        (
            "",
            "?api-version=2026-10-06&v12=3#alpha&api-version=2026-10-06",
            false,
            1,
        ),
        (
            "",
            "?v12=3&api-version=2026-10-06#alpha&api-version=2026-10-06",
            false,
            1,
        ),
        (":80", "?api-version=2026-10-06&v12=3#alpha", true, 1),
        (":80", "?v12=3&api-version=2026-10-06#alpha", true, 1),
        (":443", "?api-version=2026-10-06&v12=3#alpha", false, 1),
        (":443", "?v12=3&api-version=2026-10-06#alpha", false, 1),
        ("", "?v12=3#alpha#beta&api-version=2026-10-06", false, 0),
    ];
    let paths = [
        ("", true),
        ("#alpha&api-version=2026-10-06", false),
        ("#alpha?api-version=2026-10-06", false),
        ("#alpha?api-version=2026-10-06&download=3", false),
        ("#alpha#beta?api-version=2026-10-06", false),
    ];
    let mut failures = Vec::new();
    for prefix in ["https://", "HTTP://", "s3://", "gs://", ""] {
        for (index, (port, tail, keep, dates)) in queries.iter().enumerate() {
            for marker in marker_forms(tail) {
                let tail = tail.replace('#', marker);
                let input = format!(
                    "Read {prefix}synthetic.openai.azure.com{port}/openai/deployments/gpt-4o/chat/completions{tail} failed"
                );
                for (family, classify) in CLASSIFIERS.into_iter().enumerate() {
                    let output = local(classify, &input);
                    let passed = output.contains("v12=") == *keep
                        && output.matches(DATE).count() == *dates
                        && output.starts_with("Read ")
                        && output.ends_with(" failed");
                    println!(
                        "{}",
                        serde_json::json!({"kind":"query-boundary", "index":index, "prefix":prefix, "fragment_marker":marker, "family":family, "input":input.as_str(), "output":output.as_str(), "keep_key":keep, "public_dates":dates, "passed":passed})
                    );
                    if !passed {
                        failures.push(format!(
                            "query/{index}/{prefix}/{marker}/{family}: {input}: {output}"
                        ));
                    }
                }
            }
        }
        for (index, (tail, keep)) in paths.iter().enumerate() {
            for marker in marker_forms(tail) {
                let tail = tail.replace('#', marker);
                let input = format!(
                    "Read {prefix}synthetic.openai.azure.com/openai/deployments/v12/chat/completions{tail} failed"
                );
                for (family, classify) in CLASSIFIERS.into_iter().enumerate() {
                    let output = local(classify, &input);
                    let passed = output.contains("/v12/") == *keep
                        && !output.contains(DATE)
                        && output.starts_with("Read ")
                        && output.ends_with(" failed");
                    println!(
                        "{}",
                        serde_json::json!({"kind":"path-boundary", "index":index, "prefix":prefix, "fragment_marker":marker, "family":family, "input":input.as_str(), "output":output.as_str(), "keep_path":keep, "passed":passed})
                    );
                    if !passed {
                        failures.push(format!(
                            "path/{index}/{prefix}/{marker}/{family}: {input}: {output}"
                        ));
                    }
                }
            }
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

#[test]
fn fullwidth_at_addresses_are_masked_through_every_provider_classifier() {
    for at in [
        "＠",
        r"\uFF20",
        "&#65312;",
        "&#xFF20;",
        "%EF%BC%A0",
        "%25EF%25BC%25A0",
    ] {
        for domain in ["synthetic.example", "synthetic．example"] {
            let address = format!("robin.quill{at}{domain}");
            for (input, expected) in [
                (
                    format!("Denied for {address}; retry."),
                    "Denied for [email redacted]; retry.",
                ),
                (format!("email={address}"), "email=[email redacted]"),
            ] {
                for classify in CLASSIFIERS {
                    assert_eq!(local(classify, &input), expected, "{input}");
                }
            }
        }
    }
    for input in [
        "Retry ＠ noon",
        "Retry @ noon",
        "Contact support at help.openai.com",
    ] {
        for classify in CLASSIFIERS {
            assert_eq!(local(classify, input), input, "{input}");
        }
    }
}
