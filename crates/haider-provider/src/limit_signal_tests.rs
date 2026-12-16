use reqwest::header::{DATE, HeaderMap, HeaderValue, RETRY_AFTER};
use serde_json::json;

use crate::{UsageLimitSource, limit_signal};

const NOW: u64 = 1_700_000_000_000;

fn headers(entries: &[(&str, &str)]) -> Result<HeaderMap, Box<dyn std::error::Error>> {
    let mut headers = HeaderMap::new();
    for (name, value) in entries {
        headers.insert(
            reqwest::header::HeaderName::from_bytes(name.as_bytes())?,
            HeaderValue::from_str(value)?,
        );
    }
    Ok(headers)
}

#[test]
fn cached_meter_and_turn_signals_share_canonical_window_names() {
    for (raw, expected) in [
        ("five_hour", "session_5h"),
        ("primary", "session_5h"),
        ("seven_day_opus", "weekly_opus"),
        ("secondary", "weekly"),
    ] {
        assert_eq!(crate::canonical_limit_window(raw), expected);
    }
    assert_eq!(
        crate::canonical_anthropic_limit_window("custom_window"),
        "other(anthropic_custom_window)"
    );
    assert_eq!(
        crate::canonical_codex_limit_window("60m"),
        crate::canonical_codex_limit_window("1h")
    );
    assert_eq!(
        crate::canonical_codex_limit_window("1h"),
        "other(codex_60m)"
    );
    assert_eq!(crate::canonical_codex_limit_window("300m"), "session_5h");
    assert_eq!(crate::canonical_codex_limit_window("7d"), "weekly");
    assert_eq!(
        crate::canonical_limit_window("email@example.com"),
        "unknown"
    );
}

#[test]
fn anthropic_unified_five_hour_and_weekly_model_windows() -> Result<(), Box<dyn std::error::Error>>
{
    for (claim, expected) in [
        ("five_hour", "session_5h"),
        ("Five-Hour", "session_5h"),
        ("seven_day", "weekly"),
        ("seven_day_opus", "weekly_opus"),
        ("seven_day_sonnet", "weekly_sonnet"),
        ("seven_day_overage_included", "weekly_overage_included"),
    ] {
        let headers = headers(&[
            ("anthropic-ratelimit-unified-status", "rejected"),
            ("anthropic-ratelimit-unified-representative-claim", claim),
            ("anthropic-ratelimit-unified-reset", "1700000300"),
        ])?;
        let limit = limit_signal::anthropic(&headers, b"{}", NOW).ok_or("window")?;
        assert_eq!(limit.window, expected);
        assert_eq!(limit.resets_at_ms, Some(NOW + 300_000));
        assert_eq!(limit.source, UsageLimitSource::Header);
    }
    let tagged = headers(&[
        ("anthropic-ratelimit-unified-status", "rejected"),
        ("anthropic-ratelimit-unified-overage-status", "EnAbLeD"),
        (
            "anthropic-ratelimit-unified-representative-claim",
            "custom_window",
        ),
    ])?;
    let tagged = limit_signal::anthropic(&tagged, b"{}", NOW).ok_or("safe custom claim")?;
    assert_eq!(tagged.window, "other(anthropic_custom_window)");
    assert!(tagged.credit_offer);
    let unsafe_tag = headers(&[
        ("anthropic-ratelimit-unified-status", "rejected"),
        (
            "anthropic-ratelimit-unified-representative-claim",
            "email@example.com",
        ),
    ])?;
    assert_eq!(
        limit_signal::anthropic(&unsafe_tag, b"{}", NOW)
            .ok_or("untrusted claim")?
            .window,
        "unknown"
    );
    Ok(())
}

#[test]
fn anthropic_claim_specific_reset_headers_are_used_without_the_generic_reset()
-> Result<(), Box<dyn std::error::Error>> {
    for (claim, header_name, window) in [
        (
            "five_hour",
            "anthropic-ratelimit-unified-5h-reset",
            "session_5h",
        ),
        (
            "seven_day",
            "anthropic-ratelimit-unified-7d-reset",
            "weekly",
        ),
        (
            "seven_day_opus",
            "anthropic-ratelimit-unified-7d-opus-reset",
            "weekly_opus",
        ),
        (
            "seven_day_sonnet",
            "anthropic-ratelimit-unified-7d-sonnet-reset",
            "weekly_sonnet",
        ),
    ] {
        let headers = headers(&[
            ("anthropic-ratelimit-unified-status", "rejected"),
            ("anthropic-ratelimit-unified-representative-claim", claim),
            (header_name, "1700000300"),
        ])?;
        let limit = limit_signal::anthropic(&headers, b"{}", NOW).ok_or("claim reset")?;
        assert_eq!(limit.window, window);
        assert_eq!(limit.resets_at_ms, Some(NOW + 300_000));
        assert_eq!(limit.source, UsageLimitSource::Header);
    }
    Ok(())
}

