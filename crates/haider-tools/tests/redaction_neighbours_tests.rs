//! Check the bytes received by tool users and by the streaming journal.
use haider_tools::{
    OutputRedactor, redact_lockdown_text, redact_output_text, redact_provider_diagnostic,
};

const OPAQUE: &str = "Q7r9V2n8X4m6P3t5Z9k2W8h4R6c8L2b5";
const VALUE: &str = "Zq51Ab87Kp42Vm";
const HIGH: &str = "[REDACTED:high_entropy]";
const SECRET: &str = "[REDACTED:secret_value]";

fn check_rendering(input: &str, expected: &str) {
    assert_eq!(redact_output_text(input), expected, "{input}");
    assert_eq!(redact_provider_diagnostic(input), expected, "{input}");
    for size in [1, 7, 31] {
        let mut stream = OutputRedactor::default();
        let mut bytes = Vec::new();
        for part in input.as_bytes().chunks(size) {
            bytes.extend(stream.push_bytes(part));
        }
        bytes.extend(stream.finish_bytes());
        assert_eq!(bytes, expected.as_bytes(), "{input}, chunks of {size}");
    }
}

#[test]
fn download_fields_and_paths_stay_hidden_beside_assignments() {
    for (field, kind) in [
        ("token", "secret_value"),
        ("api_key", "api_key"),
        ("password", "password"),
        ("PRIVATE_KEY", "secret_value"),
    ] {
        for (path, masked) in [
            (
                format!("?signature={OPAQUE}&"),
                format!("?signature={HIGH}&"),
            ),
            (format!("/{OPAQUE}?"), "?".to_owned()),
        ] {
            check_rendering(
                &format!("GET https://files.example.test/download{path}{field}={VALUE} failed"),
                &format!("GET {HIGH}{masked}{field}=[REDACTED:{kind}] failed"),
            );
        }
    }
}

#[test]
fn url_password_and_private_path_have_separate_masks() {
    for host in ["files.example.test", "localhost:4040", "example.test/files"] {
        check_rendering(
            &format!("GET https://user:{VALUE}@{host}/{OPAQUE}?format=json failed"),
            &format!("GET https://user:[REDACTED:password]@{HIGH}?format=json failed"),
        );
    }
}

#[test]
fn known_formats_keep_their_markers_in_either_order() {
    for (key, kind) in [
        ("sk-Za31Bt92Kp12YwZa31Bt92Kp12Yw", "api_key"),
        ("ghp_aBcDeF0123456789aBcDeF0123456789", "github_token"),
    ] {
        let marker = format!("[REDACTED:{kind}]");
        check_rendering(&format!("{key}&{OPAQUE}"), &format!("{marker}&{HIGH}"));
        check_rendering(&format!("{OPAQUE}&{key}"), &format!("{HIGH}&{marker}"));
    }
}

#[test]
fn length_boundary_holds_beside_short_and_third_fields() {
    for length in [20, 24, 25, 26, 27, 31, 32] {
        let value = &OPAQUE[..length];
        let masked = if length < 26 { value } else { HIGH };
        check_rendering(
            &format!("Response value={value}&token=200&format=json failed"),
            &format!("Response value={masked}&token={SECRET} failed"),
        );
    }
}

#[test]
fn both_ends_of_one_match_survive_as_masks() {
    let fixed = "AKIA0123456789ABCDEF";
    check_rendering(
        &format!("left {OPAQUE}{fixed}{OPAQUE} right"),
        &format!("left {HIGH}[REDACTED:aws_access_key]{HIGH} right"),
    );
    check_rendering(
        &format!("left {OPAQUE}{fixed}{OPAQUE}{fixed}{OPAQUE} right"),
        &format!("left {HIGH}[REDACTED:aws_access_key]{HIGH}[REDACTED:aws_access_key]{HIGH} right"),
    );
}

#[test]
fn lockdown_preserves_the_original_match_and_overlap_bounds() {
    let key = "sk-Za31Bt92Kp12YwZa31Bt92Kp12Yw";
    assert_eq!(
        redact_lockdown_text(&format!("value:{OPAQUE}?page=1")),
        format!("value:{HIGH}?page=1")
    );
    assert_eq!(
        redact_lockdown_text(&format!("{OPAQUE}+{key}")),
        format!("{OPAQUE}+[REDACTED:api_key]")
    );
}

#[test]
fn generated_neighbours_hide_every_private_byte_and_keep_clear_words() {
    // All private bytes are uppercase or digits. Public text and delimiters
    // use neither, so even one surviving byte is observable after removing
    // the marker prefix. The plus excludes the public Windows path grammar.
    let fields = [
        "token=XV29WZ",
        "AKIA0123456789ABCDEF",
        "https://user:PW37BJ@host",
        "G7R9V2N8X4M6P3T5Z9K2W8H4R6C8L2B5+",
    ];
    let separators = [
        '&', '?', '#', '|', '!', '@', ':', '=', '/', '+', ' ', '\t', '\n', ',', ';', '~', '[', ']',
        '(', ')', '{', '}', '<', '>', '\'', '"', '`', '\\', '%', '*', '—', '\u{a0}',
    ];
    for sep in separators {
        for first in fields {
            for second in fields {
                let pair = format!("{first}{sep}{second}");
                for group in std::iter::once(pair.clone())
                    .chain(fields.map(|third| format!("{pair}{sep}{third}")))
                {
                    let input = format!("before {group} still readable token=VX89 after");
                    let output = redact_output_text(&input);
                    assert!(output.starts_with("before "), "{input}: {output}");
                    assert!(
                        output.ends_with(&format!(" still readable token={SECRET} after")),
                        "{input}: {output}"
                    );
                    let visible = output.replace("[REDACTED:", "");
                    assert!(
                        !visible
                            .bytes()
                            .any(|b| b.is_ascii_uppercase() || b.is_ascii_digit()),
                        "{input}: {output}"
                    );
                    check_rendering(&input, &output);
                }
            }
        }
    }
}

#[test]
fn assignments_do_not_shorten_passwords_or_erase_known_markers() {
    check_rendering(
        "https://user:before!token=tail@host denied",
        "https://user:[REDACTED:password][REDACTED:secret_value] denied",
    );
    check_rendering(
        "token=abc!AKIA0123456789ABCDEF!xyz denied",
        &format!("token={SECRET}[REDACTED:aws_access_key]{SECRET} denied"),
    );
}

#[test]
fn standalone_material_keeps_its_suffix_hidden_after_a_fixed_length_key() {
    check_rendering(
        "AKIA0123456789ABCDEFxyz\n",
        &format!("[REDACTED:aws_access_key]{HIGH}\n"),
    );
}

#[test]
fn credential_context_precedes_a_readable_source_name() {
    for name in [
        "$convertProviderResponseToDictionary",
        "Synthetic.ProviderDiagnostic+ResponseHandler",
        "convertProviderResponseToDictionarycafé",
    ] {
        check_rendering(name, name);
        for prefix in [
            "Token\t",
            "tOkEn\u{a0}",
            "authorization is ",
            "client_secret is ",
        ] {
            check_rendering(
                &format!("{prefix}{name}; retry."),
                &format!("{prefix}{HIGH}; retry."),
            );
        }
    }
}

#[test]
fn compact_addresses_are_not_source_expressions() {
    for at in ["-at-", "-AT-"] {
        for dot in [".", "-dot-"] {
            check_rendering(
                &format!("Email rue23+test{at}synthetic{dot}example; retry."),
                &format!("Email {HIGH}; retry."),
            );
        }
    }
}
