//! Finite public diagnostic metadata. These predicates never restore arbitrary
//! caller identifiers after entropy masking. See `../public_diagnostics.md`.

use std::sync::LazyLock;

static MODELS: LazyLock<Vec<&'static str>> = LazyLock::new(|| {
    include_str!("../public_diagnostic_models.txt")
        .lines()
        .collect()
});
static NODE_INTERNALS: LazyLock<Vec<&'static str>> = LazyLock::new(|| {
    include_str!("../node_internal_modules.txt")
        .lines()
        .collect()
});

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
