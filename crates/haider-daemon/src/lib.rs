//! Lifecycle owner for the long-running Haider profile daemon.
//!
//! In addition to singleton/recovery/shutdown ownership, this crate owns the
//! W3b2 per-session actor hub: list/read/attach/detach, snapshot-free replay
//! and its live barrier, bounded fair delivery, and durable menu arbitration.
//!
//! Laws enforced here (d1 report R1/R2/R3/R16/R17):
//!
//! - **Lock first, release last** — the store's profile lifetime lock is the
//!   only singleton authority. It is acquired before any socket cleanup or
//!   store open and released last, by closing the store after every other
//!   shutdown step (`runtime.rs`).
//! - **Probe, then verified unlink — descriptor-relative** — a stale
//!   rendezvous socket is removed only after a connect probe refuses AND the
//!   node is verified as a same-user socket, with every filesystem step issued
//!   against the runtime directory's own descriptor so no path swap can
//!   redirect it (`endpoint.rs`).
//! - **Device+inode identity, verified where it is removed** — the socket is
//!   created under an unpredictable name and renamed into place, so the
//!   recorded device+inode cannot have been pre-staged by anyone else; cleanup
//!   claims the public name back under a fresh unpredictable name and verifies
//!   identity there, so an old daemon does not delete a successor's socket. The
//!   residual — a same-UID process that WATCHES the directory can still learn a
//!   staging name as it appears — is scoped precisely in `endpoint.rs`.
//! - **Reconcile before ready** — the daemon generation is durably bumped and
//!   every dispatched-without-terminal effect is reconciled (via
//!   `haider_core::reconcile_dispatched_effects`) before the listener binds
//!   or `Ready` is advertised (`runtime.rs`).
//! - **Honest drain** — first shutdown request drains: stop accepting, notify
//!   every connection with `ServerDraining`, bounded completion, flush,
//!   remove the exact owned socket, release the lock last. ONE deadline covers
//!   the whole barrier, finalization included, and a second request forces
//!   termination at any point in it; an overrun, a force, or a connection that
//!   never received its notice is reported as `Forced`, never `Graceful`.
//!   Recovery is the next generation's job (`runtime.rs`).
//! - **Snapshot-free attachment** — one actor serializes each live session.
//!   Receiver registration and head capture are one actor turn, appends are
//!   persisted before publication, and replay tasks are cancellable/owned.
//! - **Store-backed lag and menu CAS** — overflow has two responses: internal
//!   catch-up overflow re-registers and resumes from the store without
//!   detaching (the client just sees a repeated `AttachCaughtUp`), while
//!   sink-side refusal or lag-under-stall detaches with a system-lane
//!   `Lagged` and the client reattaches after its applied
//!   `RawEnvelope.seq`. Menu answers
//!   append through one durable compare-and-set and every attachment learns
//!   the winner from the event stream.
//!
//! The phase machine itself lives in `lifecycle.rs`; its legal transitions are
//! documented on [`DaemonState`] and enforced by the state publisher.

#![cfg_attr(
    test,
    allow(
        clippy::disallowed_methods,
        reason = "Test-only builds exercise raw account persistence for synthetic fixtures and fault injection."
    )
)]

#[cfg(not(test))]
mod account_changes;
#[cfg(not(test))]
use account_changes::{accounts, haider_code_plan, oauth, provider_registry, session_hub, ssh};

// Preserve test module names used by the isolated synthetic-account children.
#[cfg(test)]
#[cfg_attr(not(test), forbid(clippy::disallowed_methods))]
mod accounts;
#[cfg(test)]
#[cfg_attr(not(test), forbid(clippy::disallowed_methods))]
mod haider_code_plan;
#[cfg(test)]
#[cfg_attr(not(test), forbid(clippy::disallowed_methods))]
mod oauth;
#[cfg(test)]
#[cfg_attr(not(test), forbid(clippy::disallowed_methods))]
mod provider_registry;
#[cfg(test)]
#[cfg_attr(not(test), forbid(clippy::disallowed_methods))]
mod session_hub;
#[cfg(test)]
#[cfg_attr(not(test), forbid(clippy::disallowed_methods))]
mod ssh;

#[cfg(all(feature = "legacy-termux", feature = "android-standalone"))]
compile_error!("android-standalone and legacy-termux are mutually exclusive");

