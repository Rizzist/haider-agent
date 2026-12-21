#![allow(clippy::expect_used)]

use haider_protocol::context::OutputSavings;
use haider_protocol::tool::{
    BoundedResult, ToolFileEffect, ToolFileEffectKind, ToolResultStatus, ToolTruncation,
};
use haider_provider::Message;

use super::model_tool_result_preview;

fn result(preview: String) -> BoundedResult {
    BoundedResult {
        preview,
        truncated: false,
        truncation: None,
        effects: Vec::new(),
        data: None,
        artifact: None,
        images: Vec::new(),
        cursor: None,
        status: ToolResultStatus::Completed,
        reason: None,
        presentation: None,
        orchestration: None,
    }
}

fn assert_exact_elision_marker(model: &str) {
    let marker = model
        .lines()
        .find(|line| line.contains("\"haider_elision_v1\""))
        .expect("machine-readable elision marker");
    let marker: serde_json::Value = serde_json::from_str(marker).expect("marker JSON");
    let elision = &marker["haider_elision_v1"];
    assert_eq!(elision["omitted_bytes_exact"], true);
    assert!(
        elision["omitted_bytes"]
            .as_u64()
            .is_some_and(|bytes| bytes > 0)
    );
    assert!(
        elision["retained_tail_bytes"]
            .as_u64()
            .is_some_and(|tail| tail > elision["retained_head_bytes"].as_u64().unwrap_or(u64::MAX))
    );
    assert!(elision.get("tokens_before_estimate").is_none());
    assert!(elision.get("token_estimation_method").is_none());
}

#[test]
fn ssh_inventory_is_compacted_only_for_the_model_boundary() {
    let raw = "remote-profile".repeat(1_000);
    let durable = result(raw.clone());
    let (model, truncated) = model_tool_result_preview("ssh_list", &durable);
    assert!(truncated);
    assert!(model.len() <= 8 * 1024);
    assert_exact_elision_marker(&model);
    assert_eq!(durable.preview, raw, "durable journal input stays raw");
}

#[test]
fn remote_shell_output_is_compacted_only_for_the_model_boundary() {
    let raw = "remote-output".repeat(1_000);
    let durable = result(raw.clone());
    let (model, truncated) = model_tool_result_preview("ssh_shell", &durable);
    assert!(truncated);
    assert!(model.len() <= 8 * 1024);
    assert_exact_elision_marker(&model);
    assert_eq!(durable.preview, raw, "durable journal input stays raw");
}

#[test]
fn profile_targeted_process_output_uses_the_same_model_only_cap() {
    let raw = serde_json::json!({
        "remote": true,
        "stdout": "remote-process-output".repeat(1_000),
    })
    .to_string();
    let durable = result(raw.clone());
    let (model, truncated) = model_tool_result_preview("process_exec", &durable);
    assert!(truncated);
    assert!(model.len() <= 8 * 1024);
    assert_exact_elision_marker(&model);
    assert_eq!(durable.preview, raw, "durable journal input stays raw");
}

#[test]
fn local_process_output_keeps_its_existing_model_adapter() {
    let raw = "local-process-output".repeat(1_000);
    let durable = result(raw.clone());
    assert_eq!(
        model_tool_result_preview("process_exec", &durable),
        (raw, false)
    );
}

fn process_envelope(output: &str, exit_code: Option<i32>) -> BoundedResult {
    result(serde_json::json!({
        "status": "completed", "effect_id": "effect-durable-only",
        "command_arg_digest": "blake3:command", "transcript_digest": "blake3:transcript",
        "output_adapter": "generic", "output": output, "exit_code": exit_code,
        "process_signal": {"run_id": "run-durable-only", "call_id": "call", "effect_id": "effect"},
        "limits": {"wall_timeout_ms": 60000, "max_output_bytes": 1048576},
        "workspace_revision": "blake3:workspace", "artifact": null,
    }).to_string())
}

#[test]
fn process_model_envelope_is_output_and_only_nonzero_exit_with_journal_unchanged() {
    for (exit, expected) in [
        (None, "hello\n"),
        (Some(0), "hello\n"),
        (Some(7), "hello\n[exit_code=7]"),
    ] {
        let durable = process_envelope("hello\n", exit);
        let before = serde_json::to_vec(&durable).expect("journal bytes");
        assert_eq!(
            model_tool_result_preview("process_exec", &durable),
            (expected.into(), false)
        );
        assert_eq!(
            model_tool_result_preview("exec", &durable),
            (expected.into(), false)
        );
        let replayed = serde_json::from_slice(&before).expect("replay journal");
        assert_eq!(
            model_tool_result_preview("process_exec", &replayed),
            (expected.into(), false)
        );
        assert_eq!(
            model_tool_result_preview("exec", &replayed),
            (expected.into(), false)
        );
        assert_eq!(serde_json::to_vec(&durable).expect("journal bytes"), before);
        assert!(durable.preview.contains("effect-durable-only"));
        assert!(durable.preview.contains("run-durable-only"));
        assert!(durable.preview.contains("limits"));
    }
}

#[test]
fn process_without_exit_code_retains_terminal_failure_diagnosis() {
    let mut durable = process_envelope("partial output", None);
    durable.status = ToolResultStatus::Failed;
    durable.reason = Some("process ended by signal 9".into());
    assert_eq!(
        model_tool_result_preview("process_exec", &durable).0,
        "partial output\nprocess ended by signal 9"
    );
}

#[test]
fn envelope_shaped_command_output_and_file_contents_are_opaque() {
    let text = process_envelope("do not unwrap this text", Some(9)).preview;
    let durable = process_envelope(&text, Some(0));
    assert_eq!(model_tool_result_preview("process_exec", &durable).0, text);
    let file = result(text.clone());
    assert_eq!(model_tool_result_preview("fs_read", &file).0, text);
}

#[test]
fn filesystem_model_result_drops_receipt_and_preserves_journal_effects() {
    for tool in ["fs_write", "fs_edit", "fs_path", "write", "edit"] {
        let mut durable = result(
            serde_json::json!({
                "result": "wrote src/lib.rs", "mutation_digest": "blake3:mutation",
                "workspace_revision": "blake3:workspace", "subject_digest": "blake3:subject",
                "workspace_mutation": {"run_id": "run-receipt", "effect_id": "effect-receipt"},
            })
            .to_string(),
        );
        durable.effects.push(ToolFileEffect {
            kind: ToolFileEffectKind::Write,
            name: "lib.rs".into(),
            path: "src/lib.rs".into(),
            absolute_path: "/workspace/src/lib.rs".into(),
            bytes: 24,
            edit_spans: Vec::new(),
        });
        let bytes = serde_json::to_vec(&durable).expect("journal");
        assert_eq!(
            model_tool_result_preview(tool, &durable),
            ("wrote src/lib.rs".into(), false)
        );
        let replayed = serde_json::from_slice(&bytes).expect("replay");
        assert_eq!(
            model_tool_result_preview(tool, &replayed).0,
            "wrote src/lib.rs"
        );
        assert_eq!(
            serde_json::to_vec(&durable).expect("unchanged journal"),
            bytes
        );
        let wire: serde_json::Value = serde_json::from_slice(&bytes).expect("journal JSON");
        assert_eq!(wire["effects"][0]["path"], "src/lib.rs");
        assert_eq!(wire["effects"][0]["bytes"], 24);
    }
}

