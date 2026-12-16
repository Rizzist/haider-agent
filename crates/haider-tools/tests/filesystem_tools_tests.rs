#![allow(clippy::expect_used)]

use haider_protocol::EventPayload;
use haider_protocol::effect::{EffectClass, EffectOutcome, EffectPhase, FileFreshness};
use haider_protocol::ids::{ArtifactRef, RunId, SessionId};
use haider_tools::{
    CasSink, ChangeLedger, EffectBroker, FsEdit, FsRead, FsSearch, FsWrite, JournalSink,
    PermissionPolicy, ResultBounds, ToolError, ToolResult, TurnAttribution,
};
#[cfg(unix)]
use haider_tools::{ChangeLedgerSink, FsWriteRecord};
use std::fs;
use std::path::Path;
#[cfg(unix)]
use std::sync::Barrier;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
#[cfg(unix)]
use std::time::Duration;

// Every JournalSink double in this module is constructed as one value and
// moved exactly once into one broker. Arc fields expose read-only observation
// or synchronization state; they are implementation details of that sole sink
// value and are never used to box a second sink over the same journal.

fn test_checkpoint_artifact(bytes: &[u8]) -> ArtifactRef {
    ArtifactRef::new(format!("blake3:{}", blake3::hash(bytes).to_hex()))
}

#[derive(Debug, Default)]
struct SharedJournalStorage {
    payloads: Mutex<Vec<EventPayload>>,
    sink_taken: AtomicBool,
}

impl SharedJournalStorage {
    fn claim_sole_sink(&self, claimed: &mut bool) {
        if !*claimed {
            debug_assert!(
                !self.sink_taken.swap(true, Ordering::SeqCst),
                "test journal storage was boxed behind more than one sink value"
            );
            *claimed = true;
        }
    }
}

#[derive(Debug, Default)]
struct RecordingJournal {
    payloads: Vec<EventPayload>,
}

#[async_trait::async_trait]
impl JournalSink for RecordingJournal {
    async fn append(&mut self, payload: EventPayload) -> ToolResult<()> {
        self.payloads.push(payload);
        Ok(())
    }

    fn supports_checkpoint_batches(&self) -> bool {
        true
    }
    fn supports_checkpoint_artifacts(&self) -> bool {
        true
    }

    async fn put_checkpoint_artifact(&mut self, bytes: &[u8]) -> ToolResult<ArtifactRef> {
        Ok(test_checkpoint_artifact(bytes))
    }

    async fn append_checkpointed(
        &mut self,
        outcome: EventPayload,
        checkpoint: EventPayload,
    ) -> ToolResult<()> {
        self.payloads.extend([outcome, checkpoint]);
        Ok(())
    }
}

#[derive(Debug, Default)]
struct SharedRecordingJournal {
    storage: Arc<SharedJournalStorage>,
    claimed: bool,
}

#[derive(Debug, Clone)]
struct JournalObserver {
    storage: Arc<SharedJournalStorage>,
}

impl JournalObserver {
    fn effect_phases(&self) -> Vec<EffectPhase> {
        self.storage
            .payloads
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .filter_map(|payload| match payload {
                EventPayload::Effect(phase) => Some(phase.clone()),
                _ => None,
            })
            .collect()
    }
}

impl SharedRecordingJournal {
    fn observer(&self) -> JournalObserver {
        JournalObserver {
            storage: Arc::clone(&self.storage),
        }
    }
}

#[async_trait::async_trait]
impl JournalSink for SharedRecordingJournal {
    async fn append(&mut self, payload: EventPayload) -> ToolResult<()> {
        self.storage.claim_sole_sink(&mut self.claimed);
        self.storage
            .payloads
            .lock()
            .map_err(|_| ToolError::journal("shared recording journal lock is poisoned"))?
            .push(payload);
        Ok(())
    }

    fn supports_checkpoint_batches(&self) -> bool {
        true
    }
    fn supports_checkpoint_artifacts(&self) -> bool {
        true
    }

    async fn put_checkpoint_artifact(&mut self, bytes: &[u8]) -> ToolResult<ArtifactRef> {
        Ok(test_checkpoint_artifact(bytes))
    }

    async fn append_checkpointed(
        &mut self,
        outcome: EventPayload,
        checkpoint: EventPayload,
    ) -> ToolResult<()> {
        self.storage.claim_sole_sink(&mut self.claimed);
        self.storage
            .payloads
            .lock()
            .map_err(|_| ToolError::journal("shared recording journal lock is poisoned"))?
            .extend([outcome, checkpoint]);
        Ok(())
    }
}

#[derive(Debug, Default)]
struct TerminalGateJournal {
    storage: Arc<SharedJournalStorage>,
    claimed: bool,
    reached: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
    terminal_attempts: Arc<AtomicUsize>,
    terminal_completions: Arc<AtomicUsize>,
}

impl TerminalGateJournal {
    fn observer(&self) -> JournalObserver {
        JournalObserver {
            storage: Arc::clone(&self.storage),
        }
    }
}

#[async_trait::async_trait]
impl JournalSink for TerminalGateJournal {
    async fn append(&mut self, payload: EventPayload) -> ToolResult<()> {
        self.storage.claim_sole_sink(&mut self.claimed);
        let is_terminal = matches!(payload, EventPayload::Effect(EffectPhase::Outcome { .. }));
        if is_terminal && self.terminal_attempts.fetch_add(1, Ordering::SeqCst) == 0 {
            // The legal cancellation gate is before the append records
            // anything; this double never commits and then yields.
            self.reached.notify_one();
            self.release.notified().await;
        }
        self.storage
            .payloads
            .lock()
            .map_err(|_| ToolError::journal("terminal gate journal lock is poisoned"))?
            .push(payload);
        if is_terminal {
            self.terminal_completions.fetch_add(1, Ordering::SeqCst);
        }
        Ok(())
    }

    fn supports_checkpoint_batches(&self) -> bool {
        true
    }
    fn supports_checkpoint_artifacts(&self) -> bool {
        true
    }

    async fn put_checkpoint_artifact(&mut self, bytes: &[u8]) -> ToolResult<ArtifactRef> {
        Ok(test_checkpoint_artifact(bytes))
    }