#[cfg_attr(not(test), forbid(clippy::disallowed_methods))]
mod android_policy;
#[cfg(all(test, unix, feature = "android-standalone"))]
#[cfg_attr(not(test), forbid(clippy::disallowed_methods))]
mod android_runtime_tests;
#[cfg_attr(not(test), forbid(clippy::disallowed_methods))]
mod android_workspace;
#[cfg_attr(not(test), forbid(clippy::disallowed_methods))]
pub mod antigravity_install;
#[cfg(test)]
#[cfg_attr(not(test), forbid(clippy::disallowed_methods))]
mod antigravity_install_tests;
#[cfg_attr(not(test), forbid(clippy::disallowed_methods))]
mod antigravity_session;
#[cfg(test)]
#[path = "antigravity_session_tests.rs"]
#[cfg_attr(not(test), forbid(clippy::disallowed_methods))]
mod antigravity_session_tests;
#[cfg_attr(not(test), forbid(clippy::disallowed_methods))]
mod auto_hermetic;
#[cfg(test)]
#[path = "auto_hermetic_tests.rs"]
#[cfg_attr(not(test), forbid(clippy::disallowed_methods))]
mod auto_hermetic_tests;
#[cfg_attr(not(test), forbid(clippy::disallowed_methods))]
mod binary_upload;
#[cfg_attr(not(test), forbid(clippy::disallowed_methods))]
mod cache_policy;
#[cfg(test)]
#[cfg_attr(not(test), forbid(clippy::disallowed_methods))]
mod cache_policy_tests;
#[cfg(all(test, unix))]
#[cfg_attr(not(test), forbid(clippy::disallowed_methods))]
mod checkpoint_test_support;
#[cfg_attr(not(test), forbid(clippy::disallowed_methods))]
mod completion;
#[cfg_attr(not(test), forbid(clippy::disallowed_methods))]
mod config;
#[cfg_attr(not(test), forbid(clippy::disallowed_methods))]
mod connection;
#[cfg(test)]
#[cfg_attr(not(test), forbid(clippy::disallowed_methods))]
mod context_core_tests;
#[cfg_attr(not(test), forbid(clippy::disallowed_methods))]
mod cu_presence;
#[cfg(debug_assertions)]
#[cfg_attr(not(test), forbid(clippy::disallowed_methods))]
mod debug_fake_usage;
#[cfg_attr(not(test), forbid(clippy::disallowed_methods))]
mod delegation;
#[cfg(all(test, unix))]
#[cfg_attr(not(test), forbid(clippy::disallowed_methods))]
mod delegation_rollup_tests;
#[cfg_attr(not(test), forbid(clippy::disallowed_methods))]
mod device_discovery;
#[cfg_attr(not(test), forbid(clippy::disallowed_methods))]
mod diagnostics;
#[cfg_attr(not(test), forbid(clippy::disallowed_methods))]
mod endpoint;
#[cfg(test)]
#[path = "endpoint_tests.rs"]
#[cfg_attr(not(test), forbid(clippy::disallowed_methods))]
mod endpoint_tests;
#[cfg_attr(not(test), forbid(clippy::disallowed_methods))]
mod error;
#[cfg(all(test, unix))]
#[cfg_attr(not(test), forbid(clippy::disallowed_methods))]
mod exec_autobackground_tests;
#[cfg_attr(not(test), forbid(clippy::disallowed_methods))]
mod foreground_capture;
#[cfg_attr(not(test), forbid(clippy::disallowed_methods))]
mod gcloud;

#[cfg(test)]
#[cfg_attr(not(test), forbid(clippy::disallowed_methods))]
mod haider_code_plan_tests;
#[cfg_attr(not(test), forbid(clippy::disallowed_methods))]
mod hooks;
#[cfg_attr(not(test), forbid(clippy::disallowed_methods))]
mod http_transport;
#[cfg_attr(not(test), forbid(clippy::disallowed_methods))]
mod image_events;
#[cfg_attr(not(test), forbid(clippy::disallowed_methods))]
mod lifecycle;
#[cfg_attr(not(test), forbid(clippy::disallowed_methods))]
mod lockdown;
#[cfg(test)]
#[path = "lockdown_binding_tests.rs"]
#[cfg_attr(not(test), forbid(clippy::disallowed_methods))]
mod lockdown_binding_tests;

