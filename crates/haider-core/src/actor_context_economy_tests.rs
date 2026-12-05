#![allow(clippy::expect_used)]

use super::{
    Block, ContextCompactionTier, ContextEconomy, HarnessConfig, ImageBlockRef, Message,
    context_accounting, estimate_provider_request_input_tokens, remap_cache_boundaries_after_trim,
    structural_trim_batch, trim_stale_tool_pairs, trim_stale_tool_pairs_in_batches,
    trim_stale_tool_pairs_to_fit, with_structural_trim_view_epoch,
};
use haider_protocol::context::OutputSavings;
use haider_protocol::ids::{ArtifactRef, DeviceId, SessionId};

fn tool_call(call_id: &str) -> Message {
    Message::assistant(vec![Block::ToolCall {
        call_id: call_id.to_owned(),
        name: "read_file".into(),
        args: serde_json::json!({"path": format!("/{call_id}")}),
    }])
}

fn tool_result(call_id: &str, images: Vec<ImageBlockRef>) -> Message {
    Message::tool_result_with_images(
        call_id,
        format!("complete stale output for {call_id}"),
        false,
        images,
    )
}

#[test]
fn structural_trim_epoch_survives_restart_and_output_savings() {
    let output = || OutputSavings::from_provider_request_bytes("fixture", 100, 40, 60, true);
    for prior in [None, Some("snapshot-and-images".to_owned())] {
        let economy = ContextEconomy::default();
        assert_eq!(
            with_structural_trim_view_epoch(prior.clone(), &economy),
            prior
        );
        let (economy, _) = economy.record_tool_output(output());
        assert_eq!(
            with_structural_trim_view_epoch(prior.clone(), &economy),
            prior
        );
        let (economy, _) = economy.record_with_removed_tool_calls(
            ContextCompactionTier::StructuralTrim24,
            100,
            60,
            vec!["old-1".into()],
        );
        let epoch = with_structural_trim_view_epoch(prior.clone(), &economy);
        assert_ne!(epoch, prior, "a changed history needs its own view epoch");
        let restarted: ContextEconomy =
            serde_json::from_value(serde_json::to_value(&economy).expect("persist economy"))
                .expect("restore economy");
        assert_eq!(
            with_structural_trim_view_epoch(prior.clone(), &restarted),
            epoch
        );
        let (economy, _) = restarted.record_tool_output(output());
        assert_eq!(
            with_structural_trim_view_epoch(prior.clone(), &economy),
            epoch
        );
        // Providers may reuse call IDs after those old pairs were removed.
        let (economy, _) = economy.record_with_removed_tool_calls(
            ContextCompactionTier::StructuralTrim24,
            100,
            60,
            vec!["old-1".into()],
        );
        let repeated = with_structural_trim_view_epoch(prior.clone(), &economy);
        assert_ne!(repeated, epoch, "each trim declares a distinct operation");
        let (economy, _) = economy.record_tool_output(output());
        assert_eq!(
            with_structural_trim_view_epoch(prior.clone(), &economy),
            repeated
        );
        let (economy, _) = economy.record_with_removed_tool_calls(
            ContextCompactionTier::StructuralTrim12,
            60,
            30,
            vec!["old-2".into()],
        );
        assert_ne!(
            with_structural_trim_view_epoch(prior.clone(), &economy),
            repeated
        );
        let (economy, _) = economy.record(ContextCompactionTier::Summarize, 30, 10);
        assert_eq!(
            with_structural_trim_view_epoch(prior.clone(), &economy),
            prior
        );
        let (economy, _) = economy.record(ContextCompactionTier::StructuralTrim24, 10, 10);
        assert_eq!(
            with_structural_trim_view_epoch(prior.clone(), &economy),
            prior
        );
    }
}

