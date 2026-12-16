#![allow(clippy::expect_used)]

use super::*;
use haider_protocol::envelope::write_envelope_messagepack;

#[test]
fn test_override_keeps_a_pinned_tranche() {
    use haider_protocol::request_budget::RequestBudgetV1;
    let pinned = RequestBudgetV1 {
        tranche: 40,
        hard_cap: 96,
    };
    assert_eq!(
        request_budget_with_test_override(Some(pinned), Some(80)),
        Some(RequestBudgetV1 {
            tranche: 40,
            hard_cap: 80
        })
    );
    assert_eq!(
        request_budget_with_test_override(Some(pinned), Some(20)),
        Some(RequestBudgetV1 {
            tranche: 20,
            hard_cap: 20
        })
    );
    assert_eq!(
        request_budget_with_test_override(Some(pinned), None),
        Some(pinned)
    );
    assert_eq!(
        request_budget_with_test_override(None, Some(5)),
        Some(RequestBudgetV1 {
            tranche: 5,
            hard_cap: 5
        })
    );
}

#[derive(Clone)]
struct CountingTurnSetupStore {
    inner: haider_core::SqliteStoreHandle,
    reducer_starts: Arc<StdMutex<Vec<u64>>>,
}

impl CountingTurnSetupStore {
    fn new(inner: haider_core::SqliteStoreHandle) -> Self {
        Self {
            inner,
            reducer_starts: Arc::new(StdMutex::new(Vec::new())),
        }
    }

    fn take_reducer_starts(&self) -> Vec<u64> {
        std::mem::take(&mut *self.reducer_starts.lock().expect("counting reducer lock"))
    }
}

#[async_trait]
impl StoreHandle for CountingTurnSetupStore {
    async fn append(
        &self,
        envelopes: &mut [RawEnvelope],
    ) -> Result<haider_core::CommittedRange, HaiderError> {
        StoreHandle::append(&self.inner, envelopes).await
    }

    async fn read(
        &self,
        session_id: &SessionId,
        since_seq: u64,
        limit: usize,
    ) -> Result<Vec<RawEnvelope>, HaiderError> {
        StoreHandle::read(&self.inner, session_id, since_seq, limit).await
    }

    async fn read_reducer_page_with_boundary(
        &self,
        session_id: &SessionId,
        cursor: haider_core::ReducerPageCursor,
        limit: usize,
        byte_budget: usize,
        payload_kinds: &'static [&'static str],
    ) -> Result<haider_core::ReducerPage, HaiderError> {
        self.reducer_starts
            .lock()
            .expect("counting reducer lock")
            .push(cursor.after_seq);
        StoreHandle::read_reducer_page_with_boundary(
            &self.inner,
            session_id,
            cursor,
            limit,
            byte_budget,
            payload_kinds,
        )
        .await
    }

    async fn latest_seq(&self, session_id: &SessionId) -> Result<u64, HaiderError> {
        StoreHandle::latest_seq(&self.inner, session_id).await
    }

    async fn branch_lineage(
        &self,
        session_id: &SessionId,
        branch_id: Option<&BranchId>,
    ) -> Result<Vec<haider_protocol::branch::BranchDescriptor>, HaiderError> {
        StoreHandle::branch_lineage(&self.inner, session_id, branch_id).await
    }
}

fn setup_reduction_envelope(
    seq: u64,
    run_id: Option<RunId>,
    branch_id: Option<BranchId>,
    agent_id: Option<AgentId>,
    committed_at_ms: u64,
    payload: serde_json::Value,
) -> RawEnvelope {
    RawEnvelope {
        schema_version: SCHEMA_VERSION,
        event_id: EventId::new(format!("setup-reduction-{seq}")),
        seq,
        session_id: SessionId::new("setup-reduction-session"),
        branch_id,
        run_id,
        agent_id,
        device_id: DeviceId::new("setup-reduction-device"),
        authority_epoch: 0,
        worker_generation: 1,
        causation_id: None,
        correlation_id: None,
        committed_at_ms,
        render: RenderTargets {
            ui: false,
            durable: true,
            prompt: PromptRender::Omit,
        },
        payload: payload.into(),
    }
}

