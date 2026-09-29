//! Personal-data pass of the owner-local provider-prose boundary (lane
//! 973-provider-error-detail-fixes, B1): email addresses and echoed request
//! data never reach the local journal, TUI or CLI print.

use super::error_detail::{ProviderProse, classify_provider_prose, local_raw_detail};
use super::local_redact::*;

#[test]
fn url_shield_rejects_segmented_random_material() {
    for (name, url, secret) in [
        (
            "u22",
            "https://api.example.com/Qt5eR8tY/1uI4oP7a/S0dF3gH6/jK9lZ2xC",
            "Qt5eR8tY",
        ),
        (
            "underscore",
            "https://share.example.com/s/Qb7kR2nX_vL4pT6w/report.pdf",
            "Qb7kR2nX_vL4pT6w",
        ),
        (
            "hyphen",
            "https://share.example.com/s/Qb7kR2nX-vL4pT6w/report.pdf",
            "Qb7kR2nX-vL4pT6w",
        ),
        (
            "short-capability",
            "https://share.example.com/s/Qz7kR2nX9vL4pT6/report.pdf",
            "Qz7kR2nX9vL4pT6",
        ),
        (
            "four-char",
            "https://api.example.com/Qa9f/Q2mZ/7pL4/wR8t/Nc3v/B6yH",
            "Qa9f/Q2mZ",
        ),
        (
            "six-char",
            "https://api.example.com/Qa9fT2/Q2mZ7p/L4wR8t/Nc3vB6",
            "Qa9fT2/Q2mZ7p",
        ),
        (
            "twelve-char",
            "https://api.example.com/Qt5eR8tY1uI4/oP7aS0dF3gH6",
            "Qt5eR8tY1uI4",
        ),
        (
            "word-mixed",
            "https://api.example.com/v1/files/Qt5eR8tY1uI4/download",
            "Qt5eR8tY1uI4",
        ),
        (
            "lowercase",
            "https://api.example.com/k/q7x2m9p4z8w3r6t1",
            "q7x2m9p4z8w3r6t1",
        ),
        (
            "random-letters-with-numeric-tail",
            "https://share.example.com/s/Xzqmn123456789/report.pdf",
            "Xzqmn123456789",
        ),
        (
            "hex",
            "https://api.example.com/v2/0f3a9c7e1b5d8f2a/4c6e8a0b2d4f6a8c",
            "0f3a9c7e1b5d8f2a",
        ),
        (
            "alphabetic-segments",
            "https://api.example.com/xavopire/beluzamo/tesijora/quvenapu",
            "xavopire/beluzamo",
        ),
        (
            "userinfo",
            "https://Qc5hT8jW2mN6bV4x@git.example.com/org/repo",
            "Qc5hT8jW2mN6bV4x",
        ),
        (
            "revision",
            "https://github.com/org/repo.git@Qd3gF6hJ9kL2zX5c",
            "Qd3gF6hJ9kL2zX5c",
        ),
    ] {
        let raw = format!("Fetch {url} failed");
        let output = local_raw_detail(&raw);
        assert!(!output.contains(secret), "{name}: {output}");
    }
    let (shielded, values) =
        shield_benign_uris("See https://docs.example.com/issues/123456789012345678901234567890");
    assert!(values.is_empty(), "{shielded}");
    let (shielded, values) = shield_benign_uris("See https://docs.example.com/errors/api123456789");
    assert!(values.is_empty(), "{shielded}");
}

#[test]
fn public_urls_and_small_url_credentials_keep_their_diagnostics() {
    for raw in [
        "See https://docs.example.com/errors/rate-limits for details.",
        "Known issue https://github.com/org/repo/issues/123 (see thread)",
        "Visit https://platform.openai.com/account/api-keys to create a key.",
        "pip install pkg@git+https://github.com/org/repo.git@v1.0 failed",
        "Service account https://iam.example.com/projects/demo/serviceAccounts/bot lacks permission",
        "POST https://api.anthropic.com/v1/messages returned 529",
        "See https://docs.example.com/errors/qadv7-limits for details.",
        "Fetch https://qgv3deploy@registry.example.com/simple failed",
        "Download https://files.pythonhosted.org/packages/py3/r/requests/requests-2.32.3-py3-none-any.whl failed",
        "Endpoint https://us-central1-aiplatform.googleapis.com/v1/projects/demo/locations/us-central1 not found",
        "Model https://huggingface.co/meta-llama/Llama-3.1-8B-Instruct is gated",
    ] {
        assert_eq!(local_raw_detail(raw), raw, "{raw}");
    }
}

