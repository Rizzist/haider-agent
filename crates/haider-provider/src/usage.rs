//! Per-provider usage meter collectors (U1).
//!
//! OAuth providers with verified server-side meters are parsed here as pure
//! functions over recorded response bytes so fixtures replay without a
//! network. Response shapes were research-verified against real payloads:
//!
//! - codex/openai-oauth: `GET https://chatgpt.com/backend-api/wham/usage`
//!   (Bearer). Shape pinned from the codex ecosystem's own decoders —
//!   steipete/CodexBar `CodexOAuthUsageFetcher.swift` (`plan_type`,
//!   `rate_limit.primary_window/secondary_window` with
//!   `used_percent`/`reset_at`/`limit_window_seconds`,
//!   `additional_rate_limits[]` with `limit_name`) and
//!   luisleineweber/usagebar `docs/providers/codex.md` (sample payload).
//!   The current live shape (nullable `additional_rate_limits`, a
//!   `rate_limit_reset_credits` summary) is pinned by the redacted fixture
//!   `tests/fixtures/usage/openai_wham_usage_live_redacted.json`. The
//!   reset-credit inventory and consume endpoints follow the official
//!   openai/codex `backend-client/src/client/rate_limit_resets.rs`.
//! - anthropic-oauth: `GET https://api.anthropic.com/api/oauth/usage`
//!   (Bearer + `anthropic-beta: oauth-2025-04-20` + mandatory `User-Agent:
//!   claude-code/<ver>` — the endpoint 403s without a Claude Code UA).
//!   Shape captured LIVE from a real Claude Max account on 2026-08-05
//!   (fixture `tests/fixtures/usage/anthropic_oauth_usage_live.json`):
//!   named buckets `five_hour`/`seven_day`/`seven_day_opus`/
//!   `seven_day_sonnet` (nullable) + `extra_usage`, RFC 3339 `resets_at`.
//! - kimi-oauth: `GET https://api.kimi.com/coding/v1/usages` (Bearer).
//!   Shape pinned from steipete/CodexBar `docs/kimi.md` and
//!   luisleineweber/usagebar `docs/providers/kimi.md`: quota counters are
//!   STRINGS (`"limit": "2048"`), windows carry
//!   `{duration, timeUnit: "TIME_UNIT_MINUTE"}`, ISO 8601 `resetTime`.
//!
//! DEFENSIVE NORMALIZATION: public sources disagree on the anthropic
//! `utilization` scale (0–1 fraction vs 0–100 percent — the live capture
//! says percent: `"utilization": 60.0` alongside `limits[].percent: 60`).
//! [`normalize_utilization`] therefore accepts BOTH scales and clamps; the
//! wire always carries the 0–1 fraction.
//!
//! Most API-key providers (openai/anthropic/gemini keys, custom
//! openai-compatible, OpenCode Zen/Go) have NO server meter — the daemon
//! reports honest local accounting for them. Haider Code is the explicit
//! exception: its same-key `/v1/account` status is parsed by
//! [`parse_haider_code_account`] and published by the daemon's active-session
//! poller. OpenCode Zen serves an
//! unauthenticated model inventory at `{base}/models` but `GET
//! /zen/v1/balance|usage|credits` all 404 (verified 2026-08-05); upstream
//! feature request anomalyco/opencode#10448 tracks a future balance
//! endpoint — when it ships, add an `OpenCodeZen` variant to
//! [`UsageMeterEndpoint`] and a parser law beside the existing three.
//!
//! Failure discipline: every failure path is a typed
//! [`MeterUnavailable`] with a bounded reason — never a panic, never a
//! fabricated reading, and never token material in the reason.

use haider_protocol::usage::{
    UsageResetCreditV1, UsageResetCreditsV1, UsageResetHistoryEntryV1, UsageResetHistorySourceV1,
    UsageWindowV1,
};
use serde::Deserialize;
use std::time::UNIX_EPOCH;

/// One successfully parsed meter reading.
#[derive(Debug, Clone, PartialEq)]
pub struct MeterReading {
    /// Normalized windows (utilization always 0.0–1.0).
    pub windows: Vec<UsageWindowV1>,
    /// Integer basis points captured at the provider parsing boundary, in
    /// exactly the same order as `windows`. The history ledger stores these
    /// values directly and never reconstructs them from display floats.
    pub basis_points: Vec<u32>,
    /// Subscription plan when the meter reports one (codex `plan_type`).
    pub plan: Option<String>,
    /// Provider-stated reset-credit inventory, when this endpoint publishes
    /// one. Absence is never converted to zero.
    pub reset_credits: Option<UsageResetCreditsV1>,
    /// Provider-stated prior reset events. Device-journal fallback is added
    /// by the daemon, not inferred here.
    pub previous_resets: Vec<UsageResetHistoryEntryV1>,
}

/// Typed unavailability: the honest terminal state of a failed reading.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MeterUnavailable {
    /// Bounded machine-readable `snake_case` reason (e.g. `http_status_429`,
    /// `malformed_response`). Never carries response or token bytes.
    pub reason: String,
    /// Exact provider retry instant when a transport supplied `Retry-After`.
    pub retry_at_ms: Option<u64>,
}

impl MeterUnavailable {
    pub fn new(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
            retry_at_ms: None,
        }
    }

    #[must_use]
    pub fn with_retry_at_ms(mut self, retry_at_ms: Option<u64>) -> Self {
        self.retry_at_ms = retry_at_ms;
        self
    }
}