fn replace_turn_setup_envelope(root: &std::path::Path, replacement: &RawEnvelope) {
    let mut encoded_replacement = Vec::new();
    write_envelope_messagepack(&mut encoded_replacement, replacement)
        .expect("encode turn-setup replacement");
    let raw =
        rusqlite::Connection::open(root.join("store.sqlite")).expect("open raw turn-setup journal");
    raw.execute(
        "UPDATE events SET envelope_json = ?3, event_id = ?4
         WHERE session_id = ?1 AND seq = ?2",
        rusqlite::params![
            replacement.session_id.as_str(),
            i64::try_from(replacement.seq).expect("test seq fits SQLite"),
            encoded_replacement,
            replacement.event_id.as_str(),
        ],
    )
    .expect("replace durable turn-setup envelope");
}

fn setup_reduction_usage(scope: UsageScope, history_message_count: u64) -> Usage {
    Usage {
        input: 10,
        output: 2,
        reasoning: 0,
        cached: 0,
        source: haider_protocol::provider::UsageSource::ProviderReported,
        account: None,
        accounts: Vec::new(),
        normalized: None,
        scope: Some(scope),
        cache_cost: None,
        request: Some(RequestUsage {
            ordinal: 1,
            input: 10,
            output: 2,
            reasoning: None,
            cached: None,
            source: haider_protocol::provider::UsageSource::ProviderReported,
            account: None,
            normalized: None,
            cache_cost: None,
            cache: Some(haider_protocol::provider::CacheRequestDiagnosticV1 {
                history_message_count,
                stable_prefix_tokens: 8,
                breakpoint_hashes: haider_protocol::provider::CacheBreakpointHashesV1::default(),
                cache_domain_hash: Some(format!("domain-{history_message_count}")),
                cache_domain_changed: Some(false),
                previous_breakpoint: None,
                prefix_match: haider_protocol::provider::CachePrefixMatchV1::Same,
                control: CacheControlObservationV1::NotRequired,
                cacheable_minimum_tokens: None,
                reuse_gap_ms: None,
                rewarm: None,
                classification: None,
            }),
            orchestration: None,
        }),
    }
}

