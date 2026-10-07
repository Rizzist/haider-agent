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

#[test]
#[allow(clippy::expect_used)]
fn print_usage_notices_show_reset_truth_credit_and_resume_without_polluting_machine_output() {
    for (source, until_ms, estimated) in [
        ("body_typed", Some(1_700_000_300_000_u64), false),
        ("header", Some(1_700_000_300_000), false),
        ("retry_after", Some(1_700_000_300_000), true),
        ("usage_meter", Some(1_700_000_300_000), true),
        ("message_parse", Some(1_700_000_300_000), true),
        ("unknown", Some(1_700_000_300_000), true),
        ("unknown", None, false),
    ] {
        for credit_offer in [false, true] {
            for output in [RunOutput::Print, RunOutput::Json, RunOutput::Jsonl] {
                let (sender, receiver) = mpsc::channel(2);
                for (seq, payload) in [
                    (
                        1,
                        serde_json::json!({"type":"run_parked","until_ms":until_ms,"window":"weekly","provider":"synthetic","account":"fixture","source":source,"credit_offer":credit_offer}),
                    ),
                    (
                        2,
                        serde_json::json!({"type":"run_resumed","cause":"reset","until_ms":until_ms,"window":"weekly","provider":"synthetic","account":"fixture","source":source}),
                    ),
                ] {
                    let envelope = serde_json::from_value(serde_json::json!({
                        "schema_version":1,"event_id":format!("usage-{seq}"),"seq":seq,
                        "session_id":"usage-fixture","run_id":"usage-run","device_id":"test-device",
                        "authority_epoch":1,"worker_generation":1,"committed_at_ms":1,
                        "render":{"ui":true,"durable":true,"prompt":"omit"},"payload":payload,
                    }))
                    .expect("envelope");
                    sender
                        .try_send(HeadlessEvent::Envelope(Box::new(envelope)))
                        .expect("enqueue");
                }
                drop(sender);
                let mut stdout = Vec::new();
                let mut stderr = Vec::new();
                adapt_events_to(output, receiver, &mut stdout, &mut stderr).expect("render");
                let stderr = String::from_utf8(stderr).expect("stderr");
                if output == RunOutput::Print {
                    assert!(stdout.is_empty());
                    assert!(stderr.contains("waiting for weekly on synthetic/fixture"));
                    assert!(stderr.contains("Ctrl-C cancels"));
                    assert!(stderr.contains("usage wait ended (Reset); resuming"));
                    assert_eq!(stderr.contains("(estimated)"), estimated);
                    assert_eq!(stderr.contains("credit available in /usage"), credit_offer);
                    assert_eq!(stderr.contains("approval is required"), credit_offer);
                    if until_ms.is_some() {
                        assert!(
                            stderr.contains("reset at ")
                                && stderr.contains("UTC")
                                && stderr.contains(" remaining")
                        );
                    } else {
                        assert!(stderr.contains("reset time unknown; probing again soon"));
                    }
                } else {
                    assert!(
                        stderr.is_empty(),
                        "machine output gained usage prose: {stderr}"
                    );
                    if output == RunOutput::Jsonl {
                        for line in String::from_utf8(stdout).expect("stdout").lines() {
                            serde_json::from_str::<serde_json::Value>(line).expect("JSONL record");
                        }
                    }
                }
            }
        }
    }
}