#[test]
fn spoken_mailboxes_require_evidence_and_preserve_at_diagnostics() {
    let split_mail = local_raw_detail("Denied for robin.qe5\n@synthetic.example today");
    assert!(!split_mail.contains("qe5"), "{split_mail}");
    let stack_secret = local_raw_detail(
        "TypeError\n    at Object.run (node:internal/modules/cjs/Qt5eR8tY1uI4oP7a:1:2)",
    );
    assert!(!stack_secret.contains("Qt5eR8tY1uI4oP7a"), "{stack_secret}");
    for secret in [
        "robin.qe5 at synthetic.co.uk",
        "robin qe8 at synthetic.example",
        "ROBIN AT SYNTHETIC DOT COM",
        "robin qe8 at synthetic dot ca",
        "robin qe6 at synthetic dot fr",
        "robin a qe2 at synthetic dot example",
    ] {
        let output = local_raw_detail(&format!("Contact {secret} today"));
        assert!(!output.contains(secret), "{secret}: {output}");
    }
    for tld in [
        "ca", "fr", "io", "ai", "dev", "app", "co", "me", "info", "biz",
    ] {
        let secret = format!("robin qe8 at synthetic dot {tld}");
        let output = local_raw_detail(&format!("Contact {secret} today"));
        assert!(!output.contains("qe8"), "{tld}: {output}");
    }
    for keep in [
        "Error raised at main.py line 3",
        "Request timed out at api.example.com after 30s",
        "Request qadv6 timed out at api.example.com after 30s",
        "Connection refused at generativelanguage.googleapis.com",
        "TypeError: x is not a function\n    at Object.run (/app/x.js:1:2)\n    at Module._compile (node:internal/modules/cjs/loader:1105:14)",
        "TypeError qadv5: x is not a function\n    at Object.run (/app/x.js:1:2)",
        "java.lang.NullPointerException\n\tat com.example.Foo.bar(Foo.java:10)",
        "Parse failed at config.yaml: missing key",
        "Model deployed at us-east-1.amazonaws.com is unavailable",
        "listening at 127.0.0.1:8080",
        "served at localhost.localdomain",
        "Error at app.module.ts:12:3",
        "File \"x.py\", line 3, in <module>",
        "at async Promise.all (index 0)",
        "at new Foo (file:///app/a.mjs:3:9)",
        "Invalid value at position dot notation",
        "Error at line dot py",
        "Retry at 10.30 or later",
        "Failed at step 3.2 of 5",
    ] {
        assert_eq!(local_raw_detail(keep), keep, "{keep}");
    }
}

#[test]
fn spoken_mailboxes_preserve_leading_diagnostic_words() {
    for (raw, expected) in [
        (
            "Contact robin qe8 at synthetic.example today",
            "Contact [email redacted] today",
        ),
        (
            "Seat owner robin qe8 at synthetic dot ca has no access",
            "Seat owner [email redacted] has no access",
        ),
        (
            "Denied for robin qe8 at synthetic.example today",
            "Denied for [email redacted] today",
        ),
        (
            "Contact robin a qe2 at synthetic dot example today",
            "Contact [email redacted] today",
        ),
        (
            "Please contact robin qe8 at synthetic.example today",
            "Please contact [email redacted] today",
        ),
    ] {
        assert_eq!(local_raw_detail(raw), expected, "{raw}");
    }
}

#[test]
fn request_echo_keys_cover_js_and_case_variants() {
    for secret in [
        "{ model: 'x', messages: [ { role: 'user', content: 'qs1 private prompt' } ] }",
        "{detail: 'qs13'}",
        "{\"Prompt\":\"qs3 private\"}",
        "{\"systemInstruction\":\"qs4 private\"}",
        "{\"system_instruction\":\"qs4 private\"}",
        "{SystemPrompt: 'qs4 private'}",
        "{'system-prompt': 'qs4 private'}",
        "{contents: ['qs4 private']}",
        "{parts: ['qs4 private']}",
        "{providerRawDetail: 'qs4 private'}",
    ] {
        assert_eq!(local_raw_detail(secret), JSON_OMITTED, "{secret}");
    }
    for keep in [
        "{ code: 'ECONNRESET', errno: -54 }",
        "Upstream error: {\"type\":\"invalid_request_error\",\"message\":\"max_tokens must be <= 8192\"}",
        "Invalid 'tool_choice': must be one of ['none', 'auto', 'required'].",
    ] {
        assert_eq!(local_raw_detail(keep), keep, "{keep}");
    }
}