#[test]
fn anthropic_relative_retry_after_precedes_a_skewed_absolute_header()
-> Result<(), Box<dyn std::error::Error>> {
    let headers = headers(&[
        ("anthropic-ratelimit-unified-status", "rejected"),
        (
            "anthropic-ratelimit-unified-representative-claim",
            "five_hour",
        ),
        ("anthropic-ratelimit-unified-reset", "1700003600"),
        ("date", "Tue, 14 Nov 2023 22:15:00 GMT"),
        ("retry-after", "120"),
    ])?;
    let limit = limit_signal::anthropic(&headers, b"{}", NOW).ok_or("usage window")?;
    assert_eq!(limit.window, "session_5h");
    assert_eq!(limit.resets_at_ms, Some(NOW + 120_000));
    assert_eq!(limit.source, UsageLimitSource::RetryAfter);
    Ok(())
}

#[test]
fn anthropic_rate_limit_error_long_retry_after_and_short_negative_control()
-> Result<(), Box<dyn std::error::Error>> {
    let body = br#"{"error":{"type":"rate_limit_error","message":"limit"}}"#;
    let mut retry_headers = HeaderMap::new();
    retry_headers.insert(RETRY_AFTER, HeaderValue::from_static("61"));
    let limit = limit_signal::anthropic(&retry_headers, body, NOW).ok_or("long wait")?;
    assert_eq!(limit.source, UsageLimitSource::RetryAfter);
    assert_eq!(limit.resets_at_ms, Some(NOW + 61_000));
    let mixed_case = br#"{"error":{"type":" RATE_LIMIT_ERROR ","message":"limit"}}"#;
    assert!(limit_signal::anthropic(&retry_headers, mixed_case, NOW).is_some());
    for short in ["59", "60"] {
        retry_headers.insert(RETRY_AFTER, HeaderValue::from_str(short)?);
        assert!(limit_signal::anthropic(&retry_headers, body, NOW).is_none());
    }
    let unknown = limit_signal::anthropic(&HeaderMap::new(), body, NOW).ok_or("unknown reset")?;
    assert_eq!(unknown.resets_at_ms, None);
    assert_eq!(unknown.source, UsageLimitSource::Unknown);
    let allowed = headers(&[
        ("anthropic-ratelimit-unified-status", "allowed"),
        (
            "anthropic-ratelimit-unified-representative-claim",
            "seven_day",
        ),
        ("anthropic-ratelimit-unified-reset", "1700000300"),
    ])?;
    assert!(limit_signal::anthropic(&allowed, b"{}", NOW).is_none());
    Ok(())
}

