//! Both structural tiers during one active tool loop must preserve cache continuity.
use super::*;
use haider_protocol::context::{
    CONTEXT_SAVINGS_EXTENSION_KIND, ContextCompactionTier, ContextSavingsEvent,
};

#[tokio::test]
async fn anthropic_cache_fast_mode_long_tool_loop_crosses_both_trim_tiers() {
    let plan = Arc::new(|turn| if turn < 36 { vec![1] } else { vec![1; 30] });
    // Each read has a distinct path, with the same five fixture sizes repeated.
    let mut world = CacheWorld::boot_with_files("trim-loop", plan, true, 66).await;
    for turn in 0..36 {
        world
            .run_turn(turn, &format!("Build old history, step {turn}."))
            .await;
    }
    let used = world.latest_used_tokens().await.expect("context footprint");
    world
        .factory
        .context_window
        .store(used * 100 / 65, std::sync::atomic::Ordering::SeqCst);
    world
        .run_turn(36, "Read the remaining files in one active turn.")
        .await;
    let summary = report("fast-long-tool-loop", &world);
    world.fake.task.abort();
    assert_eq!(summary.rows.len(), 36 * 2 + 31);
    let records = world.records();
    let active_reads = completed_read_ids(&records, 36);
    assert_eq!(active_reads.len(), 30, "every active read must complete");
    let events = world
        .store()
        .read(&world.session_id, 0, JOURNAL_PAGE)
        .await
        .expect("journal");
    let tiers = events
        .iter()
        .filter_map(|event| match event.payload.decode_event().ok()? {
            EventPayload::Item(haider_protocol::item::ItemEvent::Completed {
                item: haider_protocol::item::TurnItem::Extension { kind, data },
                ..
            }) if kind == CONTEXT_SAVINGS_EXTENSION_KIND => {
                serde_json::from_value::<ContextSavingsEvent>(data)
                    .ok()?
                    .conversation()
                    .map(|(tier, _)| tier)
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    save("fast-long-tool-loop-tiers.json", &json!({"tiers":tiers}));
    assert_eq!(
        tiers,
        vec![
            ContextCompactionTier::StructuralTrim24,
            ContextCompactionTier::StructuralTrim12
        ]
    );
    assert_cold_then_warm(&summary.rows);
    assert_no_unchanged_busts(&summary);
    assert_eq!(
        summary.rewrites.len(),
        2,
        "one history rewrite per structural trim"
    );
}
