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
    let (shielded, values) = shield_benign_uris(
        "See https://docs.example.com/issues/123456789012345678901234567890",
        None,
    );
    assert!(
        !values.join("").contains("123456789012345678901234567890"),
        "{shielded}"
    );
    let (shielded, values) =
        shield_benign_uris("See https://docs.example.com/errors/api123456789", None);
    assert!(!values.join("").contains("api123456789"), "{shielded}");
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
        "Download https://files.pythonhosted.org/packages/py3/r/requests/requests-2.32.3-py3-none-any.whl failed",
        "Endpoint https://us-central1-aiplatform.googleapis.com/v1/projects/demo/locations/us-central1 not found",
        "Model https://huggingface.co/meta-llama/Llama-3.1-8B-Instruct is gated",
        "See https://pypi.org/project/openai/1.2.3/ for the release",
        "See https://www.npmjs.com/package/@anthropic-ai/sdk for the client",
        "Fetch https://registry.npmjs.org/@anthropic-ai/sdk/-/sdk-0.39.0.tgz failed",
        "See https://platform.openai.com/docs/models/gpt-4o for limits",
        "Model https://huggingface.co/google/gemma-2-9b-it is gated",
        "POST https://generativelanguage.googleapis.com/v1beta/models/gemini-1.5-pro:generateContent returned 500",
        "Check https://status.anthropic.com for incidents",
        "See https://crates.io/crates/serde/1.0.0 for Rust",
        "See https://docs.rs/serde/latest/serde/ for API docs",
        "Known issue https://gitlab.com/org/repo/issues/123 (see thread)",
        "See https://docs.example.com/releases/2024-01-31 for details",
        "See https://platform.openai.com:443/docs/models/gpt-4o for limits",
        "Endpoint http://[::1]:8080/v1/messages refused",
        "Endpoint http://[::1] refused",
        "https://api.openai.com/v1/embeddings",
        "https://api.openai.com/v1/images/generations",
        "https://api.openai.com/v1/audio/transcriptions",
        "http://localhost:11434/api/generate",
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
            "Denied for Email robin qe8 at synthetic.example today",
            "Denied for Email [email redacted] today",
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
fn diagnostic_at_host_corpus_stays_verbatim() {
    for raw in [
        "Upstream unreachable at api.example.com after 3 retries",
        "Rate limited at api.openai.com; retry after 20s",
        "Rate Limited at api.openai.com; retry after 20s",
        "Quota exceeded at generativelanguage.googleapis.com",
        "Quota Exceeded at generativelanguage.googleapis.com",
        "Certificate expired at api.example.com",
        "Certificate Expired at api.example.com",
        "Got HTTP 503 at api.example.com",
        "Error 429 at api.openai.com",
        "gpt-4o at api.openai.com returned 500",
        "gpt4o at api.openai.com returned 500",
        "HTTP503 at api.example.com",
        "Qwen2.5 at api.example.com is unavailable",
        "Model roberta2 at api.example.com is unavailable",
        "Model Text-Encoder at api.example.com is unavailable",
        "claude-3-5-sonnet at us-east5-aiplatform.googleapis.com is overloaded",
        "Deployed 1.2.3 at registry.example.com",
        "Node v20.11.0 at registry.npmjs.org rejected the tarball",
        "See status at status.openai.com",
        "See Status at status.openai.com",
        "Read docs at docs.anthropic.com",
        "Retrying in 5s at api.example.com",
        "Proxy blocked at proxy.corp.example",
        "Contact qe5 at utils.py",
        "Rate limited at api dot com",
        "quota at api dot com",
        "HTTP 503 at api dot com",
        "HTTP AT api DOT com",
        "Resource Exhausted at api.example.com",
        "TLS Handshake at api.example.com",
        "java.lang.IllegalStateException: qo9k3\n\tat com.example.net.Client.send(Client.java:88)",
        "Handshake aborted at api dot com",
    ] {
        assert_eq!(local_raw_detail(raw), raw, "{raw}");
    }
}