#[cfg(test)]
#[cfg_attr(not(test), forbid(clippy::disallowed_methods))]
mod lockdown_save_tests;
#[cfg(test)]
#[path = "lockdown_tests.rs"]
#[cfg_attr(not(test), forbid(clippy::disallowed_methods))]
mod lockdown_tests;
#[cfg_attr(not(test), forbid(clippy::disallowed_methods))]
mod loom_author;
#[cfg(test)]
#[path = "loom_authoring_tests.rs"]
#[cfg_attr(not(test), forbid(clippy::disallowed_methods))]
mod loom_authoring_tests;
#[cfg(test)]
#[path = "loom_registry_l4_tests.rs"]
#[cfg_attr(not(test), forbid(clippy::disallowed_methods))]
mod loom_registry_l4_tests;
#[cfg_attr(not(test), forbid(clippy::disallowed_methods))]
mod loom_seed;
#[cfg(test)]
#[cfg_attr(not(test), forbid(clippy::disallowed_methods))]
mod loom_seed_tests;
#[cfg(test)]
#[cfg_attr(not(test), forbid(clippy::disallowed_methods))]
mod manual_retry_tests;
#[cfg_attr(not(test), forbid(clippy::disallowed_methods))]
mod mobile_transport;
#[cfg_attr(not(test), forbid(clippy::disallowed_methods))]
mod model_select;
#[cfg_attr(not(test), forbid(clippy::disallowed_methods))]
mod monitor;
#[cfg_attr(not(test), forbid(clippy::disallowed_methods))]
mod monitor_stop_fence;
#[cfg_attr(not(test), forbid(clippy::disallowed_methods))]
mod native_process;

#[cfg_attr(not(test), forbid(clippy::disallowed_methods))]
mod orchestration;
#[cfg_attr(not(test), forbid(clippy::disallowed_methods))]
mod payload_select;
#[cfg_attr(not(test), forbid(clippy::disallowed_methods))]
mod peer;
#[cfg(test)]
#[path = "peer_tests.rs"]
#[cfg_attr(not(test), forbid(clippy::disallowed_methods))]
mod peer_tests;
#[cfg(test)]
#[cfg_attr(not(test), forbid(clippy::disallowed_methods))]
mod permissions_core_tests;
#[cfg_attr(not(test), forbid(clippy::disallowed_methods))]
mod pipe_native;
#[cfg_attr(not(test), forbid(clippy::disallowed_methods))]
mod profile_vault;
#[cfg_attr(not(test), forbid(clippy::disallowed_methods))]
mod project_instructions;
#[cfg(all(test, unix))]
#[cfg_attr(not(test), forbid(clippy::disallowed_methods))]
mod refusal_tests;
#[cfg_attr(not(test), forbid(clippy::disallowed_methods))]
mod retained_size;
#[cfg(test)]
#[path = "run_budget_tests.rs"]
#[cfg_attr(not(test), forbid(clippy::disallowed_methods))]
mod run_budget_tests;
#[cfg_attr(not(test), forbid(clippy::disallowed_methods))]
mod runtime;
#[cfg_attr(not(test), forbid(clippy::disallowed_methods))]
mod sealed_read;
#[cfg_attr(not(test), forbid(clippy::disallowed_methods))]
mod shell_registry;

#[cfg(test)]
#[cfg_attr(not(test), forbid(clippy::disallowed_methods))]
mod subagent_core_tests;
#[cfg(test)]
#[cfg_attr(not(test), forbid(clippy::disallowed_methods))]
mod task_recovery_test_support;
#[cfg_attr(not(test), forbid(clippy::disallowed_methods))]
mod tasks;
#[cfg(all(test, unix))]
#[cfg_attr(not(test), forbid(clippy::disallowed_methods))]
mod tasks_adoption_tests;
#[cfg(all(test, unix))]
#[cfg_attr(not(test), forbid(clippy::disallowed_methods))]
mod tasks_runtime_tests;
#[cfg(test)]
#[cfg_attr(not(test), forbid(clippy::disallowed_methods))]
mod test_clock;
#[cfg_attr(not(test), forbid(clippy::disallowed_methods))]
mod turn_recovery;
#[cfg_attr(not(test), forbid(clippy::disallowed_methods))]
mod typed_agent_executor;
#[cfg_attr(not(test), forbid(clippy::disallowed_methods))]
mod typed_agent_installer;
#[cfg_attr(not(test), forbid(clippy::disallowed_methods))]
mod typed_agent_runtime;
#[cfg_attr(not(test), forbid(clippy::disallowed_methods))]
mod usage_report;
#[cfg_attr(not(test), forbid(clippy::disallowed_methods))]
mod usage_reset;
#[cfg(all(test, unix))]
#[cfg_attr(not(test), forbid(clippy::disallowed_methods))]
mod usage_reset_policy_tests;
#[cfg(test)]
#[cfg_attr(not(test), forbid(clippy::disallowed_methods))]
mod wb_web_runtime_tests;
#[cfg_attr(not(test), forbid(clippy::disallowed_methods))]
mod web_search;
#[cfg_attr(not(test), forbid(clippy::disallowed_methods))]
mod worker;
#[cfg(test)]
#[cfg_attr(not(test), forbid(clippy::disallowed_methods))]
mod worker_scope_tests;
#[cfg_attr(not(test), forbid(clippy::disallowed_methods))]
mod workspace;