#[test]
fn codex_typed_relative_absolute_header_and_missing_entitlement()
-> Result<(), Box<dyn std::error::Error>> {
    let relative = json!({"error":{"code":"usage_limit_reached","resets_in_seconds":90}});
    let limit = limit_signal::codex(None, &relative, NOW).ok_or("relative")?;
    assert_eq!(limit.resets_at_ms, Some(NOW + 90_000));
    assert_eq!(limit.source, UsageLimitSource::BodyTyped);
    let mut conflicting_retry = HeaderMap::new();
    conflicting_retry.insert(RETRY_AFTER, HeaderValue::from_static("1"));
    let typed = limit_signal::codex(Some(&conflicting_retry), &relative, NOW).ok_or("typed")?;
    assert_eq!(typed.resets_at_ms, Some(NOW + 90_000));
    assert_eq!(typed.source, UsageLimitSource::BodyTyped);
    let type_only = json!({"error":{"type":"usage_limit_reached","resets_in_seconds":90}});
    assert!(limit_signal::codex(None, &type_only, NOW).is_some());
    let mixed_case = json!({"error":{"code":" USAGE_LIMIT_REACHED ","resets_in_seconds":90}});
    assert!(limit_signal::codex(None, &mixed_case, NOW).is_some());
    let typed_type_with_generic_code = json!({"error":{"type":"usage_limit_reached","code":"rate_limit_exceeded","resets_in_seconds":90}});
    assert!(limit_signal::codex(None, &typed_type_with_generic_code, NOW).is_some());

    let relative_string =
        json!({"error":{"code":"usage_limit_reached","resets_in_seconds":" 90 "}});
    assert_eq!(
        limit_signal::codex(None, &relative_string, NOW)
            .ok_or("relative string")?
            .resets_at_ms,
        Some(NOW + 90_000)
    );

    let absolute = json!({"error":{"code":"usage_limit_reached","resets_at":1700000300}});
    assert_eq!(
        limit_signal::codex(None, &absolute, NOW)
            .ok_or("absolute")?
            .resets_at_ms,
        Some(NOW + 300_000)
    );
    let absolute_ms = json!({"error":{"code":"usage_limit_reached","resets_at":NOW + 300_000}});
    assert_eq!(
        limit_signal::codex(None, &absolute_ms, NOW)
            .ok_or("millisecond epoch")?
            .resets_at_ms,
        Some(NOW + 300_000)
    );

    let header_map = headers(&[
        ("x-codex-secondary-used-percent", " 100 "),
        ("x-codex-secondary-reset-after-seconds", " 120 "),
    ])?;
    let limit = limit_signal::codex(Some(&header_map), &json!({}), NOW).ok_or("header")?;
    assert_eq!(limit.window, "weekly");
    assert_eq!(limit.source, UsageLimitSource::Header);
    assert_eq!(limit.resets_at_ms, Some(NOW + 120_000));
    let other_window = headers(&[
        ("x-codex-primary-used-percent", "100"),
        ("x-codex-primary-window-minutes", "60"),
        ("x-codex-primary-reset-after-seconds", "120"),
        ("x-codex-credits-has-credits", "true"),
    ])?;
    let other = limit_signal::codex(Some(&other_window), &json!({}), NOW).ok_or("other window")?;
    assert_eq!(other.window, "other(codex_60m)");
    assert!(other.credit_offer);
    let absolute_headers = headers(&[
        ("x-codex-primary-used-percent", "100"),
        ("x-codex-primary-reset-at", "1700000300"),
    ])?;
    let limit =
        limit_signal::codex(Some(&absolute_headers), &json!({}), NOW).ok_or("absolute header")?;
    assert_eq!(limit.window, "session_5h");
    assert_eq!(limit.resets_at_ms, Some(NOW + 300_000));

    let conflicting = headers(&[
        ("x-codex-primary-used-percent", "100"),
        ("x-codex-primary-reset-after-seconds", "90"),
        ("x-codex-primary-reset-at", "1700003600"),
    ])?;
    let body = json!({"error":{"code":"usage_limit_reached","resets_at":1700003600}});
    let relative = limit_signal::codex(Some(&conflicting), &body, NOW).ok_or("relative header")?;
    assert_eq!(relative.resets_at_ms, Some(NOW + 90_000));
    assert_eq!(relative.source, UsageLimitSource::Header);
    let mut retry_only = HeaderMap::new();
    retry_only.insert(RETRY_AFTER, HeaderValue::from_static("120"));
    let relative = limit_signal::codex(Some(&retry_only), &body, NOW).ok_or("retry-after")?;
    assert_eq!(relative.resets_at_ms, Some(NOW + 120_000));
    assert_eq!(relative.source, UsageLimitSource::RetryAfter);

    assert!(
        limit_signal::codex(None, &json!({"error":{"code":"usage_not_included"}}), NOW).is_none()
    );
    assert!(
        limit_signal::codex(None, &json!({"error":{"type":" USAGE_NOT_INCLUDED "}}), NOW).is_none()
    );
    assert!(
        limit_signal::codex(
            None,
            &json!({"error":{"type":"usage_not_included","code":"usage_limit_reached"}}),
            NOW
        )
        .is_none()
    );
    assert!(
        limit_signal::codex(None, &json!({"error":{"code":"rate_limit_exceeded"}}), NOW).is_none()
    );
    for code in [
        "usage_limit_reach",
        "usage-limit-reached",
        "usage limit reached",
    ] {
        assert!(limit_signal::codex(None, &json!({"error":{"code":code}}), NOW).is_none());
    }
    let offer = json!({"error":{"code":"usage_limit_reached","resets_in_seconds":90,"eligible_promo":{"kind":"credit"}}});
    assert!(
        limit_signal::codex(None, &offer, NOW)
            .ok_or("credit offer")?
            .credit_offer
    );
    Ok(())
}