#[test]
fn remote_model_output_keeps_nonzero_exit_and_bounds_after_envelope_removal() {
    let mut durable = result(
        serde_json::json!({
            "remote": true, "untrusted": true, "profile": "machine",
            "stdout": "x".repeat(12000), "stderr": "diagnostic tail", "exit_code": 4,
        })
        .to_string(),
    );
    durable.status = ToolResultStatus::Failed;
    for tool in ["ssh_shell", "process_exec"] {
        let projection = super::model_tool_result_projection(tool, &durable);
        assert!(projection.truncated);
        assert!(projection.preview.len() <= 8192);
        assert!(
            projection
                .preview
                .ends_with("diagnostic tail\n[exit_code=4]")
        );
        assert!(!projection.preview.contains("\"profile\""));
    }
}

#[test]
fn stale_read_digests_and_graph_receipt_fingerprints_stay_journal_only() {
    let mut stale = result(serde_json::json!({"status":"rejected", "error":{
        "kind":"stale_read", "message":"re-read before editing", "details":{
            "current_digest":"blake3:new", "recorded_digest":"blake3:old", "remedy":"re-read before editing"}}}).to_string());
    stale.status = ToolResultStatus::Rejected;
    let model = model_tool_result_preview("fs_edit", &stale).0;
    assert!(model.contains("stale_read") && model.contains("re-read before editing"));
    assert!(!model.contains("blake3:"));
    assert!(stale.preview.contains("blake3:new"));
    let receipt = result(
        serde_json::json!({"ok":true, "node":"VERIFY", "attempt":1,
        "graph_id":"graph", "fingerprint":"blake3:receipt", "through_seq":21})
        .to_string(),
    );
    let model: serde_json::Value =
        serde_json::from_str(&model_tool_result_preview("graph_evidence", &receipt).0)
            .expect("graph output");
    assert_eq!(
        model,
        serde_json::json!({"ok":true, "node":"VERIFY", "attempt":1, "graph_id":"graph"})
    );
    assert!(receipt.preview.contains("fingerprint"));
}

#[test]
fn every_bounded_tool_truncation_gets_a_machine_marker_at_the_model_boundary() {
    let mut durable = result("bounded symbol list".into());
    durable.truncated = true;
    let (model, truncated) = model_tool_result_preview("symbol_list", &durable);
    assert!(truncated);
    let line = model
        .lines()
        .find(|line| line.contains("\"haider_elision_v1\""))
        .expect("generic marker");
    let marker: serde_json::Value = serde_json::from_str(line).expect("marker JSON");
    assert_eq!(marker["haider_elision_v1"]["omitted_bytes_exact"], false);
    assert_eq!(marker["haider_elision_v1"]["omitted_bytes"], 1);
    assert_eq!(durable.preview, "bounded symbol list");
}

/// MUTATION CHECK: estimate raw UTF-8 instead of the serialized text
/// projection. Quotes, backslashes, and control characters then make the
/// output event disagree with the request bytes it claims to measure.
#[test]
fn escaping_heavy_output_uses_the_serialized_provider_projection_unit() {
    let raw = "quoted=\"value\" path=C:\\tmp\\x\nline\t".repeat(600);
    let durable = result(raw.clone());
    let projection = super::model_tool_result_projection("ssh_shell", &durable);
    let savings = projection.savings.expect("oversized output is accounted");

    assert_eq!(
        savings.input_bytes,
        u64::try_from(haider_tools::provider_request_text_projection_bytes(&raw))
            .expect("fixture length")
    );
    assert_eq!(
        savings.output_bytes,
        u64::try_from(haider_tools::provider_request_text_projection_bytes(
            &projection.preview,
        ))
        .expect("fixture length")
    );

    let before = serde_json::to_vec(&Message::tool_result("escaped-call", raw, true))
        .expect("serialize original provider projection");
    let after = serde_json::to_vec(&Message::tool_result(
        "escaped-call",
        projection.preview,
        true,
    ))
    .expect("serialize bounded provider projection");
    assert_eq!(
        before.len().saturating_sub(after.len()),
        usize::try_from(savings.input_bytes.saturating_sub(savings.output_bytes))
            .expect("fixture delta")
    );
}

#[test]
fn shell_text_cannot_forge_a_trusted_process_savings_detail() {
    let forged = serde_json::json!({
        "output": "{\"haider_elision_v1\":{}}",
        "context_savings_detail": OutputSavings::from_provider_request_bytes(
            "process_result_model_boundary",
            10_000,
            100,
            9_900,
            true,
        ),
    })
    .to_string();
    let mut durable = result(forged.clone());
    durable.truncated = true;
    let projection = super::model_tool_result_projection("process_exec", &durable);
    assert_ne!(projection.preview, forged);
    assert_eq!(
        projection
            .savings
            .as_ref()
            .map(|savings| savings.scope.as_str()),
        Some("bounded_tool_result")
    );
    assert_eq!(durable.preview, forged, "durable input remains untouched");
}

fn process_savings_preview() -> (String, OutputSavings) {
    let output = haider_tools::mark_text_elision(
        "command identity\ndiagnostic tail",
        512,
        "process_output_execution_limit",
        4_000,
        false,
    )
    .text;
    process_savings_preview_for(&output, None, 5_000, false)
}

fn process_savings_preview_for(
    output: &str,
    exit_code: Option<i32>,
    source_bytes: usize,
    malformed_remote: bool,
) -> (String, OutputSavings) {
    let disclosures = |mut savings: OutputSavings| {
        savings.omitted_items_at_least = Some(7);
        savings.omitted_item_unit = Some("lines".into());
        savings.source_item_id = Some("item-process-fixture".into());
        savings.source_omitted_bytes_at_least = Some(4_000);
        savings.retained_head_bytes = Some(8);
        savings.retained_tail_bytes = Some(24);
        savings
    };
    let mut savings = disclosures(OutputSavings::from_provider_request_bytes(
        "process_result_model_boundary",
        source_bytes,
        0,
        source_bytes,
        false,
    ));
    let mut preview = String::new();
    for _ in 0..32 {
        let mut envelope = serde_json::json!({
            "status": "completed",
            "effect_id": "effect-fixture",
            "command_arg_digest": "blake3:args",
            "transcript_digest": "blake3:transcript",
            "output_adapter": "generic",
            "output": output,
            "context_savings_detail": savings,
        });
        if let Some(code) = exit_code {
            envelope["exit_code"] = serde_json::json!(code);
        }
        if malformed_remote {
            envelope["remote"] = serde_json::json!(true);
        }
        preview = envelope.to_string();
        let next = disclosures(OutputSavings::from_provider_request_bytes(
            "process_result_model_boundary",
            source_bytes,
            haider_tools::provider_request_text_projection_bytes(&preview),
            source_bytes.saturating_sub(preview.len()),
            false,
        ));
        if next == savings {
            break;
        }
        savings = next;
    }
    (preview, savings)
}

