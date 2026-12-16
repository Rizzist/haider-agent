//! haider-verify — part of the Haider Code harness.
//!
//! Scaffold crate (v0.0.1). Contracts land in W0/A2; implementation follows the
//! build guide waves. Tests live in `tests/` — never inline (workspace rule).

#![cfg_attr(not(test), forbid(clippy::disallowed_methods))]
/// Crate marker used by the workspace self-test.
pub const CRATE_NAME: &str = "haider-verify";
