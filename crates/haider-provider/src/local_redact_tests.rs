//! Personal-data pass of the owner-local provider-prose boundary (lane
//! 973-provider-error-detail-fixes, B1): email addresses and echoed request
//! data never reach the local journal, TUI or CLI print.

use super::error_detail::{ProviderProse, classify_provider_prose, local_raw_detail};
use super::local_redact::*;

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