#[test]
fn typed_process_savings_is_journal_only_and_recosted_for_model_output() {
    let (preview, savings) = process_savings_preview();
    let mut durable = result(preview.clone());
    durable.truncated = true;
    let projection = super::model_tool_result_projection("process_exec", &durable);
    let output: serde_json::Value = serde_json::from_str(&preview).expect("process envelope");
    assert_eq!(
        projection.preview,
        output["output"].as_str().expect("output")
    );
    let projected_savings = projection.savings.expect("journal output accounting");
    assert!(projected_savings.output_bytes < savings.output_bytes);
    assert_savings_disclosures_unchanged(&savings, &projected_savings);
    assert_eq!(durable.preview, preview, "durable input remains untouched");

    let cap = haider_tools::REDUCED_TOOL_OUTPUT_MAX_BYTES;
    let marker = haider_protocol::context::mark_text_elision_preserving_content(
        "",
        "legacy_process",
        4_000,
        false,
    )
    .text;
    let exact = format!(
        "{}\n{marker}",
        "x".repeat(cap - 2 - haider_tools::provider_request_text_projection_bytes(&marker))
    );
    assert_eq!(
        haider_tools::provider_request_text_projection_bytes(&exact),
        cap
    );
    for output in [
        exact,
        format!("{}\n{marker}", "x".repeat(cap * 2)),
        format!("{}\n{marker}", "\0\"\\猫".repeat(10_000)),
    ] {
        for malformed_remote in [false, true] {
            for exit in [Some(0), Some(101), Some(i32::MIN), None] {
                for footer in [false, true] {
                    let (preview, _) =
                        process_savings_preview_for(&output, exit, 1_000_000, malformed_remote);
                    assert!(super::trusted_process_output_savings(&preview).is_some());
                    let mut durable = result(preview.clone());
                    durable.truncated = true;
                    if exit != Some(0) {
                        durable.status = ToolResultStatus::Failed;
                        durable.reason = Some("process timed out".into());
                    }
                    if footer {
                        durable.declare_truncation(ToolTruncation::from_bytes(&[b'x'; 5000], 0));
                    }
                    let replayed: BoundedResult = serde_json::from_str(
                        &serde_json::to_string(&durable).expect("journal encoding"),
                    )
                    .expect("journal replay");
                    for tool in ["process_exec", "exec"] {
                        let first = model_tool_result_preview(tool, &durable);
                        assert_eq!(first, model_tool_result_preview(tool, &replayed));
                        assert!(
                            haider_tools::provider_request_text_projection_bytes(&first.0) <= cap
                        );
                        if !malformed_remote
                            && haider_tools::provider_request_text_projection_bytes(&output) > cap
                        {
                            assert!(
                                haider_tools::provider_request_text_projection_bytes(&first.0)
                                    >= cap - 64,
                                "escaped head/tail should use the available provider budget"
                            );
                        }
                        if exit == Some(0)
                            && !footer
                            && !malformed_remote
                            && haider_tools::provider_request_text_projection_bytes(&output) <= cap
                        {
                            assert_eq!(first.0, output, "fitting trusted output stays verbatim");
                        }
                    }
                    assert_eq!(durable.payload_text(), preview);
                }
            }
        }
    }
}

/// Verifier V5 regression: a footer has a provider cost, but it does not put
/// previously omitted source bytes or items back into the result.
#[test]
fn declared_process_footer_changes_only_cost_and_preserves_omission_disclosures() {
    let (preview, legacy_savings) = process_savings_preview();
    assert!(legacy_savings.omitted_bytes > 0);
    assert!(legacy_savings.omitted_items_at_least.is_some());
    assert!(legacy_savings.omitted_item_unit.is_some());
    assert!(legacy_savings.source_item_id.is_some());
    assert!(legacy_savings.source_omitted_bytes_at_least.is_some());
    assert!(legacy_savings.retained_head_bytes.is_some());
    assert!(legacy_savings.retained_tail_bytes.is_some());
    let mut durable = result(preview.clone());
    durable.declare_truncation(ToolTruncation::from_bytes(&[b'x'; 5_000], 0));
    let projection = super::model_tool_result_projection("process_exec", &durable);
    let typed_savings = projection.savings.expect("declared process accounting");
    assert!(typed_savings.output_bytes < legacy_savings.output_bytes);
    assert_savings_disclosures_unchanged(&legacy_savings, &typed_savings);
    assert_eq!(
        projection.preview,
        expected_declared_preview(
            serde_json::from_str::<serde_json::Value>(&preview).expect("process envelope")["output"]
                .as_str().expect("output"),
            durable.truncation.as_ref().expect("provenance"))
    );
    assert_eq!(durable.payload_text(), preview);
}

#[test]
fn typed_filesystem_truncation_preserves_savings_and_first_send_replay_footer_bytes() {
    let original = "quoted=\"value\" path=C:\\tmp\\x\nline\t".repeat(600);
    let payload = haider_tools::elide_text_head_tail(&original, 1024, "filesystem_result")
        .expect("large filesystem result")
        .text;
    for tool in ["fs_read", "fs_search", "fs_glob"] {
        let mut legacy = result(payload.clone());
        legacy.truncated = true;
        let legacy_projection = super::model_tool_result_projection(tool, &legacy);
        let legacy_savings = legacy_projection.savings.expect("legacy accounting");
        let mut durable = legacy;
        durable.declare_truncation(ToolTruncation::from_bytes(original.as_bytes(), 0));
        let expected_model = expected_declared_preview(
            &legacy_projection.preview,
            durable.truncation.as_ref().expect("durable provenance"),
        );
        let projection = super::model_tool_result_projection(tool, &durable);
        let savings = projection
            .savings
            .expect("typed filesystem output still accounts savings");
        assert_eq!(savings.scope, "bounded_tool_result");
        assert_savings_disclosures_unchanged(&legacy_savings, &savings);
        assert_eq!(savings.input_bytes, legacy_savings.input_bytes);
        assert_eq!(
            savings.estimated_tokens_before,
            legacy_savings.estimated_tokens_before
        );
        assert_eq!(
            savings.output_bytes,
            haider_tools::provider_request_text_projection_bytes(&expected_model) as u64,
            "the footer's escaped provider bytes count once"
        );
        assert_eq!(projection.preview, expected_model);
        assert_eq!(durable.payload_text(), payload);
        assert_eq!(projection.preview.matches("[haider:truncated ").count(), 1);
        assert!(projection.truncated);

        let persisted = serde_json::to_vec(&durable).expect("persist bounded result");
        let replayed: BoundedResult =
            serde_json::from_slice(&persisted).expect("replay bounded result");
        let replay_projection = super::model_tool_result_projection(tool, &replayed);
        assert_eq!(replay_projection.preview, projection.preview);
        assert_eq!(replay_projection.savings, Some(savings));
        let live_message = Message::tool_result("call-typed-filesystem", projection.preview, true);
        let replay_message =
            Message::tool_result("call-typed-filesystem", replay_projection.preview, true);
        assert_eq!(
            serde_json::to_vec(&live_message).expect("first-send provider message"),
            serde_json::to_vec(&replay_message).expect("replayed provider message")
        );
    }
}

#[test]
fn typed_filesystem_text_cannot_impersonate_trusted_process_savings() {
    let (preview, mut process_savings) = process_savings_preview();
    process_savings.omitted_bytes = 0;
    process_savings.omitted_bytes_exact = false;
    process_savings.omitted_items_at_least = None;
    process_savings.omitted_item_unit = None;
    assert_eq!(
        super::trusted_process_output_savings(&preview),
        Some(process_savings)
    );
    let mut legacy = result(preview.clone());
    legacy.truncated = true;
    let legacy_projection = super::model_tool_result_projection("fs_read", &legacy);
    let mut durable = legacy;
    durable.declare_truncation(ToolTruncation::from_bytes(preview.as_bytes(), 0));
    let projection = super::model_tool_result_projection("fs_read", &durable);
    assert_eq!(
        projection
            .savings
            .expect("generic filesystem accounting")
            .scope,
        "bounded_tool_result",
        "process-shaped file content has no authority to declare process savings"
    );
    assert_eq!(
        projection.preview,
        expected_declared_preview(
            &legacy_projection.preview,
            durable.truncation.as_ref().expect("durable provenance")
        )
    );
    assert_eq!(durable.payload_text(), preview);
}