#[tokio::test]
async fn fused_turn_setup_reduction_preserves_every_standalone_head() {
    let current_run = RunId::new("setup-current");
    let current_branch = BranchId::new("setup-main");
    let selector = TurnSetupReductionSelector {
        run_id: current_run.clone(),
        branch_id: Some(current_branch.clone()),
        agent_id: None,
        provider: "provider-a".into(),
        model: "model-a".into(),
        account_scope: None,
        auth_scope: "api_key".into(),
    };
    let mut reduction = TurnSetupReduction::new(selector);
    let instruction_fact = ProjectInstructionsLoaded {
        files: vec![
            haider_protocol::project_instructions::ProjectInstructionFileFact {
                path: "AGENTS.md".into(),
                digest: "instruction-digest".into(),
                bytes: 17,
                truncated: false,
            },
        ],
    };
    reduction
        .observe_envelope(setup_reduction_envelope(
            1,
            Some(current_run.clone()),
            Some(current_branch.clone()),
            None,
            1,
            instruction_fact
                .to_payload_value()
                .expect("instruction payload"),
        ))
        .expect("reduce instruction fact");

    let effect = EffectId::new("setup-effect");
    let menu_id = MenuId::new("setup-menu");
    let tool_payloads = [
        EventPayload::Effect(EffectPhase::Intent(EffectIntent {
            effect: effect.clone(),
            class: EffectClass::FsWrite,
            summary: "write setup".into(),
            args_digest: "args-digest".into(),
            workspace_revision: None,
        })),
        EventPayload::Effect(EffectPhase::Authorized {
            effect: effect.clone(),
            verdict: AuthorizationVerdict::Ask {
                menu: menu_id.clone(),
            },
        }),
        EventPayload::MenuOpened(Menu {
            id: menu_id.clone(),
            kind: MenuKind::Permission {
                effect_summary: "write setup".into(),
                file_review: None,
            },
            title: "Allow write".into(),
            body: Vec::new(),
            options: vec![MenuOption {
                key: "always".into(),
                label: "Always".into(),
                detail: None,
                decision: Some(DecisionKind::AllowAlways),
            }],
            blocking: true,
            scope: MenuScope::Session,
            origin: "setup-test".into(),
            ttl_ms: None,
            timeout_option: None,
        }),
        EventPayload::MenuAnswered(MenuAnswer {
            menu: menu_id.clone(),
            option_key: Some("always".into()),
            option_index: 0,
            value: None,
            via: AnswerVia::Rpc,
        }),
        EventPayload::Effect(EffectPhase::Outcome {
            effect: effect.clone(),
            outcome: EffectOutcome::Ok,
            freshness: Some(FileFreshness {
                path: "src/lib.rs".into(),
                digest: "fresh-digest".into(),
                shown_prefix_bytes: None,
            }),
            workspace_mutation: None,
        }),
        EventPayload::UserMessage {
            text: "/mobile-use".into(),
            attachments: Vec::new(),
            mode: DeliveryMode::Steer,
        },
    ];
    for (offset, payload) in tool_payloads.into_iter().enumerate() {
        let seq = u64::try_from(offset).expect("small offset") + 2;
        reduction
            .observe_envelope(setup_reduction_envelope(
                seq,
                Some(current_run.clone()),
                Some(current_branch.clone()),
                None,
                seq,
                serde_json::to_value(payload).expect("tool payload"),
            ))
            .expect("reduce tool payload");
    }

    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("wall clock")
        .as_millis();
    let now_ms = u64::try_from(now_ms).expect("test clock fits u64");
    let matching_scope = UsageScope {
        provider: "provider-a".into(),
        model: "model-a".into(),
        account_scope: None,
        auth_scope: "api_key".into(),
        cache_epoch: "matching-epoch".into(),
        stable_prefix_tokens: 55,
        ..UsageScope::default()
    };
    reduction
        .observe_envelope(setup_reduction_envelope(
            8,
            Some(RunId::new("setup-previous")),
            Some(current_branch.clone()),
            None,
            now_ms.saturating_sub(1_000),
            serde_json::to_value(EventPayload::Usage(setup_reduction_usage(
                matching_scope.clone(),
                41,
            )))
            .expect("matching usage"),
        ))
        .expect("reduce matching usage");
    let mut delegated_matching_scope = matching_scope.clone();
    delegated_matching_scope.request_kind = UsageRequestKind::DelegatedAgent;
    delegated_matching_scope.agent = Some(AgentId::new("setup-agent"));
    reduction
        .observe_envelope(setup_reduction_envelope(
            9,
            Some(RunId::new("setup-delegated")),
            Some(current_branch.clone()),
            Some(AgentId::new("setup-agent")),
            now_ms.saturating_sub(250),
            serde_json::to_value(EventPayload::Usage(setup_reduction_usage(
                delegated_matching_scope,
                99,
            )))
            .expect("delegated usage"),
        ))
        .expect("reduce delegated usage");
    let mut provider_mismatch = matching_scope.clone();
    provider_mismatch.provider = "provider-b".into();
    provider_mismatch.cache_epoch = "provider-mismatch".into();
    let mut model_mismatch = matching_scope.clone();
    model_mismatch.model = "model-b".into();
    model_mismatch.cache_epoch = "model-mismatch".into();
    let mut account_mismatch = matching_scope.clone();
    account_mismatch.account_scope =
        Some(haider_protocol::ids::CredentialAlias::new("other-account"));
    account_mismatch.cache_epoch = "account-mismatch".into();
    let mut auth_mismatch = matching_scope.clone();
    auth_mismatch.auth_scope = "oauth_subscription".into();
    auth_mismatch.cache_epoch = "auth-mismatch".into();
    for (offset, (scope, history_message_count)) in [
        (provider_mismatch, 91),
        (model_mismatch, 92),
        (account_mismatch, 93),
        (auth_mismatch, 94),
    ]
    .into_iter()
    .enumerate()
    {
        let seq = u64::try_from(offset).expect("small offset") + 10;
        reduction
            .observe_envelope(setup_reduction_envelope(
                seq,
                Some(RunId::new(format!("setup-mismatch-{offset}"))),
                Some(current_branch.clone()),
                None,
                now_ms,
                serde_json::to_value(EventPayload::Usage(setup_reduction_usage(
                    scope,
                    history_message_count,
                )))
                .expect("one-field mismatch usage"),
            ))
            .expect("reduce one-field mismatch usage");
    }
    let mut current_run_scope = matching_scope;
    current_run_scope.agent = Some(AgentId::new("setup-current-agent"));
    reduction
        .observe_envelope(setup_reduction_envelope(
            14,
            Some(current_run.clone()),
            Some(current_branch.clone()),
            Some(AgentId::new("setup-current-agent")),
            now_ms,
            serde_json::to_value(EventPayload::Usage(setup_reduction_usage(
                current_run_scope,
                100,
            )))
            .expect("current-run usage"),
        ))
        .expect("reduce current-run usage");
    let block = haider_protocol::cache::ProviderViewBlockRefV1::for_bytes(b"setup-view");
    let provider_view = ProviderViewLedgerV1 {
        provider: "provider-a".into(),
        model: "model-a".into(),
        max_tokens: 4_096,
        dialect: "setup-dialect".into(),
        serialization_version: "setup-v1".into(),
        header_epoch: "setup-header".into(),
        cache_epoch: "matching-epoch".into(),
        compaction_epoch: "root".into(),
        reasoning_retention: "setup-retention".into(),
        account_scope: None,
        stable_history_end: 1,
        current_user_start: 1,
        latest_compaction_summary_end: None,
        trim_sentinel: "root".into(),
        boundaries: Vec::new(),
        system_block: block.clone(),
        tool_schema_block: block,
        history_blocks: Vec::new(),
        storage: None,
    };
    let provider_view_item = ProviderViewAttemptV1 {
        ordinal: 1,
        view: provider_view.clone(),
    }
    .extension_item()
    .expect("provider-view item");
    reduction
        .observe_envelope(setup_reduction_envelope(
            15,
            Some(RunId::new("setup-provider-view")),
            Some(current_branch.clone()),
            None,
            now_ms,
            serde_json::to_value(EventPayload::Item(ItemEvent::Completed {
                item_id: ItemId::new("setup-provider-view-item"),
                item: provider_view_item,
            }))
            .expect("provider-view payload"),
        ))
        .expect("reduce provider view");
    let transition = CacheEpochTransitionV1 {
        reason: CacheEpochTransitionReason::InstructionsChanged,
        planned: false,
        changed_fields: vec!["instructions".into()],
        invalidated_stable_tokens: 55,
        rewarm_cost_usd: None,
        rewarm_base_input_equivalent_tokens: None,
        transition_id: "setup-transition".into(),
        from_cache_epoch: Some("matching-epoch".into()),
        to_cache_epoch: None,
    };
    let transition_item = transition.extension_item().expect("transition item");
    reduction
        .observe_envelope(setup_reduction_envelope(
            16,
            Some(current_run),
            Some(current_branch),
            None,
            now_ms,
            serde_json::to_value(EventPayload::Item(ItemEvent::Completed {
                item_id: ItemId::new("setup-transition-item"),
                item: transition_item,
            }))
            .expect("transition payload"),
        ))
        .expect("reduce transition");

    assert_eq!(
        reduction.same_run_instruction_fact,
        Some(instruction_fact.clone())
    );
    assert_eq!(reduction.latest_instruction_fact, Some(instruction_fact));
    let durable = reduction.durable_tool_state();
    assert!(durable.mobile_use_active);
    assert_eq!(
        durable.bindings.get(&menu_id),
        Some(&(EffectClass::FsWrite, "args-digest".into()))
    );
    assert_eq!(
        durable.freshness.get("src/lib.rs"),
        Some(&FileFreshness {
            path: "src/lib.rs".into(),
            digest: "fresh-digest".into(),
            shown_prefix_bytes: None,
        })
    );
    assert_eq!(
        durable.grants,
        vec![SessionGrant::for_effect(
            EffectClass::FsWrite,
            "args-digest"
        )]
    );
    assert_eq!(
        reduction
            .latest_main_usage_scope
            .as_ref()
            .map(|scope| scope.cache_epoch.as_str()),
        Some("auth-mismatch")
    );
    let (previous, previous_provider_view, rewarm) = reduction.prior_cache_request_context();
    assert_eq!(
        previous,
        Some(PreviousCacheRequest {
            history_message_count: 41,
            breakpoint_hashes: haider_protocol::provider::CacheBreakpointHashesV1::default(),
            cache_domain_hash: Some("domain-41".into()),
        })
    );
    assert_eq!(previous_provider_view, Some(provider_view));
    assert_eq!(rewarm, Some(CacheRewarmReasonV1::ConfigurationChange));
    assert!(reduction.cache_transition_was_emitted(&transition));
    assert!(
        reduction
            .prior_cache_domain_gap_ms()
            .is_some_and(|gap| { (250..5_000).contains(&gap) })
    );

    let appended_transition = CacheEpochTransitionV1 {
        reason: CacheEpochTransitionReason::Compaction,
        planned: true,
        transition_id: "setup-appended-transition".into(),
        ..transition.clone()
    };
    reduction.record_cache_transition(&appended_transition);
    assert!(reduction.cache_transition_was_emitted(&appended_transition));
    assert_eq!(
        reduction.prior_cache_request_context().2,
        Some(CacheRewarmReasonV1::PlannedCompaction)
    );
    let appended_instructions = ProjectInstructionsLoaded::default();
    reduction.record_instruction_fact(appended_instructions.clone());
    assert_eq!(
        reduction.same_run_instruction_fact,
        Some(appended_instructions.clone())
    );
    assert_eq!(
        reduction.latest_instruction_fact,
        Some(appended_instructions)
    );

    // The production SQLite seam samples the durable head and its event id
    // under the same connection lock as the filtered suffix. Prove every
    // paths: cold replay, exact hit, revision mismatch invalidation, suffix
    // advance, and a real store close/reopen with a fresh daemon cache.
    let root = tempfile::tempdir().expect("turn-setup cache profile");
    let sqlite = haider_core::SqliteStoreHandle::open(root.path())
        .await
        .expect("turn-setup cache store");
    let store = CountingTurnSetupStore::new(sqlite.clone());
    let session_id = SessionId::new("setup-reduction-session");
    let cached_branch = BranchId::new("setup-cache-branch");
    let cached_selector = |run: &str| TurnSetupReductionSelector {
        run_id: RunId::new(run),
        branch_id: Some(cached_branch.clone()),
        agent_id: None,
        provider: "provider-a".into(),
        model: "model-a".into(),
        account_scope: None,
        auth_scope: "api_key".into(),
    };
    let first_fact = ProjectInstructionsLoaded {
        files: vec![
            haider_protocol::project_instructions::ProjectInstructionFileFact {
                path: "FIRST.md".into(),
                digest: "first-digest".into(),
                bytes: 5,
                truncated: false,
            },
        ],
    };
    let mut first = [setup_reduction_envelope(
        0,
        Some(RunId::new("setup-cache-run-1")),
        Some(cached_branch.clone()),
        None,
        1,
        first_fact
            .to_payload_value()
            .expect("first instruction payload"),
    )];
    first[0].event_id = EventId::new("setup-cache-first");
    first[0].worker_generation = sqlite.worker_generation();
    StoreHandle::append(&store, &mut first)
        .await
        .expect("append first cache fact");

    let cache = TurnSetupReductionCache::default();
    let cold = reduce_turn_setup_journal_cached(
        &store,
        &session_id,
        &cache,
        cached_selector("setup-cache-run-1"),
    )
    .await
    .expect("cold turn-setup replay");
    assert_eq!(cold.same_run_instruction_fact, Some(first_fact.clone()));
    assert_eq!(store.take_reducer_starts(), vec![0, 1]);

    let retargeted = reduce_turn_setup_journal_cached(
        &store,
        &session_id,
        &cache,
        cached_selector("setup-cache-run-2"),
    )
    .await
    .expect("exact turn-setup cache hit");
    assert_eq!(retargeted.same_run_instruction_fact, None);
    assert_eq!(retargeted.latest_instruction_fact, Some(first_fact.clone()));
    assert_eq!(store.take_reducer_starts(), vec![1]);

    let key = TurnSetupReductionKey::from(&cached_selector("setup-cache-run-2"));
    cache
        .entries
        .lock()
        .await
        .reductions
        .get_mut(&(session_id.clone(), key))
        .expect("cached reduction")
        .revision
        .as_mut()
        .expect("exact cached revision")
        .head_event_id = EventId::new("forged-same-sequence-revision");
    let repaired = reduce_turn_setup_journal_cached(
        &store,
        &session_id,
        &cache,
        cached_selector("setup-cache-run-2"),
    )
    .await
    .expect("revision mismatch replays from zero");
    assert_eq!(repaired.latest_instruction_fact, Some(first_fact));
    assert_eq!(store.take_reducer_starts(), vec![1, 0, 1]);

    let second_fact = ProjectInstructionsLoaded {
        files: vec![
            haider_protocol::project_instructions::ProjectInstructionFileFact {
                path: "SECOND.md".into(),
                digest: "second-digest".into(),
                bytes: 6,
                truncated: false,
            },
        ],
    };
    let mut second = [setup_reduction_envelope(
        0,
        Some(RunId::new("setup-cache-run-2")),
        Some(cached_branch.clone()),
        None,
        2,
        second_fact
            .to_payload_value()
            .expect("second instruction payload"),
    )];
    second[0].event_id = EventId::new("setup-cache-second");
    second[0].worker_generation = sqlite.worker_generation();
    StoreHandle::append(&store, &mut second)
        .await
        .expect("append cache suffix");
    let advanced = reduce_turn_setup_journal_cached(
        &store,
        &session_id,
        &cache,
        cached_selector("setup-cache-run-2"),
    )
    .await
    .expect("head advance replays suffix");
    assert_eq!(
        advanced.same_run_instruction_fact,
        Some(second_fact.clone())
    );
    assert_eq!(advanced.latest_instruction_fact, Some(second_fact.clone()));
    assert_eq!(store.take_reducer_starts(), vec![1, 2]);

    drop(store);
    sqlite.close().await.expect("close first daemon store");
    let restarted_sqlite = haider_core::SqliteStoreHandle::open(root.path())
        .await
        .expect("reopen daemon store");
    let restarted_store = CountingTurnSetupStore::new(restarted_sqlite.clone());
    let restarted_cache = TurnSetupReductionCache::default();
    let restarted = reduce_turn_setup_journal_cached(
        &restarted_store,
        &session_id,
        &restarted_cache,
        cached_selector("setup-cache-run-2"),
    )
    .await
    .expect("restart replays durable authority");
    assert_eq!(restarted.same_run_instruction_fact, Some(second_fact));
    assert_eq!(restarted_store.take_reducer_starts(), vec![0, 2]);
    drop(restarted_store);
    restarted_sqlite
        .close()
        .await
        .expect("close restarted daemon store");
}