    async fn append_checkpointed(
        &mut self,
        outcome: EventPayload,
        checkpoint: EventPayload,
    ) -> ToolResult<()> {
        self.storage.claim_sole_sink(&mut self.claimed);
        if self.terminal_attempts.fetch_add(1, Ordering::SeqCst) == 0 {
            self.reached.notify_one();
            self.release.notified().await;
        }
        self.storage
            .payloads
            .lock()
            .map_err(|_| ToolError::journal("terminal gate journal lock is poisoned"))?
            .extend([outcome, checkpoint]);
        self.terminal_completions.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

#[cfg(unix)]
#[derive(Debug, Default)]
struct FailFirstTerminalJournal {
    storage: Arc<SharedJournalStorage>,
    claimed: bool,
    terminal_attempts: Arc<AtomicUsize>,
}

#[cfg(unix)]
impl FailFirstTerminalJournal {
    fn observer(&self) -> JournalObserver {
        JournalObserver {
            storage: Arc::clone(&self.storage),
        }
    }
}

#[cfg(unix)]
#[async_trait::async_trait]
impl JournalSink for FailFirstTerminalJournal {
    async fn append(&mut self, payload: EventPayload) -> ToolResult<()> {
        self.storage.claim_sole_sink(&mut self.claimed);
        if matches!(payload, EventPayload::Effect(EffectPhase::Outcome { .. }))
            && self.terminal_attempts.fetch_add(1, Ordering::SeqCst) == 0
        {
            // Transactional sink law: fail before recording any durable phase.
            return Err(ToolError::journal(
                "injected first terminal outcome append failure",
            ));
        }
        self.storage
            .payloads
            .lock()
            .map_err(|_| ToolError::journal("terminal recording journal lock is poisoned"))?
            .push(payload);
        Ok(())
    }

    fn supports_checkpoint_batches(&self) -> bool {
        true
    }
    fn supports_checkpoint_artifacts(&self) -> bool {
        true
    }

    async fn put_checkpoint_artifact(&mut self, bytes: &[u8]) -> ToolResult<ArtifactRef> {
        Ok(test_checkpoint_artifact(bytes))
    }

    async fn append_checkpointed(
        &mut self,
        outcome: EventPayload,
        checkpoint: EventPayload,
    ) -> ToolResult<()> {
        self.storage.claim_sole_sink(&mut self.claimed);
        if self.terminal_attempts.fetch_add(1, Ordering::SeqCst) == 0 {
            return Err(ToolError::journal(
                "injected first terminal outcome append failure",
            ));
        }
        self.storage
            .payloads
            .lock()
            .map_err(|_| ToolError::journal("terminal recording journal lock is poisoned"))?
            .extend([outcome, checkpoint]);
        Ok(())
    }
}

#[cfg(unix)]
#[derive(Debug, Default)]
struct RejectOutcomeJournal;

#[cfg(unix)]
#[async_trait::async_trait]
impl JournalSink for RejectOutcomeJournal {
    async fn append(&mut self, payload: EventPayload) -> ToolResult<()> {
        if matches!(payload, EventPayload::Effect(EffectPhase::Outcome { .. })) {
            return Err(ToolError::journal("outcome append unavailable"));
        }
        Ok(())
    }

    fn supports_checkpoint_batches(&self) -> bool {
        true
    }
    fn supports_checkpoint_artifacts(&self) -> bool {
        true
    }

    async fn put_checkpoint_artifact(&mut self, bytes: &[u8]) -> ToolResult<ArtifactRef> {
        Ok(test_checkpoint_artifact(bytes))
    }

    async fn append_checkpointed(
        &mut self,
        _outcome: EventPayload,
        _checkpoint: EventPayload,
    ) -> ToolResult<()> {
        Err(ToolError::journal("outcome append unavailable"))
    }
}

#[cfg(unix)]
#[derive(Debug)]
struct DispatchBarrierJournal {
    barrier: Arc<tokio::sync::Barrier>,
}

#[cfg(unix)]
#[async_trait::async_trait]
impl JournalSink for DispatchBarrierJournal {
    async fn append(&mut self, payload: EventPayload) -> ToolResult<()> {
        if matches!(
            payload,
            EventPayload::Effect(EffectPhase::Dispatched { .. })
        ) {
            // This synchronization point precedes the conceptual commit.
            self.barrier.wait().await;
        }
        Ok(())
    }

    fn supports_checkpoint_batches(&self) -> bool {
        true
    }
    fn supports_checkpoint_artifacts(&self) -> bool {
        true
    }

    async fn put_checkpoint_artifact(&mut self, bytes: &[u8]) -> ToolResult<ArtifactRef> {
        Ok(test_checkpoint_artifact(bytes))
    }

    async fn append_checkpointed(
        &mut self,
        _outcome: EventPayload,
        _checkpoint: EventPayload,
    ) -> ToolResult<()> {
        Ok(())
    }
}

#[cfg(unix)]
#[derive(Debug)]
struct DispatchGateJournal {
    reached: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
}

#[cfg(unix)]
#[async_trait::async_trait]
impl JournalSink for DispatchGateJournal {
    async fn append(&mut self, payload: EventPayload) -> ToolResult<()> {
        if matches!(
            payload,
            EventPayload::Effect(EffectPhase::Dispatched { .. })
        ) {
            // This synchronization point precedes the conceptual commit.
            self.reached.notify_one();
            self.release.notified().await;
        }
        Ok(())
    }

    fn supports_checkpoint_batches(&self) -> bool {
        true
    }
    fn supports_checkpoint_artifacts(&self) -> bool {
        true
    }

    async fn put_checkpoint_artifact(&mut self, bytes: &[u8]) -> ToolResult<ArtifactRef> {
        Ok(test_checkpoint_artifact(bytes))
    }

    async fn append_checkpointed(
        &mut self,
        _outcome: EventPayload,
        _checkpoint: EventPayload,
    ) -> ToolResult<()> {
        Ok(())
    }
}

#[cfg(unix)]
#[derive(Debug, Clone)]
struct GatedLedger {
    inner: ChangeLedger,
    reached: Arc<Barrier>,
    release: Arc<Barrier>,
}

#[cfg(unix)]
impl ChangeLedgerSink for GatedLedger {
    fn record_fs_write(
        &self,
        session: SessionId,
        turn: RunId,
        record: FsWriteRecord,
    ) -> ToolResult<()> {
        self.reached.wait();
        self.release.wait();
        self.inner.record_fs_write(session, turn, record)
    }
}

#[cfg(unix)]
#[derive(Debug, Clone, Copy)]
struct RejectLedger;

#[cfg(unix)]
impl ChangeLedgerSink for RejectLedger {
    fn record_fs_write(
        &self,
        _session: SessionId,
        _turn: RunId,
        _record: FsWriteRecord,
    ) -> ToolResult<()> {
        Err(ToolError::ledger("injected change ledger append failure"))
    }
}

#[cfg(unix)]
#[derive(Debug, Clone)]
struct GatedRejectLedger {
    reached: Arc<Barrier>,
    release: Arc<Barrier>,
}

#[cfg(unix)]
impl ChangeLedgerSink for GatedRejectLedger {
    fn record_fs_write(
        &self,
        _session: SessionId,
        _turn: RunId,
        _record: FsWriteRecord,
    ) -> ToolResult<()> {
        self.reached.wait();
        self.release.wait();
        Err(ToolError::ledger("injected gated ledger append failure"))
    }
}

#[derive(Debug, Default)]
struct RecordingCas {
    writes: Vec<Vec<u8>>,
}

#[async_trait::async_trait]
impl CasSink for RecordingCas {
    async fn put(&mut self, bytes: &[u8]) -> ToolResult<ArtifactRef> {
        self.writes.push(bytes.to_vec());
        Ok(ArtifactRef::new(format!(
            "blake3:{}",
            blake3::hash(bytes).to_hex()
        )))
    }

    async fn put_file(&mut self, path: &Path) -> ToolResult<ArtifactRef> {
        let bytes = std::fs::read(path)
            .map_err(|error| ToolError::cas(format!("read recording CAS source: {error}")))?;
        self.put(&bytes).await
    }
}

fn allow(class: EffectClass) -> PermissionPolicy {
    let mut policy = PermissionPolicy::default();
    policy.allow(class);
    policy
}

fn broker_at<J>(journal: J, workspace_root: &Path) -> EffectBroker
where
    J: JournalSink + 'static,
{
    broker_generation(journal, workspace_root, 1)
}

fn broker_generation<J>(journal: J, workspace_root: &Path, generation: u64) -> EffectBroker
where
    J: JournalSink + 'static,
{
    EffectBroker::new_at(
        Box::new(journal),
        workspace_root,
        SessionId::new("session"),
        generation,
        1_700_000_000_000,
    )
    .expect("create broker")
}

fn terminal_phases(phases: &[EffectPhase]) -> Vec<&EffectPhase> {
    phases
        .iter()
        .filter(|phase| matches!(phase, EffectPhase::Outcome { .. }))
        .collect()
}

fn restore_file_freshness(broker: &mut EffectBroker, workspace_root: &Path, path: &Path) {
    let canonical = fs::canonicalize(path).expect("canonical test file");
    let relative = canonical
        .strip_prefix(fs::canonicalize(workspace_root).expect("canonical test workspace"))
        .expect("file under test workspace")
        .to_string_lossy()
        .into_owned();
    let bytes = fs::read(&canonical).expect("read test freshness bytes");
    broker
        .restore_freshness([FileFreshness {
            path: relative,
            digest: format!("blake3:{}", blake3::hash(&bytes).to_hex()),
            shown_prefix_bytes: None,
        }])
        .expect("restore test freshness");
}

#[tokio::test]
async fn paged_read_grants_only_the_shown_edit_anchor() {
    let directory = tempfile::tempdir().expect("workspace");
    let path = directory.path().join("paged.txt");
    fs::write(&path, format!("alpha\n{}omega\n", "padding\n".repeat(100))).expect("seed page");
    let mut broker = broker_at(RecordingJournal::default(), directory.path());
    let mut cas = RecordingCas::default();
    let mut policy = allow(EffectClass::FsRead);
    policy.allow(EffectClass::FsWrite);
    let page = broker
        .fs_read(
            &FsRead::new("paged.txt"),
            &policy,
            &mut cas,
            ResultBounds {
                max_preview_bytes: 80,
            },
        )
        .await
        .expect("first page");
    assert!(page.preview.contains("alpha"));
    assert!(page.preview.contains("continue with fs_read"));
    assert!(!page.preview.contains("omega"));

    let recorded = broker
        .journal_snapshot()
        .into_iter()
        .find_map(|phase| match phase {
            EffectPhase::Outcome { freshness, .. } => freshness,
            _ => None,
        })
        .expect("durable partial freshness");
    assert!(recorded.shown_prefix_bytes.is_some());
    let mut broker = broker_at(RecordingJournal::default(), directory.path());
    broker
        .restore_freshness([recorded])
        .expect("resume read ledger");

    let ledger = ChangeLedger::new();
    let turn = TurnAttribution::new(SessionId::new("session"), RunId::new("page"));
    let outside = broker
        .fs_edit(
            &FsEdit::new("paged.txt", "omega", "changed"),
            &policy,
            &turn,
            &ledger,
        )
        .await
        .expect_err("hidden anchor is unread");
    assert!(matches!(
        outside,
        ToolError::PartialRead(ref gap)
            if gap.need == haider_tools::PartialReadNeed::AnchorBeyondShown
    ));
    let overwrite = broker
        .fs_write(
            &FsWrite::new("paged.txt", "replacement\n"),
            &policy,
            &turn,
            &ledger,
        )
        .await
        .expect_err("partial page cannot authorize a full overwrite");
    assert!(matches!(
        overwrite,
        ToolError::PartialRead(ref gap) if gap.need == haider_tools::PartialReadNeed::Overwrite
    ));
    broker
        .fs_edit(
            &FsEdit::new("paged.txt", "alpha", "edited"),
            &policy,
            &turn,
            &ledger,
        )
        .await
        .expect("shown anchor can be edited");
    assert!(
        fs::read_to_string(&path)
            .expect("result")
            .starts_with("edited\n")
    );
    let still_hidden = broker
        .fs_edit(
            &FsEdit::new("paged.txt", "omega", "changed"),
            &policy,
            &turn,
            &ledger,
        )
        .await
        .expect_err("editing the shown prefix must not credit the hidden tail");
    assert!(matches!(still_hidden, ToolError::PartialRead(_)));
    fs::write(&path, "external change\n").expect("external change after partial read");
    let stale_overwrite = broker
        .fs_write(
            &FsWrite::new("paged.txt", "replacement\n"),
            &policy,
            &turn,
            &ledger,
        )
        .await
        .expect_err("stale partial read must be checked before overwrite refusal");
    assert!(matches!(stale_overwrite, ToolError::StaleRead { .. }));
}

#[tokio::test]
async fn following_a_long_line_page_extends_the_read_ledger() {
    let directory = tempfile::tempdir().expect("workspace");
    let path = directory.path().join("continued.txt");
    fs::write(&path, format!("alpha\n{}\nomega\n", "p".repeat(90))).expect("seed");
    let mut broker = broker_at(RecordingJournal::default(), directory.path());
    let mut cas = RecordingCas::default();
    let mut policy = allow(EffectClass::FsRead);
    policy.allow(EffectClass::FsWrite);
    let bounds = ResultBounds {
        max_preview_bytes: 80,
    };
    let first = broker
        .fs_read(&FsRead::new("continued.txt"), &policy, &mut cas, bounds)
        .await
        .expect("first page");
    assert!(first.preview.contains("\"column\":69"));
    let second = broker
        .fs_read(
            &FsRead::new("continued.txt")
                .with_line_range(Some(2), None)
                .with_column(Some(69)),
            &policy,
            &mut cas,
            bounds,
        )
        .await
        .expect("second page");
    assert!(second.preview.contains("omega"));
    let ledger = ChangeLedger::new();
    let turn = TurnAttribution::new(SessionId::new("session"), RunId::new("continued"));
    broker
        .fs_edit(
            &FsEdit::new("continued.txt", "omega", "changed"),
            &policy,
            &turn,
            &ledger,
        )
        .await
        .expect("second-page anchor");
    assert!(
        fs::read_to_string(path)
            .expect("result")
            .contains("changed")
    );
}

#[tokio::test]
async fn read_then_external_change_remains_stale_until_a_fresh_read() {
    let directory = tempfile::tempdir().expect("workspace");
    let path = directory.path().join("stale.txt");
    fs::write(&path, "first\n").expect("seed");
    let mut broker = broker_at(RecordingJournal::default(), directory.path());
    let mut cas = RecordingCas::default();
    let mut policy = allow(EffectClass::FsRead);
    policy.allow(EffectClass::FsWrite);
    let ledger = ChangeLedger::new();
    let turn = TurnAttribution::new(SessionId::new("session"), RunId::new("stale"));
    broker
        .fs_read(
            &FsRead::new("stale.txt"),
            &policy,
            &mut cas,
            ResultBounds::file_read(),
        )
        .await
        .expect("initial read");
    fs::write(&path, "second\n").expect("external change");
    let stale = broker
        .fs_edit(
            &FsEdit::new("stale.txt", "second", "third"),
            &policy,
            &turn,
            &ledger,
        )
        .await
        .expect_err("stale digest");
    assert!(matches!(stale, ToolError::StaleRead { .. }));
    broker
        .fs_read(
            &FsRead::new("stale.txt"),
            &policy,
            &mut cas,
            ResultBounds::file_read(),
        )
        .await
        .expect("fresh read");
    broker
        .fs_edit(
            &FsEdit::new("stale.txt", "second", "third"),
            &policy,
            &turn,
            &ledger,
        )
        .await
        .expect("retry after fresh read");
    assert_eq!(fs::read_to_string(path).expect("result"), "third\n");
}

#[tokio::test]
async fn sensitive_read_never_grants_an_unshown_secret_anchor() {
    let directory = tempfile::tempdir().expect("workspace");
    let path = directory.path().join(".env");
    let secret = "OPENAI_API_KEY=sk-example-secret-value\n";
    fs::write(&path, secret).expect("seed secret");
    let mut broker = broker_at(RecordingJournal::default(), directory.path());
    let mut cas = RecordingCas::default();
    let mut policy = allow(EffectClass::FsRead);
    policy.allow(EffectClass::FsWrite);
    let read = broker
        .fs_read(
            &FsRead::new(".env"),
            &policy,
            &mut cas,
            ResultBounds::file_read(),
        )
        .await
        .expect("redacted read");
    assert!(!read.preview.contains("sk-example-secret-value"));
    let ledger = ChangeLedger::new();
    let turn = TurnAttribution::new(SessionId::new("session"), RunId::new("secret"));
    let error = broker
        .fs_edit(
            &FsEdit::new(".env", "sk-example-secret-value", "changed"),
            &policy,
            &turn,
            &ledger,
        )
        .await
        .expect_err("secret bytes were not shown");
    assert!(matches!(
        error,
        ToolError::AnchorInRedactedContent {
            whole_file: true,
            ..
        }
    ));
    assert_eq!(fs::read_to_string(path).expect("unchanged"), secret);
}

#[test]
fn flat_filesystem_aliases_reject_mixed_shapes_unknown_fields_and_invalid_types() {
    for args in [
        serde_json::json!({"file_path":"a", "old_string":"x", "new_string":"y", "edits":[]}),
        serde_json::json!({"file_path":"a", "old_string":"x", "new_string":"y", "path":"b"}),
        serde_json::json!({"file_path":"a", "old_string":"", "new_string":"y"}),
        serde_json::json!({"file_path":"", "old_string":"x", "new_string":"y"}),
        serde_json::json!({"file_path":"a", "old_string":"x", "new_string":"y", "replace_all":null}),
        serde_json::json!({"file_path":"a", "old_string":"x", "new_string":"y", "replace_all":"true"}),
    ] {
        assert!(
            matches!(
                FsEdit::from_edit_args(&args),
                Err(ToolError::InvalidArgument { .. })
            ),
            "{args}"
        );
    }
    for args in [
        serde_json::json!({"file_path":"a", "content":"x", "path":"b"}),
        serde_json::json!({"file_path":"a", "content":null}),
        serde_json::json!({"file_path":"", "content":"x"}),
    ] {
        assert!(
            matches!(
                FsWrite::from_write_args(&args),
                Err(ToolError::InvalidArgument { .. })
            ),
            "{args}"
        );
    }
}

#[tokio::test]
async fn flat_edit_and_write_round_trip_matches_transactional_tools_and_receipts() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let policy = allow(EffectClass::FsWrite);
    let attribution = TurnAttribution::new(SessionId::new("session"), RunId::new("alias-turn"));
    let mut previous = None;
    for aliases in [false, true] {
        let mut broker = broker_at(RecordingJournal::default(), directory.path());
        let ledger = ChangeLedger::new();
        let write = if aliases {
            FsWrite::from_write_args(
                &serde_json::json!({"file_path":"nested/test.txt", "content":"old old\n"}),
            )
            .expect("flat write")
        } else {
            FsWrite::new("nested/test.txt", "old old\n")
        };
        let created = broker
            .fs_write(&write, &policy, &attribution, &ledger)
            .await
            .expect("create");
        let edit = if aliases {
            FsEdit::from_edit_args(&serde_json::json!({"file_path":"nested/test.txt", "old_string":"old", "new_string":"new", "replace_all":true})).expect("flat edit")
        } else {
            FsEdit::new("nested/test.txt", "old", "new").replace_all(true)
        };
        let edited = broker
            .fs_edit(&edit, &policy, &attribution, &ledger)
            .await
            .expect("replace all");
        let delete = FsEdit::from_edit_args(&serde_json::json!({"file_path":"nested/test.txt", "old_string":"new new", "new_string":""})).expect("empty replacement");
        let deleted = broker
            .fs_edit(&delete, &policy, &attribution, &ledger)
            .await
            .expect("delete text");
        let empty = FsWrite::from_write_args(
            &serde_json::json!({"file_path":"nested/test.txt", "content":""}),
        )
        .expect("empty content");
        let emptied = broker
            .fs_write(&empty, &policy, &attribution, &ledger)
            .await
            .expect("overwrite fresh file");
        let bytes = fs::read(directory.path().join("nested/test.txt")).expect("final bytes");
        assert!(bytes.is_empty());
        let phases = broker.journal_snapshot();
        assert_eq!(phases.len(), 16);
        assert_eq!(terminal_phases(&phases).len(), 4);
        let changes = ledger
            .changes_for(&attribution.session, &attribution.turn)
            .expect("ledger");
        assert_eq!(changes.writes.len(), 4);
        for (result, kind, bytes) in [
            (
                &created,
                haider_protocol::tool::ToolFileEffectKind::Create,
                8,
            ),
            (&edited, haider_protocol::tool::ToolFileEffectKind::Edit, 8),
            (&deleted, haider_protocol::tool::ToolFileEffectKind::Edit, 1),
            (
                &emptied,
                haider_protocol::tool::ToolFileEffectKind::Write,
                0,
            ),
        ] {
            assert_eq!(
                result.effects.len(),
                1,
                "flat aliases retain exact file effects"
            );
            let effect = &result.effects[0];
            assert_eq!(effect.kind, kind);
            assert_eq!(effect.name, "test.txt");
            assert_eq!(Path::new(&effect.path), Path::new("nested/test.txt"));
            assert_eq!(
                Path::new(&effect.absolute_path),
                fs::canonicalize(directory.path())
                    .expect("canonical workspace")
                    .join("nested/test.txt")
            );
            assert_eq!(effect.bytes, bytes);
            assert!(!result.truncated);
            assert!(result.truncation.is_none());
        }
        let result = (created, edited, deleted, emptied, changes);
        if let Some(previous) = previous {
            assert_eq!(
                result, previous,
                "aliases must preserve result and ledger evidence"
            );
        }
        previous = Some(result);
        broker.close().await.expect("drain finalizers");
        fs::remove_file(directory.path().join("nested/test.txt")).expect("reset fixture");
    }
}

#[tokio::test]
async fn flat_aliases_preserve_unread_stale_anchor_and_workspace_refusals() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let workspace = directory.path().join("workspace");
    fs::create_dir(&workspace).expect("isolated workspace");
    let outside = directory.path().join("escaped.txt");
    // Editing requires an existing target before the canonical boundary check.
    // A missing sibling instead exercises the unchanged NotFound refusal.
    fs::write(&outside, "outside sentinel").expect("outside fixture");
    let path = workspace.join("guarded.txt");
    fs::write(&path, "same same\n").expect("seed");
    let mut broker = broker_at(RecordingJournal::default(), &workspace);
    let policy = allow(EffectClass::FsWrite);
    let attribution = TurnAttribution::new(SessionId::new("session"), RunId::new("alias-safety"));
    let ledger = ChangeLedger::new();
    let edit = FsEdit::from_edit_args(
        &serde_json::json!({"file_path":"guarded.txt", "old_string":"same", "new_string":"x"}),
    )
    .expect("flat edit");
    let write =
        FsWrite::from_write_args(&serde_json::json!({"file_path":"guarded.txt", "content":"new"}))
            .expect("flat write");
    assert!(matches!(
        broker.fs_edit(&edit, &policy, &attribution, &ledger).await,
        Err(ToolError::UnreadFile { .. })
    ));
    assert!(matches!(
        broker
            .fs_write(&write, &policy, &attribution, &ledger)
            .await,
        Err(ToolError::UnreadFile { .. })
    ));
    broker
        .fs_read(
            &FsRead::new("guarded.txt"),
            &allow(EffectClass::FsRead),
            &mut RecordingCas::default(),
            ResultBounds::default(),
        )
        .await
        .expect("fresh read");
    assert!(
        matches!(broker.fs_edit(&edit, &policy, &attribution, &ledger).await, Err(ToolError::EditAnchor(mismatch)) if mismatch.matches == 2)
    );
    let missing = FsEdit::from_edit_args(&serde_json::json!({"file_path":"guarded.txt", "old_string":"absent", "new_string":"x", "replace_all":true})).expect("missing replace all");
    assert!(
        matches!(broker.fs_edit(&missing, &policy, &attribution, &ledger).await, Err(ToolError::EditAnchor(mismatch)) if mismatch.matches == 0)
    );
    fs::write(&path, "external\n").expect("external writer");
    assert!(matches!(
        broker.fs_edit(&edit, &policy, &attribution, &ledger).await,
        Err(ToolError::StaleRead { .. })
    ));
    assert!(matches!(
        broker
            .fs_write(&write, &policy, &attribution, &ledger)
            .await,
        Err(ToolError::StaleRead { .. })
    ));
    let escaped_write =
        FsWrite::from_write_args(&serde_json::json!({"file_path":"../escaped.txt", "content":"x"}))
            .expect("decode path");
    let escaped_edit = FsEdit::from_edit_args(
        &serde_json::json!({"file_path":"../escaped.txt", "old_string":"x", "new_string":"y"}),
    )
    .expect("decode path");
    assert!(matches!(
        broker
            .fs_write(&escaped_write, &policy, &attribution, &ledger)
            .await,
        Err(ToolError::WorkspaceBoundary { .. })
    ));
    assert!(matches!(
        broker
            .fs_edit(&escaped_edit, &policy, &attribution, &ledger)
            .await,
        Err(ToolError::WorkspaceBoundary { .. })
    ));
    assert_eq!(fs::read_to_string(&path).expect("unchanged"), "external\n");
    assert_eq!(
        fs::read_to_string(&outside).expect("outside unchanged"),
        "outside sentinel"
    );
    assert!(
        ledger
            .changes_for(&attribution.session, &attribution.turn)
            .is_none()
    );
}

