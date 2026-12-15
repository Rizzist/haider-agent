use crate::session_hub::SessionHubConfig;
use haider_rpc::DEFAULT_FRAME_LIMIT;
use std::path::PathBuf;
use std::time::Duration;
use tokio::sync::Semaphore;

/// Complete, explicit configuration for one profile daemon.
///
/// All fields are plain data; validation happens once at daemon start and
/// violations surface as `DaemonError::InvalidConfig`.
#[derive(Debug, Clone)]
pub struct DaemonConfig {
    /// Profile identity; the singleton scope. One daemon per profile.
    pub profile_id: String,
    /// Root of the profile store — the lifetime lock and SQLite journal.
    pub store_dir: PathBuf,
    /// Standalone filesystem ceiling, distinct from provider lockdown bookkeeping.
    pub android_workspace_dir: Option<PathBuf>,
    /// Embedded hosts supply a typed WAL policy; None preserves desktop environment behavior.
    pub store_synchronous: Option<haider_protocol::runtime::StoreSynchronous>,
    /// Per-profile runtime directory (forced to `0700`) holding the socket,
    /// pid file, and daemon temporary directory (R2).
    pub runtime_dir: PathBuf,
    /// Maximum inbound frame size; also advertised in `Welcome.frame_limit`,
    /// so it must fit `u32`.
    pub frame_limit: usize,
    /// Aggregate frame cap on each connection's fair, attachment-keyed
    /// outbound queue (R12). One atomic ordinary-offer discipline enforces
    /// this cap together with the byte budget; attachment traffic waits for
    /// FIFO service while replies retain their priority path. The
    /// authoritative policy lives on `connection.rs`'s `OutboundLane`.
    pub outbound_queue_capacity: usize,
    /// Ordinary encoded-byte budget `B` per connection (R12 mechanism),
    /// including a frame until its socket write settles. The frame-count bound
    /// alone permits
    /// `outbound_queue_capacity × frame_limit` of resident payload, so bytes
    /// are charged before enqueue and credited once the write completes.
    /// A reply that ordinary traffic cannot admit falls through to one
    /// reserved `frame_limit + 4` floor; the final `ServerDraining` notice has
    /// a separate reservation of the same maximum encoded size (R17).
    ///
    /// Therefore the exact encoded-payload ceiling is
    /// `B + 2 × (frame_limit + 4)` per connection. At the defaults that is
    /// `16,777,216 + 2 × 8,388,612 = 33,554,440` bytes per connection and
    /// `64 × 33,554,440 = 2,147,484,160` bytes fleet-wide. Validation requires
    /// `B >= frame_limit + 4`, because the UDS length prefix is part of the
    /// ordinary charge and every legal maximum-size Event must fit an empty
    /// outbox. Tune these bounds together, not `frame_limit` alone.
    pub outbound_queued_bytes: usize,
    /// Simultaneously served connections. A same-UID peer accepted beyond this
    /// cap is answered with a fatal `overloaded` [`haider_rpc::ProtocolError`]
    /// and closed at once, so a faulty client cannot grow daemon tasks and
    /// queues without bound (report §2.5).
    pub max_connections: usize,
    /// How long an accepted peer may hold its connection slot without
    /// completing the `Hello` handshake. Silent peers are closed at this
    /// deadline so they cannot exhaust `max_connections` by saying nothing.
    pub handshake_timeout: Duration,
    /// Bounded completion window for the drain barrier (R17).
    ///
    /// This bounds the WHOLE barrier — connection completion, store flush,
    /// socket removal, and store close — not only the connection wait. A
    /// shutdown that overruns it, or that is forced during finalization,
    /// reports [`crate::ShutdownOutcome::Forced`], never `Graceful`.
    pub drain_timeout: Duration,
    /// Bounds for per-session actor commands, attachment admission, catch-up,
    /// and replay paging. Keeping them in the daemon's single config prevents
    /// production and injected runtimes from silently using different hub
    /// defaults.
    pub session_hub: SessionHubConfig,
    /// Release-owned FULL model ID used when `account.login_api` omits
    /// `validation_model` (R10). `haiderd` resolves it through the shared
    /// profile resolver; the packaged default is
    /// `haider_client::PACKAGED_DEFAULT_MODEL`.
    pub default_model: String,
    /// Disables background discovery for this profile: first-party device
    /// credential scans and credential-triggered catalog refreshes. Explicit
    /// foreground catalog refreshes remain available.
    pub discovery_disabled: bool,
    /// Effective idle TTL of a launcher-owned daemon. `Some(Duration::ZERO)`
    /// is the explicit one-shot policy; `None` is an unbounded/direct daemon.
    /// Positive TTL daemons retain their pre-ready boot working set.
    #[doc(hidden)]
    pub idle_ttl: Option<Duration>,
    /// Overrides the machine-user-global lockdown root for an injected
    /// in-process runtime. Production constructors leave this unset; shared
    /// black-box harnesses use one temporary root instead of mutating process
    /// `HOME` while tests run concurrently.
    #[doc(hidden)]
    pub lockdown_root_override: Option<PathBuf>,
    /// Deterministic runtime fault seam used only by shutdown-barrier tests.
    ///
    /// Production constructors leave this false. Keeping the injection on the
    /// per-daemon config avoids process-global state in real-socket tests.
    #[doc(hidden)]
    pub inject_worker_manager_shutdown_error: bool,
    /// Deterministic pause immediately before the positive Ready edge.
    /// Production constructors leave this unset; readiness regression tests
    /// use it to observe the early-PID/pre-Ready interval without guessing.
    #[doc(hidden)]
    pub inject_before_ready_delay: Option<Duration>,
    /// Leaves a deliberately unlinked listener running so black-box tests can
    /// exercise the degraded idle deadline and operator recovery path.
    #[doc(hidden)]
    pub inject_disable_endpoint_loss_recovery: bool,
    /// Prevents the degraded idle deadline from retiring the daemon. This is
    /// only used to construct the historical lock-held/endpoint-down state for
    /// the `daemon stop` escape-hatch regression.
    #[doc(hidden)]
    pub inject_disable_degraded_idle_reap: bool,
}

