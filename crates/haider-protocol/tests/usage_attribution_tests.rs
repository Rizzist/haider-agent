#![allow(clippy::expect_used)]

use haider_protocol::usage::{UsageOriginV1, UsageReportV1};
use serde_json::json;

#[test]
fn usage_attribution_is_additive_tolerates_future_origins_and_leaves_old_bytes_alone() {
    let mut value = json!({"generated_at_ms":1,"accounts":[]});
    let legacy: UsageReportV1 = serde_json::from_value(value.clone()).expect("legacy");
    assert!(legacy.attribution.is_empty());
    assert_eq!(serde_json::to_value(legacy).expect("roundtrip"), value);
    value["attribution"] = json!([{"provider":"synthetic","origins":[{
        "origin":{"kind":"future_origin","private_future_field":true},
        "tokens":{"input":10,"output":2,"additional_reasoning":1}
    }],"cache":{"covered_input":10,"read_input":0,"hits":0,"misses":{"future_reason":1},
        "unavailable":0,"warm":0,"cold":0,"non_provider":0}}]);
    let report: UsageReportV1 = serde_json::from_value(value).expect("future");
    let item = &report.attribution[0].origins[0];
    assert_eq!(item.origin, UsageOriginV1::Unattributed);
    assert_eq!(item.tokens.total(), Some(13));
    let bytes = rmp_serde::to_vec_named(&report).expect("msgpack");
    assert_eq!(
        rmp_serde::from_slice::<UsageReportV1>(&bytes).expect("decode"),
        report
    );
}

#[test]
fn unknown_cache_reasons_accumulate_in_json_and_messagepack() {
    use haider_protocol::usage::{CacheMissReasonV1, PromptCacheSummaryV1};
    let wire = json!({"covered_input":90,"read_input":0,"hits":0,
        "misses":{"unknown":2,"future_a":3,"future_b":4,"tool_list":1},
        "unavailable":0,"warm":0,"cold":0,"non_provider":0});
    for summary in [
        serde_json::from_value::<PromptCacheSummaryV1>(wire.clone()).expect("json"),
        rmp_serde::from_slice(&rmp_serde::to_vec_named(&wire).expect("pack")).expect("unpack"),
    ] {
        assert_eq!(summary.misses[&CacheMissReasonV1::Unknown], Some(9));
        assert_eq!(summary.misses[&CacheMissReasonV1::ToolList], Some(1));
    }
}

#[test]
fn checked_origin_and_miss_sums_keep_overflow_unavailable_after_roundtrip() {
    use haider_protocol::usage::{CacheMissReasonV1, OriginTokensV1, PromptCacheSummaryV1};
    let mut tokens = OriginTokensV1 {
        input: Some(u64::MAX),
        output: Some(1),
        ..Default::default()
    };
    assert_eq!(tokens.total(), None);
    tokens.add(&OriginTokensV1 {
        input: Some(1),
        ..Default::default()
    });
    tokens.add(&OriginTokensV1::default());
    assert_eq!(tokens.input, None);
    let summary:PromptCacheSummaryV1=serde_json::from_value(json!({"covered_input":100,"read_input":0,"hits":0,
        "misses":{"future_a":u64::MAX,"future_b":1,"unknown":3},"warm":0,"cold":0,"unavailable":0,"non_provider":0})).expect("overflow");
    assert_eq!(summary.misses[&CacheMissReasonV1::Unknown], None);
    let decoded: PromptCacheSummaryV1 =
        rmp_serde::from_slice(&rmp_serde::to_vec_named(&summary).expect("pack")).expect("unpack");
    assert_eq!(summary, decoded);
}

#[test]
fn file_page_fact_is_additive_and_never_uses_the_strict_legacy_data_tag() {
    use haider_protocol::EventPayload;
    let old = r#"{"type":"tool_result","call_id":"read","result":{"preview":"1: [RED","truncated":false}}"#;
    let event: EventPayload = serde_json::from_str(old).expect("old result");
    assert_eq!(serde_json::to_string(&event).expect("encode"), old);
    for visible in [false, true] {
        let mut value = serde_json::to_value(&event).expect("event");
        value["result"]["visible_file_content"] = json!(visible);
        let page: EventPayload = serde_json::from_value(value.clone()).expect("read new result");
        assert_eq!(serde_json::to_value(&page).expect("new result"), value);
        let bytes = rmp_serde::to_vec_named(&page).expect("named fields");
        let replayed: EventPayload = rmp_serde::from_slice(&bytes).expect("journal");
        assert_eq!(serde_json::to_value(replayed).expect("replay"), value);
    }
}