#[tokio::test]
async fn anchor_miss_reports_nearest_whitespace_candidate_without_applying_it() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let path = directory.path().join("candidate.rs");
    let contents = "// unrelated\nlet answer =  42;\n// tail\n";
    fs::write(&path, contents).expect("seed");
    let mut broker = broker_at(RecordingJournal::default(), directory.path());
    restore_file_freshness(&mut broker, directory.path(), &path);
    let ledger = ChangeLedger::new();
    let attribution = TurnAttribution::new(SessionId::new("session"), RunId::new("near-match"));
    let error = broker
        .fs_edit(
            &FsEdit::new("candidate.rs", "let answer = 42;", "changed"),
            &allow(EffectClass::FsWrite),
            &attribution,
            &ledger,
        )
        .await
        .expect_err("exact anchor missing");
    assert!(
        error.applied_effects().is_empty(),
        "anchor refusal has no applied file effect"
    );
    assert!(
        matches!(error.source_error(), ToolError::EditAnchor(conflict) if conflict.matches == 0 && conflict.nearest_candidate.is_some())
    );
    let message = error.to_string();
    assert!(
        message.contains("no exact byte-for-byte match"),
        "{message}"
    );
    assert!(message.contains("nearest candidate at line 2"), "{message}");
    assert!(message.contains("whitespace differs"), "{message}");
    assert!(message.contains("let answer =  42;"), "{message}");
    assert_eq!(fs::read_to_string(path).expect("unchanged"), contents);
    assert!(
        ledger
            .changes_for(&attribution.session, &attribution.turn)
            .is_none()
    );
    assert!(matches!(
        broker.journal_snapshot().last(),
        Some(EffectPhase::Outcome {
            outcome: EffectOutcome::Failed { .. },
            ..
        })
    ));
}

#[tokio::test]
async fn anchor_miss_diagnostics_are_bounded_and_preserve_read_redaction() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let policy = allow(EffectClass::FsWrite);
    let attribution = TurnAttribution::new(SessionId::new("session"), RunId::new("safe-candidate"));
    for (name, contents, expected, hidden) in [
        ("long.txt", "é".repeat(2_000), "preview truncated", None),
        (
            "config.txt",
            "token = sk-abcdefghijklmnopqrstuv\n".into(),
            "not in visible text clear of redacted content",
            Some("sk-abcdefghijklmnopqrstuv"),
        ),
        (
            "multiline.txt",
            "password=\"abc\\\nSYNTHETICTAIL987\" after\n".into(),
            "not in visible text clear of redacted content",
            Some("SYNTHETICTAIL987"),
        ),
        (
            ".env",
            "CUSTOM_SECRET=private-value\n".into(),
            // A wholly redacted file has no visible anchor text at all.
            "every byte of [REDACTED:sensitive_path] is redacted",
            Some("private-value"),
        ),
        (
            "empty.txt",
            String::new(),
            "no nearest candidate exists",
            None,
        ),
        (
            "key.txt",
            "-----BEGIN\x20PRIVATE KEY-----\nprivate-material\n-----END PRIVATE KEY-----\n".into(),
            "not in visible text clear of redacted content",
            Some("private-material"),
        ),
    ] {
        let path = directory.path().join(name);
        fs::write(&path, &contents).expect("seed candidate");
        let mut broker = broker_at(RecordingJournal::default(), directory.path());
        restore_file_freshness(&mut broker, directory.path(), &path);
        let error = broker
            .fs_edit(
                &FsEdit::new(name, "missing anchor", "changed"),
                &policy,
                &attribution,
                &ChangeLedger::new(),
            )
            .await
            .expect_err("missing anchor");
        let message = error.to_string();
        assert!(message.contains(expected), "{message}");
        assert!(
            message.len() < 3_000,
            "diagnostic preview must stay bounded"
        );
        if let Some(hidden) = hidden {
            assert!(
                !message.contains(hidden),
                "diagnostic must preserve read redaction"
            );
        }
        assert_eq!(fs::read_to_string(path).expect("unchanged"), contents);
    }
}

#[cfg(unix)]
#[tokio::test]
async fn fs_write_creates_and_overwrites_with_ledgered_four_phase_effects() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let path = directory.path().join("written.txt");
    let attribution = TurnAttribution::new(SessionId::new("session"), RunId::new("turn"));
    let ledger = ChangeLedger::new();
    let mut broker = broker_at(RecordingJournal::default(), directory.path());
    let policy = allow(EffectClass::FsWrite);

    broker
        .fs_write(
            &FsWrite::new("written.txt", "first\n"),
            &policy,
            &attribution,
            &ledger,
        )
        .await
        .expect("create file");
    broker
        .fs_write(
            &FsWrite::new(&path, "second\n"),
            &policy,
            &attribution,
            &ledger,
        )
        .await
        .expect("overwrite file");

    assert_eq!(
        fs::read_to_string(&path).expect("read written file"),
        "second\n"
    );
    assert_eq!(
        ledger
            .changes_for(&attribution.session, &attribution.turn)
            .expect("write ledger")
            .writes
            .len(),
        2
    );
    let phases = broker.journal_snapshot();
    assert_eq!(phases.len(), 8);
    for effect in phases.chunks_exact(4) {
        assert!(matches!(effect[0], EffectPhase::Intent(_)));
        assert!(matches!(effect[1], EffectPhase::Authorized { .. }));
        assert!(matches!(effect[2], EffectPhase::Dispatched { .. }));
        assert!(matches!(
            effect[3],
            EffectPhase::Outcome {
                outcome: EffectOutcome::Ok,
                ..
            }
        ));
    }
}

#[cfg(unix)]
#[tokio::test]
async fn preimage_mismatch_returns_typed_conflict_and_failed_outcome() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let path = directory.path().join("conflict.txt");
    fs::write(&path, "current").expect("seed file");
    let mut broker = broker_at(RecordingJournal::default(), directory.path());
    let attribution = TurnAttribution::new(SessionId::new("session"), RunId::new("turn"));
    let ledger = ChangeLedger::new();
    restore_file_freshness(&mut broker, directory.path(), &path);

    let error = broker
        .fs_edit(
            &FsEdit::new(&path, "stale", "replacement"),
            &allow(EffectClass::FsWrite),
            &attribution,
            &ledger,
        )
        .await
        .expect_err("preimage mismatch");

    let ToolError::EditAnchor(conflict) = error else {
        panic!("expected typed edit anchor mismatch");
    };
    assert_eq!(conflict.path, path, "conflict names the caller's spelling");
    assert_eq!(conflict.matches, 0);
    assert_eq!(fs::read_to_string(&path).expect("read file"), "current");
    assert!(!ledger.has_fs_writes(&attribution.session, &attribution.turn));
    assert!(matches!(
        broker.journal_snapshot().last(),
        Some(EffectPhase::Outcome {
            outcome: EffectOutcome::Failed { .. },
            ..
        })
    ));
}

#[cfg(unix)]
#[tokio::test]
async fn ambiguous_preimage_returns_typed_conflict_without_writing() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let path = directory.path().join("ambiguous.txt");
    fs::write(&path, "same\nsame\n").expect("seed file");
    let mut broker = broker_at(RecordingJournal::default(), directory.path());
    let attribution = TurnAttribution::new(SessionId::new("session"), RunId::new("turn"));
    let ledger = ChangeLedger::new();
    restore_file_freshness(&mut broker, directory.path(), &path);

    let error = broker
        .fs_edit(
            &FsEdit::new(&path, "same", "changed"),
            &allow(EffectClass::FsWrite),
            &attribution,
            &ledger,
        )
        .await
        .expect_err("ambiguous preimage");

    let ToolError::EditAnchor(conflict) = error else {
        panic!("expected typed edit anchor mismatch");
    };
    assert_eq!(conflict.matches, 2);
    assert_eq!(
        fs::read_to_string(&path).expect("unchanged file"),
        "same\nsame\n"
    );
    assert!(!ledger.has_fs_writes(&attribution.session, &attribution.turn));
}

#[cfg(unix)]
#[tokio::test]
async fn genuinely_unique_preimage_still_applies() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let path = directory.path().join("unique.txt");
    fs::write(&path, "zaaz").expect("seed file");
    let mut broker = broker_at(RecordingJournal::default(), directory.path());
    let attribution = TurnAttribution::new(SessionId::new("session"), RunId::new("turn"));
    let ledger = ChangeLedger::new();
    restore_file_freshness(&mut broker, directory.path(), &path);

    broker
        .fs_edit(
            &FsEdit::new(&path, "aa", "changed"),
            &allow(EffectClass::FsWrite),
            &attribution,
            &ledger,
        )
        .await
        .expect("unique preimage applies");

    assert_eq!(
        fs::read_to_string(&path).expect("patched file"),
        "zchangedz"
    );
    assert!(ledger.has_fs_writes(&attribution.session, &attribution.turn));
    assert!(matches!(
        broker.journal_snapshot().last(),
        Some(EffectPhase::Outcome {
            outcome: EffectOutcome::Ok,
            ..
        })
    ));
}

#[cfg(unix)]
#[tokio::test]
async fn ledger_attributes_successful_writes_to_the_exact_turn() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let first_path = directory.path().join("first.txt");
    let second_path = directory.path().join("second.txt");
    fs::write(&first_path, "a").expect("seed first");
    fs::write(&second_path, "x").expect("seed second");
    let session = SessionId::new("session-ledger");
    let first_turn = TurnAttribution::new(session.clone(), RunId::new("turn-1"));
    let second_turn = TurnAttribution::new(session.clone(), RunId::new("turn-2"));
    let policy = allow(EffectClass::FsWrite);
    let mut broker = broker_at(RecordingJournal::default(), directory.path());
    let ledger = ChangeLedger::new();
    restore_file_freshness(&mut broker, directory.path(), &first_path);
    restore_file_freshness(&mut broker, directory.path(), &second_path);

    broker
        .fs_edit(
            &FsEdit::new(&first_path, "a", "b"),
            &policy,
            &first_turn,
            &ledger,
        )
        .await
        .expect("first patch");
    broker
        .fs_edit(
            &FsEdit::new(&second_path, "x", "y"),
            &policy,
            &second_turn,
            &ledger,
        )
        .await
        .expect("second patch");

    let first = ledger
        .changes_for(&session, &first_turn.turn)
        .expect("first turn changes");
    let canonical_first = fs::canonicalize(&first_path).expect("canonical first");
    let canonical_second = fs::canonicalize(&second_path).expect("canonical second");
    assert_eq!(first.paths, vec![canonical_first.clone()]);
    assert_eq!(first.writes.len(), 1);
    assert!(ledger.path_touched(&session, &first_turn.turn, &canonical_first));
    assert!(!ledger.path_touched(&session, &first_turn.turn, &canonical_second));
    assert_eq!(
        first.writes[0].bytes_hash,
        format!("blake3:{}", blake3::hash(b"b").to_hex())
    );
    assert_eq!(
        ledger
            .changes_for(&session, &second_turn.turn)
            .expect("second turn changes")
            .paths,
        vec![canonical_second]
    );
}

#[cfg(unix)]
#[tokio::test]
async fn concurrent_patches_cannot_both_apply_the_same_stale_preimage() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let path = directory.path().join("concurrent.txt");
    let original = format!("before\n{}", "padding\n".repeat(256 * 1024));
    fs::write(&path, &original).expect("seed file");
    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    let mut first_broker = broker_generation(
        DispatchBarrierJournal {
            barrier: barrier.clone(),
        },
        directory.path(),
        1,
    );
    let mut second_broker =
        broker_generation(DispatchBarrierJournal { barrier }, directory.path(), 2);
    let policy = allow(EffectClass::FsWrite);
    let first_attribution = TurnAttribution::new(SessionId::new("session"), RunId::new("turn-1"));
    let second_attribution = TurnAttribution::new(SessionId::new("session"), RunId::new("turn-2"));
    let first_ledger = ChangeLedger::new();
    let second_ledger = ChangeLedger::new();
    let first_edit = FsEdit::new(&path, "before", "first");
    let second_edit = FsEdit::new(&path, "before", "second");
    restore_file_freshness(&mut first_broker, directory.path(), &path);
    restore_file_freshness(&mut second_broker, directory.path(), &path);

    let (first, second) = tokio::join!(
        first_broker.fs_edit(&first_edit, &policy, &first_attribution, &first_ledger,),
        second_broker.fs_edit(&second_edit, &policy, &second_attribution, &second_ledger,)
    );

    assert_eq!(usize::from(first.is_ok()) + usize::from(second.is_ok()), 1);
    let failed = if let Err(error) = first {
        error
    } else {
        second.expect_err("exactly one edit must conflict")
    };
    assert!(matches!(failed, ToolError::StaleRead { .. }));
    assert_eq!(
        usize::from(
            first_ledger.has_fs_writes(&first_attribution.session, &first_attribution.turn)
        ) + usize::from(
            second_ledger.has_fs_writes(&second_attribution.session, &second_attribution.turn)
        ),
        1
    );
}

