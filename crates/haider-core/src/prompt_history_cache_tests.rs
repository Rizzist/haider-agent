#![allow(clippy::expect_used)]

use super::*;
use crate::{CommittedRange, MemoryStore, ReducerPage, ReducerPageCursor, StoreHandle};
use async_trait::async_trait;
use haider_protocol::DeliveryMode;
use haider_protocol::envelope::{EventEnvelope, RenderTargets, SCHEMA_VERSION};
use haider_protocol::history::{NodeKind, TreeNode};
use haider_protocol::ids::{DeviceId, NodeId};
use haider_protocol::item::{ItemDelta, ItemEvent, TurnItem};
use haider_protocol::state::RunState;
use haider_protocol::verify::VerifyVerdict;
use std::sync::Mutex as StdMutex;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering as AtomicOrdering};

struct NoArtifacts;

#[derive(Default)]
struct PausedPromptStore {
    inner: RevisionStore,
    pause: std::sync::atomic::AtomicBool,
    reached: tokio::sync::Notify,
    release: tokio::sync::Notify,
}

#[async_trait]
impl StoreHandle for PausedPromptStore {
    async fn append(&self, events: &mut [RawEnvelope]) -> Result<CommittedRange, HaiderError> {
        self.inner.append(events).await
    }
    async fn read(
        &self,
        id: &SessionId,
        cursor: u64,
        limit: usize,
    ) -> Result<Vec<RawEnvelope>, HaiderError> {
        self.inner.read(id, cursor, limit).await
    }
    async fn latest_seq(&self, id: &SessionId) -> Result<u64, HaiderError> {
        self.inner.latest_seq(id).await
    }
    async fn branch_lineage(
        &self,
        id: &SessionId,
        branch: Option<&BranchId>,
    ) -> Result<Vec<BranchDescriptor>, HaiderError> {
        self.inner.branch_lineage(id, branch).await
    }
    async fn read_reducer_page_with_boundary(
        &self,
        id: &SessionId,
        cursor: ReducerPageCursor,
        limit: usize,
        budget: usize,
        kinds: &'static [&'static str],
    ) -> Result<ReducerPage, HaiderError> {
        if self.pause.swap(false, AtomicOrdering::SeqCst) {
            self.reached.notify_one();
            self.release.notified().await;
        }
        self.inner
            .read_reducer_page_with_boundary(id, cursor, limit, budget, kinds)
            .await
    }
}

#[tokio::test]
async fn overlapping_prompt_readers_keep_the_warm_cursor_while_a_reader_awaits_the_store() {
    let store = Arc::new(PausedPromptStore::default());
    let cache = Arc::new(PromptHistoryCache::default());
    let session = SessionId::new("prompt-overlap");
    let run = RunId::new("prompt-overlap-run");
    store
        .append(&mut [visible_user(
            &session,
            &run,
            "overlap-user",
            "retained prompt",
        )])
        .await
        .expect("journal");
    let expected = cache
        .compile_provider_projection_with_artifacts(
            store.as_ref(),
            &NoArtifacts,
            &session,
            None,
            None,
            &run,
        )
        .await
        .expect("warm");
    store.inner.reset_read_counts();
    store.pause.store(true, AtomicOrdering::SeqCst);
    let first = tokio::spawn({
        let (store, cache, session, run) =
            (store.clone(), cache.clone(), session.clone(), run.clone());
        async move {
            cache
                .compile_provider_projection_with_artifacts(
                    store.as_ref(),
                    &NoArtifacts,
                    &session,
                    None,
                    None,
                    &run,
                )
                .await
        }
    });
    store.reached.notified().await;
    let second = tokio::spawn({
        let (store, cache, session, run) =
            (store.clone(), cache.clone(), session.clone(), run.clone());
        async move {
            cache
                .compile_provider_projection_with_artifacts(
                    store.as_ref(),
                    &NoArtifacts,
                    &session,
                    None,
                    None,
                    &run,
                )
                .await
        }
    });
    // Let the overlapping reader reach cache admission while the first owns
    // its resident entry outside the map. The old path rebuilt from zero.
    tokio::task::yield_now().await;
    store.release.notify_one();
    assert_eq!(first.await.expect("first joins").expect("first"), expected);
    assert_eq!(
        second.await.expect("second joins").expect("second"),
        expected
    );
    assert_eq!(
        store.inner.full_read_count(),
        0,
        "overlapping warm readers replayed history"
    );
}

#[tokio::test]
async fn omitted_turn_setup_items_keep_prompt_history_incremental_for_120_turns() {
    let store = RevisionStore::default();
    let cache = PromptHistoryCache::default();
    let session = SessionId::new("prompt-setup-metadata");
    let mut parent = None;
    for turn in 0..120 {
        let run = RunId::new(format!("metadata-run-{turn}"));
        let user_node = NodeId::new(format!("metadata-user-{turn}"));
        let mut events = vec![visible_user(
            &session,
            &run,
            &format!("metadata-input-{turn}"),
            &format!("turn {turn}"),
        )];
        let mut node = pressure_envelope(&session, 0);
        node.event_id = EventId::new(format!("metadata-user-node-{turn}"));
        node.run_id = Some(run.clone());
        node.payload = serde_json::to_value(EventPayload::NodeCommitted(TreeNode {
            node: user_node.clone(),
            parent,
            kind: NodeKind::UserTurn {
                text: format!("turn {turn}"),
                attachments: Vec::new(),
            },
        }))
        .expect("user node")
        .into();
        events.push(node);
        for kind in [
            "run_output_pair_pinned_v1",
            "run_worker_pickup_v1",
            "cache_request_attempt_v1",
            "context_footprint_v1",
            "future_omitted_metadata",
        ] {
            let mut metadata = pressure_envelope(&session, 0);
            metadata.event_id = EventId::new(format!("metadata-{kind}-{turn}"));
            metadata.run_id = Some(run.clone());
            metadata.payload = serde_json::to_value(EventPayload::Item(ItemEvent::Completed {
                item_id: ItemId::new(format!("metadata-{kind}-{turn}")),
                item: TurnItem::Extension {
                    kind: kind.into(),
                    data: serde_json::json!({}),
                },
            }))
            .expect("metadata item")
            .into();
            events.push(metadata);
        }
        store
            .append(&mut events)
            .await
            .expect("accept with setup facts");
        let expected = PromptHistoryCompiler::compile(&store, &session, None, None, &run)
            .await
            .expect("full oracle");
        store.reset_read_counts();
        let actual = cache
            .compile_provider_projection_with_artifacts(
                &store,
                &NoArtifacts,
                &session,
                None,
                None,
                &run,
            )
            .await
            .expect("cached history");
        assert_eq!(actual.messages, expected, "turn {turn}");
        if turn > 0 {
            assert_eq!(
                store.full_read_count(),
                0,
                "turn {turn} replayed the journal after omitted setup facts"
            );
        }
        let answer_node = NodeId::new(format!("metadata-answer-node-{turn}"));
        let mut terminal = Vec::new();
        for (label, fact) in [
            (
                "answer",
                EventPayload::Item(ItemEvent::Completed {
                    item_id: ItemId::new(format!("metadata-answer-{turn}")),
                    item: TurnItem::AgentMessage {
                        text: format!("answer {turn}").into(),
                    },
                }),
            ),
            (
                "node",
                EventPayload::NodeCommitted(TreeNode {
                    node: answer_node.clone(),
                    parent: Some(user_node),
                    kind: NodeKind::AssistantCommit {
                        text: format!("answer {turn}").into(),
                        verdict: VerifyVerdict::NotApplicable,
                    },
                }),
            ),
            ("done", EventPayload::RunState(RunState::Done)),
        ] {
            let mut envelope = pressure_envelope(&session, 0);
            envelope.event_id = EventId::new(format!("metadata-terminal-{label}-{turn}"));
            envelope.run_id = Some(run.clone());
            if label == "answer" {
                envelope.render.prompt = PromptRender::Verbatim;
            }
            envelope.payload = serde_json::to_value(fact).expect("terminal fact").into();
            terminal.push(envelope);
        }
        store.append(&mut terminal).await.expect("terminal history");
        cache.compact_session_history(&session).await;
        assert!(
            !cache
                .sessions
                .lock()
                .await
                .get(&session)
                .expect("resident")
                .bodies_evicted,
            "turn {turn} could not retain its compiled prefix"
        );
        parent = Some(answer_node);
    }
}

#[test]
fn prompt_prefix_admission_keeps_output_and_prepass_facts_as_negative_controls() {
    let session = SessionId::new("prompt-metadata-controls");
    for event in ["started", "completed"] {
        let mut envelope = pressure_envelope(&session, 0);
        envelope.payload = serde_json::json!({"type":"item", "event":event, "item_id":"metadata-control", "item":{"item":"extension", "kind":"future_metadata", "data":{}}}).into();
        assert!(omitted_prompt_metadata(&envelope));
        envelope.render.prompt = PromptRender::Verbatim;
        assert!(
            !omitted_prompt_metadata(&envelope),
            "visible metadata must retain the conservative admission check"
        );
    }
    for kind in [
        haider_protocol::item::USER_COMMAND_ORIGIN_EXTENSION_KIND,
        haider_protocol::context::CONTEXT_SAVINGS_EXTENSION_KIND,
        haider_protocol::context::CONTEXT_SAVINGS_OUTPUT_EXTENSION_KIND,
    ] {
        let mut envelope = pressure_envelope(&session, 0);
        envelope.payload = serde_json::to_value(EventPayload::Item(ItemEvent::Completed {
            item_id: ItemId::new("control-item"),
            item: TurnItem::Extension {
                kind: kind.into(),
                data: serde_json::json!({}),
            },
        }))
        .expect("prepass item")
        .into();
        assert!(!omitted_prompt_metadata(&envelope), "prepass fact {kind}");
    }
    for item in [
        TurnItem::AgentMessage {
            text: "visible answer".into(),
        },
        TurnItem::Extension {
            kind: haider_protocol::request_budget::PROVIDER_REQUEST_BUDGET_EXTENSION_KIND.into(),
            data: serde_json::json!({}),
        },
    ] {
        let mut envelope = pressure_envelope(&session, 0);
        envelope.render.prompt = PromptRender::Verbatim;
        envelope.payload = serde_json::to_value(EventPayload::Item(ItemEvent::Completed {
            item_id: ItemId::new("visible-control"),
            item,
        }))
        .expect("visible item")
        .into();
        assert!(!omitted_prompt_metadata(&envelope));
    }
}

#[async_trait]
impl ArtifactReader for NoArtifacts {
    async fn read_artifact(&self, artifact: &ArtifactRef) -> Result<Vec<u8>, HaiderError> {
        Err(HaiderError::new(
            ErrorCode::StoreCorrupt,
            format!("unexpected artifact read for {artifact:?}"),
            false,
        ))
    }
}