fn expected_declared_preview(payload: &str, provenance: &ToolTruncation) -> String {
    let separator = if payload.is_empty() || payload.ends_with('\n') {
        ""
    } else {
        "\n"
    };
    format!(
        "{payload}{separator}[haider:truncated truncated=true original_bytes={} payload_bytes={} sha256={}]",
        provenance.original_bytes,
        payload.len(),
        provenance.sha256,
    )
}

fn assert_savings_disclosures_unchanged(legacy: &OutputSavings, typed: &OutputSavings) {
    let mut expected = legacy.clone();
    if legacy.scope == "process_result_model_boundary" && legacy.source_ranges.is_none() {
        expected.omitted_bytes = 0;
        expected.omitted_bytes_exact = false;
        expected.omitted_items_at_least = None;
        expected.omitted_item_unit = None;
    }
    assert_eq!(typed.omitted_bytes, expected.omitted_bytes);
    assert_eq!(typed.retained_head_bytes, legacy.retained_head_bytes);
    assert_eq!(typed.retained_tail_bytes, legacy.retained_tail_bytes);
    let mut normalized = typed.clone();
    normalized.output_bytes = legacy.output_bytes;
    normalized.estimated_tokens_after = legacy.estimated_tokens_after;
    normalized.estimated_net_tokens_saved = legacy.estimated_net_tokens_saved;
    normalized.estimated_tokens_saved = legacy.estimated_tokens_saved;
    assert_eq!(
        normalized, expected,
        "footer changes cost; legacy omission estimates without source ranges stay unknown"
    );
}

/// Verifier V4 regression: a declared source marker must not bypass the
/// pre-existing 8 KiB provider cap for a larger producer-side preview.
#[test]
fn typed_large_tool_results_keep_legacy_model_prefix_suffix_cap_and_replay_bytes() {
    const MODEL_PAYLOAD_CAP: usize = 8 * 1024;
    let source = format!("MODEL-HEAD\n{}\nMODEL-TAIL", "x".repeat(96 * 1024));
    for tool in ["fs_read", "web_fetch", "task_output"] {
        let mut legacy = result(source.clone());
        legacy.truncated = true;
        let legacy_projection = super::model_tool_result_projection(tool, &legacy);
        if tool == "fs_read" {
            assert_eq!(
                legacy_projection.preview, source,
                "file producer owns prefix paging"
            );
        } else {
            assert!(legacy_projection.preview.len() <= MODEL_PAYLOAD_CAP);
        }
        assert!(legacy_projection.preview.starts_with("MODEL-HEAD\n"));
        assert!(legacy_projection.preview.ends_with("\nMODEL-TAIL"));

        let mut durable = legacy;
        durable.declare_truncation(ToolTruncation::from_bytes(source.as_bytes(), 0));
        let durable_bytes = serde_json::to_vec(&durable).expect("durable large tool result");
        let provenance = durable
            .truncation
            .as_ref()
            .expect("durable source provenance");
        let expected_model = expected_declared_preview(&legacy_projection.preview, provenance);
        let projection = super::model_tool_result_projection(tool, &durable);
        assert_savings_disclosures_unchanged(
            legacy_projection.savings.as_ref().expect("legacy savings"),
            projection.savings.as_ref().expect("declared savings"),
        );
        assert_eq!(
            projection.preview, expected_model,
            "legacy payload plus only the declared footer"
        );
        if tool == "fs_read" {
            assert_eq!(
                projection.preview, durable.preview,
                "numbered file page is authoritative"
            );
        } else {
            assert_ne!(
                projection.preview, durable.preview,
                "inventory cap still applies"
            );
        }
        let footer = projection
            .preview
            .lines()
            .last()
            .expect("declared final line");
        if tool != "fs_read" {
            assert!(projection.preview.len() <= MODEL_PAYLOAD_CAP + 1 + footer.len());
        }
        assert!(footer.contains(&format!(
            " payload_bytes={} ",
            legacy_projection.preview.len()
        )));
        assert_eq!(projection.preview.matches("[haider:truncated ").count(), 1);
        assert_eq!(durable.payload_text(), source);
        assert_eq!(
            serde_json::to_vec(&durable).expect("unchanged durable result"),
            durable_bytes
        );

        let replayed: BoundedResult =
            serde_json::from_slice(&durable_bytes).expect("replayed result");
        let replay_projection = super::model_tool_result_projection(tool, &replayed);
        assert_eq!(replay_projection.preview, projection.preview);
        assert_eq!(replay_projection.savings, projection.savings);
        let live_message = Message::tool_result("call-large-typed", projection.preview, true);
        let replay_message =
            Message::tool_result("call-large-typed", replay_projection.preview, true);
        assert_eq!(
            serde_json::to_vec(&live_message).expect("live provider bytes"),
            serde_json::to_vec(&replay_message).expect("replayed provider bytes")
        );
    }
}

#[test]
fn untruncated_oversize_results_are_projected_at_model_boundary() {
    let source = format!("HEAD\n{}\nTAIL", "x".repeat(32 * 1024));
    let durable = result(source.clone());
    let projection = super::model_tool_result_projection("web_fetch", &durable);
    assert!(projection.truncated);
    assert!(projection.preview.len() <= 16 * 1024 + 256);
    assert!(projection.preview.starts_with("HEAD\n"));
    assert!(projection.preview.ends_with("\nTAIL"));
    assert_eq!(durable.payload_text(), source);
}