#[cfg(unix)]
#[tokio::test]
async fn applied_write_is_ledgered_before_a_failed_outcome_append() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let path = directory.path().join("outcome-failure.txt");
    fs::write(&path, "before").expect("seed file");
    let attribution = TurnAttribution::new(SessionId::new("session"), RunId::new("turn"));
    let mut broker = broker_at(RejectOutcomeJournal, directory.path());
    let ledger = ChangeLedger::new();
    restore_file_freshness(&mut broker, directory.path(), &path);

    let error = broker
        .fs_edit(
            &FsEdit::new(&path, "before", "after"),
            &allow(EffectClass::FsWrite),
            &attribution,
            &ledger,
        )
        .await
        .expect_err("outcome append fails after apply");

    assert!(matches!(error.source_error(), ToolError::Journal { .. }));
    assert_eq!(error.applied_effects().len(), 1);
    assert_eq!(
        error.applied_effects()[0].kind,
        haider_protocol::tool::ToolFileEffectKind::Edit
    );
    assert_eq!(error.applied_effects()[0].bytes, 5);
    assert_eq!(
        Path::new(&error.applied_effects()[0].absolute_path),
        fs::canonicalize(&path).expect("canonical applied path")
    );
    let written = fs::read(&path).expect("read applied bytes");
    assert_eq!(written, b"after");
    let changes = ledger
        .changes_for(&attribution.session, &attribution.turn)
        .expect("applied write remains ledgered");
    assert_eq!(changes.writes.len(), 1);
    assert_eq!(
        changes.writes[0].bytes_hash,
        format!("blake3:{}", blake3::hash(&written).to_hex())
    );
    assert_eq!(broker.journal_snapshot().len(), 3);
    assert!(matches!(
        broker.journal_snapshot().last(),
        Some(EffectPhase::Dispatched { .. })
    ));
}

#[test]
fn cancelling_before_the_blocking_worker_starts_is_clean() {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .max_blocking_threads(1)
        .enable_all()
        .build()
        .expect("build constrained runtime");
    runtime.block_on(async {
        let directory = tempfile::tempdir().expect("temporary directory");
        let path = directory.path().join("cancel-before-worker.txt");
        fs::write(&path, "before").expect("seed file");
        let (occupied_sender, occupied_receiver) = tokio::sync::oneshot::channel();
        let (release_sender, release_receiver) = std::sync::mpsc::channel();
        let blocking_occupant = tokio::task::spawn_blocking(move || {
            let _ = occupied_sender.send(());
            release_receiver.recv().expect("release blocking pool");
        });
        occupied_receiver.await.expect("blocking pool is occupied");

        let journal = SharedRecordingJournal::default();
        let observed_journal = journal.observer();
        let ledger = ChangeLedger::new();
        let observed_ledger = ledger.clone();
        let attribution = TurnAttribution::new(SessionId::new("session"), RunId::new("turn"));
        let observed_attribution = attribution.clone();
        let mut broker = broker_at(journal, directory.path());
        restore_file_freshness(&mut broker, directory.path(), &path);
        let policy = allow(EffectClass::FsWrite);
        let edit = FsEdit::new(&path, "before", "after");
        let mut apply = Box::pin(broker.fs_edit(&edit, &policy, &attribution, &ledger));

        tokio::select! {
            biased;
            result = &mut apply => panic!("queued worker unexpectedly completed: {result:?}"),
            () = tokio::task::yield_now() => {}
        }
        drop(apply);
        let effect = match broker.journal_snapshot().first() {
            Some(EffectPhase::Intent(intent)) => intent.effect.clone(),
            phase => panic!("expected first intent phase, got {phase:?}"),
        };
        release_sender.send(()).expect("release blocking pool");
        blocking_occupant.await.expect("blocking occupant exits");
        let report = broker
            .close()
            .await
            .expect("cancelled queued worker closes cleanly");

        assert_eq!(fs::read_to_string(&path).expect("read file"), "before");
        assert!(
            !observed_ledger
                .has_fs_writes(&observed_attribution.session, &observed_attribution.turn)
        );
        assert_eq!(report.reconciled_effects, vec![effect]);
        let phases = observed_journal.effect_phases();
        let outcomes = terminal_phases(&phases);
        assert_eq!(outcomes.len(), 1);
        assert!(matches!(
            outcomes.as_slice(),
            [EffectPhase::Outcome {
                outcome: EffectOutcome::Unknown,
                ..
            }]
        ));
    });
}

#[cfg(unix)]
#[tokio::test]
async fn cancelling_apply_cannot_leave_a_write_without_ledger_evidence() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let path = directory.path().join("cancelled.txt");
    fs::write(&path, "before").expect("seed file");
    let reached = Arc::new(Barrier::new(2));
    let release = Arc::new(Barrier::new(2));
    let observed_ledger = ChangeLedger::new();
    let ledger = GatedLedger {
        inner: observed_ledger.clone(),
        reached: Arc::clone(&reached),
        release: Arc::clone(&release),
    };
    let attribution = TurnAttribution::new(SessionId::new("session"), RunId::new("turn"));
    let observed_attribution = attribution.clone();
    let mut broker = broker_at(RecordingJournal::default(), directory.path());
    restore_file_freshness(&mut broker, directory.path(), &path);
    let policy = allow(EffectClass::FsWrite);
    let edit = FsEdit::new(&path, "before", "after");
    let mut apply = Box::pin(broker.fs_edit(&edit, &policy, &attribution, &ledger));
    let worker_reached = tokio::task::spawn_blocking(move || reached.wait());

    tokio::select! {
        result = &mut apply => panic!("apply completed before ledger gate: {result:?}"),
        result = worker_reached => {
            result.expect("wait for post-rename ledger gate");
        }
    }
    assert_eq!(
        fs::read_to_string(directory.path().join("cancelled.txt")).expect("read renamed target"),
        "after"
    );
    assert!(
        !observed_ledger.has_fs_writes(&observed_attribution.session, &observed_attribution.turn)
    );

    drop(apply);
    tokio::task::spawn_blocking(move || release.wait())
        .await
        .expect("release ledger append");
    broker.close().await.expect("successful finalizer drains");
    assert!(
        observed_ledger.has_fs_writes(&observed_attribution.session, &observed_attribution.turn)
    );
}

#[cfg(unix)]
#[tokio::test]
async fn cancelling_apply_during_ledger_failure_still_journals_failed_outcome() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let path = directory.path().join("cancelled-ledger-failure.txt");
    fs::write(&path, "before").expect("seed file");
    let reached = Arc::new(Barrier::new(2));
    let release = Arc::new(Barrier::new(2));
    let ledger = GatedRejectLedger {
        reached: Arc::clone(&reached),
        release: Arc::clone(&release),
    };
    let attribution = TurnAttribution::new(SessionId::new("session"), RunId::new("turn"));
    let journal = SharedRecordingJournal::default();
    let observed_journal = journal.observer();
    let mut broker = broker_at(journal, directory.path());
    restore_file_freshness(&mut broker, directory.path(), &path);
    let policy = allow(EffectClass::FsWrite);
    let edit = FsEdit::new(&path, "before", "after");
    let mut apply = Box::pin(broker.fs_edit(&edit, &policy, &attribution, &ledger));
    let worker_reached = tokio::task::spawn_blocking(move || reached.wait());

    tokio::select! {
        result = &mut apply => panic!("apply completed before ledger failure gate: {result:?}"),
        result = worker_reached => {
            result.expect("wait for post-rename ledger failure gate");
        }
    }
    assert_eq!(
        fs::read_to_string(directory.path().join("cancelled-ledger-failure.txt"))
            .expect("read renamed target"),
        "after"
    );

    drop(apply);
    tokio::task::spawn_blocking(move || release.wait())
        .await
        .expect("release failing ledger append");
    let close_error = broker
        .close()
        .await
        .expect_err("cancelled caller's ledger failure surfaces at close");
    assert!(
        close_error
            .to_string()
            .contains("injected gated ledger append failure")
    );

    let phases = observed_journal.effect_phases();
    let outcomes = terminal_phases(&phases);
    assert_eq!(outcomes.len(), 1);
    assert!(matches!(
        outcomes.as_slice(),
        [EffectPhase::Outcome {
            outcome: EffectOutcome::Failed { error },
            ..
        }] if error.contains("change ledger failed")
            && error.contains("injected gated ledger append failure")
    ));
}

#[cfg(unix)]
#[tokio::test]
async fn caller_cancellation_cannot_sever_a_dispatched_terminal_append() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let path = directory.path().join("cancel-terminal-claim.txt");
    fs::write(&path, "before").expect("seed file");
    let ledger_reached = Arc::new(Barrier::new(2));
    let ledger_release = Arc::new(Barrier::new(2));
    let ledger = GatedLedger {
        inner: ChangeLedger::new(),
        reached: Arc::clone(&ledger_reached),
        release: Arc::clone(&ledger_release),
    };
    let journal = TerminalGateJournal::default();
    let observed_journal = journal.observer();
    let terminal_reached = Arc::clone(&journal.reached);
    let terminal_release = Arc::clone(&journal.release);
    let terminal_attempts = Arc::clone(&journal.terminal_attempts);
    let terminal_completions = Arc::clone(&journal.terminal_completions);
    let attribution = TurnAttribution::new(SessionId::new("session"), RunId::new("turn"));
    let mut broker = broker_at(journal, directory.path());
    restore_file_freshness(&mut broker, directory.path(), &path);
    let policy = allow(EffectClass::FsWrite);
    let edit = FsEdit::new(&path, "before", "after");
    let mut apply = Box::pin(broker.fs_edit(&edit, &policy, &attribution, &ledger));
    let worker_reached = tokio::task::spawn_blocking(move || ledger_reached.wait());

    tokio::select! {
        result = &mut apply => panic!("apply completed before ledger gate: {result:?}"),
        result = worker_reached => {
            result.expect("wait for post-rename ledger gate");
        }
    }
    drop(apply);
    let intent = match broker.journal_snapshot().first() {
        Some(EffectPhase::Intent(intent)) => intent.clone(),
        phase => panic!("expected first intent phase, got {phase:?}"),
    };

    let mut abandoned = Box::pin(broker.journal_unknown(&intent));
    tokio::select! {
        result = &mut abandoned => panic!("terminal claim completed before cancellation: {result:?}"),
        () = terminal_reached.notified() => {}
    }
    assert_eq!(terminal_attempts.load(Ordering::SeqCst), 1);
    assert_eq!(terminal_completions.load(Ordering::SeqCst), 0);
    drop(abandoned);

    tokio::task::spawn_blocking(move || ledger_release.wait())
        .await
        .expect("release successful ledger append");
    terminal_release.notify_one();
    let report = broker
        .close()
        .await
        .expect("owned append and finalizer drain");

    assert_eq!(fs::read_to_string(&path).expect("read file"), "after");
    assert!(report.reconciled_effects.is_empty());
    assert_eq!(terminal_attempts.load(Ordering::SeqCst), 1);
    assert_eq!(terminal_completions.load(Ordering::SeqCst), 1);
    let phases = observed_journal.effect_phases();
    let outcomes = terminal_phases(&phases);
    assert_eq!(outcomes.len(), 1);
    assert!(matches!(
        outcomes.as_slice(),
        [EffectPhase::Outcome {
            outcome: EffectOutcome::Unknown,
            ..
        }]
    ));
}

#[tokio::test]
async fn cancelled_terminal_caller_leaves_owned_append_for_close_to_drain() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let path = directory.path().join("swept-read.txt");
    fs::write(&path, "contents").expect("seed file");
    let journal = TerminalGateJournal::default();
    let observed_journal = journal.observer();
    let terminal_reached = Arc::clone(&journal.reached);
    let terminal_release = Arc::clone(&journal.release);
    let terminal_attempts = Arc::clone(&journal.terminal_attempts);
    let terminal_completions = Arc::clone(&journal.terminal_completions);
    let mut broker = broker_at(journal, directory.path());
    let intent = broker
        .normalize(&FsRead::new(&path))
        .await
        .expect("normalize read");
    let policy = allow(EffectClass::FsRead);
    broker
        .authorize(&intent, &policy)
        .await
        .expect("authorize read");
    broker
        .journal_dispatched(&intent)
        .await
        .expect("dispatch read");

    let mut abandoned = Box::pin(broker.journal_unknown(&intent));
    tokio::select! {
        result = &mut abandoned => panic!("terminal claim completed before cancellation: {result:?}"),
        () = terminal_reached.notified() => {}
    }
    assert_eq!(terminal_attempts.load(Ordering::SeqCst), 1);
    assert_eq!(terminal_completions.load(Ordering::SeqCst), 0);
    drop(abandoned);
    terminal_release.notify_one();

    let report = broker.close().await.expect("close drains owned append");

    assert!(report.reconciled_effects.is_empty());
    assert_eq!(terminal_attempts.load(Ordering::SeqCst), 1);
    assert_eq!(terminal_completions.load(Ordering::SeqCst), 1);
    let phases = observed_journal.effect_phases();
    let outcomes = terminal_phases(&phases);
    assert_eq!(outcomes.len(), 1);
    assert!(matches!(
        outcomes.as_slice(),
        [EffectPhase::Outcome {
            outcome: EffectOutcome::Unknown,
            ..
        }]
    ));
}

#[cfg(unix)]
#[tokio::test]
async fn finalizer_and_unknown_race_forces_the_loser_before_the_winner_append() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let path = directory.path().join("terminal-claim-race.txt");
    fs::write(&path, "before").expect("seed file");
    let ledger_reached = Arc::new(Barrier::new(2));
    let ledger_release = Arc::new(Barrier::new(2));
    let journal = TerminalGateJournal::default();
    let observed_journal = journal.observer();
    let terminal_reached = Arc::clone(&journal.reached);
    let terminal_release = Arc::clone(&journal.release);
    let terminal_attempts = Arc::clone(&journal.terminal_attempts);
    let terminal_completions = Arc::clone(&journal.terminal_completions);
    let ledger = GatedLedger {
        inner: ChangeLedger::new(),
        reached: Arc::clone(&ledger_reached),
        release: Arc::clone(&ledger_release),
    };
    let attribution = TurnAttribution::new(SessionId::new("session"), RunId::new("turn"));
    let mut broker = broker_at(journal, directory.path());
    restore_file_freshness(&mut broker, directory.path(), &path);
    let policy = allow(EffectClass::FsWrite);
    let edit = FsEdit::new(&path, "before", "after");
    let mut apply = Box::pin(broker.fs_edit(&edit, &policy, &attribution, &ledger));
    let worker_reached = tokio::task::spawn_blocking(move || ledger_reached.wait());

    tokio::select! {
        result = &mut apply => panic!("apply completed before ledger gate: {result:?}"),
        result = worker_reached => {
            result.expect("wait for post-rename ledger gate");
        }
    }
    drop(apply);
    let phases = broker.journal_snapshot();
    let intent = match phases.first() {
        Some(EffectPhase::Intent(intent)) => intent.clone(),
        phase => panic!("expected first intent phase, got {phase:?}"),
    };

    tokio::task::spawn_blocking(move || ledger_release.wait())
        .await
        .expect("release successful ledger append");
    terminal_reached.notified().await;
    tokio::time::timeout(
        haider_platform::TEST_WAIT_TIMEOUT,
        broker.journal_unknown(&intent),
    )
    .await
    .expect("claim loser returns before the winner append is released")
    .expect("claim loser is a no-op");
    assert_eq!(terminal_attempts.load(Ordering::SeqCst), 1);
    assert_eq!(terminal_completions.load(Ordering::SeqCst), 0);
    assert_eq!(terminal_phases(&observed_journal.effect_phases()).len(), 0);

    terminal_release.notify_one();
    broker
        .close()
        .await
        .expect("racing finalizer closes cleanly");

    let phases = observed_journal.effect_phases();
    assert_eq!(terminal_phases(&phases).len(), 1);
    assert_eq!(terminal_attempts.load(Ordering::SeqCst), 1);
    assert_eq!(terminal_completions.load(Ordering::SeqCst), 1);
}