#[test]
fn mailbox_evidence_survives_parentheses_and_spelled_forms() {
    for secret in [
        "alex qe8 at synthetic.example",
        "sam a qe2 at synthetic dot example",
        "Taylor Qoriver at synthetic.example. Retry later (see docs)",
        "jo at synthetic dot com",
        "alex.Exception at mail.sub.synthetic.example(primary)",
        "robin.qo9a at synthetic.example (primary)",
        "robin.qo9a at synthetic.example(primary)",
        "robin.qo9b at synthetic.example. Request failed (code 403)",
        "Robin Qoquill at synthetic.example. Retry later (see docs)",
        "qorobin at synthetic dot com",
        "qorobin AT synthetic DOT com",
        "robin-qoquill at synthetic.example",
        "robin.qo9d -at- synthetic.example",
        "robin.qo9e @ synthetic . example",
    ] {
        let raw = format!("Contact {secret} today");
        let output = local_raw_detail(&raw);
        assert!(!output.contains(secret), "{output}");
        assert!(output.contains(EMAIL_REDACTED), "{output}");
    }
    assert_eq!(
        local_raw_detail("qorobin at synthetic dot com"),
        EMAIL_REDACTED
    );
    assert_eq!(
        local_raw_detail("Qorobin AT synthetic DOT com"),
        EMAIL_REDACTED
    );
}

#[test]
fn url_components_require_positive_dictionary_evidence() {
    for token in [
        "QkReTaMoPlIsWeNaDoBu",
        "qkretamoplisweanodbuxenarotipalm",
        "QKRETAMOPLISWEANODBUXENAROTIPALM",
        "482913750264",
    ] {
        let output = local_raw_detail(&format!("Token {token} rejected"));
        assert!(!output.contains(token), "{output}");
    }
    assert_eq!(local_raw_detail("Token expired"), "Token expired");
    for secret in [
        "QkReTaMoPlIsWeNaDoBu",
        "qkretamoplisweanodbuxenarotipalm",
        "QKRETAMOPLISWEANODBUXENAROTIPALM",
        "Qretonalupe-Xamoriteluna-Vekaposimura",
        "482913750264/918273645501/736451829037",
        "4333/1851/7837/3794",
        "12/34/56/78",
        "12-34-56-78",
        "12_34_56_78",
        "482913750264.918273645501",
        "482913750264.918273645501.736451829037",
    ] {
        let raw = format!("Open https://share.example.com/s/{secret}/report.pdf failed");
        let output = local_raw_detail(&raw);
        assert!(!output.contains(secret), "{output}");
        assert!(output.contains("https://share.example.com/"), "{output}");
    }
    for secret in ["qwmzkxtrplvbnfdci", "xq7vmzkwplrtbot", "git", "deploy"] {
        let output = local_raw_detail(&format!("Clone https://{secret}@git.example.com/org/repo"));
        assert!(!output.contains(&format!("{secret}@")), "{output}");
        assert!(
            output.contains("https://[REDACTED:high_entropy]@"),
            "{output}"
        );
    }
    let output = local_raw_detail(
        "Fetch https://api.example.com/v1/files?sig=Qe4rT7yU0iO3#code=Qg7hK0lP3oI6uY9t",
    );
    assert!(!output.contains("Qe4rT7yU0iO3"), "{output}");
    assert!(!output.contains("Qg7hK0lP3oI6uY9t"), "{output}");
    let bare_query = local_raw_detail("See https://api.example.com/v1/files?public");
    assert!(!bare_query.contains("?public"), "{bare_query}");
    let public_secret = local_raw_detail(
        "See https://github.com/org/repo/issues/QkReTaMoPlIsWeNaDoBu?token=abc123",
    );
    assert!(
        !public_secret.contains("QkReTaMoPlIsWeNaDoBu"),
        "{public_secret}"
    );
    assert!(!public_secret.contains("abc123"), "{public_secret}");
    for (raw, atom) in [
        ("See https://platform.openai.com/account/4o", "4o"),
        (
            "See https://platform.openai.com/docs-private/models/4o",
            "4o",
        ),
        (
            "See https://docs.evilgoogleapis.com/models/v1beta",
            "v1beta",
        ),
    ] {
        let output = local_raw_detail(raw);
        assert!(!output.contains(atom), "{raw}: {output}");
        assert!(
            output.contains("[REDACTED:high_entropy]"),
            "{raw}: {output}"
        );
    }
    let fake_region = local_raw_detail(
        "POST https://generativelanguage.googleapis.com/v1/projects/demo/locations/us-quzamoti1 failed",
    );
    assert!(!fake_region.contains("us-quzamoti1"), "{fake_region}");
    let ftp =
        local_raw_detail("Fetch ftp://deploy:secret@files.example.com/482913750264/report.pdf");
    assert!(!ftp.contains("deploy:secret"), "{ftp}");
    assert!(!ftp.contains("482913750264"), "{ftp}");
    let sentinel =
        local_raw_detail("\u{e000} Open https://share.example.com/s/QkReTaMoPlIsWeNaDoBu");
    assert!(!sentinel.contains("QkReTaMoPlIsWeNaDoBu"), "{sentinel}");
}

