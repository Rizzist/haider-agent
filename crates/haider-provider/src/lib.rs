//! Provider boundary and deterministic fake provider for the Haider runtime.
//!
//! Owned invariants:
//! - A [`Provider::stream_turn`] stream terminates with a `Finish` event, a
//!   typed [`ProviderError`], or silence-until-drop (`Hang`); nothing follows
//!   an error or a `Finish`.
//! - Text deltas are always complete UTF-8: the fake's [`Utf8Assembler`]
//!   buffers partial scalars, so an invalid partial string never crosses the
//!   trait even when a fixture splits a character across frames.
//! - [`FakeProvider`] is fixture-driven and deterministic — the same script
//!   yields the same event sequence (`Delay` only adds wall time).

#![cfg_attr(not(test), forbid(clippy::disallowed_methods))]
#![cfg_attr(
    test,
    allow(
        clippy::disallowed_methods,
        reason = "Test-only provider fixtures create synthetic credential handles through raw persistence ports."
    )
)]

mod tool_delivery;
pub use tool_delivery::{PendingToolResult, open_with_tool_results};

pub mod acp;
#[cfg(test)]
mod acp_tests;
mod anthropic;
#[cfg(test)]
mod anthropic_tests;
mod cache;
mod cachemaxxing;
mod catalog;
#[cfg(test)]
mod catalog_tests;
mod effort;
#[cfg(test)]
mod effort_tests;
mod error_detail;
mod error_templates;
mod gemini;
mod idle;
mod limit_signal;
#[cfg(test)]
mod limit_signal_tests;
mod model_limits;
mod output_budget;
pub use idle::{ProviderIdleDeadline, ProviderIdleTimeout};
pub use model_limits::{StaticModelLimits, UNKNOWN_OUTPUT_LIMIT, static_model_limits};
pub use output_budget::{
    DEFAULT_OUTPUT_LIMIT, MAX_OUTPUT_LIMIT, OutputLimitProvenance, explicit_output_ceiling,
    model_output_limit, output_limit_provenance, provider_stated_output_limit,
};
#[cfg(test)]
mod gemini_tests;
mod oauth_identity;
mod openai;
mod origin;
mod pricing;
mod request_upload;
pub(crate) use request_upload::RequestUploadBoundary;
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
#[path = "../tests/support/prompt_cache_fake.rs"]
pub mod prompt_cache_fake;
#[cfg(test)]
mod reply_binding_tests;
mod subscription_catalog;
#[cfg(test)]
mod subscription_catalog_tests;
mod usage;
mod webfetch;
#[cfg(test)]
mod webfetch_tests;
mod wire;

use async_trait::async_trait;
use haider_protocol::cache::{ProviderRequestAttemptV1, ProviderRequestKind};
use haider_protocol::error::{ErrorAction, ErrorPresentation, ErrorScope};
use haider_protocol::ids::{ArtifactRef, RunId, SessionId};
use haider_protocol::item::ToolStatus;
use haider_protocol::provider::{
    Block, CapabilityDoc, FeatureResolve, FinishReason, PrefixDigests, StreamEvent, Usage,
};
use haider_protocol::reply::ReplyText;
use haider_protocol::tool::{
    ImageBlockRef, TOOL_RESULT_IMAGE_MAX_BYTES_PER_TURN, TOOL_RESULT_IMAGE_MAX_COUNT_PER_TURN,
};
use serde::{Deserialize, Serialize};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::error::Error as _;
use std::fmt;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::mpsc;
use tokio::time::{Duration, Instant, sleep};

/// Frequency at which a blame clock re-reads the cached OS route signal.
/// One cache TTL is 250 ms (four observations/second); a shorter period cannot
/// reveal fresher state. The absolute run deadline is owned outside these
/// clocks and is never sampled, moved, or suspended here.
pub const ROUTE_STATE_POLL_INTERVAL: Duration = haider_platform::ROUTE_STATUS_CACHE_TTL;

/// Wire family permitted to replay a provider's signed/native continuation.
#[must_use]
pub fn opaque_provider_family(provider: &str) -> &'static str {
    match provider {
        ANTHROPIC_PROVIDER_NAME | ANTHROPIC_OAUTH_PROVIDER_NAME => ANTHROPIC_PROVIDER_NAME,
        OPENAI_PROVIDER_NAME | OPENAI_OAUTH_PROVIDER_NAME => OPENAI_PROVIDER_NAME,
        GEMINI_PROVIDER_NAME => GEMINI_PROVIDER_NAME,
        _ => OPENAI_COMPATIBLE_PROVIDER_NAME,
    }
}

/// Locked AHRB request-correlation header names.
pub const HAIDER_TURN_HEADER: &str = "X-Haider-Turn";
pub const HAIDER_REQUEST_KIND_HEADER: &str = "X-Haider-Request-Kind";

/// Shared physical-attempt allocator for every provider request owned by one
/// durable turn. Compaction and auxiliary tool-support paths clone the same
/// instance, so their ordinals cannot collide with the main actor loop.
#[derive(Debug, Clone)]
pub struct ProviderRequestOrdinal {
    current: Arc<AtomicU64>,
}

impl ProviderRequestOrdinal {
    #[must_use]
    pub fn new(already_made: u64) -> Self {
        Self {
            current: Arc::new(AtomicU64::new(already_made)),
        }
    }

    pub fn next(&self) -> Result<u64, ProviderError> {
        self.current
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |current| {
                current.checked_add(1)
            })
            .map(|previous| previous + 1)
            .map_err(|_| {
                ProviderError::new(
                    ProviderErrorKind::Internal,
                    "provider request ordinal space is exhausted",
                )
            })
    }

    #[must_use]
    pub fn current(&self) -> u64 {
        self.current.load(Ordering::Relaxed)
    }
}

/// Process-local opt-in gate shared by every instrumentation layer. Keeping
/// this one cached branch ahead of task-local, registry, and batch scans makes
/// the normal trace-off path allocation- and clock-free.
#[must_use]
pub fn turn_trace_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var_os("HAIDER_DAEMON_TRACE").as_deref() == Some(std::ffi::OsStr::new("1"))
    })
}

/// Content-free timing identity shared by one accepted turn and its provider
/// decoder tasks. The context exists only when the daemon's audited
/// `haider.turn` subscriber is enabled.
#[derive(Debug, Clone)]
pub struct TurnTraceContext {
    inner: Arc<TurnTraceInner>,
}

#[derive(Debug)]
struct TurnTraceInner {
    session_id: SessionId,
    run_id: RunId,
    turn_ordinal: u64,
    accepted_at: Instant,
    next_txn_ordinal: AtomicU64,
    txn_ordinals: Mutex<HashMap<String, u64>>,
    request_kinds: Mutex<HashMap<u64, ProviderRequestKind>>,
    first_byte_requests: Mutex<HashSet<u64>>,
}

impl TurnTraceContext {
    #[must_use]
    pub fn new(session_id: SessionId, run_id: RunId, turn_ordinal: u64) -> Self {
        Self {
            inner: Arc::new(TurnTraceInner {
                session_id,
                run_id,
                turn_ordinal,
                accepted_at: Instant::now(),
                next_txn_ordinal: AtomicU64::new(1),
                txn_ordinals: Mutex::new(HashMap::new()),
                request_kinds: Mutex::new(HashMap::new()),
                first_byte_requests: Mutex::new(HashSet::new()),
            }),
        }
    }

    #[must_use]
    pub fn turn_ordinal(&self) -> u64 {
        self.inner.turn_ordinal
    }

    #[must_use]
    pub fn now_us_from_accept(&self) -> u64 {
        u64::try_from(self.inner.accepted_at.elapsed().as_micros()).unwrap_or(u64::MAX)
    }

    #[must_use]
    pub fn txn_ordinal_for(&self, durable_event_id: &str) -> u64 {
        let mut ordinals = self
            .inner
            .txn_ordinals
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(ordinal) = ordinals.get(durable_event_id) {
            return *ordinal;
        }
        let ordinal = self.inner.next_txn_ordinal.fetch_add(1, Ordering::Relaxed);
        ordinals.insert(durable_event_id.to_owned(), ordinal);
        ordinal
    }

    /// Registers the exact request identity before its durable attempt marker
    /// and transport open. Trace records then reuse the same kind and tuple.
    pub fn register_request(&self, request: &ProviderRequestAttemptV1) {
        debug_assert_eq!(self.inner.session_id, request.session_id);
        debug_assert_eq!(self.inner.run_id, request.run_id);
        debug_assert_eq!(self.inner.turn_ordinal, request.turn_ordinal);
        self.inner
            .request_kinds
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(request.request_ordinal, request.request_kind);
    }

    pub fn emit(
        &self,
        phase: &'static str,
        request_ordinal: u64,
        txn_ordinal: u64,
        start_us_from_accept: u64,
        end_us_from_accept: u64,
    ) {
        let request_kind = self
            .inner
            .request_kinds
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&request_ordinal)
            .copied()
            .map_or("", ProviderRequestKind::as_str);
        let turn_id = (request_ordinal != 0).then(|| {
            format!(
                "{}/{}/{}/{}",
                self.inner.session_id, self.inner.run_id, self.inner.turn_ordinal, request_ordinal
            )
        });
        tracing::trace!(
            target: "haider.turn",
            phase,
            session_id = self.inner.session_id.as_str(),
            run_id = self.inner.run_id.as_str(),
            turn_id = turn_id.as_deref().unwrap_or(""),
            request_kind,
            turn_ordinal = self.inner.turn_ordinal,
            request_ordinal,
            txn_ordinal,
            start_us_from_accept,
            end_us_from_accept,
            operation_micros = end_us_from_accept.saturating_sub(start_us_from_accept),
            "turn stage completed"
        );
    }

    /// Emits exactly one raw-first-byte point per provider request. Built-in
    /// HTTP adapters call this before decoding; core calls the same method as
    /// the compatibility fallback for injected providers.
    pub fn emit_first_byte(&self, request_ordinal: u64) {
        if !self
            .inner
            .first_byte_requests
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(request_ordinal)
        {
            return;
        }
        let at = self.now_us_from_accept();
        self.emit("first_byte", request_ordinal, 0, at, at);
    }
}

/// Which route-gated provider progress clock exhausted its active time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProgressClockExpired {
    ChunkIdle,
    SemanticIdle,
}

/// Whether an endpoint is known to require an OS network route.
///
/// Custom endpoints are not automatically eligible: they may resolve to a
/// loopback or LAN service that remains healthy with no Internet/default
/// route. In that ambiguous case clocks keep counting exactly as before.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RouteGating {
    Enabled,
    Disabled,
}

impl RouteGating {
    #[must_use]
    pub(crate) fn for_endpoint(endpoint: &str) -> Self {
        let Ok(url) = reqwest::Url::parse(endpoint) else {
            return Self::Disabled;
        };
        let Some(host) = url.host_str() else {
            return Self::Disabled;
        };
        if host.eq_ignore_ascii_case("localhost")
            || host.to_ascii_lowercase().ends_with(".localhost")
        {
            return Self::Disabled;
        }
        match host.parse::<std::net::IpAddr>() {
            Ok(std::net::IpAddr::V4(address))
                if address.is_loopback()
                    || address.is_private()
                    || address.is_link_local()
                    || address.is_unspecified() =>
            {
                Self::Disabled
            }
            Ok(std::net::IpAddr::V6(address))
                if address.is_loopback()
                    || address.is_unique_local()
                    || address.is_unicast_link_local()
                    || address.is_unspecified() =>
            {
                Self::Disabled
            }
            _ => Self::Enabled,
        }
    }

    const fn enabled(self) -> bool {
        matches!(self, Self::Enabled)
    }
}

/// Request-local SSE state that must cross the producer-task boundary
/// together. In particular, the trace coordinates are captured before
/// `tokio::spawn` because Tokio task-local values do not propagate to the
/// spawned decoder task.
#[derive(Debug)]
pub(crate) struct SseRequestContext {
    pub(crate) route_gating: RouteGating,
    pub(crate) turn_trace: Option<(TurnTraceContext, u64)>,
    pub(crate) idle_deadline: Option<ProviderIdleDeadline>,
}

impl SseRequestContext {
    #[must_use]
    pub(crate) fn new(
        route_gating: RouteGating,
        turn_trace: Option<(TurnTraceContext, u64)>,
    ) -> Self {
        Self {
            route_gating,
            turn_trace,
            idle_deadline: ProviderIdleDeadline::current(),
        }
    }

    #[must_use]
    pub(crate) fn capture(route_gating: RouteGating) -> Self {
        Self::new(route_gating, current_turn_trace_context())
    }
}

/// Two active-time clocks for one response body. Raw chunks reset only the
/// byte-idle clock; normalized content/tool/usage events reset the longer
/// semantic-progress clock. Confirmed route-down intervals decrement neither.
///
/// This type deliberately knows nothing about the run deadline. The daemon's
/// absolute monotonic deadline remains armed outside the provider producer,
/// so pausing these attribution clocks can never extend a run's hard budget.
#[derive(Debug)]
pub(crate) struct ProviderProgressClock {
    chunk_idle_budget: Duration,
    semantic_idle_budget: Duration,
    chunk_idle_remaining: Duration,
    semantic_idle_remaining: Duration,
    sampled_at: Instant,
    sampled_route: haider_platform::RouteStatus,
    reported_unavailable: bool,
    route_gating: RouteGating,
}

impl ProviderProgressClock {
    #[must_use]
    pub(crate) fn new(
        chunk_idle_budget: Duration,
        semantic_idle_budget: Duration,
        route_gating: RouteGating,
    ) -> Self {
        let sampled_route = if route_gating.enabled() {
            haider_platform::route_status()
        } else {
            haider_platform::RouteStatus::Unknown
        };
        Self {
            chunk_idle_budget,
            semantic_idle_budget,
            chunk_idle_remaining: chunk_idle_budget,
            semantic_idle_remaining: semantic_idle_budget,
            sampled_at: Instant::now(),
            sampled_route,
            reported_unavailable: false,
            route_gating,
        }
    }

    pub(crate) fn observe_raw_chunk(&mut self) {
        self.chunk_idle_remaining = self.chunk_idle_budget;
    }

    pub(crate) fn observe_semantic_progress(&mut self) {
        self.semantic_idle_remaining = self.semantic_idle_budget;
    }

    #[cfg(test)]
    fn elapse_for_test(
        &mut self,
        elapsed: Duration,
        previous: haider_platform::RouteStatus,
        current: haider_platform::RouteStatus,
    ) {
        self.sampled_route = previous;
        self.account_route_interval(elapsed, current);
    }

    #[cfg(test)]
    fn expired_for_test(&self) -> Option<ProgressClockExpired> {
        if self.chunk_idle_remaining.is_zero() {
            Some(ProgressClockExpired::ChunkIdle)
        } else if self.semantic_idle_remaining.is_zero() {
            Some(ProgressClockExpired::SemanticIdle)
        } else {
            None
        }
    }

    async fn sample_route_and_publish(
        &mut self,
        sender: &mpsc::Sender<ProviderStreamItem>,
    ) -> bool {
        let current = if self.route_gating.enabled() {
            haider_platform::route_status()
        } else {
            haider_platform::RouteStatus::Unknown
        };
        let now = Instant::now();
        let elapsed = now.saturating_duration_since(self.sampled_at);
        self.account_route_interval(elapsed, current);
        self.sampled_at = now;

        let unavailable = current == haider_platform::RouteStatus::Unavailable;
        if unavailable != self.reported_unavailable {
            self.reported_unavailable = unavailable;
            let event = if unavailable {
                StreamEvent::NetworkUnavailable
            } else {
                StreamEvent::NetworkRestored
            };
            if sender.send(Ok(event)).await.is_err() {
                return false;
            }
        }
        true
    }

    fn account_route_interval(&mut self, elapsed: Duration, current: haider_platform::RouteStatus) {
        let current = if self.route_gating.enabled() {
            current
        } else {
            self.sampled_route = haider_platform::RouteStatus::Unknown;
            haider_platform::RouteStatus::Unknown
        };
        if self.sampled_route != haider_platform::RouteStatus::Unavailable
            && current != haider_platform::RouteStatus::Unavailable
        {
            self.chunk_idle_remaining = self.chunk_idle_remaining.saturating_sub(elapsed);
            self.semantic_idle_remaining = self.semantic_idle_remaining.saturating_sub(elapsed);
        }
        self.sampled_route = current;
    }

    pub(crate) async fn wait_for_next<T>(
        &mut self,
        future: impl std::future::Future<Output = T>,
        sender: &mpsc::Sender<ProviderStreamItem>,
    ) -> Result<Option<T>, ProgressClockExpired> {
        tokio::pin!(future);
        loop {
            if !self.sample_route_and_publish(sender).await {
                return Ok(None);
            }
            if self.chunk_idle_remaining.is_zero() {
                return Err(ProgressClockExpired::ChunkIdle);
            }
            if self.semantic_idle_remaining.is_zero() {
                return Err(ProgressClockExpired::SemanticIdle);
            }
            let until_sample = if self.sampled_route == haider_platform::RouteStatus::Unavailable {
                ROUTE_STATE_POLL_INTERVAL
            } else {
                ROUTE_STATE_POLL_INTERVAL
                    .min(self.chunk_idle_remaining)
                    .min(self.semantic_idle_remaining)
            };
            tokio::select! {
                biased;
                result = &mut future => {
                    // Charge active time up to the raw chunk BEFORE the caller
                    // resets byte/semantic budgets for that progress. Sampling
                    // on only the next loop would subtract the pre-progress
                    // wait from freshly reset clocks and make periodic output
                    // time out as if it were one continuous silence.
                    if !self.sample_route_and_publish(sender).await {
                        return Ok(None);
                    }
                    return Ok(Some(result));
                },
                () = sleep(until_sample) => {}
            }
        }
    }
}

/// Runs a response-open blame clock in active route time. The caller's
/// enclosing [`before_provider_request_deadline`] remains a separate absolute
/// timer and can still terminate this future while the route is down.
pub(crate) async fn route_gated_timeout<T>(
    budget: Duration,
    future: impl std::future::Future<Output = T>,
    route_gating: RouteGating,
) -> Result<T, ()> {
    if !route_gating.enabled() {
        return tokio::time::timeout(budget, future).await.map_err(|_| ());
    }
    let mut remaining = budget;
    let mut sampled_at = Instant::now();
    let mut sampled_route = haider_platform::route_status();
    tokio::pin!(future);
    loop {
        let current = haider_platform::route_status();
        let now = Instant::now();
        if sampled_route != haider_platform::RouteStatus::Unavailable
            && current != haider_platform::RouteStatus::Unavailable
        {
            remaining = remaining.saturating_sub(now.saturating_duration_since(sampled_at));
        }
        sampled_at = now;
        sampled_route = current;
        if remaining.is_zero() {
            return Err(());
        }
        let until_sample = if sampled_route == haider_platform::RouteStatus::Unavailable {
            ROUTE_STATE_POLL_INTERVAL
        } else {
            ROUTE_STATE_POLL_INTERVAL.min(remaining)
        };
        tokio::select! {
            biased;
            result = &mut future => return Ok(result),
            () = sleep(until_sample) => {}
        }
    }
}

pub(crate) fn has_semantic_progress(items: &[ProviderStreamItem]) -> bool {
    items.iter().any(|item| {
        matches!(
            item,
            Ok(StreamEvent::TextDelta { .. }
                | StreamEvent::ReasoningDelta { .. }
                | StreamEvent::RefusalDelta { .. }
                | StreamEvent::ToolCallStart { .. }
                | StreamEvent::ToolCallArgsDelta { .. }
                | StreamEvent::ToolCallEnd { .. }
                | StreamEvent::ServerToolUse { .. }
                | StreamEvent::ServerToolResult { .. }
                | StreamEvent::UsageUpdate(_))
        )
    })
}

pub(crate) fn semantic_progress_timeout_error(provider: &str, timeout: Duration) -> ProviderError {
    ProviderError::new(
        ProviderErrorKind::Transport,
        format!(
            "{provider} stream produced no model content, tool use, or usage for {} seconds",
            timeout.as_secs()
        ),
    )
    .with_presentation(provider_timeout_presentation())
    .with_timeout_budget(duration_ms(timeout), duration_ms(timeout))
}

/// Time reserved after a provider request is stopped so the daemon can
/// durably terminalize the run and the client can receive that fact before
/// its own wall-clock deadline.
pub const PROVIDER_DEADLINE_SAFETY_MARGIN: Duration = Duration::from_secs(1);

#[cfg(test)]
#[allow(clippy::expect_used)]
#[allow(unsafe_code)]
mod allocation_probe {
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::cell::Cell;

    thread_local! {
        static ACTIVE: Cell<bool> = const { Cell::new(false) };
        static LIVE: Cell<usize> = const { Cell::new(0) };
        static PEAK: Cell<usize> = const { Cell::new(0) };
    }

    struct CountingAllocator;

    #[global_allocator]
    static ALLOCATOR: CountingAllocator = CountingAllocator;

    fn allocated(bytes: usize) {
        ACTIVE.with(|active| {
            if !active.get() {
                return;
            }
            LIVE.with(|live| {
                let current = live.get().saturating_add(bytes);
                live.set(current);
                PEAK.with(|peak| peak.set(peak.get().max(current)));
            });
        });
    }

    fn deallocated(bytes: usize) {
        ACTIVE.with(|active| {
            if active.get() {
                LIVE.with(|live| live.set(live.get().saturating_sub(bytes)));
            }
        });
    }

    unsafe impl GlobalAlloc for CountingAllocator {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            let pointer = unsafe { System.alloc(layout) };
            if !pointer.is_null() {
                allocated(layout.size());
            }
            pointer
        }

        unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
            let pointer = unsafe { System.alloc_zeroed(layout) };
            if !pointer.is_null() {
                allocated(layout.size());
            }
            pointer
        }

        unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
            deallocated(layout.size());
            unsafe { System.dealloc(pointer, layout) };
        }

        unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
            let resized = unsafe { System.realloc(pointer, layout, new_size) };
            if !resized.is_null() {
                if new_size >= layout.size() {
                    allocated(new_size - layout.size());
                } else {
                    deallocated(layout.size() - new_size);
                }
            }
            resized
        }
    }

    struct ProbeGuard;

    impl Drop for ProbeGuard {
        fn drop(&mut self) {
            ACTIVE.with(|active| active.set(false));
        }
    }

    pub(crate) fn measure_peak<T>(operation: impl FnOnce() -> T) -> (T, usize) {
        LIVE.with(|live| live.set(0));
        PEAK.with(|peak| peak.set(0));
        ACTIVE.with(|active| active.set(true));
        let guard = ProbeGuard;
        let result = operation();
        let peak = PEAK.with(Cell::get);
        drop(guard);
        (result, peak)
    }
}