#[cfg(unix)]
#[tokio::test]
async fn close_waits_for_a_cancelled_callers_failing_finalizer() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let path = directory.path().join("close-drain.txt");
    fs::write(&path, "before").expect("seed file");
    let reached = Arc::new(Barrier::new(2));
    let release = Arc::new(Barrier::new(2));
    let ledger = GatedRejectLedger {
        reached: Arc::clone(&reached),
        release: Arc::clone(&release),
    };
    let journal = SharedRecordingJournal::default();
    let observed_journal = journal.observer();
    let attribution = TurnAttribution::new(SessionId::new("session"), RunId::new("turn"));
    let mut broker = broker_at(journal, directory.path());
    restore_file_freshness(&mut broker, directory.path(), &path);
    let policy = allow(EffectClass::FsWrite);
    let edit = FsEdit::new(&path, "before", "after");
    let mut apply = Box::pin(broker.fs_edit(&edit, &policy, &attribution, &ledger));
    let worker_reached = tokio::task::spawn_blocking(move || reached.wait());

    tokio::select! {
        result = &mut apply => panic!("apply completed before ledger gate: {result:?}"),
        result = worker_reached => {
            result.expect("wait for ledger gate");
        }
    }
    drop(apply);
    let mut close = Box::pin(broker.close());
    assert!(
        tokio::time::timeout(Duration::from_millis(25), &mut close)
            .await
            .is_err(),
        "close must wait for the registered finalizer"
    );
    tokio::task::spawn_blocking(move || release.wait())
        .await
        .expect("release failing ledger");
    let error = close
        .await
        .expect_err("cancelled caller's ledger error surfaces at close");
    assert!(
        error
            .to_string()
            .contains("injected gated ledger append failure")
    );

    let phases = observed_journal.effect_phases();
    let outcomes = terminal_phases(&phases);
    assert_eq!(outcomes.len(), 1);
    assert!(matches!(
        outcomes.as_slice(),
        [EffectPhase::Outcome {
            outcome: EffectOutcome::Failed { error },
            ..
        }] if error.contains("injected gated ledger append failure")
    ));
}

#[cfg(unix)]
#[tokio::test]
async fn mixed_close_error_keeps_successful_reconciliations_visible() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let read_path = directory.path().join("pending-read.txt");
    let write_path = directory.path().join("failing-write.txt");
    fs::write(&read_path, "contents").expect("seed read file");
    fs::write(&write_path, "before").expect("seed write file");
    let journal = SharedRecordingJournal::default();
    let observed_journal = journal.observer();
    let mut broker = broker_at(journal, directory.path());
    restore_file_freshness(&mut broker, directory.path(), &write_path);

    let read_intent = broker
        .normalize(&FsRead::new(&read_path))
        .await
        .expect("normalize pending read");
    broker
        .authorize(&read_intent, &allow(EffectClass::FsRead))
        .await
        .expect("authorize pending read");
    broker
        .journal_dispatched(&read_intent)
        .await
        .expect("dispatch pending read");

    let reached = Arc::new(Barrier::new(2));
    let release = Arc::new(Barrier::new(2));
    let ledger = GatedRejectLedger {
        reached: Arc::clone(&reached),
        release: Arc::clone(&release),
    };
    let attribution = TurnAttribution::new(SessionId::new("session"), RunId::new("turn"));
    let write_edit = FsEdit::new(&write_path, "before", "after");
    let write_policy = allow(EffectClass::FsWrite);
    let mut apply = Box::pin(broker.fs_edit(&write_edit, &write_policy, &attribution, &ledger));
    let worker_reached = tokio::task::spawn_blocking(move || reached.wait());

    tokio::select! {
        result = &mut apply => panic!("apply completed before ledger failure gate: {result:?}"),
        result = worker_reached => {
            result.expect("wait for ledger failure gate");
        }
    }
    drop(apply);
    tokio::task::spawn_blocking(move || release.wait())
        .await
        .expect("release failing ledger");

    let close_error = broker
        .close()
        .await
        .expect_err("mixed close retains its error");
    assert_eq!(
        close_error.report.reconciled_effects,
        vec![read_intent.effect.clone()]
    );
    assert!(close_error.errors.iter().any(|error| {
        error
            .to_string()
            .contains("injected gated ledger append failure")
    }));

    let phases = observed_journal.effect_phases();
    let outcomes = terminal_phases(&phases);
    assert_eq!(outcomes.len(), 2);
    assert!(outcomes.iter().any(|phase| {
        matches!(
            phase,
            EffectPhase::Outcome {
                effect,
                outcome: EffectOutcome::Unknown,
                ..
            } if effect == &read_intent.effect
        )
    }));
}

#[cfg(unix)]
#[tokio::test]
async fn failed_terminal_append_is_keyed_and_never_appends_a_fallback() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let path = directory.path().join("terminal-append-failure.txt");
    fs::write(&path, "before").expect("seed file");
    let journal = FailFirstTerminalJournal::default();
    let observed_journal = journal.observer();
    let terminal_attempts = Arc::clone(&journal.terminal_attempts);
    let ledger = ChangeLedger::new();
    let attribution = TurnAttribution::new(SessionId::new("session"), RunId::new("turn"));
    let mut broker = broker_at(journal, directory.path());
    restore_file_freshness(&mut broker, directory.path(), &path);

    let apply_error = broker
        .fs_edit(
            &FsEdit::new(&path, "before", "after"),
            &allow(EffectClass::FsWrite),
            &attribution,
            &ledger,
        )
        .await
        .expect_err("first terminal append fails");
    assert!(
        apply_error
            .to_string()
            .contains("injected first terminal outcome append failure")
    );
    let effect = match broker.journal_snapshot().first() {
        Some(EffectPhase::Intent(intent)) => intent.effect.clone(),
        phase => panic!("expected first intent phase, got {phase:?}"),
    };
    let close_error = broker
        .close()
        .await
        .expect_err("terminal append failure surfaces at close");
    assert!(
        close_error
            .to_string()
            .contains("injected first terminal outcome append failure")
    );
    assert!(close_error.to_string().contains(effect.as_str()));

    assert_eq!(fs::read_to_string(&path).expect("read file"), "after");
    assert_eq!(terminal_attempts.load(Ordering::SeqCst), 1);
    let phases = observed_journal.effect_phases();
    let outcomes = terminal_phases(&phases);
    assert_eq!(outcomes.len(), 0);
    assert_eq!(phases.len(), 3);
    assert!(matches!(
        phases.last(),
        Some(EffectPhase::Dispatched { .. })
    ));
}

#[cfg(unix)]
#[tokio::test]
async fn ledger_append_failure_becomes_a_failed_effect_outcome() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let path = directory.path().join("ledger-failure.txt");
    fs::write(&path, "before").expect("seed file");
    let attribution = TurnAttribution::new(SessionId::new("session"), RunId::new("turn"));
    let mut broker = broker_at(RecordingJournal::default(), directory.path());
    restore_file_freshness(&mut broker, directory.path(), &path);

    let error = broker
        .fs_edit(
            &FsEdit::new(&path, "before", "after"),
            &allow(EffectClass::FsWrite),
            &attribution,
            &RejectLedger,
        )
        .await
        .expect_err("ledger failure is returned");

    assert!(matches!(error.source_error(), ToolError::Ledger { .. }));
    assert_eq!(
        fs::read_to_string(&path).expect("read applied file"),
        "after"
    );
    assert!(matches!(
        broker.journal_snapshot().last(),
        Some(EffectPhase::Outcome {
            outcome: EffectOutcome::Failed { error, },
            ..
        }) if error.contains("change ledger failed")
    ));
}

#[tokio::test]
async fn workspace_traversal_is_rejected_before_authorization_or_read() {
    let parent = tempfile::tempdir().expect("temporary parent");
    let workspace = parent.path().join("workspace");
    fs::create_dir(&workspace).expect("create workspace");
    fs::write(parent.path().join("outside.txt"), "secret").expect("seed outside");
    let mut broker = broker_at(RecordingJournal::default(), &workspace);
    let mut cas = RecordingCas::default();

    let error = broker
        .fs_read(
            &FsRead::new("../outside.txt"),
            &allow(EffectClass::FsRead),
            &mut cas,
            ResultBounds::default(),
        )
        .await
        .expect_err("traversal must not leave workspace");

    assert!(matches!(error, ToolError::WorkspaceBoundary { .. }));
    assert!(broker.journal_snapshot().is_empty());
    assert!(cas.writes.is_empty());
}

/// MUTATION CHECK: remove `require_under_root` from write/patch resolution.
/// Expected failure: an outside file is created or replaced. Verified by
/// revert in W4a1.
#[tokio::test]
async fn mutating_paths_reject_parent_and_absolute_workspace_escapes() {
    let parent = tempfile::tempdir().expect("temporary parent");
    let workspace = parent.path().join("workspace");
    fs::create_dir(&workspace).expect("create workspace");
    let outside = parent.path().join("outside.txt");
    fs::write(&outside, "outside-before").expect("seed outside");
    let attribution = TurnAttribution::new(SessionId::new("session"), RunId::new("turn"));
    let policy = allow(EffectClass::FsWrite);
    let ledger = ChangeLedger::new();
    let mut broker = broker_at(RecordingJournal::default(), &workspace);

    let traversal = broker
        .fs_write(
            &FsWrite::new("../created-outside.txt", "escaped"),
            &policy,
            &attribution,
            &ledger,
        )
        .await
        .expect_err("parent traversal must be rejected");
    let absolute = broker
        .fs_edit(
            &FsEdit::new(&outside, "outside-before", "outside-after"),
            &policy,
            &attribution,
            &ledger,
        )
        .await
        .expect_err("absolute outside patch must be rejected");

    assert!(matches!(traversal, ToolError::WorkspaceBoundary { .. }));
    assert!(matches!(absolute, ToolError::WorkspaceBoundary { .. }));
    assert!(!parent.path().join("created-outside.txt").exists());
    assert_eq!(
        fs::read_to_string(&outside).expect("read outside"),
        "outside-before"
    );
    assert!(broker.journal_snapshot().is_empty());
    assert!(!ledger.has_fs_writes(&attribution.session, &attribution.turn));
}

#[cfg(unix)]
#[tokio::test]
async fn workspace_symlink_escape_is_rejected_before_authorization_or_read() {
    use std::os::unix::fs::symlink;

    let parent = tempfile::tempdir().expect("temporary parent");
    let workspace = parent.path().join("workspace");
    fs::create_dir(&workspace).expect("create workspace");
    let outside = parent.path().join("outside.txt");
    fs::write(&outside, "secret").expect("seed outside");
    symlink(&outside, workspace.join("escape.txt")).expect("create escape symlink");
    let mut broker = broker_at(RecordingJournal::default(), &workspace);
    let mut cas = RecordingCas::default();

    let error = broker
        .fs_read(
            &FsRead::new("escape.txt"),
            &allow(EffectClass::FsRead),
            &mut cas,
            ResultBounds::default(),
        )
        .await
        .expect_err("symlink must not leave workspace");

    assert!(matches!(error, ToolError::WorkspaceBoundary { .. }));
    assert!(broker.journal_snapshot().is_empty());
}

/// MUTATION CHECK: canonicalize only the lexical path or permit a missing
/// leaf beneath an uncanonicalized parent. Expected failure: one of the
/// outside targets changes. Verified by revert in W4a1.
#[cfg(unix)]
#[tokio::test]
async fn mutating_paths_reject_leaf_and_parent_symlink_escapes() {
    use std::os::unix::fs::symlink;

    let parent = tempfile::tempdir().expect("temporary parent");
    let workspace = parent.path().join("workspace");
    let outside_dir = parent.path().join("outside");
    fs::create_dir(&workspace).expect("create workspace");
    fs::create_dir(&outside_dir).expect("create outside");
    let outside_file = outside_dir.join("outside.txt");
    fs::write(&outside_file, "outside-before").expect("seed outside");
    symlink(&outside_file, workspace.join("leaf-link")).expect("leaf symlink");
    symlink(&outside_dir, workspace.join("parent-link")).expect("parent symlink");
    let attribution = TurnAttribution::new(SessionId::new("session"), RunId::new("turn"));
    let policy = allow(EffectClass::FsWrite);
    let ledger = ChangeLedger::new();
    let mut broker = broker_at(RecordingJournal::default(), &workspace);

    let leaf = broker
        .fs_write(
            &FsWrite::new("leaf-link", "escaped"),
            &policy,
            &attribution,
            &ledger,
        )
        .await
        .expect_err("leaf symlink escape");
    let parent_link = broker
        .fs_write(
            &FsWrite::new("parent-link/new.txt", "escaped"),
            &policy,
            &attribution,
            &ledger,
        )
        .await
        .expect_err("parent symlink escape");

    assert!(matches!(leaf, ToolError::WorkspaceBoundary { .. }));
    assert!(matches!(parent_link, ToolError::WorkspaceBoundary { .. }));
    assert_eq!(
        fs::read_to_string(&outside_file).expect("read outside"),
        "outside-before"
    );
    assert!(!outside_dir.join("new.txt").exists());
    assert!(broker.journal_snapshot().is_empty());
}