/// Converts an exact HTTP `Retry-After` value into an absolute Unix-ms
/// instant. Relative seconds are anchored only to the supplied fetch time;
/// an invalid value remains absent.
pub fn parse_retry_after_at_ms(value: Option<&str>, fetched_at_ms: u64) -> Option<u64> {
    let value = value?.trim();
    if let Ok(seconds) = value.parse::<u64>() {
        return Some(fetched_at_ms.saturating_add(seconds.saturating_mul(1_000)));
    }
    let at = httpdate::parse_http_date(value).ok()?;
    at.duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|duration| u64::try_from(duration.as_millis()).ok())
}

/// Parses a Haider Code account snapshot without deriving plan state from
/// percentages. Unknown fields are ignored and absent optional fields remain
/// absent through the protocol DTO.
pub fn parse_haider_code_account(
    body: &[u8],
) -> Result<haider_protocol::usage::HaiderCodePlanSnapshotV1, MeterUnavailable> {
    serde_json::from_slice(body).map_err(|_| MeterUnavailable::new("malformed_response"))
}

/// The three OAuth meter endpoints served in this release.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UsageMeterEndpoint {
    /// codex / openai-oauth subscription meter.
    OpenAiOauth,
    /// Claude subscription meter.
    AnthropicOauth,
    /// Kimi coding-plan meter.
    KimiOauth,
    /// SuperGrok/X-Premium subscription meter (the Grok CLI proxy's
    /// billing surface).
    GrokOauth,
}

/// `User-Agent` REQUIRED by the anthropic-oauth usage endpoint; requests
/// without a Claude Code UA are refused upstream.
pub const ANTHROPIC_OAUTH_USAGE_USER_AGENT: &str = "claude-code/2.0.19";
/// codex/openai-oauth usage meter URL.
pub const OPENAI_OAUTH_USAGE_URL: &str = "https://chatgpt.com/backend-api/wham/usage";
/// codex/openai-oauth reset-credit inventory (counts plus per-credit detail).
pub const OPENAI_OAUTH_RESET_CREDITS_URL: &str =
    "https://chatgpt.com/backend-api/wham/rate-limit-reset-credits";
/// codex/openai-oauth reset-credit consume operation. It spends a real,
/// limited account resource; the body's `redeem_request_id` is the
/// caller-supplied idempotency key.
pub const OPENAI_OAUTH_RESET_CONSUME_URL: &str =
    "https://chatgpt.com/backend-api/wham/rate-limit-reset-credits/consume";
pub const OPENAI_OAUTH_ACCOUNT_ID_HEADER: &str = "chatgpt-account-id";
/// Secret-free identity headers sent with the OpenAI subscription meter.
/// `chatgpt-account-id` is account-specific and therefore supplied by the
/// daemon from the descriptor's ID-token-derived identity.
pub const OPENAI_OAUTH_USAGE_ORIGINATOR: &str = "haider";
pub const OPENAI_OAUTH_USAGE_USER_AGENT: &str = concat!("haider/", env!("CARGO_PKG_VERSION"));
/// anthropic-oauth usage meter URL.
pub const ANTHROPIC_OAUTH_USAGE_URL: &str = "https://api.anthropic.com/api/oauth/usage";
/// kimi-oauth usage meter URL.
pub const KIMI_OAUTH_USAGE_URL: &str = "https://api.kimi.com/coding/v1/usages";
/// grok-oauth usage meter URL — `?format=credits` selects the unified
/// weekly-credits shape; the parser also accepts the legacy monthly fields
/// the same struct carries on non-unified accounts.
pub const GROK_OAUTH_USAGE_URL: &str = "https://cli-chat-proxy.grok.com/v1/billing?format=credits";

