use haider_protocol::EventPayload;
use haider_protocol::credential::CredentialStatus;
use haider_protocol::state::{
    LimitResetSource, RunParkedV1, RunResumeCauseV1, RunResumedV1, RunState, WaitReason,
    limit_wait_jitter_ms,
};

#[test]
fn usage_limit_state_and_lifecycle_events_are_typed_and_alias_only() -> Result<(), serde_json::Error>
{
    let parked = RunParkedV1 {
        until_ms: Some(1_700_000_300_000),
        window: "weekly_opus".into(),
        provider: "anthropic-oauth".into(),
        account: "work-claude".into(),
        model: None,
        source: LimitResetSource::Header,
        credit_offer: true,
    };
    let event = EventPayload::RunParked(parked.clone());
    let wire = serde_json::to_value(&event)?;
    assert_eq!(wire["type"], "run_parked");
    assert_eq!(wire["account"], "work-claude");
    assert_eq!(serde_json::from_value::<EventPayload>(wire)?, event);

    let state = RunState::Waiting {
        reason: WaitReason::UsageLimit {
            until_ms: parked.until_ms,
            window: parked.window.clone(),
            provider: parked.provider.clone(),
            account: parked.account.clone(),
            source: parked.source,
            credit_offer: parked.credit_offer,
        },
    };
    assert!(state.is_parked());
    assert!(!state.is_terminal());
    assert_eq!(
        serde_json::from_value::<RunState>(serde_json::to_value(&state)?)?,
        state
    );

    let resumed = EventPayload::RunResumed(RunResumedV1 {
        cause: RunResumeCauseV1::Reset,
        until_ms: parked.until_ms,
        window: parked.window,
        source: parked.source,
        provider: parked.provider,
        account: parked.account,
    });
    let resumed_wire = serde_json::to_value(&resumed)?;
    assert_eq!(resumed_wire["until_ms"], 1_700_000_300_000_u64);
    assert_eq!(resumed_wire["window"], "weekly_opus");
    assert_eq!(resumed_wire["source"], "header");
    assert_eq!(resumed_wire["account"], "work-claude");
    assert_eq!(
        serde_json::from_value::<EventPayload>(serde_json::to_value(&resumed)?)?,
        resumed
    );
    Ok(())
}

#[test]
fn unknown_reset_is_visible_and_nonterminal() -> Result<(), serde_json::Error> {
    let state = RunState::Waiting {
        reason: WaitReason::UsageLimit {
            until_ms: None,
            window: "unknown".into(),
            provider: "openai-oauth".into(),
            account: "primary".into(),
            source: LimitResetSource::Unknown,
            credit_offer: false,
        },
    };
    assert!(!state.is_terminal());
    let wire = serde_json::to_value(state)?;
    assert_eq!(wire["reason"]["reason"], "usage_limit");
    assert!(wire["reason"]["until_ms"].is_null());
    Ok(())
}

#[test]
fn coincident_resets_have_stable_per_run_jitter() {
    let a = haider_protocol::ids::RunId::new("park-a");
    let b = haider_protocol::ids::RunId::new("park-b");
    assert!(limit_wait_jitter_ms(&a) <= 500);
    assert!(limit_wait_jitter_ms(&b) <= 500);
    assert_eq!(
        limit_wait_jitter_ms(&a),
        limit_wait_jitter_ms(&haider_protocol::ids::RunId::new("park-a"))
    );
    let offsets = (0..16)
        .map(|n| limit_wait_jitter_ms(&haider_protocol::ids::RunId::new(format!("park-{n}"))))
        .collect::<std::collections::HashSet<_>>();
    assert!(offsets.len() > 1, "coincident resets spread across run ids");
}