#[cfg(unix)]
#[tokio::test]
async fn component_swapped_to_outside_symlink_after_authorization_is_refused() {
    use std::os::unix::fs::symlink;

    let parent = tempfile::tempdir().expect("temporary parent");
    let workspace = parent.path().join("workspace");
    let component = workspace.join("component");
    let parked = workspace.join("parked");
    let outside = parent.path().join("outside");
    fs::create_dir_all(&component).expect("create workspace component");
    fs::create_dir(&outside).expect("create outside directory");
    fs::write(component.join("target.txt"), "before").expect("seed workspace target");
    fs::write(outside.join("target.txt"), "before").expect("seed outside target");

    let reached = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let mut broker = broker_at(
        DispatchGateJournal {
            reached: Arc::clone(&reached),
            release: Arc::clone(&release),
        },
        &workspace,
    );
    let attribution = TurnAttribution::new(SessionId::new("session"), RunId::new("turn"));
    let ledger = ChangeLedger::new();
    let observed_ledger = ledger.clone();
    let edit = FsEdit::new(component.join("target.txt"), "before", "after");
    restore_file_freshness(&mut broker, &workspace, &component.join("target.txt"));
    let policy = allow(EffectClass::FsWrite);
    let task = tokio::spawn(async move {
        let result = broker.fs_edit(&edit, &policy, &attribution, &ledger).await;
        (result, broker)
    });

    reached.notified().await;
    fs::rename(&component, &parked).expect("park authorized component");
    symlink(&outside, &component).expect("swap component to outside symlink");
    release.notify_one();

    let (result, broker) = task.await.expect("patch task joins");
    assert!(matches!(result, Err(ToolError::PathChanged { .. })));
    assert_eq!(
        fs::read_to_string(parked.join("target.txt")).expect("read parked target"),
        "before"
    );
    assert_eq!(
        fs::read_to_string(outside.join("target.txt")).expect("read outside target"),
        "before"
    );
    assert!(!observed_ledger.has_fs_writes(&SessionId::new("session"), &RunId::new("turn")));
    assert!(matches!(
        broker.journal_snapshot().last(),
        Some(EffectPhase::Outcome {
            outcome: EffectOutcome::Failed { .. },
            ..
        })
    ));
}

#[tokio::test]
async fn canonical_path_aliases_share_a_digest_but_distinct_files_do_not() {
    let directory = tempfile::tempdir().expect("temporary directory");
    fs::create_dir(directory.path().join("nested")).expect("create nested");
    fs::write(directory.path().join("nested").join("same.txt"), "same").expect("seed same");
    fs::write(directory.path().join("other.txt"), "other").expect("seed other");
    let mut broker = broker_at(RecordingJournal::default(), directory.path());

    let relative = broker
        .normalize(&FsRead::new("nested/same.txt"))
        .await
        .expect("relative alias");
    let lexical_alias = broker
        .normalize(&FsRead::new("nested/../nested/same.txt"))
        .await
        .expect("lexical alias");
    let absolute = broker
        .normalize(&FsRead::new(
            directory.path().join("nested").join("same.txt"),
        ))
        .await
        .expect("absolute alias");
    let distinct = broker
        .normalize(&FsRead::new("other.txt"))
        .await
        .expect("distinct path");

    assert_eq!(relative.args_digest, lexical_alias.args_digest);
    assert_eq!(relative.args_digest, absolute.args_digest);
    assert_ne!(relative.args_digest, distinct.args_digest);
}

#[tokio::test]
async fn oversized_result_keeps_preview_and_freezes_full_payload_in_cas() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let path = directory.path().join("large.txt");
    let full = "αβγ delta\n".repeat(16);
    fs::write(&path, &full).expect("seed file");
    let mut broker = broker_at(RecordingJournal::default(), directory.path());
    let mut cas = RecordingCas::default();

    let result = broker
        .fs_read(
            &FsRead::new(&path),
            &allow(EffectClass::FsRead),
            &mut cas,
            ResultBounds {
                max_preview_bytes: 9,
            },
        )
        .await
        .expect("bounded read");

    assert!(result.truncated);
    assert_eq!(result.payload_text().lines().next(), Some("1: αβγ"));
    assert!(result.payload_text().contains("\"offset\":1"));
    assert!(result.payload_text().contains("\"column\":4"));
    let marker = result
        .truncation
        .as_ref()
        .expect("typed truncation metadata");
    assert_eq!(marker.original_bytes, full.len() as u64);
    assert_eq!(marker.payload_bytes, result.payload_text().len() as u64);
    assert_eq!(
        marker.sha256,
        "859c9fd11efbc93ee3d6b5458111b031d4a6477f405146d65d543732901bdfc4"
    );
    assert!(result.preview.ends_with(&marker.marker()));
    assert!(result.preview.is_char_boundary(result.preview.len()));
    assert!(result.artifact.is_some());
    assert_eq!(cas.writes, vec![full.into_bytes()]);
}

#[tokio::test]
async fn directory_read_and_search_are_sorted_bounded_read_effects() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let root = directory.path();
    fs::create_dir(root.join("nested")).expect("create nested");
    fs::write(root.join("zeta.txt"), "needle z\n").expect("seed zeta");
    fs::write(root.join("alpha.txt"), "nothing\nneedle a\n").expect("seed alpha");
    fs::write(root.join("nested").join("beta.txt"), "needle b\n").expect("seed beta");
    let policy = allow(EffectClass::FsRead);
    let mut cas = RecordingCas::default();
    let mut broker = broker_at(RecordingJournal::default(), directory.path());

    let listed = broker
        .fs_read(
            &FsRead::new(root),
            &policy,
            &mut cas,
            ResultBounds::default(),
        )
        .await
        .expect("list");
    assert_eq!(listed.preview, "alpha.txt\nnested/\nzeta.txt\n");

    let searched = broker
        .fs_search(
            &FsSearch::new(root, "needle"),
            &policy,
            &mut cas,
            ResultBounds::default(),
        )
        .await
        .expect("search");
    assert_eq!(
        searched.preview,
        "alpha.txt:2:needle a\nnested/beta.txt:1:needle b\nzeta.txt:1:needle z\n"
    );
    assert!(cas.writes.is_empty());
}

#[tokio::test]
async fn redacted_search_uses_safe_coordinates_and_masks_assignment_filenames() {
    use haider_protocol::tool::ToolResultData;
    use haider_tools::FsGlob;

    let directory = tempfile::tempdir().expect("temporary workspace");
    let root = directory.path();
    fs::write(
        root.join("length.txt"),
        "password=violet-sunrise PUBLIC_SENTINEL\n",
    )
    .expect("seed length fixture");
    fs::write(
        root.join("multiline.txt"),
        "password=\"line-one\nline-two\"\nPUBLIC_AFTER\n",
    )
    .expect("seed multiline fixture");
    fs::write(
        root.join("password=amber-moonset.txt"),
        "public filename fixture\n",
    )
    .expect("seed secret-bearing name");
    let mut broker = broker_at(RecordingJournal::default(), root);
    let mut cas = RecordingCas::default();
    let policy = allow(EffectClass::FsRead);
    let suffix = broker
        .fs_search(
            &FsSearch::new(root, "PUBLIC_SENTINEL"),
            &policy,
            &mut cas,
            ResultBounds::default(),
        )
        .await
        .expect("search public suffix");
    let Some(ToolResultData::FsSearch { matches, .. }) = suffix.data else {
        panic!("structured search results");
    };
    let found = matches
        .iter()
        .find(|found| found.path == "length.txt")
        .expect("suffix match");
    assert_eq!(
        found.column,
        "password=[REDACTED:password] ".chars().count() + 1
    );
    assert_eq!(
        found.line, 1,
        "a single-line mask keeps physical line numbers"
    );

    let lines = broker
        .fs_search(
            &FsSearch::new(root, "PUBLIC_AFTER"),
            &policy,
            &mut cas,
            ResultBounds::default(),
        )
        .await
        .expect("search after multiline secret");
    assert!(lines.preview.contains("multiline.txt:?:PUBLIC_AFTER"));
    let names = broker
        .fs_search(
            &FsSearch::new(root, "public filename"),
            &policy,
            &mut cas,
            ResultBounds::default(),
        )
        .await
        .expect("search name fixture");
    assert!(!names.preview.contains("amber-moonset"));
    assert!(names.preview.contains("[REDACTED:sensitive_path]"));
    let glob = broker
        .fs_glob(
            &FsGlob::new(root, "*"),
            &policy,
            &mut cas,
            ResultBounds::default(),
        )
        .await
        .expect("glob names");
    assert!(!glob.preview.contains("amber-moonset"));
    assert!(glob.preview.contains("[REDACTED:sensitive_path]"));
    let directory = broker
        .fs_read(
            &FsRead::new(root),
            &policy,
            &mut cas,
            ResultBounds::default(),
        )
        .await
        .expect("list directory");
    assert!(!directory.preview.contains("amber-moonset"));
    assert!(directory.preview.contains("[REDACTED:sensitive_path]"));
}

/// Round-5 oracle: fs_edit anchors were counted against raw bytes, so a
/// correct guess of a redacted value (or of its prefix, or an identity edit)
/// answered differently from a wrong one. Through the platform edit path
/// (unix or `apply_windows_edit`), a correct and a wrong guess now produce the
/// same verdict and message, and the file is untouched; visible edits apply.
#[tokio::test]
async fn edit_anchor_guesses_on_redacted_content_are_indistinguishable() {
    let directory = tempfile::tempdir().expect("temporary workspace");
    let root = fs::canonicalize(directory.path()).expect("canonical workspace");
    let secret = "violet-sunrise";
    let contents = format!("a=1\npassword={secret}\nb=2\npassword={secret}\n");
    fs::write(root.join("twice.conf"), &contents).expect("seed secret");
    let mut broker = broker_at(RecordingJournal::default(), &root);
    broker
        .fs_read(
            &FsRead::new("twice.conf"),
            &allow(EffectClass::FsRead),
            &mut RecordingCas::default(),
            ResultBounds::default(),
        )
        .await
        .expect("complete read");
    let policy = allow(EffectClass::FsWrite);
    let attribution = TurnAttribution::new(SessionId::new("session"), RunId::new("guess"));
    let ledger = ChangeLedger::new();
    for (right, wrong) in [
        ("password=violet-sunrise", "password=amber-moonset1"),
        ("password=violet-s", "password=amber-mo"),
        ("violet-sunrise", "amber-moonset1"),
        ("vio", "amb"),
    ] {
        for (identity, replace_all) in [(true, false), (false, false), (true, true)] {
            let mut views = Vec::new();
            for guess in [right, wrong] {
                let new = if identity { guess } else { "password=changed" };
                let error = broker
                    .fs_edit(
                        &FsEdit::new("twice.conf", guess, new).replace_all(replace_all),
                        &policy,
                        &attribution,
                        &ledger,
                    )
                    .await
                    .expect_err("guess refused");
                views.push(format!("{:?} | {}", error.source_error(), error));
            }
            assert_eq!(views[0], views[1], "{right:?} vs {wrong:?}");
            assert!(views[0].contains("AnchorInRedactedContent"), "{}", views[0]);
            assert!(!views[0].contains("violet"), "{}", views[0]);
        }
        assert_eq!(
            fs::read_to_string(root.join("twice.conf")).expect("unchanged"),
            contents
        );
    }
    broker
        .fs_edit(
            &FsEdit::new("twice.conf", "a=1", "a=2"),
            &policy,
            &attribution,
            &ledger,
        )
        .await
        .expect("visible edit applies");
    assert_eq!(
        fs::read_to_string(root.join("twice.conf")).expect("edited"),
        format!("a=2\npassword={secret}\nb=2\npassword={secret}\n")
    );
}

/// Round-5 oracle: glob filters matched raw names that listings mask, so
/// `password=a*` versus `password=b*` tested a masked filename prefix. A
/// pattern now sees only the masked name: both guesses select nothing.
#[tokio::test]
async fn glob_filters_cannot_test_guesses_about_masked_names() {
    use haider_protocol::tool::ToolResultData;
    use haider_tools::{FsFileGlob, FsGlob};

    let directory = tempfile::tempdir().expect("temporary workspace");
    let root = directory.path();
    fs::write(root.join("password=amber-moonset.txt"), "needle\n").expect("seed masked name");
    fs::write(root.join("public.txt"), "needle\n").expect("seed public name");
    let mut broker = broker_at(RecordingJournal::default(), root);
    let mut cas = RecordingCas::default();
    let policy = allow(EffectClass::FsRead);
    let mut glob_views = Vec::new();
    let mut search_views = Vec::new();
    for guess in ["password=a*", "password=b*", "*amber*", "*zzzz*"] {
        let glob = broker
            .fs_glob(
                &FsGlob::new(root, guess),
                &policy,
                &mut cas,
                ResultBounds::default(),
            )
            .await
            .expect("glob");
        let hide = |text: String| text.replace(guess, "<guess>");
        glob_views.push((
            hide(glob.preview),
            glob.truncated,
            hide(format!("{:?}", glob.data)),
        ));
        for (include, exclude) in [
            (vec![guess.to_owned()], Vec::new()),
            (Vec::new(), vec![guess.to_owned()]),
        ] {
            let search = broker
                .fs_search(
                    &FsSearch::new(root, "needle")
                        .with_file_glob(FsFileGlob::new(include.clone(), exclude.clone())),
                    &policy,
                    &mut cas,
                    ResultBounds::default(),
                )
                .await
                .expect("search");
            let Some(ToolResultData::FsSearch { matches, .. }) = &search.data else {
                panic!("structured search results");
            };
            search_views.push((
                include.is_empty(),
                matches.len(),
                hide(search.preview.clone()),
            ));
        }
        let legacy = broker
            .fs_search(
                &FsSearch::new(root, "needle").with_glob(guess),
                &policy,
                &mut cas,
                ResultBounds::default(),
            )
            .await
            .expect("legacy glob search");
        search_views.push((false, usize::MAX, hide(legacy.preview)));
    }
    for views in glob_views.windows(2) {
        assert_eq!(views[0], views[1]);
    }
    assert!(!glob_views[0].0.contains("amber"));
    let per_guess = search_views.len() / 4;
    for guess in 1..4 {
        assert_eq!(
            search_views[..per_guess],
            search_views[guess * per_guess..(guess + 1) * per_guess]
        );
    }
    // Excluding a guess never hides the masked file, including it never
    // selects it: the marker is the only name a pattern can see.
    assert_eq!(search_views[1].1, 2);
    assert_eq!(search_views[0].1, 0);
    // The masked marker itself is selectable, like any visible name.
    let marker = broker
        .fs_glob(
            &FsGlob::new(root, "*"),
            &policy,
            &mut cas,
            ResultBounds::default(),
        )
        .await
        .expect("glob all");
    assert!(marker.preview.contains("[REDACTED:sensitive_path]"));
    assert!(marker.preview.contains("public.txt"));
}

#[tokio::test]
async fn file_read_limit_without_offset_starts_at_the_first_numbered_line() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let path = directory.path().join("lines.txt");
    fs::write(&path, "one\ntwo\nthree\n").expect("seed lines");
    let policy = allow(EffectClass::FsRead);
    let mut cas = RecordingCas::default();
    let mut broker = broker_at(RecordingJournal::default(), directory.path());

    let result = broker
        .fs_read(
            &FsRead::new(path).with_line_range(None, Some(2)),
            &policy,
            &mut cas,
            ResultBounds::default(),
        )
        .await
        .expect("limit-only read");

    assert_eq!(result.preview, "1: one\n2: two\n");
    assert!(cas.writes.is_empty());
}