#[test]
fn structural_trim_remaps_retry_and_nudge_boundaries() {
    let mut messages = Vec::new();
    for index in 0..36 {
        let call_id = format!("stale-{index}");
        messages.push(tool_call(&call_id));
        messages.push(tool_result(&call_id, Vec::new()));
    }
    let protected = messages.len();
    messages.push(Message::user_text("accepted current user"));
    messages.push(tool_call("active-1"));
    messages.push(tool_result("active-1", Vec::new()));
    let mut retry_end = messages.len();
    messages.push(tool_call("active-2"));
    messages.push(tool_result("active-2", Vec::new()));
    let mut nudge_start = messages.len();
    messages.push(Message::user_text("new uncached nudge"));
    let before = messages.len();
    let trimmed = trim_stale_tool_pairs_in_batches(&mut messages, protected, 24, 12);
    assert_eq!(trimmed.removed_pairs, 12);
    remap_cache_boundaries_after_trim(before - messages.len(), &mut nudge_start, &mut retry_end);
    let active_two = messages
        .iter()
        .position(|message| {
            message.blocks.iter().any(
                |block| matches!(block, Block::ToolCall { call_id, .. } if call_id == "active-2"),
            )
        })
        .expect("second active call preserved");
    let nudge = messages
        .iter()
        .position(|message| {
            message
                .blocks
                .iter()
                .any(|block| matches!(block, Block::Text { text } if text == "new uncached nudge"))
        })
        .expect("nudge preserved");
    assert_eq!(retry_end, active_two, "retry excludes later completed work");
    assert_eq!(
        nudge_start, nudge,
        "newest cacheable end excludes the new nudge"
    );
    for id in ["active-1", "active-2"] {
        assert_eq!(messages.iter().flat_map(|message| &message.blocks).filter(
            |block| matches!(block, Block::ToolCall { call_id, .. } | Block::ToolResult { call_id, .. } if call_id == id),
        ).count(), 2);
    }
}

#[test]
fn structural_trim_drops_only_old_complete_pairs_and_preserves_other_blocks() {
    let mut messages = Vec::new();
    let mut original_non_tool_blocks = Vec::new();
    for ordinal in 0..30 {
        let call_id = format!("call-{ordinal:02}");
        if ordinal == 0 {
            let prose = Block::Text {
                text: "analysis beside the oldest call stays byte-identical".into(),
            };
            original_non_tool_blocks.push(prose.clone());
            messages.push(Message::assistant(vec![
                prose,
                Block::ToolCall {
                    call_id: call_id.clone(),
                    name: "read_file".into(),
                    args: serde_json::json!({"path": "/oldest"}),
                },
            ]));
        } else {
            messages.push(tool_call(&call_id));
        }
        messages.push(tool_result(&call_id, Vec::new()));
    }
    messages.push(Message::assistant(vec![Block::ToolCall {
        call_id: "orphan-call".into(),
        name: "never_settled".into(),
        args: serde_json::json!({}),
    }]));
    let current_turn_start = messages.len();
    messages.push(Message::user_text("current user turn stays verbatim"));
    messages.push(tool_call("current-call"));
    messages.push(tool_result("current-call", Vec::new()));

    let outcome = trim_stale_tool_pairs(&mut messages, current_turn_start, 24);

    assert_eq!(outcome.removed_pairs, 6);
    assert_eq!(
        outcome.removed_tool_call_ids,
        (0..6)
            .map(|ordinal| format!("call-{ordinal:02}"))
            .collect::<Vec<_>>()
    );
    let remaining_non_tool_blocks = messages
        .iter()
        .flat_map(|message| &message.blocks)
        .filter(|block| !matches!(block, Block::ToolCall { .. } | Block::ToolResult { .. }))
        .cloned()
        .collect::<Vec<_>>();
    assert_eq!(
        remaining_non_tool_blocks,
        [
            original_non_tool_blocks,
            vec![Block::Text {
                text: "current user turn stays verbatim".into(),
            }]
        ]
        .concat()
    );
    assert!(
        messages.iter().flat_map(|message| &message.blocks).any(
            |block| matches!(block, Block::ToolCall { call_id, .. } if call_id == "orphan-call")
        )
    );
    assert_eq!(
        messages
            .iter()
            .flat_map(|message| &message.blocks)
            .filter(|block| matches!(block,
                Block::ToolCall { call_id, .. } | Block::ToolResult { call_id, .. }
                if call_id == "current-call"
            ))
            .count(),
        2,
        "current-turn pairs are outside the structural trim domain"
    );
    for ordinal in 6..30 {
        let call_id = format!("call-{ordinal:02}");
        let blocks = messages.iter().flat_map(|message| &message.blocks);
        assert_eq!(
            blocks
                .filter(|block| matches!(block,
                    Block::ToolCall { call_id: found, .. }
                    | Block::ToolResult { call_id: found, .. }
                    if found == &call_id
                ))
                .count(),
            2,
            "newest retained pair {call_id} stays complete"
        );
    }
}