/// Upstream tool-name repair must transform only the payload, then redeclare
/// the original provenance outside its JSON wrapper with the new byte count.
#[test]
fn repaired_tool_name_preserves_declared_json_and_text_result_provenance() {
    let tool = super::ToolAccumulator {
        item_id: haider_protocol::ids::ItemId::new("item-repaired-toolshape"),
        call_id: "call-repaired-toolshape".into(),
        name: "fs_read".into(),
        args: "{}".into(),
        raw_args_bytes: 2,
        args_overflowed: false,
        requested_name: Some("FsRead".into()),
        parsed_args: std::sync::OnceLock::new(),
    };
    for payload in [
        r#"{"output":"prefix and tail"}"#,
        "plain \"prefix\"\nمرز tail",
    ] {
        let mut bounded = result(payload.into());
        bounded.effects.push(ToolFileEffect {
            kind: ToolFileEffectKind::Write,
            name: "fixture.txt".into(),
            path: "fixtures/fixture.txt".into(),
            absolute_path: "/workspace/fixtures/fixture.txt".into(),
            bytes: 7,
            edit_spans: Vec::new(),
        });
        let legacy_corrected = tool.correct_result(bounded.clone());
        bounded.declare_truncation(ToolTruncation::from_bytes(&[b'x'; 10_000], 0));
        let original_provenance = bounded.truncation.clone().expect("original provenance");
        let corrected = tool.correct_result(bounded.clone());
        let provenance = corrected.truncation.as_ref().expect("corrected provenance");
        assert!(corrected.truncated);
        assert_eq!(
            provenance.original_bytes,
            original_provenance.original_bytes
        );
        assert_eq!(provenance.sha256, original_provenance.sha256);
        assert_eq!(
            provenance.payload_bytes,
            legacy_corrected.preview.len() as u64
        );
        assert_ne!(provenance.payload_bytes, original_provenance.payload_bytes);
        assert_eq!(corrected.payload_text(), legacy_corrected.preview);
        assert_eq!(
            corrected.preview,
            expected_declared_preview(&legacy_corrected.preview, &original_provenance)
        );
        assert_eq!(corrected.preview.matches("[haider:truncated ").count(), 1);
        assert_eq!(corrected.effects, bounded.effects);
        let corrected_json: serde_json::Value =
            serde_json::from_str(corrected.payload_text()).expect("corrected payload JSON");
        assert_eq!(
            corrected_json["tool_name_correction"],
            serde_json::json!({"requested": "FsRead", "resolved": "fs_read"})
        );
        if let Ok(original_json) = serde_json::from_str::<serde_json::Value>(payload) {
            assert_eq!(corrected_json["output"], original_json["output"]);
            assert!(
                corrected_json.get("result").is_none(),
                "JSON stays structured"
            );
        } else {
            assert_eq!(corrected_json["result"], payload);
        }
        assert!(!corrected.payload_text().contains("[haider:truncated "));
    }
}

#[test]
fn numbered_file_pages_keep_the_entire_prefix_and_continuation_at_model_boundary() {
    let text = format!(
        "1: {}\n[File preview truncated; continue with fs_read({{\"path\":\"handoff.md\",\"offset\":2}})]\n",
        "x".repeat(50_000)
    );
    let mut result: haider_protocol::tool::BoundedResult =
        serde_json::from_value(serde_json::json!({
            "preview": text, "truncated": true
        }))
        .expect("result");
    result.declare_truncation(haider_protocol::tool::ToolTruncation::from_bytes(
        b"fixture",
        result.preview.len(),
    ));
    let projection = super::model_tool_result_projection("fs_read", &result);
    assert_eq!(projection.preview, result.preview);
    assert!(!projection.preview.contains("haider_elision_v1"));
}

#[test]
fn cursor_output_pages_survive_source_truncation_without_losing_their_middle() {
    let source = "ordinary captured output\n".repeat(3000);
    let chunk = &source[..50_000];
    let preview = serde_json::json!({"task_id": "background-fixture", "chunk": chunk, "next_cursor": chunk.len(), "exhausted": false}).to_string();
    let mut result = result(preview);
    result.truncated = true;
    result.cursor = Some(chunk.len().to_string());
    result.declare_truncation(haider_protocol::tool::ToolTruncation::from_bytes(
        source.as_bytes(),
        result.preview.len(),
    ));
    let projection = super::model_tool_result_projection("task_output", &result);
    assert_eq!(projection.preview, result.preview);
    assert!(!projection.preview.contains("haider_elision_v1"));
}

fn check_legacy_process_clip(output: &str, exit: Option<i32>, status: ToolResultStatus) {
    let mut durable = process_envelope(output, exit);
    durable.status = status;
    durable.reason = Some("legacy terminal diagnosis".into());
    let before = serde_json::to_vec(&durable).expect("journal bytes");
    let replayed: BoundedResult = serde_json::from_slice(&before).expect("journal replay");
    for tool in ["process_exec", "exec"] {
        let first = super::model_tool_result_preview_for_call(tool, &durable, "legacy-call");
        let replay = super::model_tool_result_preview_for_call(tool, &replayed, "legacy-call");
        assert_eq!(first, replay, "first send and replay");
        assert!(first.1, "oversized view must be clipped");
        assert!(first.0.contains("haider_elision_v1"));
        assert!(first.0.contains("task_output("), "paging hint");
        assert!(first.0.contains("cap:legacy-call"), "correct capture alias");
        assert!(
            haider_tools::provider_request_text_projection_bytes(&first.0)
                <= haider_tools::REDUCED_TOOL_OUTPUT_MAX_BYTES
        );
    }
    assert_eq!(serde_json::to_vec(&durable).expect("journal bytes"), before);
}

#[test]
fn clipped_legacy_process_ascii_replay_has_paging() {
    check_legacy_process_clip(&"x".repeat(65_536), Some(0), ToolResultStatus::Completed);
}

#[test]
fn clipped_legacy_process_exit_diagnosis_has_paging() {
    check_legacy_process_clip(&"x".repeat(65_534), Some(7), ToolResultStatus::Completed);
}

#[test]
fn clipped_legacy_process_terminal_reason_has_paging() {
    check_legacy_process_clip(&"x".repeat(65_534), None, ToolResultStatus::Failed);
}

#[test]
fn clipped_legacy_process_escaped_replay_has_paging() {
    for ch in ["\"", "\\", "\n", "\r", "\t", "\0"] {
        check_legacy_process_clip(&ch.repeat(32_768), Some(0), ToolResultStatus::Completed);
    }
}

#[test]
fn clipped_legacy_process_keeps_existing_tail_paging() {
    let hint = haider_tools::capture_paging_hint("legacy-call", 99_999, 0);
    let raw = format!("{}\n{hint}", "x".repeat(65_536));
    let durable = process_envelope(&raw, Some(0));
    let (view, clipped) =
        super::model_tool_result_preview_for_call("exec", &durable, "legacy-call");
    assert!(clipped);
    assert!(
        view.contains(&hint),
        "existing complete paging hint survives as data"
    );
    assert_eq!(view.matches(&hint).count(), 1, "one paging hint");
    assert!(
        haider_tools::provider_request_text_projection_bytes(&view)
            <= haider_tools::REDUCED_TOOL_OUTPUT_MAX_BYTES
    );
}

#[test]
fn complete_legacy_process_output_needs_no_paging() {
    let existing = format!(
        "small retained view\n{}",
        haider_tools::capture_paging_hint("legacy-call", 1234, 0)
    );
    for output in ["small complete output", &"x".repeat(65_534), &existing] {
        let durable = process_envelope(output, Some(0));
        for tool in ["exec", "process_exec"] {
            assert_eq!(
                super::model_tool_result_preview_for_call(tool, &durable, "legacy-call"),
                (output.to_owned(), false)
            );
        }
    }
}

#[test]
fn clipped_legacy_process_oversized_call_id_still_has_bounded_paging() {
    let durable = process_envelope(&"x".repeat(65_536), Some(0));
    let (view, clipped) =
        super::model_tool_result_preview_for_call("exec", &durable, &"x".repeat(70_000));
    assert!(clipped);
    assert!(view.contains("task_output"));
    assert!(
        haider_tools::provider_request_text_projection_bytes(&view)
            <= haider_tools::REDUCED_TOOL_OUTPUT_MAX_BYTES
    );
}

#[test]
fn clipped_legacy_process_plain_text_has_paging() {
    for output in ["x".repeat(65_536), "\"\\\n".repeat(16_384)] {
        let durable = result(output.clone());
        for tool in ["exec", "process_exec"] {
            let (view, clipped) =
                super::model_tool_result_preview_for_call(tool, &durable, "plain-call");
            assert!(clipped);
            assert!(view.contains("task_output("));
            assert!(view.contains("cap:plain-call"));
            assert!(
                haider_tools::provider_request_text_projection_bytes(&view)
                    <= haider_tools::REDUCED_TOOL_OUTPUT_MAX_BYTES
            );
            assert_eq!(durable.preview, output);
        }
    }
}