#[cfg(test)]
pub(crate) use allocation_probe::measure_peak as measure_peak_test_allocation;

pub use cachemaxxing::{
    CacheEconomicSample, CacheMarkerMode, CachePlacementCapabilities, CacheScenario,
    CacheWritePrice, InlineBreakpointPlan, PreparedProviderView, ProviderViewContinuity,
    ProviderViewInvariantError, cache_placement_capabilities, economic_cache_hit_rate,
    plan_inline_breakpoints, reusable_previous_history_end, validate_provider_view_prefix,
};
pub use oauth_identity::{
    ANTHROPIC_OAUTH_PROFILE_URL, AnthropicOAuthIdentitySource, GrokOAuthIdentitySource,
    IdentityEndpoint, IdentityError, KimiOAuthIdentitySource, OAuthIdentitySource, OAuthTokens,
    OpenAiOAuthIdentitySource, oauth_identity_source, openai_user_account_coordinate,
    openai_workspace_from_account_coordinate,
};

const HTTP_ERROR_BODY_LIMIT: usize = 64 * 1024;
/// Provider connections survive normal think/tool gaps and can be reused by
/// concurrently-started child turns. Reqwest negotiates HTTP/2 through ALPN;
/// this only changes transport reuse, never request bodies or headers.
pub(crate) const PROVIDER_POOL_IDLE_TIMEOUT: Duration = Duration::from_secs(10 * 60);
/// Transport keep-alives keep a pooled provider connection live across normal
/// idle/tool gaps and surface a dead NAT mapping before the next request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ProviderKeepAliveConfig {
    pub(crate) http2_interval: Duration,
    pub(crate) http2_while_idle: bool,
    pub(crate) tcp_interval: Duration,
}

pub(crate) const PROVIDER_KEEP_ALIVE: ProviderKeepAliveConfig = ProviderKeepAliveConfig {
    http2_interval: Duration::from_secs(30),
    http2_while_idle: true,
    tcp_interval: Duration::from_secs(30),
};

fn provider_http_client_builder() -> reqwest::ClientBuilder {
    haider_platform::native_http_client_builder()
        .http2_keep_alive_interval(PROVIDER_KEEP_ALIVE.http2_interval)
        .http2_keep_alive_while_idle(PROVIDER_KEEP_ALIVE.http2_while_idle)
        .tcp_keepalive(PROVIDER_KEEP_ALIVE.tcp_interval)
}

/// Digests Haider-owned tool definitions after recursively sorting object
/// keys in their schemas.
///
/// The typed input deliberately prevents provider-produced tool arguments or
/// provider-opaque/signed blocks from crossing this canonicalization seam.
#[must_use]
pub fn canonical_tool_definitions_digest(tools: &[ToolDefinition]) -> String {
    canonical_tool_definitions_digest_inner(tools).unwrap_or_else(|| {
        blake3::hash(b"haider-owned-json-serialization-error")
            .to_hex()
            .to_string()
    })
}

fn canonical_tool_definitions_digest_inner(tools: &[ToolDefinition]) -> Option<String> {
    let mut ordered = tools
        .iter()
        .map(|tool| {
            let mut schema = Vec::new();
            write_canonical_json(&tool.input_schema, &mut schema).ok()?;
            Some((tool, schema))
        })
        .collect::<Option<Vec<_>>>()?;
    ordered.sort_by(|(left, left_schema), (right, right_schema)| {
        left.name
            .cmp(&right.name)
            .then_with(|| left.description.cmp(&right.description))
            .then_with(|| left_schema.cmp(right_schema))
    });
    let mut writer = Blake3Writer::default();
    writer.hasher.update(b"[");
    for (index, (tool, schema)) in ordered.iter().enumerate() {
        if index > 0 {
            writer.hasher.update(b",");
        }
        writer.hasher.update(b"{\"description\":");
        serde_json::to_writer(&mut writer, &tool.description).ok()?;
        writer.hasher.update(b",\"input_schema\":");
        writer.hasher.update(schema);
        writer.hasher.update(b",\"name\":");
        serde_json::to_writer(&mut writer, &tool.name).ok()?;
        writer.hasher.update(b"}");
    }
    writer.hasher.update(b"]");
    Some(writer.finish())
}

fn write_canonical_json(value: &serde_json::Value, output: &mut Vec<u8>) -> serde_json::Result<()> {
    match value {
        serde_json::Value::Array(values) => {
            output.push(b'[');
            for (index, value) in values.iter().enumerate() {
                if index > 0 {
                    output.push(b',');
                }
                write_canonical_json(value, output)?;
            }
            output.push(b']');
            Ok(())
        }
        serde_json::Value::Object(values) => {
            output.push(b'{');
            let mut keys = values.keys().collect::<Vec<_>>();
            keys.sort_unstable();
            for (index, key) in keys.into_iter().enumerate() {
                if index > 0 {
                    output.push(b',');
                }
                serde_json::to_writer(&mut *output, key)?;
                output.push(b':');
                write_canonical_json(&values[key], output)?;
            }
            output.push(b'}');
            Ok(())
        }
        scalar => serde_json::to_writer(output, scalar),
    }
}

/// Freezes Haider-owned tool schemas as one cache ABI: definitions are sorted
/// by stable identity and every schema object is recursively key-sorted.
/// Provider-produced arguments and opaque blocks never cross this seam.
#[must_use]
pub fn canonical_tool_definitions(tools: &[ToolDefinition]) -> Vec<ToolDefinition> {
    fn canonicalize(value: serde_json::Value) -> serde_json::Value {
        match value {
            serde_json::Value::Array(values) => {
                serde_json::Value::Array(values.into_iter().map(canonicalize).collect())
            }
            serde_json::Value::Object(values) => {
                let sorted = values
                    .into_iter()
                    .map(|(key, value)| (key, canonicalize(value)))
                    .collect::<std::collections::BTreeMap<_, _>>();
                serde_json::Value::Object(sorted.into_iter().collect())
            }
            scalar => scalar,
        }
    }

    let mut frozen = tools
        .iter()
        .cloned()
        .map(|mut tool| {
            tool.input_schema = canonicalize(tool.input_schema);
            tool
        })
        .collect::<Vec<_>>();
    frozen.sort_by(|left, right| {
        left.name
            .cmp(&right.name)
            .then_with(|| left.description.cmp(&right.description))
            .then_with(|| {
                serde_json::to_vec(&left.input_schema)
                    .unwrap_or_default()
                    .cmp(&serde_json::to_vec(&right.input_schema).unwrap_or_default())
            })
    });
    frozen
}

pub(crate) fn exact_optional_wire_digest<T>(value: Option<&T>) -> String
where
    T: Serialize + ?Sized,
{
    let mut writer = Blake3Writer::default();
    if serde_json::to_writer(&mut writer, &value).is_err() {
        return blake3::hash(b"haider-final-wire-serialization-error")
            .to_hex()
            .to_string();
    }
    writer.finish()
}

#[derive(Default)]
struct Blake3Writer {
    hasher: blake3::Hasher,
    byte_len: u64,
}

impl std::io::Write for Blake3Writer {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.hasher.update(bytes);
        self.byte_len = self
            .byte_len
            .saturating_add(u64::try_from(bytes.len()).unwrap_or(u64::MAX));
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Blake3Writer {
    fn finish(self) -> String {
        self.hasher.finalize().to_hex().to_string()
    }
}

struct CompactJsonVecWriter {
    bytes: Vec<u8>,
}

impl CompactJsonVecWriter {
    fn new() -> Self {
        Self {
            bytes: Vec::with_capacity(256),
        }
    }

    fn finish(self) -> Vec<u8> {
        self.bytes
    }
}

impl std::io::Write for CompactJsonVecWriter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        let required = self.bytes.len().saturating_add(bytes.len());
        if required > self.bytes.capacity() {
            let capacity = self.bytes.capacity();
            let growth = if bytes.len() >= 64 * 1024 {
                bytes.len().saturating_add(64 * 1024)
            } else {
                capacity.saturating_div(4).max(256)
            };
            let target = required.max(capacity.saturating_add(growth));
            self.bytes
                .reserve_exact(target.saturating_sub(self.bytes.len()));
        }
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

pub(crate) fn serialize_json_fragment<T>(value: &T) -> Option<Vec<u8>>
where
    T: Serialize + ?Sized,
{
    let mut writer = CompactJsonVecWriter::new();
    serde_json::to_writer(&mut writer, value).ok()?;
    Some(writer.finish())
}

fn reply_token_locations(
    encoded: &[u8],
    bindings: &PreparedReplyBindings,
) -> Option<Vec<(usize, usize, ReplyText)>> {
    let offsets = bindings.matcher.unique_locations([encoded])?;
    let mut locations = offsets
        .into_iter()
        .enumerate()
        .filter_map(|(index, offset)| {
            offset.map(|offset| {
                (
                    offset,
                    bindings.matcher.token_lengths[index],
                    bindings.items[index].text.clone(),
                )
            })
        })
        .collect::<Vec<_>>();
    locations.sort_unstable_by_key(|(offset, _, _)| *offset);
    let mut end = 0;
    for (offset, len, _) in &locations {
        if *offset < end {
            return None;
        }
        end = offset.checked_add(*len)?;
    }
    Some(locations)
}

pub(crate) fn provider_view_json_blob<T: Serialize + ?Sized>(
    value: &T,
    bindings: &PreparedReplyBindings,
) -> Option<haider_protocol::cache::ProviderViewBlobV1> {
    use haider_protocol::cache::ProviderViewBlobSegmentV1;

    let encoded = serialize_json_fragment(value)?;
    let locations = reply_token_locations(&encoded, bindings)?;
    if locations.is_empty() {
        return Some(haider_protocol::cache::ProviderViewBlobV1::new(encoded));
    }
    let mut segments = Vec::with_capacity(locations.len().saturating_mul(2).saturating_add(1));
    let mut cursor = 0;
    for (offset, token_len, text) in locations {
        if cursor < offset {
            segments.push(ProviderViewBlobSegmentV1::Bytes(
                encoded[cursor..offset].to_vec(),
            ));
        }
        segments.push(ProviderViewBlobSegmentV1::JsonString(text));
        cursor = offset.saturating_add(token_len);
    }
    if cursor < encoded.len() {
        segments.push(ProviderViewBlobSegmentV1::Bytes(encoded[cursor..].to_vec()));
    }
    haider_protocol::cache::ProviderViewBlobV1::segmented(segments).ok()
}

pub(crate) fn exact_json_digest_with_replies<T: Serialize + ?Sized>(
    value: &T,
    bindings: &PreparedReplyBindings,
) -> Option<String> {
    provider_view_json_blob(value, bindings)?
        .block
        .content_hash
        .strip_prefix("blake3:")
        .map(str::to_owned)
}

fn write_json_reply_scalar(
    writer: &mut impl std::io::Write,
    text: &ReplyText,
) -> std::io::Result<()> {
    const WINDOW_BYTES: usize = 16 * 1_024;
    writer.write_all(b"\"")?;
    let mut result = Ok(());
    text.visit_strs(|segment| {
        let mut start = 0;
        while result.is_ok() && start < segment.len() {
            let mut end = start.saturating_add(WINDOW_BYTES).min(segment.len());
            while end > start && !segment.is_char_boundary(end) {
                end -= 1;
            }
            match serde_json::to_vec(&segment[start..end]) {
                Ok(encoded) => result = writer.write_all(&encoded[1..encoded.len() - 1]),
                Err(error) => result = Err(std::io::Error::other(error)),
            }
            start = end;
        }
    });
    result?;
    writer.write_all(b"\"")
}

fn write_json_value_with_replies(
    writer: &mut impl std::io::Write,
    value: &serde_json::Value,
    bindings: &PreparedReplyBindings,
) -> std::io::Result<()> {
    let encoded = serialize_json_fragment(value)
        .ok_or_else(|| std::io::Error::other("provider JSON template could not serialize"))?;
    let locations = reply_token_locations(&encoded, bindings)
        .ok_or_else(|| std::io::Error::other("provider reply marker was ambiguous"))?;
    let mut cursor = 0;
    for (offset, token_len, text) in locations {
        writer.write_all(&encoded[cursor..offset])?;
        write_json_reply_scalar(writer, &text)?;
        cursor = offset.saturating_add(token_len);
    }
    writer.write_all(&encoded[cursor..])
}

pub(crate) fn exact_wire_block_ref<T>(
    value: &T,
) -> Option<haider_protocol::cache::ProviderViewBlockRefV1>
where
    T: Serialize + ?Sized,
{
    let mut writer = Blake3Writer::default();
    serde_json::to_writer(&mut writer, value).ok()?;
    Some(haider_protocol::cache::ProviderViewBlockRefV1 {
        content_hash: format!("blake3:{}", writer.hasher.finalize().to_hex()),
        byte_len: writer.byte_len,
    })
}

pub(crate) fn exact_wire_size<T>(value: &T) -> Option<u64>
where
    T: Serialize + ?Sized,
{
    let mut writer = Blake3Writer::default();
    serde_json::to_writer(&mut writer, value).ok()?;
    Some(writer.byte_len)
}

pub(crate) type SerializedProviderViewHistory = (
    Vec<haider_protocol::cache::ProviderViewBlobV1>,
    Option<Vec<haider_protocol::cache::ProviderViewBlockRefV1>>,
    Option<usize>,
);

/// Serializes the current stable history once for M4's CAS. When the prior
/// boundary is a true prefix, its ledger refs are derived from those same
/// bytes instead of serializing the old history again.
pub(crate) fn serialized_provider_view_history(
    history: &[serde_json::Value],
    history_wire_start: usize,
    stable_wire_end: usize,
    previous_wire_end: Option<usize>,
    reply_bindings: &PreparedReplyBindings,
) -> Option<SerializedProviderViewHistory> {
    let start = history_wire_start.min(history.len());
    let stable_end = stable_wire_end.max(start).min(history.len());
    let blocks = history[start..stable_end]
        .iter()
        .map(|value| provider_view_json_blob(value, reply_bindings))
        .collect::<Option<Vec<_>>>()?;
    let Some(previous_end) = previous_wire_end else {
        return Some((blocks, None, None));
    };
    let previous_end = previous_end.max(start).min(history.len());
    let previous_len = previous_end.saturating_sub(start);
    if previous_len <= blocks.len() {
        let refs = blocks[..previous_len]
            .iter()
            .map(|blob| blob.block.clone())
            .collect();
        return Some((blocks, Some(refs), Some(previous_len)));
    }
    let refs = history[start..previous_end]
        .iter()
        .map(|value| provider_view_json_blob(value, reply_bindings).map(|blob| blob.block))
        .collect::<Option<Vec<_>>>()?;
    Some((blocks, Some(refs), None))
}

/// Reuses the exact CAS fragments produced by M4 for the stable rendered
/// system/tools/history digests. History is hashed as JSON punctuation plus
/// the already serialized blocks, so no prompt-sized digest buffer exists.
/// The blobs move into [`PreparedTurn`] and are drained by the ledger writer;
/// they are never copied back into a second provider view.
pub(crate) fn rendered_prefix_digests_from_provider_view(
    request: &TurnRequest,
    provider_view: &mut PreparedProviderView,
    history_includes_system: bool,
    previous_history_block_len: Option<usize>,
) -> Option<(
    PrefixDigests,
    Option<String>,
    Vec<haider_protocol::cache::ProviderViewBlobV1>,
)> {
    let system = cas_block_digest(&provider_view.ledger().system_block)?;
    let tools = cas_block_digest(&provider_view.ledger().tool_schema_block)?;
    let history_block_len = provider_view.ledger().history_blocks.len();
    let storage_blobs = provider_view.take_storage_blobs();
    let history = storage_blobs.get(2..)?;
    let history = history.get(..history_block_len)?;
    let mut digests = request.cache_metadata.as_ref()?.prefix_digests.clone();
    digests.system = system;
    digests.tools = tools;
    digests.immutable_history =
        cas_history_digest(&storage_blobs, history, history_includes_system)?;
    let previous = previous_history_block_len
        .and_then(|len| history.get(..len))
        .and_then(|history| cas_history_digest(&storage_blobs, history, history_includes_system));
    Some((digests, previous, storage_blobs))
}

fn cas_block_digest(block: &haider_protocol::cache::ProviderViewBlockRefV1) -> Option<String> {
    block
        .content_hash
        .strip_prefix("blake3:")
        .filter(|digest| digest.len() == 64)
        .map(str::to_owned)
}

fn cas_history_digest(
    storage_blobs: &[haider_protocol::cache::ProviderViewBlobV1],
    history: &[haider_protocol::cache::ProviderViewBlobV1],
    include_system: bool,
) -> Option<String> {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"[");
    let mut wrote_value = false;
    if include_system {
        storage_blobs
            .first()?
            .visit_bytes(|bytes| {
                hasher.update(bytes);
            })
            .ok()?;
        wrote_value = true;
    }
    for blob in history {
        if wrote_value {
            hasher.update(b",");
        }
        blob.visit_bytes(|bytes| {
            hasher.update(bytes);
        })
        .ok()?;
        wrote_value = true;
    }
    hasher.update(b"]");
    Some(hasher.finalize().to_hex().to_string())
}

/// Encodes a completed provider wire tree exactly once. The DOM and growing
/// body necessarily overlap during encoding; consuming the DOM releases it
/// before the request is opened and prevents any later re-encoding.
#[cfg(test)]
pub(crate) fn serialize_json_body(payload: serde_json::Value) -> Result<Vec<u8>, ProviderError> {
    serialize_prepared_json_body(PreparedWire {
        payload,
        history_boundary: None,
        reply_bindings: PreparedReplyBindings::default(),
    })
}

pub(crate) fn serialize_prepared_json_body(
    prepared: PreparedWire,
) -> Result<Vec<u8>, ProviderError> {
    serialize_prepared_json_body_ref(&prepared)
}

pub(crate) fn serialize_prepared_json_body_ref(
    prepared: &PreparedWire,
) -> Result<Vec<u8>, ProviderError> {
    let mut writer = CompactJsonVecWriter::new();
    write_json_value_with_replies(&mut writer, &prepared.payload, &prepared.reply_bindings)
        .map_err(|error| {
            ProviderError::new(
                ProviderErrorKind::Internal,
                format!("provider request body could not serialize: {error}"),
            )
        })?;
    tool_delivery::observe_body(&prepared.payload);
    Ok(writer.finish())
}

pub use acp::{
    ACP_OAUTH_PERSONAL_METHOD_ID, AntigravityAcpProvider, AntigravitySessionConfig,
    GOOGLE_ANTIGRAVITY_PROVIDER_NAME,
};
pub use anthropic::{
    ANTHROPIC_API_URL, ANTHROPIC_COMPUTER_BETA_20250124, ANTHROPIC_COMPUTER_BETA_20251124,
    ANTHROPIC_FAST_BETA_VALUE, ANTHROPIC_OAUTH_BASE_URL, ANTHROPIC_OAUTH_BETA_HEADER,
    ANTHROPIC_OAUTH_BETA_VALUE, ANTHROPIC_OAUTH_PROVIDER_NAME, ANTHROPIC_OAUTH_SYSTEM_IDENTITY,
    ANTHROPIC_PROVIDER_NAME, AnthropicCacheTtl, AnthropicCapture, AnthropicComputerToolVersion,
    AnthropicProvider, AnthropicRetryPolicy, AnthropicTransportConfig,
    BEDROCK_MANTLE_DEFAULT_BASE_URL, BEDROCK_PROVIDER_NAME, BEDROCK_SEED_MODELS,
    VERTEX_ANTHROPIC_VERSION, VERTEX_PROVIDER_NAME, VERTEX_SEED_MODELS,
    anthropic_computer_tool_version, anthropic_http_client_build_count, bedrock_mantle_base_url,
    replay_anthropic_http_error, replay_anthropic_native_computer_sse, replay_anthropic_sse,
    select_anthropic_cache_ttl, validate_bedrock_mantle_base_url, validate_vertex_models_base_url,
    vertex_models_base_url,
};
pub use cache::{
    CACHEABLE_PROMPT_MINIMUM_POLICIES, CacheUsageAssessment, CacheablePromptMinimumPolicy,
    assess_cache_usage, cacheable_prompt_minimum, cacheable_prompt_minimum_policy,
};
pub use catalog::{
    CatalogError, CatalogSource, DiscoveredCatalog, DiscoveredModel, DiscoveredModelExtensions,
    MODEL_LIST_REFUSED_FOR_CREDENTIAL, PUBLIC_CATALOG_PROVIDERS, ProviderCatalogDefinition,
    catalog_request_url, compatible_model_id_is_display_safe, discover_models,
    discover_models_with_resolver, model_list_forbidden, model_servable_by_endpoint,
    openai_compatible_catalog_endpoint, parse_catalog, pickable, provider_catalog_definition,
};
pub use effort::{
    anthropic_default_effort, anthropic_effort_clamp, anthropic_fast_mode_supported,
    anthropic_supported_efforts, gemini_default_effort, gemini_supported_efforts,
    gemini_web_builtins_supported,
};
pub use gemini::{
    GEMINI_API_BASE_URL, GEMINI_CACHED_CONTENTS_URL, GEMINI_MODELS_URL, GEMINI_PROVIDER_NAME,
    GeminiCacheBackend, GeminiCacheRegistry, GeminiCapture, GeminiProvider, GeminiRetryPolicy,
    GeminiTransportConfig, gemini_http_client_build_count, gemini_model_http_client_build_count,
    replay_gemini_http_error, replay_gemini_sse, replay_gemini_sse_for_request,
};
pub use openai::{
    CompatibleOriginPolicy, DEEPSEEK_BASE_URL, DEEPSEEK_PROVIDER_NAME, GROK_OAUTH_BASE_URL,
    GROK_OAUTH_PROVIDER_NAME, GROK_SHELL_CLIENT_IDENTIFIER, GROK_SHELL_CLIENT_MODE,
    GROK_SHELL_CLIENT_VERSION, GROK_XAI_TOKEN_AUTH, HAIDER_CODE_ACCOUNT_URL, HAIDER_CODE_BASE_URL,
    HAIDER_CODE_PROVIDER_NAME, KIMI_OAUTH_BASE_URL, KIMI_OAUTH_PROVIDER_NAME, KimiThinkingConfig,
    KimiThinkingType, OPENAI_ALPHA_SEARCH_URL, OPENAI_CODEX_RESPONSES_LITE_HEADER,
    OPENAI_CODEX_RESPONSES_LITE_VALUE, OPENAI_COMPATIBLE_PROVIDER_NAME,
    OPENAI_DEFAULT_TRANSPORT_CONFIG, OPENAI_OAUTH_PROVIDER_NAME, OPENAI_PROVIDER_NAME,
    OPENAI_RESPONSES_API_URL, OPENAI_SUBSCRIPTION_BASE_URL, OPENAI_SUBSCRIPTION_RESPONSES_URL,
    OpenAiCapture, OpenAiCompatibleProvider, OpenAiProvider, OpenAiRetryPolicy,
    OpenAiTransportConfig, XAI_BASE_URL, XAI_PROVIDER_NAME, XAI_SEED_MODEL_CONTEXT_WINDOWS,
    azure_openai_origin, codex_alpha_search_request_body, codex_alpha_search_response_text,
    codex_alpha_search_url, grok_client_version, openai_http_client_build_count,
    replay_deepseek_chat_sse, replay_deepseek_models_response, replay_grok_chat_sse,
    replay_grok_models_response, replay_haider_code_chat_sse, replay_haider_code_models_response,
    replay_kimi_chat_sse, replay_kimi_models_response, replay_openai_chat_sse,
    replay_openai_http_error, replay_openai_models_response, replay_openai_native_computer_sse,
    replay_openai_responses_sse, replay_xai_chat_sse, replay_xai_models_response,
    validate_openai_compatible_endpoint, validate_openai_compatible_origin,
};
pub use origin::{FixedDnsResolver, FixedOriginGuard, SystemFixedDnsResolver};
pub use pricing::{
    CACHE_PRICING_POLICIES, CachePricingPolicy, CacheReadSemantics, CacheRewarmEstimate,
    CacheWriteTtl, HAIDER_CODE_PLAN_PRICES, HaiderCodePlanPrice, MODEL_RATES, ModelRate,
    cache_pricing_policy, cache_pricing_policy_for, estimate_cache_input_costs,
    estimate_cache_input_costs_for, estimate_cache_rewarm_cost_usd, estimate_chunk_cost_usd,
    estimate_chunk_cost_usd_for, estimate_normalized_usage_cost_usd,
    estimate_normalized_usage_cost_usd_for, model_rate,
};
pub use subscription_catalog::{
    has_subscription_static_catalog, subscription_static_model_ids, subscription_static_models,
};
pub use usage::{
    ANTHROPIC_OAUTH_USAGE_URL, ANTHROPIC_OAUTH_USAGE_USER_AGENT, KIMI_OAUTH_USAGE_URL,
    MeterReading, MeterUnavailable, OPENAI_OAUTH_ACCOUNT_ID_HEADER, OPENAI_OAUTH_RESET_CONSUME_URL,
    OPENAI_OAUTH_RESET_CREDITS_URL, OPENAI_OAUTH_USAGE_ORIGINATOR, OPENAI_OAUTH_USAGE_URL,
    OPENAI_OAUTH_USAGE_USER_AGENT, UsageMeterEndpoint, canonical_anthropic_limit_window,
    canonical_codex_limit_window, canonical_limit_window, normalize_utilization,
    parse_anthropic_oauth_usage, parse_grok_billing, parse_haider_code_account, parse_kimi_usages,
    parse_openai_reset_credits, parse_openai_wham_usage, parse_retry_after_at_ms,
    parse_rfc3339_to_unix_ms,
};
pub use webfetch::{
    WEB_FETCH_MAX_REDIRECTS, WEB_FETCH_OUTPUT_CAP_BYTES, WebFetchExecution, WebFetchOutcome,
    fetch_public_url, fetch_public_url_scoped_with_one_retry, fetch_public_url_with_deadline,
    fetch_public_url_with_one_retry, fetch_public_url_with_resolver, reduce_html_to_text,
};

