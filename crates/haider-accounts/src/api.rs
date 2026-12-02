use super::*;

/// Crate marker used by the workspace self-test.
pub const CRATE_NAME: &str = "haider-accounts";

/// Result type used by account, vault, and resolver operations.
pub type AccountsResult<T> = Result<T, HaiderError>;

/// Builds this crate's [`HaiderError`] (never a `details` payload, and — per
/// the redaction law — never secret bytes in `message`).
pub(crate) fn accounts_error(
    code: ErrorCode,
    message: impl Into<String>,
    retryable: bool,
) -> HaiderError {
    HaiderError::new(code, message, retryable)
}