#[derive(Default)]
struct RevisionStore {
    envelopes: StdMutex<Vec<RawEnvelope>>,
    mutation_generation: AtomicU64,
    full_reads: AtomicUsize,
    suffix_reads: AtomicUsize,
    replacements_on_full_read: StdMutex<Vec<(u64, RawEnvelope)>>,
}

impl RevisionStore {
    fn reset_read_counts(&self) {
        self.full_reads.store(0, AtomicOrdering::Relaxed);
        self.suffix_reads.store(0, AtomicOrdering::Relaxed);
    }

    fn full_read_count(&self) -> usize {
        self.full_reads.load(AtomicOrdering::Relaxed)
    }

    fn suffix_read_count(&self) -> usize {
        self.suffix_reads.load(AtomicOrdering::Relaxed)
    }

    fn replace_head(&self, mut replacement: RawEnvelope) {
        let mut envelopes = self.envelopes.lock().expect("revision journal");
        let head = envelopes.last_mut().expect("revision head");
        replacement.seq = head.seq;
        replacement.committed_at_ms = head.committed_at_ms;
        *head = replacement;
        self.mutation_generation
            .fetch_add(1, AtomicOrdering::Relaxed);
    }

    fn replace_at(&self, seq: u64, mut replacement: RawEnvelope, preserve_event_id: bool) {
        let mut envelopes = self.envelopes.lock().expect("revision journal");
        let retained = envelopes
            .iter_mut()
            .find(|envelope| envelope.seq == seq)
            .expect("retained revision row");
        replacement.seq = retained.seq;
        replacement.committed_at_ms = retained.committed_at_ms;
        if preserve_event_id {
            replacement.event_id = retained.event_id.clone();
        }
        *retained = replacement;
        self.mutation_generation
            .fetch_add(1, AtomicOrdering::Relaxed);
    }

    fn truncate(&self, through_seq: u64) {
        self.envelopes
            .lock()
            .expect("revision journal")
            .retain(|envelope| envelope.seq <= through_seq);
        self.mutation_generation
            .fetch_add(1, AtomicOrdering::Relaxed);
    }
}

#[async_trait]
impl StoreHandle for RevisionStore {
    async fn append(&self, envelopes: &mut [RawEnvelope]) -> Result<CommittedRange, HaiderError> {
        let mut stored = self.envelopes.lock().expect("revision journal");
        let first_seq = u64::try_from(stored.len())
            .unwrap_or(u64::MAX)
            .saturating_add(1);
        for envelope in envelopes.iter_mut() {
            envelope.seq = u64::try_from(stored.len())
                .unwrap_or(u64::MAX)
                .saturating_add(1);
            envelope.committed_at_ms = envelope.seq;
            stored.push(envelope.clone());
        }
        Ok(CommittedRange {
            first_seq: if envelopes.is_empty() { 0 } else { first_seq },
            last_seq: envelopes.last().map_or(0, |envelope| envelope.seq),
        })
    }

    async fn read(
        &self,
        session_id: &SessionId,
        since_seq: u64,
        limit: usize,
    ) -> Result<Vec<RawEnvelope>, HaiderError> {
        self.full_reads.fetch_add(1, AtomicOrdering::Relaxed);
        let replacements = std::mem::take(
            &mut *self
                .replacements_on_full_read
                .lock()
                .expect("read-boundary replacements"),
        );
        for (seq, replacement) in replacements {
            self.replace_at(seq, replacement, true);
        }
        Ok(self
            .envelopes
            .lock()
            .expect("revision journal")
            .iter()
            .filter(|envelope| envelope.session_id == *session_id && envelope.seq > since_seq)
            .take(limit)
            .cloned()
            .collect())
    }

    async fn read_reducer_page_with_boundary(
        &self,
        session_id: &SessionId,
        cursor: ReducerPageCursor,
        limit: usize,
        byte_budget: usize,
        payload_kinds: &'static [&'static str],
    ) -> Result<ReducerPage, HaiderError> {
        self.suffix_reads.fetch_add(1, AtomicOrdering::Relaxed);
        let stored = self.envelopes.lock().expect("revision journal");
        let observed_head = stored
            .iter()
            .rev()
            .find(|envelope| envelope.session_id == *session_id)
            .map(|envelope| (envelope.seq, envelope.event_id.clone()));
        let observed_fence = cursor.fence_seq.and_then(|fence_seq| {
            stored
                .iter()
                .find(|envelope| envelope.session_id == *session_id && envelope.seq == fence_seq)
                .map(|envelope| (envelope.seq, envelope.event_id.clone()))
        });
        let mut spent = 0_usize;
        let mut selected = Vec::new();
        for envelope in stored.iter().filter(|envelope| {
            envelope.session_id == *session_id
                && envelope.seq > cursor.after_seq
                && payload_kinds.contains(&crate::envelope_payload_kind(envelope))
        }) {
            let weight = envelope_weight_bytes(envelope);
            if !selected.is_empty() && spent.saturating_add(weight) > byte_budget {
                break;
            }
            spent = spent.saturating_add(weight);
            selected.push(envelope.clone());
            if selected.len() >= limit || spent >= byte_budget {
                break;
            }
        }
        Ok(ReducerPage {
            envelopes: selected,
            observed_head,
            observed_fence,
            observed_mutation_generation: Some(
                self.mutation_generation.load(AtomicOrdering::Relaxed),
            ),
        })
    }

    async fn latest_seq(&self, session_id: &SessionId) -> Result<u64, HaiderError> {
        Ok(self
            .envelopes
            .lock()
            .expect("revision journal")
            .iter()
            .rev()
            .find(|envelope| envelope.session_id == *session_id)
            .map_or(0, |envelope| envelope.seq))
    }

    async fn branch_lineage(
        &self,
        _session_id: &SessionId,
        branch_id: Option<&BranchId>,
    ) -> Result<Vec<BranchDescriptor>, HaiderError> {
        if branch_id.is_some() {
            return Err(HaiderError::new(
                ErrorCode::InvalidArgument,
                "revision fixture has no named branches",
                false,
            ));
        }
        Ok(Vec::new())
    }
}

fn pressure_envelope(session_id: &SessionId, ordinal: u64) -> RawEnvelope {
    let padding = (0..128)
        .map(|index| serde_json::json!({ "field": index }))
        .collect::<Vec<_>>();
    EventEnvelope {
        schema_version: SCHEMA_VERSION,
        event_id: EventId::new(format!("prompt-pressure-{ordinal}")),
        seq: 0,
        session_id: session_id.clone(),
        branch_id: None,
        run_id: Some(RunId::new("prompt-pressure-source")),
        agent_id: None,
        device_id: DeviceId::new("prompt-pressure-device"),
        authority_epoch: 1,
        worker_generation: 1,
        causation_id: None,
        correlation_id: None,
        committed_at_ms: 0,
        render: RenderTargets {
            ui: false,
            durable: true,
            prompt: PromptRender::Omit,
        },
        payload: serde_json::json!({
            "type": "prompt_cache_pressure_probe",
            "padding": padding,
        })
        .into(),
    }
}

fn visible_user(session_id: &SessionId, run_id: &RunId, event_id: &str, text: &str) -> RawEnvelope {
    let mut envelope = pressure_envelope(session_id, 0);
    envelope.event_id = EventId::new(event_id);
    envelope.run_id = Some(run_id.clone());
    envelope.render.prompt = PromptRender::Verbatim;
    envelope.payload = serde_json::to_value(EventPayload::UserMessage {
        text: text.into(),
        attachments: Vec::new(),
        mode: DeliveryMode::Queue,
    })
    .expect("user payload")
    .into();
    envelope
}

#[tokio::test]
async fn terminal_projection_skips_irrelevant_rows_and_decodes_only_the_suffix() {
    let store = RevisionStore::default();
    let session = SessionId::new("prompt-terminal-suffix");
    let run = RunId::new("prompt-terminal-suffix-run");
    let mut initial = [visible_user(&session, &run, "terminal-user-1", "first")];
    store.append(&mut initial).await.expect("append first user");

    let cache = PromptHistoryCache::default();
    let first = cache
        .compile_provider_projection_with_artifacts(
            &store,
            &NoArtifacts,
            &session,
            None,
            None,
            &run,
        )
        .await
        .expect("compile initial projection");
    cache.compact_session_history(&session).await;
    store.reset_read_counts();

    let mut irrelevant = [pressure_envelope(&session, 10)];
    store
        .append(&mut irrelevant)
        .await
        .expect("append irrelevant durable row");
    let unchanged = cache
        .compile_provider_projection_with_artifacts(
            &store,
            &NoArtifacts,
            &session,
            None,
            None,
            &run,
        )
        .await
        .expect("advance across irrelevant row");
    assert_eq!(unchanged, first);
    assert_eq!(store.full_read_count(), 0);
    assert!(store.suffix_read_count() > 0);

    store.reset_read_counts();
    let mut suffix = [visible_user(&session, &run, "terminal-user-2", "second")];
    store
        .append(&mut suffix)
        .await
        .expect("append visible suffix");
    let extended = cache
        .compile_provider_projection_with_artifacts(
            &store,
            &NoArtifacts,
            &session,
            None,
            None,
            &run,
        )
        .await
        .expect("extend terminal projection");
    assert_eq!(store.full_read_count(), 0, "suffix path must stay bounded");
    assert_eq!(
        extended.messages,
        vec![Message::user_text("first"), Message::user_text("second")]
    );
}

#[tokio::test]
async fn same_sequence_replacement_and_truncation_rebuild_from_journal_authority() {
    let store = RevisionStore::default();
    let session = SessionId::new("prompt-terminal-revision");
    let run = RunId::new("prompt-terminal-revision-run");
    let mut initial = [visible_user(&session, &run, "revision-user-1", "first")];
    store
        .append(&mut initial)
        .await
        .expect("append initial head");
    let cache = PromptHistoryCache::default();
    cache
        .compile_provider_projection_with_artifacts(
            &store,
            &NoArtifacts,
            &session,
            None,
            None,
            &run,
        )
        .await
        .expect("prime revision cache");
    cache.compact_session_history(&session).await;

    store.reset_read_counts();
    store.replace_head(visible_user(
        &session,
        &run,
        "revision-user-replaced",
        "replacement",
    ));
    let replaced = cache
        .compile_provider_projection_with_artifacts(
            &store,
            &NoArtifacts,
            &session,
            None,
            None,
            &run,
        )
        .await
        .expect("replacement rebuild");
    assert_eq!(replaced.messages, vec![Message::user_text("replacement")]);
    assert!(
        store.full_read_count() > 0,
        "same-sequence event-id replacement must discard the terminal projection"
    );

    let mut appended = [visible_user(
        &session,
        &run,
        "revision-user-appended",
        "later",
    )];
    store
        .append(&mut appended)
        .await
        .expect("append later user");
    cache
        .compile_provider_projection_with_artifacts(
            &store,
            &NoArtifacts,
            &session,
            None,
            None,
            &run,
        )
        .await
        .expect("cache later head");
    cache.compact_session_history(&session).await;
    store.reset_read_counts();
    store.truncate(1);
    let truncated = cache
        .compile_provider_projection_with_artifacts(
            &store,
            &NoArtifacts,
            &session,
            None,
            None,
            &run,
        )
        .await
        .expect("truncation rebuild");
    assert_eq!(truncated.messages, vec![Message::user_text("replacement")]);
    assert!(
        store.full_read_count() > 0,
        "journal rewind must discard the terminal projection"
    );
}