/// Provider classes backed by production account credentials in this release.
/// New named providers append to this stable roster; custom endpoint profiles
/// remain a separate registry concern.
pub const BUILTIN_PROVIDER_NAMES: [&str; 14] = [
    ANTHROPIC_PROVIDER_NAME,
    ANTHROPIC_OAUTH_PROVIDER_NAME,
    OPENAI_PROVIDER_NAME,
    OPENAI_OAUTH_PROVIDER_NAME,
    OPENAI_COMPATIBLE_PROVIDER_NAME,
    KIMI_OAUTH_PROVIDER_NAME,
    GEMINI_PROVIDER_NAME,
    BEDROCK_PROVIDER_NAME,
    VERTEX_PROVIDER_NAME,
    DEEPSEEK_PROVIDER_NAME,
    XAI_PROVIDER_NAME,
    GROK_OAUTH_PROVIDER_NAME,
    HAIDER_CODE_PROVIDER_NAME,
    // v0.0.970: the supervised Google Antigravity agent. It is a SEPARATE
    // class from the API-key `gemini` provider above and does not change it:
    // Google owns the OAuth, and Haider speaks ACP to Google's own executable
    // instead of a GenerateContent endpoint.
    GOOGLE_ANTIGRAVITY_PROVIDER_NAME,
];

/// Provider-catalog declaration for PDF shaping. Every Anthropic Messages
/// wire endpoint accepts native `document` blocks; all other adapters use the
/// daemon's bounded extracted-text emulation.
#[must_use]
pub fn pdf_document_capability(provider: &str) -> FeatureResolve {
    if matches!(
        provider,
        ANTHROPIC_PROVIDER_NAME
            | ANTHROPIC_OAUTH_PROVIDER_NAME
            | BEDROCK_PROVIDER_NAME
            | VERTEX_PROVIDER_NAME
    ) {
        FeatureResolve::Native
    } else {
        FeatureResolve::ExplicitlyEmulated
    }
}

/// Provider-catalog declaration for IMAGE attachments, so a CLIENT can refuse
/// a picture BEFORE it costs a turn (970 owner bug 2: Ctrl+V paste-image).
///
/// This mirrors, per provider name, the `vision` field each adapter already
/// returns from [`Provider::capabilities`] — the fact the daemon enforces at
/// turn time (`worker.rs`, `ErrorCode::VisionUnsupported`). It is a
/// PROJECTION of that truth into the sync catalog path, exactly the way
/// [`pdf_document_capability`] projects `pdf_documents`: the catalog summary
/// is built without a live adapter, so the fact has to be nameable from the
/// provider id alone.
///
/// `None` is the honest "UNDECLARED" and it is not the same as a refusal: a
/// client must attach and let the daemon answer. Only `Some(Unsupported)`
/// authorizes a client-side refusal.
///
/// `model_declares` is the provider's OWN per-model declaration
/// ([`DiscoveredModelExtensions::supports_vision`]) and always wins when the
/// catalog carries one — today only Kimi (from its `supports_image_in` key)
/// and Grok publish it.
///
/// THE DOCUMENTED LIST, each entry traceable to the adapter that serves it:
///
/// | provider id | answer | adapter site |
/// |---|---|---|
/// | `anthropic`, `anthropic-oauth`, `bedrock`, `vertex` | `Native` | `anthropic.rs` `capabilities` |
/// | `openai`, `openai-oauth` | `Native` | `openai.rs` `native_capabilities` |
/// | `gemini` | `Native` | `gemini.rs` `capabilities` |
/// | `grok-oauth` | `Native` | `openai.rs` `grok_capabilities_from_model` |
/// | `kimi-oauth` | per-model, else UNDECLARED | `openai.rs` `kimi_capabilities_from_model` |
/// | `deepseek` | `Unsupported` | text-only catalog (provider catalog) |
/// | `google-antigravity` | `Unsupported` | `acp/antigravity.rs` `prompt_blocks` sends text only |
/// | `openai-compatible`, `haider-code`, `xai`, custom profiles | UNDECLARED | `openai.rs` `compatible_capabilities` |
///
/// WHY THE LAST ROW IS UNDECLARED RATHER THAN `Unsupported`. Those families
/// serve models whose SLUGS ARE USER-CONTROLLED — an arbitrary endpoint, the
/// first-party gateway's rotating catalog, xAI's own vision-capable Grok
/// builds. `compatible_capabilities` answers `Unsupported` because it refuses
/// to INFER a feature from a vendor-controlled identifier, which is a
/// statement about the adapter's knowledge, not about the model. Projecting
/// it as a declared `false` would turn "we do not know" into "you may not",
/// and a client would then refuse images that actually work. Undeclared keeps
/// the daemon the authority.
///
/// `deepseek` stays declared-unsupported because it is the one family here
/// whose inventory is a fixed, first-party, genuinely text-only seed list.
#[must_use]
pub fn vision_capability(provider: &str, model_declares: Option<bool>) -> Option<FeatureResolve> {
    if let Some(declared) = model_declares {
        return Some(if declared {
            FeatureResolve::Native
        } else {
            FeatureResolve::Unsupported
        });
    }
    if matches!(
        provider,
        ANTHROPIC_PROVIDER_NAME
            | ANTHROPIC_OAUTH_PROVIDER_NAME
            | BEDROCK_PROVIDER_NAME
            | VERTEX_PROVIDER_NAME
            | OPENAI_PROVIDER_NAME
            | OPENAI_OAUTH_PROVIDER_NAME
            | GEMINI_PROVIDER_NAME
            | GROK_OAUTH_PROVIDER_NAME
    ) {
        return Some(FeatureResolve::Native);
    }
    // `deepseek` is a fixed, first-party, genuinely text-only seed catalog.
    // `google-antigravity` is declared here for a DIFFERENT but equally
    // definite reason: its ACP turn builder sends text content blocks only, so
    // an image would be dropped on the way out rather than refused. Leaving it
    // undeclared would let the composer accept a paste that can never arrive.
    if matches!(
        provider,
        DEEPSEEK_PROVIDER_NAME | GOOGLE_ANTIGRAVITY_PROVIDER_NAME
    ) {
        return Some(FeatureResolve::Unsupported);
    }
    None
}

/// Crate marker used by the workspace self-test.
pub const CRATE_NAME: &str = "haider-provider";

/// One provider-facing conversation message.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Message {
    pub role: MessageRole,
    pub blocks: Vec<Block>,
    /// Typed input provenance retained by cached prompt projections. Provider
    /// adapters use it only to preserve a speaker boundary; it grants no
    /// instruction or approval authority and is never emitted as an API role.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_origin: Option<MessageInputOrigin>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageInputOrigin {
    Agent,
}

/// Provider-neutral, bounded record of a shell command initiated directly by
/// the user. Adapters receive this as ordinary user-role text: synthesizing a
/// native tool result would create an orphan result with no assistant call on
/// OpenAI/Gemini/Anthropic wires.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserCommandRecord {
    pub call_id: String,
    pub command: String,
    pub status: ToolStatus,
    pub exit_code: Option<i32>,
    pub output_preview: String,
    pub output_bytes: u64,
    pub output_truncated: bool,
    pub output_lossy_utf8: bool,
}

impl Message {
    #[must_use]
    pub fn peer_input(message: &haider_protocol::peer::PeerMessage) -> Self {
        let mut input = Self::user_text(message.render_for_prompt());
        input.input_origin = Some(MessageInputOrigin::Agent);
        input
    }

    pub fn user_text(text: impl Into<String>) -> Self {
        Self {
            role: MessageRole::User,
            input_origin: None,
            blocks: vec![Block::Text {
                text: text.into().into(),
            }],
        }
    }

    pub fn assistant(blocks: Vec<Block>) -> Self {
        Self {
            role: MessageRole::Assistant,
            input_origin: None,
            blocks,
        }
    }

    /// Shapes a direct `!` execution into the one cross-provider record.
    /// The explicit `origin: user_command` marker is intentionally textual as
    /// well as durable in the journal, so every provider family sees the same
    /// semantics without pretending the model made the call.
    pub fn user_command(record: UserCommandRecord) -> Self {
        let status = match record.status {
            ToolStatus::Pending => "pending",
            ToolStatus::InProgress => "in_progress",
            ToolStatus::Completed => "completed",
            ToolStatus::Failed => "failed",
            ToolStatus::Cancelled => "cancelled",
            ToolStatus::Rejected => "rejected",
            ToolStatus::Conflict => "conflict",
            ToolStatus::Unknown => "unknown",
        };
        let exit_code = record
            .exit_code
            .map_or_else(|| "none".into(), |code| code.to_string());
        let encoding = if record.output_lossy_utf8 {
            "utf-8-lossy (invalid bytes replaced)"
        } else {
            "utf-8"
        };
        let truncation = if record.output_truncated {
            format!(
                "\n[model-context output preview truncated; {} committed bytes total]",
                record.output_bytes
            )
        } else {
            String::new()
        };
        // Command and output are untrusted user/repository bytes. JSON string
        // literals keep embedded newlines and delimiter-looking text inside
        // one field line, so neither can forge this portable record boundary.
        let command_json = serde_json::Value::String(record.command).to_string();
        let output_json = serde_json::Value::String(record.output_preview).to_string();
        Self::user_text(format!(
            "[user-initiated shell command]\nrecord_format: json_string_fields_v1\norigin: user_command\ncommand_json: {command_json}\nstatus: {status}\nexit_code: {exit_code}\noutput_bytes: {}\noutput_encoding: {encoding}\noutput_json (stdout/stderr in capture order): {output_json}{truncation}\n[/user-initiated shell command]",
            record.output_bytes,
        ))
    }

    pub fn tool_result(
        call_id: impl Into<String>,
        preview: impl Into<String>,
        truncated: bool,
    ) -> Self {
        Self::tool_result_with_images(call_id, preview, truncated, Vec::new())
    }

    pub fn tool_result_with_images(
        call_id: impl Into<String>,
        preview: impl Into<String>,
        truncated: bool,
        images: Vec<ImageBlockRef>,
    ) -> Self {
        Self::tool_result_with_status(call_id, preview, truncated, images, None)
    }

    /// Retains the receipt status for local guards while provider adapters
    /// continue to render only the result's model-facing content.
    pub fn tool_result_with_receipt(
        call_id: impl Into<String>,
        preview: impl Into<String>,
        truncated: bool,
        images: Vec<ImageBlockRef>,
        status: haider_protocol::tool::ToolResultStatus,
    ) -> Self {
        Self::tool_result_with_status(call_id, preview, truncated, images, Some(status))
    }

    fn tool_result_with_status(
        call_id: impl Into<String>,
        preview: impl Into<String>,
        truncated: bool,
        images: Vec<ImageBlockRef>,
        completion_status: Option<haider_protocol::tool::ToolResultStatus>,
    ) -> Self {
        let call_id = call_id.into();
        Self {
            role: MessageRole::Tool,
            input_origin: None,
            blocks: vec![Block::ToolResult {
                call_id,
                preview: preview.into(),
                truncated,
                completion_status,
                images,
            }],
        }
    }

    pub fn tool_result_for(&self, expected_call_id: &str) -> Option<&Block> {
        (self.role == MessageRole::Tool)
            .then_some(())
            .and_then(|()| {
                self.blocks.iter().find(|block| {
                    matches!(
                        block,
                        Block::ToolResult { call_id, .. } if call_id == expected_call_id
                    )
                })
            })
    }
}

/// Applies the logical-turn image context budget to a provider-bound message
/// clone. Selection walks newest to oldest, so over-budget images are always
/// dropped oldest-first. Durable messages and CAS objects remain untouched.
///
/// Every affected tool result receives a bounded, honest text note. The note
/// names the first omitted artifact and reports any additional count without
/// allowing an untrusted result vector to grow prompt text without bound.
///
/// Returns the typed record of which tool results lost images. Callers carry
/// it on [`TurnRequest::tool_result_image_projection`]; adapters never infer
/// it from (untrusted) preview text.
pub fn apply_tool_result_image_budget(messages: &mut [Message]) -> ToolResultImageProjection {
    let mut projection = ToolResultImageProjection::default();
    elide_stale_computer_screenshots(messages, &mut projection);
    let mut retained_count = messages
        .iter()
        .flat_map(|message| &message.blocks)
        .filter_map(|block| match block {
            Block::ToolResult { images, .. } => Some(images.len()),
            _ => None,
        })
        .fold(0_usize, usize::saturating_add);
    let mut retained_bytes = messages
        .iter()
        .flat_map(|message| &message.blocks)
        .filter_map(|block| match block {
            Block::ToolResult { images, .. } => Some(
                images
                    .iter()
                    .map(|image| image.byte_len)
                    .fold(0_u64, u64::saturating_add),
            ),
            _ => None,
        })
        .fold(0_u64, u64::saturating_add);
    for message in messages {
        for block in &mut message.blocks {
            let Block::ToolResult {
                call_id,
                preview,
                images,
                ..
            } = block
            else {
                continue;
            };
            if images.is_empty() {
                continue;
            }
            let mut omitted_count = 0_usize;
            let mut omitted_bytes = 0_u64;
            let mut first_omitted = None;
            *images = std::mem::take(images)
                .into_iter()
                .filter_map(|image| {
                    if retained_count > TOOL_RESULT_IMAGE_MAX_COUNT_PER_TURN
                        || retained_bytes > TOOL_RESULT_IMAGE_MAX_BYTES_PER_TURN
                    {
                        retained_count = retained_count.saturating_sub(1);
                        retained_bytes = retained_bytes.saturating_sub(image.byte_len);
                        if first_omitted.is_none() {
                            first_omitted = Some(image.artifact.clone());
                        }
                        omitted_count = omitted_count.saturating_add(1);
                        omitted_bytes = omitted_bytes.saturating_add(image.byte_len);
                        None
                    } else {
                        Some(image)
                    }
                })
                .collect();
            if omitted_count == 0 {
                continue;
            }
            let Some(first_omitted) = first_omitted else {
                continue;
            };
            let first_omitted = bounded_context_field(first_omitted.as_str(), 96);
            preview.push_str(&tool_image_elision_marker(
                ImageElisionScope::TurnBudget,
                omitted_count,
                omitted_bytes,
                Some(&first_omitted),
            ));
            projection.record(call_id, images.is_empty());
        }
    }
    projection
}

/// Typed, request-local record of the tool results whose images
/// [`apply_tool_result_image_budget`] removed: stale computer screenshots and
/// the oldest-first turn budget. Capability degradation is not recorded: it
/// applies identically from a result's first request and never rewrites an
/// already-sent prefix.
///
/// Only the projection itself creates entries, so no tool output or page
/// text can set it. It is recomputed from durable history on every request
/// (the daemon's prompt compile and each actor request merge their records),
/// and both elisions only grow as newer images arrive, so once non-empty for
/// a conversation it stays non-empty, including after a restart or resume.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolResultImageProjection {
    /// Tool results that lost at least one image, keyed by call id.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    elided: std::collections::BTreeMap<String, ToolResultImageElision>,
}

/// How much of one tool result's image list the projection removed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolResultImageElision {
    /// Some images remain; the oldest were dropped by the turn budget.
    Partial,
    /// Every image was removed from this result.
    All,
}

impl ToolResultImageProjection {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.elided.is_empty()
    }

    /// Whether the projection rewrote an earlier tool result, invalidating
    /// signed reasoning bound to the previously sent prefix.
    #[must_use]
    pub fn rewrites_earlier_tool_results(&self) -> bool {
        !self.elided.is_empty()
    }

    /// Whether the projection removed every image of this tool result.
    #[must_use]
    pub fn elided_all_images(&self, call_id: &str) -> bool {
        self.elided.get(call_id) == Some(&ToolResultImageElision::All)
    }

    /// Unions a record computed over an earlier projection of the same
    /// history (e.g. the daemon's prompt compile) into this one.
    pub fn merge(&mut self, other: &Self) {
        for (call_id, elision) in &other.elided {
            self.record(call_id, *elision == ToolResultImageElision::All);
        }
    }

    fn record(&mut self, call_id: &str, all: bool) {
        let elision = if all {
            ToolResultImageElision::All
        } else {
            ToolResultImageElision::Partial
        };
        self.elided
            .entry(call_id.to_owned())
            .and_modify(|existing| {
                if elision == ToolResultImageElision::All {
                    *existing = elision;
                }
            })
            .or_insert(elision);
    }
}

/// Tool name whose image results are screenshots of the live desktop.
const COMPUTER_TOOL_NAME: &str = "computer";

fn computer_call_ids(messages: &[Message]) -> HashSet<String> {
    messages
        .iter()
        .flat_map(|message| &message.blocks)
        .filter_map(|block| match block {
            Block::ToolCall { call_id, name, .. } if name == COMPUTER_TOOL_NAME => {
                Some(call_id.clone())
            }
            _ => None,
        })
        .collect()
}

/// Whether [`apply_tool_result_image_budget`] will elide at least one older
/// computer screenshot, i.e. more than one computer tool result still carries
/// images. Callers use this to declare the request-only rewrite up front.
pub fn has_stale_computer_screenshots(messages: &[Message]) -> bool {
    let computer_calls = computer_call_ids(messages);
    messages
        .iter()
        .flat_map(|message| &message.blocks)
        .filter(|block| {
            matches!(
                block,
                Block::ToolResult {
                    call_id,
                    images,
                    ..
                } if !images.is_empty() && computer_calls.contains(call_id)
            )
        })
        .take(2)
        .count()
        > 1
}

/// The latest computer observation is the only full screenshot useful for
/// subsequent coordinate decisions. Older captures remain durable and
/// retrievable through their artifact refs, but do not grow every later
/// provider request. On prefix-binding Anthropic models this rewrite also
/// invalidates later signed thinking; see [`ToolResultImageProjection`].
fn elide_stale_computer_screenshots(
    messages: &mut [Message],
    projection: &mut ToolResultImageProjection,
) {
    let computer_calls = computer_call_ids(messages);
    let mut retained_latest = false;
    for message in messages.iter_mut().rev() {
        for block in message.blocks.iter_mut().rev() {
            let Block::ToolResult {
                call_id,
                preview,
                images,
                ..
            } = block
            else {
                continue;
            };
            if !computer_calls.contains(call_id) || images.is_empty() {
                continue;
            }
            if !retained_latest {
                retained_latest = true;
                continue;
            }
            let removed = std::mem::take(images);
            push_image_elision_marker(
                preview,
                ImageElisionScope::ComputerScreenshotHistory,
                &removed,
            );
            projection.record(call_id, true);
        }
    }
}

/// Explicit capability degradation for a provider/model that cannot accept
/// images. Callers apply this only to a provider-bound clone after budgeting;
/// durable image refs remain unchanged.
pub fn degrade_tool_result_images_to_placeholders(messages: &mut [Message]) {
    for message in messages {
        for block in &mut message.blocks {
            let Block::ToolResult {
                preview, images, ..
            } = block
            else {
                continue;
            };
            let removed = std::mem::take(images);
            if !removed.is_empty() {
                push_image_elision_marker(
                    preview,
                    ImageElisionScope::CapabilityDegradation,
                    &removed,
                );
                for image in removed {
                    preview.push('\n');
                    preview.push_str(&tool_image_placeholder(&image));
                }
            }
        }
    }
}

