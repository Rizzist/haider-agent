//! Finite public diagnostic metadata. These predicates never restore arbitrary
//! caller identifiers after entropy masking. See `public_diagnostics.md`.

use std::sync::LazyLock;

static MODELS: LazyLock<Vec<&'static str>> = LazyLock::new(|| {
    include_str!("public_diagnostic_models.txt")
        .lines()
        .collect()
});
static NODE_INTERNALS: LazyLock<Vec<&'static str>> =
    LazyLock::new(|| include_str!("node_internal_modules.txt").lines().collect());
static JDK_MODULES: LazyLock<Vec<&'static str>> =
    LazyLock::new(|| include_str!("jdk_modules.txt").lines().collect());

pub(crate) fn public_model(value: &str) -> bool {
    MODELS.binary_search(&value).is_ok()
}

pub(crate) fn node_internal(value: &str) -> bool {
    NODE_INTERNALS.binary_search(&value).is_ok()
}

pub(crate) fn public_route(host: &str, path: &str) -> bool {
    if host == "type.googleapis.com" {
        return path.strip_prefix("/google.rpc.").is_some_and(|message| {
            matches!(
                message,
                "ErrorInfo"
                    | "RetryInfo"
                    | "DebugInfo"
                    | "QuotaFailure"
                    | "QuotaFailure.Violation"
                    | "PreconditionFailure"
                    | "PreconditionFailure.Violation"
                    | "BadRequest"
                    | "BadRequest.FieldViolation"
                    | "RequestInfo"
                    | "ResourceInfo"
                    | "Help"
                    | "Help.Link"
                    | "LocalizedMessage"
            )
        });
    }
    host == "generativelanguage.googleapis.com"
        && crate::error_templates::GEMINI_QUOTA_METRICS.contains(&format!("{host}{path}").as_str())
}

/// A Java module-qualified stack frame is not a schemeless host/path URL.
/// Only real JDK module names and complete `at module/method(File.java:line)`
/// syntax qualify. The frame itself remains subject to secret/entropy scans.
pub(crate) fn jdk_frame(text: &str, start: usize) -> bool {
    if text[..start].split_whitespace().next_back() != Some("at") {
        return false;
    }
    // URI matching stops at angle brackets, which are valid in JVM constructor
    // names. Validate the complete frame rather than that partial URL match.
    let Some(close) = text[start..].find(')') else {
        return false;
    };
    let end = start + close + 1;
    if text[end..].chars().next().is_some_and(|ch| {
        !ch.is_whitespace() && !matches!(ch, ')' | ']' | '}' | ',' | ';' | '.' | '\'' | '"')
    }) {
        return false;
    }
    let frame = &text[start..end];
    let Some((module, frame)) = frame.split_once('/') else {
        return false;
    };
    if JDK_MODULES.binary_search(&module).is_err() {
        return false;
    }
    let Some((method, location)) = frame.split_once('(') else {
        return false;
    };
    let Some(location) = location.strip_suffix(')') else {
        return false;
    };
    let location_valid = matches!(location, "Native Method" | "Unknown Source")
        || location.rsplit_once(':').is_some_and(|(file, line)| {
            file.ends_with(".java")
                && file
                    .chars()
                    .all(|ch| ch.is_alphanumeric() || matches!(ch, '.' | '_' | '$'))
                && !line.is_empty()
                && line.bytes().all(|byte| byte.is_ascii_digit())
        });
    location_valid
        && method.contains('.')
        && method
            .chars()
            .all(|ch| ch.is_alphanumeric() || matches!(ch, '.' | '_' | '$' | '<' | '>'))
}