#[tokio::test]
async fn advanced_boundary_revalidates_the_cached_terminal_event() {
    for appended_count in 1..=3_u64 {
        let store = RevisionStore::default();
        let session = SessionId::new(format!(
            "prompt-terminal-advanced-revision-{appended_count}"
        ));
        let run = RunId::new(format!(
            "prompt-terminal-advanced-revision-run-{appended_count}"
        ));
        let mut initial = [visible_user(
            &session,
            &run,
            "advanced-revision-original",
            "original terminal prompt",
        )];
        store
            .append(&mut initial)
            .await
            .expect("append original terminal prompt");

        let cache = PromptHistoryCache::default();
        cache
            .compile_provider_projection_with_artifacts(
                &store,
                &NoArtifacts,
                &session,
                None,
                None,
                &run,
            )
            .await
            .expect("prime terminal projection");
        cache.compact_session_history(&session).await;

        store.replace_head(visible_user(
            &session,
            &run,
            "advanced-revision-replacement",
            "replacement terminal prompt",
        ));
        let mut appended = (1..=appended_count)
            .map(|ordinal| {
                visible_user(
                    &session,
                    &run,
                    &format!("advanced-revision-appended-{ordinal}"),
                    &format!("immediate next turn {ordinal}"),
                )
            })
            .collect::<Vec<_>>();
        store
            .append(&mut appended)
            .await
            .expect("append rows after replaced terminal prompt");
        store.reset_read_counts();

        let projected = cache
            .compile_provider_projection_with_artifacts(
                &store,
                &NoArtifacts,
                &session,
                None,
                None,
                &run,
            )
            .await
            .expect("advance terminal projection");
        let rebuild_reads = store.full_read_count();
        let oracle = PromptHistoryCompiler::compile_provider_projection_with_artifacts(
            &store,
            &NoArtifacts,
            &session,
            None,
            None,
            &run,
        )
        .await
        .expect("compile fresh journal oracle");

        assert_eq!(
            projected, oracle,
            "cached projection diverged with the replaced boundary {appended_count} rows behind the head"
        );
        assert!(
            rebuild_reads > 0,
            "an advanced boundary must rebuild after its cached event id changes"
        );
    }
}

#[tokio::test]
async fn retained_prefix_mutations_rebuild_from_journal_authority() {
    for replaced_seq in 1..=2_u64 {
        let store = RevisionStore::default();
        let session = SessionId::new(format!("prompt-prefix-replacement-{replaced_seq}"));
        let run = RunId::new(format!("prompt-prefix-replacement-run-{replaced_seq}"));
        let mut initial = (1..=3_u64)
            .map(|ordinal| {
                visible_user(
                    &session,
                    &run,
                    &format!("prompt-prefix-original-{ordinal}"),
                    &format!("original {ordinal}"),
                )
            })
            .collect::<Vec<_>>();
        store
            .append(&mut initial)
            .await
            .expect("append retained prefix");
        let cache = PromptHistoryCache::default();
        cache
            .compile_provider_projection_with_artifacts(
                &store,
                &NoArtifacts,
                &session,
                None,
                None,
                &run,
            )
            .await
            .expect("prime retained prefix");
        cache.compact_session_history(&session).await;

        store.replace_at(
            replaced_seq,
            visible_user(
                &session,
                &run,
                &format!("prompt-prefix-replacement-{replaced_seq}"),
                &format!("replacement {replaced_seq}"),
            ),
            false,
        );
        let mut appended = [visible_user(
            &session,
            &run,
            "prompt-prefix-appended",
            "appended",
        )];
        store
            .append(&mut appended)
            .await
            .expect("append after replacement");
        store.reset_read_counts();

        let projected = cache
            .compile_provider_projection_with_artifacts(
                &store,
                &NoArtifacts,
                &session,
                None,
                None,
                &run,
            )
            .await
            .expect("rebuild retained prefix");
        let rebuild_reads = store.full_read_count();
        let oracle = PromptHistoryCompiler::compile_provider_projection_with_artifacts(
            &store,
            &NoArtifacts,
            &session,
            None,
            None,
            &run,
        )
        .await
        .expect("compile retained-prefix oracle");
        assert_eq!(
            projected, oracle,
            "replacement at retained seq {replaced_seq}"
        );
        assert!(rebuild_reads > 0, "retained-prefix replacement must replay");
    }

    let store = RevisionStore::default();
    let session = SessionId::new("prompt-prefix-same-id");
    let run = RunId::new("prompt-prefix-same-id-run");
    let mut initial = (1..=3_u64)
        .map(|ordinal| {
            visible_user(
                &session,
                &run,
                &format!("prompt-same-id-{ordinal}"),
                &format!("original {ordinal}"),
            )
        })
        .collect::<Vec<_>>();
    store
        .append(&mut initial)
        .await
        .expect("append same-id prefix");
    let cache = PromptHistoryCache::default();
    cache
        .compile_provider_projection_with_artifacts(
            &store,
            &NoArtifacts,
            &session,
            None,
            None,
            &run,
        )
        .await
        .expect("prime same-id prefix");
    cache.compact_session_history(&session).await;
    store.replace_at(
        3,
        visible_user(
            &session,
            &run,
            "ignored-replacement-id",
            "replacement three",
        ),
        true,
    );
    let mut appended = [visible_user(
        &session,
        &run,
        "prompt-same-id-appended",
        "appended",
    )];
    store
        .append(&mut appended)
        .await
        .expect("append after same-id mutation");
    store.reset_read_counts();
    let projected = cache
        .compile_provider_projection_with_artifacts(
            &store,
            &NoArtifacts,
            &session,
            None,
            None,
            &run,
        )
        .await
        .expect("rebuild same-id prefix");
    let rebuild_reads = store.full_read_count();
    let oracle = PromptHistoryCompiler::compile_provider_projection_with_artifacts(
        &store,
        &NoArtifacts,
        &session,
        None,
        None,
        &run,
    )
    .await
    .expect("compile same-id oracle");
    assert_eq!(projected, oracle, "same-id payload mutation");
    assert!(rebuild_reads > 0, "same-id payload mutation must replay");
}

#[tokio::test]
async fn compacted_retraction_and_context_corruption_match_the_full_oracle() {
    use haider_protocol::retraction::PromptRetractedV1;

    let store = RevisionStore::default();
    let session = SessionId::new("prompt-terminal-invalidation");
    let first_run = RunId::new("prompt-terminal-invalidation-first");
    let next_run = RunId::new("prompt-terminal-invalidation-next");
    let mut initial = [visible_user(
        &session,
        &first_run,
        "invalidation-first-user",
        "draft",
    )];
    store.append(&mut initial).await.expect("append draft");
    let cache = PromptHistoryCache::default();
    cache
        .compile_provider_projection_with_artifacts(
            &store,
            &NoArtifacts,
            &session,
            None,
            None,
            &first_run,
        )
        .await
        .expect("prime invalidation cache");
    cache.compact_session_history(&session).await;
    store.reset_read_counts();

    let mut retraction = pressure_envelope(&session, 20);
    retraction.event_id = EventId::new("invalidation-retraction");
    retraction.run_id = Some(first_run.clone());
    retraction.payload = PromptRetractedV1 {
        prompt_seq: initial[0].seq,
        prompt_node_id: NodeId::new("invalidation-draft-node"),
        text: "draft".into(),
        attachments: Vec::new(),
    }
    .to_payload_value()
    .expect("retraction payload")
    .into();
    let mut terminal = pressure_envelope(&session, 21);
    terminal.event_id = EventId::new("invalidation-terminal");
    terminal.run_id = Some(first_run);
    terminal.payload = serde_json::to_value(EventPayload::RunState(RunState::Cancelled))
        .expect("terminal payload")
        .into();
    let replacement = visible_user(
        &session,
        &next_run,
        "invalidation-replacement-user",
        "replacement",
    );
    store
        .append(&mut [retraction, terminal, replacement])
        .await
        .expect("append retraction replacement");
    let projected = cache
        .compile_provider_projection_with_artifacts(
            &store,
            &NoArtifacts,
            &session,
            None,
            None,
            &next_run,
        )
        .await
        .expect("retraction rebuild");
    assert_eq!(projected.messages, vec![Message::user_text("replacement")]);
    assert!(store.full_read_count() > 0);

    cache.compact_session_history(&session).await;
    store.reset_read_counts();
    let mut malformed = pressure_envelope(&session, 22);
    malformed.event_id = EventId::new("invalidation-malformed-context");
    malformed.run_id = Some(next_run.clone());
    malformed.payload = serde_json::to_value(EventPayload::Item(ItemEvent::Completed {
        item_id: ItemId::new("invalidation-malformed-context-item"),
        item: TurnItem::Extension {
            kind: CONTEXT_SAVINGS_EXTENSION_KIND.into(),
            data: serde_json::json!({"operation_count": "not-a-number"}),
        },
    }))
    .expect("malformed context payload")
    .into();
    store
        .append(std::slice::from_mut(&mut malformed))
        .await
        .expect("append malformed context event");
    let cached_error = cache
        .compile_provider_projection_with_artifacts(
            &store,
            &NoArtifacts,
            &session,
            None,
            None,
            &next_run,
        )
        .await
        .expect_err("cached malformed context must fail closed");
    let fresh_error = PromptHistoryCompiler::compile_provider_projection_with_artifacts(
        &store,
        &NoArtifacts,
        &session,
        None,
        None,
        &next_run,
    )
    .await
    .expect_err("fresh malformed context must fail closed");
    assert_eq!(cached_error.code, fresh_error.code);
    assert_eq!(cached_error.message, fresh_error.message);
    assert!(store.full_read_count() > 0);
}

#[test]
fn prompt_suffix_kind_matrix_covers_every_compiler_input_family() {
    assert_eq!(
        PROMPT_PROJECTION_PAYLOAD_KINDS,
        [
            "branch_created",
            "item",
            "item_tool_call",
            "menu_answered",
            "menu_opened",
            "node_committed",
            "peer.message",
            "process_signal_recorded",
            "prompt_retracted",
            "run_state",
            "task_completed",
            "task_started",
            "tool_result",
            "user_message",
        ]
    );
}