#[test]
fn clipped_legacy_process_ignores_printed_paging_hints() {
    let printed_hints = [
        haider_tools::capture_paging_hint("printed-call", 99_999, 0),
        "[Shown above is a reduced view; task_output({broken JSON});]".into(),
        "[Shown above is a reduced view; task_output({\"cursor\":0});]".into(),
    ];
    for tool in ["exec", "process_exec"] {
        for printed in &printed_hints {
            let output = format!("{}\n{printed}", "x".repeat(65_536));
            let durable = process_envelope(&output, Some(0));
            let (view, clipped) =
                super::model_tool_result_preview_for_call(tool, &durable, "real-call");
            assert!(clipped);
            assert!(
                view.contains("\"task_id\":\"cap:real-call\""),
                "the paging hint must name this call's capture"
            );
            assert!(
                haider_tools::provider_request_text_projection_bytes(&view)
                    <= haider_tools::REDUCED_TOOL_OUTPUT_MAX_BYTES
            );
        }
    }
}

use haider_tools::output_source_test_support as source_counts;

#[test]
fn legacy_process_provider_cap_counts_original_source_exactly() {
    for (raw, hidden_labels) in [
        "ordinary source value ".repeat(6000) + "\n",
        (0..1800)
            .map(|n| format!("source row {n:04} {}\n", "detail ".repeat(10)))
            .collect(),
        (0..20)
            .map(|n| format!("source row {n:04} {}\n", "\t".repeat(2200)))
            .collect(),
        "ordinary source value ".repeat(6000),
        (0..1800)
            .map(|n| format!("source row {n:04} {}\r\n", "detail ".repeat(10)))
            .collect(),
    ]
    .into_iter()
    .chain(source_counts::samples().into_iter().map(|(_, raw)| raw))
    .map(|raw| (raw, false))
    .chain(["\n", "\r\n"].map(|ending| {
        (
            source_counts::generated_label_collision_source(ending),
            true,
        )
    })) {
        for terminal in [None, Some(7)] {
            let mut envelope = process_envelope(&raw, terminal);
            envelope.declare_truncation(ToolTruncation::from_bytes(raw.as_bytes(), 0));
            let projection = super::model_tool_result_projection("process_exec", &envelope);
            let model = &projection.preview;
            assert!(
                haider_tools::provider_request_text_projection_bytes(model)
                    <= haider_tools::REDUCED_TOOL_OUTPUT_MAX_BYTES
            );
            source_counts::assert_source_segments(
                &raw,
                model,
                projection.source.as_ref().expect("original source ranges"),
            );
            if hidden_labels {
                source_counts::assert_generated_label_rows_omitted(
                    &raw,
                    projection.source.as_ref().expect("source ranges"),
                );
            }
            assert!(model.contains("task_output"));
            if terminal.is_some() {
                assert!(model.contains("[exit_code=7]"));
            }
            assert!(model.contains("[haider:truncated"));
        }
    }
}

#[test]
fn direct_user_shell_second_cap_counts_original_stream_bytes() {
    use haider_protocol::item::OutputStream;
    for ending in ["", "\n", "\r\n"] {
        for source in ["ordinary source value ", "Aλ"] {
            let raw = source.repeat(6000) + ending;
            for chunks in [1, 137] {
                let mut output = crate::prompt_history::UserCommandOutput::default();
                for chunk in raw.as_bytes().chunks(raw.len().div_ceil(chunks)) {
                    output.push(OutputStream::Stdout, chunk);
                }
                let projection = output.finish(false, 0, true);
                let view = projection.output_preview;
                assert!(
                    haider_tools::provider_request_text_projection_bytes(&view)
                        <= crate::prompt_history::USER_COMMAND_OUTPUT_PREVIEW_BYTES
                );
                let marker: serde_json::Value = serde_json::from_str(
                    view.lines()
                        .find(|line| line.starts_with("{\"haider_elision_v1\":"))
                        .expect("disclosure"),
                )
                .expect("json");
                let marker = &marker["haider_elision_v1"];
                let head = marker["retained_head_bytes"].as_u64().expect("head") as usize;
                let tail = marker["retained_tail_bytes"].as_u64().expect("tail") as usize;
                let shown_head = view[..head]
                    .strip_prefix("[stdout]\n")
                    .expect("generated label");
                let shown_tail = &view[view.len() - tail..];
                assert!(raw.starts_with(shown_head));
                assert!(raw.ends_with(shown_tail));
                assert_eq!(
                    marker["omitted_bytes"],
                    raw.len() - shown_head.len() - shown_tail.len()
                );
                assert_eq!(marker["omitted_bytes_exact"], true);
                assert_eq!(marker["omitted_lines"], 0);
                assert_eq!(marker["omitted_lines_exact"], true);
            }
        }
    }
}

#[test]
fn completion_notice_and_replay_preserve_digest_source_counts() {
    use haider_protocol::task::{
        TaskCompleted, TaskCompletionDelivery, TaskEventPayload, TaskTerminalState,
    };
    for (raw, hidden_labels) in [
        "ordinary source value ".repeat(6000) + "\n",
        (0..1800)
            .map(|n| format!("source row {n:04} {}\r\n", "detail ".repeat(10)))
            .collect(),
    ]
    .into_iter()
    .chain(source_counts::samples().into_iter().map(|(_, raw)| raw))
    .map(|raw| (raw, false))
    .chain(["\n", "\r\n"].map(|ending| {
        (
            source_counts::generated_label_collision_source(ending),
            true,
        )
    })) {
        let (digest, complete) =
            haider_tools::task_completion_digest_with_segments("", raw.as_bytes(), false, None)
                .expect("digest");
        let selected_digest = digest;
        let digest = selected_digest.text.clone();
        for name in ["short".to_owned(), "long metadata ".repeat(500)] {
            let completed = TaskCompleted {
                completion_consumer: None,
                task: haider_protocol::ids::TaskId::new("completion-counts"),
                name,
                state: TaskTerminalState::Completed { exit_code: Some(7) },
                elapsed_ms: 1,
                output_bytes: raw.len() as u64,
                output_sha256: None,
                tail: String::new(),
                output_digest: Some(digest.clone()),
                output_digest_complete: complete,
                artifact: Some(haider_protocol::ids::ArtifactRef::new("blake3:counts")),
                full_output_unavailable: false,
                truncated: false,
                delivery: TaskCompletionDelivery::DeliveredQueued,
                workspace_mutation: None,
            };
            let event = TaskEventPayload::TaskCompleted(completed);
            let replay: TaskEventPayload =
                serde_json::from_str(&serde_json::to_string(&event).expect("encode"))
                    .expect("replay");
            let view = crate::prompt_history::task_event_notice(&event);
            assert_eq!(view, crate::prompt_history::task_event_notice(&replay));
            assert!(view.len() <= haider_protocol::task::TASK_TAIL_BYTES);
            assert!(
                haider_tools::provider_request_text_projection_bytes(&view)
                    <= haider_protocol::task::TASK_TAIL_BYTES
            );
            assert!(view.contains("exited with code 7"));
            assert!(
                view.contains(&digest),
                "metadata caps preserve the complete selected source and disclosure"
            );
            source_counts::assert_forwarded_source_counts(&raw, &view, &selected_digest);
            if hidden_labels {
                source_counts::assert_generated_label_rows_omitted(&raw, &selected_digest.source);
            }
            assert!(view.contains("task_output"));
        }
    }
}