impl DaemonConfig {
    /// Load the same persistent usage-window setting for desktop and
    /// embedded Android daemon launches.
    pub fn load_profile_limit_wait_settings(&mut self) -> Result<(), haider_client::ProfileError> {
        let (enabled, max_ms) =
            haider_client::profile::resolve_limit_wait_settings_for(&self.store_dir)?;
        self.session_hub.limit_wait_enabled = enabled;
        self.session_hub.limit_wait_max_ms = max_ms;
        Ok(())
    }

    /// Builds a config with production defaults for the tuning knobs.
    pub fn new(
        profile_id: impl Into<String>,
        store_dir: impl Into<PathBuf>,
        runtime_dir: impl Into<PathBuf>,
    ) -> Self {
        let runtime_dir = runtime_dir.into();
        Self {
            profile_id: profile_id.into(),
            store_dir: store_dir.into(),
            store_synchronous: None,
            android_workspace_dir: None,
            // The client applies this same idempotent derivation before it
            // computes the endpoint, preserving one launcher/daemon path.
            runtime_dir: haider_platform::owner_scoped_runtime_directory(&runtime_dir),
            frame_limit: DEFAULT_FRAME_LIMIT,
            outbound_queue_capacity: 32,
            outbound_queued_bytes: DEFAULT_FRAME_LIMIT.saturating_mul(2),
            max_connections: 64,
            handshake_timeout: Duration::from_secs(10),
            drain_timeout: Duration::from_secs(5),
            session_hub: SessionHubConfig::default(),
            default_model: haider_client::PACKAGED_DEFAULT_MODEL.to_owned(),
            discovery_disabled: false,
            idle_ttl: None,
            lockdown_root_override: None,
            inject_worker_manager_shutdown_error: false,
            inject_before_ready_delay: None,
            inject_disable_endpoint_loss_recovery: false,
            inject_disable_degraded_idle_reap: false,
        }
    }

    /// Fixed-length rendezvous path inside the profile-derived runtime (R2).
    ///
    /// Delegates to the ONE shared derivation in `haider-client`
    /// (`endpoint_path_for`), which both `haider` and `haiderd` resolve
    /// through — the R8 no-duplicated-path-logic law. The runtime directory
    /// carries the profile scope and the fixed short basename protects the
    /// tight Unix socket path limit (`sun_path`, ~104 bytes on macOS).
    pub fn endpoint_path(&self) -> PathBuf {
        haider_client::endpoint_path_for(&self.runtime_dir, &self.profile_id)
    }

    pub(crate) fn validate(&self) -> Result<(), String> {
        if self.profile_id.trim().is_empty() {
            return Err("profile id must not be empty".into());
        }
        if self.store_dir.as_os_str().is_empty() {
            return Err("store directory must not be empty".into());
        }
        if self.runtime_dir.as_os_str().is_empty() {
            return Err("runtime directory must not be empty".into());
        }
        if self.frame_limit == 0 || u32::try_from(self.frame_limit).is_err() {
            return Err("frame limit must be between 1 and u32::MAX".into());
        }
        if self.outbound_queue_capacity == 0 {
            return Err("outbound queue capacity must be greater than zero".into());
        }
        let encoded_frame_limit = self.frame_limit.checked_add(4).ok_or_else(|| {
            "frame limit plus the 4-byte UDS length prefix overflows usize".to_owned()
        })?;
        if self.outbound_queued_bytes < encoded_frame_limit {
            return Err(format!(
                "outbound queued-byte budget ({}) must be at least frame limit + the 4-byte UDS \
                 length prefix ({} + 4 = {} encoded bytes), so a legal maximum-size frame fits \
                 an empty outbox",
                self.outbound_queued_bytes, self.frame_limit, encoded_frame_limit
            ));
        }
        // The upper bound is the admission semaphore's own ceiling: a config
        // that cannot be represented must fail here, not panic at accept time.
        if self.max_connections == 0 || self.max_connections > Semaphore::MAX_PERMITS {
            return Err(format!(
                "maximum connections must be between 1 and {}",
                Semaphore::MAX_PERMITS
            ));
        }
        if self.handshake_timeout.is_zero() {
            return Err("handshake timeout must be greater than zero".into());
        }
        if self.drain_timeout.is_zero() {
            return Err("drain timeout must be greater than zero".into());
        }
        if self.default_model.trim().is_empty() {
            return Err("default model must not be empty".into());
        }
        self.session_hub.validate()?;
        Ok(())
    }
}