#[test]
fn absolute_resets_correct_date_skew_both_directions() -> Result<(), Box<dyn std::error::Error>> {
    let absolute = json!({"error":{"code":"usage_limit_reached","resets_at":1700000300}});
    for (date, expected) in [
        ("Tue, 14 Nov 2023 22:15:00 GMT", NOW + 200_000),
        ("Tue, 14 Nov 2023 22:11:40 GMT", NOW + 400_000),
    ] {
        let mut headers = HeaderMap::new();
        headers.insert(DATE, HeaderValue::from_str(date)?);
        let limit = limit_signal::codex(Some(&headers), &absolute, NOW).ok_or("limit")?;
        assert_eq!(limit.resets_at_ms, Some(expected));
    }
    Ok(())
}

#[test]
fn streaming_resets_keep_separate_header_and_error_receipt_clocks()
-> Result<(), Box<dyn std::error::Error>> {
    let absolute = json!({"error":{"code":"usage_limit_reached","resets_at":1700000300}});
    let frame_received = NOW + 100_000;
    for (date, expected) in [
        ("Tue, 14 Nov 2023 22:15:00 GMT", NOW + 200_000),
        ("Tue, 14 Nov 2023 22:11:40 GMT", NOW + 400_000),
    ] {
        let context = limit_signal::CodexStreamContext {
            headers: headers(&[("date", date)])?,
            received_at_ms: NOW,
        };
        assert_eq!(
            context
                .classify(&absolute, frame_received)
                .ok_or("expected classified stream limit")?
                .resets_at_ms,
            Some(expected),
            "the old Date must not restart its remaining delay at the error frame"
        );
        let relative = json!({"error":{"code":"usage_limit_reached","resets_in_seconds":30}});
        assert_eq!(
            context
                .classify(&relative, frame_received)
                .ok_or("expected classified stream limit")?
                .resets_at_ms,
            Some(frame_received + 30_000)
        );
    }
    let context = limit_signal::CodexStreamContext {
        headers: headers(&[
            ("x-codex-secondary-used-percent", "100"),
            ("x-codex-secondary-reset-after-seconds", "120"),
        ])?,
        received_at_ms: NOW,
    };
    let limit = context
        .classify(&absolute, frame_received)
        .ok_or("expected classified stream limit")?;
    assert_eq!(limit.resets_at_ms, Some(NOW + 120_000));
    assert_eq!(limit.source, UsageLimitSource::Header);
    assert_eq!(
        context
            .classify(&absolute, NOW + 150_000)
            .ok_or("expected classified stream limit")?
            .resets_at_ms,
        Some(NOW + 150_000),
        "an expired header deadline clamps to now rather than starting over"
    );
    Ok(())
}

#[test]
fn retry_after_http_date_uses_response_date_as_its_clock() -> Result<(), Box<dyn std::error::Error>>
{
    let body = br#"{"error":{"type":"rate_limit_error"}}"#;
    let headers = headers(&[
        ("date", "Tue, 14 Nov 2023 22:15:00 GMT"),
        ("retry-after", "Tue, 14 Nov 2023 22:17:00 GMT"),
    ])?;
    let limit = limit_signal::anthropic(&headers, body, NOW).ok_or("long relative wait")?;
    assert_eq!(limit.resets_at_ms, Some(NOW + 120_000));
    assert_eq!(limit.source, UsageLimitSource::RetryAfter);
    Ok(())
}