#[test]
fn direct_user_shell_source_counts_cover_every_output_adapter() {
    use haider_protocol::item::OutputStream;
    for ((_, original), hidden_labels) in source_counts::samples()
        .into_iter()
        .chain(std::iter::once((
            haider_tools::OutputAdapter::Generic,
            (0..70)
                .map(|n| {
                    format!("\x1b[32moriginal source row {n:03} with original details\x1b[0m\n")
                })
                .collect(),
        )))
        .map(|sample| (sample, false))
        .chain(["\n", "\r\n"].map(|ending| {
            (
                (
                    haider_tools::OutputAdapter::Generic,
                    source_counts::generated_label_collision_source(ending),
                ),
                true,
            )
        }))
    {
        let end = original
            .char_indices()
            .map(|(n, _)| n)
            .take_while(|&n| n <= 4000)
            .last()
            .unwrap_or(0);
        for raw in [&original[..end], original.as_str()] {
            let mut output = crate::prompt_history::UserCommandOutput::default();
            for chunk in raw.as_bytes().chunks(137) {
                output.push(OutputStream::Stdout, chunk);
            }
            let projection = output.finish(false, 0, true);
            let view = &projection.output_preview;
            source_counts::assert_source_segments(raw, view, &projection.source);
            if hidden_labels && raw.len() == original.len() {
                source_counts::assert_generated_label_rows_omitted(raw, &projection.source);
            }
            assert!(
                haider_tools::provider_request_text_projection_bytes(view)
                    <= crate::prompt_history::USER_COMMAND_OUTPUT_PREVIEW_BYTES
            );
        }
    }
}

#[test]
fn direct_user_shell_repetition_annotation_has_no_source_identity() {
    use haider_protocol::item::OutputStream;
    for ending in ["\n", "\r\n"] {
        let row = format!("ordinary source value plain source data repeated{ending}");
        let tail_rows = 100 - 2048 / row.len() - 1;
        let tail = haider_tools::reduce_command_output(
            "shell_exec",
            "",
            &row.repeat(tail_rows),
            false,
            65536,
        );
        let label = tail.text.lines().next().expect("generated repetition row");
        let raw = format!("{}{label}{ending}", row.repeat(100));
        for chunk_size in [137, raw.len()] {
            let mut output = crate::prompt_history::UserCommandOutput::default();
            for chunk in raw.as_bytes().chunks(chunk_size) {
                output.push(OutputStream::Stdout, chunk);
            }
            let projection = output.finish(false, 0, true);
            let view = &projection.output_preview;
            source_counts::assert_source_segments(&raw, view, &projection.source);
            // Three original rows survive: the head representative, the split
            // source row and the tail representative. The literal label is a
            // separate retained source row; stream labels retain no bytes.
            source_counts::assert_declared_omissions(view, 97 * row.len(), 97);
        }
    }
}

#[test]
fn direct_user_shell_stream_labels_do_not_acquire_source_rows() {
    use haider_protocol::item::OutputStream;
    for ending in ["\n", "\r\n"] {
        // Obtain stream labels from an actual short projection, then use
        // those generated labels as literal source rows in the long capture.
        let mut small = crate::prompt_history::UserCommandOutput::default();
        small.push(OutputStream::Stdout, b"first\n");
        small.push(OutputStream::Stderr, b"second\n");
        let projected = small.finish(false, 0, true);
        let labels = projected
            .source
            .segments(projected.output_preview.len())
            .into_iter()
            .filter_map(|segment| {
                if let haider_tools::OutputSegment::Generated { range, .. } = segment {
                    Some(projected.output_preview[range].to_owned())
                } else {
                    None
                }
            })
            .collect::<Vec<_>>();
        assert!(!labels.is_empty());
        for label in labels {
            let raw = (label.trim().to_owned() + ending).repeat(700);
            let mut output = crate::prompt_history::UserCommandOutput::default();
            for (n, chunk) in raw.as_bytes().chunks(137).enumerate() {
                output.push(
                    if n % 2 == 0 {
                        OutputStream::Stdout
                    } else {
                        OutputStream::Stderr
                    },
                    chunk,
                );
            }
            let projected = output.finish(false, 0, true);
            source_counts::assert_source_segments(
                &raw,
                &projected.output_preview,
                &projected.source,
            );
        }
    }
}

#[test]
fn direct_user_shell_small_utf8_cuts_disclose_source_omissions() {
    use haider_protocol::item::OutputStream;
    let raw = format!("{}🙂suffix", "a".repeat(2047));
    let mut output = crate::prompt_history::UserCommandOutput::default();
    output.push(OutputStream::Stdout, raw.as_bytes());
    let projection = output.finish(false, 0, true);
    assert!(projection.output_lossy_utf8);
    assert!(projection.output_truncated);
    source_counts::assert_source_segments(&raw, &projection.output_preview, &projection.source);
    source_counts::assert_declared_omissions(&projection.output_preview, 4, 0);
    for raw in [b"foo\xffbar".as_slice(), b"\xf0"] {
        let mut output = crate::prompt_history::UserCommandOutput::default();
        output.push(OutputStream::Stdout, raw);
        let projection = output.finish(false, 0, true);
        assert!(projection.output_lossy_utf8);
        source_counts::assert_declared_omissions(
            &projection.output_preview,
            1,
            usize::from(raw.len() == 1),
        );
    }
}

#[test]
fn process_source_ranges_own_metadata_and_durable_savings() {
    let samples = haider_tools::output_source_test_support::samples();
    for raw in samples.into_iter().map(|(_, raw)| raw).chain([
        "ordinary repeated source row\n".repeat(100),
        "ordinary repeated source row\r\n".repeat(100),
    ]) {
        let reduced = haider_tools::reduce_command_output("process_exec", "", &raw, false, 2048);
        let (expected, _) = haider_tools::output_source_test_support::assert_source_segments(
            &raw,
            &reduced.text,
            &reduced.source,
        );
        for complete in [false, true] {
            for ranges in [false, true] {
                let (preview, _) =
                    process_savings_preview_for(&reduced.text, Some(0), raw.len(), false);
                let mut value: serde_json::Value =
                    serde_json::from_str(&preview).expect("envelope");
                let mut source = reduced.source.clone();
                source.exact = complete;
                let mut savings = source.savings("process_result_model_boundary", raw.len(), 0);
                if !ranges {
                    savings.source_ranges = None;
                }
                // An old envelope's exact count must not be accepted on authority.
                savings.omitted_bytes = 1;
                savings.omitted_bytes_exact = true;
                for _ in 0..32 {
                    value["context_savings_detail"] = serde_json::json!(savings);
                    let bytes =
                        haider_tools::provider_request_text_projection_bytes(&value.to_string())
                            as u64;
                    if savings.output_bytes == bytes {
                        break;
                    }
                    savings.output_bytes = bytes;
                }
                let mut durable = result(value.to_string());
                durable.truncated = true;
                let replay: BoundedResult =
                    serde_json::from_str(&serde_json::to_string(&durable).expect("journal"))
                        .expect("replay");
                for tool in ["process_exec", "exec"] {
                    for carrier in [&durable, &replay] {
                        let projection = super::model_tool_result_projection(tool, carrier);
                        let savings = projection.savings.expect("savings record");
                        assert_eq!(
                            savings.omitted_bytes_exact,
                            ranges && complete,
                            "exact requires complete source ranges"
                        );
                        if ranges {
                            assert_eq!(
                                savings.omitted_bytes, expected as u64,
                                "actor derives count from source ranges"
                            );
                        } else {
                            assert_eq!(
                                savings.omitted_bytes, 0,
                                "no source ranges means an unknown lower bound"
                            );
                            assert!(savings.omitted_items_at_least.is_none());
                        }
                        let (_, event) =
                            super::ContextEconomy::default().record_tool_output(savings.clone());
                        let event_output = event.output.as_ref().expect("durable output savings");
                        assert_eq!(event_output.omitted_bytes, savings.omitted_bytes);
                        assert_eq!(
                            event_output.omitted_bytes_exact,
                            savings.omitted_bytes_exact
                        );
                        let item = event.extension_item().expect("durable extension");
                        let restored =
                            haider_protocol::context::ContextSavingsEvent::from_extension_item(
                                &item,
                            )
                            .expect("decoded savings record");
                        assert_eq!(restored.output, Some(savings));
                    }
                }
            }
        }
    }
}