#[test]
fn limited_credential_window_is_additive_to_old_snapshots() -> Result<(), serde_json::Error> {
    let old: CredentialStatus = serde_json::from_value(serde_json::json!({
        "status": "limited", "until_ms": 1_700_000_300_000_u64
    }))?;
    assert_eq!(
        old,
        CredentialStatus::Limited {
            until_ms: 1_700_000_300_000,
            window: None,
            reset_unknown: false,
            additional_windows: Vec::new(),
        }
    );
    let new = CredentialStatus::Limited {
        until_ms: 1_700_000_300_000,
        window: Some("weekly_opus".to_owned()),
        reset_unknown: false,
        additional_windows: Vec::new(),
    };
    let wire = serde_json::to_value(&new)?;
    assert_eq!(wire["window"], "weekly_opus");
    assert!(wire.get("reset_unknown").is_none());
    assert!(wire.get("additional_windows").is_none());
    assert_eq!(serde_json::from_value::<CredentialStatus>(wire)?, new);
    let unknown = CredentialStatus::Limited {
        until_ms: 1_700_000_060_000,
        window: Some("weekly".to_owned()),
        reset_unknown: true,
        additional_windows: Vec::new(),
    };
    assert_eq!(serde_json::to_value(&unknown)?["reset_unknown"], true);
    Ok(())
}

#[test]
fn direct_agent_receipts_keep_frozen_wait_state_and_raw_events_keep_usage_details()
-> Result<(), serde_json::Error> {
    use haider_protocol::agent::{AgentMessageDelivery, AgentMessageReceipt};
    use haider_protocol::ids::{AgentId, RunId};
    use serde::Deserialize;
    #[derive(Debug, PartialEq, Deserialize)]
    #[serde(tag = "state", rename_all = "snake_case")]
    enum N1State {
        Waiting { reason: N1Reason },
    }
    #[derive(Debug, PartialEq, Deserialize)]
    #[serde(tag = "reason", rename_all = "snake_case")]
    enum N1Reason {
        RateLimit,
    }
    #[derive(Deserialize)]
    struct N1Receipt {
        child_run_state: N1State,
    }

    for until_ms in [None, Some(1_700_000_300_000)] {
        let detailed = RunState::Waiting {
            reason: WaitReason::UsageLimit {
                until_ms,
                window: "weekly".into(),
                provider: "openai-oauth".into(),
                account: "synthetic-alias".into(),
                source: LimitResetSource::Header,
                credit_offer: true,
            },
        };
        let raw = serde_json::to_value(&detailed)?;
        assert_eq!(raw["reason"]["reason"], "usage_limit");
        assert!(
            serde_json::from_value::<N1State>(raw).is_err(),
            "N-1 is genuinely closed"
        );
        let receipt = AgentMessageReceipt {
            agent: AgentId::new("child"),
            delivery: AgentMessageDelivery::DeliveredSteer,
            child_run_id: RunId::new("child-run"),
            child_run_state: detailed,
        };
        let wire = serde_json::to_value(&receipt)?;
        let old: N1Receipt = serde_json::from_value(wire.clone())?;
        assert_eq!(
            old.child_run_state,
            N1State::Waiting {
                reason: N1Reason::RateLimit
            }
        );
        let new: AgentMessageReceipt = serde_json::from_value(wire)?;
        assert_eq!(
            new.child_run_state,
            RunState::Waiting {
                reason: WaitReason::RateLimit
            }
        );
        assert!(!new.child_run_state.is_terminal());
    }
    let retrying = AgentMessageReceipt {
        agent: AgentId::new("child"),
        delivery: AgentMessageDelivery::DeliveredSteer,
        child_run_id: RunId::new("child-run"),
        child_run_state: RunState::Retrying {
            attempt: 2,
            max: 4,
            delay_ms: 500,
            reason: WaitReason::UsageLimit {
                until_ms: None,
                window: "unknown".into(),
                provider: "fake".into(),
                account: "alias".into(),
                source: LimitResetSource::Unknown,
                credit_offer: false,
            },
        },
    };
    assert_eq!(
        serde_json::to_value(retrying)?["child_run_state"],
        serde_json::json!({"state":"retrying","attempt":2,"max":4,"delay_ms":500,
                          "reason":{"reason":"rate_limit"}})
    );
    for state in [
        RunState::Streaming,
        RunState::Done,
        RunState::Cancelled,
        RunState::Waiting {
            reason: WaitReason::RateLimit,
        },
    ] {
        let receipt = AgentMessageReceipt {
            agent: AgentId::new("child"),
            delivery: AgentMessageDelivery::DeliveredSteer,
            child_run_id: RunId::new("child-run"),
            child_run_state: state.clone(),
        };
        let wire = serde_json::to_value(receipt)?;
        assert_eq!(wire["child_run_state"], serde_json::to_value(state)?);
    }
    Ok(())
}