#[tokio::test]
async fn turn_setup_reduction_revalidates_an_advanced_cached_boundary() {
    for appended_count in 1..=3_u64 {
        let root = tempfile::tempdir().expect("turn-setup revision profile");
        let sqlite = haider_core::SqliteStoreHandle::open(root.path())
            .await
            .expect("turn-setup revision store");
        let worker_generation = sqlite.worker_generation();
        let store = CountingTurnSetupStore::new(sqlite.clone());
        let session_id = SessionId::new("setup-reduction-session");
        let branch_id = BranchId::new(format!("setup-advanced-revision-branch-{appended_count}"));
        let run_id = RunId::new(format!("setup-advanced-revision-run-{appended_count}"));
        let selector = TurnSetupReductionSelector {
            run_id: run_id.clone(),
            branch_id: Some(branch_id.clone()),
            agent_id: None,
            provider: "provider-a".into(),
            model: "model-a".into(),
            account_scope: None,
            auth_scope: "api_key".into(),
        };
        let original_fact = ProjectInstructionsLoaded {
            files: vec![
                haider_protocol::project_instructions::ProjectInstructionFileFact {
                    path: "ORIGINAL.md".into(),
                    digest: "original-digest".into(),
                    bytes: 8,
                    truncated: false,
                },
            ],
        };
        let mut original = [setup_reduction_envelope(
            0,
            Some(run_id.clone()),
            Some(branch_id.clone()),
            None,
            1,
            original_fact
                .to_payload_value()
                .expect("original instruction payload"),
        )];
        original[0].event_id = EventId::new(format!("setup-advanced-original-{appended_count}"));
        original[0].worker_generation = worker_generation;
        StoreHandle::append(&store, &mut original)
            .await
            .expect("append original turn-setup boundary");

        let cache = TurnSetupReductionCache::default();
        let primed =
            reduce_turn_setup_journal_cached(&store, &session_id, &cache, selector.clone())
                .await
                .expect("prime turn-setup reduction");
        assert_eq!(primed.latest_instruction_fact, Some(original_fact));
        store.take_reducer_starts();
        drop(store);
        sqlite
            .close()
            .await
            .expect("close before turn-setup replacement");

        let replacement_fact = ProjectInstructionsLoaded {
            files: vec![
                haider_protocol::project_instructions::ProjectInstructionFileFact {
                    path: "REPLACEMENT.md".into(),
                    digest: "replacement-digest".into(),
                    bytes: 11,
                    truncated: false,
                },
            ],
        };
        let mut replacement = setup_reduction_envelope(
            original[0].seq,
            Some(run_id.clone()),
            Some(branch_id.clone()),
            None,
            original[0].committed_at_ms,
            replacement_fact
                .to_payload_value()
                .expect("replacement instruction payload"),
        );
        replacement.event_id = EventId::new(format!("setup-advanced-replacement-{appended_count}"));
        replacement.worker_generation = worker_generation;
        replace_turn_setup_envelope(root.path(), &replacement);

        let reopened_sqlite = haider_core::SqliteStoreHandle::open(root.path())
            .await
            .expect("reopen replaced turn-setup store");
        let reopened = CountingTurnSetupStore::new(reopened_sqlite.clone());
        let mut appended = (1..=appended_count)
            .map(|ordinal| {
                let mut envelope = setup_reduction_envelope(
                    0,
                    Some(run_id.clone()),
                    Some(branch_id.clone()),
                    None,
                    ordinal.saturating_add(1),
                    serde_json::json!({
                        "type": "branch_switched",
                        "branch_id": format!("advanced-{ordinal}"),
                    }),
                );
                envelope.event_id = EventId::new(format!(
                    "setup-advanced-appended-{appended_count}-{ordinal}"
                ));
                envelope.worker_generation = reopened_sqlite.worker_generation();
                envelope
            })
            .collect::<Vec<_>>();
        StoreHandle::append(&reopened, &mut appended)
            .await
            .expect("append rows beyond replaced turn-setup boundary");

        let repaired =
            reduce_turn_setup_journal_cached(&reopened, &session_id, &cache, selector.clone())
                .await
                .expect("repair advanced turn-setup reduction");
        let starts = reopened.take_reducer_starts();
        assert_eq!(starts.first(), Some(&original[0].seq));
        assert!(
            starts.contains(&0),
            "an advanced turn-setup boundary replacement must replay authority"
        );

        let oracle = reduce_turn_setup_journal_cached(
            &reopened,
            &session_id,
            &TurnSetupReductionCache::default(),
            selector,
        )
        .await
        .expect("fresh turn-setup oracle");
        assert_eq!(repaired.same_run_instruction_fact, Some(replacement_fact));
        assert_eq!(
            repaired.latest_instruction_fact, oracle.latest_instruction_fact,
            "cached turn-setup reduction diverged with the replaced boundary {appended_count} rows behind the head"
        );

        drop(reopened);
        reopened_sqlite
            .close()
            .await
            .expect("close replaced turn-setup store");
    }
}