#[test]
fn structural_trim_keeps_an_image_bearing_exchange_whole() {
    let image = ImageBlockRef {
        artifact: ArtifactRef::new("image-artifact"),
        media_type: "image/png".into(),
        width: 16,
        height: 16,
        byte_len: 32,
    };
    let mut messages = vec![
        tool_call("image-call"),
        tool_result("image-call", vec![image]),
        tool_call("discarded-call"),
        tool_result("discarded-call", Vec::new()),
        tool_call("newest-call"),
        tool_result("newest-call", Vec::new()),
        Message::user_text("current"),
    ];

    let outcome = trim_stale_tool_pairs(&mut messages, 6, 1);

    assert_eq!(outcome.removed_tool_call_ids, ["discarded-call"]);
    for call_id in ["image-call", "newest-call"] {
        assert_eq!(
            messages
                .iter()
                .flat_map(|message| &message.blocks)
                .filter(|block| matches!(block,
                    Block::ToolCall { call_id: found, .. }
                    | Block::ToolResult { call_id: found, .. }
                    if found == call_id
                ))
                .count(),
            2
        );
    }
}

#[test]
fn context_accounting_reports_headroom_and_the_next_mode_specific_tier() {
    let mut fast = HarnessConfig::for_session(
        SessionId::new("context-accounting-fast"),
        DeviceId::new("context-accounting-device"),
        1,
        1,
    );
    fast.context_window = Some(100_000);
    fast.reserved_output_tokens = 10_000;
    fast.structural_context_trimming = true;
    let accounting = context_accounting(&fast, 60_000, 100_000);
    assert_eq!(accounting.used_tokens, 60_000);
    assert_eq!(accounting.model_limit_tokens, 100_000);
    assert_eq!(accounting.remaining_tokens, 40_000);
    assert_eq!(accounting.usage_basis_points, 6_000);
    assert_eq!(
        accounting.next_tier,
        Some(ContextCompactionTier::StructuralTrim12)
    );
    assert_eq!(accounting.next_tier_at_tokens, Some(75_000));
    assert_eq!(accounting.tokens_until_next_tier, Some(15_000));

    fast.structural_context_trimming = false;
    let default = context_accounting(&fast, 60_000, 100_000);
    assert_eq!(default.next_tier, Some(ContextCompactionTier::Summarize));
    assert_eq!(default.next_tier_at_tokens, Some(85_000));
    assert_eq!(default.tokens_until_next_tier, Some(25_000));
}

#[test]
fn structural_measurement_reports_comparable_before_and_after_estimates() {
    let mut messages = Vec::new();
    for ordinal in 0..40 {
        let call_id = format!("measurement-call-{ordinal:02}");
        messages.push(tool_call(&call_id));
        messages.push(Message::tool_result(
            &call_id,
            format!("measurement-output-{ordinal:02}-{}", "z".repeat(4_096)),
            false,
        ));
    }
    messages.push(Message::user_text("measurement current turn"));
    let protected_start = messages.len().saturating_sub(1);
    let before = estimate_provider_request_input_tokens(&messages, &None, &[], &[]);
    let outcome = trim_stale_tool_pairs(&mut messages, protected_start, 24);
    let after = estimate_provider_request_input_tokens(&messages, &None, &[], &[]);

    assert_eq!(outcome.removed_pairs, 16);
    assert!(after < before);
    eprintln!(
        "structural_measurement before_estimated_tokens={before} after_estimated_tokens={after} saved_estimated_tokens={} saved_percent_basis_points={}",
        before.saturating_sub(after),
        u128::from(before.saturating_sub(after)).saturating_mul(10_000) / u128::from(before),
    );
}