/// MUTATION CHECK: restore serialized-journal accounting or evict the compiled
/// terminal prefix with the decoded bodies. The retained estimate crosses the
/// cap while the serialized body does not; the large value trees must leave
/// without forcing the next hit to decode them again.
#[tokio::test]
async fn retained_value_trees_compact_to_the_terminal_projection() {
    const ENVELOPE_COUNT: u64 = 225;

    let store = MemoryStore::new();
    let session_id = SessionId::new("prompt-retained-heap-cap");
    let current_run = RunId::new("prompt-retained-heap-current");
    let mut envelopes = (0..ENVELOPE_COUNT)
        .map(|ordinal| pressure_envelope(&session_id, ordinal))
        .collect::<Vec<_>>();
    let mut visible = pressure_envelope(&session_id, ENVELOPE_COUNT);
    visible.run_id = Some(current_run.clone());
    visible.render.prompt = PromptRender::Verbatim;
    *visible.payload = serde_json::json!({
        "type": "user_message",
        "text": "projection rebuilt after retained-body eviction",
        "attachments": []
    });
    envelopes.push(visible);
    store
        .append(&mut envelopes)
        .await
        .expect("pressure journal appends");

    let serialized_bytes = serde_json::to_vec(&envelopes)
        .expect("pressure journal serializes")
        .len();
    let retained_bytes = envelopes
        .iter()
        .map(envelope_weight_bytes)
        .fold(0_usize, usize::saturating_add);
    assert!(serialized_bytes < PROMPT_CACHE_RETAINED_BYTES_LIMIT);
    assert!(retained_bytes > PROMPT_CACHE_RETAINED_BYTES_LIMIT);
    drop(envelopes);

    let expected = PromptHistoryCompiler::compile(&store, &session_id, None, None, &current_run)
        .await
        .expect("fresh compile succeeds");
    assert!(!expected.is_empty(), "known visible fact must project");
    let cache = PromptHistoryCache::default();
    let first = cache
        .compile_provider_projection_with_artifacts(
            &store,
            &NoArtifacts,
            &session_id,
            None,
            None,
            &current_run,
        )
        .await
        .expect("cached compile succeeds");
    assert_eq!(first.messages, expected);
    {
        let sessions = cache.sessions.lock().await;
        let cached = sessions
            .get(&session_id)
            .expect("terminal projection retained");
        assert!(!cached.bodies_evicted);
        assert!(cached.journal_prefix_compacted);
        assert_eq!(cached.envelopes.capacity(), 0);
        assert_eq!(cached.append_prefixes.len(), 1);
        assert_eq!(cached.projections.len(), 1);
    }

    let recompiled = cache
        .compile_provider_projection_with_artifacts(
            &store,
            &NoArtifacts,
            &session_id,
            None,
            None,
            &current_run,
        )
        .await
        .expect("compacted hit reuses the terminal projection");
    assert_eq!(recompiled.messages, expected);
}

/// MUTATION CHECK: removing the quiescent-session eviction leaves decoded
/// envelope trees and compiled provider messages resident after idle.
#[tokio::test]
async fn explicit_idle_eviction_drops_bodies_but_keeps_replay_correct() {
    let store = MemoryStore::new();
    let session_id = SessionId::new("prompt-idle-release");
    let current_run = RunId::new("prompt-idle-release-run");
    let mut visible = pressure_envelope(&session_id, 1);
    visible.run_id = Some(current_run.clone());
    visible.render.prompt = PromptRender::Verbatim;
    *visible.payload = serde_json::json!({
        "type": "user_message",
        "text": "rebuild me after idle",
        "attachments": []
    });
    store
        .append(std::slice::from_mut(&mut visible))
        .await
        .expect("append visible prompt fact");

    let cache = PromptHistoryCache::default();
    let first = cache
        .compile_provider_projection_with_artifacts(
            &store,
            &NoArtifacts,
            &session_id,
            None,
            None,
            &current_run,
        )
        .await
        .expect("initial cached projection");
    let released = cache.evict_session_bodies(&session_id).await;
    assert!(released > 0, "the idle release must own measurable bodies");
    {
        let sessions = cache.sessions.lock().await;
        let cached = sessions.get(&session_id).expect("cursor shell retained");
        assert!(cached.bodies_evicted);
        assert_eq!(cached.envelopes.capacity(), 0);
    }
    let rebuilt = cache
        .compile_provider_projection_with_artifacts(
            &store,
            &NoArtifacts,
            &session_id,
            None,
            None,
            &current_run,
        )
        .await
        .expect("idle-evicted projection rebuilds");
    assert_eq!(rebuilt, first);
}

/// MUTATION CHECK: make reply canonicalization local to one 256-envelope
/// store page. The completed item and assistant node then retain independent
/// decoded strings from the delta ranges after a restart replay.
#[tokio::test]
async fn reply_arena_remains_canonical_across_history_page_boundaries() {
    fn assert_canonical(envelopes: &[RawEnvelope], expected: &str) {
        let mut ranges = Vec::new();
        for envelope in envelopes {
            match envelope
                .payload
                .decode_event()
                .expect("decode cached event")
            {
                EventPayload::Item(ItemEvent::Delta {
                    delta: ItemDelta::Text { text },
                    ..
                })
                | EventPayload::Item(ItemEvent::Completed {
                    item: TurnItem::AgentMessage { text },
                    ..
                }) => ranges.push(text),
                EventPayload::NodeCommitted(TreeNode {
                    kind: NodeKind::AssistantCommit { text, .. },
                    ..
                }) => ranges.push(text),
                _ => {}
            }
        }
        let canonical = ranges.last().expect("assistant node range");
        assert_eq!(canonical, expected);
        assert!(
            ranges
                .iter()
                .all(|range| range.shares_arena_with(canonical)),
            "every delta, completed item, and node must share one replay arena"
        );
    }

    let store = MemoryStore::new();
    let session_id = SessionId::new("prompt-reply-arena-page-boundary");
    let item_id = ItemId::new("prompt-reply-arena-item");
    let mut envelopes = Vec::new();
    let mut next_seq = 1_u64;
    let mut push_round_tripped = |payload: EventPayload| {
        let mut envelope = pressure_envelope(&session_id, next_seq);
        *envelope.payload = serde_json::to_value(payload).expect("encode reply event");
        let encoded = serde_json::to_vec(&envelope).expect("encode stored envelope");
        let decoded: RawEnvelope =
            serde_json::from_slice(&encoded).expect("decode independent stored envelope");
        envelopes.push(decoded);
        next_seq = next_seq.saturating_add(1);
    };

    push_round_tripped(EventPayload::Item(ItemEvent::Started {
        item_id: item_id.clone(),
        item: TurnItem::AgentMessage {
            text: ReplyText::default(),
        },
    }));
    for _ in 0..HISTORY_PAGE {
        push_round_tripped(EventPayload::Item(ItemEvent::Delta {
            item_id: item_id.clone(),
            delta: ItemDelta::Text { text: "x".into() },
        }));
    }
    let expected = "x".repeat(HISTORY_PAGE);
    push_round_tripped(EventPayload::Item(ItemEvent::Completed {
        item_id,
        item: TurnItem::AgentMessage {
            text: expected.clone().into(),
        },
    }));
    push_round_tripped(EventPayload::NodeCommitted(TreeNode {
        node: NodeId::new("prompt-reply-arena-node"),
        parent: None,
        kind: NodeKind::AssistantCommit {
            text: expected.clone().into(),
            verdict: VerifyVerdict::NotApplicable,
        },
    }));
    store
        .append(&mut envelopes)
        .await
        .expect("append independently decoded reply events");
    drop(envelopes);

    let uncached = read_all(&store, &session_id).await.expect("paged read_all");
    assert_canonical(&uncached, &expected);
    let head = store.latest_seq(&session_id).await.expect("journal head");
    let cached = replay_cached_session(&store, &session_id, head)
        .await
        .expect("paged cached replay");
    assert_canonical(&cached.envelopes, &expected);
    assert!(cached.active_reply_arenas.is_empty());
    assert!(cached.completed_reply_arenas.is_empty());

    #[cfg(feature = "rss-census")]
    {
        // The deltas, completed item and commit refer to one arena. The wave
        // charges all three references even after the handoff maps empty.
        let mut baseline = cached.envelopes.clone();
        for row in &mut baseline {
            if row.payload.reply_text().is_some() {
                assert!(row.payload.replace_reply_text(ReplyText::default()));
            }
        }
        let without_text = baseline.iter().map(envelope_weight_bytes).sum::<usize>()
            + (cached.envelopes.capacity() - cached.envelopes.len()) * size_of::<RawEnvelope>();
        let cache = PromptHistoryCache::default();
        cache.install(session_id, cached).await;
        let (stats, detail) = cache.rss_census_retention().await;
        assert_eq!(stats.envelope_bytes, without_text + 3 * expected.len());
        assert_eq!(detail["envelope_policy_charge_bytes"], stats.envelope_bytes);
        assert_eq!(
            detail.get("retained_reply_text_bytes"),
            Some(&serde_json::Value::Null)
        );
        assert!(detail.get("decoded_body_bytes_estimate").is_none());
    }
}