#[test]
fn fused_turn_setup_reduction_rejects_malformed_matching_provider_view() {
    let branch_id = BranchId::new("setup-main");
    let mut reduction = TurnSetupReduction::new(TurnSetupReductionSelector {
        run_id: RunId::new("setup-current"),
        branch_id: Some(branch_id.clone()),
        agent_id: None,
        provider: "provider-a".into(),
        model: "model-a".into(),
        account_scope: None,
        auth_scope: "api_key".into(),
    });
    let malformed = TurnItem::Extension {
        kind: haider_protocol::cache::PROVIDER_VIEW_ATTEMPT_EXTENSION_KIND.into(),
        data: serde_json::json!({"ordinal": 1}),
    };
    let error = reduction
        .observe_envelope(setup_reduction_envelope(
            1,
            Some(RunId::new("setup-previous")),
            Some(branch_id),
            None,
            1,
            serde_json::to_value(EventPayload::Item(ItemEvent::Completed {
                item_id: ItemId::new("malformed-provider-view"),
                item: malformed,
            }))
            .expect("malformed provider-view payload"),
        ))
        .expect_err("matching malformed provider view must fail closed");
    assert_eq!(error.code, ErrorCode::Internal);
    assert!(error.message.contains("provider-view ledger is malformed"));
}