#[test]
fn past_reset_is_immediate_and_absurd_future_is_unknown() -> Result<(), Box<dyn std::error::Error>>
{
    let past = json!({"error":{"code":"usage_limit_reached","resets_in_seconds":0}});
    assert_eq!(
        limit_signal::codex(None, &past, NOW)
            .ok_or("past")?
            .resets_at_ms,
        Some(NOW)
    );
    let absolute = json!({"error":{"code":"usage_limit_reached","resets_at":1699999900}});
    assert_eq!(
        limit_signal::codex(None, &absolute, NOW)
            .ok_or("past body")?
            .resets_at_ms,
        Some(NOW)
    );
    let anthropic = headers(&[
        ("anthropic-ratelimit-unified-status", "rejected"),
        ("anthropic-ratelimit-unified-reset", "1699999900"),
    ])?;
    assert_eq!(
        limit_signal::anthropic(&anthropic, b"{}", NOW)
            .ok_or("past unified")?
            .resets_at_ms,
        Some(NOW)
    );
    let codex = headers(&[
        ("x-codex-primary-used-percent", "100"),
        ("x-codex-primary-reset-at", "1699999900"),
    ])?;
    assert_eq!(
        limit_signal::codex(Some(&codex), &json!({}), NOW)
            .ok_or("past header")?
            .resets_at_ms,
        Some(NOW)
    );
    let future = json!({"error":{"code":"usage_limit_reached","resets_in_seconds":32 * 86400}});
    let limit = limit_signal::codex(None, &future, NOW).ok_or("future")?;
    assert_eq!(limit.resets_at_ms, None);
    assert_eq!(limit.source, UsageLimitSource::Unknown);
    Ok(())
}

#[test]
fn strict_prose_reset_accepts_explicit_phrases_only() {
    assert_eq!(
        limit_signal::message_reset_ms("Usage reached. Try again in 25 minutes.", NOW),
        Some(NOW + 1_500_000)
    );
    assert_eq!(
        limit_signal::message_reset_ms("resets at 2023-11-14T22:18:20Z", NOW),
        Some(NOW + 300_000)
    );
    assert_eq!(
        limit_signal::message_reset_ms("Quota ReSeTs\tAT\n2023-11-14T22:18:20Z.", NOW),
        Some(NOW + 300_000)
    );
    assert_eq!(
        limit_signal::message_reset_ms("Please TRY\tAGAIN\nIN 2h.", NOW),
        Some(NOW + 7_200_000)
    );
    assert_eq!(
        limit_signal::message_reset_ms("try again in 2 hours", NOW),
        Some(NOW + 7_200_000)
    );
    assert_eq!(
        limit_signal::message_reset_ms("rate limit 25 minutes", NOW),
        None
    );
    assert_eq!(
        limit_signal::message_reset_ms("try again in many minutes", NOW),
        None
    );
    assert_eq!(
        limit_signal::message_reset_ms("try again in 32 days", NOW),
        None
    );
    assert_eq!(
        limit_signal::message_reset_ms("the chart resets atlas 2023-11-14T22:18:20Z", NOW),
        None
    );
}

#[test]
fn streaming_header_reset_fills_missing_body_fields_but_preserves_typed_reset_and_non_limits()
-> Result<(), Box<dyn std::error::Error>> {
    let header = crate::UsageLimitInfo {
        window: "weekly".into(),
        resets_at_ms: Some(NOW + 5_000),
        source: UsageLimitSource::Header,
        credit_offer: true,
    };
    let plain = crate::ProviderError::new(crate::ProviderErrorKind::RateLimited, "rate limit");
    let filled = limit_signal::with_header_fallback(plain, Some(&header));
    assert_eq!(filled.usage_limit, Some(header.clone()));
    assert_eq!(filled.presentation.reset_at_ms, header.resets_at_ms);
    let typed = crate::UsageLimitInfo {
        window: "unknown".into(),
        resets_at_ms: Some(NOW + 2_000),
        source: UsageLimitSource::BodyTyped,
        credit_offer: false,
    };
    let filled = limit_signal::with_header_fallback(
        crate::ProviderError::new(crate::ProviderErrorKind::RateLimited, "limit")
            .with_usage_limit(Some(typed)),
        Some(&header),
    );
    let limit = filled.usage_limit.ok_or("limit")?;
    assert_eq!(limit.resets_at_ms, Some(NOW + 2_000));
    assert_eq!(limit.source, UsageLimitSource::BodyTyped);
    assert_eq!(limit.window, "weekly");
    assert!(limit.credit_offer);
    for kind in [
        crate::ProviderErrorKind::Authentication,
        crate::ProviderErrorKind::Overloaded,
        crate::ProviderErrorKind::QuotaExhausted,
    ] {
        let original = crate::ProviderError::new(kind, "not a timed limit");
        assert_eq!(
            limit_signal::with_header_fallback(original.clone(), Some(&header)),
            original
        );
    }
    Ok(())
}