/// MUTATION CHECK: retaining the complete decoded journal at terminal idle
/// makes the post-compaction envelope count stay at the old head; dropping the
/// compiled append prefix makes the next run fall back instead of exercising
/// the bounded suffix-extension seam. Dropping the node ancestry spine makes
/// the next assistant node falsely report a missing parent.
#[tokio::test]
async fn idle_compaction_keeps_cross_run_prefix_and_replays_only_the_new_suffix() {
    let store = MemoryStore::new();
    let session_id = SessionId::new("prompt-idle-prefix-compaction");
    let first_run = RunId::new("prompt-idle-prefix-first");
    let next_run = RunId::new("prompt-idle-prefix-next");

    let mut first_user = pressure_envelope(&session_id, 1);
    first_user.run_id = Some(first_run.clone());
    first_user.render.prompt = PromptRender::Verbatim;
    *first_user.payload = serde_json::to_value(EventPayload::UserMessage {
        text: "first cached turn".into(),
        attachments: Vec::new(),
        mode: DeliveryMode::Queue,
    })
    .expect("first user payload");
    let mut first_events = vec![first_user, {
        let mut envelope = pressure_envelope(&session_id, 2);
        envelope.run_id = Some(first_run.clone());
        *envelope.payload = serde_json::to_value(EventPayload::NodeCommitted(TreeNode {
            node: NodeId::new("prompt-idle-prefix-first-user-node"),
            parent: None,
            kind: NodeKind::UserTurn {
                text: "first cached turn".into(),
                attachments: Vec::new(),
            },
        }))
        .expect("first user node payload");
        envelope
    }];
    store
        .append(&mut first_events)
        .await
        .expect("append first user and node");

    let cache = PromptHistoryCache::default();
    cache
        .compile_provider_projection_with_artifacts(
            &store,
            &NoArtifacts,
            &session_id,
            None,
            None,
            &first_run,
        )
        .await
        .expect("compile first request prefix");
    let before = cache.retention_stats().await;
    let released = cache.compact_session_history(&session_id).await;
    let compacted = cache.retention_stats().await;
    assert!(released > 0, "decoded prefix journal must be released");
    assert_eq!(compacted.envelopes, 1, "only the user-node spine remains");
    assert_eq!(compacted.append_prefixes, 1);
    assert_eq!(compacted.exact_projections, 1);
    assert!(compacted.projection_bytes > 0);
    assert!(compacted.body_bytes < before.body_bytes);

    let mut suffix = vec![
        {
            let mut envelope = pressure_envelope(&session_id, 3);
            envelope.run_id = Some(first_run.clone());
            envelope.render.prompt = PromptRender::Verbatim;
            *envelope.payload = serde_json::to_value(EventPayload::Item(ItemEvent::Completed {
                item_id: ItemId::new("prompt-idle-prefix-answer"),
                item: TurnItem::AgentMessage {
                    text: "answer retained through suffix extension".into(),
                },
            }))
            .expect("assistant payload");
            envelope
        },
        {
            let mut envelope = pressure_envelope(&session_id, 4);
            envelope.run_id = Some(first_run.clone());
            *envelope.payload = serde_json::to_value(EventPayload::NodeCommitted(TreeNode {
                node: NodeId::new("prompt-idle-prefix-first-answer-node"),
                parent: Some(NodeId::new("prompt-idle-prefix-first-user-node")),
                kind: NodeKind::AssistantCommit {
                    text: "answer retained through suffix extension".into(),
                    verdict: VerifyVerdict::NotApplicable,
                },
            }))
            .expect("assistant node payload");
            envelope
        },
        {
            let mut envelope = pressure_envelope(&session_id, 5);
            envelope.run_id = Some(first_run.clone());
            *envelope.payload = serde_json::to_value(EventPayload::RunState(RunState::Done))
                .expect("terminal payload");
            envelope
        },
        {
            let mut envelope = pressure_envelope(&session_id, 6);
            envelope.run_id = Some(next_run.clone());
            envelope.render.prompt = PromptRender::Verbatim;
            *envelope.payload = serde_json::to_value(EventPayload::UserMessage {
                text: "next cached turn".into(),
                attachments: Vec::new(),
                mode: DeliveryMode::Queue,
            })
            .expect("next user payload");
            envelope
        },
        {
            let mut envelope = pressure_envelope(&session_id, 7);
            envelope.run_id = Some(next_run.clone());
            *envelope.payload = serde_json::to_value(EventPayload::NodeCommitted(TreeNode {
                node: NodeId::new("prompt-idle-prefix-next-user-node"),
                parent: Some(NodeId::new("prompt-idle-prefix-first-answer-node")),
                kind: NodeKind::UserTurn {
                    text: "next cached turn".into(),
                    attachments: Vec::new(),
                },
            }))
            .expect("next user node payload");
            envelope
        },
    ];
    store
        .append(&mut suffix)
        .await
        .expect("append next-run suffix");

    let expected = PromptHistoryCompiler::compile(&store, &session_id, None, None, &next_run)
        .await
        .expect("fresh suffix oracle");
    let extended = cache
        .compile_provider_projection_with_artifacts(
            &store,
            &NoArtifacts,
            &session_id,
            None,
            None,
            &next_run,
        )
        .await
        .expect("extend compacted prefix");
    assert_eq!(extended.messages, expected);
    assert!(extended.messages.iter().any(|message| {
        message.blocks.iter().any(|block| {
            matches!(block, Block::Text { text } if text == "answer retained through suffix extension")
        })
    }));
}

#[tokio::test]
async fn cached_tree_head_checkpoint_rebuild_preserves_ancestry_and_warm_reads() {
    for missing_parent in [false, true] {
        let store = RevisionStore::default();
        let session = SessionId::new(format!("checkpoint-tree-head-{missing_parent}"));
        let root_id = NodeId::new("checkpoint-root");
        let child_id = NodeId::new("checkpoint-child");
        let root_run = RunId::new("checkpoint-root-run");
        let child_run = RunId::new("checkpoint-child-run");
        if !missing_parent {
            let mut root = pressure_envelope(&session, 1);
            root.run_id = Some(root_run.clone());
            *root.payload = serde_json::to_value(EventPayload::NodeCommitted(TreeNode {
                node: root_id.clone(),
                parent: None,
                kind: NodeKind::UserTurn {
                    text: "checkpointed history".into(),
                    attachments: Vec::new(),
                },
            }))
            .expect("root node");
            store
                .append(&mut [
                    visible_user(
                        &session,
                        &root_run,
                        "checkpoint-root-user",
                        "checkpointed history",
                    ),
                    root,
                ])
                .await
                .expect("durable parent");
        }
        let mut child = pressure_envelope(&session, 2);
        child.run_id = Some(child_run.clone());
        *child.payload = serde_json::to_value(EventPayload::NodeCommitted(TreeNode {
            node: child_id.clone(),
            parent: Some(root_id.clone()),
            kind: NodeKind::UserTurn {
                text: "new turn after restore".into(),
                attachments: Vec::new(),
            },
        }))
        .expect("child node");
        let mut suffix = [
            visible_user(
                &session,
                &child_run,
                "checkpoint-child-user",
                "new turn after restore",
            ),
            child,
        ];
        store.append(&mut suffix).await.expect("durable child");
        let cache = PromptHistoryCache::default();
        let mut resident = CachedPromptSession {
            checkpoint_base: Some(PromptCheckpointBase {
                timeline: PromptTimelineKey {
                    branch_id: None,
                    agent_id: None,
                },
                prefix_node_ids: vec![root_id],
                prefix_run_ids: vec![root_run],
            }),
            ..CachedPromptSession::default()
        };
        if !missing_parent {
            cache
                .compile_provider_projection_with_artifacts(
                    &store,
                    &NoArtifacts,
                    &session,
                    None,
                    None,
                    &child_run,
                )
                .await
                .expect("compile the retained provider prefix");
            let compiled = cache
                .sessions
                .lock()
                .await
                .remove(&session)
                .expect("resident prefix");
            resident.projections = compiled.projections;
            resident.append_prefixes = compiled.append_prefixes;
            resident.saved_boundaries = compiled.saved_boundaries;
        }
        for envelope in &suffix {
            resident.push_envelope(envelope.clone());
        }
        resident.head_seq = suffix[1].seq;
        resident.mutation_generation = Some(0);
        cache.install(session.clone(), resident).await;
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            cache.latest_tree_head(&store, &session, None, None),
        )
        .await
        .expect("checkpoint tree-head lookup completes");
        if missing_parent {
            assert_eq!(
                result
                    .expect_err("a genuinely absent parent remains corrupt")
                    .code,
                ErrorCode::StoreCorrupt
            );
            continue;
        }
        assert_eq!(
            result.expect("checkpoint omission is not durable corruption"),
            Some(Some(child_id.clone()))
        );
        cache.compact_session_history(&session).await;
        store.reset_read_counts();
        let warm = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            cache.latest_tree_head(&store, &session, None, None),
        )
        .await
        .expect("warm tree-head lookup completes")
        .expect("rebuilt resident ancestry");
        assert_eq!(warm, Some(Some(child_id)));
        assert_eq!(store.full_read_count(), 0, "do not replay each actor");
    }
}

#[tokio::test]
async fn cached_tree_head_rebuild_discards_a_projection_replaced_during_replay() {
    let store = RevisionStore::default();
    let session = SessionId::new("checkpoint-rebuild-replacement");
    let run = RunId::new("checkpoint-rebuild-run");
    let node_id = NodeId::new("checkpoint-rebuild-node");
    let mut node = pressure_envelope(&session, 2);
    node.run_id = Some(run.clone());
    *node.payload = serde_json::to_value(EventPayload::NodeCommitted(TreeNode {
        node: node_id.clone(),
        parent: None,
        kind: NodeKind::UserTurn {
            text: "original".into(),
            attachments: Vec::new(),
        },
    }))
    .expect("user node");
    let mut terminal = pressure_envelope(&session, 3);
    terminal.run_id = Some(run.clone());
    *terminal.payload =
        serde_json::to_value(EventPayload::RunState(RunState::Done)).expect("terminal run");
    let mut accepted = [
        visible_user(&session, &run, "checkpoint-original-user", "original"),
        node,
        terminal,
    ];
    store.append(&mut accepted).await.expect("durable history");
    let cache = PromptHistoryCache::default();
    let original = cache
        .compile_provider_projection_with_artifacts(
            &store,
            &NoArtifacts,
            &session,
            None,
            None,
            &run,
        )
        .await
        .expect("compile original prefix");
    assert_eq!(original.messages, vec![Message::user_text("original")]);
    let compiled = cache
        .sessions
        .lock()
        .await
        .remove(&session)
        .expect("resident prefix");
    let resident = CachedPromptSession {
        head_seq: compiled.head_seq,
        revision: compiled.revision,
        mutation_generation: compiled.mutation_generation,
        projections: compiled.projections,
        append_prefixes: compiled.append_prefixes,
        saved_boundaries: compiled.saved_boundaries,
        checkpoint_base: Some(PromptCheckpointBase {
            timeline: PromptTimelineKey {
                branch_id: None,
                agent_id: None,
            },
            prefix_node_ids: vec![node_id.clone()],
            prefix_run_ids: vec![run.clone()],
        }),
        ..CachedPromptSession::default()
    };
    cache.install(session.clone(), resident).await;
    let mut replacement_node = accepted[1].clone();
    *replacement_node.payload = serde_json::to_value(EventPayload::NodeCommitted(TreeNode {
        node: node_id.clone(),
        parent: None,
        kind: NodeKind::UserTurn {
            text: "replacement".into(),
            attachments: Vec::new(),
        },
    }))
    .expect("replacement node");
    // Keep the durable head, event IDs and sequences unchanged. The rewrite
    // happens after suffix validation, inside the first full replay read.
    *store
        .replacements_on_full_read
        .lock()
        .expect("install replacement") = vec![
        (
            accepted[0].seq,
            visible_user(&session, &run, "ignored-id", "replacement"),
        ),
        (accepted[1].seq, replacement_node),
    ];
    let head = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        cache.latest_tree_head(&store, &session, None, None),
    )
    .await
    .expect("revision-checked rebuild completes")
    .expect("rebuild current ancestry");
    assert_eq!(head, Some(Some(node_id)));
    let actual = cache
        .compile_provider_projection_with_artifacts(
            &store,
            &NoArtifacts,
            &session,
            None,
            None,
            &run,
        )
        .await
        .expect("compile the rewritten journal");
    let expected = PromptHistoryCompiler::compile(&store, &session, None, None, &run)
        .await
        .expect("fresh journal oracle");
    assert_eq!(expected, vec![Message::user_text("replacement")]);
    assert_eq!(
        actual.messages, expected,
        "do not resurrect the old compiled prefix"
    );
}

