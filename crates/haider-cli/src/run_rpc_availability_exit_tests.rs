use super::*;

#[test]
fn provider_availability_refusals_keep_provider_exit_status() {
    for code in [
        "provider_error",
        "provider_timeout",
        "credential_missing",
        "credential_limited",
        "unauthorized",
        "provider_unavailable",
    ] {
        for retryable in [false, true] {
            let error = HeadlessRunError::Rpc {
                stage: "session.create",
                code: code.into(),
                message: "fixture refusal".into(),
                retryable,
            };
            assert_eq!(exit_code_for_error(&error), EX_PROVIDER, "{code}");
            let bootstrap = HeadlessRunError::Bootstrap {
                stage: "model selection",
                code,
                message: "fixture refusal".into(),
                retryable,
            };
            assert_eq!(exit_code_for_error(&bootstrap), EX_PROVIDER, "{code}");
        }
    }
    for code in [
        "internal",
        "busy",
        "PROVIDER_UNAVAILABLE",
        " provider_unavailable",
        "provider_unavailable_extra",
        "provider_unavailable ",
        "",
    ] {
        for retryable in [false, true] {
            let error = HeadlessRunError::Rpc {
                stage: "session.create",
                code: code.into(),
                message: "unknown refusal".into(),
                retryable,
            };
            assert_eq!(exit_code_for_error(&error), EX_SOFTWARE, "{code}");
            let bootstrap = HeadlessRunError::Bootstrap {
                stage: "model selection",
                code,
                message: "unknown refusal".into(),
                retryable,
            };
            assert_eq!(exit_code_for_error(&bootstrap), EX_SOFTWARE, "{code}");
        }
    }
}