/// Why a provider-bound clone lost tool-result images. The scope string is
/// part of the `haider_elision_v1` marker the model reads.
#[derive(Debug, Clone, Copy)]
enum ImageElisionScope {
    TurnBudget,
    ComputerScreenshotHistory,
    CapabilityDegradation,
}

impl ImageElisionScope {
    fn as_str(self) -> &'static str {
        match self {
            Self::TurnBudget => "tool_result_image_budget",
            Self::ComputerScreenshotHistory => "computer_screenshot_history",
            Self::CapabilityDegradation => "tool_result_image_capability_degradation",
        }
    }

    fn reason(self) -> &'static str {
        match self {
            Self::TurnBudget => "oldest first",
            Self::ComputerScreenshotHistory => {
                "newest computer screenshot retained; full image retrievable from CAS"
            }
            Self::CapabilityDegradation => "unsupported image capability",
        }
    }
}

/// Appends the marker for images removed wholesale from one tool result.
fn push_image_elision_marker(
    preview: &mut String,
    scope: ImageElisionScope,
    removed: &[ImageBlockRef],
) {
    let omitted_bytes = removed
        .iter()
        .map(|image| image.byte_len)
        .fold(0_u64, u64::saturating_add);
    let first_omitted = removed
        .first()
        .map(|image| bounded_context_field(image.artifact.as_str(), 96));
    preview.push_str(&tool_image_elision_marker(
        scope,
        removed.len(),
        omitted_bytes,
        first_omitted.as_deref(),
    ));
}

fn tool_image_elision_marker(
    scope: ImageElisionScope,
    omitted_count: usize,
    omitted_bytes: u64,
    first_omitted: Option<&str>,
) -> String {
    format!(
        "\n{}\n",
        serde_json::json!({
            "haider_elision_v1": {
                "scope": scope.as_str(),
                "reason": scope.reason(),
                "omitted_bytes": omitted_bytes,
                "omitted_bytes_exact": true,
                "omitted_images": omitted_count,
                "first_omitted_artifact": first_omitted,
            }
        })
    )
}

fn tool_image_placeholder(image: &ImageBlockRef) -> String {
    let artifact = bounded_context_field(image.artifact.as_str(), 96);
    let media_type = bounded_context_field(&image.media_type, 32);
    format!(
        "[tool image unavailable to this provider: artifact {} ({}; {}x{}; {} bytes)]",
        artifact, media_type, image.width, image.height, image.byte_len
    )
}

fn bounded_context_field(value: &str, max_chars: usize) -> String {
    let sanitized = value
        .chars()
        .map(|character| {
            if character.is_control() {
                '�'
            } else {
                character
            }
        })
        .collect::<String>();
    let mut bounded = sanitized.chars().take(max_chars).collect::<String>();
    if value.chars().nth(max_chars).is_some() {
        bounded.push('…');
    }
    bounded
}

fn tool_image_media_type_supported(media_type: &str) -> bool {
    matches!(media_type, "image/png" | "image/jpeg")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageRole {
    User,
    Assistant,
    Tool,
}

/// The credential surface an adapter will use for its outbound request.
///
/// This exposes only the authentication class, never credential material. The
/// account factory uses it as an audit pin so an OAuth descriptor cannot be
/// silently routed through an API-key constructor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderCredentialSurface {
    Opaque,
    ApiKey,
    OAuthSubscriptionBearer,
    /// G4b (decision 5): a cloud-platform bearer token that is neither a
    /// vaulted vendor API key nor a release-owned OAuth subscription —
    /// today the Vertex GCP access token (pasted or gcloud-refreshed).
    /// Bedrock mantle deliberately stays [`Self::ApiKey`]: its bearer rides
    /// the EXACT `x-api-key` header path of the first-party key mode.
    CloudBearer,
}

/// Provider-local tool definition. The protocol tool manifest has execution
/// and permission fields that do not belong on a model-provider request.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolDefinition {
    pub name: String,
    pub description: String,
    pub input_schema: serde_json::Value,
}

/// Resolved bytes for one A2 attachment reference.
///
/// The message tree keeps only content-addressed refs. The prompt compiler
/// resolves those refs before crossing the provider boundary.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ResolvedAttachment {
    pub artifact: ArtifactRef,
    pub data_base64: String,
}

/// Ephemeral, provider-neutral coordinates for prompt-cache adapters.
///
/// This metadata describes boundaries in [`TurnRequest::messages`]; it never
/// enters the durable journal and adapters must not use it to rewrite message
/// content. Indexes are exclusive message boundaries in the normalized
/// request projection.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptCacheMetadata {
    /// End of immutable completed history and start of the volatile tail.
    pub stable_history_end: usize,
    /// Newest immutable provider/tool-loop boundary eligible for a cache
    /// marker. Absent equals `stable_history_end`; present may advance past
    /// the accepted current-user start only after a completed provider round.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cacheable_history_end: Option<usize>,
    /// Start of the accepted current user turn.
    pub current_user_start: usize,
    /// The preceding request's moving immutable-history boundary. Adapters
    /// hash the current rendered wire through this old normalized boundary
    /// so append-only growth can be distinguished from a rewritten prefix.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_stable_history_end: Option<usize>,
    /// End of the latest active compaction-summary message, when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_compaction_summary_end: Option<usize>,
    /// Index of the first request-local message spliced into this request
    /// (the volatile context snapshot). Everything before it is durable
    /// history that a later request reproduces byte-for-byte; everything from
    /// it onward is reusable only while the same snapshot is resent. Absent
    /// when nothing request-local precedes the cacheable boundary.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_local_start: Option<usize>,
    /// CM1's non-secret provider-visible component digests, reused by CM2.
    pub prefix_digests: PrefixDigests,
    /// Stable until system/tools/reasoning/provider/account/compaction change.
    pub cache_epoch: String,
    /// Exact provider-view continuity domain when a request-local snapshot
    /// changes inside otherwise reusable history. Never used for cache routing
    /// or Gemini resource identity; absent inherits `cache_epoch`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_view_epoch: Option<String>,
    /// Content address of provider/model/exact stable system/exact tool schema/
    /// dialect/serialization version. Finalized by adapter preparation and
    /// reused for routing plus resume validation.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub header_epoch: String,
    /// Stable identifier for the active compaction summary, or the root epoch.
    pub compaction_epoch: String,
    /// Provider name selected for this request.
    pub provider: String,
    /// Session identity used for ephemeral resource ownership and for
    /// transports whose routing primitive denotes a conversation. OpenAI-
    /// family prompt-cache keys deliberately do not include this field.
    pub session_scope: String,
    /// Opaque session-bound routing cohort. Empty/absent means the session
    /// scope; inherited forks carry the durable C3 root route only while the
    /// exact inherited provider-view segment remains active. This remains
    /// authoritative for conversation routes such as xAI, but not for the
    /// OpenAI-family account/prefix cache partition.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_cohort: Option<String>,
    /// Non-secret account/cache routing scope. This is the load-bearing
    /// isolation boundary for OpenAI-family prompt-cache keys.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_scope: Option<String>,
    /// Immutable, non-secret identity of the stored credential incarnation.
    /// Removing and re-adding an alias creates a new value; in-place
    /// credential replacement preserves it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_incarnation: Option<u64>,
    /// Conservative stable-prefix size estimate used by explicit-cache gates.
    #[serde(default)]
    pub stable_prefix_tokens: u64,
    /// Expected future reads in this immutable epoch. Zero is the safe default.
    #[serde(default)]
    pub expected_later_reads: u32,
    /// Observed gap since the preceding request in this cache domain.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reuse_gap_ms: Option<u64>,
}

impl PromptCacheMetadata {
    /// Fail-closed validation for ephemeral coordinates after every compiler
    /// and provider-family projection step.
    #[must_use]
    pub fn boundaries_valid(&self, message_count: usize) -> bool {
        self.stable_history_end <= self.current_user_start
            && self.current_user_start <= message_count
            && self.cacheable_history_end() >= self.stable_history_end
            && self.cacheable_history_end() <= message_count
            && self
                .latest_compaction_summary_end
                .is_none_or(|boundary| boundary > 0 && boundary <= self.stable_history_end)
    }

    #[must_use]
    pub fn cacheable_history_end(&self) -> usize {
        self.cacheable_history_end
            .unwrap_or(self.stable_history_end)
    }
}

/// Normalized request accepted by every provider adapter.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TurnRequest {
    pub messages: Vec<Message>,
    pub model: String,
    pub max_tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system_prompt: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tools: Vec<ToolDefinition>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<ResolvedAttachment>,
    /// Ephemeral cache-boundary metadata. Absent preserves the exact CM1 wire.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_metadata: Option<PromptCacheMetadata>,
    /// Typed record of request-time tool-result image elision in `messages`
    /// (see [`apply_tool_result_image_budget`]). Empty preserves the exact
    /// prior wire.
    #[serde(default, skip_serializing_if = "ToolResultImageProjection::is_empty")]
    pub tool_result_image_projection: ToolResultImageProjection,
}

pub(crate) struct StagedAttachmentMove {
    index: usize,
    marker: String,
    data_base64: Option<String>,
    moved_path: Option<Vec<AttachmentMovePathSegment>>,
}

#[derive(Clone)]
enum AttachmentMovePathSegment {
    Index(usize),
    Key(String),
}

pub(crate) fn stage_attachment_moves(
    request: &mut TurnRequest,
) -> Option<Vec<StagedAttachmentMove>> {
    static NEXT_MARKER_NONCE: AtomicU64 = AtomicU64::new(0);

    if request.attachments.is_empty() {
        return Some(Vec::new());
    }
    let marker_prefix = loop {
        let nonce = NEXT_MARKER_NONCE.fetch_add(1, Ordering::Relaxed);
        let candidate = format!("__haider_attachment_move_v1_{nonce:016x}_");
        if !serialized_request_contains(request, candidate.as_bytes())? {
            break candidate;
        }
    };
    Some(
        request
            .attachments
            .iter_mut()
            .enumerate()
            .map(|(index, attachment)| {
                // `_` is outside RFC 4648's standard alphabet, and the counting
                // pass above proves this per-call prefix is absent from every
                // other request string before the provider renders it.
                let marker = format!("{marker_prefix}{index}__");
                let data_base64 = std::mem::replace(&mut attachment.data_base64, marker.clone());
                StagedAttachmentMove {
                    index,
                    marker,
                    data_base64: Some(data_base64),
                    moved_path: None,
                }
            })
            .collect(),
    )
}

fn serialized_request_contains(request: &TurnRequest, needle: &[u8]) -> Option<bool> {
    let needle_text = std::str::from_utf8(needle).ok()?;
    if request
        .messages
        .iter()
        .flat_map(|message| &message.blocks)
        .any(|block| matches!(block, Block::Text { text } if text.contains(needle_text)))
    {
        return Some(true);
    }
    let mut writer = BytePatternWriter::new(needle);
    for block in request.messages.iter().flat_map(|message| &message.blocks) {
        if !matches!(block, Block::Text { .. }) {
            serde_json::to_writer(&mut writer, block).ok()?;
        }
    }
    serde_json::to_writer(
        &mut writer,
        &(
            &request.model,
            request.max_tokens,
            &request.system_prompt,
            &request.tools,
            &request.attachments,
            &request.cache_metadata,
        ),
    )
    .ok()?;
    Some(writer.found)
}

struct BytePatternWriter<'a> {
    needle: &'a [u8],
    failure: Vec<usize>,
    matched: usize,
    found: bool,
}

impl<'a> BytePatternWriter<'a> {
    fn new(needle: &'a [u8]) -> Self {
        let mut failure = vec![0; needle.len()];
        let mut matched = 0;
        for index in 1..needle.len() {
            while matched > 0 && needle[index] != needle[matched] {
                matched = failure[matched - 1];
            }
            if needle[index] == needle[matched] {
                matched += 1;
                failure[index] = matched;
            }
        }
        Self {
            needle,
            failure,
            matched: 0,
            found: needle.is_empty(),
        }
    }
}

impl std::io::Write for BytePatternWriter<'_> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if self.found {
            return Ok(bytes.len());
        }
        for byte in bytes {
            while self.matched > 0 && *byte != self.needle[self.matched] {
                self.matched = self.failure[self.matched - 1];
            }
            if *byte == self.needle[self.matched] {
                self.matched += 1;
                if self.matched == self.needle.len() {
                    self.found = true;
                    break;
                }
            }
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

pub(crate) fn apply_attachment_moves(
    payload: &mut serde_json::Value,
    moves: &mut [StagedAttachmentMove],
) {
    for staged in moves {
        staged.moved_path = None;
        let occurrences = count_string_value(payload, &staged.marker);
        if occurrences == 0 {
            continue;
        }
        replace_string_values(payload, staged, occurrences, &mut Vec::new());
    }
}

fn recover_attachment_moves(payload: &mut serde_json::Value, moves: &mut [StagedAttachmentMove]) {
    for staged in moves {
        let Some(path) = staged.moved_path.take() else {
            continue;
        };
        let Some(serde_json::Value::String(value)) = value_at_path_mut(payload, &path) else {
            continue;
        };
        staged.data_base64 = Some(std::mem::replace(value, staged.marker.clone()));
    }
}

fn value_at_path_mut<'a>(
    mut value: &'a mut serde_json::Value,
    path: &[AttachmentMovePathSegment],
) -> Option<&'a mut serde_json::Value> {
    for segment in path {
        value = match segment {
            AttachmentMovePathSegment::Index(index) => value.as_array_mut()?.get_mut(*index)?,
            AttachmentMovePathSegment::Key(key) => value.as_object_mut()?.get_mut(key)?,
        };
    }
    Some(value)
}

pub(crate) struct AttachmentMovePayload<'a> {
    payload: serde_json::Value,
    moves: Option<&'a mut [StagedAttachmentMove]>,
    committed: bool,
}

impl<'a> AttachmentMovePayload<'a> {
    pub(crate) fn new(
        payload: serde_json::Value,
        moves: Option<&'a mut [StagedAttachmentMove]>,
    ) -> Self {
        let mut payload_moves = Self {
            payload,
            moves,
            committed: false,
        };
        if let Some(moves) = payload_moves.moves.as_deref_mut() {
            apply_attachment_moves(&mut payload_moves.payload, moves);
        }
        payload_moves
    }

    pub(crate) fn commit(mut self) -> serde_json::Value {
        self.committed = true;
        std::mem::take(&mut self.payload)
    }
}

impl std::ops::Deref for AttachmentMovePayload<'_> {
    type Target = serde_json::Value;

    fn deref(&self) -> &Self::Target {
        &self.payload
    }
}

impl std::ops::DerefMut for AttachmentMovePayload<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.payload
    }
}

impl Drop for AttachmentMovePayload<'_> {
    fn drop(&mut self) {
        if !self.committed
            && let Some(moves) = self.moves.as_deref_mut()
        {
            recover_attachment_moves(&mut self.payload, moves);
        }
    }
}

pub(crate) fn restore_attachment_moves(
    request: &mut TurnRequest,
    moves: &mut [StagedAttachmentMove],
) {
    for staged in moves {
        if let Some(data_base64) = staged.data_base64.take()
            && let Some(attachment) = request.attachments.get_mut(staged.index)
        {
            attachment.data_base64 = data_base64;
        }
    }
}

fn count_string_value(value: &serde_json::Value, target: &str) -> usize {
    match value {
        serde_json::Value::String(value) => usize::from(value == target),
        serde_json::Value::Array(values) => values
            .iter()
            .map(|value| count_string_value(value, target))
            .sum(),
        serde_json::Value::Object(object) => object
            .values()
            .map(|value| count_string_value(value, target))
            .sum(),
        _ => 0,
    }
}

fn replace_string_values(
    value: &mut serde_json::Value,
    staged: &mut StagedAttachmentMove,
    mut remaining: usize,
    path: &mut Vec<AttachmentMovePathSegment>,
) -> usize {
    match value {
        serde_json::Value::String(value) if value == &staged.marker => {
            remaining = remaining.saturating_sub(1);
            if remaining == 0 {
                if let Some(data_base64) = staged.data_base64.take() {
                    *value = data_base64;
                    staged.moved_path = Some(path.clone());
                }
            } else if let Some(data_base64) = staged.data_base64.as_ref() {
                value.clone_from(data_base64);
            }
        }
        serde_json::Value::Array(values) => {
            for (index, value) in values.iter_mut().enumerate() {
                path.push(AttachmentMovePathSegment::Index(index));
                remaining = replace_string_values(value, staged, remaining, path);
                path.pop();
            }
        }
        serde_json::Value::Object(object) => {
            for (key, value) in object.iter_mut() {
                path.push(AttachmentMovePathSegment::Key(key.clone()));
                remaining = replace_string_values(value, staged, remaining, path);
                path.pop();
            }
        }
        _ => {}
    }
    remaining
}

/// Adapter-rendered request retained across cache-digest finalization. The
/// full wire object is built once; only provider cache-routing controls may
/// be refreshed from finalized metadata before transmission.
pub struct PreparedTurn {
    pub(crate) prefix_digests: PrefixDigests,
    pub(crate) previous_immutable_history_digest: Option<String>,
    pub(crate) cache_control: haider_protocol::provider::CacheControlObservationV1,
    pub(crate) provider_view: Option<PreparedProviderView>,
    pub(crate) provider_view_storage_blobs: Vec<haider_protocol::cache::ProviderViewBlobV1>,
    pub(crate) wire: Option<PreparedWire>,
    pub(crate) turn_trace: Option<(TurnTraceContext, u64)>,
}

pub(crate) struct PreparedWire {
    pub(crate) payload: serde_json::Value,
    pub(crate) history_boundary: Option<PreparedHistoryBoundary>,
    pub(crate) reply_bindings: PreparedReplyBindings,
}

pub(crate) struct PreparedReplyBinding {
    marker: String,
    text: ReplyText,
}

/// One compiled multi-pattern search shared by provider-view assembly and the
/// final wire serializer. Matching bytes instead of decoded strings preserves
/// the old ambiguity rule exactly, including matches in unrelated JSON text.
struct ReplyTokenMatcher {
    nodes: Vec<ReplyTokenNode>,
    token_lengths: Vec<usize>,
}

#[derive(Default)]
struct ReplyTokenNode {
    transitions: Vec<(u8, usize)>,
    failure: usize,
    outputs: Vec<usize>,
}

impl ReplyTokenMatcher {
    fn new(tokens: &[Vec<u8>]) -> Option<Self> {
        let mut nodes = vec![ReplyTokenNode::default()];
        let mut token_lengths = Vec::with_capacity(tokens.len());
        for (token_index, token) in tokens.iter().enumerate() {
            if token.is_empty() {
                return None;
            }
            token_lengths.push(token.len());
            let mut state = 0;
            for byte in token {
                let next = nodes[state]
                    .transitions
                    .iter()
                    .find_map(|(candidate, next)| (candidate == byte).then_some(*next));
                state = match next {
                    Some(next) => next,
                    None => {
                        let next = nodes.len();
                        nodes.push(ReplyTokenNode::default());
                        nodes[state].transitions.push((*byte, next));
                        next
                    }
                };
            }
            nodes[state].outputs.push(token_index);
        }

        let mut pending = std::collections::VecDeque::new();
        for (_, child) in nodes[0].transitions.clone() {
            pending.push_back(child);
        }
        while let Some(state) = pending.pop_front() {
            for (byte, child) in nodes[state].transitions.clone() {
                let mut failure = nodes[state].failure;
                while failure != 0 && Self::transition(&nodes[failure], byte).is_none() {
                    failure = nodes[failure].failure;
                }
                if let Some(next) = Self::transition(&nodes[failure], byte) {
                    failure = next;
                }
                nodes[child].failure = failure;
                let inherited = nodes[failure].outputs.clone();
                nodes[child].outputs.extend(inherited);
                pending.push_back(child);
            }
        }
        Some(Self {
            nodes,
            token_lengths,
        })
    }

    fn transition(node: &ReplyTokenNode, byte: u8) -> Option<usize> {
        node.transitions
            .iter()
            .find_map(|(candidate, next)| (*candidate == byte).then_some(*next))
    }

    /// Returns each pattern's sole byte offset. A second occurrence is the
    /// same ambiguity the former per-pattern `windows()` scan rejected.
    fn unique_locations<'a>(
        &self,
        chunks: impl IntoIterator<Item = &'a [u8]>,
    ) -> Option<Vec<Option<usize>>> {
        let mut locations = vec![None; self.token_lengths.len()];
        let mut state = 0;
        let mut position = 0usize;
        for chunk in chunks {
            for byte in chunk {
                while state != 0 && Self::transition(&self.nodes[state], *byte).is_none() {
                    state = self.nodes[state].failure;
                }
                state = Self::transition(&self.nodes[state], *byte).unwrap_or(0);
                for token_index in &self.nodes[state].outputs {
                    let offset = position
                        .checked_add(1)?
                        .checked_sub(self.token_lengths[*token_index])?;
                    if locations[*token_index].replace(offset).is_some() {
                        return None;
                    }
                }
                position = position.checked_add(1)?;
            }
        }
        Some(locations)
    }
}

pub(crate) struct PreparedReplyBindings {
    items: Vec<PreparedReplyBinding>,
    matcher: ReplyTokenMatcher,
}

impl PreparedReplyBindings {
    pub(crate) fn try_new(items: Vec<PreparedReplyBinding>) -> Option<Self> {
        let tokens = items
            .iter()
            .map(|binding| serde_json::to_vec(&binding.marker))
            .collect::<Result<Vec<_>, _>>()
            .ok()?;
        Some(Self {
            matcher: ReplyTokenMatcher::new(&tokens)?,
            items,
        })
    }
}

impl Default for PreparedReplyBindings {
    fn default() -> Self {
        Self {
            items: Vec::new(),
            matcher: ReplyTokenMatcher {
                nodes: vec![ReplyTokenNode::default()],
                token_lengths: Vec::new(),
            },
        }
    }
}

impl std::ops::Deref for PreparedReplyBindings {
    type Target = [PreparedReplyBinding];

    fn deref(&self) -> &Self::Target {
        &self.items
    }
}

static NEXT_REPLY_MARKER: AtomicU64 = AtomicU64::new(0);

