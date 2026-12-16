//! Pure interpretation of provider-declared usage-window failures.
//! Unknown fields remain unknown; an ordinary 429 is never promoted solely
//! because it came from a subscription-capable endpoint.

use reqwest::header::{DATE, HeaderMap, RETRY_AFTER};
use serde_json::Value;

use crate::{UsageLimitInfo, UsageLimitSource};

const MAX_RESET_AHEAD_MS: u64 = 31 * 24 * 60 * 60 * 1_000;

fn header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name)?.to_str().ok()
}

fn relative_seconds(value: &str, now_ms: u64) -> Option<u64> {
    value
        .trim()
        .parse::<u64>()
        .ok()?
        .checked_mul(1_000)?
        .checked_add(now_ms)
}

pub(crate) fn retry_after_ms(headers: &HeaderMap, now_ms: u64) -> Option<u64> {
    let value = header(headers, RETRY_AFTER.as_str())?;
    if let Some(until_ms) = relative_seconds(value, now_ms) {
        return Some(until_ms.saturating_sub(now_ms));
    }
    let reset = httpdate::parse_http_date(value)
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|duration| u64::try_from(duration.as_millis()).ok())?;
    let server_now = headers
        .get(DATE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| httpdate::parse_http_date(value).ok())
        .and_then(|date| date.duration_since(std::time::UNIX_EPOCH).ok())
        .and_then(|duration| u64::try_from(duration.as_millis()).ok());
    Some(reset.saturating_sub(server_now.unwrap_or(now_ms)))
}

fn absolute(value: &str, headers: &HeaderMap, now_ms: u64) -> Option<u64> {
    let raw = value
        .trim()
        .parse::<u64>()
        .ok()
        // Both provider epochs are documented in seconds, but a millisecond
        // epoch is common in relays. Treat 13-digit contemporary values as
        // milliseconds instead of converting them into a centuries-long wait.
        .map(|epoch| {
            if epoch >= 1_000_000_000_000 {
                epoch
            } else {
                epoch.saturating_mul(1_000)
            }
        })
        .or_else(|| crate::usage::parse_rfc3339_to_unix_ms(value.trim()))?;
    let server_now = headers
        .get(DATE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| httpdate::parse_http_date(value).ok())
        .and_then(|date| date.duration_since(std::time::UNIX_EPOCH).ok())
        .and_then(|duration| u64::try_from(duration.as_millis()).ok());
    Some(match server_now {
        Some(server_now) => now_ms.saturating_add(raw.saturating_sub(server_now)),
        None => raw,
    })
}

fn sane_reset(reset: Option<u64>, now_ms: u64) -> Option<u64> {
    reset
        .map(|at| at.max(now_ms))
        .filter(|at| at.saturating_sub(now_ms) <= MAX_RESET_AHEAD_MS)
}

/// Last-resort interpretation of a provider's local-only prose. This does
/// not classify an ordinary 429 as a usage window; callers may use it only
/// after a typed window signal has already been established.
pub(crate) fn message_reset_ms(message: &str, now_ms: u64) -> Option<u64> {
    message_reset_at(message, &HeaderMap::new(), now_ms, now_ms)
}

fn message_reset_at(
    message: &str,
    headers: &HeaderMap,
    received_at_ms: u64,
    now_ms: u64,
) -> Option<u64> {
    let tokens = message.split_whitespace().collect::<Vec<_>>();
    if let Some(reset) = relative_message_reset(&tokens, now_ms) {
        return Some(reset);
    }
    for words in tokens.windows(3) {
        if words[0].eq_ignore_ascii_case("resets") && words[1].eq_ignore_ascii_case("at") {
            let value = words[2].trim_end_matches([',', '.', ';']);
            if crate::usage::parse_rfc3339_to_unix_ms(value).is_some()
                && let Some(reset) = sane_reset(absolute(value, headers, received_at_ms), now_ms)
            {
                return Some(reset);
            }
        }
    }
    None
}

fn relative_message_reset(tokens: &[&str], now_ms: u64) -> Option<u64> {
    let (index, _) = tokens.windows(4).enumerate().find(|(_, words)| {
        words[0].eq_ignore_ascii_case("try")
            && words[1].eq_ignore_ascii_case("again")
            && words[2].eq_ignore_ascii_case("in")
    })?;
    let word = tokens[index + 3].trim_end_matches([',', '.', ';']);
    let digits = word.bytes().take_while(u8::is_ascii_digit).count();
    if digits == 0 {
        return None;
    }
    let amount = word[..digits].parse::<u64>().ok()?;
    let attached = &word[digits..];
    let unit = if attached.is_empty() {
        tokens.get(index + 4)?.trim_end_matches([',', '.', ';'])
    } else {
        attached
    };
    let seconds = match unit.to_ascii_lowercase().as_str() {
        "s" | "sec" | "second" | "seconds" => amount,
        "m" | "min" | "minute" | "minutes" => amount.checked_mul(60)?,
        "h" | "hr" | "hour" | "hours" => amount.checked_mul(3_600)?,
        "d" | "day" | "days" => amount.checked_mul(86_400)?,
        _ => return None,
    };
    sane_reset(now_ms.checked_add(seconds.checked_mul(1_000)?), now_ms)
}

