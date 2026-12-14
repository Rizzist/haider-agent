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
    assert_eq!(item.tokens.total(), 13);
    let bytes = rmp_serde::to_vec_named(&report).expect("msgpack");
    assert_eq!(
        rmp_serde::from_slice::<UsageReportV1>(&bytes).expect("decode"),
        report
    );
}
