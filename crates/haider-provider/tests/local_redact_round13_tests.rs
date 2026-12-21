#![allow(clippy::expect_used)]
//! Check the final local text on all three provider paths, including the
//! second entropy scan and projection back to original spellings.
mod corpus;
use corpus::{CLASSIFIERS, local};
const MASK: &str = "[REDACTED:high_entropy]";
const OPAQUE: &str = "qzxvbnmlkjhgfdspoiuytrewazxcvbnm";

fn rendered(input: &str, expected: &str) {
    for classify in CLASSIFIERS {
        assert_eq!(local(classify, input), expected, "{input}");
    }
}

fn hidden(input: &str, private: &str) {
    for classify in CLASSIFIERS {
        let output = local(classify, input);
        assert!(!output.contains(private), "{input} -> {output}");
    }
}

fn percent(input: &str) -> String {
    input.bytes().map(|b| format!("%{b:02X}")).collect()
}

fn readable(input: &str) {
    rendered(input, input);
    let encoded = percent(input);
    rendered(&encoded, &encoded);
}

#[test]
fn frame_classes_keep_dictionary_words_and_inflections() {
    for name in [
        "Acknowledgements",
        "Copyrightable",
        "acknowledgements",
        "copyrightable",
    ] {
        let frame = format!("at com.example.{name}.handle(Worker.java:42)");
        readable(&frame);
        for tail in ["", ".", "$", "_"] {
            hidden(
                &frame.replace(name, &format!("{name}{tail}{OPAQUE}")),
                OPAQUE,
            );
        }
    }
}

#[test]
fn modules_and_dotted_directories_are_frame_components() {
    readable("Error in src/foo.bar/client.ts:42:19");
    hidden("Error in src/foo.bar/Qx5zTm8/client.ts:42:19", "Qx5zTm8");
    for module in ["com.demo", "org.example.worker"] {
        for location in ["Job.java:42", "src/foo.bar/client.ts:42:19"] {
            for frame in [
                format!("at {module}/app.Job.run({location})"),
                format!("at run ({location})"),
            ] {
                readable(&frame);
                hidden(&frame.replace('(', &format!("({OPAQUE}/")), OPAQUE);
            }
        }
        for input in [
            format!("at {module}/app.Job.run{OPAQUE}(Job.java:42)"),
            format!("at {module}/app.Job.run(Job.java:42){OPAQUE}"),
            format!("at https://{module}/Qx5zTm8/client.ts:42"),
            format!("at {module}/Qx5zTm8/client.ts:42?key=Qx5zTm8"),
        ] {
            hidden(
                &input,
                if input.contains(OPAQUE) {
                    OPAQUE
                } else {
                    "Qx5zTm8"
                },
            );
        }
    }
}

#[test]
fn only_complete_swift_label_frames_survive_request_omission() {
    for call in [
        "parse(input:)",
        "send(prompt:tools:)",
        "send(_:messages:input:)",
    ] {
        readable(&format!("at App.{call} (Parser.swift:42)"));
    }
    for args in [
        "input: 'fixture'",
        "prompt:fixture",
        "tools=fixture",
        "input:fixture, tools:",
    ] {
        for ending in [") (Parser.swift:42)", ""] {
            hidden(&format!("at App.send({args}{ending}"), "fixture");
        }
    }
    for input in [
        "App.send(input:)",
        "at App.send(input:",
        "at App.send(input:) (Parser.swift:42)tail",
    ] {
        hidden(input, "input:");
    }
}

#[test]
fn mixed_length_lists_mask_only_the_long_members() {
    for sep in [" / ", "/", " ", "\t", ", ", "; "] {
        for count in [2, 3] {
            for index in 0..count {
                // 200 + 1234567 + 200 passes Luhn, so it is a card control below.
                let mut codes = vec!["200"; count];
                if count == 3 && index == 1 {
                    codes[2] = "201";
                }
                codes[index] = "1234567";
                let input = format!("Codes: {} denied", codes.join(sep));
                rendered(&input, &input.replace("1234567", MASK));
                rendered(
                    &percent(&input),
                    &percent(&input).replace(&percent("1234567"), MASK),
                );
            }
        }
    }
    for value in [
        "200 1234567 200",
        "4111 1111 1111 1111",
        "123-45-6789",
        "+1 202 555 0189",
    ] {
        hidden(&format!("Codes: {value}"), value);
    }
    // A neighbouring long member must not turn a checksum-valid card
    // into four independent visible numbers.
    for values in [
        "4111 1111 1111 1111 / 1234567",
        "1234567 / 4111 1111 1111 1111",
    ] {
        rendered(
            &format!("Codes: {values}"),
            &format!("Codes: {MASK} / {MASK}"),
        );
    }
    readable("Codes: 2026-01-02T03:04:05Z");
}