const ADDRESSES: &[&str] = &[
    "robin.quillv5uf@synthetic.example",
    "robin+billing@synthetic.example",
    "R.Quill_Ops-1@mail.synthetic.co.uk",
    "robin@xn--bcher-kva.example",
    "róbin.quill@synthétic.example",
    "o%quill!ops#1@synthetic.example",
];

#[test]
fn plain_addresses_are_redacted_and_surrounding_prose_is_kept() {
    for address in ADDRESSES {
        let prose = format!("Permission denied for {address}. Contact your admin.");
        let redacted = redact_email_addresses(&prose);
        assert_eq!(
            redacted,
            format!("Permission denied for {EMAIL_REDACTED}. Contact your admin."),
            "{address}"
        );
        for quoted in [
            format!("user '{address}' has no seat"),
            format!("user \"{address}\" has no seat"),
            format!("user `{address}` has no seat"),
            format!("user <{address}> has no seat"),
            format!("(owner: {address})"),
            format!("mailto:{address}"),
            format!("email={address}"),
        ] {
            let redacted = redact_email_addresses(&quoted);
            assert!(!redacted.contains('@'), "{quoted} -> {redacted}");
            assert!(redacted.contains(EMAIL_REDACTED), "{quoted}");
        }
    }
    assert_eq!(
        redact_email_addresses("email=robin@synthetic.example"),
        format!("email={EMAIL_REDACTED}")
    );
}

#[test]
fn common_obfuscations_are_redacted() {
    for obfuscated in [
        "robin.quill [at] synthetic [dot] example",
        "robin.quill(at)synthetic(dot)example",
        "robin.quill {AT} synthetic {DOT} example",
        "robin.quill <at> synthetic.example",
        "robin.quill＠synthetic.example",
        "robin.quill﹫synthetic.example",
        "robin.quill%40synthetic.example",
        "robin.quill&#64;synthetic.example",
        "robin.quill&commat;synthetic.example",
        "robin.quill at synthetic dot example",
        "robin [dot] quill [at] synthetic [dot] example",
    ] {
        let redacted = redact_email_addresses(&format!("Denied for {obfuscated} today"));
        assert!(!redacted.contains("quill"), "{obfuscated} -> {redacted}");
        assert!(
            !redacted.contains("synthetic"),
            "{obfuscated} -> {redacted}"
        );
        assert!(redacted.starts_with("Denied for "), "{redacted}");
        assert!(redacted.ends_with(" today"), "{redacted}");
    }
}

#[test]
fn identifiers_urls_and_remote_targets_are_not_email() {
    for kept in [
        "The model `claude-fixture@20250514` is unavailable.",
        "Model gemini-pro@001 was retired.",
        "Clone git@github.com:synthetic/repo.git and retry.",
        "Run ssh deploy@build.synthetic.example to inspect.",
        "Proxy https://svc@proxy.synthetic.example/v1 refused.",
        "Rate limit reached at 12:00 for tier two.",
        "Look at the docs for details.",
        "Parameter messages[0].content @ index 3 is invalid.",
    ] {
        assert_eq!(redact_email_addresses(kept), kept);
    }
}

#[test]
fn zero_width_characters_cannot_split_an_address_past_the_pattern() {
    let raw = "Denied for robin\u{200b}.quill@synth\u{200d}etic.example";
    let local = local_raw_detail(raw);
    assert!(!local.contains("quill"), "{local}");
    assert!(local.contains(EMAIL_REDACTED), "{local}");
}

