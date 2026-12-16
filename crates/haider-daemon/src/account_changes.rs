//! Account lifecycle tree and the existing reviewed persistence adapters.
//!
//! These modules share daemon-private types, so extracting a crate would create
//! a dependency cycle. Keep them together without an inherited forbid; the raw
//! source guard admits only the existing, exact allowance attributes here.
#[path = "accounts.rs"]
pub(crate) mod accounts;
#[path = "haider_code_plan.rs"]
pub(crate) mod haider_code_plan;
#[path = "oauth.rs"]
pub(crate) mod oauth;
#[path = "provider_registry.rs"]
pub(crate) mod provider_registry;
#[path = "session_hub/mod.rs"]
pub(crate) mod session_hub;
#[path = "ssh/mod.rs"]
pub(crate) mod ssh;