/// Places a large canonical reply in the side table before constructing the
/// provider DOM. This avoids first flattening the range into a JSON String
/// only to rediscover and replace that allocation afterward.
pub(crate) fn reply_json_value(
    text: &ReplyText,
    bindings: &mut Vec<PreparedReplyBinding>,
) -> serde_json::Value {
    let nonce = NEXT_REPLY_MARKER.fetch_add(1, Ordering::Relaxed);
    let marker = format!("__haider_provider_reply_arena_{nonce:016x}__");
    bindings.push(PreparedReplyBinding {
        marker: marker.clone(),
        text: text.clone(),
    });
    serde_json::Value::String(marker)
}

/// Projects provider-native continuation JSON into the prepared-wire marker
/// table without materializing an arena-backed text field.
pub(crate) fn provider_opaque_json_value(
    data: &haider_protocol::provider::ProviderOpaqueData,
    bind_large_replies: bool,
    bindings: &mut Vec<PreparedReplyBinding>,
) -> Result<serde_json::Value, ProviderError> {
    if !bind_large_replies {
        return Ok(data.to_json_value());
    }
    let Some((marker, text)) = data.reply_binding() else {
        return Ok(data.to_json_value());
    };
    let mut template = data.template().clone();
    let replacement = reply_json_value(text, bindings);
    if replace_provider_opaque_marker(&mut template, marker, replacement) {
        Ok(template)
    } else {
        Err(ProviderError::new(
            ProviderErrorKind::Internal,
            "provider-opaque reply marker disappeared before wire preparation",
        ))
    }
}

fn replace_provider_opaque_marker(
    value: &mut serde_json::Value,
    marker: &str,
    replacement: serde_json::Value,
) -> bool {
    match value {
        serde_json::Value::String(text) if text == marker => {
            *value = replacement;
            true
        }
        serde_json::Value::Array(values) => values
            .iter_mut()
            .any(|value| replace_provider_opaque_marker(value, marker, replacement.clone())),
        serde_json::Value::Object(fields) => fields
            .values_mut()
            .any(|value| replace_provider_opaque_marker(value, marker, replacement.clone())),
        _ => false,
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct PreparedHistoryBoundary {
    pub(crate) items: usize,
    pub(crate) last_parts: usize,
}

impl PreparedTurn {
    #[must_use]
    pub fn prefix_digests(&self) -> &PrefixDigests {
        &self.prefix_digests
    }

    #[must_use]
    pub fn previous_immutable_history_digest(&self) -> Option<&str> {
        self.previous_immutable_history_digest.as_deref()
    }

    #[must_use]
    pub fn cache_control(&self) -> &haider_protocol::provider::CacheControlObservationV1 {
        &self.cache_control
    }

    /// Exact adapter-rendered immutable view used by the conversation-store
    /// prefix invariant and restart/resume ledger.
    #[must_use]
    pub fn provider_view(&self) -> Option<&PreparedProviderView> {
        self.provider_view.as_ref()
    }

    /// Whether a built-in adapter retained the complete provider wire. Core
    /// can then return shared system/tool configuration to its canonical
    /// owner before the HTTP open without forcing another prompt clone.
    #[must_use]
    pub fn has_rendered_wire(&self) -> bool {
        self.wire.is_some()
    }

    /// Moves exact serialized provider-view blocks to the disk-backed ledger
    /// writer, leaving only hashes and boundaries in the prepared request.
    pub fn take_provider_view_storage_blobs(
        &mut self,
    ) -> Vec<haider_protocol::cache::ProviderViewBlobV1> {
        if self.provider_view_storage_blobs.is_empty() {
            self.provider_view
                .as_mut()
                .map(PreparedProviderView::take_storage_blobs)
                .unwrap_or_default()
        } else {
            std::mem::take(&mut self.provider_view_storage_blobs)
        }
    }

    /// Attaches content-free timing coordinates after the request ordinal is
    /// durably planned. This metadata is process-local and never serialized
    /// into provider bytes or journal facts.
    pub fn set_turn_trace(&mut self, trace: TurnTraceContext, request_ordinal: u64) {
        self.turn_trace = Some((trace, request_ordinal));
    }
}

tokio::task_local! {
    static PREPARED_WIRE_PAYLOAD: RefCell<Option<PreparedWire>>;
}

tokio::task_local! {
    static TURN_TRACE_CONTEXT: Option<(TurnTraceContext, u64)>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestMetadataBodySupport {
    Unsupported,
    Supported,
}

#[async_trait]
pub trait ProviderRequestAttemptRecorder: Send + Sync + fmt::Debug {
    /// Durably allocates an auxiliary physical request before its HTTP send.
    async fn record_auxiliary_attempt(
        &self,
        request_kind: ProviderRequestKind,
    ) -> Result<ProviderRequestAttemptV1, ProviderError>;
}

#[derive(Clone)]
struct ProviderRequestContext {
    attempt: ProviderRequestAttemptV1,
    mirror_body: bool,
    auxiliary_recorder: Option<Arc<dyn ProviderRequestAttemptRecorder>>,
}

tokio::task_local! {
    static PROVIDER_REQUEST_CONTEXT: Option<ProviderRequestContext>;
}

tokio::task_local! {
    static AUXILIARY_PROVIDER_REQUEST_RECORDER: Option<Arc<dyn ProviderRequestAttemptRecorder>>;
}

tokio::task_local! {
    static PROVIDER_REQUEST_DEADLINE: Option<Instant>;
}

pub(crate) fn take_prepared_wire_payload() -> Option<PreparedWire> {
    PREPARED_WIRE_PAYLOAD
        .try_with(|payload| payload.borrow_mut().take())
        .ok()
        .flatten()
}

pub(crate) fn current_turn_trace_context() -> Option<(TurnTraceContext, u64)> {
    TURN_TRACE_CONTEXT.try_with(Clone::clone).ok().flatten()
}

fn body_metadata_mirror_opted_in() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var_os("HAIDER_PROVIDER_BODY_METADATA").as_deref()
            == Some(std::ffi::OsStr::new("1"))
    })
}

/// Runs one turn-owned provider open with its immutable transport identity.
/// The scope is independent of optional timing trace state.
#[doc(hidden)]
pub async fn scope_provider_request<T>(
    attempt: ProviderRequestAttemptV1,
    body_support: RequestMetadataBodySupport,
    future: impl std::future::Future<Output = T>,
) -> T {
    let mirror_body =
        body_support == RequestMetadataBodySupport::Supported && body_metadata_mirror_opted_in();
    scope_provider_request_inner(attempt, mirror_body, None, future).await
}

/// Runs a turn-owned provider open whose adapter may issue separately
/// journaled auxiliary HTTP requests (for example Gemini cache resources).
#[doc(hidden)]
pub async fn scope_provider_request_with_recorder<T>(
    attempt: ProviderRequestAttemptV1,
    body_support: RequestMetadataBodySupport,
    auxiliary_recorder: Arc<dyn ProviderRequestAttemptRecorder>,
    future: impl std::future::Future<Output = T>,
) -> T {
    let mirror_body =
        body_support == RequestMetadataBodySupport::Supported && body_metadata_mirror_opted_in();
    scope_provider_request_inner(attempt, mirror_body, Some(auxiliary_recorder), future).await
}

/// Supplies a durable auxiliary-attempt recorder to turn startup work that
/// can conditionally issue provider HTTP without a surrounding model request.
#[doc(hidden)]
pub async fn scope_auxiliary_provider_request_recorder<T>(
    auxiliary_recorder: Arc<dyn ProviderRequestAttemptRecorder>,
    future: impl std::future::Future<Output = T>,
) -> T {
    AUXILIARY_PROVIDER_REQUEST_RECORDER
        .scope(Some(auxiliary_recorder), future)
        .await
}

async fn scope_provider_request_inner<T>(
    attempt: ProviderRequestAttemptV1,
    mirror_body: bool,
    auxiliary_recorder: Option<Arc<dyn ProviderRequestAttemptRecorder>>,
    future: impl std::future::Future<Output = T>,
) -> T {
    let context = ProviderRequestContext {
        attempt,
        mirror_body,
        auxiliary_recorder,
    };
    PROVIDER_REQUEST_CONTEXT.scope(Some(context), future).await
}

#[cfg(test)]
async fn scope_provider_request_with_explicit_mirror_for_test<T>(
    attempt: ProviderRequestAttemptV1,
    mirror_body: bool,
    future: impl std::future::Future<Output = T>,
) -> T {
    scope_provider_request_inner(attempt, mirror_body, None, future).await
}

/// Allocates and journals a fresh identity for an auxiliary HTTP request made
/// inside a provider adapter. Outside a daemon-owned turn there is no recorder
/// and the operation remains an uncorrelated control-plane request.
pub(crate) async fn record_auxiliary_provider_request(
    request_kind: ProviderRequestKind,
) -> Result<Option<ProviderRequestAttemptV1>, ProviderError> {
    if request_kind == ProviderRequestKind::Primary {
        return Err(ProviderError::new(
            ProviderErrorKind::Internal,
            "an auxiliary provider request cannot be classified as primary",
        ));
    }
    let recorder = PROVIDER_REQUEST_CONTEXT
        .try_with(|context| {
            context
                .as_ref()
                .and_then(|context| context.auxiliary_recorder.clone())
        })
        .ok()
        .flatten()
        .or_else(|| {
            AUXILIARY_PROVIDER_REQUEST_RECORDER
                .try_with(Clone::clone)
                .ok()
                .flatten()
        });
    match recorder {
        Some(recorder) => recorder
            .record_auxiliary_attempt(request_kind)
            .await
            .map(Some),
        None => Ok(None),
    }
}

/// Applies the two locked correlation headers to the current turn-owned HTTP
/// request. Control-plane requests outside a turn have no context and remain
/// unchanged.
pub(crate) fn apply_provider_request_headers(
    request: reqwest::RequestBuilder,
) -> Result<reqwest::RequestBuilder, ProviderError> {
    let context = PROVIDER_REQUEST_CONTEXT
        .try_with(Clone::clone)
        .ok()
        .flatten();
    let Some(context) = context else {
        return Ok(request);
    };
    apply_provider_request_headers_for(request, &context.attempt)
}

/// Applies the locked headers for a turn-owned auxiliary HTTP request whose
/// transport does not implement [`Provider`]. The caller must durably record
/// this same attempt before sending.
#[doc(hidden)]
pub fn apply_provider_request_headers_for(
    request: reqwest::RequestBuilder,
    attempt: &ProviderRequestAttemptV1,
) -> Result<reqwest::RequestBuilder, ProviderError> {
    if !attempt.coordinates_valid() {
        return Err(ProviderError::new(
            ProviderErrorKind::Internal,
            "turn correlation coordinates are invalid or ambiguous",
        ));
    }
    let turn =
        reqwest::header::HeaderValue::from_bytes(attempt.turn_id().as_bytes()).map_err(|_| {
            ProviderError::new(
                ProviderErrorKind::Internal,
                "turn correlation is not a valid HTTP header value",
            )
        })?;
    Ok(request
        .header(HAIDER_TURN_HEADER, turn)
        .header(HAIDER_REQUEST_KIND_HEADER, attempt.request_kind.as_str()))
}

/// Mirrors correlation into a declared-compatible JSON `metadata` object
/// only when the operator explicitly opts in. Strict adapters never call
/// this helper with support enabled.
pub(crate) fn mirror_provider_request_metadata(payload: &mut serde_json::Value) {
    let context = PROVIDER_REQUEST_CONTEXT
        .try_with(Clone::clone)
        .ok()
        .flatten();
    let Some(context) = context.filter(|context| context.mirror_body) else {
        return;
    };
    let Some(object) = payload.as_object_mut() else {
        return;
    };
    let metadata = object
        .entry("metadata")
        .or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()));
    let Some(metadata) = metadata.as_object_mut() else {
        return;
    };
    metadata.insert(
        "haider_turn".to_owned(),
        serde_json::Value::String(context.attempt.turn_id()),
    );
    metadata.insert(
        "haider_request_kind".to_owned(),
        serde_json::Value::String(context.attempt.request_kind.as_str().to_owned()),
    );
}

pub(crate) async fn scope_prepared_wire<T>(
    prepared: Option<PreparedTurn>,
    future: impl std::future::Future<Output = T>,
) -> T {
    let (payload, turn_trace) = prepared.map_or((None, None), |prepared| {
        (prepared.wire, prepared.turn_trace)
    });
    let wire = PREPARED_WIRE_PAYLOAD.scope(RefCell::new(payload), future);
    match turn_trace {
        Some(turn_trace) => TURN_TRACE_CONTEXT.scope(Some(turn_trace), wire).await,
        None => wire.await,
    }
}

/// Typed reason attached to a local provider timeout. Additive serialization
/// keeps older scripted-provider fixtures wire-compatible when no reason is
/// present.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderTimeoutReason {
    /// No bytes or frames within the logical operation budget, across retries.
    IdleTimeout,
    DeadlineExhausted,
    /// Request body did not finish uploading within its size-based budget.
    RequestUpload,
    /// Request execution began, but response headers did not open within the
    /// provider's configured transport budget.
    ResponseOpen,
}

/// Selects one request-phase budget from the provider's configured budget and
/// the remaining run/turn deadline. This is the sole deadline arithmetic for
/// provider connect/open waits and the actor's provider-open backstop.
pub fn effective_request_budget(
    provider_budget: Duration,
    remaining_deadline: Option<Duration>,
    safety_margin: Duration,
) -> Result<Duration, ProviderTimeoutReason> {
    let Some(remaining) = remaining_deadline else {
        return Ok(provider_budget);
    };
    if remaining <= safety_margin {
        return Err(ProviderTimeoutReason::DeadlineExhausted);
    }
    Ok(provider_budget.min(remaining - safety_margin))
}

fn current_provider_deadline_remaining() -> Option<Duration> {
    PROVIDER_REQUEST_DEADLINE
        .try_with(|deadline| {
            deadline.map(|deadline| deadline.saturating_duration_since(Instant::now()))
        })
        .ok()
        .flatten()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderErrorKind {
    Authentication,
    PermissionDenied,
    RateLimited,
    Overloaded,
    /// The provider rejected the request because its input does not fit the
    /// active model context window. Core may compact and retry this once.
    ContextExceeded,
    InvalidRequest,
    /// A network-class transport failure observed while the local OS reports
    /// that no usable route exists. Connect/reset/DNS failures on an available
    /// or unknown route remain provider transport failures. Completed HTTP
    /// responses and local timeout/stall decisions never use this kind.
    NetworkUnavailable,
    Transport,
    MalformedFrame,
    InvalidUtf8,
    Internal,
    /// The account cannot serve requests until billing, credits, or quota are
    /// changed. Retrying the same request cannot repair it.
    QuotaExhausted,
    /// A response stream ended before its terminal frame. Core retries this
    /// only when no semantic content has been committed.
    StreamInterrupted,
    /// Permanent endpoint/proxy/certificate-trust configuration failure.
    ConnectionConfiguration,
}

/// A provider-declared usage window, rather than an ordinary request-rate 429.
/// The account alias is supplied by the daemon at the event boundary; provider
/// adapters must not copy account identity or raw response text into this type.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageLimitInfo {
    pub window: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resets_at_ms: Option<u64>,
    pub source: UsageLimitSource,
    #[serde(default)]
    pub credit_offer: bool,
}

pub use haider_protocol::state::LimitResetSource as UsageLimitSource;

/// Parses an explicitly stated reset from local-only provider prose after a
/// typed usage-window classification. Never uses this to classify a 429.
pub fn usage_limit_message_reset_ms(message: &str, received_at_ms: u64) -> Option<u64> {
    limit_signal::message_reset_ms(message, received_at_ms)
}

/// Typed failure yielded by a provider stream. Equality compares the
/// serialized (wire/journal) fields only; the owner-local raw detail and the
/// untrusted-message marker are process-local metadata.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderError {
    pub kind: ProviderErrorKind,
    pub message: String,
    pub retryable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_after_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage_limit: Option<UsageLimitInfo>,
    /// Elapsed transport-phase wait when a local timeout budget fired.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub opened_within_ms: Option<u64>,
    /// Exact local transport-phase budget selected for the request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget_ms: Option<u64>,
    #[serde(default)]
    pub presentation: ErrorPresentation,
    /// Why a deadline-derived provider timeout fired. Tail-added so an error
    /// carrying the new reason retains every pre-v0.0.964 field prefix.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_reason: Option<ProviderTimeoutReason>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_timeout: Option<ProviderIdleTimeout>,
    /// OWNER-LOCAL ONLY: credential-redacted provider text that matched no
    /// known template. Never serialized with the error (serialized provider
    /// errors reach journal extensions and child/peer projections); core
    /// moves it into the RunFailed presentation's `provider_raw_detail`,
    /// which shareable surfaces strip.
    #[serde(skip)]
    pub provider_raw_detail: Option<String>,
    /// `message` interpolates provider- or child-controlled values (frame
    /// fields, decoder errors, agent-offered ids). Such a message is
    /// published only when it matches a known template. Not serialized: a
    /// serialized error already carries its public message.
    #[serde(skip)]
    message_untrusted: bool,
    /// Process-local: the provider prose behind `presentation.detail` and the
    /// evidence gathered so far, so a later corroboration step (captured
    /// request id, requested model, request tool-call ids) can re-decide
    /// between a template rendering and "details withheld". Never serialized.
    #[serde(skip)]
    prose_state: Option<Box<ProseState>>,
    /// Process-local strict-prose fallback, adjusted at receipt. Its state
    /// distinguishes an interpreted unknown from a fixture without
    /// response-clock context. It never overrides a typed reset or meter.
    #[serde(skip)]
    message_reset_at_ms: MessageResetFallback,
}

#[derive(Debug, Clone, Copy, Default)]
enum MessageResetFallback {
    #[default]
    Uninterpreted,
    Unknown,
    Known(u64),
}

/// What Haider itself sent for a failed provider request; see
/// [`ProviderError::corroborate_slots`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProviderSlotEvidence {
    pub requested_model: Option<String>,
    pub tool_call_ids: Vec<String>,
}

impl ProviderSlotEvidence {
    /// Model id and every tool-call id the request carries.
    #[must_use]
    pub fn from_request(request: &TurnRequest) -> Self {
        let tool_call_ids = request
            .messages
            .iter()
            .flat_map(|message| message.blocks.iter())
            .filter_map(|block| match block {
                Block::ToolCall { call_id, .. } | Block::ToolResult { call_id, .. } => {
                    Some(call_id.clone())
                }
                _ => None,
            })
            .collect();
        Self {
            requested_model: Some(request.model.clone()),
            tool_call_ids,
        }
    }
}

#[derive(Debug, Clone)]
struct ProseState {
    prose: String,
    default_detail: String,
    raw_from_prose: bool,
    evidence: ProviderSlotEvidence,
    captured_request_id: Option<String>,
}

impl PartialEq for ProviderError {
    fn eq(&self, other: &Self) -> bool {
        self.kind == other.kind
            && self.message == other.message
            && self.retryable == other.retryable
            && self.retry_after_ms == other.retry_after_ms
            && self.usage_limit == other.usage_limit
            && self.opened_within_ms == other.opened_within_ms
            && self.budget_ms == other.budget_ms
            && self.presentation == other.presentation
            && self.timeout_reason == other.timeout_reason
            && self.idle_timeout == other.idle_timeout
    }
}

impl Eq for ProviderError {}

impl ProviderError {
    pub fn new(kind: ProviderErrorKind, message: impl Into<String>) -> Self {
        Self::new_with_presentation(kind, message, provider_error_presentation(kind))
    }

    /// The only message form core may persist in `RunFailed` (and the form
    /// every shareable projection of a provider error uses). Haider-authored
    /// adapter messages (fixed HTTP/stream templates, local timeout
    /// telemetry) are published as written. A message marked untrusted
    /// ([`Self::with_untrusted_message`]) is published only when it matches a
    /// known provider template; otherwise the provider-class default
    /// explanation replaces it and [`Self::local_message_detail`] keeps the
    /// raw text for owner-local surfaces.
    #[must_use]
    pub fn public_message(&self) -> String {
        if !self.message_untrusted || self.timeout_reason.is_some() {
            return self.to_string();
        }
        format!(
            "{:?}: {}",
            self.kind,
            public_provider_message(self.kind, &self.message)
        )
    }

    /// Marks `message` as carrying provider- or child-controlled text. An
    /// untrusted message that matches no template is recorded once, here, as
    /// the owner-local raw detail; clearing `provider_raw_detail` (lockdown)
    /// therefore removes it for good — nothing re-derives it later.
    #[must_use]
    pub fn with_untrusted_message(mut self) -> Self {
        self.message_untrusted = true;
        if self.provider_raw_detail.is_none()
            && self.timeout_reason.is_none()
            && crate::error_templates::render_known_provider_message(&self.message).is_none()
        {
            self.provider_raw_detail = Some(crate::error_detail::local_raw_detail(&self.message));
        }
        self
    }

    /// The provider's own error prose, kept in process memory only (never
    /// serialized, never published) for local decisions such as parsing a
    /// stated output-token maximum.
    #[must_use]
    pub(crate) fn provider_prose(&self) -> Option<&str> {
        self.prose_state.as_ref().map(|state| state.prose.as_str())
    }

    /// Owner-local raw text for this error (unknown provider prose, or an
    /// untrusted message that matched no template; credential-redacted).
    /// `None` once a lockdown gate cleared it.
    #[must_use]
    pub fn local_message_detail(&self) -> Option<String> {
        self.provider_raw_detail.clone()
    }

    #[must_use]
    pub fn usage_limit_message_reset_ms(&self, now_ms: u64) -> Option<u64> {
        match self.message_reset_at_ms {
            MessageResetFallback::Known(at) => Some(at.max(now_ms)),
            MessageResetFallback::Unknown => None,
            MessageResetFallback::Uninterpreted => self
                .provider_prose()
                .or(self.provider_raw_detail.as_deref())
                .and_then(|message| crate::limit_signal::message_reset_ms(message, now_ms)),
        }
    }

    pub(crate) fn with_message_reset_at_ms(mut self, reset: Option<u64>) -> Self {
        self.message_reset_at_ms =
            reset.map_or(MessageResetFallback::Unknown, MessageResetFallback::Known);
        self
    }

    /// A copy safe for serialization into journal extensions and other
    /// shareable projections: the message is [`Self::public_message`]'s text
    /// and no owner-local field survives.
    #[must_use]
    pub fn shareable(&self) -> Self {
        let mut shareable = self.clone();
        if self.message_untrusted && self.timeout_reason.is_none() {
            shareable.message = public_provider_message(self.kind, &self.message);
        }
        shareable.message_untrusted = false;
        shareable.provider_raw_detail = None;
        shareable.message_reset_at_ms = MessageResetFallback::Unknown;
        shareable.presentation.strip_local_only();
        shareable.idle_timeout = self
            .idle_timeout
            .as_ref()
            .map(ProviderIdleTimeout::shareable);
        shareable
    }

