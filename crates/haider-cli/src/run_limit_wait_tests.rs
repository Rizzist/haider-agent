use super::*;

#[test]
fn limit_wait_bound_accepts_weekly_durations_without_a_default_cap() {
    assert_eq!(parse_limit_wait_duration_ms("2w"), Ok(1_209_600_000));
    assert_eq!(parse_limit_wait_duration_ms("31d"), Ok(2_678_400_000));
    assert!(parse_limit_wait_duration_ms("0h").is_err());
    assert!(parse_limit_wait_duration_ms("18446744073709551615w").is_err());
    assert_eq!(format_wait_countdown(90_001), "1m 31s");
    let reset = format_local_reset_at(1_700_000_300_000);
    assert!(reset.contains("UTC"));
    assert!(!reset.contains("1700000300000"));
}