/// Round-4 oracle: copying or moving a masked file published a raw-content
/// mutation digest and checkpoint digests. The journal keeps exact facts but
/// classifies them as redacted so every agent/public view can withhold them;
/// public content keeps its unchanged provenance.
#[tokio::test]
async fn redacted_path_mutations_are_classified_for_public_views() {
    use haider_tools::{FsPath, FsPathOperation};

    let directory = tempfile::tempdir().expect("temporary workspace");
    let root = fs::canonicalize(directory.path()).expect("canonical workspace");
    fs::write(root.join("victim.txt"), "password=violet-sunrise\n").expect("seed secret");
    fs::write(root.join("public.txt"), "alpha public\n").expect("seed public");
    let journal = SharedRecordingJournal::default();
    let observer = journal.observer();
    let mut broker = broker_at(journal, &root);
    let ledger = ChangeLedger::new();
    let attribution = TurnAttribution::new(SessionId::new("session"), RunId::new("turn"));
    let policy = allow(EffectClass::FsWrite);
    for (operation, source, destination) in [
        (FsPathOperation::Copy, "victim.txt", "copied.txt"),
        (FsPathOperation::Move, "copied.txt", "moved.txt"),
        (FsPathOperation::Copy, "public.txt", "public-copy.txt"),
    ] {
        broker
            .fs_path(
                &FsPath::new(operation, source).with_destination(destination),
                &policy,
                &attribution,
                &ledger,
            )
            .await
            .expect("path mutation");
    }
    let payloads = observer.storage.payloads.lock().expect("durable receipts");
    let mutations: Vec<_> = payloads
        .iter()
        .filter_map(|payload| match payload {
            EventPayload::Effect(EffectPhase::Outcome {
                workspace_mutation: Some(mutation),
                ..
            }) => Some(mutation.redacted_content),
            _ => None,
        })
        .collect();
    let checkpoints: Vec<_> = payloads
        .iter()
        .filter_map(|payload| match payload {
            EventPayload::CheckpointRecorded(checkpoint) => Some(checkpoint),
            _ => None,
        })
        .collect();
    assert_eq!(mutations, vec![true, true, false]);
    assert_eq!(
        checkpoints
            .iter()
            .map(|checkpoint| checkpoint.redacted_content)
            .collect::<Vec<_>>(),
        vec![true, true, false]
    );
    // The owner-local journal still holds the exact raw integrity digest.
    let raw = format!(
        "blake3:{}",
        blake3::hash(b"password=violet-sunrise\n").to_hex()
    );
    assert!(
        checkpoints[1]
            .paths
            .iter()
            .any(|path| path.pre_digest.as_deref() == Some(raw.as_str()))
    );
}

/// The result declares precisely the paths already retained by the mutation
/// receipt and ledger, including both ordered sides of a move. No filesystem
/// read after settlement is used to reconstruct these facts.
#[tokio::test]
async fn toolshape_file_effects_match_receipts_and_ledger_in_effect_order() {
    use haider_protocol::tool::ToolFileEffectKind::{Create, Delete, Edit, Write};
    use haider_tools::{FsPath, FsPathOperation};

    let directory = tempfile::tempdir().expect("temporary workspace");
    let root = fs::canonicalize(directory.path()).expect("canonical workspace");
    let journal = SharedRecordingJournal::default();
    let observer = journal.observer();
    let mut broker = broker_at(journal, &root);
    let ledger = ChangeLedger::new();
    let attribution = TurnAttribution::new(SessionId::new("session"), RunId::new("turn"));
    let policy = allow(EffectClass::FsWrite);
    let mut results = Vec::new();
    results.push(
        broker
            .fs_write(
                &FsWrite::new("nested/fixture.txt", "before\n"),
                &policy,
                &attribution,
                &ledger,
            )
            .await
            .expect("create fixture"),
    );
    results.push(
        broker
            .fs_write(
                &FsWrite::new(root.join("nested/fixture.txt"), "replacement\n"),
                &policy,
                &attribution,
                &ledger,
            )
            .await
            .expect("overwrite fixture"),
    );
    results.push(
        broker
            .fs_edit(
                &FsEdit::new("nested/fixture.txt", "replacement", "edited"),
                &policy,
                &attribution,
                &ledger,
            )
            .await
            .expect("edit fixture"),
    );
    results.push(
        broker
            .fs_path(
                &FsPath::new(FsPathOperation::Copy, "nested/fixture.txt")
                    .with_destination("nested/copied.txt"),
                &policy,
                &attribution,
                &ledger,
            )
            .await
            .expect("copy fixture"),
    );
    results.push(
        broker
            .fs_path(
                &FsPath::new(FsPathOperation::Copy, "nested/fixture.txt")
                    .with_destination("nested/copied.txt")
                    .overwrite(true),
                &policy,
                &attribution,
                &ledger,
            )
            .await
            .expect("overwrite copy"),
    );
    results.push(
        broker
            .fs_path(
                &FsPath::new(FsPathOperation::Move, "nested/copied.txt")
                    .with_destination("nested/moved.txt"),
                &policy,
                &attribution,
                &ledger,
            )
            .await
            .expect("move copied fixture"),
    );
    results.push(
        broker
            .fs_path(
                &FsPath::new(FsPathOperation::Move, "nested/fixture.txt")
                    .with_destination("nested/moved.txt")
                    .overwrite(true),
                &policy,
                &attribution,
                &ledger,
            )
            .await
            .expect("overwrite moved fixture"),
    );
    results.push(
        broker
            .fs_path(
                &FsPath::new(FsPathOperation::Delete, "nested/moved.txt"),
                &policy,
                &attribution,
                &ledger,
            )
            .await
            .expect("delete moved fixture"),
    );

    let expected = [
        vec![(Create, "nested/fixture.txt", 7)],
        vec![(Write, "nested/fixture.txt", 12)],
        vec![(Edit, "nested/fixture.txt", 7)],
        vec![(Create, "nested/copied.txt", 7)],
        vec![(Write, "nested/copied.txt", 7)],
        vec![
            (Delete, "nested/copied.txt", 7),
            (Create, "nested/moved.txt", 7),
        ],
        vec![
            (Delete, "nested/fixture.txt", 7),
            (Write, "nested/moved.txt", 7),
        ],
        vec![(Delete, "nested/moved.txt", 7)],
    ];
    let changes = ledger
        .changes_for(&attribution.session, &attribution.turn)
        .expect("ledger records");
    let payloads = observer.storage.payloads.lock().expect("recorded receipts");
    let receipts: Vec<_> = payloads
        .iter()
        .filter_map(|payload| match payload {
            EventPayload::CheckpointRecorded(receipt) => Some(receipt),
            _ => None,
        })
        .collect();
    assert_eq!(results.len(), receipts.len());
    assert_eq!(results.len(), changes.writes.len());
    for (((result, receipt), record), expected) in results
        .iter()
        .zip(receipts)
        .zip(changes.writes)
        .zip(expected)
    {
        assert_eq!(receipt.effect_id, record.effect);
        assert_eq!(result.effects.len(), expected.len());
        assert_eq!(result.effects.len(), receipt.paths.len());
        assert_eq!(result.effects.len(), record.paths.len());
        assert!(result.truncation.is_none());
        for (((effect, captured), absolute), (kind, relative, bytes)) in result
            .effects
            .iter()
            .zip(&receipt.paths)
            .zip(record.paths)
            .zip(expected)
        {
            assert_eq!(effect.kind, kind);
            assert_eq!(Path::new(&effect.path), Path::new(relative));
            assert_eq!(effect.path, captured.path);
            assert_eq!(Path::new(&effect.absolute_path), absolute);
            assert_eq!(Path::new(&effect.absolute_path), root.join(relative));
            assert_eq!(
                effect.name,
                Path::new(relative)
                    .file_name()
                    .expect("basename")
                    .to_string_lossy()
            );
            assert_eq!(effect.bytes, bytes);
            if effect.kind == Delete {
                assert!(captured.post_digest.is_none());
            } else {
                let installed = match bytes {
                    12 => b"replacement\n".as_slice(),
                    _ if effect.kind == Create && relative == "nested/fixture.txt" => {
                        b"before\n".as_slice()
                    }
                    _ => b"edited\n".as_slice(),
                };
                assert_eq!(
                    captured.post_digest.as_deref(),
                    Some(format!("blake3:{}", blake3::hash(installed).to_hex()).as_str())
                );
            }
        }
    }
    assert!(
        fs::read_dir(root.join("nested"))
            .expect("final directory")
            .next()
            .is_none()
    );
}

#[tokio::test]
async fn toolshape_search_and_glob_hash_original_spool_before_preview_reduction() {
    use haider_tools::FsGlob;
    use sha2::{Digest as _, Sha256};

    let directory = tempfile::tempdir().expect("temporary workspace");
    fs::write(directory.path().join("alpha.txt"), "needle one\n").expect("seed alpha");
    fs::write(directory.path().join("beta.txt"), "needle two\n").expect("seed beta");
    let mut broker = broker_at(RecordingJournal::default(), directory.path());
    let policy = allow(EffectClass::FsRead);
    let mut cas = RecordingCas::default();
    let bounds = ResultBounds {
        max_preview_bytes: 9,
    };
    let searched = broker
        .fs_search(
            &FsSearch::new(directory.path(), "needle"),
            &policy,
            &mut cas,
            bounds,
        )
        .await
        .expect("bounded search");
    let globbed = broker
        .fs_glob(
            &FsGlob::new(directory.path(), "*.txt"),
            &policy,
            &mut cas,
            bounds,
        )
        .await
        .expect("bounded glob");
    for (result, original) in [
        (searched, "alpha.txt:1:needle one\nbeta.txt:1:needle two\n"),
        (globbed, "alpha.txt\nbeta.txt\n"),
    ] {
        let marker = result.truncation.as_ref().expect("declared truncation");
        assert_eq!(marker.original_bytes, original.len() as u64);
        assert_eq!(
            marker.sha256,
            format!("{:x}", Sha256::digest(original.as_bytes()))
        );
        assert_eq!(result.payload_text(), &original[..9]);
        assert_eq!(marker.payload_bytes, 9);
        assert!(result.preview.ends_with(&marker.marker()));
        assert!(
            cas.writes
                .iter()
                .any(|stored| stored == original.as_bytes())
        );
    }
}

#[tokio::test]
async fn toolshape_fixture_write_result_golden_is_additive_and_replays() {
    use haider_protocol::envelope::RawPayload;

    let directory = tempfile::tempdir().expect("temporary workspace");
    let root = fs::canonicalize(directory.path()).expect("canonical workspace");
    let mut broker = broker_at(RecordingJournal::default(), &root);
    let ledger = ChangeLedger::new();
    let attribution = TurnAttribution::new(SessionId::new("session"), RunId::new("turn"));
    let result = broker
        .fs_write(
            &FsWrite::new("fixture.txt", "fixture write\n"),
            &allow(EffectClass::FsWrite),
            &attribution,
            &ledger,
        )
        .await
        .expect("fixture write");
    assert_eq!(
        fs::read(root.join("fixture.txt")).expect("fixture bytes"),
        b"fixture write\n"
    );
    let mut legacy = serde_json::to_value(&result).expect("serialize result");
    legacy
        .as_object_mut()
        .expect("result object")
        .remove("effects");
    assert_eq!(
        legacy,
        serde_json::json!({
            "preview": format!("wrote 14 bytes to {}", root.join("fixture.txt").display()),
            "truncated": false,
        })
    );
    let event = EventPayload::ToolResult {
        call_id: "fixture-write".into(),
        result,
    };
    let raw = RawPayload::from_event(event.clone()).expect("durable result");
    assert_eq!(raw.decode_event().expect("replay decode"), event);
    let mut normalized = serde_json::to_value(&raw).expect("event JSON");
    fn normalize(value: &mut serde_json::Value, root: &str) {
        match value {
            serde_json::Value::String(text) => *text = text.replace(root, "<WORKSPACE>"),
            serde_json::Value::Array(values) => {
                values.iter_mut().for_each(|value| normalize(value, root))
            }
            serde_json::Value::Object(values) => {
                values.values_mut().for_each(|value| normalize(value, root))
            }
            _ => {}
        }
    }
    normalize(&mut normalized, &root.to_string_lossy());
    let actual = serde_json::to_string_pretty(&normalized).expect("golden JSON") + "\n";
    let fixture =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/toolshape/fs_write_result.json");
    if std::env::var_os("UPDATE_FIXTURES").is_some() {
        fs::create_dir_all(fixture.parent().expect("fixture parent")).expect("create fixtures");
        fs::write(&fixture, &actual).expect("bless fixture write result");
    }
    // The absolute path uses the native separator. Only the temporary root is
    // normalized in the actual result; expand the portable golden on Windows.
    let expected = fs::read_to_string(fixture).expect("fixture write golden");
    let expected = if cfg!(windows) {
        expected.replace("<WORKSPACE>/", "<WORKSPACE>\\\\")
    } else {
        expected
    };
    assert_eq!(actual, expected);
}

#[derive(Clone, Default)]
struct ToolshapePostApplyFailure {
    records: Arc<Mutex<Vec<haider_tools::FsWriteRecord>>>,
}

impl haider_tools::ChangeLedgerSink for ToolshapePostApplyFailure {
    fn record_fs_write(
        &self,
        _session: SessionId,
        _turn: RunId,
        record: haider_tools::FsWriteRecord,
    ) -> ToolResult<()> {
        self.records
            .lock()
            .expect("captured attempted ledger record")
            .push(record);
        Err(ToolError::ledger("injected post-apply evidence failure"))
    }
}