#[tokio::test]
async fn cached_tree_head_unusable_resident_returns_for_journal_fallback() {
    let store = RevisionStore::default();
    let session = SessionId::new("unusable-tree-head");
    let cache = PromptHistoryCache::default();
    cache
        .install(session.clone(), CachedPromptSession::default())
        .await;
    let head = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        cache.latest_tree_head(&store, &session, None, None),
    )
    .await
    .expect("unusable resident lookup completes")
    .expect("journal fallback remains available");
    assert_eq!(head, None);
}

/// MUTATION CHECK: bypassing the resident prompt projection here restores one
/// complete journal replay per actor, even though provider prompt compilation
/// itself advances only the filtered suffix.
#[tokio::test]
async fn cached_tree_head_uses_the_revision_checked_terminal_projection() {
    let store = RevisionStore::default();
    let session = SessionId::new("prompt-cached-tree-head");
    let first_run = RunId::new("prompt-cached-tree-head-first");
    let next_run = RunId::new("prompt-cached-tree-head-next");
    let first_node_id = NodeId::new("prompt-cached-tree-head-first-node");
    let answer_node_id = NodeId::new("prompt-cached-tree-head-answer-node");
    let next_node_id = NodeId::new("prompt-cached-tree-head-next-node");

    let mut first_node = pressure_envelope(&session, 2);
    first_node.run_id = Some(first_run.clone());
    *first_node.payload = serde_json::to_value(EventPayload::NodeCommitted(TreeNode {
        node: first_node_id.clone(),
        parent: None,
        kind: NodeKind::UserTurn {
            text: "first turn".into(),
            attachments: Vec::new(),
        },
    }))
    .expect("first node");
    store
        .append(&mut [
            visible_user(
                &session,
                &first_run,
                "prompt-cached-tree-head-user",
                "first turn",
            ),
            first_node,
        ])
        .await
        .expect("append initial tree");

    let cache = PromptHistoryCache::default();
    cache
        .compile_provider_projection_with_artifacts(
            &store,
            &NoArtifacts,
            &session,
            None,
            None,
            &first_run,
        )
        .await
        .expect("compile terminal projection");
    cache.compact_session_history(&session).await;

    let mut answer_node = pressure_envelope(&session, 3);
    answer_node.run_id = Some(first_run.clone());
    *answer_node.payload = serde_json::to_value(EventPayload::NodeCommitted(TreeNode {
        node: answer_node_id.clone(),
        parent: Some(first_node_id),
        kind: NodeKind::AssistantCommit {
            text: "first answer".into(),
            verdict: VerifyVerdict::NotApplicable,
        },
    }))
    .expect("answer node");
    let mut terminal = pressure_envelope(&session, 4);
    terminal.run_id = Some(first_run);
    *terminal.payload =
        serde_json::to_value(EventPayload::RunState(RunState::Done)).expect("terminal state");
    let mut next_node = pressure_envelope(&session, 6);
    next_node.run_id = Some(next_run.clone());
    *next_node.payload = serde_json::to_value(EventPayload::NodeCommitted(TreeNode {
        node: next_node_id.clone(),
        parent: Some(answer_node_id),
        kind: NodeKind::UserTurn {
            text: "next turn".into(),
            attachments: Vec::new(),
        },
    }))
    .expect("next node");
    store
        .append(&mut [
            answer_node,
            terminal,
            visible_user(
                &session,
                &next_run,
                "prompt-cached-tree-head-next-user",
                "next turn",
            ),
            next_node,
        ])
        .await
        .expect("append tree suffix");
    store.reset_read_counts();

    let cached = cache
        .latest_tree_head(&store, &session, None, None)
        .await
        .expect("resolve cached tree head");
    assert_eq!(cached, Some(Some(next_node_id.clone())));
    assert_eq!(store.full_read_count(), 0, "cache path must not replay");
    assert!(
        store.suffix_read_count() > 0,
        "cache path must verify revision"
    );

    let oracle = PromptHistoryCompiler::latest_head(&store, &session, None, None)
        .await
        .expect("journal tree-head oracle");
    assert_eq!(cached.flatten(), oracle);
}

/// MUTATION: omit the retraction fact index or preserve a pre-retraction
/// compiled prefix. The next request must never resurrect the editable draft,
/// including after the cache evicts the original journal bodies.
#[tokio::test]
async fn retracted_prompt_is_excluded_from_cold_warm_compacted_and_evicted_history() {
    use haider_protocol::retraction::PromptRetractedV1;
    for cache_mode in ["cold", "warm", "compacted", "evicted"] {
        let store = MemoryStore::new();
        let session = SessionId::new(format!("retraction-history-{cache_mode}"));
        let first_run = RunId::new("retraction-history-first");
        let next_run = RunId::new("retraction-history-next");
        let mut user = pressure_envelope(&session, 1);
        user.run_id = Some(first_run.clone());
        user.render.prompt = PromptRender::Verbatim;
        *user.payload = serde_json::to_value(EventPayload::UserMessage {
            text: "draft that must leave history".into(),
            attachments: Vec::new(),
            mode: DeliveryMode::Queue,
        })
        .expect("first user");
        let mut user_node = pressure_envelope(&session, 2);
        user_node.run_id = Some(first_run.clone());
        *user_node.payload = serde_json::to_value(EventPayload::NodeCommitted(TreeNode {
            node: NodeId::new("retract-user-node"),
            parent: None,
            kind: NodeKind::UserTurn {
                text: "draft that must leave history".into(),
                attachments: Vec::new(),
            },
        }))
        .expect("first node");
        let mut accepted = [user, user_node];
        store.append(&mut accepted).await.expect("accepted prompt");
        let cache = PromptHistoryCache::default();
        if cache_mode != "cold" {
            let initial = cache
                .compile_provider_projection_with_artifacts(
                    &store,
                    &NoArtifacts,
                    &session,
                    None,
                    None,
                    &first_run,
                )
                .await
                .expect("initial history");
            assert_eq!(initial.messages.len(), 1);
            if cache_mode == "compacted" {
                cache.compact_session_history(&session).await;
            }
            if cache_mode == "evicted" {
                cache.evict_session_bodies(&session).await;
            }
        }
        let mut fact = pressure_envelope(&session, 3);
        fact.run_id = Some(first_run.clone());
        *fact.payload = PromptRetractedV1 {
            prompt_seq: accepted[0].seq,
            prompt_node_id: NodeId::new("retract-user-node"),
            text: "draft that must leave history".into(),
            attachments: Vec::new(),
        }
        .to_payload_value()
        .expect("retraction fact");
        let mut terminal = pressure_envelope(&session, 4);
        terminal.run_id = Some(first_run.clone());
        *terminal.payload =
            serde_json::json!({"type":"run_state", "state":"cancelled", "reason":"retracted"});
        let mut next_user = pressure_envelope(&session, 5);
        next_user.run_id = Some(next_run.clone());
        next_user.render.prompt = PromptRender::Verbatim;
        *next_user.payload = serde_json::to_value(EventPayload::UserMessage {
            text: "edited replacement".into(),
            attachments: Vec::new(),
            mode: DeliveryMode::Queue,
        })
        .expect("replacement user");
        let mut next_node = pressure_envelope(&session, 6);
        next_node.run_id = Some(next_run.clone());
        *next_node.payload = serde_json::to_value(EventPayload::NodeCommitted(TreeNode {
            node: NodeId::new("replacement-user-node"),
            parent: Some(NodeId::new("retract-user-node")),
            kind: NodeKind::UserTurn {
                text: "edited replacement".into(),
                attachments: Vec::new(),
            },
        }))
        .expect("replacement node");
        store
            .append(&mut [fact, terminal, next_user, next_node])
            .await
            .expect("retract and replace");
        let projection = cache
            .compile_provider_projection_with_artifacts(
                &store,
                &NoArtifacts,
                &session,
                None,
                None,
                &next_run,
            )
            .await
            .expect("replacement history");
        assert_eq!(
            projection.messages,
            vec![Message::user_text("edited replacement")],
            "{cache_mode}"
        );
        let cold = PromptHistoryCache::default()
            .compile_provider_projection_with_artifacts(
                &store,
                &NoArtifacts,
                &session,
                None,
                None,
                &next_run,
            )
            .await
            .expect("cold parity");
        assert_eq!(projection, cold, "{cache_mode}");
    }
}

fn continuation_round_fixture(with_text: bool, deferred: bool, opaque: bool) -> Vec<RawEnvelope> {
    let session = SessionId::new("continuation-round-session");
    let run = RunId::new("continuation-round-run");
    let mut rows = vec![visible_user(&session, &run, "round-user", "question")];
    let mut push = |payload: serde_json::Value, prompt| {
        let mut row = pressure_envelope(&session, 0);
        row.run_id = Some(run.clone());
        row.render.prompt = prompt;
        row.payload = payload.into();
        rows.push(row);
    };
    let text = serde_json::json!({"item":"agent_message","text":"before tools"});
    if with_text {
        push(
            serde_json::json!({"type":"item","event":"started","item_id":"text","item":text}),
            PromptRender::Verbatim,
        );
        push(
            serde_json::json!({"type":"item","event":"completed","item_id":"text","item":text}),
            PromptRender::Verbatim,
        );
    }
    for call in ["one", "two"] {
        push(
            serde_json::json!({"type":"item","event":"started","item_id":call,"item":{"item":"tool_call","call_id":call,"name":"list_tools","args":{},"status":"in_progress"}}),
            PromptRender::Verbatim,
        );
    }
    if deferred {
        push(
            serde_json::json!({"type":"item","event":"completed","item_id":"terminal","item":{"item":"extension","kind":"provider_round_terminal_v1","data":{"reason":"tool_use"}}}),
            PromptRender::Omit,
        );
    }
    for call in ["one", "two"] {
        push(
            serde_json::json!({"type":"tool_result","call_id":call,"result":{"preview":call,"truncated":false,"effects":[]}}),
            PromptRender::Verbatim,
        );
        push(
            serde_json::json!({"type":"item","event":"completed","item_id":call,"item":{"item":"tool_call","call_id":call,"name":"list_tools","args":{},"status":"completed"}}),
            PromptRender::Verbatim,
        );
    }
    if opaque {
        push(
            serde_json::json!({"type":"item","event":"completed","item_id":"opaque","item":{"item":"extension","kind":"provider_opaque","data":{"provider":"openai","data":{"id":"native-state"}}}}),
            PromptRender::Verbatim,
        );
    }
    if !deferred {
        push(
            serde_json::json!({"type":"item","event":"completed","item_id":"terminal","item":{"item":"extension","kind":"provider_round_terminal_v1","data":{"reason":"tool_use"}}}),
            PromptRender::Omit,
        );
    }
    push(
        serde_json::json!({"type":"item","event":"started","item_id":"partial","item":{"item":"agent_message","text":""}}),
        PromptRender::Verbatim,
    );
    push(
        serde_json::json!({"type":"item","event":"completed","item_id":"partial","item":{"item":"incomplete_agent_message","text":"interrupted","interruption":{"subcode":"usage-limit","title":"Usage window","detail":"interrupted","scope":"turn","allowed_actions":[]}}}),
        PromptRender::Verbatim,
    );
    push(
        serde_json::json!({"type":"item","event":"completed","item_id":"continuation","item":{"item":"extension","kind":AUTOMATIC_CONTINUATION_KIND,"data":{"incomplete_items":["partial"]}}}),
        PromptRender::Verbatim,
    );
    for (index, row) in rows.iter_mut().enumerate() {
        row.seq = index as u64 + 1;
        row.payload
            .decode_event()
            .expect("typed continuation fixture");
    }
    rows
}

