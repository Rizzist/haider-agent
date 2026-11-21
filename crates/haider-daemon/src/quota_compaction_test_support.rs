//! Exercise both production compaction request builders with quota admission.
use super::*;

pub(crate) async fn compact(
    store: HubStoreHandle,
    provider: Arc<dyn Provider>,
    provider_name: &str,
    model: &str,
) -> Result<haider_core::ContextCompactionOutcome, ContextCompactionError> {
    let run_id = RunId::new("rebind-test-run");
    static NEXT_OPERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let namespace = format!(
        "quota-catalog-{}-{}",
        store.worker_generation(),
        NEXT_OPERATION.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
    );
    let device_id = DeviceId::new(namespace.clone());
    let intent = haider_protocol::history::CompactionIntent {
        operation_id: namespace.clone(),
        covers_from: haider_protocol::ids::NodeId::new("quota-from"),
        covers_to: haider_protocol::ids::NodeId::new("quota-to"),
        resume_cause: CompactionResume::ManualIdle,
    };
    let compactor = DaemonContextCompactor {
        selection_epoch: None,
        store,
        provider,
        model: model.into(),
        max_tokens: 4096,
        provider_deadline: None,
        provider_deadline_guard: None,
        provider_budget_guard: None,
        context_window: Some(32768),
        reserved_output_tokens: 4096,
        structural_context_trimming: false,
        post_compaction_system_prompt: Some("quota catalog test".into()),
        post_compaction_volatile_tail: None,
        post_compaction_grant_scope: "quota-catalog".into(),
        post_compaction_tools: Arc::from([]),
        post_compaction_tool_digest: canonical_tool_definitions_digest(&[]),
        reasoning_settings: "default".into(),
        cache_expected_later_reads: 2,
        cache_reuse_gap_ms: None,
        cache_cohort: None,
        device_id,
        event_ids: Arc::new(EventIdGenerator::new(format!("{namespace}-event"))),
        agent_id: None,
        branch_id: None,
        usage_scope: UsageScope {
            provider: provider_name.into(),
            ..Default::default()
        },
        usage_account: Some(haider_protocol::ids::CredentialAlias::new("b")),
        account_incarnation: None,
        turn_ordinal: 1,
        request_ordinals: ProviderRequestOrdinal::new(0),
        turn_trace: None,
    };
    super::cu1_image_runtime_tests::seed_compaction_run(
        &compactor.store,
        &compactor.device_id,
        &run_id,
        &intent,
        &namespace,
    )
    .await;
    let economy = haider_protocol::context::ContextEconomy::default();
    compactor
        .compact(ContextCompactionRequest {
            run_id: &run_id,
            intent: &intent,
            covered_messages: vec![Message::user_text("Preserve current account facts")],
            retained_messages: Vec::new(),
            attachments: Vec::new(),
            image_projection: Default::default(),
            latest_compaction_summary_end: None,
            economy_before: &economy,
        })
        .await
}