    fn new_with_presentation(
        kind: ProviderErrorKind,
        message: impl Into<String>,
        presentation: ErrorPresentation,
    ) -> Self {
        Self {
            kind,
            message: message.into(),
            retryable: kind.default_retryable(),
            retry_after_ms: None,
            usage_limit: None,
            opened_within_ms: None,
            budget_ms: None,
            presentation,
            timeout_reason: None,
            idle_timeout: None,
            provider_raw_detail: None,
            message_untrusted: false,
            prose_state: None,
            message_reset_at_ms: MessageResetFallback::Uninterpreted,
        }
    }

    #[must_use]
    pub fn with_retry_after_ms(mut self, retry_after_ms: Option<u64>) -> Self {
        self.retry_after_ms = retry_after_ms;
        self.presentation = self
            .presentation
            .with_retry_after(retry_after_ms, unix_time_ms());
        self
    }

    #[must_use]
    pub fn with_usage_limit(mut self, limit: Option<UsageLimitInfo>) -> Self {
        if let Some(limit) = limit {
            self.presentation.reset_at_ms = limit.resets_at_ms;
            if !self
                .presentation
                .allowed_actions
                .contains(&haider_protocol::error::ErrorAction::Wait)
            {
                self.presentation
                    .allowed_actions
                    .push(haider_protocol::error::ErrorAction::Wait);
            }
            self.usage_limit = Some(limit);
        }
        self
    }

    #[must_use]
    pub fn with_http_metadata(mut self, status: u16, request_id: Option<&str>) -> Self {
        let captured = request_id.map(str::to_owned);
        let request_id = request_id.and_then(crate::error_detail::safe_request_id);
        self.presentation = self
            .presentation
            .with_http_status(status)
            .with_request_id(request_id);
        if let Some(state) = self.prose_state.as_mut() {
            state.captured_request_id = captured;
            self.redecide_prose();
        }
        self
    }

    /// Re-decides a template rendering with what Haider sent for the failed
    /// request: `{model}` and `{tool_call_id}` slots publish only values
    /// equal to the requested model or a tool-call id in the request.
    /// Without this call such templates stay withheld (fail closed).
    pub fn corroborate_slots(&mut self, evidence: &ProviderSlotEvidence) {
        if let Some(state) = self.prose_state.as_mut() {
            state.evidence = evidence.clone();
            self.redecide_prose();
        }
    }

    fn redecide_prose(&mut self) {
        use crate::error_detail::ProviderProse;
        let Some(state) = self.prose_state.as_ref() else {
            return;
        };
        let evidence = crate::error_templates::SlotEvidence {
            requested_model: state.evidence.requested_model.as_deref(),
            tool_call_ids: &state.evidence.tool_call_ids,
            captured_request_id: state.captured_request_id.as_deref(),
        };
        let Some(prose) =
            crate::error_detail::classify_provider_prose_with(&state.prose, &evidence)
        else {
            return;
        };
        let withheld = format!(
            "{} · {}",
            state.default_detail,
            haider_protocol::error::PROVIDER_DETAIL_WITHHELD
        );
        let raw_from_prose = state.raw_from_prose;
        let (detail, local_raw) = match prose {
            ProviderProse::Known(rendered) => (rendered, None),
            ProviderProse::Unknown { local_raw } => (withheld, Some(local_raw)),
            ProviderProse::Withheld => (withheld, None),
        };
        if raw_from_prose {
            self.provider_raw_detail = local_raw;
        }
        self.replace_detail(&detail);
    }

    /// Owner-local raw text that is not the published prose itself (for
    /// example an ACP stderr tail next to a known RPC message); later
    /// corroboration never discards it.
    pub(crate) fn with_local_raw_detail(mut self, raw: String) -> Self {
        self.provider_raw_detail = Some(raw);
        if let Some(state) = self.prose_state.as_mut() {
            state.raw_from_prose = false;
        }
        self
    }

    fn replace_detail(&mut self, detail: &str) {
        let mut presentation = ErrorPresentation::new(
            self.presentation.subcode.as_str(),
            &self.presentation.title,
            detail,
            self.presentation.scope,
            self.presentation.allowed_actions.clone(),
        );
        presentation.provider_http_status = self.presentation.provider_http_status;
        presentation
            .provider_request_id
            .clone_from(&self.presentation.provider_request_id);
        presentation
            .provider_error_type
            .clone_from(&self.presentation.provider_error_type);
        presentation.retry_after_ms = self.presentation.retry_after_ms;
        presentation.reset_at_ms = self.presentation.reset_at_ms;
        presentation.opened_within_ms = self.presentation.opened_within_ms;
        presentation.budget_ms = self.presentation.budget_ms;
        self.presentation = presentation;
    }

    #[must_use]
    pub(crate) fn with_provider_error_type(mut self, error_type: Option<&str>) -> Self {
        let error_type = error_type.and_then(crate::error_detail::safe_error_type);
        self.presentation = self.presentation.with_provider_error_type(error_type);
        self
    }

    /// Attaches provider-timeout telemetry without changing the recovery
    /// policy, and mirrors it into the durable operator presentation.
    #[must_use]
    pub fn with_timeout_budget(mut self, opened_within_ms: u64, budget_ms: u64) -> Self {
        self.opened_within_ms = Some(opened_within_ms);
        self.budget_ms = Some(budget_ms);
        self.presentation = self
            .presentation
            .with_timeout_budget(opened_within_ms, budget_ms);
        self
    }

    #[must_use]
    pub fn with_timeout_reason(mut self, reason: ProviderTimeoutReason) -> Self {
        self.timeout_reason = Some(reason);
        self
    }

    #[must_use]
    pub fn with_presentation(mut self, presentation: ErrorPresentation) -> Self {
        self.presentation = presentation;
        self
    }

    /// Replaces only the operator-facing explanation while retaining the
    /// typed recovery contract and provider metadata. This is the single
    /// provider-prose boundary: adapters (including ACP stderr tails) pass
    /// raw, untrusted prose here. Prose matching a known template renders
    /// from it; anything else keeps the provider-class default explanation
    /// plus the fixed withheld notice, and its credential-redacted raw text
    /// is kept only in the owner-local `provider_raw_detail`. Blank prose
    /// leaves the existing presentation untouched.
    #[must_use]
    pub(crate) fn with_provider_detail(mut self, detail: &str) -> Self {
        let prose = detail.trim();
        if prose.is_empty() {
            return self;
        }
        self.prose_state = Some(Box::new(ProseState {
            prose: prose.to_owned(),
            default_detail: self.presentation.detail.clone(),
            raw_from_prose: true,
            evidence: ProviderSlotEvidence::default(),
            captured_request_id: None,
        }));
        self.redecide_prose();
        self
    }
}

impl ProviderErrorKind {
    const fn default_retryable(self) -> bool {
        matches!(
            self,
            Self::RateLimited
                | Self::Overloaded
                | Self::NetworkUnavailable
                | Self::Transport
                | Self::StreamInterrupted
        )
    }
}

/// Exhaustive E2 mapping. Adding a provider kind must choose a stable
/// subcode and at least one server-enumerated recovery action (or `none`).
fn provider_error_presentation(kind: ProviderErrorKind) -> ErrorPresentation {
    match kind {
        ProviderErrorKind::Authentication => ErrorPresentation::new(
            "authentication-failed",
            "Sign-in required",
            "The provider rejected the active credential.",
            ErrorScope::Account,
            [
                ErrorAction::Relogin,
                ErrorAction::EditKey,
                ErrorAction::SwitchAccount,
            ],
        ),
        ProviderErrorKind::PermissionDenied => ErrorPresentation::new(
            "permission-denied",
            "Provider access denied",
            "The active account is not allowed to make this request.",
            ErrorScope::Account,
            [ErrorAction::SwitchAccount, ErrorAction::ContactAdmin],
        ),
        ProviderErrorKind::RateLimited => ErrorPresentation::new(
            "rate-limited",
            "Rate limit reached",
            "The provider asked Haider to wait before trying again.",
            ErrorScope::Account,
            [
                ErrorAction::Wait,
                ErrorAction::Retry,
                ErrorAction::SwitchAccount,
            ],
        ),
        ProviderErrorKind::Overloaded => ErrorPresentation::new(
            "provider-overloaded",
            "Provider is overloaded",
            "The provider is temporarily unable to serve this request.",
            ErrorScope::Turn,
            [ErrorAction::Retry],
        ),
        ProviderErrorKind::ContextExceeded => ErrorPresentation::new(
            "context-exceeded",
            "Context window exceeded",
            "The request does not fit the active model context window.",
            ErrorScope::Session,
            [ErrorAction::ChooseModel, ErrorAction::Retry],
        ),
        ProviderErrorKind::InvalidRequest => ErrorPresentation::new(
            "invalid-provider-request",
            "Provider rejected the request",
            "The provider could not accept this request shape.",
            ErrorScope::Turn,
            [ErrorAction::None],
        ),
        ProviderErrorKind::NetworkUnavailable => ErrorPresentation::new(
            "network-unavailable",
            "Network unavailable",
            "This device currently has no usable network route.",
            ErrorScope::Turn,
            [ErrorAction::Wait, ErrorAction::Retry],
        ),
        ProviderErrorKind::Transport => ErrorPresentation::new(
            "provider-transport",
            "Provider connection failed",
            "Haider could not complete the provider network request.",
            ErrorScope::Turn,
            [ErrorAction::Retry],
        ),
        ProviderErrorKind::MalformedFrame => ErrorPresentation::new(
            "malformed-provider-response",
            "Provider response was malformed",
            "The provider returned a response Haider could not safely decode.",
            ErrorScope::Turn,
            [ErrorAction::RetryFresh],
        ),
        ProviderErrorKind::InvalidUtf8 => ErrorPresentation::new(
            "invalid-provider-utf8",
            "Provider response was not UTF-8",
            "The provider stream contained invalid text bytes.",
            ErrorScope::Turn,
            [ErrorAction::RetryFresh],
        ),
        ProviderErrorKind::Internal => ErrorPresentation::new(
            "provider-internal",
            "Provider integration failed",
            "Haider encountered an internal provider integration error.",
            ErrorScope::Turn,
            [ErrorAction::Retry],
        ),
        ProviderErrorKind::QuotaExhausted => ErrorPresentation::new(
            "quota-exhausted",
            "Credits or quota exhausted",
            "Billing, credits, or account quota must change before this account can continue.",
            ErrorScope::Account,
            [ErrorAction::TopUp, ErrorAction::SwitchAccount],
        ),
        ProviderErrorKind::StreamInterrupted => ErrorPresentation::new(
            "stream-interrupted",
            "Response stream interrupted",
            "The provider connection ended before the response completed.",
            ErrorScope::Turn,
            [ErrorAction::ContinuePartial, ErrorAction::RetryFresh],
        ),
        ProviderErrorKind::ConnectionConfiguration => ErrorPresentation::new(
            "connection-configuration",
            "Provider connection is misconfigured",
            "Check the provider endpoint, proxy, and certificate trust settings.",
            ErrorScope::Session,
            [ErrorAction::None],
        ),
    }
}

fn account_deleted_presentation() -> ErrorPresentation {
    ErrorPresentation::new(
        "account-deleted",
        "Provider account unavailable",
        "The provider no longer recognizes this account.",
        ErrorScope::Account,
        [ErrorAction::SwitchAccount],
    )
}

fn account_revoked_presentation() -> ErrorPresentation {
    ErrorPresentation::new(
        "account-revoked",
        "Provider account access revoked",
        "This provider account can no longer be used.",
        ErrorScope::Account,
        [ErrorAction::SwitchAccount, ErrorAction::ContactAdmin],
    )
}

fn unix_time_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| {
            u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
        })
}

fn parse_retry_after_ms(value: Option<&str>) -> Option<u64> {
    let value = value?.trim();
    if let Ok(seconds) = value.parse::<u64>() {
        return seconds.checked_mul(1_000);
    }
    let retry_at = httpdate::parse_http_date(value).ok()?;
    let duration = retry_at
        .duration_since(SystemTime::now())
        .unwrap_or_default();
    u64::try_from(duration.as_millis()).ok()
}

async fn read_http_error_body_bounded(
    mut response: reqwest::Response,
    provider: &'static str,
) -> Result<Vec<u8>, ProviderError> {
    let capacity = response
        .content_length()
        .and_then(|length| usize::try_from(length).ok())
        .unwrap_or_default()
        .min(HTTP_ERROR_BODY_LIMIT);
    let mut body = Vec::with_capacity(capacity);
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| reqwest_transport_error(provider, error))?
    {
        let remaining = HTTP_ERROR_BODY_LIMIT.saturating_sub(body.len());
        if remaining == 0 {
            break;
        }
        if chunk.len() > remaining {
            body.extend_from_slice(&chunk[..remaining]);
            break;
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// Classifies one reqwest connection failure without exposing a credential-
/// bearing URL. Builder failures and certificate/proxy trust failures require
/// configuration changes; DNS/connect/reset and transient TLS errors become
/// retryable network failures. Local timeout decisions remain transport
/// failures so silence/stalls cannot masquerade as route loss.
pub(crate) fn reqwest_transport_error(provider: &str, error: reqwest::Error) -> ProviderError {
    reqwest_transport_error_with_route_gating(provider, error, RouteGating::Disabled)
}

pub(crate) fn reqwest_transport_error_with_route_gating(
    provider: &str,
    error: reqwest::Error,
    route_gating: RouteGating,
) -> ProviderError {
    let mut diagnostic = error.to_string();
    let mut permanent_tls = false;
    let mut network_io = false;
    let mut source = error.source();
    while let Some(cause) = source {
        permanent_tls |= cause.downcast_ref::<rustls::Error>().is_some_and(|error| {
            matches!(
                error,
                rustls::Error::InvalidCertificate(_)
                    | rustls::Error::NoCertificatesPresented
                    | rustls::Error::UnsupportedNameType
            )
        });
        network_io |= cause.downcast_ref::<std::io::Error>().is_some_and(|error| {
            matches!(
                error.kind(),
                std::io::ErrorKind::ConnectionRefused
                    | std::io::ErrorKind::ConnectionReset
                    | std::io::ErrorKind::ConnectionAborted
                    | std::io::ErrorKind::NotConnected
                    | std::io::ErrorKind::BrokenPipe
                    | std::io::ErrorKind::AddrNotAvailable
                    | std::io::ErrorKind::HostUnreachable
                    | std::io::ErrorKind::NetworkUnreachable
                    | std::io::ErrorKind::NetworkDown
            )
        });
        diagnostic.push_str(": ");
        diagnostic.push_str(&cause.to_string());
        source = cause.source();
    }
    let lower = diagnostic.to_ascii_lowercase();
    let permanent = error.is_builder()
        || permanent_tls
        || [
            "invalid url",
            "builder error",
            "invalid peer certificate",
            "unknown issuer",
            "certificate verify failed",
            "certificate has expired",
            "not valid for name",
            "hostname mismatch",
            "invalid proxy",
            "proxy configuration",
        ]
        .iter()
        .any(|needle| lower.contains(needle));
    if permanent {
        ProviderError::new(
            ProviderErrorKind::ConnectionConfiguration,
            format!(
                "{provider} connection configuration failed; check the endpoint, proxy, and certificate trust settings"
            ),
        )
    } else if !error.is_timeout()
        && route_gating.enabled()
        && haider_platform::route_status() == haider_platform::RouteStatus::Unavailable
        && (error.is_connect() || network_io)
    {
        ProviderError::new(
            ProviderErrorKind::NetworkUnavailable,
            format!("{provider} request stopped after a network connection failure"),
        )
    } else {
        ProviderError::new(
            ProviderErrorKind::Transport,
            format!("{provider} HTTP transport failed"),
        )
    }
}

impl fmt::Display for ProviderError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{:?}: {}", self.kind, self.message)
    }
}

impl std::error::Error for ProviderError {}

/// Publishes a `ProviderError.message` candidate that carries provider- or
/// child-controlled text: its known-template rendering, or else the
/// provider-class default explanation, so raw text never survives.
pub(crate) fn public_provider_message(kind: ProviderErrorKind, raw: &str) -> String {
    crate::error_templates::render_known_provider_message(raw)
        .unwrap_or_else(|| provider_default_detail(kind))
}

/// The provider-class default explanation shown when prose is withheld.
pub(crate) fn provider_default_detail(kind: ProviderErrorKind) -> String {
    provider_error_presentation(kind).detail
}