#[test]
fn future_reset_sources_keep_typed_waits_and_raw_data_without_inventing_authority()
-> Result<(), serde_json::Error> {
    for (name, expected) in [
        ("header", LimitResetSource::Header),
        ("body_typed", LimitResetSource::BodyTyped),
        ("retry_after", LimitResetSource::RetryAfter),
        ("message_parse", LimitResetSource::MessageParse),
        ("usage_meter", LimitResetSource::UsageMeter),
        ("unknown", LimitResetSource::Unknown),
    ] {
        assert_eq!(
            serde_json::from_value::<LimitResetSource>(serde_json::json!(name))?,
            expected
        );
        assert_eq!(serde_json::to_value(expected)?, serde_json::json!(name));
    }
    for name in ["future_source", "HEADER", "", "future-source-v2"] {
        let payload = haider_protocol::envelope::RawPayload::from(serde_json::json!({
            "type":"run_parked", "until_ms":1_700_000_300_000_u64,
            "window":"weekly", "provider":"provider", "account":"account-alias", "source":name
        }));
        let EventPayload::RunParked(parked) = payload.decode_event()? else {
            panic!("parked payload must remain typed");
        };
        assert_eq!(parked.source, LimitResetSource::Unknown);
        assert_eq!(parked.until_ms, Some(1_700_000_300_000));
        assert!(!parked.credit_offer);
        assert_eq!(
            payload.to_json_value()["source"],
            name,
            "raw source must be preserved"
        );
        let wait: WaitReason = serde_json::from_value(serde_json::json!({
            "reason":"usage_limit", "until_ms":1_700_000_300_000_u64,
            "window":"weekly", "provider":"provider", "account":"account-alias", "source":name
        }))?;
        assert!(matches!(
            wait,
            WaitReason::UsageLimit {
                source: LimitResetSource::Unknown,
                credit_offer: false,
                ..
            }
        ));
    }
    for invalid in [
        serde_json::Value::Null,
        serde_json::json!(false),
        serde_json::json!(1),
        serde_json::json!({}),
        serde_json::json!([]),
    ] {
        assert!(
            serde_json::from_value::<LimitResetSource>(invalid).is_err(),
            "malformed scalar shape remains invalid"
        );
    }
    Ok(())
}
#[test]
fn quota_catalog_coordinates_are_additive_and_legacy_bytes_stay_unchanged()
-> Result<(), serde_json::Error> {
    use haider_protocol::output_budget::SessionOutputBudgetSourceV1;
    use haider_protocol::session::RunOutputQuotaSelectionV1;

    let legacy = serde_json::json!({
        "source_rebind_seq": 0,
        "max_tokens": 4096,
        "source": SessionOutputBudgetSourceV1::Derived,
    });
    let mut quota: RunOutputQuotaSelectionV1 = serde_json::from_value(legacy.clone())?;
    assert_eq!(quota.resolved_model, None);
    assert_eq!(quota.model_catalog_key, None);
    assert_eq!(serde_json::to_value(&quota)?, legacy);
    quota.resolved_model = Some("canonical-model".into());
    quota.model_catalog_key = Some("catalog-owner".into());
    let saved = serde_json::to_value(&quota)?;
    assert_eq!(saved["resolved_model"], "canonical-model");
    assert_eq!(saved["model_catalog_key"], "catalog-owner");
    assert_eq!(
        serde_json::from_value::<RunOutputQuotaSelectionV1>(saved)?,
        quota
    );
    quota.resolved_model = None;
    quota.model_catalog_key = None;
    assert_eq!(serde_json::to_value(quota)?, legacy);
    Ok(())
}