#[test]
fn legacy_process_marker_without_source_ranges_is_inexact() {
    fn current_marker(preview: &str, scope: &str) -> serde_json::Value {
        preview
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .find_map(|value| {
                let marker = value.get("haider_elision_v1")?;
                (marker["scope"] == scope).then(|| marker.clone())
            })
            .expect("current provider-boundary marker")
    }

    let old_marker =
        haider_tools::mark_text_elision("selected source", 1024, "legacy", 4000, true).text;
    let long_output = format!(
        "{}\n{old_marker}",
        "legacy selected source row\n".repeat(6000)
    );
    let (old_envelope, _) =
        process_savings_preview_for(&long_output, None, long_output.len() + 4000, false);
    let old_detail = serde_json::from_str::<serde_json::Value>(&old_envelope)
        .expect("legacy envelope")["context_savings_detail"]
        .clone();
    let complete_envelope = serde_json::json!({
        "status":"completed", "effect_id":"complete-legacy",
        "command_arg_digest":"blake3:args", "transcript_digest":"blake3:transcript",
        "output_adapter":"generic", "output":long_output,
    });
    let mut null_envelope = complete_envelope.clone();
    null_envelope["context_savings_detail"] = serde_json::Value::Null;
    for (preview, scope, truncated) in [
        (old_marker.clone(), "bounded_tool_result", true),
        (
            old_envelope.clone(),
            "process_provider_projection_byte_cap",
            true,
        ),
        (old_envelope, "process_provider_projection_byte_cap", false),
        (
            complete_envelope.to_string(),
            "process_provider_projection_byte_cap",
            false,
        ),
        (
            null_envelope.to_string(),
            "process_provider_projection_byte_cap",
            false,
        ),
        (
            long_output.clone(),
            "process_provider_projection_byte_cap",
            false,
        ),
    ] {
        for tool in ["process_exec", "exec"] {
            let mut durable = result(preview.clone());
            durable.truncated = truncated;
            let projection = super::model_tool_result_projection(tool, &durable);
            let marker = current_marker(&projection.preview, scope);
            let savings = projection.savings.expect("legacy savings");
            assert!(!savings.omitted_bytes_exact);
            assert_eq!(savings.omitted_bytes, 0);
            assert!(savings.source_ranges.is_none());
            assert_eq!(marker["omitted_bytes"], 0);
            assert_eq!(marker["omitted_bytes_exact"], false);
            assert_eq!(marker["omitted_lines"], 0);
            assert_eq!(marker["omitted_lines_exact"], false);
            let (_, event) = super::ContextEconomy::default().record_tool_output(savings);
            let saved = event.output.expect("durable legacy savings");
            assert_eq!(saved.omitted_bytes, 0);
            assert!(!saved.omitted_bytes_exact);
        }
    }

    // A full typed capture proves complete inline source. A literal old marker
    // remains data and never supplies the new provider-boundary count.
    for detail in 0..3 {
        let mut envelope = complete_envelope.clone();
        if detail == 1 {
            envelope["context_savings_detail"] = serde_json::Value::Null;
        } else if detail == 2 {
            envelope["context_savings_detail"] = old_detail.clone();
        }
        let mut durable = result(envelope.to_string());
        durable.declare_truncation(haider_protocol::tool::ToolTruncation::from_bytes(
            long_output.as_bytes(),
            0,
        ));
        let projection = super::model_tool_result_projection("process_exec", &durable);
        assert!(projection.preview.contains(&old_marker));
        let (bytes, lines) = source_counts::assert_source_segments(
            &long_output,
            &projection.preview,
            projection.source.as_ref().expect("complete inline source"),
        );
        let savings = projection.savings.expect("complete-source savings");
        assert_eq!(savings.omitted_bytes, bytes as u64);
        assert_eq!(savings.omitted_items_at_least, Some(lines as u64));
        assert!(savings.omitted_bytes_exact);
    }
}

#[test]
fn refusal_keeps_the_complete_ordinary_page_at_the_model_boundary() {
    let page = format!(
        "1: {}\n2: Android-API-Reference-v2\r\n",
        "水".repeat(12_000)
    );
    let reason = r#"{"error":{"kind":"unread_file"},"status":"rejected"}"#;
    let attachment = format!("{}{page}", super::REFUSAL_PAGE);
    let mut refusal = result(format!("{reason}{attachment}"));
    refusal.status = ToolResultStatus::Rejected;
    for name in ["fs_edit", "fs_write", "edit", "write"] {
        let (model, truncated) = model_tool_result_preview(name, &refusal);
        assert!(!truncated);
        assert_eq!(model, refusal.preview);
        assert_eq!(
            super::refusal_parts(name, &refusal),
            (reason, attachment.as_str())
        );
    }
    assert!(super::refusal_parts("process_exec", &refusal).1.is_empty());
    refusal.status = ToolResultStatus::Completed;
    assert!(super::refusal_parts("fs_edit", &refusal).1.is_empty());
}

#[test]
fn file_page_fact_keeps_the_same_model_bytes_on_first_send_and_replay() {
    for truncated in [false, true] {
        let mut old = result(format!("1: {}", "long guide 🌿 ".repeat(3000)));
        if truncated {
            old.declare_truncation(ToolTruncation::from_bytes(b"synthetic", 0));
        }
        let baseline = model_tool_result_preview("fs_read", &old);
        assert_eq!(baseline, (old.preview.clone(), truncated));
        for visible in [false, true] {
            let mut page = serde_json::to_value(&old).expect("legacy");
            page["visible_file_content"] = serde_json::json!(visible);
            let current: BoundedResult = serde_json::from_value(page.clone()).expect("read page");
            let bytes = serde_json::to_vec(&current).expect("persist");
            let replayed: BoundedResult = serde_json::from_slice(&bytes).expect("replay");
            assert_eq!(serde_json::to_value(&replayed).expect("wire"), page);
            for read in [&current, &replayed] {
                assert_eq!(model_tool_result_preview("fs_read", read), baseline);
            }
        }
    }
}