#[tokio::test]
async fn toolshape_post_apply_failure_preserves_effects_and_original_failure_receipt() {
    use haider_protocol::tool::ToolFileEffectKind::{Create, Delete, Edit};
    use haider_tools::{FsPath, FsPathOperation};

    let directory = tempfile::tempdir().expect("temporary workspace");
    let root = fs::canonicalize(directory.path()).expect("canonical workspace");
    let journal = SharedRecordingJournal::default();
    let observer = journal.observer();
    let mut broker = broker_at(journal, &root);
    let attribution = TurnAttribution::new(SessionId::new("session"), RunId::new("turn"));
    let policy = allow(EffectClass::FsWrite);
    broker
        .fs_write(
            &FsWrite::from_write_args(
                &serde_json::json!({"file_path":"fixture.txt", "content":"before\n"}),
            )
            .expect("flat write"),
            &policy,
            &attribution,
            &ChangeLedger::new(),
        )
        .await
        .expect("create fixture");
    let failing_ledger = ToolshapePostApplyFailure::default();
    let edit = broker
        .fs_edit(
            &FsEdit::from_edit_args(&serde_json::json!({"file_path":"fixture.txt", "old_string":"before", "new_string":"after"})).expect("flat edit"),
            &policy,
            &attribution,
            &failing_ledger,
        )
        .await
        .expect_err("injected edit evidence failure");
    assert_eq!(
        fs::read(root.join("fixture.txt")).expect("applied edit"),
        b"after\n"
    );
    let moved = broker
        .fs_path(
            &FsPath::new(FsPathOperation::Move, "fixture.txt").with_destination("moved.txt"),
            &policy,
            &attribution,
            &failing_ledger,
        )
        .await
        .expect_err("injected move evidence failure");
    assert!(!root.join("fixture.txt").exists());
    assert_eq!(
        fs::read(root.join("moved.txt")).expect("applied move"),
        b"after\n"
    );
    let failures = [edit, moved];
    let records = failing_ledger
        .records
        .lock()
        .expect("attempted ledger records");
    let payloads = observer.storage.payloads.lock().expect("durable receipts");
    let receipts: Vec<_> = payloads
        .iter()
        .filter_map(|payload| match payload {
            EventPayload::CheckpointRecorded(receipt) => Some(receipt),
            _ => None,
        })
        .skip(1)
        .collect();
    let outcomes: Vec<_> = payloads
        .iter()
        .filter_map(|payload| match payload {
            EventPayload::Effect(EffectPhase::Outcome {
                outcome: EffectOutcome::Failed { error },
                ..
            }) => Some(error),
            _ => None,
        })
        .collect();
    assert_eq!(receipts.len(), 2);
    assert_eq!(outcomes.len(), 2);
    for ((((error, record), receipt), outcome), expected_kinds) in failures
        .iter()
        .zip(records.iter())
        .zip(receipts)
        .zip(outcomes)
        .zip([vec![Edit], vec![Delete, Create]])
    {
        assert!(matches!(error.source_error(), ToolError::Ledger { .. }));
        assert_eq!(
            error.to_string(),
            "change ledger failed: injected post-apply evidence failure"
        );
        assert_eq!(
            outcome,
            &error.to_string(),
            "original failed effect text remains byte-identical"
        );
        assert_eq!(receipt.effect_id, record.effect);
        assert_eq!(error.applied_effects().len(), expected_kinds.len());
        assert_eq!(error.applied_effects().len(), receipt.paths.len());
        assert_eq!(error.applied_effects().len(), record.paths.len());
        for (((effect, captured), absolute), kind) in error
            .applied_effects()
            .iter()
            .zip(&receipt.paths)
            .zip(&record.paths)
            .zip(expected_kinds)
        {
            assert_eq!(effect.kind, kind);
            assert_eq!(effect.path, captured.path);
            assert_eq!(Path::new(&effect.absolute_path), absolute);
            assert_eq!(effect.bytes, 6);
        }
    }
}

#[tokio::test]
async fn explicit_handoff_read_preserves_owner_identifiers_and_redacts_secrets_in_journal() {
    let directory = tempfile::tempdir().expect("workspace");
    let identifier = "01a0e893-52bc-7def-89ab-0123456789cd";
    let digest = "859c9fd11efbc93ee3d6b5458111b031d4a6477f405146d65d543732901bdfc4";
    let evidence_path =
        format!("/workspace/harness/state/evidence/971-redaction/{identifier}/result.md");
    let contents = format!(
        "thread={identifier}\nsha256={digest}\npath={evidence_path}\n{}\napi=sk-abcdefghijklmnopQRSTUV\n",
        "ordinary handoff text ".repeat(900)
    );
    fs::write(directory.path().join("handoff.md"), &contents).expect("handoff");
    let mut broker = broker_at(RecordingJournal::default(), directory.path());
    let read = broker
        .fs_read(
            &FsRead::new("handoff.md"),
            &allow(EffectClass::FsRead),
            &mut RecordingCas::default(),
            ResultBounds::file_read(),
        )
        .await
        .expect("read");
    assert!(read.preview.len() > 8 * 1024);
    assert!(
        read.preview
            .starts_with(&format!("1: thread={identifier}\n"))
    );
    assert!(read.preview.contains(digest));
    assert!(read.preview.contains(&evidence_path));
    assert!(!read.preview.contains("sk-abcdefghijklmnopQRSTUV"));
    assert!(!format!("{:?}", broker.journal_snapshot()).contains("sk-abcdefghijklmnopQRSTUV"));
}

#[tokio::test]
async fn refusal_read_attaches_the_page_and_the_retry_succeeds() {
    let directory = tempfile::tempdir().expect("workspace");
    let path = directory.path().join("generated.txt");
    fs::write(&path, "created elsewhere\n").expect("created outside fs_write");
    let mut broker = broker_at(RecordingJournal::default(), directory.path());
    let mut cas = RecordingCas::default();
    let mut policy = allow(EffectClass::FsRead);
    policy.allow(EffectClass::FsWrite);
    let ledger = ChangeLedger::new();
    let turn = TurnAttribution::new(SessionId::new("session"), RunId::new("refusal"));
    let edit = FsEdit::new("generated.txt", "elsewhere", "here");
    let refusal = broker
        .fs_edit(&edit, &policy, &turn, &ledger)
        .await
        .expect_err("unread");
    assert!(matches!(refusal, ToolError::UnreadFile { .. }));
    let haider_tools::RefusalRead::Page(page) = broker
        .read_for_refusal(&refusal, &policy, &mut cas, ResultBounds::file_read())
        .await
    else {
        panic!("the refusal read presents the file");
    };
    assert!(page.preview.contains("1: created elsewhere"));
    broker
        .fs_edit(&edit, &policy, &turn, &ledger)
        .await
        .expect("retry after the attached read");
    assert_eq!(fs::read_to_string(path).expect("edited"), "created here\n");
}

/// A workspace whose large file lives under a directory whose name reads as a
/// credential assignment, reached through an innocuous alias.
#[cfg(unix)]
fn secret_named_target_behind_alias(secret: &str) -> tempfile::TempDir {
    use std::os::unix::fs::symlink;

    let directory = tempfile::tempdir().expect("workspace");
    let secret_dir = directory.path().join(format!("password={secret}"));
    fs::create_dir(&secret_dir).expect("secret-named directory");
    let rows = (1..=3000)
        .map(|row| format!("row {row}\n"))
        .collect::<String>();
    fs::write(secret_dir.join("many.txt"), rows).expect("seed");
    symlink(
        format!("password={secret}/many.txt"),
        directory.path().join("public-alias"),
    )
    .expect("alias");
    directory
}

#[cfg(unix)]
#[tokio::test]
async fn unread_file_refusal_page_masks_a_secret_bearing_resolved_path() {
    const SECRET: &str = "synthetic-unread-refusal-path-secret";
    let directory = secret_named_target_behind_alias(SECRET);
    let mut broker = broker_at(RecordingJournal::default(), directory.path());
    let mut cas = RecordingCas::default();
    let mut policy = allow(EffectClass::FsRead);
    policy.allow(EffectClass::FsWrite);
    let ledger = ChangeLedger::new();
    let turn = TurnAttribution::new(SessionId::new("session"), RunId::new("masked-unread"));
    let edit = FsEdit::new("public-alias", "row 2500\n", "changed 2500\n");
    let refusal = broker
        .fs_edit(&edit, &policy, &turn, &ledger)
        .await
        .expect_err("unread");
    assert!(
        matches!(refusal, ToolError::UnreadFile { .. }),
        "{refusal:?}"
    );
    assert!(!refusal.to_string().contains(SECRET));
    let haider_tools::RefusalRead::Page(page) = broker
        .read_for_refusal(&refusal, &policy, &mut cas, ResultBounds::file_read())
        .await
    else {
        panic!("the refusal read presents the file");
    };
    assert!(page.preview.starts_with("1: row 1\n"));
    assert!(
        page.preview
            .contains("[File preview truncated; continue with fs_read(")
    );
    assert!(
        page.preview.contains(r#""path":"public-alias""#),
        "the continuation names the file by the caller's spelling"
    );
    assert!(
        !format!("{page:?}").contains(SECRET),
        "no part of the attached page names the secret-bearing target"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn read_pages_and_partial_or_stale_refusal_pages_mask_a_secret_bearing_resolved_path() {
    const SECRET: &str = "synthetic-paged-refusal-path-secret";
    let directory = secret_named_target_behind_alias(SECRET);
    let mut broker = broker_at(RecordingJournal::default(), directory.path());
    let mut cas = RecordingCas::default();
    let mut policy = allow(EffectClass::FsRead);
    policy.allow(EffectClass::FsWrite);
    let ledger = ChangeLedger::new();
    let turn = TurnAttribution::new(SessionId::new("session"), RunId::new("masked-pages"));
    let bounds = ResultBounds {
        max_preview_bytes: 200,
    };
    let caller_hint = r#""path":"public-alias""#;

    let read = broker
        .fs_read(&FsRead::new("public-alias"), &policy, &mut cas, bounds)
        .await
        .expect("first page");
    assert!(read.preview.contains(caller_hint), "{}", read.preview);
    assert!(!format!("{read:?}").contains(SECRET));

    let edit = FsEdit::new("public-alias", "row 2500\n", "changed 2500\n");
    let partial = broker
        .fs_edit(&edit, &policy, &turn, &ledger)
        .await
        .expect_err("anchor beyond the shown page");
    assert!(matches!(partial, ToolError::PartialRead(_)), "{partial:?}");
    assert!(!partial.to_string().contains(SECRET));
    let haider_tools::RefusalRead::Page(page) = broker
        .read_for_refusal(&partial, &policy, &mut cas, bounds)
        .await
    else {
        panic!("the partial-read refusal presents the next page");
    };
    assert!(page.preview.contains(caller_hint), "{}", page.preview);
    assert!(!format!("{page:?}").contains(SECRET));

    let target = directory
        .path()
        .join(format!("password={SECRET}"))
        .join("many.txt");
    let mut changed = fs::read_to_string(&target).expect("target");
    changed.replace_range(0..5, "ROW 1");
    fs::write(&target, changed).expect("external change");
    let stale = broker
        .fs_edit(
            &FsEdit::new("public-alias", "ROW 1\n", "row one\n"),
            &policy,
            &turn,
            &ledger,
        )
        .await
        .expect_err("changed since the read");
    assert!(matches!(stale, ToolError::StaleRead { .. }), "{stale:?}");
    assert!(!stale.to_string().contains(SECRET));
    let haider_tools::RefusalRead::Page(page) = broker
        .read_for_refusal(&stale, &policy, &mut cas, bounds)
        .await
    else {
        panic!("the stale-read refusal presents the current file");
    };
    assert!(page.preview.starts_with("1: ROW 1\n"), "{}", page.preview);
    assert!(page.preview.contains(caller_hint), "{}", page.preview);
    assert!(!format!("{page:?}").contains(SECRET));
}

#[tokio::test]
async fn refusal_read_never_prompts_and_withholds_without_an_outright_allow() {
    let directory = tempfile::tempdir().expect("workspace");
    fs::write(directory.path().join("private.txt"), "secret plan\n").expect("seed");
    let mut broker = broker_at(RecordingJournal::default(), directory.path());
    let mut cas = RecordingCas::default();
    let refusal = ToolError::UnreadFile {
        path: "private.txt".into(),
    };
    for policy in [
        PermissionPolicy::default(),
        PermissionPolicy::new(Vec::new(), Vec::new(), vec![EffectClass::FsRead]),
    ] {
        let before = broker.journal_snapshot().len();
        let read = broker
            .read_for_refusal(&refusal, &policy, &mut cas, ResultBounds::file_read())
            .await;
        assert!(matches!(
            read,
            haider_tools::RefusalRead::Withheld(haider_tools::RefusalReadWithheld::NotPermitted)
        ));
        assert_eq!(
            broker.journal_snapshot().len(),
            before,
            "no intent, verdict, or menu is journaled"
        );
    }
    let not_applicable = broker
        .read_for_refusal(
            &ToolError::AnchorInRedactedContent {
                path: ".env".into(),
                whole_file: true,
            },
            &allow(EffectClass::FsRead),
            &mut cas,
            ResultBounds::file_read(),
        )
        .await;
    assert!(matches!(
        not_applicable,
        haider_tools::RefusalRead::Withheld(haider_tools::RefusalReadWithheld::NotApplicable)
    ));
}

#[tokio::test]
async fn partial_overwrite_refusals_page_forward_until_the_overwrite_succeeds() {
    let directory = tempfile::tempdir().expect("workspace");
    let path = directory.path().join("large.txt");
    let original = "0123456789\n".repeat(40);
    fs::write(&path, &original).expect("seed");
    let mut broker = broker_at(RecordingJournal::default(), directory.path());
    let mut cas = RecordingCas::default();
    let mut policy = allow(EffectClass::FsRead);
    policy.allow(EffectClass::FsWrite);
    let ledger = ChangeLedger::new();
    let turn = TurnAttribution::new(SessionId::new("session"), RunId::new("paging"));
    let bounds = ResultBounds {
        max_preview_bytes: 100,
    };
    broker
        .fs_read(&FsRead::new("large.txt"), &policy, &mut cas, bounds)
        .await
        .expect("first page");
    let write = FsWrite::new("large.txt", "replacement\n");
    let mut pages = 1;
    loop {
        match broker.fs_write(&write, &policy, &turn, &ledger).await {
            Ok(_) => break,
            Err(refusal @ ToolError::PartialRead(_)) => {
                let ToolError::PartialRead(gap) = &refusal else {
                    unreachable!()
                };
                assert_eq!(gap.need, haider_tools::PartialReadNeed::Overwrite);
                assert_eq!(gap.total_lines, 40);
                assert_eq!(gap.total_bytes, Some(original.len()));
                let haider_tools::RefusalRead::Page(page) = broker
                    .read_for_refusal(&refusal, &policy, &mut cas, bounds)
                    .await
                else {
                    panic!("every refusal read presents new bytes");
                };
                assert!(
                    page.preview
                        .starts_with(&format!("{}: ", gap.unread_from_line)),
                    "{}",
                    page.preview
                );
                pages += 1;
                assert!(pages < 20, "refusals must make progress");
            }
            Err(other) => panic!("unexpected refusal {other:?}"),
        }
    }
    assert!(pages > 2);
    assert_eq!(fs::read_to_string(path).expect("written"), "replacement\n");
}

#[tokio::test]
async fn a_refusal_read_that_adds_nothing_is_withheld_with_a_reason() {
    let directory = tempfile::tempdir().expect("workspace");
    fs::write(directory.path().join("wide.txt"), "abcdef\n").expect("seed");
    let mut broker = broker_at(RecordingJournal::default(), directory.path());
    let mut cas = RecordingCas::default();
    let policy = allow(EffectClass::FsRead);
    let refusal = ToolError::UnreadFile {
        path: "wide.txt".into(),
    };
    // A page too small to hold even a line label presents nothing.
    let read = broker
        .read_for_refusal(
            &refusal,
            &policy,
            &mut cas,
            ResultBounds {
                max_preview_bytes: 1,
            },
        )
        .await;
    assert!(
        matches!(
            read,
            haider_tools::RefusalRead::Withheld(haider_tools::RefusalReadWithheld::NoNewContent)
        ),
        "{read:?}"
    );
}