#[test]
fn seeded_token_alphabets_cannot_bypass_url_default_deny() {
    let mut state = 0x9e37_79b9_7f4a_7c15u64;
    for alphabet in [
        "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789",
        "abcdefghijklmnopqrstuvwxyz0123456789",
        "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz",
        "abcdefghijklmnopqrstuvwxyz",
        "ABCDEFGHIJKLMNOPQRSTUVWXYZ",
        "0123456789abcdef",
        "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_",
        "0123456789",
    ] {
        for len in [8, 12, 16, 20, 24, 32, 40] {
            for _ in 0..3 {
                let token: String = (0..len)
                    .map(|_| {
                        state ^= state << 13;
                        state ^= state >> 7;
                        state ^= state << 17;
                        alphabet.as_bytes()[(state % alphabet.len() as u64) as usize] as char
                    })
                    .collect();
                let host_input = format!("Fetch https://{token}.tunnel.example.com/hook");
                assert_eq!(local_raw_detail(&host_input), host_input);
                let prose = format!("Token {token} rejected");
                if token.chars().any(char::is_numeric)
                    || token.chars().any(char::is_uppercase)
                        && token.chars().any(char::is_lowercase)
                    || token.bytes().all(|byte| byte.is_ascii_hexdigit())
                    || haider_tools::redact_output_text(&prose) != prose
                {
                    assert!(!local_raw_detail(&prose).contains(&token), "{prose}");
                } else {
                    assert_eq!(local_raw_detail(&prose), prose);
                }
                let split = token
                    .as_bytes()
                    .chunks(4)
                    .map(|chunk| String::from_utf8_lossy(chunk))
                    .collect::<Vec<_>>()
                    .join("/");
                for (raw, secret) in [
                    (
                        format!("Open https://share.example.com/s/{token}/report.pdf"),
                        token.as_str(),
                    ),
                    (
                        format!("Clone https://{token}@git.example.com/org/repo"),
                        token.as_str(),
                    ),
                    (
                        format!("Fetch https://api.example.com/v1/files?token={token}"),
                        token.as_str(),
                    ),
                    (
                        format!("pip install pkg@git+https://github.com/org/repo.git@{token}"),
                        token.as_str(),
                    ),
                    (
                        format!("Fetch https://api.example.com/{split}/x"),
                        split.as_str(),
                    ),
                ] {
                    let output = local_raw_detail(&raw);
                    assert!(!output.contains(secret), "{raw}: {output}");
                }
            }
        }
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
        "{\"inputs\":\"qs4 private\"}",
        "map[content:qs4 private role:user]",
        "{Model:m Messages:[{Role:user Content:qs4 private}]}",
        "{\"content\"=>\"qs4 private\"}",
        "{:content => 'qs4 private'}",
        "{Model:m\tContent:qs4 private}",
        "Message(role='user', content='qs4 private')",
        "Message(content='qs4 private')",
        "Message(content='qs4 private",
        r#"\"{\\\"content\\\":\\\"qs4 private\\\"}\""#,
    ] {
        let output = local_raw_detail(secret);
        assert!(output.contains(JSON_OMITTED), "{secret}: {output}");
        assert!(!output.contains("qs4 private"), "{secret}: {output}");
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
    for scheme in ["http", "https", "ftp", "s3", "gs", "ssh", "custom+v1"] {
        let input = format!("Proxy {scheme}://svc@proxy.synthetic.example/v1 refused.");
        assert_eq!(redact_email_addresses(&input), input);
    }
    for scope in ["types", "org", "team-name", "team_name"] {
        let input = format!("@{scope}/node@next.canary");
        assert_eq!(redact_email_addresses(&input), input);
    }
    for path in [
        "packages/@quill-public/client-runtime-network@next.canary",
        "packages/client-runtime-network@next.canary",
        "packages/client-runtime-network@1.2.3-alpha.beta",
        r"C:\workspace\packages\@quill-public\client-runtime-network@next.canary",
    ] {
        for input in [
            path.to_owned(),
            format!("Package ({path}) failed."),
            format!("source={path}"),
            format!("build.source={path}"),
            format!("πηγή={path}"),
        ] {
            assert_eq!(redact_email_addresses(&input), input);
        }
    }
    for input in [
        "client-runtime-network@next.canary",
        "email=packages/@quill-public/client-runtime-network@next.canary",
        "email:packages/@quill-public/client-runtime-network@next.canary",
        "contact_email = packages/@quill-public/client-runtime-network@next.canary",
        "contact.email=packages/client-runtime-network@next.canary",
        "contact:email=packages/client-runtime-network@next.canary",
        "contact.email=packages/@quill-public/client-runtime-network@next.canary",
        "contact:email=packages/@quill-public/client-runtime-network@next.canary",
        "packages/@quill-public/robin.quill@next.canary",
        "packages/@quill-public/client-runtime-network@synthetic.example",
        "packages/@quill-public/client-runtime-network@next.canary/extra",
        "packages/@quill-public/client-runtime-network@next.canary\u{301}QvBlue7x",
        "packages/@quill-public/client-runtime-network@next.canary!QvBlue7x",
        "packages/@quill-public/client-runtime-network@next.canary.QvBlue7x",
    ] {
        let output = redact_email_addresses(input);
        assert!(output.contains(EMAIL_REDACTED), "{input}: {output}");
        assert!(!output.contains("@next.canary"), "{input}: {output}");
    }
    for prefix in [
        "pkg@1.0.0-alpha.beta",
        "gpt-4o@azure.openai",
        "@quill/node@next.canary",
    ] {
        for suffix in [
            "!QvBlue7x",
            ".:QvBlue7x",
            "\u{301}QvBlue7x",
            "\u{338}QvBlue7x",
        ] {
            let input = format!("Request {prefix}{suffix} failed.");
            let output = redact_email_addresses(&input);
            assert!(!output.contains(prefix), "{input}: {output}");
            assert!(!output.contains("QvBlue7x"), "{input}: {output}");
        }
    }
    for address in [
        "r@synthetic.example",
        "r(at)synthetic(dot)example",
        "r at synthetic dot example",
    ] {
        let input = format!("Request @s/n@next.canary!QvBlue7x!{address} failed.");
        let output = redact_email_addresses(&input);
        for value in ["QvBlue7x", "synthetic", "example"] {
            assert!(!output.contains(value), "{input}: {output}");
        }
    }
    for input in [
        "Contact robin@synthetic.example at docs.example.com",
        "Contact robin@synthetic.example at docs.example.com/help",
    ] {
        assert_eq!(
            redact_email_addresses(input),
            input.replace("robin@synthetic.example", EMAIL_REDACTED)
        );
    }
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
        "robin.quill@synthetic。example",
        "robin.quill at synthetic.example",
        "Email robin quill at synthetic dot example",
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
        if raw.starts_with("https://") {
            assert!(!local_raw_detail(raw).contains("deploy@"));
        } else {
            assert_eq!(local_raw_detail(raw), raw);
        }
    }
    let secret_url = local_raw_detail("https://user:hunter2@registry.example.com/simple");
    assert!(
        secret_url.contains("[REDACTED:high_entropy]"),
        "{secret_url}"
    );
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
        "registry.io/docs/app@latest",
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
    assert_eq!(omit_structured_echo(&padded), padded);
    let padded_request = format!("{{'metadata': '{}'}}", "x".repeat(256));
    for omitted in [
        "Error code: 400 - {'error': {'message': 'Unsupported parameter', 'messages': []}}",
        padded_request.as_str(),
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
fn long_provider_error_messages_remain_visible_with_secrets_masked() {
    let message = "messages.0.content.1.image.source.base64.data: Image does not match the provided media type image/png";
    let raw = format!(
        r#"{{"type":"error","error":{{"type":"invalid_request_error","message":"{message}"}}}}"#
    );
    assert_eq!(local_raw_detail(&raw), raw);
    let spaced = format!(r#"{{ "error" : {{ "message" : "{message}" }} }}"#);
    assert_eq!(local_raw_detail(&spaced), spaced);
    let boundary = format!("{}end", "diagnostic ".repeat(7));
    assert_eq!(boundary.len(), 80);
    let at_limit = format!(r#"{{"error":{{"message":"{boundary}"}}}}"#);
    assert_eq!(local_raw_detail(&at_limit), at_limit);
    let secret = "robin.qo9z@synthetic.example";
    let with_secret = raw.replace("Image does", &format!("{secret}: Image does"));
    let output = local_raw_detail(&with_secret);
    assert!(!output.contains(secret), "{output}");
    assert!(output.contains("Image does not match"), "{output}");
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

#[test]
fn round5_gate_corpus_matches_the_local_policy() -> Result<(), serde_json::Error> {
    #[derive(serde::Deserialize)]
    struct Case {
        name: String,
        input: String,
        expect: String,
        secret: String,
    }
    let cases: Vec<Case> =
        serde_json::from_str(include_str!("../tests/fixtures/local_redact_round5.json"))?;
    for case in cases {
        let output = local_raw_detail(&case.input);
        if case.expect == "keep" {
            assert_eq!(output, case.input, "{}", case.name);
        } else {
            assert!(!output.contains(&case.secret), "{}: {output}", case.name);
        }
    }
    Ok(())
}

#[test]
fn url_digit_budget_is_global_and_calendar_dates_are_strict() {
    for suffix in [
        "482:913:750:264",
        "482@913@750@264",
        "482.913/750.264",
        "482/v913/750/v264",
        "482/a/913/a/750/a/264",
        "482+913+750+264",
        "482~913~750~264",
        "482_913_750_264",
        "4829-07/1234-05/9876-11",
        "2024-01-01/2025-02-02",
        "v123/v456/v789",
        "1.2.3/4.5.6/7.8.9",
        "482?token_913_750=264",
        "482?key_913=750#264",
        "2024-13-01",
        "2024-02-30",
        "2023-02-29",
        "0000-01-01",
        "1.2345",
        "1.2.3.4",
        "v1234",
        "2024-01",
    ] {
        let output = local_raw_detail(&format!("https://files.example.com/{suffix}"));
        assert!(!output.contains(suffix), "{suffix}: {output}");
        if suffix.bytes().filter(u8::is_ascii_digit).count() > 6 {
            let prefix = "https://files.example.com/";
            assert!(output.starts_with(prefix), "{output}");
            assert!(
                !output[prefix.len()..].bytes().any(|b| b.is_ascii_digit()),
                "{output}"
            );
        }
    }
    for suffix in [
        "v1",
        "v2.3",
        "1.2.3",
        "v12.34",
        "2024-02-29",
        "2000-02-29",
        "2025-01-31",
    ] {
        let raw = format!("https://files.example.com/{suffix}");
        assert_eq!(local_raw_detail(&raw), raw);
    }
}

#[test]
fn round5_spoken_mailbox_evidence_excludes_identifiers_and_frames() {
    for raw in [
        "System.InvalidOperationException: qo12k5\n   at MyApp.Program.Main() in /app/Program.cs:line 12",
        "Robin Qoquill at MyApp.Program.Main() in /app/Program.cs:line 12",
        "Robin Qoquill at com.example.run(Client.java:88)",
        "Stack trace:\n   at ns.app.call(file.js:1:2)",
        "Model robin.qo12 at synthetic.example is unavailable",
        "Look at this dot com bubble",
        "Contact worker3 at api.example.com",
        "Replica worker3 at api.example.com",
        "Contact db-primary at db.example.com",
        "Contact WEIRD_FAILURE at api.example.com",
        "Contact weird_failure at api.example.com",
        "Contact rate_limit_exceeded at api.openai.com",
        "Contact report.pdf at files.example.com",
    ] {
        assert_eq!(local_raw_detail(raw), raw, "{raw}");
    }
    for raw in [
        "Contact qorobin at gmail.com",
        "qorobin at gmail.com",
        "Contact qorobin at synthetic.example",
        "Seat qo12g at synthetic.example is taken",
        "Denied for robin qe8 at synthetic.example today",
        "robin+qo12f at synthetic.example",
        "robin.qo12a at synthetic.example (primary)",
        "Contact robin.qo12 at ns.app.call(file.js:1:2)",
    ] {
        assert!(local_raw_detail(raw).contains(EMAIL_REDACTED), "{raw}");
    }
}

#[test]
fn fragments_and_host_scoped_model_atoms_are_never_exempted() {
    for (raw, secret) in [
        (
            "https://app.example.com/cb#code=Qg7hK0lP3oI6uY9t",
            "Qg7hK0lP3oI6uY9t",
        ),
        ("https://share.example.com/s/70b", "70b"),
        ("https://share.example.com/models/Qwen2.5", "Qwen2.5"),
    ] {
        assert!(!local_raw_detail(raw).contains(secret), "{raw}");
    }
    for route in [
        "/v1/responses",
        "/v1/chat/completions",
        "/v1/messages",
        "/api/v1/responses",
        "/v1/audio/transcriptions",
        "/v2/rerank",
        "/v1beta/models",
    ] {
        let prefix = format!("https://api.deepseek.com{route}");
        let raw = format!("{prefix}?key=826493751204#826493751204");
        let output = local_raw_detail(&raw);
        assert!(output.starts_with(&prefix), "{output}");
        assert!(!output.contains("826493751204"), "{output}");
    }
    let output = local_raw_detail("https://api.x.ai/v1/responses/482:913:750:264");
    assert!(
        output.starts_with("https://api.x.ai/v1/responses/"),
        "{output}"
    );
    assert!(!output.contains("482"), "{output}");
}

#[test]
fn labelled_credentials_cover_labels_separators_case_and_phrasing() {
    for label in [
        "token",
        "key",
        "API key",
        "secret",
        "Password",
        "BEARER",
        "credential",
    ] {
        for separator in [":", "=", " is "] {
            for value in ["QkReTaMoPlIsWeNaDoBu", "qo12value/with.dots+tag"] {
                let raw = format!("Invalid {label}{separator}{value} was rejected");
                assert!(!local_raw_detail(&raw).contains(value), "{raw}");
            }
        }
    }
    for raw in [
        "password=\"qr5 quoted password\"",
        "token 'qr5 spaced token' rejected",
        r#"API KEY: "qr5\\escaped quote" was rejected"#,
    ] {
        let output = local_raw_detail(raw);
        assert!(!output.contains("qr5"), "{raw}: {output}");
        assert!(!output.contains("abc"), "{raw}: {output}");
    }
    let url = local_raw_detail("https://token:abc@api.deepseek.com/v1/responses");
    assert!(url.contains("@api.deepseek.com/v1/responses"), "{url}");
    assert!(!url.contains("abc"), "{url}");
    // F1: scheme context is judged before the public-URI exception.
    for masked in [
        "Token https://api.x.ai/v1/responses",
        "Token \"https://api.x.ai/v1/responses\"",
    ] {
        let local = local_raw_detail(masked);
        assert!(!local.contains("https://api.x.ai/v1/responses"), "{local}");
        assert!(local.contains("[REDACTED:high_entropy]"), "{local}");
    }
    for keep in [
        "credential='abc'",
        "Token abc",
        "API key abc",
        "Token expired",
        "Invalid token at position 12",
        "API key not valid.",
        "Key is missing",
    ] {
        assert_eq!(local_raw_detail(keep), keep);
    }
}

#[test]
fn labelled_basic_values_recognize_complete_introducers() {
    // Both callers of the labelled-value policy must recognize a scheme even
    // when an assignment separator directly touches it. Exercise this pass
    // independently so an earlier scheme pass cannot hide a local regression.
    for field in ["Authorization", "auth_token"] {
        for separator in [":", "="] {
            for gap in ["", " ", "\t"] {
                for scheme in ["Basic", "basic", "BASIC"] {
                    for whitespace in [" ", "  ", "\t", "\n", "\u{a0}", "\u{2003}", "\u{2028}"] {
                        for quote in ["", "\"", "'"] {
                            let prefix =
                                format!("Denied {field}{separator}{gap}{scheme}{whitespace}");
                            // Synthetic lowercase base64 for j:1j:1 has no
                            // ordinary mixed-case or numeric shape evidence.
                            let input = format!("{prefix}{quote}ajoxajox{quote}; retry.");
                            assert_eq!(
                                redact_labeled_tokens(&input),
                                format!("{prefix}{quote}[REDACTED:high_entropy]{quote}; retry."),
                                "{input}"
                            );
                            let prose = format!("{prefix}{quote}software{quote}; retry.");
                            assert_eq!(redact_labeled_tokens(&prose), prose);
                        }
                    }
                }
            }
        }
    }
}