#[test]
fn structural_benchmark_reports_cumulative_estimated_savings_per_million() {
    let mut messages = Vec::new();
    for ordinal in 0..120 {
        let call_id = format!("million-call-{ordinal:03}");
        messages.push(tool_call(&call_id));
        messages.push(Message::tool_result(
            &call_id,
            format!("million-output-{ordinal:03}-{}", "m".repeat(32_768)),
            false,
        ));
    }
    messages.push(Message::user_text("million-fixture current turn"));
    let protected_start = messages.len().saturating_sub(1);
    let before = estimate_provider_request_input_tokens(&messages, &None, &[], &[]);
    let tier_one = trim_stale_tool_pairs(&mut messages, protected_start, 24);
    let after_tier_one = estimate_provider_request_input_tokens(&messages, &None, &[], &[]);
    let tier_two = trim_stale_tool_pairs(&mut messages, protected_start, 12);
    let after_tier_two = estimate_provider_request_input_tokens(&messages, &None, &[], &[]);
    let (economy, _) = super::ContextEconomy::default().record(
        ContextCompactionTier::StructuralTrim24,
        before,
        after_tier_one,
    );
    let (economy, _) = economy.record(
        ContextCompactionTier::StructuralTrim12,
        after_tier_one,
        after_tier_two,
    );
    let saved_per_million = u128::from(economy.cumulative_estimated_tokens_saved)
        .saturating_mul(1_000_000)
        / u128::from(before.max(1));

    assert_eq!(tier_one.removed_pairs, 96);
    assert_eq!(tier_two.removed_pairs, 12);
    assert_eq!(
        economy.cumulative_estimated_tokens_saved,
        before.saturating_sub(after_tier_two)
    );
    assert!(before >= 980_000);
    assert!(after_tier_two < after_tier_one && after_tier_one < before);
    eprintln!(
        "context_economy_benchmark before_estimated_tokens={before} after_tier_one_estimated_tokens={after_tier_one} after_tier_two_estimated_tokens={after_tier_two} cumulative_estimated_tokens_saved={} estimated_tokens_saved_per_million={saved_per_million}",
        economy.cumulative_estimated_tokens_saved,
    );
}

/// Lane 973-anthropic-cache. MUTATION CHECK: trimming whenever any pair
/// exceeds the retained count (batch one) makes the steady-state loop below
/// rewrite the prefix on every new stale pair.
#[test]
fn structural_trim_rewrites_history_once_per_batch_not_once_per_turn() {
    let batch = structural_trim_batch(24);
    assert_eq!(batch, 12);
    assert_eq!(structural_trim_batch(12), 6);
    assert_eq!(structural_trim_batch(1), 1);
    let mut messages = Vec::new();
    let mut next = 0_usize;
    let mut push_pair = |messages: &mut Vec<Message>| {
        let call_id = format!("batch-call-{next:03}");
        next += 1;
        messages.push(tool_call(&call_id));
        messages.push(tool_result(&call_id, Vec::new()));
    };
    for _ in 0..30 {
        push_pair(&mut messages);
    }
    let protected = |messages: &Vec<Message>| messages.len();
    let start = protected(&messages);
    let untouched = trim_stale_tool_pairs_in_batches(&mut messages, start, 24, batch);
    assert_eq!(
        untouched.removed_pairs, 0,
        "below a full batch nothing moves"
    );
    assert_eq!(messages.len(), 60);
    let mut rewrites = Vec::new();
    for turn in 0..30 {
        push_pair(&mut messages);
        let before = messages.clone();
        let start = protected(&messages);
        let outcome = trim_stale_tool_pairs_in_batches(&mut messages, start, 24, batch);
        if outcome.removed_pairs > 0 {
            assert_eq!(messages.len(), 48, "a batch trims back to exactly 24 pairs");
            rewrites.push(turn);
        } else {
            assert_eq!(
                messages, before,
                "between batches the prefix is byte-stable"
            );
        }
    }
    // 30 + 6 = 36 eligible at turn 5, then every 12 aged pairs.
    assert_eq!(rewrites, vec![5, 17, 29]);
}