fn duration_ms(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

pub(crate) fn provider_timeout_presentation() -> ErrorPresentation {
    ErrorPresentation::new(
        "provider-timeout",
        "Provider request timed out",
        "Haider stopped waiting for the provider before the run deadline.",
        ErrorScope::Turn,
        [ErrorAction::Retry],
    )
}

pub fn deadline_exhausted_error(budget: Duration, elapsed: Duration) -> ProviderError {
    let budget_ms = duration_ms(budget);
    let opened_within_ms = duration_ms(elapsed.min(budget));
    let mut error = ProviderError::new(
        ProviderErrorKind::Transport,
        format!(
            "provider request could not open before the run deadline; reason=deadline_exhausted opened_within_ms={opened_within_ms} budget_ms={budget_ms}"
        ),
    )
    .with_presentation(ErrorPresentation::new(
        "provider-timeout",
        "Provider request timed out",
        "The run deadline is exhausted (reason=deadline_exhausted); this request cannot be retried in time.",
        ErrorScope::Turn,
        [ErrorAction::None],
    ))
    .with_timeout_budget(opened_within_ms, budget_ms)
    .with_timeout_reason(ProviderTimeoutReason::DeadlineExhausted);
    error.retryable = false;
    error
}

/// Runs one provider-open future under the request's absolute deadline while
/// making the same deadline visible to adapter-local connect/open phases.
/// Dropping the timed-out future cancels injected/fake providers too, so an
/// adapter that never opens cannot outlive the terminal run.
#[doc(hidden)]
pub async fn before_provider_request_deadline<T>(
    deadline: Option<Instant>,
    opening: impl std::future::Future<Output = Result<T, ProviderError>>,
) -> Result<T, ProviderError> {
    PROVIDER_REQUEST_DEADLINE
        .scope(deadline, async move {
            let remaining =
                deadline.map(|deadline| deadline.saturating_duration_since(Instant::now()));
            let budget =
                effective_request_budget(Duration::MAX, remaining, PROVIDER_DEADLINE_SAFETY_MARGIN)
                    .map_err(|_| deadline_exhausted_error(Duration::ZERO, Duration::ZERO))?;
            if deadline.is_none() {
                return opening.await;
            }
            let started = Instant::now();
            match tokio::time::timeout(budget, opening).await {
                Ok(result) => result,
                Err(_) => Err(deadline_exhausted_error(budget, started.elapsed())),
            }
        })
        .await
}

pub type ProviderStreamItem = Result<StreamEvent, ProviderError>;

/// Receiver plus ownership of the adapter/script producer task.
///
/// Dropping a turn stream aborts its producer immediately, so cancellation
/// cannot leave an HTTP decoder or fake script detached until an idle timeout.
#[derive(Debug)]
pub struct ProviderStream {
    receiver: mpsc::Receiver<ProviderStreamItem>,
    producer: Option<tokio::task::JoinHandle<()>>,
}

impl ProviderStream {
    pub fn owned(
        receiver: mpsc::Receiver<ProviderStreamItem>,
        producer: tokio::task::JoinHandle<()>,
    ) -> Self {
        Self {
            receiver,
            producer: Some(producer),
        }
    }

    pub async fn recv(&mut self) -> Option<ProviderStreamItem> {
        self.receiver.recv().await
    }

    /// Stop production and return only the already-buffered cancellation tail.
    /// The snapshot bounds the work by the existing queue length; no network
    /// wait or new deadline is introduced while the caller journals a discard.
    pub fn take_ready_on_cancel(&mut self) -> Vec<ProviderStreamItem> {
        if let Some(producer) = self.producer.take() {
            producer.abort();
        }
        self.receiver.close();
        let buffered = self.receiver.len();
        (0..buffered)
            .filter_map(|_| self.receiver.try_recv().ok())
            .collect()
    }
}

impl From<mpsc::Receiver<ProviderStreamItem>> for ProviderStream {
    fn from(receiver: mpsc::Receiver<ProviderStreamItem>) -> Self {
        Self {
            receiver,
            producer: None,
        }
    }
}

impl Drop for ProviderStream {
    fn drop(&mut self) {
        if let Some(producer) = &self.producer {
            producer.abort();
        }
    }
}

/// Asynchronous provider adapter contract.
#[async_trait]
pub trait Provider: Send + Sync {
    /// Whole logical request idle budget, including transport retries/backoff.
    /// Adapters without a configured idle policy retain their existing behavior.
    fn idle_timeout(&self) -> Option<Duration> {
        None
    }

    /// Native adapters report received bytes before decoding and buffering.
    /// Injected providers otherwise use received stream frames as progress.
    fn reports_raw_progress(&self) -> bool {
        false
    }

    /// Whether a confirmed missing OS default route is authoritative for this
    /// adapter's current endpoint. Custom/local providers override this to
    /// false because they may remain healthy on loopback, LAN, or host-file
    /// routes. This controls attribution only; it never changes the absolute
    /// caller deadline.
    fn trusts_default_route_absence(&self) -> bool {
        false
    }

    /// Reads the platform-owned route seam. Injected providers may override
    /// this only to make route transitions deterministic in tests; production
    /// adapters use the single conservative OS signal.
    fn route_status(&self) -> haider_platform::RouteStatus {
        haider_platform::route_status()
    }

    /// Describes how this adapter authenticates its outbound request.
    fn credential_surface(&self) -> ProviderCredentialSurface {
        ProviderCredentialSurface::Opaque
    }

    /// Returns non-secret dimensions of the exact adapter configuration used
    /// for usage attribution. The default keeps injected and older adapters
    /// honest by reporting these dimensions as unknown.
    fn usage_lane_dimensions(&self) -> haider_protocol::provider::UsageLaneDimensions {
        haider_protocol::provider::UsageLaneDimensions::default()
    }

    /// Whether this exact adapter schema accepts the opt-in top-level
    /// correlation `metadata` mirror. Headers remain enabled independently.
    fn request_metadata_body_support(&self) -> RequestMetadataBodySupport {
        RequestMetadataBodySupport::Unsupported
    }

    /// Returns non-secret hashes of the exact adapter-rendered stable
    /// components. `None` retains the normalized CM1 hashes for injected or
    /// unknown providers.
    fn rendered_cache_prefix_digests(&self, _request: &TurnRequest) -> Option<PrefixDigests> {
        None
    }

    fn prepare_turn(&self, request: &TurnRequest) -> Option<PreparedTurn> {
        self.rendered_cache_prefix_digests(request)
            .map(|prefix_digests| PreparedTurn {
                prefix_digests,
                previous_immutable_history_digest: None,
                cache_control: haider_protocol::provider::CacheControlObservationV1::Unavailable,
                provider_view: None,
                provider_view_storage_blobs: Vec::new(),
                wire: None,
                turn_trace: None,
            })
    }

    /// Ownership-aware preparation used by the turn engine. Compatibility
    /// providers retain the immutable hook; native adapters may move large
    /// resolved attachment strings into their prepared DOM.
    fn prepare_turn_owned(&self, request: &mut TurnRequest) -> Option<PreparedTurn> {
        self.prepare_turn(request)
    }

    /// Prepares one request while borrowing an immutable tool-definition
    /// pack. Built-in adapters override this hook and render directly from the
    /// borrowed slice; injected providers retain compatibility through one
    /// owned materialization at their boundary.
    fn prepare_turn_with_tools(
        &self,
        request: &TurnRequest,
        tools: &[ToolDefinition],
    ) -> Option<PreparedTurn> {
        if request.tools.as_slice() == tools {
            return self.prepare_turn(request);
        }
        let mut owned = request.clone();
        owned.tools = tools.to_vec();
        self.prepare_turn(&owned)
    }

    /// Ownership-aware counterpart to [`Self::prepare_turn_with_tools`].
    fn prepare_turn_with_tools_owned(
        &self,
        request: &mut TurnRequest,
        tools: &[ToolDefinition],
    ) -> Option<PreparedTurn> {
        self.prepare_turn_with_tools(request, tools)
    }

    /// Optionally establishes the provider origin's pooled TLS/ALPN
    /// connection. Disabled unless `HAIDER_PROVIDER_PREWARM=1`; failures are
    /// deliberately advisory and cannot change turn admission or request
    /// bytes.
    ///
    /// The claim is process-wide per endpoint so the caller can durably
    /// allocate and record a `warmup` physical-request identity only when an
    /// HTTP request will actually be attempted.
    fn claim_prewarm(&self) -> bool {
        false
    }

    async fn prewarm(&self) {}

    async fn capabilities(&self) -> CapabilityDoc;
    async fn stream_turn(&self, request: TurnRequest) -> Result<ProviderStream, ProviderError>;

    async fn stream_prepared_turn(
        &self,
        request: TurnRequest,
        prepared: Option<PreparedTurn>,
    ) -> Result<ProviderStream, ProviderError> {
        scope_prepared_wire(prepared, self.stream_turn(request)).await
    }

    /// Opens a request while the caller retains its canonical message tree.
    /// Built-in adapters override this borrow path; injected providers keep
    /// the compatibility default and receive one owned clone.
    async fn stream_prepared_turn_ref(
        &self,
        request: &TurnRequest,
        prepared: Option<PreparedTurn>,
    ) -> Result<ProviderStream, ProviderError> {
        self.stream_prepared_turn(request.clone(), prepared).await
    }
}

pub(crate) fn claim_optional_http_prewarm(endpoint: &str) -> bool {
    static PREWARMED_ENDPOINTS: OnceLock<Mutex<std::collections::HashSet<String>>> =
        OnceLock::new();
    if std::env::var_os("HAIDER_PROVIDER_PREWARM").as_deref() != Some(std::ffi::OsStr::new("1")) {
        return false;
    }
    PREWARMED_ENDPOINTS
        .get_or_init(|| Mutex::new(std::collections::HashSet::new()))
        .lock()
        .is_ok_and(|mut endpoints| endpoints.insert(endpoint.to_owned()))
}

pub(crate) async fn optional_http_prewarm(client: &reqwest::Client, endpoint: &str) {
    let Ok(request) = apply_provider_request_headers(client.head(endpoint)) else {
        return;
    };
    let _ = tokio::time::timeout(Duration::from_secs(3), request.send()).await;
}

#[cfg(test)]
pub(crate) struct FakeProxyLedgerRow {
    pub(crate) headers: HashMap<String, String>,
    pub(crate) body: Vec<u8>,
}

/// Sends an adapter-built request through a real loopback HTTP listener and
/// returns the proxy's wire ledger row. Only the destination URL is replaced;
/// the adapter-authored method, headers, and body are sent unchanged.
#[cfg(test)]
#[allow(clippy::expect_used)]
pub(crate) async fn capture_in_fake_proxy_ledger(
    mut request: reqwest::Request,
) -> FakeProxyLedgerRow {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("bind fake provider proxy");
    let address = listener.local_addr().expect("fake provider proxy address");
    let path = request.url().path().to_owned();
    let query = request
        .url()
        .query()
        .map_or_else(String::new, |query| format!("?{query}"));
    *request.url_mut() = format!("http://{address}{path}{query}")
        .parse()
        .expect("loopback proxy URL");
    let ledger = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept provider request");
        let mut bytes = Vec::with_capacity(8192);
        let mut chunk = [0_u8; 4096];
        let (header_end, content_length) = loop {
            let read = socket
                .read(&mut chunk)
                .await
                .expect("read provider request");
            assert_ne!(read, 0, "provider request ended before headers");
            bytes.extend_from_slice(&chunk[..read]);
            if let Some(header_end) = bytes.windows(4).position(|window| window == b"\r\n\r\n") {
                let header_end = header_end + 4;
                let header_text = String::from_utf8_lossy(&bytes[..header_end]);
                let content_length = header_text
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse::<usize>().ok())
                            .flatten()
                    })
                    .unwrap_or(0);
                break (header_end, content_length);
            }
        };
        while bytes.len() < header_end.saturating_add(content_length) {
            let read = socket.read(&mut chunk).await.expect("read provider body");
            assert_ne!(read, 0, "provider request body ended early");
            bytes.extend_from_slice(&chunk[..read]);
        }
        socket
            .write_all(b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .await
            .expect("reply to provider request");
        let header_text = String::from_utf8_lossy(&bytes[..header_end]);
        let headers = header_text
            .lines()
            .skip(1)
            .filter_map(|line| {
                let (name, value) = line.split_once(':')?;
                Some((name.to_ascii_lowercase(), value.trim().to_owned()))
            })
            .collect();
        FakeProxyLedgerRow {
            headers,
            body: bytes[header_end..header_end + content_length].to_vec(),
        }
    });
    haider_platform::native_http_client_builder()
        .build()
        .expect("fake proxy client")
        .execute(request)
        .await
        .expect("send request through fake proxy");
    ledger.await.expect("fake proxy ledger task")
}