#[test]
fn paired_prose_quotes_preserve_fixed_endpoints() {
    for url in [
        haider_provider::ANTHROPIC_OAUTH_PROFILE_URL,
        haider_provider::UsageMeterEndpoint::GrokOauth.url(),
        haider_provider::OPENAI_OAUTH_USAGE_URL,
        haider_provider::OPENAI_OAUTH_RESET_CREDITS_URL,
        haider_provider::OPENAI_OAUTH_RESET_CONSUME_URL,
        haider_provider::ANTHROPIC_OAUTH_USAGE_URL,
        haider_provider::KIMI_OAUTH_USAGE_URL,
    ] {
        for (left, right) in [
            ("`", "`"),
            ("{", "}"),
            ("[", "]"),
            ("(", ")"),
            ("“", "”"),
            ("‘", "’"),
        ] {
            let input = format!("See {left}{url}{right} for details");
            readable(&input);
            let wrapped = format!("See {left}{}{right} for details", percent(url));
            rendered(&wrapped, &wrapped);
            for suffix in ["/Qx5zTm8", "Qx5zTm8"] {
                hidden(
                    &format!("See {left}{url}{suffix}{right} for details"),
                    "Qx5zTm8",
                );
                hidden(
                    &format!("See {left}{url}{right}{suffix} for details"),
                    "Qx5zTm8",
                );
            }
        }
    }
}

#[test]
fn lockdown_keeps_the_matched_bounds() {
    for before in ["frame:", "prefix.", "label::"] {
        for after in [":42", ".rs", ".file:12"] {
            let value = format!("{before}test_unreadable_file_exit_code_path{after}");
            assert_eq!(
                haider_tools::redact_lockdown_text(&value),
                format!("{before}{MASK}{after}")
            );
        }
    }
}

#[test]
fn registered_route_keeps_only_the_fixed_prefix() {
    for route in [
        "v1/responses",
        "v1/chat/completions",
        "v1/completions",
        "v1/messages",
        "v1/models",
        "v1/embeddings",
        "v1/audio/transcriptions",
        "v1/audio/translations",
        "v1/audio/speech",
        "v1/images/generations",
        "v1/images/edits",
        "v1/images/variations",
        "v1/moderations",
        "v2/rerank",
        "v1beta/models",
        "v1/projects",
    ] {
        for api in ["", "/api"] {
            let prefix = format!("GET http://x{api}/{route}");
            readable(&format!("{prefix} failed"));
            rendered(
                &format!("{prefix}?key=826493751204"),
                &format!("{prefix}?key={MASK}"),
            );
            rendered(&format!("{prefix}/Qx5zTm8"), &format!("{prefix}/{MASK}"));
            hidden(&format!("{prefix}Qx5zTm8"), "Qx5zTm8");
        }
    }
}

#[test]
fn diagnostic_keys_agree_at_quote_and_structure_limits() {
    for (q, op) in [("", ":"), ("'", "=>"), ("\"", ":"), ("'", ":")] {
        for key in ["message", "description", "reason"] {
            for sibling in ["", ", message: 'short'"] {
                let start = format!("{{{q}error{q}{op} {{{q}{key}{q}{op} '");
                let end = format!("'{sibling}}}}}");
                let overhead = start.len() + end.len();
                for len in [79, 80, 255 - overhead, 256 - overhead, 257 - overhead] {
                    let diagnostic = format!("{}end", &"diagnostic ".repeat(24)[..len - 3]);
                    let input = format!("{start}{diagnostic}{end}");
                    rendered(&input, &input);
                    let request = input.replace("}}", ", prompt: 'fixture'}}");
                    rendered(&request, "[request data omitted]");
                }
            }
        }
    }
}

#[test]
fn source_guard_includes_exactly_128_bytes() {
    for len in [127, 128, 129] {
        let name = format!(
            "{}{}",
            "ResponseHandler.".repeat(7),
            &"ProviderResponses"[..len - 112]
        );
        assert_eq!(name.len(), len);
        let frame = format!("at {name} (source.rs:42:19)");
        if len <= 128 {
            readable(&frame);
        } else {
            rendered(&frame, &frame.replace(&name, MASK));
        }
    }
}