#[test]
fn quota_replay_preserves_text_multiple_tools_and_deferred_round_boundaries() {
    for (text, deferred) in [(false, false), (true, false), (false, true), (true, true)] {
        let rows = continuation_round_fixture(text, deferred, false);
        let run = RunId::new("continuation-round-run");
        let rendered = render_journal(&rows, &rows, None, None, Some(&run), true)
            .expect("continuation projection");
        let mut blocks = Vec::new();
        if text {
            blocks.push(Block::Text {
                text: "before tools".into(),
            });
        }
        for call in ["one", "two"] {
            blocks.push(Block::ToolCall {
                call_id: call.into(),
                name: "list_tools".into(),
                args: serde_json::json!({}),
            });
        }
        assert_eq!(
            rendered.messages[1],
            Message::assistant(blocks),
            "text={text} deferred={deferred}"
        );
        assert_eq!(
            rendered
                .messages
                .iter()
                .map(|message| message.role)
                .collect::<Vec<_>>(),
            vec![
                MessageRole::User,
                MessageRole::Assistant,
                MessageRole::Tool,
                MessageRole::Tool,
                MessageRole::Assistant,
                MessageRole::User
            ]
        );
        assert_eq!(
            rendered.messages[4],
            Message::assistant(vec![Block::Text {
                text: "interrupted".into()
            }])
        );
        assert_eq!(
            rendered.messages[5],
            Message::user_text(AUTOMATIC_CONTINUATION_NOTE)
        );
    }
}

/// Counts rows returned past a reader's seal. Rows a writer committed after
/// a captured head must be neither fetched nor decoded.
struct SealWatchStore {
    inner: MemoryStore,
    seal: AtomicU64,
    rows: AtomicUsize,
    beyond_seal: AtomicUsize,
}

#[async_trait]
impl StoreHandle for SealWatchStore {
    async fn append(&self, envelopes: &mut [RawEnvelope]) -> Result<CommittedRange, HaiderError> {
        self.inner.append(envelopes).await
    }

    async fn read(
        &self,
        session_id: &SessionId,
        since_seq: u64,
        limit: usize,
    ) -> Result<Vec<RawEnvelope>, HaiderError> {
        let page = self.inner.read(session_id, since_seq, limit).await?;
        let seal = self.seal.load(AtomicOrdering::Relaxed);
        self.rows.fetch_add(page.len(), AtomicOrdering::Relaxed);
        self.beyond_seal.fetch_add(
            page.iter().filter(|envelope| envelope.seq > seal).count(),
            AtomicOrdering::Relaxed,
        );
        Ok(page)
    }

    async fn latest_seq(&self, session_id: &SessionId) -> Result<u64, HaiderError> {
        self.inner.latest_seq(session_id).await
    }

    async fn branch_lineage(
        &self,
        session_id: &SessionId,
        branch_id: Option<&haider_protocol::ids::BranchId>,
    ) -> Result<Vec<haider_protocol::branch::BranchDescriptor>, HaiderError> {
        self.inner.branch_lineage(session_id, branch_id).await
    }
}

#[test]
fn quota_replay_groups_native_state_and_remaps_later_user_boundary() {
    let mut rows = continuation_round_fixture(true, false, true);
    let previous = RunId::new("continuation-round-run");
    let next = RunId::new("next-round-run");
    let mut terminal = pressure_envelope(&rows[0].session_id, 0);
    terminal.run_id = Some(previous);
    terminal.payload = serde_json::json!({"type":"run_state","state":"done"}).into();
    terminal.seq = rows.len() as u64 + 1;
    rows.push(terminal);
    let mut user = visible_user(&rows[0].session_id, &next, "next-user", "next question");
    user.seq = rows.len() as u64 + 1;
    rows.push(user);
    let rendered = render_journal(&rows, &rows, None, None, Some(&next), true).expect("later turn");
    assert_eq!(rendered.messages[1].blocks.len(), 4);
    assert!(matches!(
        rendered.messages[1].blocks.last(),
        Some(Block::ProviderOpaque { .. })
    ));
    assert_eq!(rendered.current_user_start, Some(6));
    assert_eq!(rendered.messages[6], Message::user_text("next question"));
}

#[test]
fn ordinary_replay_keeps_existing_message_boundaries() {
    let mut rows = continuation_round_fixture(true, false, false);
    rows.retain(|row| {
        row.payload
            .get("item_id")
            .and_then(serde_json::Value::as_str)
            != Some("continuation")
    });
    let run = RunId::new("continuation-round-run");
    let mut facts = JournalFacts::build(&rows, None, None).expect("ordinary facts");
    facts.terminal.insert(run, RunState::Done);
    let rendered =
        render_journal_with_facts(&rows, &facts, None, None, None, false).expect("ordinary replay");
    assert_eq!(
        rendered.messages[1],
        Message::assistant(vec![Block::Text {
            text: "before tools".into()
        }])
    );
    assert_eq!(
        rendered
            .messages
            .iter()
            .filter(|message| message.role == MessageRole::Assistant)
            .count(),
        3
    );
}

#[tokio::test]
async fn quota_replay_grouping_matches_warm_cold_and_later_turn_projections() {
    let store = RevisionStore::default();
    let mut rows = continuation_round_fixture(true, true, false);
    let session = rows[0].session_id.clone();
    let run = rows[0].run_id.clone().expect("fixture run");
    let marker = rows.pop().expect("continuation marker");
    store
        .append(&mut rows)
        .await
        .expect("pre-continuation journal");
    let cache = PromptHistoryCache::default();
    cache
        .compile_provider_projection_with_artifacts(
            &store,
            &NoArtifacts,
            &session,
            None,
            None,
            &run,
        )
        .await
        .expect("warm initial prefix");
    store
        .append(&mut [marker])
        .await
        .expect("automatic continuation");
    let warm = cache
        .compile_provider_projection_with_artifacts(
            &store,
            &NoArtifacts,
            &session,
            None,
            None,
            &run,
        )
        .await
        .expect("warm continued prefix");
    let cold = PromptHistoryCache::default()
        .compile_provider_projection_with_artifacts(
            &store,
            &NoArtifacts,
            &session,
            None,
            None,
            &run,
        )
        .await
        .expect("cold continued prefix");
    assert_eq!(warm, cold);
    assert_eq!(warm.messages[1].blocks.len(), 3);
    let next = RunId::new("cache-next-run");
    let mut terminal = pressure_envelope(&session, 0);
    terminal.run_id = Some(run);
    terminal.payload = serde_json::json!({"type":"run_state","state":"done"}).into();
    let user = visible_user(&session, &next, "cache-next-user", "next question");
    store
        .append(&mut [terminal, user])
        .await
        .expect("next turn");
    let later = cache
        .compile_provider_projection_with_artifacts(
            &store,
            &NoArtifacts,
            &session,
            None,
            None,
            &next,
        )
        .await
        .expect("warm later turn");
    let restarted = PromptHistoryCache::default()
        .compile_provider_projection_with_artifacts(
            &store,
            &NoArtifacts,
            &session,
            None,
            None,
            &next,
        )
        .await
        .expect("cold later turn");
    assert_eq!(later, restarted);
    assert_eq!(
        &later.messages[..warm.messages.len()],
        warm.messages.as_slice()
    );
}

#[test]
fn quota_replay_uses_request_identity_for_terminal_and_native_state_ordering() {
    let mut rows = continuation_round_fixture(true, true, true);
    for row in &mut rows {
        let item_id = row
            .payload
            .get("item_id")
            .and_then(serde_json::Value::as_str);
        let ordinal = if matches!(item_id, Some("partial" | "continuation")) {
            2
        } else {
            1
        };
        row.payload.insert_metadata(
            "provider_request",
            serde_json::json!({
                "session_id":row.session_id,"run_id":row.run_id,"turn_ordinal":1,
                "request_ordinal":ordinal,"request_kind":"primary"
            }),
        );
    }
    let run = RunId::new("continuation-round-run");
    let rendered = render_journal(&rows, &rows, None, None, Some(&run), true)
        .expect("request-identified projection");
    assert_eq!(rendered.messages[1].blocks.len(), 4);
    assert!(matches!(
        rendered.messages[1].blocks.last(),
        Some(Block::ProviderOpaque { .. })
    ));
    assert_eq!(rendered.messages.len(), 6);
}

#[test]
fn quota_replay_keeps_deferred_call_before_text_completed_while_it_waited() {
    let mut rows = continuation_round_fixture(true, true, false);
    let index = rows
        .iter()
        .position(|row| {
            row.payload
                .get("item_id")
                .and_then(serde_json::Value::as_str)
                == Some("terminal")
        })
        .expect("terminal");
    let mut finalized = rows[index].clone();
    finalized.payload = serde_json::json!({"type":"item","event":"completed","item_id":"arguments","item":{"item":"extension","kind":haider_protocol::item::TOOL_ARGUMENTS_FINALIZED_EXTENSION_KIND,"data":{"tool_item_id":"one","call_id":"one","name":"list_tools","arguments":{}}}}).into();
    rows.insert(index, finalized);
    let mut text = rows[1].clone();
    text.payload = serde_json::json!({"type":"item","event":"completed","item_id":"later-text","item":{"item":"agent_message","text":"after deferred call"}}).into();
    rows.insert(index + 1, text);
    for (index, row) in rows.iter_mut().enumerate() {
        row.seq = index as u64 + 1;
    }
    let run = RunId::new("continuation-round-run");
    let rendered =
        render_journal(&rows, &rows, None, None, Some(&run), true).expect("deferred ordering");
    let blocks = &rendered.messages[1].blocks;
    assert!(matches!(&blocks[1], Block::ToolCall { call_id, .. } if call_id == "one"));
    assert!(
        matches!(&blocks[2], Block::Text { text } if text.to_owned_string() == "after deferred call")
    );
}