#[test]
fn echoed_json_request_data_is_omitted_but_prose_is_kept() {
    for (raw, prefix, suffix) in [
        (
            r#"Invalid request body: {"model":"fixture","messages":[{"role":"user","content":"quillsecret prompt"}]} please fix"#,
            "Invalid request body: ",
            " please fix",
        ),
        (
            r#"{"provider_raw_detail":"x","detail":"quillsecret"}"#,
            "",
            "",
        ),
        (
            r#"Bad input [{"type":"text","text":"quillsecret"}]."#,
            "Bad input ",
            ".",
        ),
        (
            r#"Could not parse {\"messages\":[{\"content\":\"quillsecret\"}]} (escaped)"#,
            "Could not parse ",
            " (escaped)",
        ),
        (
            "Validation failed: [{'type': 'missing', 'input': {'prompt': 'quillsecret'}}]",
            "Validation failed: ",
            "",
        ),
        (
            r#"Truncated echo {"messages":[{"content":"quillsecret and more"#,
            "Truncated echo ",
            "",
        ),
    ] {
        let omitted = omit_structured_echo(raw);
        assert_eq!(omitted, format!("{prefix}{JSON_OMITTED}{suffix}"), "{raw}");
        assert!(!local_raw_detail(raw).contains("quillsecret"), "{raw}");
    }
}

#[test]
fn long_quoted_values_are_omitted_short_ones_kept() {
    let prompt =
        "please summarise the quillsecret quarterly figures for the board meeting tomorrow";
    let raw = format!("Content rejected for field \"input\": \"{prompt}\" (policy).");
    let omitted = omit_structured_echo(&raw);
    assert_eq!(
        omitted,
        format!("Content rejected for field \"input\": {QUOTED_OMITTED} (policy).")
    );
}

#[test]
fn useful_diagnostic_prose_is_unchanged() {
    for kept in [
        "The workspace quillmere has been archived.",
        "Parameter messages[0].content must be a string.",
        "Template {model} placeholder and [REDACTED] tag.",
        "Invalid value for 'temperature': expected a number between 0 and 2.",
        "Your organization Bank of Quillmere does not have access to this model.",
        "quillv5uh quillv5uh quillv5uh",
    ] {
        assert_eq!(local_raw_detail(kept), kept);
    }
}