#[test]
fn invalid_generic_anthropic_reset_still_uses_valid_claim_specific_reset()
-> Result<(), Box<dyn std::error::Error>> {
    let headers = headers(&[
        ("anthropic-ratelimit-unified-status", "rejected"),
        (
            "anthropic-ratelimit-unified-representative-claim",
            "seven_day",
        ),
        ("anthropic-ratelimit-unified-reset", "invalid"),
        ("anthropic-ratelimit-unified-7d-reset", "1700000005"),
    ])?;
    let limit = limit_signal::anthropic(&headers, b"{}", NOW).ok_or("window")?;
    assert_eq!(limit.resets_at_ms, Some(NOW + 5_000));
    assert_eq!(limit.source, UsageLimitSource::Header);
    Ok(())
}

#[test]
fn anthropic_available_quota_does_not_promote_transient_rate_error()
-> Result<(), Box<dyn std::error::Error>> {
    let body = br#"{"error":{"type":"rate_limit_error"}}"#;
    for status in ["allowed", " ALLOWED_WARNING "] {
        let mut response = headers(&[
            ("anthropic-ratelimit-unified-status", status),
            (
                "anthropic-ratelimit-unified-representative-claim",
                "seven_day",
            ),
            ("anthropic-ratelimit-unified-reset", "1700000300"),
        ])?;
        assert!(limit_signal::anthropic(&response, body, NOW).is_none());
        response.insert(RETRY_AFTER, HeaderValue::from_static("5"));
        assert!(limit_signal::anthropic(&response, body, NOW).is_none());
    }
    Ok(())
}

#[test]
fn anthropic_specific_rejection_uses_its_own_reset_not_an_available_window()
-> Result<(), Box<dyn std::error::Error>> {
    let response = headers(&[
        ("anthropic-ratelimit-unified-status", "allowed"),
        (
            "anthropic-ratelimit-unified-representative-claim",
            "five_hour",
        ),
        ("anthropic-ratelimit-unified-reset", "1700000900"),
        ("anthropic-ratelimit-unified-7d_sonnet-status", "rejected"),
        ("anthropic-ratelimit-unified-7d_sonnet-reset", "1700000300"),
    ])?;
    let limit = limit_signal::anthropic(&response, b"{}", NOW).ok_or("declared window")?;
    assert_eq!(limit.window, "weekly_sonnet");
    assert_eq!(limit.resets_at_ms, Some(NOW + 300_000));
    assert_eq!(limit.source, UsageLimitSource::Header);
    for (tag, window) in [("5h", "session_5h"), ("7d", "weekly")] {
        let status_name = format!("anthropic-ratelimit-unified-{tag}-status");
        let reset_name = format!("anthropic-ratelimit-unified-{tag}-reset");
        let response = headers(&[(&status_name, "rejected"), (&reset_name, "1700000300")])?;
        let limit = limit_signal::anthropic(&response, b"{}", NOW).ok_or("header-only limit")?;
        assert_eq!(limit.window, window);
        assert_eq!(limit.resets_at_ms, Some(NOW + 300_000));
    }
    Ok(())
}

#[test]
fn anthropic_underscore_model_header_and_absurd_generic_reset_fallback()
-> Result<(), Box<dyn std::error::Error>> {
    let response = headers(&[
        ("anthropic-ratelimit-unified-status", "rejected"),
        (
            "anthropic-ratelimit-unified-representative-claim",
            "seven_day_sonnet",
        ),
        ("anthropic-ratelimit-unified-reset", "2700000000"),
        ("anthropic-ratelimit-unified-7d_sonnet-reset", "1700000300"),
    ])?;
    let limit = limit_signal::anthropic(&response, b"{}", NOW).ok_or("specific valid reset")?;
    assert_eq!(limit.window, "weekly_sonnet");
    assert_eq!(limit.resets_at_ms, Some(NOW + 300_000));
    Ok(())
}