/// Keep clock-corrected prose as a local fallback. Core consults it only
/// after typed resets and the cached meter, so parsing cannot steal priority.
pub(crate) fn with_message_fallback(
    error: crate::ProviderError,
    headers: &HeaderMap,
    received_at_ms: u64,
    now_ms: u64,
) -> crate::ProviderError {
    let reset = error
        .provider_prose()
        .or(error.provider_raw_detail.as_deref())
        .and_then(|message| message_reset_at(message, headers, received_at_ms, now_ms));
    error.with_message_reset_at_ms(reset)
}

fn info(window: &str, reset: Option<u64>, source: UsageLimitSource, now_ms: u64) -> UsageLimitInfo {
    let reset = sane_reset(reset, now_ms);
    UsageLimitInfo {
        window: window.to_owned(),
        resets_at_ms: reset,
        source: if reset.is_some() {
            source
        } else {
            UsageLimitSource::Unknown
        },
        credit_offer: false,
    }
}

fn anthropic_window(claim: Option<&str>) -> String {
    crate::canonical_anthropic_limit_window(claim.unwrap_or_default())
}

fn anthropic_window_reset(headers: &HeaderMap, window: &str, now_ms: u64) -> Option<u64> {
    let tags: &[&str] = match window {
        "session_5h" => &["5h"],
        "weekly" => &["7d"],
        "weekly_opus" => &["7d_opus", "7d-opus"],
        "weekly_sonnet" => &["7d_sonnet", "7d-sonnet"],
        "weekly_overage_included" => &["7d_oi", "7d-overage-included"],
        _ => &[],
    };
    tags.iter().find_map(|tag| {
        let name = format!("anthropic-ratelimit-unified-{tag}-reset");
        sane_reset(
            header(headers, &name).and_then(|value| absolute(value, headers, now_ms)),
            now_ms,
        )
    })
}

fn rejected(status: Option<&str>) -> bool {
    status.is_some_and(|status| {
        matches!(
            status.trim().to_ascii_lowercase().as_str(),
            "rejected" | "rate_limited"
        )
    })
}

/// Anthropic's unified headers are subscription-window evidence. A lone
/// OAuth's `rate_limit_error` without those headers enters the fallback chain
/// when retry timing is absent or exceeds the one-minute transient ceiling.
/// An explicitly short retry remains transient.
pub(crate) fn anthropic(headers: &HeaderMap, body: &[u8], now_ms: u64) -> Option<UsageLimitInfo> {
    let body: Option<Value> = serde_json::from_slice(body).ok();
    let error = body.as_ref().and_then(|body| body.get("error"));
    let rate_limit_error = error
        .and_then(|error| error.get("type"))
        .and_then(Value::as_str)
        .is_some_and(|kind| kind.trim().eq_ignore_ascii_case("rate_limit_error"));
    let status = header(headers, "anthropic-ratelimit-unified-status");
    let claim_window = anthropic_window(header(
        headers,
        "anthropic-ratelimit-unified-representative-claim",
    ));
    let generic_rejected = rejected(status);
    let specific_window = if generic_rejected && claim_window != "unknown" {
        None
    } else {
        [
            ("7d_opus", "weekly_opus"),
            ("7d_sonnet", "weekly_sonnet"),
            ("7d_oi", "weekly_overage_included"),
            ("7d", "weekly"),
            ("5h", "session_5h"),
        ]
        .into_iter()
        .find_map(|(tag, window)| {
            rejected(header(
                headers,
                &format!("anthropic-ratelimit-unified-{tag}-status"),
            ))
            .then_some(window)
        })
    };
    if specific_window.is_none()
        && status.is_some_and(|status| {
            matches!(
                status.trim().to_ascii_lowercase().as_str(),
                "allowed" | "allowed_warning"
            )
        })
    {
        // A response that explicitly says its quota is available may still
        // reject a transient per-minute request. Do not use its informational
        // quota reset to turn that rate error into a usage park.
        return None;
    }
    let retry_ms = retry_after_ms(headers, now_ms);
    let is_window = generic_rejected || specific_window.is_some();
    if !(is_window || rate_limit_error && retry_ms.is_none_or(|ms| ms > 60_000)) {
        return None;
    }
    let window = specific_window.map_or_else(|| claim_window.clone(), str::to_owned);
    let generic_reset = || {
        sane_reset(
            header(headers, "anthropic-ratelimit-unified-reset")
                .and_then(|value| absolute(value, headers, now_ms)),
            now_ms,
        )
    };
    let reset = if specific_window.is_some() {
        anthropic_window_reset(headers, &window, now_ms)
            .or_else(|| (window == claim_window).then(generic_reset).flatten())
    } else {
        generic_reset().or_else(|| anthropic_window_reset(headers, &window, now_ms))
    };
    let relative_reset = sane_reset(retry_ms.and_then(|ms| now_ms.checked_add(ms)), now_ms);
    let mut limit = if relative_reset.is_some() {
        info(
            &window,
            relative_reset,
            UsageLimitSource::RetryAfter,
            now_ms,
        )
    } else {
        info(&window, reset, UsageLimitSource::Header, now_ms)
    };
    limit.credit_offer =
        header(headers, "anthropic-ratelimit-unified-overage-status").is_some_and(|status| {
            matches!(
                status.trim().to_ascii_lowercase().as_str(),
                "allowed" | "allowed_warning" | "available" | "enabled" | "active"
            )
        });
    Some(limit)
}