#[test]
fn unknown_prose_classification_keeps_redacted_local_text() {
    let Some(ProviderProse::Unknown { local_raw }) =
        classify_provider_prose("Permission denied for robin.quillv5uf@synthetic.example")
    else {
        panic!("unknown prose");
    };
    assert_eq!(local_raw, format!("Permission denied for {EMAIL_REDACTED}"));
    let Some(ProviderProse::Unknown { local_raw }) =
        classify_provider_prose(r#"{"provider_raw_detail":"x","detail":"quillv5ug"}"#)
    else {
        panic!("json prose");
    };
    assert_eq!(local_raw, JSON_OMITTED);
}

#[test]
fn extended_mail_forms_and_remote_exemptions() {
    for raw in [
        "robin.quill @ synthetic.example",
        "robin.quill@ synthetic.example",
        "robin.quill @synthetic.example",
        "robin.quill&#x40;synthetic.example",
        "robin.quill&#X40;synthetic.example",
        "robin.quill&#064;synthetic.example",
        "robin.quill＠synthetic．example",
        "robin.quill@synthetic。example",
        "robin.quill at synthetic.example",
        "robin quill at synthetic dot example",
        "\"robin quill\"@synthetic.example",
        "user:robin.quill@synthetic.example:admin",
        "ssh robin.quill@synthetic.example",
        "scp robin@gmail.com",
        "https://robin.quill@synthetic.example",
        "mailto:robin@synthetic.example",
    ] {
        let local = redact_email_addresses(raw);
        assert!(local.contains(EMAIL_REDACTED), "{raw} -> {local}");
        assert!(!local.contains("robin"), "{raw} -> {local}");
    }
    for raw in [
        "git@github.com:org/repo.git",
        "ssh deploy@build.example.com",
        "https://deploy@registry.example.com/simple",
    ] {
        assert_eq!(redact_email_addresses(raw), raw);
        assert_eq!(local_raw_detail(raw), raw);
    }
    let secret_url = local_raw_detail("https://user:hunter2@registry.example.com/simple");
    assert!(secret_url.contains("[REDACTED:password]"), "{secret_url}");
    assert!(!secret_url.contains("hunter2"), "{secret_url}");
}

#[test]
fn useful_identifiers_and_prose_remain_visible() {
    for raw in [
        "pkg@1.0.0-alpha.beta",
        "@types/node@next.canary",
        "gpt-4o@azure.openai",
        "Invalid value at position dot notation",
        "Error at line dot py",
        "publishers/anthropic/models/claude-opus-4@20250514",
        "gemini-1.5-pro@001",
        "@scope/pkg@1.2.3",
        "pkg@latest",
        "@dataclass",
        "@functools.lru_cache",
        "github.com/org/mod@v1.2.3",
        "golang.org/x/tools@latest",
        "registry.io/team/app@sha256:0123456789abcdef",
        "pkg@git+https://github.com/org/repo.git@v1.0",
        "pkg @ https://example.com/pkg.whl",
        "git@github.com:org/repo.git",
        "Permission denied (publickey) for git@github.com.",
    ] {
        assert_eq!(redact_email_addresses(raw), raw);
        assert_eq!(local_raw_detail(raw), raw);
    }
}

#[test]
fn diagnostic_structures_are_kept_and_request_echoes_omitted() {
    for kept in [
        "Error code: 400 - {'error': {'message': 'Unsupported parameter: temperature', 'type': 'invalid_request_error', 'param': 'temperature', 'code': 'unsupported_parameter'}}",
        r#"Upstream error: {"type":"invalid_request_error","message":"max_tokens must be <= 8192"}"#,
        "['none', 'auto', 'required']",
        r#"["low", "medium", "high"]"#,
        "[{'type': 'missing', 'loc': ('body', 'messages'), 'msg': 'Field required'}]",
        r#"{"level":"error","msg":"auth failed","ts":"2026-09-27T00:00:00Z"}"#,
    ] {
        assert_eq!(omit_structured_echo(kept), kept, "{kept}");
    }
    let padded = format!(
        "Error code: 400 - {{'error': {{'message': '{}'}}}}",
        "x".repeat(256)
    );
    for omitted in [
        "Error code: 400 - {'error': {'message': 'Unsupported parameter', 'messages': []}}",
        padded.as_str(),
        r#"Upstream error: {"type":"invalid_request_error","messages":[]}"#,
        r#"[{"role":"user","content":"private"}]"#,
        "[{'type': 'missing', 'input': {'messages': []}}]",
        r#"{"level":"error","msg":"auth failed","prompt":"private"}"#,
    ] {
        assert!(
            omit_structured_echo(omitted).contains(JSON_OMITTED),
            "{omitted}"
        );
    }
    assert_eq!(
        redact_local_personal_data(r#"Denied: {"email":"robin@synthetic.example"}"#),
        r#"Denied: {"email":"[email redacted]"}"#,
    );
    let long = "x".repeat(80);
    assert_eq!(
        omit_structured_echo(&format!("{{'msg': '{long}'}}")),
        "{'msg': '[long quoted value omitted]'}"
    );
    let mut boundary = "{'msg':'ok'".to_owned();
    while boundary.chars().count() < 254 {
        boundary.push(' ');
    }
    boundary.push('}');
    assert_eq!(boundary.chars().count(), 255);
    assert_eq!(omit_structured_echo(&boundary), boundary);
    let unicode = boundary.replacen(' ', "é", 1);
    assert_eq!(unicode.chars().count(), 255);
    assert!(unicode.len() >= 256);
    assert_eq!(omit_structured_echo(&unicode), unicode);
    boundary.insert(boundary.len() - 1, ' ');
    assert_eq!(omit_structured_echo(&boundary), JSON_OMITTED);
    let long_enum = format!("[{}]", ["'identifier'"; 30].join(", "));
    assert!(long_enum.chars().count() > 256);
    assert_eq!(omit_structured_echo(&long_enum), long_enum);
}

#[test]
fn neutralization_precedes_every_secret_scanner() {
    for raw in [
        "sk-proj-AbCdEfGhIjKlMnOpQrStUvWxYz0123456789AbCd",
        "sk-proj-AbCdEfGhIjKlMnOpQr\u{200b}StUvWxYz0123456789AbCd",
        "sk-ant-api03-AbCdEfGhIj\u{200b}KlMnOpQrStUvWxYz0123456789AbCdEfGhIjKl",
        "robin.quill\u{00ad}@synthetic.example",
        "robin.quill\u{0000}@synthetic.example",
    ] {
        let local = local_raw_detail(raw);
        assert!(!local.contains("AbCdEfGh"), "{local}");
        assert!(!local.contains("robin.quill"), "{local}");
    }
}