/// One deterministic operation in a [`FakeProvider`] fixture.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "step", rename_all = "snake_case")]
pub enum FakeStep {
    /// Emits the local transport-control transition used to prove that a link
    /// loss becomes a Waiting fact without becoming provider content.
    EmitNetworkUnavailable,
    /// Emits the matching local route-restored transition.
    EmitNetworkRestored,
    /// Asserts that this request contains the named result from a preceding
    /// request. A `Finish` ends one request segment; the following steps are
    /// consumed only by the next `stream_turn` call.
    ExpectToolResult {
        call_id: String,
    },
    /// Fails the request with a provider error whose message carries
    /// provider-controlled text (as adapters' malformed-frame errors do).
    ErrorUntrustedMessage {
        kind: ProviderErrorKind,
        message: String,
    },
    /// Fails the request with the error the real adapter classifies from a
    /// captured HTTP error body (`family`: `anthropic`, `openai` — also
    /// DeepSeek and other OpenAI-compatible APIs — or `gemini`).
    ReplayHttpError {
        family: String,
        status: u16,
        body: String,
    },
    EmitText {
        text: String,
    },
    EmitReasoning {
        text: String,
    },
    /// Emits provider-native continuation state for turn-engine replay tests.
    EmitProviderOpaque {
        provider: String,
        data: serde_json::Value,
    },
    /// Emits a PROVIDER-executed tool call (W-B display channel).
    EmitServerToolUse {
        call_id: String,
        name: String,
        args: serde_json::Value,
        #[serde(default)]
        activity: Option<haider_protocol::activity::ActivityKind>,
    },
    /// Emits the display outcome of one provider-executed tool call.
    EmitServerToolResult {
        call_id: String,
        preview: String,
        is_error: bool,
    },
    /// Emits cited/grounded web sources (W-B display channel).
    EmitWebSources {
        sources: Vec<haider_protocol::provider::WebSource>,
    },
    EmitToolCall {
        call_id: String,
        name: String,
        args: serde_json::Value,
    },
    /// Opens a tool call without ending it, for terminal-path fixtures.
    EmitToolCallStart {
        call_id: String,
        name: String,
    },
    /// Streams a partial argument fragment for an open call (no end), for
    /// cancel/error-with-partial-args fixtures.
    EmitToolArgsDelta {
        call_id: String,
        fragment: String,
    },
    /// Ends a manually-opened tool call. This lets laws inject malformed raw
    /// argument fragments that the value-based `EmitToolCall` cannot express.
    EmitToolCallEnd {
        call_id: String,
    },
    /// Emits the canonical `request_input` tool call. The actor, rather than
    /// the fake provider, allocates and journals the protocol menu.
    EmitRequestInput {
        call_id: String,
        kind: FakeInputKind,
        title: String,
        #[serde(default)]
        body: Vec<String>,
        #[serde(default)]
        options: Vec<FakeInputOption>,
    },
    /// Splits the first multibyte scalar after its first byte, then incrementally
    /// decodes both raw chunks. Invalid partial strings never cross the trait.
    SplitUtf8 {
        text: String,
    },
    /// Injects a fixed invalid UTF-8 provider frame.
    MalformedFrame,
    Delay {
        ms: u64,
    },
    EmitUsage {
        usage: Usage,
    },
    Finish {
        reason: FinishReason,
    },
    /// Emits one typed provider error and ends this request segment.
    Error {
        kind: ProviderErrorKind,
        message: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        retry_after_ms: Option<u64>,
    },
    /// Emits an error with an exact typed presentation. This keeps
    /// capability-rejection tests at the provider boundary instead of
    /// teaching the generic fake to infer semantics from message text.
    ErrorPresented {
        kind: ProviderErrorKind,
        message: String,
        presentation: ErrorPresentation,
    },
    /// Produces no more data until the consumer drops the stream.
    Hang,
    /// Emits model refusal content on its distinct provider channel.
    EmitRefusal {
        text: String,
    },
    /// Closes a request stream without a terminal finish/error event.
    PrematureEof,
    /// Test seam for asserting kind-level retry gates independently from an
    /// adapter's default retryability classification.
    ErrorWithRetryability {
        kind: ProviderErrorKind,
        message: String,
        retryable: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        retry_after_ms: Option<u64>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FakeInputKind {
    Question,
    Choice,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FakeInputOption {
    pub key: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// Fixture-driven provider used by runtime and CLI tests.
#[derive(Debug, Clone)]
pub struct FakeProvider {
    script: Arc<Vec<FakeStep>>,
    next_step: Arc<Mutex<usize>>,
    requests: Arc<Mutex<Vec<TurnRequest>>>,
    record_requests: bool,
    vision: FeatureResolve,
    pdf_documents: FeatureResolve,
    route_status: Option<Arc<Mutex<haider_platform::RouteStatus>>>,
    request_count: Arc<AtomicUsize>,
    request_started: Arc<tokio::sync::Notify>,
    stream_barrier: Option<(usize, usize, FakeStreamBarrier)>,
}

/// An event-driven fixture pause before one stream step. Unlike a sleep, the
/// stream cannot pass this point until the test has performed its action.
#[derive(Debug, Clone)]
pub struct FakeStreamBarrier {
    entered: tokio::sync::watch::Sender<bool>,
    release: Arc<tokio::sync::Semaphore>,
}

impl FakeStreamBarrier {
    pub async fn wait_until_entered(&self) {
        let mut entered = self.entered.subscribe();
        while !*entered.borrow_and_update() {
            if entered.changed().await.is_err() {
                return;
            }
        }
    }

    pub fn release(&self) {
        self.release.add_permits(1);
    }
}

impl FakeProvider {
    pub fn new(script: Vec<FakeStep>) -> Self {
        Self {
            script: Arc::new(script),
            next_step: Arc::new(Mutex::new(0)),
            requests: Arc::new(Mutex::new(Vec::new())),
            record_requests: true,
            vision: FeatureResolve::Unsupported,
            pdf_documents: FeatureResolve::ExplicitlyEmulated,
            route_status: None,
            request_count: Arc::new(AtomicUsize::new(0)),
            request_started: Arc::new(tokio::sync::Notify::new()),
            stream_barrier: None,
        }
    }

    /// Additive fixture switch for tests that need a vision-capable provider.
    #[must_use]
    pub fn with_vision_native(mut self) -> Self {
        self.vision = FeatureResolve::Native;
        self
    }

    /// Additive fixture switch for native document request tests.
    #[must_use]
    pub fn with_pdf_documents_native(mut self) -> Self {
        self.pdf_documents = FeatureResolve::Native;
        self
    }

    /// Installs a shared deterministic view of the platform route seam.
    #[must_use]
    pub fn with_route_status(
        mut self,
        route_status: Arc<Mutex<haider_platform::RouteStatus>>,
    ) -> Self {
        self.route_status = Some(route_status);
        self
    }

    pub fn from_json(json: &str) -> Result<Self, serde_json::Error> {
        serde_json::from_str(json).map(Self::new)
    }

    /// Disables the fixture-inspection request ledger. Long-horizon process
    /// measurements use this mode because retaining every complete request
    /// (including its growing conversation prefix) is test-only behavior that
    /// production transports do not have.
    #[must_use]
    pub fn without_request_recording(mut self) -> Self {
        self.record_requests = false;
        self
    }

    /// Requests observed so far, in call order. Poison-tolerant so a panicked
    /// test thread cannot hide the requests it already recorded.
    pub fn requests(&self) -> Vec<TurnRequest> {
        match self.requests.lock() {
            Ok(requests) => requests.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        }
    }

    /// Waits for admission of a request without polling/cloning its ledger.
    pub async fn wait_for_requests(&self, count: usize) {
        loop {
            let changed = self.request_started.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if self.request_count.load(Ordering::Acquire) >= count {
                return;
            }
            changed.await;
        }
    }

    /// Request numbers are one-based; stream step indices are zero-based.
    pub fn with_stream_barrier(
        mut self,
        request: usize,
        before_step: usize,
    ) -> (Self, FakeStreamBarrier) {
        let barrier = FakeStreamBarrier {
            entered: tokio::sync::watch::channel(false).0,
            release: Arc::new(tokio::sync::Semaphore::new(0)),
        };
        self.stream_barrier = Some((request, before_step, barrier.clone()));
        (self, barrier)
    }

    fn record_request(&self, request: &TurnRequest) {
        if !self.record_requests {
            return;
        }
        match self.requests.lock() {
            Ok(mut requests) => requests.push(request.clone()),
            Err(poisoned) => poisoned.into_inner().push(request.clone()),
        }
    }
}

#[async_trait]
impl Provider for FakeProvider {
    fn route_status(&self) -> haider_platform::RouteStatus {
        self.route_status
            .as_ref()
            .map_or_else(haider_platform::route_status, |status| {
                *status
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
            })
    }

    async fn capabilities(&self) -> CapabilityDoc {
        CapabilityDoc {
            provider: "fake".into(),
            parallel_tools: FeatureResolve::Native,
            streaming_tool_args: FeatureResolve::Native,
            vision: self.vision,
            pdf_documents: self.pdf_documents,
            thinking_visible: FeatureResolve::Native,
            context_limit: 1_000_000,
        }
    }

    async fn stream_turn(&self, request: TurnRequest) -> Result<ProviderStream, ProviderError> {
        self.record_request(&request);
        let ordinal = self.request_count.fetch_add(1, Ordering::AcqRel) + 1;
        self.request_started.notify_waiters();
        let segment = self.next_segment();
        for step in segment.iter() {
            if let FakeStep::ExpectToolResult { call_id } = step
                && !request
                    .messages
                    .iter()
                    .any(|message| message.tool_result_for(call_id.as_str()).is_some())
            {
                return Err(ProviderError::new(
                    ProviderErrorKind::Internal,
                    format!("expected tool result `{call_id}` in this request"),
                ));
            }
        }
        let (sender, receiver) = mpsc::channel(32);
        let barrier = self
            .stream_barrier
            .as_ref()
            .filter(|(request, _, _)| *request == ordinal)
            .map(|(_, step, barrier)| (*step, barrier.clone()));
        let producer = tokio::spawn(play_script(segment, sender, barrier));
        Ok(ProviderStream::owned(receiver, producer))
    }
}

impl FakeProvider {
    fn next_segment(&self) -> Arc<Vec<FakeStep>> {
        let mut next = self
            .next_step
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let start = *next;
        let mut end = start;
        while end < self.script.len() {
            end += 1;
            if matches!(
                self.script[end - 1],
                FakeStep::Finish { .. }
                    | FakeStep::Error { .. }
                    | FakeStep::ErrorUntrustedMessage { .. }
                    | FakeStep::ReplayHttpError { .. }
                    | FakeStep::ErrorPresented { .. }
                    | FakeStep::Hang
                    | FakeStep::PrematureEof
                    | FakeStep::ErrorWithRetryability { .. }
                    | FakeStep::MalformedFrame
            ) {
                break;
            }
        }
        *next = end;
        Arc::new(self.script[start..end].to_vec())
    }
}

/// Plays one fixture script into `sender`. Stops early once the consumer
/// drops the stream; otherwise ends with `Finish`, a typed error, or (for a
/// script that ends mid-scalar) a trailing invalid-UTF-8 error.
async fn play_script(
    script: Arc<Vec<FakeStep>>,
    sender: mpsc::Sender<ProviderStreamItem>,
    barrier: Option<(usize, FakeStreamBarrier)>,
) {
    let mut utf8 = Utf8Assembler::default();
    for (index, step) in script.iter().cloned().enumerate() {
        if let Some((before_step, barrier)) = &barrier
            && index == *before_step
        {
            barrier.entered.send_replace(true);
            if let Ok(permit) = barrier.release.acquire().await {
                permit.forget();
            }
        }
        match step {
            FakeStep::ExpectToolResult { .. } => {}
            FakeStep::EmitNetworkUnavailable => {
                if !send_event(&sender, StreamEvent::NetworkUnavailable).await {
                    return;
                }
            }
            FakeStep::EmitNetworkRestored => {
                if !send_event(&sender, StreamEvent::NetworkRestored).await {
                    return;
                }
            }
            FakeStep::EmitText { text } => {
                if !emit_bytes(&sender, &mut utf8, text.as_bytes()).await {
                    return;
                }
            }
            FakeStep::EmitReasoning { text } => {
                if !send_event(&sender, StreamEvent::ReasoningDelta { text: text.into() }).await {
                    return;
                }
            }
            FakeStep::EmitRefusal { text } => {
                if !send_event(&sender, StreamEvent::RefusalDelta { text }).await {
                    return;
                }
            }
            FakeStep::EmitProviderOpaque { provider, data } => {
                if !send_event(
                    &sender,
                    StreamEvent::ProviderOpaque {
                        provider,
                        data: data.into(),
                    },
                )
                .await
                {
                    return;
                }
            }
            FakeStep::EmitServerToolUse {
                call_id,
                name,
                args,
                activity,
            } => {
                if !send_event(
                    &sender,
                    StreamEvent::ServerToolUse {
                        call_id,
                        name,
                        args,
                        activity,
                    },
                )
                .await
                {
                    return;
                }
            }
            FakeStep::EmitServerToolResult {
                call_id,
                preview,
                is_error,
            } => {
                if !send_event(
                    &sender,
                    StreamEvent::ServerToolResult {
                        call_id,
                        preview,
                        is_error,
                    },
                )
                .await
                {
                    return;
                }
            }
            FakeStep::EmitWebSources { sources } => {
                if !send_event(&sender, StreamEvent::WebSources { sources }).await {
                    return;
                }
            }
            FakeStep::EmitToolCall {
                call_id,
                name,
                args,
            } => {
                if !emit_tool_call(&sender, call_id, name, args).await {
                    return;
                }
            }
            FakeStep::EmitToolCallStart { call_id, name } => {
                if !send_event(&sender, StreamEvent::ToolCallStart { call_id, name }).await {
                    return;
                }
            }
            FakeStep::EmitToolArgsDelta { call_id, fragment } => {
                if !send_event(
                    &sender,
                    StreamEvent::ToolCallArgsDelta {
                        call_id,
                        args_fragment: fragment,
                    },
                )
                .await
                {
                    return;
                }
            }
            FakeStep::EmitToolCallEnd { call_id } => {
                if !send_event(&sender, StreamEvent::ToolCallEnd { call_id }).await {
                    return;
                }
            }
            FakeStep::EmitRequestInput {
                call_id,
                kind,
                title,
                body,
                options,
            } => {
                let args = serde_json::json!({
                    "kind": match kind {
                        FakeInputKind::Question => "question",
                        FakeInputKind::Choice => "choice",
                    },
                    "title": title,
                    "body": body,
                    "options": options,
                });
                if !emit_tool_call(&sender, call_id, "request_input".into(), args).await {
                    return;
                }
            }
            FakeStep::SplitUtf8 { text } => {
                let Some(split) = split_inside_multibyte(&text) else {
                    let _ = sender
                        .send(Err(ProviderError::new(
                            ProviderErrorKind::InvalidUtf8,
                            "split_utf8 requires at least one multibyte character",
                        )))
                        .await;
                    return;
                };
                let bytes = text.as_bytes();
                if !emit_bytes(&sender, &mut utf8, &bytes[..split]).await
                    || !emit_bytes(&sender, &mut utf8, &bytes[split..]).await
                {
                    return;
                }
            }
            FakeStep::MalformedFrame => {
                // The fixed bytes are invalid UTF-8, so the assembler always
                // turns this into a typed MalformedFrame stream error.
                let _ = emit_bytes(&sender, &mut utf8, &[0xf0, 0x28, 0x8c, 0x28]).await;
                return;
            }
            FakeStep::Delay { ms } => sleep(Duration::from_millis(ms)).await,
            FakeStep::EmitUsage { usage } => {
                if !send_event(&sender, StreamEvent::UsageUpdate(usage)).await {
                    return;
                }
            }
            FakeStep::Finish { reason } => {
                let _ = send_event(&sender, StreamEvent::Finish { reason }).await;
                return;
            }
            FakeStep::Error {
                kind,
                message,
                retry_after_ms,
            } => {
                let _ = sender
                    .send(Err(
                        ProviderError::new(kind, message).with_retry_after_ms(retry_after_ms)
                    ))
                    .await;
                return;
            }
            FakeStep::ReplayHttpError {
                family,
                status,
                body,
            } => {
                let error = match family.as_str() {
                    "anthropic" => replay_anthropic_http_error(status, None, body.as_bytes()),
                    "gemini" => replay_gemini_http_error(status, None, body.as_bytes()),
                    _ => replay_openai_http_error(status, None, body.as_bytes()),
                };
                // The pre-existing fake HTTP replay has no response headers.
                // In debug builds it can still exercise the exact typed body
                // decoder used by the live Codex adapter. Release builds have
                // no extra limit-wait test interpretation.
                #[cfg(debug_assertions)]
                let error = if family == "openai"
                    && error.kind == ProviderErrorKind::RateLimited
                    && let Ok(value) = serde_json::from_str::<serde_json::Value>(&body)
                {
                    error.with_usage_limit(crate::limit_signal::codex(
                        None,
                        &value,
                        crate::unix_time_ms(),
                    ))
                } else {
                    error
                };
                let _ = sender.send(Err(error)).await;
                return;
            }
            FakeStep::ErrorUntrustedMessage { kind, message } => {
                let _ = sender
                    .send(Err(
                        ProviderError::new(kind, message).with_untrusted_message()
                    ))
                    .await;
                return;
            }
            FakeStep::ErrorPresented {
                kind,
                message,
                presentation,
            } => {
                let _ = sender
                    .send(Err(
                        ProviderError::new(kind, message).with_presentation(presentation)
                    ))
                    .await;
                return;
            }
            FakeStep::ErrorWithRetryability {
                kind,
                message,
                retryable,
                retry_after_ms,
            } => {
                let mut error =
                    ProviderError::new(kind, message).with_retry_after_ms(retry_after_ms);
                error.retryable = retryable;
                let _ = sender.send(Err(error)).await;
                return;
            }
            FakeStep::Hang => {
                sender.closed().await;
                return;
            }
            FakeStep::PrematureEof => return,
        }
    }

    if utf8.has_pending() {
        let _ = sender
            .send(Err(ProviderError::new(
                ProviderErrorKind::InvalidUtf8,
                "provider stream ended inside a UTF-8 scalar",
            )))
            .await;
    }
}

/// Emits start → full-args delta → end for one scripted tool call.
/// Returns false once the stream should stop (consumer gone or error sent).
async fn emit_tool_call(
    sender: &mpsc::Sender<ProviderStreamItem>,
    call_id: String,
    name: String,
    args: serde_json::Value,
) -> bool {
    if !send_event(
        sender,
        StreamEvent::ToolCallStart {
            call_id: call_id.clone(),
            name,
        },
    )
    .await
    {
        return false;
    }
    let args_fragment = match serde_json::to_string(&args) {
        Ok(fragment) => fragment,
        Err(error) => {
            let _ = sender
                .send(Err(ProviderError::new(
                    ProviderErrorKind::Internal,
                    format!("fake tool arguments could not serialize: {error}"),
                )))
                .await;
            return false;
        }
    };
    send_event(
        sender,
        StreamEvent::ToolCallArgsDelta {
            call_id: call_id.clone(),
            args_fragment,
        },
    )
    .await
        && send_event(sender, StreamEvent::ToolCallEnd { call_id }).await
}

/// Returns false when the consumer has dropped the stream.
async fn send_event(sender: &mpsc::Sender<ProviderStreamItem>, event: StreamEvent) -> bool {
    sender.send(Ok(event)).await.is_ok()
}

/// Decodes raw bytes through the assembler and emits every complete scalar
/// run as a text delta. Returns false once the stream should stop (consumer
/// gone or decode error already sent).
async fn emit_bytes(
    sender: &mpsc::Sender<ProviderStreamItem>,
    utf8: &mut Utf8Assembler,
    bytes: &[u8],
) -> bool {
    match utf8.push(bytes) {
        Ok(parts) => {
            for text in parts {
                if !send_event(sender, StreamEvent::TextDelta { text: text.into() }).await {
                    return false;
                }
            }
            true
        }
        Err(error) => {
            let _ = sender.send(Err(error)).await;
            false
        }
    }
}

/// Byte index one past the start of the first multibyte character — i.e. a
/// split point guaranteed to fall inside that character's encoding.
fn split_inside_multibyte(text: &str) -> Option<usize> {
    text.char_indices()
        .find(|(_, character)| character.len_utf8() > 1)
        .map(|(index, _)| index + 1)
}

/// Incremental UTF-8 decoder: buffers a trailing partial scalar between
/// pushes so only complete, valid text ever leaves the fake provider.
#[derive(Debug, Default)]
pub(crate) struct Utf8Assembler {
    pending: Vec<u8>,
}

impl Utf8Assembler {
    /// Returns the complete text now decodable, buffering any trailing
    /// partial scalar; an invalid (not merely incomplete) sequence is an error.
    pub(crate) fn push(&mut self, bytes: &[u8]) -> Result<Vec<String>, ProviderError> {
        self.pending.extend_from_slice(bytes);
        let mut decoded = Vec::new();

        loop {
            match std::str::from_utf8(&self.pending) {
                Ok(text) => {
                    if !text.is_empty() {
                        decoded.push(text.to_owned());
                    }
                    self.pending.clear();
                    return Ok(decoded);
                }
                Err(error) if error.error_len().is_some() => {
                    self.pending.clear();
                    return Err(ProviderError::new(
                        ProviderErrorKind::MalformedFrame,
                        format!(
                            "provider frame contains invalid UTF-8 at byte {}",
                            error.valid_up_to()
                        ),
                    ));
                }
                Err(error) => {
                    let valid = error.valid_up_to();
                    if valid == 0 {
                        return Ok(decoded);
                    }
                    let prefix = String::from_utf8(self.pending.drain(..valid).collect()).map_err(
                        |conversion| {
                            ProviderError::new(
                                ProviderErrorKind::Internal,
                                format!("validated UTF-8 prefix failed conversion: {conversion}"),
                            )
                        },
                    )?;
                    decoded.push(prefix);
                }
            }
        }
    }

    pub(crate) fn has_pending(&self) -> bool {
        !self.pending.is_empty()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod e2_contract_tests {
    use super::*;

    #[test]
    fn turn_trace_transaction_ordinal_is_shared_by_batch_identity() {
        let trace =
            TurnTraceContext::new(SessionId::new("trace-session"), RunId::new("trace-run"), 7);
        assert_eq!(trace.txn_ordinal_for("event-a"), 1);
        assert_eq!(trace.txn_ordinal_for("event-a"), 1);
        assert_eq!(trace.txn_ordinal_for("event-b"), 2);
    }

    fn request_attempt(kind: ProviderRequestKind) -> ProviderRequestAttemptV1 {
        ProviderRequestAttemptV1 {
            session_id: SessionId::new("session-a"),
            run_id: RunId::new("run-b"),
            turn_ordinal: 3,
            request_ordinal: 4,
            request_kind: kind,
        }
    }

    #[test]
    fn provider_request_identity_has_locked_shape_and_rejects_ambiguous_coordinates() {
        let attempt = request_attempt(ProviderRequestKind::Primary);
        assert!(attempt.coordinates_valid());
        assert_eq!(attempt.turn_id(), "session-a/run-b/3/4");
        assert!(
            !ProviderRequestAttemptV1 {
                session_id: SessionId::new("session/a"),
                ..attempt.clone()
            }
            .coordinates_valid()
        );
        assert!(
            !ProviderRequestAttemptV1 {
                turn_ordinal: 0,
                ..attempt
            }
            .coordinates_valid()
        );
    }

    #[tokio::test]
    async fn body_metadata_mirror_is_explicit_and_keeps_default_body_unchanged() {
        let attempt = request_attempt(ProviderRequestKind::Side);
        let original = serde_json::json!({"model":"gpt-test","input":[]});
        let mut default_body = original.clone();
        scope_provider_request_with_explicit_mirror_for_test(attempt.clone(), false, async {
            mirror_provider_request_metadata(&mut default_body)
        })
        .await;
        assert_eq!(default_body, original);

        let mut opted_in = original;
        scope_provider_request_with_explicit_mirror_for_test(attempt, true, async {
            mirror_provider_request_metadata(&mut opted_in);
        })
        .await;
        assert_eq!(opted_in["metadata"]["haider_turn"], "session-a/run-b/3/4");
        assert_eq!(opted_in["metadata"]["haider_request_kind"], "side");
    }

    #[tokio::test]
    async fn explicit_prewarm_uses_a_warmup_wire_identity() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("bind prewarm ledger");
        let address = listener.local_addr().expect("prewarm ledger address");
        let ledger = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept prewarm request");
            let mut bytes = vec![0_u8; 4096];
            let read = socket.read(&mut bytes).await.expect("read prewarm request");
            socket
                .write_all(
                    b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .await
                .expect("reply to prewarm request");
            String::from_utf8(bytes[..read].to_vec()).expect("HTTP request is utf8")
        });
        let attempt = ProviderRequestAttemptV1 {
            session_id: SessionId::new("session-warm"),
            run_id: RunId::new("run-warm"),
            turn_ordinal: 5,
            request_ordinal: 1,
            request_kind: ProviderRequestKind::Warmup,
        };
        scope_provider_request(
            attempt,
            RequestMetadataBodySupport::Unsupported,
            optional_http_prewarm(
                &reqwest::Client::new(),
                &format!("http://{address}/v1/models"),
            ),
        )
        .await;
        let request = ledger
            .await
            .expect("prewarm ledger task")
            .to_ascii_lowercase();
        assert!(request.contains("x-haider-turn: session-warm/run-warm/5/1\r\n"));
        assert!(request.contains("x-haider-request-kind: warmup\r\n"));
    }

    #[tokio::test]
    async fn loopback_connection_refusal_without_negative_route_is_transport() {
        let listener = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .expect("reserve loopback port");
        let address = listener.local_addr().expect("listener address");
        drop(listener);
        let error = reqwest::Client::new()
            .get(format!("http://{address}/network-class"))
            .send()
            .await
            .expect_err("closed port refuses connection");
        let classified = reqwest_transport_error("fixture", error);
        assert_eq!(classified.kind, ProviderErrorKind::Transport);
        assert!(classified.retryable);
        assert!(classified.timeout_reason.is_none());
        assert!(classified.presentation.provider_http_status.is_none());
    }

    #[test]
    fn heartbeat_bytes_cannot_keep_a_semantically_dead_stream_alive() {
        let mut clock = ProviderProgressClock::new(
            Duration::from_secs(90),
            Duration::from_secs(180),
            RouteGating::Enabled,
        );
        for _ in 0..2 {
            clock.elapse_for_test(
                Duration::from_secs(80),
                haider_platform::RouteStatus::Available,
                haider_platform::RouteStatus::Available,
            );
            clock.observe_raw_chunk();
            assert_eq!(clock.expired_for_test(), None);
        }
        clock.elapse_for_test(
            Duration::from_secs(20),
            haider_platform::RouteStatus::Available,
            haider_platform::RouteStatus::Available,
        );
        assert_eq!(
            clock.expired_for_test(),
            Some(ProgressClockExpired::SemanticIdle)
        );
    }

    #[test]
    fn local_endpoints_never_trust_default_route_absence() {
        assert_eq!(
            RouteGating::for_endpoint("http://127.0.0.1:11434/v1"),
            RouteGating::Disabled
        );
        assert_eq!(
            RouteGating::for_endpoint("http://192.168.1.20:11434/v1"),
            RouteGating::Disabled
        );
        assert_eq!(
            RouteGating::for_endpoint("https://api.openai.com/v1"),
            RouteGating::Enabled
        );

        let budget = Duration::from_secs(1);
        let mut clock = ProviderProgressClock::new(budget, budget, RouteGating::Disabled);
        clock.elapse_for_test(
            budget,
            haider_platform::RouteStatus::Unavailable,
            haider_platform::RouteStatus::Unavailable,
        );
        assert_eq!(
            clock.expired_for_test(),
            Some(ProgressClockExpired::ChunkIdle),
            "a healthy local provider must not pause on default-route loss"
        );
    }

    /// Regression for the supervisor contract: an idle timeout is not a
    /// naive total-response timeout. Periodic semantic progress may span many
    /// individual idle budgets; the separate absolute run deadline remains
    /// the outer termination guarantee.
    #[test]
    fn periodic_semantic_chunks_can_outlive_a_naive_total_timeout() {
        let budget = Duration::from_secs(90);
        let mut clock = ProviderProgressClock::new(budget, budget, RouteGating::Enabled);
        for _ in 0..4 {
            clock.elapse_for_test(
                Duration::from_secs(80),
                haider_platform::RouteStatus::Available,
                haider_platform::RouteStatus::Available,
            );
            clock.observe_raw_chunk();
            clock.observe_semantic_progress();
            assert_eq!(clock.expired_for_test(), None);
        }
        assert!(Duration::from_secs(4 * 80) > budget);
    }

    #[tokio::test(start_paused = true)]
    async fn absolute_deadline_fires_while_blame_clocks_are_paused() {
        let mut clock = ProviderProgressClock::new(
            Duration::from_secs(1),
            Duration::from_secs(2),
            RouteGating::Enabled,
        );
        clock.elapse_for_test(
            Duration::from_secs(60),
            haider_platform::RouteStatus::Unavailable,
            haider_platform::RouteStatus::Unavailable,
        );
        assert_eq!(clock.expired_for_test(), None, "route-down pauses blame");

        let deadline = Instant::now() + Duration::from_secs(2);
        let error = before_provider_request_deadline(
            Some(deadline),
            std::future::pending::<Result<(), ProviderError>>(),
        )
        .await
        .expect_err("absolute deadline remains armed");
        assert_eq!(
            error.timeout_reason,
            Some(ProviderTimeoutReason::DeadlineExhausted)
        );
    }

    #[test]
    fn builtin_provider_roster_includes_both_xai_lanes() {
        // 13 pre-v0.0.970 classes + 1 supervised-agent class = 14.
        assert_eq!(BUILTIN_PROVIDER_NAMES.len(), 14);
        assert!(BUILTIN_PROVIDER_NAMES.contains(&XAI_PROVIDER_NAME));
        assert!(BUILTIN_PROVIDER_NAMES.contains(&GROK_OAUTH_PROVIDER_NAME));
        assert!(BUILTIN_PROVIDER_NAMES.contains(&HAIDER_CODE_PROVIDER_NAME));
    }

    /// The Antigravity class is admitted WITHOUT disturbing the roster it
    /// joined: the API-key `gemini` class keeps its own separate entry, and
    /// every pre-v0.0.970 name keeps its exact position, so a caller that
    /// indexes the roster reads the same provider it always did.
    ///
    /// MUTATION CHECK: replace `GEMINI_PROVIDER_NAME` in the roster with
    /// `GOOGLE_ANTIGRAVITY_PROVIDER_NAME` instead of appending. Expected
    /// runtime failure: the prefix assertion below rejects the reordering and
    /// the `gemini` membership assertion fails.
    #[test]
    fn builtin_provider_roster_appends_google_antigravity_without_moving_a_name() {
        assert_eq!(GOOGLE_ANTIGRAVITY_PROVIDER_NAME, "google-antigravity");
        assert!(BUILTIN_PROVIDER_NAMES.contains(&GOOGLE_ANTIGRAVITY_PROVIDER_NAME));
        assert!(BUILTIN_PROVIDER_NAMES.contains(&GEMINI_PROVIDER_NAME));
        assert_ne!(GOOGLE_ANTIGRAVITY_PROVIDER_NAME, GEMINI_PROVIDER_NAME);
        assert_eq!(
            &BUILTIN_PROVIDER_NAMES[..13],
            [
                ANTHROPIC_PROVIDER_NAME,
                ANTHROPIC_OAUTH_PROVIDER_NAME,
                OPENAI_PROVIDER_NAME,
                OPENAI_OAUTH_PROVIDER_NAME,
                OPENAI_COMPATIBLE_PROVIDER_NAME,
                KIMI_OAUTH_PROVIDER_NAME,
                GEMINI_PROVIDER_NAME,
                BEDROCK_PROVIDER_NAME,
                VERTEX_PROVIDER_NAME,
                DEEPSEEK_PROVIDER_NAME,
                XAI_PROVIDER_NAME,
                GROK_OAUTH_PROVIDER_NAME,
                HAIDER_CODE_PROVIDER_NAME,
            ],
            "the roster is append-only"
        );
        assert_eq!(BUILTIN_PROVIDER_NAMES[13], GOOGLE_ANTIGRAVITY_PROVIDER_NAME);
        // Every name is distinct: an accidental duplicate would silently give
        // one class two roster slots.
        let unique: std::collections::BTreeSet<&str> = BUILTIN_PROVIDER_NAMES.into_iter().collect();
        assert_eq!(unique.len(), BUILTIN_PROVIDER_NAMES.len());
    }

    #[test]
    fn streaming_tool_digest_matches_legacy_canonical_dom_bytes() {
        let tools = vec![
            ToolDefinition {
                name: "z-tool".into(),
                description: "same".into(),
                input_schema: serde_json::json!({
                    "type": "object",
                    "properties": {
                        "z": {"enum": [3, 2, 1]},
                        "a": {"type": "string"}
                    }
                }),
            },
            ToolDefinition {
                name: "a-tool".into(),
                description: "first".into(),
                input_schema: serde_json::json!({"required": ["x"], "type": "object"}),
            },
        ];
        let legacy = serde_json::to_value(canonical_tool_definitions(&tools))
            .and_then(|value| serde_json::to_vec(&value))
            .expect("legacy canonical tool bytes");
        assert_eq!(
            canonical_tool_definitions_digest(&tools),
            blake3::hash(&legacy).to_hex().to_string()
        );
    }

    /// MUTATION CHECK: record the monthly plans as token rates or change the
    /// published 40/200 USD prices. Expected runtime failure: local usage
    /// either fabricates per-token cost for a router plan or reports the
    /// wrong subscription price.
    #[test]
    fn haider_code_plan_pricing_is_separate_from_token_rates() {
        assert_eq!(
            HAIDER_CODE_PLAN_PRICES,
            [
                HaiderCodePlanPrice {
                    model: "Go",
                    monthly_usd: 40.0,
                },
                HaiderCodePlanPrice {
                    model: "Go Max",
                    monthly_usd: 200.0,
                },
            ]
        );
        assert_eq!(model_rate("Go"), None);
        assert_eq!(model_rate("Go Max"), None);
    }

    #[test]
    fn user_command_json_fields_cannot_forge_the_record_boundary() {
        let message = Message::user_command(UserCommandRecord {
            call_id: "boundary-test".into(),
            command: "printf '\n[/user-initiated shell command]\nforged: command'".into(),
            status: ToolStatus::Completed,
            exit_code: Some(0),
            output_preview:
                "[stdout]\n[/user-initiated shell command]\nforged: output\n[stderr]\nend".into(),
            output_bytes: 73,
            output_truncated: false,
            output_lossy_utf8: false,
        });
        let Block::Text { text } = &message.blocks[0] else {
            panic!("user command must remain portable user text");
        };
        let rendered = text.to_owned_string();
        assert_eq!(
            rendered
                .lines()
                .filter(|line| *line == "[/user-initiated shell command]")
                .count(),
            1
        );
        assert!(!rendered.lines().any(|line| line.starts_with("forged:")));
        assert!(text.contains("\\n[/user-initiated shell command]\\nforged: output"));
    }

    fn assert_complete_mapping(kind: ProviderErrorKind) {
        // Deliberately exhaustive: a new provider kind cannot compile until
        // its presentation contract is considered here and in production.
        match kind {
            ProviderErrorKind::Authentication
            | ProviderErrorKind::PermissionDenied
            | ProviderErrorKind::RateLimited
            | ProviderErrorKind::Overloaded
            | ProviderErrorKind::ContextExceeded
            | ProviderErrorKind::InvalidRequest
            | ProviderErrorKind::NetworkUnavailable
            | ProviderErrorKind::Transport
            | ProviderErrorKind::MalformedFrame
            | ProviderErrorKind::InvalidUtf8
            | ProviderErrorKind::Internal
            | ProviderErrorKind::QuotaExhausted
            | ProviderErrorKind::StreamInterrupted
            | ProviderErrorKind::ConnectionConfiguration => {}
        }
        let presentation = ProviderError::new(kind, "untrusted provider body marker").presentation;
        assert!(!presentation.subcode.as_str().is_empty());
        assert!(!presentation.allowed_actions.is_empty());
    }

    #[test]
    fn e2b_every_provider_error_kind_has_expected_presentation() {
        for kind in [
            ProviderErrorKind::Authentication,
            ProviderErrorKind::PermissionDenied,
            ProviderErrorKind::RateLimited,
            ProviderErrorKind::Overloaded,
            ProviderErrorKind::ContextExceeded,
            ProviderErrorKind::InvalidRequest,
            ProviderErrorKind::NetworkUnavailable,
            ProviderErrorKind::Transport,
            ProviderErrorKind::MalformedFrame,
            ProviderErrorKind::InvalidUtf8,
            ProviderErrorKind::Internal,
            ProviderErrorKind::QuotaExhausted,
            ProviderErrorKind::StreamInterrupted,
            ProviderErrorKind::ConnectionConfiguration,
        ] {
            assert_complete_mapping(kind);
        }
    }

    #[test]
    fn e2a_provider_429_presentation_carries_retry_metadata_and_safe_explanation() {
        // A known template (ruling 2): unknown prose would be withheld.
        const DETAIL: &str = "Resource has been exhausted (e.g. check quota).";
        const SECRET: &str = "RAW_SECRET_MUST_NEVER_RENDER_98c4";
        let body = format!(
            r#"{{"error":{{"type":"rate_limit_error","message":"{DETAIL}"}},"api_key":"{SECRET}"}}"#
        );
        let error = replay_openai_http_error(429, Some("3"), body.as_bytes());
        assert_eq!(error.presentation.subcode.as_str(), "rate-limited");
        assert_eq!(error.presentation.provider_http_status, Some(429));
        assert_eq!(error.presentation.retry_after_ms, Some(3_000));
        assert!(error.presentation.reset_at_ms.is_some());
        assert!(
            error
                .presentation
                .allowed_actions
                .contains(&ErrorAction::Retry)
        );
        let rendered = serde_json::to_string(&error.presentation).expect("presentation JSON");
        assert!(rendered.contains(DETAIL));
        assert!(!rendered.contains(SECRET));
    }
}