struct CodexHeaderWindow {
    window: String,
    relative_reset_ms: Option<u64>,
    absolute_reset_ms: Option<u64>,
}

fn codex_window(headers: &HeaderMap, now_ms: u64) -> Option<CodexHeaderWindow> {
    let mut prefixes = std::collections::BTreeSet::from(["x-codex-primary", "x-codex-secondary"]);
    for name in headers.keys() {
        if let Some(prefix) = name.as_str().strip_suffix("-used-percent")
            && prefix.starts_with("x-codex-")
            && (prefix.ends_with("-primary") || prefix.ends_with("-secondary"))
        {
            prefixes.insert(prefix);
        }
    }
    prefixes
        .into_iter()
        .filter_map(|prefix| {
            let used = header(headers, &format!("{prefix}-used-percent"))?
                .trim()
                .parse::<f64>()
                .ok()?;
            if !used.is_finite() || used < 100.0 {
                return None;
            }
            let minutes = header(headers, &format!("{prefix}-window-minutes"))
                .and_then(|value| value.trim().parse::<u64>().ok())
                .filter(|minutes| *minutes > 0 && *minutes <= 31 * 24 * 60);
            let secondary = prefix.ends_with("-secondary");
            let default_window = if secondary { "weekly" } else { "session_5h" };
            let meter = prefix.strip_prefix("x-")?.strip_suffix(if secondary {
                "-secondary"
            } else {
                "-primary"
            })?;
            let window = if meter == "codex" {
                minutes.map_or_else(
                    || default_window.to_owned(),
                    |minutes| crate::canonical_codex_limit_window(&format!("{minutes}m")),
                )
            } else {
                if meter.strip_prefix("codex-")?.is_empty() {
                    return None;
                }
                // A named meter cannot borrow the default meter's cached
                // deadline even when it declares the same duration.
                let tag = minutes.map_or_else(
                    || {
                        format!(
                            "{meter}_{}",
                            if secondary { "secondary" } else { "primary" }
                        )
                    },
                    |minutes| format!("{meter}_{minutes}m"),
                );
                crate::usage::canonical_limit_window(&tag)
            };
            let relative_reset_ms = sane_reset(
                header(headers, &format!("{prefix}-reset-after-seconds"))
                    .and_then(|value| relative_seconds(value, now_ms)),
                now_ms,
            );
            let absolute_reset_ms = sane_reset(
                header(headers, &format!("{prefix}-reset-at"))
                    .and_then(|value| absolute(value, headers, now_ms)),
                now_ms,
            );
            Some(CodexHeaderWindow {
                window,
                relative_reset_ms,
                absolute_reset_ms,
            })
        })
        // When several declared windows are exhausted, satisfy the latest
        // known reset before probing again. Never borrow an available window.
        .max_by_key(|window| {
            window
                .relative_reset_ms
                .or(window.absolute_reset_ms)
                .unwrap_or(0)
        })
}

/// Both HTTP and SSE failures use the same typed body decoder. `usage_not_included`
/// means entitlement is absent, so there is no reset to wait for.
pub(crate) fn codex(
    headers: Option<&HeaderMap>,
    error: &Value,
    now_ms: u64,
) -> Option<UsageLimitInfo> {
    codex_at(headers, error, now_ms, now_ms)
}

/// Response headers and their Date belong to the initial receipt. A relative
/// delay in a later error frame belongs to that frame's receipt instead.
pub(crate) struct CodexStreamContext {
    pub headers: HeaderMap,
    pub received_at_ms: u64,
}