#[test]
fn anthropic_allowed_overage_is_an_information_only_offer() -> Result<(), Box<dyn std::error::Error>>
{
    for status in ["allowed", " ALLOWED_WARNING "] {
        let response = headers(&[
            ("anthropic-ratelimit-unified-status", "rejected"),
            ("anthropic-ratelimit-unified-overage-status", status),
        ])?;
        let limit = limit_signal::anthropic(&response, b"{}", NOW).ok_or("quota limit")?;
        assert!(limit.credit_offer);
        assert_eq!(limit.resets_at_ms, None);
    }
    Ok(())
}

#[test]
fn codex_named_meter_windows_keep_their_own_reset_and_namespace()
-> Result<(), Box<dyn std::error::Error>> {
    for (kind, minutes) in [("primary", "60"), ("secondary", "10080")] {
        let used_name = format!("x-codex-bengalfox-{kind}-used-percent");
        let minutes_name = format!("x-codex-bengalfox-{kind}-window-minutes");
        let reset_name = format!("x-codex-bengalfox-{kind}-reset-at");
        let response = headers(&[
            ("x-codex-primary-used-percent", "20"),
            ("x-codex-primary-reset-at", "1700000900"),
            (&used_name, "100"),
            (&minutes_name, minutes),
            (&reset_name, "1700000300"),
        ])?;
        let limit = limit_signal::codex(Some(&response), &serde_json::json!({}), NOW)
            .ok_or("declared named meter")?;
        assert_eq!(limit.window, format!("other(codex_bengalfox_{minutes}m)"));
        assert_eq!(limit.resets_at_ms, Some(NOW + 300_000));
        assert_eq!(limit.source, UsageLimitSource::Header);
    }
    Ok(())
}

#[test]
fn codex_multiple_exhausted_windows_use_the_latest_known_reset()
-> Result<(), Box<dyn std::error::Error>> {
    let response = headers(&[
        ("x-codex-secondary-used-percent", "100"),
        ("x-codex-secondary-window-minutes", "10080"),
        ("x-codex-secondary-reset-at", "1700000300"),
        ("x-codex-primary-used-percent", "100"),
        ("x-codex-primary-window-minutes", "300"),
        ("x-codex-primary-reset-at", "1700000600"),
    ])?;
    let limit = limit_signal::codex(Some(&response), &serde_json::json!({}), NOW)
        .ok_or("overlapping exhausted windows")?;
    assert_eq!(limit.window, "session_5h");
    assert_eq!(limit.resets_at_ms, Some(NOW + 600_000));
    Ok(())
}

#[test]
fn codex_named_meter_without_valid_duration_does_not_invent_a_five_hour_window()
-> Result<(), Box<dyn std::error::Error>> {
    for minutes in [None, Some("0"), Some("44641"), Some("invalid")] {
        let mut response = headers(&[
            ("x-codex-bengalfox-primary-used-percent", "100"),
            ("x-codex-bengalfox-primary-reset-at", "1700000300"),
        ])?;
        if let Some(minutes) = minutes {
            response.insert(
                "x-codex-bengalfox-primary-window-minutes",
                HeaderValue::from_str(minutes)?,
            );
        }
        let limit = limit_signal::codex(Some(&response), &serde_json::json!({}), NOW)
            .ok_or("declared named quota")?;
        assert_eq!(limit.window, "other(codex_bengalfox_primary)");
        assert_eq!(limit.resets_at_ms, Some(NOW + 300_000));
    }
    Ok(())
}

#[test]
fn codex_named_meter_requires_finite_exhausted_usage_and_the_codex_namespace()
-> Result<(), Box<dyn std::error::Error>> {
    for used in ["99.9", "NaN", "inf", "-inf", ""] {
        let response = headers(&[
            ("x-codex-bengalfox-primary-used-percent", used),
            ("x-codex-bengalfox-primary-reset-at", "1700000300"),
        ])?;
        assert!(limit_signal::codex(Some(&response), &serde_json::json!({}), NOW).is_none());
    }
    for name in [
        "x-other-primary-used-percent",
        "x-codex-bengalfox-used-percent",
    ] {
        let response = headers(&[(name, "100")])?;
        assert!(limit_signal::codex(Some(&response), &serde_json::json!({}), NOW).is_none());
    }
    Ok(())
}

