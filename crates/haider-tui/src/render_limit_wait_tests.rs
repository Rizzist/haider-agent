use super::{cells, usage_limit_waiting_line};
use haider_protocol::state::{LimitResetSource, WaitReason};

#[test]
fn usage_limit_notice_fits_small_and_large_terminals_and_ticks() {
    let now_ms = 1_700_000_000_000;
    let reason = WaitReason::UsageLimit {
        until_ms: Some(now_ms + 65_000),
        window: "weekly_opus".into(),
        provider: "anthropic".into(),
        account: "account-1".into(),
        source: LimitResetSource::UsageMeter,
        credit_offer: true,
    };
    let first = usage_limit_waiting_line(&reason, now_ms, 78);
    let second = usage_limit_waiting_line(&reason, now_ms + 3_000, 78);
    assert_ne!(first, second, "the displayed countdown must tick");
    for notice in [&first, &second] {
        let rows = notice.lines().collect::<Vec<_>>();
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().all(|row| cells(row) <= 78));
        assert!(notice.contains("anthropic/account-1 weekly_opus"));
        assert!(notice.contains("reset "));
        assert!(notice.contains(" est."));
        assert!(!notice.contains("credit /usage"));
        assert!(notice.contains("Esc stop · /model /accounts"));
    }
    let wide = usage_limit_waiting_line(&reason, now_ms, 116);
    assert!(wide.lines().all(|row| cells(row) <= 116));
    assert!(wide.contains("anthropic/account-1 weekly_opus"));
}

#[test]
fn unknown_reset_remains_text_only_with_cancel_and_switch_hints() {
    let reason = WaitReason::UsageLimit {
        until_ms: None,
        window: "weekly".into(),
        provider: "haider-code".into(),
        account: "account-2".into(),
        source: LimitResetSource::Unknown,
        credit_offer: false,
    };
    let notice = usage_limit_waiting_line(&reason, 1_700_000_000_000, 78);
    assert!(notice.contains("reset time unknown"));
    assert!(notice.contains("re-probing for reset"));
    assert!(notice.contains("Esc stop · /model /accounts"));
    assert!(notice.lines().all(|row| cells(row) <= 78));
}

#[test]
fn long_alias_and_provider_keep_window_reset_and_actions_visible_at_eighty_columns() {
    let now_ms = 1_700_000_000_000;
    let reason = WaitReason::UsageLimit {
        until_ms: Some(now_ms + 3_600_000),
        window: "weekly_opus".into(),
        provider: "anthropic-oauth-subscription-account".into(),
        account: "team-primary-backup-name-with-very-long-identity".into(),
        source: LimitResetSource::Header,
        credit_offer: false,
    };
    let notice = usage_limit_waiting_line(&reason, now_ms, 78);
    assert!(notice.lines().all(|row| cells(row) <= 78));
    assert!(notice.contains("weekly_opus · reset "));
    assert!(notice.contains("team-primary"));
    assert!(notice.contains("Esc stop · /model /accounts"));
    assert!(
        notice.contains('…'),
        "the identity should visibly abbreviate"
    );
}

#[test]
fn long_window_and_provider_cannot_hide_the_account_alias() {
    let now_ms = 1_700_000_000_000;
    for until_ms in [None, Some(now_ms + 31 * 86_400_000)] {
        let reason = WaitReason::UsageLimit {
            until_ms,
            window: format!("other({})", "weekly-relay-".repeat(8)),
            provider: format!("vendor-{}", "provider-".repeat(12)),
            account: format!("limited-{}", "account-".repeat(12)),
            source: LimitResetSource::MessageParse,
            credit_offer: true,
        };
        let notice = usage_limit_waiting_line(&reason, now_ms, 78);
        assert!(notice.lines().all(|row| cells(row) <= 78));
        assert!(notice.contains("vendor-"));
        assert!(notice.contains("/limited-"));
        assert!(notice.contains("other("));
        assert!(!notice.contains("credit /usage"));
        assert!(notice.contains("Esc stop · /model /accounts"));
    }
}

#[test]
fn short_alias_keeps_a_provider_name_that_fits() {
    let now_ms = 1_700_000_000_000;
    let reason = WaitReason::UsageLimit {
        until_ms: Some(now_ms + 60_000),
        window: "weekly".into(),
        provider: "anthropic-subscription-provider".into(),
        account: "a".into(),
        source: LimitResetSource::Header,
        credit_offer: false,
    };
    let notice = usage_limit_waiting_line(&reason, now_ms, 78);
    assert!(notice.lines().all(|row| cells(row) <= 78));
    assert!(notice.contains("anthropic-subscription-provider/a weekly"));
    assert!(!notice.contains('…'));
}

#[test]
fn short_identities_keep_a_window_tag_that_fits() {
    let now_ms = 1_700_000_000_000;
    let reason = WaitReason::UsageLimit {
        until_ms: Some(now_ms + 60_000),
        window: "other(relay_scope_with_a_long_name_that_fits)".into(),
        provider: "p".into(),
        account: "a".into(),
        source: LimitResetSource::Header,
        credit_offer: false,
    };
    let notice = usage_limit_waiting_line(&reason, now_ms, 78);
    assert!(notice.lines().all(|row| cells(row) <= 78));
    assert!(notice.contains("p/a other(relay_scope_with_a_long_name_that_fits)"));
    assert!(!notice.contains('…'));
}

#[test]
fn unicode_alias_clips_on_grapheme_boundaries() {
    let reason = WaitReason::UsageLimit {
        until_ms: Some(1_700_000_100_000),
        window: "session_5h".into(),
        provider: "anthropic".into(),
        account: "👩🏽‍💻".repeat(24),
        source: LimitResetSource::BodyTyped,
        credit_offer: false,
    };
    let notice = usage_limit_waiting_line(&reason, 1_700_000_000_000, 78);
    assert!(notice.lines().all(|row| cells(row) <= 78));
    assert!(notice.contains("session_5h · reset "));
    assert!(notice.contains('…'));
    assert!(!notice.contains('�'));
}

#[test]
fn preflight_reset_with_unknown_provenance_is_visibly_estimated() {
    let now_ms = 1_700_000_000_000;
    let reason = WaitReason::UsageLimit {
        until_ms: Some(now_ms + 60_000),
        window: "weekly".into(),
        provider: "anthropic".into(),
        account: "limited-account".into(),
        source: LimitResetSource::Unknown,
        credit_offer: false,
    };
    let notice = usage_limit_waiting_line(&reason, now_ms, 78);
    assert!(notice.contains(" est."));
    assert!(notice.lines().all(|row| cells(row) <= 78));
}