impl std::fmt::Debug for CodexStreamContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CodexStreamContext")
            .field("received_at_ms", &self.received_at_ms)
            .finish_non_exhaustive()
    }
}

impl CodexStreamContext {
    pub fn classify(&self, error: &Value, now_ms: u64) -> Option<UsageLimitInfo> {
        codex_at(Some(&self.headers), error, now_ms, self.received_at_ms)
    }
}

fn codex_at(
    headers: Option<&HeaderMap>,
    error: &Value,
    now_ms: u64,
    header_received_at_ms: u64,
) -> Option<UsageLimitInfo> {
    let error = error
        .get("error")
        .or_else(|| error.get("response").and_then(|r| r.get("error")))
        .unwrap_or(error);
    let has_code = |expected: &str| {
        ["code", "type"].iter().any(|field| {
            error
                .get(field)
                .and_then(Value::as_str)
                .is_some_and(|code| code.trim().eq_ignore_ascii_case(expected))
        })
    };
    if has_code("usage_not_included") {
        return None;
    }
    let header_window = headers.and_then(|headers| codex_window(headers, header_received_at_ms));
    if !has_code("usage_limit_reached") && header_window.is_none() {
        return None;
    }
    let empty = HeaderMap::new();
    let headers = headers.unwrap_or(&empty);
    let window = header_window
        .as_ref()
        .map_or("unknown", |window| window.window.as_str());
    // Codex calls a possible promotional allowance `eligible_promo`. It is
    // display-only here; no purchase, reset, or paid-route request is sent.
    let credit_offer = error
        .get("eligible_promo")
        .is_some_and(|value| !matches!(value, Value::Null | Value::Bool(false)));
    let body_relative_seconds = error.get("resets_in_seconds").and_then(|value| {
        value.as_u64().or_else(|| {
            value
                .as_str()
                .and_then(|text| text.trim().parse::<u64>().ok())
        })
    });
    let body_relative = sane_reset(
        body_relative_seconds.and_then(|seconds| now_ms.checked_add(seconds.checked_mul(1_000)?)),
        now_ms,
    );
    let header_relative = header_window
        .as_ref()
        .and_then(|window| window.relative_reset_ms);
    let retry_relative = sane_reset(
        retry_after_ms(headers, header_received_at_ms)
            .and_then(|ms| header_received_at_ms.checked_add(ms)),
        now_ms,
    );
    let body_absolute = sane_reset(
        error.get("resets_at").and_then(|value| {
            value
                .as_str()
                .and_then(|value| absolute(value, headers, header_received_at_ms))
                .or_else(|| {
                    value.as_u64().and_then(|seconds| {
                        absolute(&seconds.to_string(), headers, header_received_at_ms)
                    })
                })
        }),
        now_ms,
    );
    let header_absolute = header_window
        .as_ref()
        .and_then(|window| window.absolute_reset_ms);
    let (reset, source) = if let Some(reset) = body_relative {
        (Some(reset), UsageLimitSource::BodyTyped)
    } else if let Some(reset) = header_relative {
        (Some(reset), UsageLimitSource::Header)
    } else if let Some(reset) = retry_relative {
        (Some(reset), UsageLimitSource::RetryAfter)
    } else if let Some(reset) = body_absolute {
        (Some(reset), UsageLimitSource::BodyTyped)
    } else if let Some(reset) = header_absolute {
        (Some(reset), UsageLimitSource::Header)
    } else {
        (None, UsageLimitSource::Unknown)
    };
    let mut limit = info(window, reset, source, now_ms);
    limit.credit_offer = credit_offer
        || header(headers, "x-codex-credits-has-credits")
            .is_some_and(|value| value.eq_ignore_ascii_case("true") || value == "1");
    Some(limit)
}

/// Streaming decoders retain typed body resets; response headers supply missing
/// reset/window metadata, including when the later error has no timed fields.
pub(crate) fn with_header_fallback(
    mut error: crate::ProviderError,
    header: Option<&UsageLimitInfo>,
) -> crate::ProviderError {
    if error.kind != crate::ProviderErrorKind::RateLimited {
        return error;
    }
    let Some(header) = header else {
        return error;
    };
    match error.usage_limit.as_mut() {
        Some(limit) => {
            if limit.resets_at_ms.is_none() && header.resets_at_ms.is_some() {
                limit.resets_at_ms = header.resets_at_ms;
                limit.source = header.source;
            }
            if limit.window == "unknown" {
                limit.window.clone_from(&header.window);
            }
            limit.credit_offer |= header.credit_offer;
            error.presentation.reset_at_ms = limit.resets_at_ms;
            error
        }
        None => error.with_usage_limit(Some(header.clone())),
    }
}