#[tokio::test]
async fn idle_release_removes_only_one_sessions_turn_setup_entries() {
    let cache = TurnSetupReductionCache::default();
    for name in ["turn-setup-idle-a", "turn-setup-idle-b"] {
        let session_id = SessionId::new(name);
        let selector = TurnSetupReductionSelector {
            run_id: RunId::new(format!("{name}-run")),
            branch_id: None,
            agent_id: None,
            provider: "fake".into(),
            model: "fake-model".into(),
            account_scope: None,
            auth_scope: "measurement".into(),
        };
        cache
            .install(
                session_id,
                TurnSetupReductionKey::from(&selector),
                CachedTurnSetupReduction {
                    last_touched: 0,
                    revision: None,
                    reduction: TurnSetupReduction::new(selector),
                },
            )
            .await;
    }

    assert_eq!(
        cache
            .remove_session(&SessionId::new("turn-setup-idle-a"))
            .await,
        1
    );
    let entries = cache.entries.lock().await;
    assert_eq!(entries.reductions.len(), 1);
    assert!(
        entries
            .reductions
            .keys()
            .all(|(session_id, _)| session_id.as_str() == "turn-setup-idle-b")
    );
}

/// HAIDER963 C3. MUTATION CHECK: ignore the fork audit, use the child session,
/// treat `fresh` as inherited, or retain the inherited root after the exact
/// segment diverges. The root/fresh/divergence pins fail.
#[test]
fn turn_setup_cache_cohort_tracks_the_active_inherited_fork_segment() {
    let selector = || TurnSetupReductionSelector {
        run_id: RunId::new("setup-current"),
        branch_id: None,
        agent_id: None,
        provider: "openai".into(),
        model: "gpt-5.6".into(),
        account_scope: Some(haider_protocol::ids::CredentialAlias::new("account-a")),
        auth_scope: "api_key".into(),
    };
    let block = haider_protocol::cache::ProviderViewBlockRefV1::for_bytes(b"fork-view");
    let inherited_view = ProviderViewLedgerV1 {
        provider: "openai".into(),
        model: "gpt-5.6".into(),
        max_tokens: 4_096,
        dialect: "openai_responses".into(),
        serialization_version: "haider.provider-view.json.v2".into(),
        header_epoch: "header-epoch".into(),
        cache_epoch: "cache-epoch".into(),
        compaction_epoch: "root".into(),
        reasoning_retention: "append-only".into(),
        account_scope: Some("account-a".into()),
        stable_history_end: 4,
        current_user_start: 4,
        latest_compaction_summary_end: None,
        trim_sentinel: "root".into(),
        boundaries: Vec::new(),
        system_block: block.clone(),
        tool_schema_block: block,
        history_blocks: Vec::new(),
        storage: None,
    };
    let inherited_segment = haider_protocol::session_fork::ForkCacheSegmentV1 {
        provider: "openai".into(),
        model: "gpt-5.6".into(),
        account_scope: "account-a".into(),
        cache_route: "fork-cohort-root".into(),
        cache_epoch: "cache-epoch".into(),
        prefix_digest: inherited_view
            .prefix_digest()
            .expect("inherited provider-view digest"),
        stable_history_end: 4,
        source_provider_view_seq: 9,
        source_provider_view_event_id: EventId::new("source-view"),
    };
    let audit = |context_epoch, inherited_cache_segment| SessionForked {
        source_session_id: SessionId::new("fork-parent"),
        source_branch_id: None,
        forked_from: None,
        fork_node_id: NodeId::new("fork-node"),
        fork_seq: 10,
        mode: haider_protocol::session_fork::SessionForkMode::Fork,
        description: None,
        accepted_proposal_digest: None,
        omissions: Vec::new(),
        context_epoch,
        inherited_cache_segment,
    };

    let mut inherited = TurnSetupReduction::new(selector());
    inherited
        .observe_envelope(setup_reduction_envelope(
            1,
            None,
            None,
            None,
            1,
            audit(ForkContextEpoch::Inherited, Some(inherited_segment.clone()))
                .to_payload_value()
                .expect("inherited fork payload"),
        ))
        .expect("reduce inherited fork");
    assert_eq!(
        inherited.cache_cohort().as_deref(),
        Some("fork-cohort-root")
    );

    let provider_view_envelope = |seq, view: ProviderViewLedgerV1| {
        let item = ProviderViewAttemptV1 { ordinal: 1, view }
            .extension_item()
            .expect("provider-view item");
        setup_reduction_envelope(
            seq,
            Some(RunId::new(format!("fork-view-{seq}"))),
            None,
            None,
            seq,
            serde_json::to_value(EventPayload::Item(ItemEvent::Completed {
                item_id: ItemId::new(format!("fork-view-{seq}")),
                item,
            }))
            .expect("provider-view payload"),
        )
    };
    inherited
        .observe_envelope(provider_view_envelope(2, inherited_view.clone()))
        .expect("reduce still-inherited provider view");
    assert_eq!(
        inherited.cache_cohort().as_deref(),
        Some("fork-cohort-root"),
        "an exact active inherited segment keeps the parent root"
    );

    let mut divergent_view = inherited_view;
    divergent_view.system_block =
        haider_protocol::cache::ProviderViewBlockRefV1::for_bytes(b"fork-viex");
    inherited
        .observe_envelope(provider_view_envelope(3, divergent_view))
        .expect("reduce divergent child provider view");
    assert_eq!(
        inherited.cache_cohort(),
        None,
        "one changed provider-prefix byte starts the child's own cohort"
    );

    let mut fresh = TurnSetupReduction::new(selector());
    fresh
        .observe_envelope(setup_reduction_envelope(
            1,
            None,
            None,
            None,
            1,
            // Fail closed even if a malformed/future payload attaches a
            // descriptor to an explicitly fresh epoch.
            audit(ForkContextEpoch::Fresh, Some(inherited_segment))
                .to_payload_value()
                .expect("fresh fork payload"),
        ))
        .expect("reduce fresh fork");
    assert_eq!(fresh.cache_cohort(), None);
}