impl UsageMeterEndpoint {
    pub fn url(self) -> &'static str {
        match self {
            Self::OpenAiOauth => OPENAI_OAUTH_USAGE_URL,
            Self::AnthropicOauth => ANTHROPIC_OAUTH_USAGE_URL,
            Self::KimiOauth => KIMI_OAUTH_USAGE_URL,
            Self::GrokOauth => GROK_OAUTH_USAGE_URL,
        }
    }

    /// Extra request headers beyond `Authorization: Bearer <token>`.
    pub fn extra_headers(self) -> &'static [(&'static str, &'static str)] {
        match self {
            Self::OpenAiOauth => &[
                ("accept", "application/json"),
                ("originator", OPENAI_OAUTH_USAGE_ORIGINATOR),
                ("user-agent", OPENAI_OAUTH_USAGE_USER_AGENT),
            ],
            Self::KimiOauth => &[],
            // The Grok proxy version-gates its clients; the meter sends the
            // same identity set as the inference lane, and the version
            // resolves through the SAME env-overridable seam
            // (HAIDER_GROK_CLIENT_VERSION) — leaked once so the static
            // header contract stays borrow-free.
            Self::GrokOauth => {
                static GROK_HEADERS: std::sync::OnceLock<Vec<(&'static str, &'static str)>> =
                    std::sync::OnceLock::new();
                GROK_HEADERS.get_or_init(|| {
                    let version = crate::grok_client_version();
                    let platform = if cfg!(target_os = "macos") {
                        "macos"
                    } else if cfg!(target_os = "windows") {
                        "windows"
                    } else {
                        "linux"
                    };
                    let user_agent: &'static str =
                        Box::leak(format!("grok-shell/{version} ({platform})").into_boxed_str());
                    vec![
                        ("user-agent", user_agent),
                        (
                            "x-grok-client-identifier",
                            crate::GROK_SHELL_CLIENT_IDENTIFIER,
                        ),
                        ("x-grok-client-version", version),
                        ("x-grok-client-mode", crate::GROK_SHELL_CLIENT_MODE),
                        ("X-XAI-Token-Auth", crate::GROK_XAI_TOKEN_AUTH),
                    ]
                })
            }
            Self::AnthropicOauth => &[
                (
                    crate::ANTHROPIC_OAUTH_BETA_HEADER,
                    crate::ANTHROPIC_OAUTH_BETA_VALUE,
                ),
                ("user-agent", ANTHROPIC_OAUTH_USAGE_USER_AGENT),
            ],
        }
    }

    /// Minimum interval between live polls of this meter. Readings are
    /// cached; the daemon never contacts the endpoint more often than this.
    pub fn min_poll_interval_ms(self) -> u64 {
        match self {
            // Poll ≥ 60 s (the meter also backs codex's own status surface).
            Self::OpenAiOauth => 60_000,
            // Poll ≥ 180 s — the endpoint aggressively 429s tight pollers
            // (anthropics/claude-code#31637).
            Self::AnthropicOauth => 180_000,
            // Kimi documents no poll bound; stay comfortably conservative.
            Self::KimiOauth => 300_000,
            // The community floor for the Grok billing surface is 5 minutes
            // (oh-my-pi TTL, OpenUsage refresh); only the official CLI polls
            // tighter, and only above 99% usage.
            Self::GrokOauth => 300_000,
        }
    }

    /// Parses one recorded response into a normalized reading.
    pub fn parse(self, status: u16, body: &[u8]) -> Result<MeterReading, MeterUnavailable> {
        self.parse_at(status, body, 0)
    }

    /// Parses a response captured at `fetched_at_ms`. OpenAI may publish a
    /// relative `reset_after_seconds` instead of an absolute `reset_at`; the
    /// fetch instant is the only honest basis for converting that countdown.
    pub fn parse_at(
        self,
        status: u16,
        body: &[u8],
        fetched_at_ms: u64,
    ) -> Result<MeterReading, MeterUnavailable> {
        if !(200..300).contains(&status) {
            return Err(MeterUnavailable::new(format!("http_status_{status}")));
        }
        match self {
            Self::OpenAiOauth => parse_openai_wham_usage_at(body, fetched_at_ms),
            Self::AnthropicOauth => parse_anthropic_oauth_usage(body),
            Self::KimiOauth => parse_kimi_usages(body),
            Self::GrokOauth => parse_grok_billing(body),
        }
    }
}

/// Normalizes a provider-reported utilization onto the 0–1 fraction scale.
///
/// Sources disagree on the scale (0–1 fraction vs 0–100 percent), so this is
/// deliberately defensive, monotone, and total:
/// - NaN → 0.0 (a reading we cannot order is not a reading);
/// - negative (including −∞) → 0.0;
/// - `0.0 ..= 1.0` → taken as an already-normalized fraction (1.0 = 100%);
/// - `1.0 < v <= 100.0` → taken as a percentage, divided by 100;
/// - above 100 (including +∞) → clamped to 1.0.
///
/// The one ambiguous point is exactly 1.0 (fraction 100% vs percent 1%): it
/// reads as the FRACTION, which can only over-report usage — the meter may
/// say "full" early but never "empty" when nearly exhausted.
pub fn normalize_utilization(raw: f64) -> f64 {
    if raw.is_nan() || raw <= 0.0 {
        return 0.0;
    }
    if raw <= 1.0 {
        return raw;
    }
    if raw <= 100.0 {
        return raw / 100.0;
    }
    1.0
}

// --- codex / openai-oauth -------------------------------------------------

#[derive(Debug, Deserialize)]
struct WhamUsage {
    plan_type: Option<String>,
    rate_limit: Option<WhamRateLimit>,
    additional_rate_limits: Option<Vec<WhamAdditionalRateLimit>>,
    rate_limit_reset_credits: Option<WhamResetCreditCounts>,
}

/// Reset-credit counters shared by the WHAM usage summary and the detail
/// endpoint. Optional counters stay absent unless the provider named them.
#[derive(Debug, Deserialize)]
struct WhamResetCreditCounts {
    available_count: u64,
    applicable_available_count: Option<u64>,
    total_earned_count: Option<u64>,
    used_count: Option<u64>,
    remaining_count: Option<u64>,
}

impl WhamResetCreditCounts {
    fn into_wire(self, credits: Vec<UsageResetCreditV1>) -> UsageResetCreditsV1 {
        UsageResetCreditsV1 {
            available_count: self.available_count,
            applicable_available_count: self.applicable_available_count,
            total_earned_count: self.total_earned_count,
            used_count: self.used_count,
            remaining_count: self.remaining_count,
            credits,
            apply_supported: true,
        }
    }
}

#[derive(Debug, Deserialize)]
struct WhamRateLimit {
    primary_window: Option<WhamWindow>,
    secondary_window: Option<WhamWindow>,
}

