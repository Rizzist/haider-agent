//! haider-tui — the Haider Code terminal UI.
//!
//! Visual spec: the `/tui` sim (next-diffforge) — panel-for-panel parity is
//! the acceptance bar. Widgets never hardcode colors or labels; everything
//! reads [`theme::Theme`] tokens and [`format`] helpers so the four themes
//! stay one identity. Tests live in `tests/` — never inline (workspace rule).

#![cfg_attr(not(test), forbid(clippy::disallowed_methods))]
pub mod agent_metrics;
pub mod app;
pub mod boot;
pub mod branch;
pub mod browser;
pub mod cache_usage;
pub mod clipboard;
pub mod commands;
pub mod composer;
pub mod context_meter;
pub mod custom_commands;
pub mod demo_store;
pub mod display_order;
pub mod fleet;
pub mod format;
pub mod graph;
pub mod hooks;
pub mod identity;
pub mod link;
pub mod live;
pub mod mark;
pub mod md;
pub mod mock;
pub mod notify;
pub mod plain;
pub mod projection;
pub mod render;
pub mod runtime;
pub mod sanctum;
pub mod script;
pub mod select;
pub mod session;
pub mod settings;
pub mod ssh_terminal;
pub mod statusline;
pub mod stream_recovery;
pub mod stt_runtime;
pub mod style;
pub mod talk;
pub mod taskrows;
pub mod terminal_backend;
pub mod terms_journal;
pub mod theme;
pub mod throughput;
pub mod toolfold;
pub mod toolview;
pub mod usage_apply;
pub mod usage_detail;
mod usage_origins;
pub mod usage_time;
pub mod wordmark;

/// Crate marker used by the workspace self-test.
pub const CRATE_NAME: &str = "haider-tui";
