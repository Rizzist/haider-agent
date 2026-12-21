//! Credential labels shared by tool output and provider diagnostics.
//! A label supplies context. Each scanner still checks the value itself.

use regex::Regex;
use std::sync::LazyLock;

// Both local assignment recognition and scanner-context preservation use this
// grammar. Include the shared scanner's field aliases and namespaces, with the
// local policy's plurals and spaced forms; the value still needs secret shape.
pub const CREDENTIAL_FIELD: &str = r"_?(?:[A-Za-z][A-Za-z0-9]*[_-])*(?:(?:(?:api|access|refresh|client|security|secret|private|x[ _-]api)[ _-]*)?(?:keys?|tokens?|secrets?|passwords?|credentials?|auth(?:orization)?s?|bearers?)|passwd|pass[ _-]?phrases?|auth[ _-]?tokens?)";

const AUTH_SCHEME_PREFIX: &str = r"(?:Token|Bearer|Basic)\s+";

#[allow(clippy::expect_used)]
pub static LABELED_TOKEN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(r#"(?i)\b({CREDENTIAL_FIELD}\b(?:\\*["'])?\s*(?:[:=]\s*|\s+is\s+)(?:{AUTH_SCHEME_PREFIX})?|{AUTH_SCHEME_PREFIX})"#))
        .expect("explicitly labeled credential")
});

#[allow(clippy::expect_used)]
pub static AUTH_SCHEME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(r"(?i)\b{AUTH_SCHEME_PREFIX}")).expect("diagnostic auth scheme")
});