#[test]
fn quota_replay_keeps_buffered_script_before_text_and_late_finalization() {
    let mut rows = continuation_round_fixture(true, true, false);
    let index = rows
        .iter()
        .position(|row| {
            row.payload
                .get("item_id")
                .and_then(serde_json::Value::as_str)
                == Some("terminal")
        })
        .expect("terminal");
    let mut ended = rows[index].clone();
    ended.payload = serde_json::json!({"type":"item","event":"completed","item_id":"end-receipt","item":{"item":"extension","kind":crate::actor::ROUTE_REPLAY_EVENT_EXTENSION_KIND,"data":{"response_epoch":0,"stream_event":{"event":"tool_call_end","call_id":"one"}}}}).into();
    rows.insert(index, ended);
    let mut text = rows[1].clone();
    text.payload = serde_json::json!({"type":"item","event":"completed","item_id":"script-later-text","item":{"item":"agent_message","text":"after buffered script"}}).into();
    rows.insert(index + 1, text);
    let mut finalized = rows[index + 2].clone();
    finalized.payload = serde_json::json!({"type":"item","event":"completed","item_id":"late-arguments","item":{"item":"extension","kind":haider_protocol::item::TOOL_ARGUMENTS_FINALIZED_EXTENSION_KIND,"data":{"tool_item_id":"one","call_id":"one","name":"tool_script","arguments":"{}"}}}).into();
    rows.insert(index + 3, finalized);
    for row in &mut rows {
        if row
            .payload
            .get("item_id")
            .and_then(serde_json::Value::as_str)
            == Some("one")
        {
            (*row.payload)["item"]["name"] = serde_json::json!("tool_script");
        }
    }
    for (index, row) in rows.iter_mut().enumerate() {
        row.seq = index as u64 + 1;
    }
    let run = RunId::new("continuation-round-run");
    let rendered = render_journal(&rows, &rows, None, None, Some(&run), true)
        .expect("buffered script ordering");
    let blocks = &rendered.messages[1].blocks;
    assert!(
        matches!(&blocks[1], Block::ToolCall { call_id, name, .. } if call_id == "one" && name == "tool_script")
    );
    assert!(
        matches!(&blocks[2], Block::Text { text } if text.to_owned_string() == "after buffered script")
    );
}

#[test]
fn sealed_read_limit_is_the_remaining_admitted_rows_capped_by_the_page() {
    assert_eq!(crate::sealed_read_limit(1, 2, HISTORY_PAGE), 1);
    assert_eq!(crate::sealed_read_limit(0, 300, HISTORY_PAGE), HISTORY_PAGE);
    assert_eq!(crate::sealed_read_limit(256, 300, HISTORY_PAGE), 44);
    assert_eq!(crate::sealed_read_limit(9, 3, HISTORY_PAGE), 0);
}

/// MUTATION CHECK: request `HISTORY_PAGE` rows in the cold prompt replay
/// instead of the sealed limit. Expected runtime failure: rows 3..=6, which a
/// writer committed after the captured head 2, are fetched (`beyond_seal`).
#[tokio::test]
async fn cold_prompt_replay_reads_only_through_its_captured_head() {
    let session_id = SessionId::new("prompt-sealed-cold");
    let store = SealWatchStore {
        inner: MemoryStore::new(),
        seal: AtomicU64::new(2),
        rows: AtomicUsize::new(0),
        beyond_seal: AtomicUsize::new(0),
    };
    let mut journal = (1..=6)
        .map(|ordinal| pressure_envelope(&session_id, ordinal))
        .collect::<Vec<_>>();
    store.append(&mut journal).await.expect("journal");
    let cached = replay_cached_session_without_authority(&store, &session_id, 2)
        .await
        .expect("sealed cold replay");
    assert_eq!(cached.head_seq, 2);
    assert_eq!(store.rows.load(AtomicOrdering::Relaxed), 2);
    assert_eq!(store.beyond_seal.load(AtomicOrdering::Relaxed), 0);

    // Mirror control: the newer seal folds every later row.
    store.seal.store(6, AtomicOrdering::Relaxed);
    store.rows.store(0, AtomicOrdering::Relaxed);
    let cached = replay_cached_session_without_authority(&store, &session_id, 6)
        .await
        .expect("newer cold replay");
    assert_eq!(cached.head_seq, 6);
    assert_eq!(store.rows.load(AtomicOrdering::Relaxed), 6);
    assert_eq!(store.beyond_seal.load(AtomicOrdering::Relaxed), 0);
}

/// Journal-only stores have no SQL reducer index. A filtered read must still
/// stop scanning at the seal when every matching fact is in the future.
#[tokio::test]
async fn sealed_journal_only_reducer_does_not_scan_future_matching_rows() {
    let session = SessionId::new("sealed-journal-only-reducer");
    let store = SealWatchStore {
        inner: MemoryStore::new(),
        seal: AtomicU64::new(2),
        rows: AtomicUsize::new(0),
        beyond_seal: AtomicUsize::new(0),
    };
    let mut rows = (1..=6)
        .map(|n| {
            let mut row = pressure_envelope(&session, n);
            row.payload =
                serde_json::json!({"type": if n <= 2 {"unrelated"} else {"selected"}}).into();
            row
        })
        .collect::<Vec<_>>();
    store.append(&mut rows).await.expect("journal");
    let old = store
        .read_reducer_page_through_for(
            haider_platform::phase_trace::StoreReadCaller::PromptHistory,
            &session,
            0,
            2,
            HISTORY_PAGE,
            usize::MAX,
            &["selected"],
        )
        .await
        .expect("old seal");
    assert!(old.is_empty());
    assert_eq!(store.rows.load(AtomicOrdering::Relaxed), 2);
    assert_eq!(store.beyond_seal.load(AtomicOrdering::Relaxed), 0);
    store.seal.store(6, AtomicOrdering::Relaxed);
    let advanced = store
        .read_reducer_page_through_for(
            haider_platform::phase_trace::StoreReadCaller::PromptHistory,
            &session,
            0,
            6,
            HISTORY_PAGE,
            usize::MAX,
            &["selected"],
        )
        .await
        .expect("new seal");
    assert_eq!(
        advanced.iter().map(|row| row.seq).collect::<Vec<_>>(),
        [3, 4, 5, 6]
    );
    assert_eq!(store.beyond_seal.load(AtomicOrdering::Relaxed), 0);
}

/// The warm prompt suffix and the checkpoint tree-anchor scan are sealed by
/// a head observed under journal authority; both request through it.
#[test]
fn warm_suffix_and_checkpoint_anchor_reads_request_through_their_seal() {
    let source = include_str!("prompt_history.rs");
    for (signature, bound) in [
        (
            "\n    async fn compile_provider_projection_with_artifacts(",
            "crate::sealed_read_limit(cursor, head_seq, HISTORY_PAGE)",
        ),
        (
            "async fn load_prompt_checkpoint(",
            "crate::sealed_read_limit(anchor_cursor, decoded.through_seq, HISTORY_PAGE)",
        ),
        (
            "async fn replay_cached_session_without_authority(",
            "crate::sealed_read_limit(cursor, head_seq, HISTORY_PAGE)",
        ),
    ] {
        assert_eq!(source.matches(signature).count(), 1, "unique sealed reader");
        let start = source.find(signature).expect("sealed prompt reader");
        let rest = &source[start + 1..];
        let end = [
            "\nasync fn ",
            "\nfn ",
            "\n    async fn ",
            "\n    fn ",
            "\npub",
        ]
        .iter()
        .filter_map(|marker| rest.find(marker))
        .min()
        .unwrap_or(rest.len());
        assert!(
            rest[..end].contains(bound),
            "`{signature}` must request through its seal"
        );
    }
}

// Independent wave rule. Prefixes win on alias, distinct outer projections
// both count even if they share the same underlying text.
#[tokio::test]
async fn projection_policy_charge_preserves_wave_order_and_saturation() {
    let run = RunId::new("alias");
    let prefix = Arc::new(CompiledPromptProjection {
        messages: vec![Message::user_text("shared")],
        stable_history_end: 0,
        current_user_start: 0,
        latest_compaction_summary_end: None,
    });
    let distinct = Arc::new((*prefix).clone());
    for evicted in [false, true] {
        for prefix_charge in [0, 17, usize::MAX] {
            for exact in [None, Some(&prefix), Some(&distinct)] {
                let mut entry = CachedPromptSession {
                    bodies_evicted: evicted,
                    ..Default::default()
                };
                entry.append_prefixes.insert(
                    PromptProjectionScope {
                        branch_id: None,
                        agent_id: None,
                        compaction_epoch: 0,
                    },
                    CachedCompiledPrefix {
                        head_seq: 1,
                        current_run: run.clone(),
                        current_run_terminal: false,
                        projection: Some(Arc::clone(&prefix)),
                        body_bytes: prefix_charge,
                        cursor: PromptProjectionCursor::Journal,
                    },
                );
                entry.projections.insert(
                    PromptProjectionKey {
                        head_seq: 1,
                        current_run: run.clone(),
                        branch_id: None,
                        agent_id: None,
                        compaction_epoch: 0,
                    },
                    CachedExactProjection {
                        projection: exact.cloned(),
                        body_bytes: 23,
                        cursor: PromptProjectionCursor::Journal,
                    },
                );
                let expected = if evicted {
                    0
                } else if exact.is_some_and(|p| Arc::ptr_eq(p, &distinct)) {
                    prefix_charge.saturating_add(23)
                } else {
                    prefix_charge
                };
                assert_eq!(entry.retained_projection_bytes(), expected);
                let cache = PromptHistoryCache::default();
                cache
                    .sessions
                    .lock()
                    .await
                    .insert(SessionId::new("one"), entry);
                let stats = cache.retention_stats().await;
                assert_eq!(stats.projection_bytes, expected);
                #[cfg(feature = "rss-census")]
                {
                    let (sample, detail) = cache.rss_census_retention().await;
                    assert_eq!(sample, stats);
                    assert_eq!(
                        detail["per_session"][0]["projection_policy_charge_bytes"],
                        expected
                    );
                }
            }
        }
    }
}