/// The same selector runs at accepted-turn entry and after tool-result growth.
/// Every 1..5 under-batch excess must yield to capacity, retaining the quota.
#[test]
fn structural_trim_capacity_precedes_the_batch_minimum() {
    for retained in [12, 24] {
        for excess in 1..=5 {
            for growing in [false, true] {
                for needed in 1..=excess {
                    let mut messages = Vec::new();
                    for n in 0..retained + excess {
                        let id = format!("capacity-{n:02}");
                        messages.push(tool_call(&id));
                        messages.push(tool_result(&id, Vec::new()));
                    }
                    let protected = messages.len();
                    messages.push(Message::user_text("accepted current user"));
                    if growing {
                        messages.push(tool_call("active"));
                        messages.push(tool_result("active", Vec::new()));
                    }
                    let original = messages.clone();
                    let allowance = original.len() - needed * 2;
                    let outcome = trim_stale_tool_pairs_to_fit(
                        &mut messages,
                        protected,
                        retained,
                        structural_trim_batch(retained),
                        |projection| projection.len() <= allowance,
                    );
                    assert_eq!(outcome.removed_pairs, needed, "smallest trim that fits");
                    assert_eq!(outcome.removed_messages_before_protected_start, needed * 2);
                    assert_eq!(
                        outcome.removed_tool_call_ids,
                        (0..needed)
                            .map(|n| format!("capacity-{n:02}"))
                            .collect::<Vec<_>>()
                    );
                    assert_eq!(
                        messages,
                        original[needed * 2..],
                        "all retained content is identical"
                    );
                    let saved = messages.clone();
                    let outcome = trim_stale_tool_pairs_to_fit(
                        &mut messages,
                        protected - needed * 2,
                        retained,
                        structural_trim_batch(retained),
                        |projection| projection.len() <= allowance,
                    );
                    assert_eq!(
                        outcome.removed_pairs, 0,
                        "no second rewrite on unchanged content"
                    );
                    assert_eq!(messages, saved);
                }
            }
        }
    }
}

#[test]
fn structural_trim_capacity_keeps_batching_and_protections() {
    for excess in [0, 1, 5, 6, 9] {
        let mut messages = Vec::new();
        for n in 0..12 + excess {
            let id = format!("negative-{n:02}");
            messages.push(tool_call(&id));
            messages.push(tool_result(&id, Vec::new()));
        }
        let protected = messages.len();
        messages.push(Message::user_text("current"));
        let original = messages.clone();
        let outcome = trim_stale_tool_pairs_to_fit(&mut messages, protected, 12, 6, |_| true);
        assert_eq!(outcome.removed_pairs, if excess >= 6 { excess } else { 0 });
        if excess < 6 {
            assert_eq!(messages, original);
        }
        // No sufficient safe trim: leave the under-batch history intact for compaction.
        let mut messages = original.clone();
        let outcome = trim_stale_tool_pairs_to_fit(&mut messages, protected, 12, 6, |_| false);
        assert_eq!(outcome.removed_pairs, if excess >= 6 { excess } else { 0 });
    }
    let image = ImageBlockRef {
        artifact: ArtifactRef::new("protected"),
        media_type: "image/png".into(),
        width: 1,
        height: 1,
        byte_len: 1,
    };
    let mut messages = vec![
        tool_call("image"),
        tool_result("image", vec![image]),
        tool_call("ambiguous"),
        tool_call("ambiguous"),
        tool_result("ambiguous", Vec::new()),
        tool_call("orphan"),
        tool_result("result-only", Vec::new()),
        tool_result("backwards", Vec::new()),
        tool_call("backwards"),
    ];
    let protected_content = messages.clone();
    for n in 0..13 {
        let id = format!("safe-{n:02}");
        messages.push(tool_call(&id));
        messages.push(tool_result(&id, Vec::new()));
    }
    let protected = messages.len();
    messages.push(Message::user_text("current"));
    messages.push(tool_call("active"));
    messages.push(tool_result("active", Vec::new()));
    let allowance = messages.len() - 2;
    let outcome =
        trim_stale_tool_pairs_to_fit(&mut messages, protected, 12, 6, |p| p.len() <= allowance);
    assert_eq!(outcome.removed_tool_call_ids, ["safe-00"]);
    assert_eq!(messages[..protected_content.len()], protected_content);
    assert_eq!(
        messages[messages.len() - 2..],
        [tool_call("active"), tool_result("active", Vec::new())]
    );
}