#[test]
fn prose_fallback_corrects_date_without_publishing_context_or_stealing_typed_priority()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::{ProviderError, ProviderErrorKind};
    for (date, expected) in [
        ("Tue, 14 Nov 2023 22:15:00 GMT", NOW + 200_000),
        ("Tue, 14 Nov 2023 22:11:40 GMT", NOW + 400_000),
    ] {
        let headers = headers(&[("date", date)])?;
        let original = ProviderError::new(ProviderErrorKind::RateLimited, "usage reached")
            .with_provider_detail("resets at 2023-11-14T22:18:20Z");
        let error =
            limit_signal::with_message_fallback(original.clone(), &headers, NOW, NOW + 100_000);
        assert_eq!(
            error.usage_limit_message_reset_ms(NOW + 150_000),
            Some(expected)
        );
        assert_eq!(
            error
                .shareable()
                .usage_limit_message_reset_ms(NOW + 150_000),
            None
        );
        assert!(
            error.usage_limit.is_none(),
            "prose alone must not classify a quota window"
        );
        assert_eq!(
            serde_json::to_value(error.shareable())?,
            serde_json::to_value(original.shareable())?
        );
        let both = ProviderError::new(ProviderErrorKind::RateLimited, "usage reached")
            .with_provider_detail("resets at 2023-11-14T22:18:20Z; try again in 2 minutes");
        let error = limit_signal::with_message_fallback(both, &headers, NOW, NOW + 100_000);
        assert_eq!(
            error.usage_limit_message_reset_ms(NOW + 130_000),
            Some(NOW + 220_000)
        );
        let invalid_relative = ProviderError::new(ProviderErrorKind::RateLimited, "usage reached")
            .with_provider_detail("resets at 2023-11-14T22:18:20Z; try again in 32 days");
        let error =
            limit_signal::with_message_fallback(invalid_relative, &headers, NOW, NOW + 100_000);
        assert_eq!(
            error.usage_limit_message_reset_ms(NOW + 150_000),
            Some(expected)
        );
        let relative = ProviderError::new(ProviderErrorKind::RateLimited, "usage reached")
            .with_provider_detail("try again in 2 minutes");
        let error = limit_signal::with_message_fallback(relative, &headers, NOW, NOW + 100_000);
        assert_eq!(
            error.usage_limit_message_reset_ms(NOW + 130_000),
            Some(NOW + 220_000)
        );
    }
    let old_server_date = httpdate::fmt_http_date(
        std::time::UNIX_EPOCH + std::time::Duration::from_millis(NOW - 40 * 86_400_000),
    );
    let original = ProviderError::new(ProviderErrorKind::RateLimited, "usage reached")
        .with_provider_detail("resets at 2023-11-14T22:18:20Z");
    let error = limit_signal::with_message_fallback(
        original,
        &headers(&[("date", &old_server_date)])?,
        NOW,
        NOW,
    );
    assert_eq!(
        error.usage_limit_message_reset_ms(NOW),
        None,
        "an absurd adjusted reset must not be reinterpreted without its Date"
    );
    Ok(())
}

#[test]
fn codex_empty_named_meter_is_not_a_quota_declaration() -> Result<(), Box<dyn std::error::Error>> {
    let malformed = headers(&[
        ("x-codex--primary-used-percent", "100"),
        ("x-codex--primary-window-minutes", "300"),
        ("x-codex--primary-reset-after-seconds", "30"),
    ])?;
    let transient = json!({"error":{"code":"rate_limit_exceeded"}});
    assert!(limit_signal::codex(Some(&malformed), &transient, NOW).is_none());

    let explicit = json!({"error":{"code":"usage_limit_reached","resets_in_seconds":90}});
    let limit = limit_signal::codex(Some(&malformed), &explicit, NOW).ok_or("typed body limit")?;
    assert_eq!(limit.window, "unknown");
    assert_eq!(limit.resets_at_ms, Some(NOW + 90_000));
    assert_eq!(limit.source, UsageLimitSource::BodyTyped);
    Ok(())
}

#[test]
fn codex_stream_debug_never_exposes_response_headers() -> Result<(), Box<dyn std::error::Error>> {
    let context = limit_signal::CodexStreamContext {
        headers: headers(&[("set-cookie", "synthetic-private-header-canary")])?,
        received_at_ms: NOW,
    };
    let debug = format!("{context:?}");
    assert!(!debug.contains("synthetic-private-header-canary"));
    assert!(!debug.contains("set-cookie"));
    Ok(())
}