#[test]
fn approved_mask_reasons_are_bound_to_their_rows() {
    use sha2::{Digest, Sha256};
    assert_eq!(corpus::source_masks().len(), 232);
    // Order and JSON formatting are immaterial. The approved membership
    // of each category is independent of the category totals.
    let mut pairs: Vec<_> = include_str!("corpus/masked-source-names.jsonl")
        .lines()
        .map(|line| {
            let row: serde_json::Value = serde_json::from_str(line).expect("approved mask");
            format!(
                "{}\t{}\n",
                row["id"].as_str().expect("id"),
                row["reason"].as_str().expect("reason")
            )
        })
        .collect();
    pairs.sort_unstable();
    assert_eq!(
        format!("{:x}", Sha256::digest(pairs.concat())),
        "e8864c4f278ce8a88b0ab31f2bf55111c66c2943cc5ac406c911253f639288f4"
    );
}

/// Generate different status codes, private numbers, locations and labels.
/// Combining independent diagnostics must give the same visible text as
/// joining their individual renderings, even when byte offsets change.
#[test]
fn generated_diagnostics_preserve_boundaries_between_rules() {
    for seed in 0..72 {
        let status = 400 + seed;
        let number = 7_000_000 + seed * 17;
        let separator = [" ", " / ", "/", "\t", ", ", "; "][seed % 6];
        let field = ["Codes", "Status", "Batch"][seed / 6 % 3];
        let word = ["Acknowledgements", "Copyrightable"][seed / 18 % 2];
        let frame = if seed % 2 == 0 {
            format!("at org.client/app.{word}.run(Worker.java:{status})")
        } else {
            format!("at App.parse(input:) (src/foo.bar/Parser.swift:{status}:12)")
        };
        let url = haider_provider::ANTHROPIC_OAUTH_PROFILE_URL;
        let (open, close) = [("`", "`"), ("{", "}"), ("“", "”")][seed / 2 % 3];
        let prefix = format!("{field}: {status}{separator}");
        let suffix = format!(" denied; {frame} See {open}{url}{close}");
        let input = format!("{prefix}{number}{suffix}");
        let expected = format!("{prefix}{MASK}{suffix}");
        rendered(&input, &expected);
        rendered(
            &percent(&input),
            &format!("{}{MASK}{}", percent(&prefix), percent(&suffix)),
        );
    }
}

#[test]
fn diagnostic_exception_ends_with_the_error_object() {
    let long = "diagnostic ".repeat(9);
    for input in [
        format!(r#"{{"error":{{"description":"{long}"}}}}"#),
        format!(r#"{{error: {{reason: "{long}"}}}}"#),
        format!(r#"{{'error'=>{{'message'=>"{long}"}}}}"#),
    ] {
        let value = format!("{long}Bearer Qr13Private9 denied");
        let body = input.replace(&long, &value);
        rendered(&body, &body.replace("Qr13Private9", MASK));
        let other = format!(r#"{{'metadata':{{'message':"{long}"}}}}"#);
        rendered(
            &format!("{input} {other}"),
            &format!(
                "{input} {}",
                other.replace(&long, "[long quoted value omitted]")
            ),
        );
    }
}

#[test]
fn compiler_links_keep_lint_names_through_output_redaction() {
    for version in ["master", "rust-1.95.0"] {
        let index = format!("https://rust-lang.github.io/rust-clippy/{version}/index.html");
        for lint in [
            "literal_detail",
            "needless_borrow",
            "cloned_ref_to_slice_refs",
        ] {
            for ending in ["", "\n", r"\n= help", r"\r\n= help"] {
                let input = format!("help: {index}#{lint}{ending}");
                let expected = format!("help: {MASK}#{lint}{ending}");
                assert_eq!(haider_tools::redact_output_text(&input), expected);
            }
        }
        for suffix in ["Qx5zTm8", "literal_detail?key=Qx5zTm8", OPAQUE] {
            let input = format!("help: {index}#{suffix}");
            assert_eq!(
                haider_tools::redact_output_text(&input),
                format!("help: {MASK}")
            );
        }
    }
}

#[test]
fn escaped_whitespace_does_not_consume_the_start_of_an_assignment() {
    let opaque = "Q7r9V2n8X4m6P3t5Z9k2W8h4R6c8L2b5";
    let secret = "Zq51Ab87Kp42Vm";
    for field in ["token", "refresh_token", "new_password"] {
        for slash in [r"\", "%5C", r"\u005C"] {
            let input = format!("Diagnostic {opaque}{slash}{field}={secret} denied");
            for classify in CLASSIFIERS {
                let output = local(classify, &input);
                assert!(
                    output.starts_with("Diagnostic ") && output.ends_with(" denied"),
                    "{output}"
                );
                assert!(
                    !output.contains(opaque) && !output.contains(secret),
                    "{output}"
                );
            }
        }
    }
}