#[derive(Debug, Deserialize)]
struct WhamWindow {
    #[serde(alias = "usedPercent")]
    used_percent: Option<f64>,
    #[serde(alias = "resetsAt")]
    reset_at: Option<u64>,
    #[serde(alias = "resetAfterSeconds")]
    reset_after_seconds: Option<u64>,
    #[serde(alias = "limitWindowSeconds")]
    limit_window_seconds: Option<u64>,
    #[serde(alias = "windowDurationMins", alias = "window_minutes")]
    window_duration_mins: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct WhamAdditionalRateLimit {
    limit_name: Option<String>,
    rate_limit: Option<WhamRateLimit>,
}

/// Seven days: the `limit_window_seconds` of the weekly window in the live
/// WHAM capture. Other exact durations get a derived `Nd`/`Nh`/`Nm` label.
const WHAM_WEEKLY_WINDOW_SECONDS: u64 = 7 * 86_400;

fn wham_window_label(window: &WhamWindow, fallback: &str) -> String {
    let seconds = window.limit_window_seconds.or_else(|| {
        window
            .window_duration_mins
            .map(|minutes| minutes.saturating_mul(60))
    });
    match seconds {
        Some(WHAM_WEEKLY_WINDOW_SECONDS) => "weekly".to_owned(),
        Some(seconds) if seconds > 0 && seconds.is_multiple_of(86_400) => {
            format!("{}d", seconds / 86_400)
        }
        Some(seconds) if seconds > 0 && seconds.is_multiple_of(3_600) => {
            format!("{}h", seconds / 3_600)
        }
        Some(seconds) if seconds > 0 && seconds.is_multiple_of(60) => {
            format!("{}m", seconds / 60)
        }
        _ => fallback.to_owned(),
    }
}

/// Shared name for an exhausted quota window, whether the signal came from a
/// turn response or a cached usage meter. Unknown provider text is admitted
/// only as a short safe tag; account identifiers and prose cannot become a
/// displayable window name.
#[must_use]
pub fn canonical_limit_window(raw: &str) -> String {
    let tag = raw.trim().to_ascii_lowercase().replace('-', "_");
    match tag.as_str() {
        "five_hour" | "5h" | "primary" | "session_5h" => "session_5h".to_owned(),
        "seven_day" | "7d" | "secondary" | "weekly" => "weekly".to_owned(),
        "seven_day_opus" | "weekly_opus" => "weekly_opus".to_owned(),
        "seven_day_sonnet" | "weekly_sonnet" => "weekly_sonnet".to_owned(),
        "seven_day_overage_included" | "weekly_overage_included" => {
            "weekly_overage_included".to_owned()
        }
        tag if !tag.is_empty()
            && tag.len() <= 48
            && tag
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_') =>
        {
            format!("other({tag})")
        }
        _ => "unknown".to_owned(),
    }
}

/// Anthropic's unknown representative claims retain their provider namespace
/// so an unrelated meter cannot accidentally satisfy the fallback lookup.
#[must_use]
pub fn canonical_anthropic_limit_window(raw: &str) -> String {
    let canonical = canonical_limit_window(raw);
    canonical
        .strip_prefix("other(")
        .and_then(|tag| tag.strip_suffix(')'))
        .map_or(canonical.clone(), |tag| format!("other(anthropic_{tag})"))
}

/// Codex reports the same custom window as minutes in turn headers and as a
/// compact duration in the WHAM meter. Normalize both before a cache lookup.
#[must_use]
pub fn canonical_codex_limit_window(raw: &str) -> String {
    let canonical = canonical_limit_window(raw);
    if canonical == "session_5h" || canonical == "weekly" {
        return canonical;
    }
    let tag = raw.trim().to_ascii_lowercase();
    let digits = tag.bytes().take_while(u8::is_ascii_digit).count();
    let minutes = tag[..digits]
        .parse::<u64>()
        .ok()
        .and_then(|amount| match &tag[digits..] {
            "m" => Some(amount),
            "h" => amount.checked_mul(60),
            "d" => amount.checked_mul(1_440),
            _ => None,
        });
    match minutes.filter(|minutes| *minutes > 0 && *minutes <= 31 * 24 * 60) {
        Some(300) => "session_5h".to_owned(),
        Some(10_080) => "weekly".to_owned(),
        Some(minutes) => format!("other(codex_{minutes}m)"),
        None => canonical,
    }
}

fn wham_window(
    window: &WhamWindow,
    fallback: &str,
    label: Option<&str>,
    fetched_at_ms: u64,
) -> Option<UsageWindowV1> {
    let used_percent = window.used_percent?;
    Some(UsageWindowV1 {
        window: wham_window_label(window, fallback),
        // `used_percent` is percent BY NAME — always divide, then clamp
        // through the shared normalizer for the defensive bounds.
        utilization: normalize_utilization(used_percent.clamp(0.0, 100.0) / 100.0),
        resets_at_ms: window
            .reset_at
            .map(|seconds| seconds.saturating_mul(1000))
            .or_else(|| {
                window
                    .reset_after_seconds
                    .filter(|_| fetched_at_ms > 0)
                    .map(|seconds| fetched_at_ms.saturating_add(seconds.saturating_mul(1000)))
            }),
        label: label.map(str::to_owned),
    })
}

/// Parses `GET https://chatgpt.com/backend-api/wham/usage` bytes: the
/// primary and secondary windows (labelled `5h`/`weekly`/`<n>m` only from an
/// exact published duration, otherwise by their provider names), named per-model
/// `additional_rate_limits`, and the subscription `plan_type`.
pub fn parse_openai_wham_usage(body: &[u8]) -> Result<MeterReading, MeterUnavailable> {
    parse_openai_wham_usage_at(body, 0)
}

pub fn parse_openai_wham_usage_at(
    body: &[u8],
    fetched_at_ms: u64,
) -> Result<MeterReading, MeterUnavailable> {
    let usage: WhamUsage =
        serde_json::from_slice(body).map_err(|_| MeterUnavailable::new("malformed_response"))?;
    let mut windows = Vec::new();
    if let Some(rate_limit) = &usage.rate_limit {
        if let Some(window) = rate_limit
            .primary_window
            .as_ref()
            .and_then(|window| wham_window(window, "primary", None, fetched_at_ms))
        {
            windows.push(window);
        }
        if let Some(window) = rate_limit
            .secondary_window
            .as_ref()
            .and_then(|window| wham_window(window, "secondary", None, fetched_at_ms))
        {
            windows.push(window);
        }
    }
    for additional in usage.additional_rate_limits.iter().flatten() {
        let Some(rate_limit) = &additional.rate_limit else {
            continue;
        };
        let label = additional.limit_name.as_deref();
        if let Some(window) = rate_limit
            .primary_window
            .as_ref()
            .and_then(|window| wham_window(window, "primary", label, fetched_at_ms))
        {
            windows.push(window);
        }
        if let Some(window) = rate_limit
            .secondary_window
            .as_ref()
            .and_then(|window| wham_window(window, "secondary", label, fetched_at_ms))
        {
            windows.push(window);
        }
    }
    if windows.is_empty() {
        return Err(MeterUnavailable::new("no_windows_reported"));
    }
    Ok(MeterReading {
        basis_points: windows
            .iter()
            .map(|window| utilization_basis_points(window.utilization))
            .collect(),
        windows,
        plan: usage.plan_type,
        reset_credits: usage
            .rate_limit_reset_credits
            .map(|counts| counts.into_wire(Vec::new())),
        previous_resets: Vec::new(),
    })
}

#[derive(Debug, Deserialize)]
struct WhamResetCreditsDetails {
    #[serde(default)]
    credits: Vec<WhamResetCredit>,
    #[serde(flatten)]
    counts: WhamResetCreditCounts,
}

#[derive(Debug, Deserialize)]
struct WhamResetCredit {
    reset_type: String,
    status: String,
    granted_at: Option<String>,
    expires_at: Option<String>,
    redeemed_at: Option<String>,
    title: Option<String>,
    description: Option<String>,
}

/// Parses the separate OpenAI reset-credit inventory endpoint. Every count
/// and timestamp is copied only when present in provider JSON.
pub fn parse_openai_reset_credits(
    body: &[u8],
) -> Result<(UsageResetCreditsV1, Vec<UsageResetHistoryEntryV1>), MeterUnavailable> {
    let details: WhamResetCreditsDetails =
        serde_json::from_slice(body).map_err(|_| MeterUnavailable::new("malformed_response"))?;
    let mut previous_resets = Vec::new();
    let credits = details
        .credits
        .into_iter()
        .map(|credit| {
            let redeemed_at_ms = credit
                .redeemed_at
                .as_deref()
                .and_then(parse_rfc3339_to_unix_ms);
            if let Some(reset_at_ms) = redeemed_at_ms {
                previous_resets.push(UsageResetHistoryEntryV1 {
                    reset_at_ms,
                    source: UsageResetHistorySourceV1::Provider,
                    window: None,
                    observed_at_ms: None,
                    kind: Some("banked_reset".into()),
                });
            }
            UsageResetCreditV1 {
                reset_type: credit.reset_type,
                status: credit.status,
                granted_at_ms: credit
                    .granted_at
                    .as_deref()
                    .and_then(parse_rfc3339_to_unix_ms),
                expires_at_ms: credit
                    .expires_at
                    .as_deref()
                    .and_then(parse_rfc3339_to_unix_ms),
                redeemed_at_ms,
                title: credit.title,
                description: credit.description,
            }
        })
        .collect();
    Ok((details.counts.into_wire(credits), previous_resets))
}

// --- anthropic-oauth ------------------------------------------------------

#[derive(Debug, Deserialize)]
struct AnthropicOauthUsage {
    five_hour: Option<AnthropicBucket>,
    seven_day: Option<AnthropicBucket>,
    seven_day_opus: Option<AnthropicBucket>,
    seven_day_sonnet: Option<AnthropicBucket>,
    extra_usage: Option<AnthropicExtraUsage>,
}

#[derive(Debug, Deserialize)]
struct AnthropicBucket {
    utilization: Option<f64>,
    resets_at: Option<String>,
}

#[derive(Debug, Deserialize)]
struct AnthropicExtraUsage {
    #[serde(default)]
    is_enabled: bool,
    utilization: Option<f64>,
}

fn anthropic_window(bucket: &AnthropicBucket, name: &str) -> Option<UsageWindowV1> {
    let utilization = bucket.utilization?;
    Some(UsageWindowV1 {
        window: name.to_owned(),
        utilization: normalize_utilization(utilization),
        resets_at_ms: bucket
            .resets_at
            .as_deref()
            .and_then(parse_rfc3339_to_unix_ms),
        label: None,
    })
}

/// Parses `GET https://api.anthropic.com/api/oauth/usage` bytes: the named
/// buckets (`five_hour`/`seven_day`/`seven_day_opus`/`seven_day_sonnet`,
/// each nullable) plus `extra_usage` when enabled. Utilization runs through
/// the defensive normalizer because sources disagree on its scale.
pub fn parse_anthropic_oauth_usage(body: &[u8]) -> Result<MeterReading, MeterUnavailable> {
    let usage: AnthropicOauthUsage =
        serde_json::from_slice(body).map_err(|_| MeterUnavailable::new("malformed_response"))?;
    let mut windows = Vec::new();
    for (bucket, name) in [
        (&usage.five_hour, "five_hour"),
        (&usage.seven_day, "seven_day"),
        (&usage.seven_day_opus, "seven_day_opus"),
        (&usage.seven_day_sonnet, "seven_day_sonnet"),
    ] {
        if let Some(window) = bucket
            .as_ref()
            .and_then(|bucket| anthropic_window(bucket, name))
        {
            windows.push(window);
        }
    }
    if let Some(extra) = &usage.extra_usage
        && extra.is_enabled
        && let Some(utilization) = extra.utilization
    {
        windows.push(UsageWindowV1 {
            window: "extra_usage".to_owned(),
            utilization: normalize_utilization(utilization),
            resets_at_ms: None,
            label: None,
        });
    }
    if windows.is_empty() {
        return Err(MeterUnavailable::new("no_windows_reported"));
    }
    Ok(MeterReading {
        basis_points: windows
            .iter()
            .map(|window| utilization_basis_points(window.utilization))
            .collect(),
        windows,
        plan: None,
        reset_credits: None,
        previous_resets: Vec::new(),
    })
}

// --- kimi-oauth -----------------------------------------------------------

#[derive(Debug, Deserialize)]
struct KimiUsages {
    usage: Option<KimiQuota>,
    #[serde(default)]
    limits: Vec<KimiLimit>,
}

/// Kimi quota counters arrive as JSON STRINGS (`"limit": "2048"`).
#[derive(Debug, Deserialize)]
struct KimiQuota {
    limit: Option<String>,
    used: Option<String>,
    remaining: Option<String>,
    #[serde(rename = "resetTime")]
    reset_time: Option<String>,
}

#[derive(Debug, Deserialize)]
struct KimiLimit {
    window: Option<KimiWindowSpec>,
    detail: Option<KimiQuota>,
}

#[derive(Debug, Deserialize)]
struct KimiWindowSpec {
    duration: Option<u64>,
    #[serde(rename = "timeUnit")]
    time_unit: Option<String>,
}

fn kimi_utilization(quota: &KimiQuota) -> Option<f64> {
    let limit: f64 = quota.limit.as_deref()?.trim().parse().ok()?;
    if !(limit.is_finite() && limit > 0.0) {
        return None;
    }
    let used: f64 = match quota.used.as_deref() {
        Some(used) => used.trim().parse().ok()?,
        None => {
            let remaining: f64 = quota.remaining.as_deref()?.trim().parse().ok()?;
            limit - remaining
        }
    };
    Some(normalize_utilization((used / limit).clamp(0.0, 1.0)))
}

fn kimi_window_name(spec: Option<&KimiWindowSpec>) -> String {
    let Some(spec) = spec else {
        return "window".to_owned();
    };
    let Some(duration) = spec.duration else {
        return "window".to_owned();
    };
    let unit = match spec.time_unit.as_deref() {
        Some("TIME_UNIT_MINUTE") => "m",
        Some("TIME_UNIT_HOUR") => "h",
        Some("TIME_UNIT_DAY") => "d",
        _ => "u",
    };
    format!("window_{duration}{unit}")
}

/// Parses `GET https://api.kimi.com/coding/v1/usages` bytes: the plan-level
/// `usage` quota (string counters) plus each `limits[]` rolling window.
pub fn parse_kimi_usages(body: &[u8]) -> Result<MeterReading, MeterUnavailable> {
    let usages: KimiUsages =
        serde_json::from_slice(body).map_err(|_| MeterUnavailable::new("malformed_response"))?;
    let mut windows = Vec::new();
    if let Some(quota) = &usages.usage
        && let Some(utilization) = kimi_utilization(quota)
    {
        windows.push(UsageWindowV1 {
            window: "quota".to_owned(),
            utilization,
            resets_at_ms: quota
                .reset_time
                .as_deref()
                .and_then(parse_rfc3339_to_unix_ms),
            label: None,
        });
    }
    for limit in &usages.limits {
        let Some(detail) = &limit.detail else {
            continue;
        };
        let Some(utilization) = kimi_utilization(detail) else {
            continue;
        };
        windows.push(UsageWindowV1 {
            window: kimi_window_name(limit.window.as_ref()),
            utilization,
            resets_at_ms: detail
                .reset_time
                .as_deref()
                .and_then(parse_rfc3339_to_unix_ms),
            label: None,
        });
    }
    if windows.is_empty() {
        return Err(MeterUnavailable::new("no_windows_reported"));
    }
    Ok(MeterReading {
        basis_points: windows
            .iter()
            .map(|window| utilization_basis_points(window.utilization))
            .collect(),
        windows,
        plan: None,
        reset_credits: None,
        previous_resets: Vec::new(),
    })
}

// --- grok-oauth ------------------------------------------------------------

/// The proxy's billing payload is proto3-JSON: zero/false/empty fields are
/// OMITTED, and money rides a `{"val": cents}` wrapper where `{}` (or full
/// absence) means 0. Every field below therefore defaults — absence is a
/// VALUE here, never a schema change.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GrokBilling {
    #[serde(default)]
    subscription_tier: Option<String>,
    #[serde(default)]
    config: GrokBillingConfig,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GrokBillingConfig {
    /// Headline: percent of the included plan credits used this period.
    /// Absent = 0% (the grok.com "0% used" surface), NOT missing data —
    /// but only a present `current_period` proves the shape answered.
    #[serde(default)]
    credit_usage_percent: Option<f64>,
    #[serde(default)]
    current_period: Option<GrokUsagePeriod>,
    /// Legacy monthly shape (non-unified accounts).
    #[serde(default)]
    monthly_limit: GrokCents,
    #[serde(default)]
    used: GrokCents,
    #[serde(default)]
    billing_period_end: Option<String>,
    /// Pay-as-you-go overflow.
    #[serde(default)]
    on_demand_cap: GrokCents,
    #[serde(default)]
    on_demand_used: GrokCents,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GrokUsagePeriod {
    #[serde(rename = "type", default)]
    period_type: Option<String>,
    #[serde(default)]
    end: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct GrokCents {
    #[serde(default)]
    val: u64,
}

pub fn parse_grok_billing(body: &[u8]) -> Result<MeterReading, MeterUnavailable> {
    let billing: GrokBilling =
        serde_json::from_slice(body).map_err(|_| MeterUnavailable::new("malformed_response"))?;
    let config = &billing.config;
    let mut windows = Vec::new();
    if let Some(period) = &config.current_period {
        let window = match period.period_type.as_deref() {
            Some("USAGE_PERIOD_TYPE_WEEKLY") => "weekly",
            Some("USAGE_PERIOD_TYPE_MONTHLY") => "monthly",
            _ => "quota",
        };
        windows.push(UsageWindowV1 {
            window: window.to_owned(),
            utilization: (config.credit_usage_percent.unwrap_or(0.0) / 100.0).clamp(0.0, 1.0),
            resets_at_ms: period.end.as_deref().and_then(parse_rfc3339_to_unix_ms),
            label: None,
        });
    } else if config.monthly_limit.val > 0 {
        // Legacy monthly shape: absolute included quota.
        #[allow(clippy::cast_precision_loss)]
        let utilization =
            (config.used.val as f64 / config.monthly_limit.val as f64).clamp(0.0, 1.0);
        windows.push(UsageWindowV1 {
            window: "monthly".to_owned(),
            utilization,
            resets_at_ms: config
                .billing_period_end
                .as_deref()
                .and_then(parse_rfc3339_to_unix_ms),
            label: None,
        });
    }
    if config.on_demand_cap.val > 0 {
        #[allow(clippy::cast_precision_loss)]
        let utilization =
            (config.on_demand_used.val as f64 / config.on_demand_cap.val as f64).clamp(0.0, 1.0);
        windows.push(UsageWindowV1 {
            window: "on-demand".to_owned(),
            utilization,
            resets_at_ms: None,
            label: None,
        });
    }
    if windows.is_empty() {
        return Err(MeterUnavailable::new("no_windows_reported"));
    }
    Ok(MeterReading {
        basis_points: windows
            .iter()
            .map(|window| utilization_basis_points(window.utilization))
            .collect(),
        windows,
        plan: billing.subscription_tier,
        reset_credits: None,
        previous_resets: Vec::new(),
    })
}

fn utilization_basis_points(utilization: f64) -> u32 {
    if !utilization.is_finite() {
        return 0;
    }
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let points = (utilization.clamp(0.0, 1.0) * 10_000.0).round() as u32;
    points.min(10_000)
}

// --- RFC 3339 -------------------------------------------------------------

/// Parses an RFC 3339 timestamp (`2026-08-05T09:50:00.833669+00:00`,
/// fractional seconds optional, `Z` or `±HH:MM` offset) to Unix ms.
///
/// Hand-rolled on purpose: the workspace deliberately carries no calendar
/// dependency, and the meters only need millisecond fidelity. Returns `None`
/// on anything malformed — a reset time we cannot read is absent, never
/// invented. Pre-1970 instants are out of scope and read as `None`.
pub fn parse_rfc3339_to_unix_ms(value: &str) -> Option<u64> {
    let bytes = value.as_bytes();
    if bytes.len() < 20 {
        return None;
    }
    fn digits(bytes: &[u8]) -> Option<u64> {
        if bytes.is_empty() {
            return None;
        }
        let mut out: u64 = 0;
        for &byte in bytes {
            if !byte.is_ascii_digit() {
                return None;
            }
            out = out.checked_mul(10)?.checked_add(u64::from(byte - b'0'))?;
        }
        Some(out)
    }
    if bytes[4] != b'-' || bytes[7] != b'-' || !matches!(bytes[10], b'T' | b't' | b' ') {
        return None;
    }
    if bytes[13] != b':' || bytes[16] != b':' {
        return None;
    }
    let year = digits(&bytes[0..4])?;
    let month = digits(&bytes[5..7])?;
    let day = digits(&bytes[8..10])?;
    let hour = digits(&bytes[11..13])?;
    let minute = digits(&bytes[14..16])?;
    let second = digits(&bytes[17..19])?;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    if hour > 23 || minute > 59 || second > 60 {
        return None;
    }
    let mut index = 19;
    let mut millis: u64 = 0;
    if index < bytes.len() && bytes[index] == b'.' {
        index += 1;
        let fraction_start = index;
        while index < bytes.len() && bytes[index].is_ascii_digit() {
            index += 1;
        }
        let fraction = &bytes[fraction_start..index];
        if fraction.is_empty() {
            return None;
        }
        // Millisecond fidelity: take up to three digits, zero-padded.
        let mut padded = [b'0'; 3];
        for (slot, &digit) in padded.iter_mut().zip(fraction.iter()) {
            *slot = digit;
        }
        millis = digits(&padded)?;
    }
    let offset_minutes: i64 = match bytes.get(index) {
        Some(b'Z' | b'z') if index + 1 == bytes.len() => 0,
        Some(sign @ (b'+' | b'-')) => {
            let rest = &bytes[index + 1..];
            if rest.len() != 5 || rest[2] != b':' {
                return None;
            }
            let offset_hours = digits(&rest[0..2])?;
            let offset_mins = digits(&rest[3..5])?;
            if offset_hours > 23 || offset_mins > 59 {
                return None;
            }
            let total = i64::try_from(offset_hours * 60 + offset_mins).ok()?;
            if *sign == b'+' { total } else { -total }
        }
        _ => return None,
    };
    // Days since the Unix epoch (Howard Hinnant's days-from-civil).
    let year = i64::try_from(year).ok()?;
    let month = i64::try_from(month).ok()?;
    let day = i64::try_from(day).ok()?;
    let adjusted_year = if month <= 2 { year - 1 } else { year };
    let era = adjusted_year.div_euclid(400);
    let year_of_era = adjusted_year - era * 400;
    let month_shifted = if month > 2 { month - 3 } else { month + 9 };
    let day_of_year = (153 * month_shifted + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    let days = era * 146_097 + day_of_era - 719_468;
    let seconds = days * 86_400
        + i64::try_from(hour).ok()? * 3_600
        + i64::try_from(minute).ok()? * 60
        + i64::try_from(second).ok()?
        - offset_minutes * 60;
    let unix_ms = seconds
        .checked_mul(1_000)?
        .checked_add(i64::try_from(millis).ok()?)?;
    u64::try_from(unix_ms).ok()
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used)]
mod grok_billing_tests {
    use super::*;

    /// MUTATION CHECK: treat proto3 omission as failure (absent
    /// creditUsagePercent, `{}` cents), drop the weekly window naming, or
    /// lose the legacy-monthly fallback / on-demand window. Expected
    /// RUNTIME failures below — the proxy omits every zero field.
    #[test]
    fn grok_billing_parses_credits_legacy_and_omission_shapes() {
        // Unified weekly shape, live-observed field set.
        let body = br#"{
            "subscriptionTier": "SuperGrok",
            "config": {
                "creditUsagePercent": 42.5,
                "currentPeriod": {
                    "type": "USAGE_PERIOD_TYPE_WEEKLY",
                    "start": "2026-07-03T04:01:09.238389+00:00",
                    "end": "2026-07-10T04:01:09.238389+00:00"
                },
                "onDemandCap": {"val": 2500},
                "onDemandUsed": {"val": 300}
            }
        }"#;
        let reading = parse_grok_billing(body).expect("credits shape parses");
        assert_eq!(reading.plan.as_deref(), Some("SuperGrok"));
        assert_eq!(reading.windows.len(), 2);
        assert_eq!(reading.basis_points, [4_250, 1_200]);
        assert_eq!(reading.windows[0].window, "weekly");
        assert!((reading.windows[0].utilization - 0.425).abs() < 1e-9);
        assert!(reading.windows[0].resets_at_ms.is_some(), "weekly reset");
        assert_eq!(reading.windows[1].window, "on-demand");
        assert!((reading.windows[1].utilization - 0.12).abs() < 1e-9);

        // proto3 omission: absent creditUsagePercent = 0%, `{}` cents = 0.
        let body = br#"{
            "config": {
                "currentPeriod": {
                    "type": "USAGE_PERIOD_TYPE_WEEKLY",
                    "end": "2026-07-10T04:01:09+00:00"
                },
                "onDemandCap": {}
            }
        }"#;
        let reading = parse_grok_billing(body).expect("omission shape parses");
        assert_eq!(reading.windows.len(), 1, "zero cap = no on-demand window");
        assert_eq!(reading.basis_points, [0]);
        assert!(
            reading.windows[0].utilization.abs() < f64::EPSILON,
            "absent = 0%"
        );

        // Legacy monthly shape (non-unified account).
        let body = br#"{
            "config": {
                "monthlyLimit": {"val": 2000},
                "used": {"val": 1234},
                "billingPeriodEnd": "2026-09-01T00:00:00Z"
            }
        }"#;
        let reading = parse_grok_billing(body).expect("legacy shape parses");
        assert_eq!(reading.windows[0].window, "monthly");
        assert_eq!(reading.basis_points, [6_170]);
        assert!((reading.windows[0].utilization - 0.617).abs() < 1e-9);

        // Nothing usable = honest unavailability, never a fabricated bar.
        let unavailable = parse_grok_billing(br#"{"config": {}}"#).expect_err("no windows");
        assert_eq!(unavailable.reason, "no_windows_reported");
    }

    /// MUTATION CHECK: drop a proxy identity header from the meter, change
    /// the URL off the credits shape, or tighten the poll floor below the
    /// community 5-minute consensus. Expected RUNTIME failure.
    #[test]
    fn grok_meter_endpoint_pins_identity_url_and_floor() {
        let endpoint = UsageMeterEndpoint::GrokOauth;
        assert_eq!(
            endpoint.url(),
            "https://cli-chat-proxy.grok.com/v1/billing?format=credits"
        );
        assert!(endpoint.min_poll_interval_ms() >= 300_000);
        let headers = endpoint.extra_headers();
        for required in [
            "x-grok-client-identifier",
            "x-grok-client-version",
            "x-grok-client-mode",
            "X-XAI-Token-Auth",
            "user-agent",
        ] {
            assert!(
                headers.iter().any(|(name, _)| *name == required),
                "meter must send {required}"
            );
        }
    }
}
