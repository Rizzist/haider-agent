//! Operating-system seams shared by Haider's client, daemon, and tools.
//!
//! Protocol framing deliberately stays outside this crate: [`IpcStream`]
//! transports the exact bytes its caller supplies. On Unix, endpoint ownership,
//! daemon detachment, descriptor hygiene, process signalling, and shutdown
//! delivery preserve the pre-abstraction implementations exactly.

#![cfg_attr(not(test), forbid(clippy::disallowed_methods))]
mod native_temp;
pub use native_temp::native_temp_directory;
#[cfg(target_os = "android")]
pub use native_temp::set_native_temp_directory;
mod http;
#[cfg(target_os = "android")]
pub use http::set_android_http_proxy;
pub use http::{http_client_builder, native_http_client_builder};

mod bounded_wait;
#[cfg(windows)]
mod console;
mod directory;
mod file_lock;
pub mod fs;
mod ipc;
mod local_date;
pub mod phase_trace;
mod process;
mod reachability;
mod shutdown;
mod spawn;
mod system;
mod user;
mod user_directories;

pub use bounded_wait::{BoundedWait, WaitTimeout, bounded_wait};
#[cfg(windows)]
pub use console::{ConsoleHoldError, SoleProcessConsole, sole_process_console};
#[cfg(unix)]
pub use directory::open_absolute_directory;
#[cfg(windows)]
pub use directory::{
    WindowsFileIdentity, open_workspace_subdirectory, windows_file_identity,
    workspace_directory_contains_identity, workspace_directory_identity,
};
pub use directory::{
    WorkspaceDirectory, WorkspaceDirectoryError, duplicate_workspace_directory,
    open_workspace_directory, open_workspace_file,
};
pub use file_lock::{FileLock, lock_file_exclusive, try_lock_file_exclusive, unlock_file};
#[cfg(unix)]
pub use file_lock::{
    file_owner_record_pid, lock_file_owner_record, try_lock_file_owner_record,
    unlock_file_owner_record,
};

/// Hang watchdog for test fixture readiness and completion. The shared build
/// gate runs two jobs on a 16 GiB host; image validation, blocking-pool work,
/// and scheduling can exceed short local deadlines. Semantic timing tests
/// must retain their own virtual clocks or explicit elapsed-time assertions.
#[doc(hidden)]
pub const TEST_WAIT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);
#[cfg(windows)]
pub use fs::replace_file_with_backup;
pub use fs::{
    SyncPolicy, available_space, configure_directory_mode, configure_file_mode,
    metadata_is_current_user, metadata_link_count, metadata_mode, replace_file, set_mode,
    sync_file,
};
pub use ipc::{
    BoundEndpoint, Endpoint, EndpointAddress, EndpointError, IpcReadHalf, IpcShutdown,
    IpcShutdownOutcome, IpcStream, IpcWriteHalf, OwnedDirectoryInspection, OwnedDirectoryPathState,
    OwnedDirectoryReceipt, OwnedDirectoryRemoval, PeerCredentials, PeerEndpointKind,
    PeerEndpointPaths, PeerExitReason, PeerExitWatcher, PreparedRuntimeDirectory,
    RUNTIME_ARTIFACT_BASENAME_MAX_BYTES, UNIX_SOCKET_PATH_MAX_BYTES, connect,
    daemon_temp_directory_path, inspect_owned_directory, owned_directory_path_state,
    peer_credentials, peer_credentials_and_exit_watcher, peer_credentials_are_owner,
    peer_endpoint_paths, peer_is_owner, prepare_runtime_directory,
    prepare_runtime_directory_with_temp, remove_owned_empty_directory, retained_file_link_count,
    shutdown_handle, split, sweep_stale_endpoints, validate_runtime_artifact_basename,
    validate_unix_socket_path, write_immediate,
};
pub use local_date::{
    CivilDateError, CivilDateSample, civil_from_unix_days, local_offset_at_seconds,
    local_utc_offset_seconds, sample_local_civil_date, sample_utc_civil_date, sample_with_offset,
};
#[cfg(any(target_os = "linux", target_os = "android"))]
pub use process::process_group_has_live_member;
pub use process::program_on_path;
#[cfg(target_os = "macos")]
pub use process::{MacosProcessState, macos_process_states, process_group_contains_only_leader};
pub use process::{
    ProcessExitMonitor, ProcessGroup, ProcessId, ProcessSignal, abandon_process_group,
    allocator_pressure_relief, configure_background_process, configure_process_environment,
    configure_process_group, detach_process_group, exit_signal, kill_process_tree,
    observe_process_leader_exit, process_error_is_missing, process_error_is_permission,
    process_group, process_group_exists, process_id, process_leader_exited, register_process_group,
    release_process_group, signal_process, signal_process_group, signal_process_group_id,
    wait_for_child_exit,
};
#[cfg(unix)]
pub use process::{UnixProcessIdentity, unix_process_identity};
#[cfg(windows)]
pub use process::{
    WindowsProcessState, process_exists, windows_command_interpreter, windows_powershell,
    windows_process_in_group, windows_process_state,
};
pub use reachability::{ROUTE_STATUS_CACHE_TTL, RouteStatus, route_status};
pub use shutdown::{ShutdownInstallError, ShutdownSignal, ShutdownSignals, shutdown_signal};
pub use spawn::{
    DAEMON_IDLE_LINGER_ARG, DAEMON_LIVENESS_ARG, DAEMON_LOG_DIRECTORY, DAEMON_LOG_FILE,
    DAEMON_LOG_PATH_ENV, DAEMON_LOG_RETENTION, DAEMON_READINESS_ARG, DaemonLivenessGuard,
    DaemonLivenessWatcher, DaemonReadiness, DaemonReadyNotifier, DaemonSpawn, DaemonSpawnError,
    SpawnedDaemon, allocate_daemon_log_path, publish_active_daemon_log, spawn_daemon,
    spawn_daemon_with_machine_user_home, spawn_daemon_with_piped_stderr,
    spawn_daemon_with_readiness, spawn_daemon_with_readiness_and_environment,
    spawn_daemon_with_readiness_and_liveness,
    spawn_daemon_with_readiness_and_liveness_and_idle_ttl,
};
pub use system::local_device_name;
pub use user::{effective_user_id, is_owner_private_directory, owner_scoped_runtime_directory};
pub use user_directories::{
    DocumentsFallbackReason, DocumentsLookup, documents_directory, linux_documents_directory,
    parse_xdg_documents_dir,
};

/// Compatibility boundary for unchanged callers; new side-file code should
/// select its durability contract through [`fs::sync_directory`].
pub fn sync_directory(path: &std::path::Path) -> std::io::Result<()> {
    fs::sync_directory(path, SyncPolicy::Full)
}

/// Crate marker used by the workspace self-test.
pub const CRATE_NAME: &str = "haider-platform";
