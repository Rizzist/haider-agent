use super::*;

use haider_protocol::ids::ArtifactRef;
use haider_protocol::tool::ImageBlockRef;

/// Crate marker used by the workspace self-test.
pub const CRATE_NAME: &str = "haider-store";

/// Result type used by both durability ports.
pub type StoreResult<T> = Result<T, HaiderError>;

/// Content-addressed storage for immutable artifact bytes.
pub trait Cas: Send + Sync {
    /// Durably writes bytes and returns their BLAKE3 content address.
    fn put(&self, bytes: &[u8]) -> StoreResult<ArtifactRef>;

    /// Durably writes one reference group. Implementations may coalesce the
    /// final device-cache flush while preserving a plain file+directory sync
    /// for every newly published object.
    fn put_batch(&self, blobs: &[Vec<u8>]) -> StoreResult<Vec<ArtifactRef>> {
        blobs.iter().map(|bytes| self.put(bytes)).collect()
    }

    /// Durably streams a file into the CAS without loading it as one buffer.
    fn put_file(&self, path: &std::path::Path) -> StoreResult<ArtifactRef>;

    /// Validates, bounds, and durably stores one PNG/JPEG image.
    fn put_image(&self, _bytes: Vec<u8>, _media_type: &str) -> StoreResult<ImageBlockRef> {
        Err(HaiderError::new(
            ErrorCode::InvalidArgument,
            "this CAS implementation does not admit tool images",
            false,
        ))
    }

    /// Reads and verifies bytes. Hash mismatch is reported as store corruption.
    fn get(&self, artifact: &ArtifactRef) -> StoreResult<Vec<u8>>;

    /// Reads and verifies bytes without allocating beyond a caller-owned cap.
    /// Implementations backed by files should reject from metadata before
    /// allocating the result buffer. The default preserves compatibility for
    /// small in-memory/test stores while still enforcing the returned bound.
    fn get_bounded(&self, artifact: &ArtifactRef, max_bytes: u64) -> StoreResult<Vec<u8>> {
        let bytes = self.get(artifact)?;
        if bytes.len() as u64 > max_bytes {
            return Err(HaiderError::new(
                ErrorCode::InvalidArgument,
                format!("CAS object exceeds the {max_bytes}-byte read limit"),
                false,
            ));
        }
        Ok(bytes)
    }

    /// Returns whether the artifact exists and its bytes match its address.
    fn verify(&self, artifact: &ArtifactRef) -> bool;
}

/// Crate-local shorthand for building a [`HaiderError`].
pub(crate) fn store_error(
    code: ErrorCode,
    message: impl Into<String>,
    retryable: bool,
) -> HaiderError {
    HaiderError::new(code, message, retryable)
}

/// `details.durable_run_state` value on the refusal the journal returns when
/// a worker appends anything but `Cancelled` to a run that is durably
/// `cancelling` (the user's cancellation won the race to the journal).
pub const DURABLY_CANCELLING_DETAIL: &str = "cancelling";

/// Whether `error` is the journal's "run is durably cancelling; only
/// Cancelled may follow" refusal. A worker that receives it lost a race with
/// a committed cancellation and must settle the turn as cancelled.
#[must_use]
pub fn is_durably_cancelling_refusal(error: &HaiderError) -> bool {
    error.code == ErrorCode::RunNotActive
        && error
            .details
            .as_ref()
            .and_then(|details| details.get("durable_run_state"))
            .and_then(serde_json::Value::as_str)
            == Some(DURABLY_CANCELLING_DETAIL)
}

/// Current wall-clock time as Unix milliseconds.
pub(crate) fn now_ms() -> StoreResult<u64> {
    use std::time::{SystemTime, UNIX_EPOCH};
    let duration = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|error| {
            store_error(
                ErrorCode::Internal,
                format!("system clock is before Unix epoch: {error}"),
                false,
            )
        })?;
    u64::try_from(duration.as_millis()).map_err(|_| {
        store_error(
            ErrorCode::Internal,
            "current timestamp does not fit u64",
            false,
        )
    })
}

/// Narrows a u64 to SQLite's signed 64-bit INTEGER column type.
pub(crate) fn to_sqlite_integer(value: u64) -> StoreResult<i64> {
    i64::try_from(value).map_err(|_| {
        store_error(
            ErrorCode::InvalidArgument,
            format!("value {value} does not fit SQLite INTEGER"),
            false,
        )
    })
}