#[cfg(test)]
#[cfg_attr(not(test), forbid(clippy::disallowed_methods))]
mod project_instructions_tests;

pub use accounts::{
    AccountProviderBuilder, AccountsDependencies, AnthropicValidator, CatalogDestination,
    ConnectionTransport, CredentialValidator, ProviderCredentialValidator, ProviderModelDiscoverer,
    ValidatedIdentity, ValidationError, ValidationFailureKind, VaultProvision,
};
pub use config::DaemonConfig;
pub use diagnostics::{BUILD_UUID, BUILD_VERSION, process_started_unix_ms};
pub use endpoint::DAEMON_PID_FILE;
pub use error::{DaemonError, IncumbentDiagnostics};
pub use gcloud::{GcloudAccessTokenSource, GcloudCli};
pub use haider_tools::MonitorSourceKind;
pub use lifecycle::{
    DaemonReadinessSnapshot, DaemonState, Readiness, ShutdownDisposition, ShutdownHandle,
    ShutdownOutcome, ShutdownReason,
};
pub use monitor::{
    MAX_MONITORS_PER_SESSION, MAX_PENDING_MONITOR_REPORTS_PER_SESSION, MONITOR_COALESCE_WINDOW,
    MONITOR_RATE_LIMIT_MATCHES, MONITOR_RATE_LIMIT_WINDOW, MonitorDeliveryReceipt,
    MonitorDeliverySink, MonitorError, MonitorEvent, MonitorEventPayload, MonitorPublishReceipt,
    MonitorReport, MonitorReportStatus, MonitorSourceHub, MonitorSubscription,
    SessionMonitorDeliverySink, SmsIncomingEvent, publish_sms_incoming,
};
pub use oauth::{
    OAuthAuthorizeParameter, OAuthCoordinatorConfig, OAuthIdentityExpectation, OAuthIdentityMode,
    OAuthIdentityVerifier, OAuthInferenceAuthMode, OAuthInferenceHeaderSet,
    OAuthInferenceRegistration, OAuthProviderCatalog, OAuthProviderRegistration, OAuthPublicError,
    OAuthRedirectPolicy, OAuthTokenRequestEncoding, SANCTIONED_PROVIDER_REGISTRATIONS,
    SanctionedOAuthRegistration,
};
pub use profile_vault::{ProfileVault, scoped_vault_alias};
pub use provider_registry::{ProductionProviderEndpointValidator, ProviderEndpointValidator};
pub use runtime::{
    DaemonTask, DaemonTaskDiagnosticSnapshot, DaemonTaskDiagnostics, run_with_signals,
    run_with_signals_and_dependencies, run_with_signals_and_dependencies_and_readiness,
    run_with_signals_and_dependencies_and_readiness_and_liveness, spawn, spawn_with_dependencies,
};
pub use session_hub::{
    AdmissionTicket, FrameSendError, FrameSink, HubConnection, HubObservation, HubStoreHandle,
    IMAGE_ATTACHMENT_MIME_ALLOWLIST, SendAdmission, SessionHub, SessionHubConfig, SessionHubError,
    SessionHubMetrics, SessionHubObserver, SessionHubShutdownOutcome,
};
pub use worker::{
    DaemonDependencies, FreshnessSnapshot, ProviderFactory, ProviderFactoryConfig,
    ResolvedTurnProvider, SystemPromptBuilder, TurnToolFactory, WorkerToolContext,
};

#[cfg_attr(not(test), forbid(clippy::disallowed_methods))]
mod identity;
pub use identity::CRATE_NAME;

#[cfg(test)]
#[cfg_attr(not(test), forbid(clippy::disallowed_methods))]
mod anthropic_cache_runtime_tests;
#[cfg(test)]
#[cfg_attr(not(test), forbid(clippy::disallowed_methods))]
mod prompt_cache_tests;
