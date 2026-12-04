#![cfg(unix)]
#![allow(clippy::expect_used)]

use async_trait::async_trait;
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use haider_protocol::EventPayload;
use haider_protocol::effect::{
    AuthorizationSource, AuthorizationVerdict, EffectClass, EffectOutcome, EffectPhase,
    WorkspaceMutation,
};
use haider_protocol::ids::{ArtifactRef, EffectId, SessionId};
use haider_protocol::item::{ItemDelta, ToolStatus};
use haider_tools::{
    BuiltinResult, CasSink, CommandOutputSink, ComposerSubmission, EffectBroker, JournalSink,
    PROCESS_ADAPTER_INPUT_BYTES, PROCESS_OUTPUT_CHUNK_BYTES, PermissionPolicy, ProcessBounds,
    ProcessControl, ProcessExec, ProcessLifecycleEvent, ProcessOutputChunk, REDACTED_ENV_VALUE,
    ShellSession, ToolError, ToolResult, workspace_state_digest,
};
use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::Notify;

#[derive(Debug, Default)]
struct SharedJournal {
    payloads: Arc<Mutex<Vec<EventPayload>>>,
    changed: Arc<Notify>,
}

struct GatedOutcomeJournal {
    inner: SharedJournal,
    entered: Arc<Notify>,
    release: Arc<Notify>,
}

#[async_trait]
impl JournalSink for GatedOutcomeJournal {
    async fn append(&mut self, payload: EventPayload) -> ToolResult<()> {
        if matches!(&payload, EventPayload::Effect(EffectPhase::Outcome { .. })) {
            self.entered.notify_one();
            self.release.notified().await;
        }
        self.inner.append(payload).await
    }
}

struct SwapCwdJournal {
    target: std::path::PathBuf,
    anchored: std::path::PathBuf,
    replacement: std::path::PathBuf,
    swapped: bool,
}

#[async_trait]
impl JournalSink for SwapCwdJournal {
    async fn append(&mut self, payload: EventPayload) -> ToolResult<()> {
        if !self.swapped
            && matches!(
                payload,
                EventPayload::Effect(EffectPhase::Authorized {
                    verdict: AuthorizationVerdict::Allow,
                    ..
                })
            )
        {
            std::fs::rename(&self.target, &self.anchored).map_err(|error| ToolError::Runtime {
                message: format!("move authorized cwd: {error}"),
            })?;
            std::os::unix::fs::symlink(&self.replacement, &self.target).map_err(|error| {
                ToolError::Runtime {
                    message: format!("replace authorized cwd: {error}"),
                }
            })?;
            self.swapped = true;
        }
        Ok(())
    }
}

impl SharedJournal {
    fn observer(&self) -> Arc<Mutex<Vec<EventPayload>>> {
        Arc::clone(&self.payloads)
    }

    fn notifier(&self) -> Arc<Notify> {
        Arc::clone(&self.changed)
    }
}

#[async_trait]
impl JournalSink for SharedJournal {
    async fn append(&mut self, payload: EventPayload) -> ToolResult<()> {
        let terminal = matches!(&payload, EventPayload::Effect(EffectPhase::Outcome { .. }));
        self.payloads
            .lock()
            .map_err(|_| ToolError::journal("recording journal lock poisoned"))?
            .push(payload);
        if terminal {
            self.changed.notify_one();
        }
        Ok(())
    }
}

#[derive(Debug, Default)]
struct RecordingCas {
    bytes: Arc<Mutex<Vec<Vec<u8>>>>,
}

impl RecordingCas {
    fn observer(&self) -> Arc<Mutex<Vec<Vec<u8>>>> {
        Arc::clone(&self.bytes)
    }
}

#[async_trait]
impl CasSink for RecordingCas {
    async fn put(&mut self, bytes: &[u8]) -> ToolResult<ArtifactRef> {
        self.bytes
            .lock()
            .map_err(|_| ToolError::cas("recording CAS lock poisoned"))?
            .push(bytes.to_vec());
        Ok(ArtifactRef::new(format!("blake3:{}", blake3::hash(bytes))))
    }

    async fn put_file(&mut self, path: &Path) -> ToolResult<ArtifactRef> {
        let bytes = std::fs::read(path)
            .map_err(|error| ToolError::cas(format!("read recording CAS source: {error}")))?;
        self.put(&bytes).await
    }
}

#[derive(Debug, Default)]
struct FailingCas;

#[async_trait]
impl CasSink for FailingCas {
    async fn put(&mut self, _bytes: &[u8]) -> ToolResult<ArtifactRef> {
        Err(ToolError::cas("injected CAS failure"))
    }

    async fn put_file(&mut self, _path: &Path) -> ToolResult<ArtifactRef> {
        Err(ToolError::cas("injected CAS file failure"))
    }
}

#[derive(Debug, Clone)]
struct GatedCas {
    entered: Arc<Notify>,
    release: Arc<Notify>,
    fail: bool,
}

#[async_trait]
impl CasSink for GatedCas {
    async fn put(&mut self, bytes: &[u8]) -> ToolResult<ArtifactRef> {
        Ok(ArtifactRef::new(format!("blake3:{}", blake3::hash(bytes))))
    }

    async fn put_file(&mut self, path: &Path) -> ToolResult<ArtifactRef> {
        self.entered.notify_one();
        self.release.notified().await;
        if self.fail {
            return Err(ToolError::cas("gated CAS failure"));
        }
        let bytes = std::fs::read(path)
            .map_err(|error| ToolError::cas(format!("read gated CAS source: {error}")))?;
        self.put(&bytes).await
    }
}

#[derive(Debug, Default)]
struct RecordingOutput {
    deltas: Arc<Mutex<Vec<ItemDelta>>>,
}

impl RecordingOutput {
    fn observer(&self) -> Arc<Mutex<Vec<ItemDelta>>> {
        Arc::clone(&self.deltas)
    }
}

#[async_trait]
impl CommandOutputSink for RecordingOutput {
    async fn emit(&self, _call_id: &str, delta: ItemDelta) -> ToolResult<()> {
        self.deltas
            .lock()
            .map_err(|_| ToolError::Runtime {
                message: "output observer lock poisoned".into(),
            })?
            .push(delta);
        Ok(())
    }
}

#[derive(Debug, Clone, Default)]
struct FailingOutput {
    attempted: Arc<Notify>,
}

#[async_trait]
impl CommandOutputSink for FailingOutput {
    async fn emit(&self, _call_id: &str, _delta: ItemDelta) -> ToolResult<()> {
        self.attempted.notify_one();
        Err(ToolError::Runtime {
            message: "injected output sink failure".into(),
        })
    }
}

fn broker(root: &Path) -> (EffectBroker, Arc<Mutex<Vec<EventPayload>>>) {
    let journal = SharedJournal::default();
    let observer = journal.observer();
    let broker = EffectBroker::new_at(
        Box::new(journal),
        root,
        SessionId::new("process-session"),
        3,
        1_700_000_000_000,
    )
    .expect("create broker");
    (broker, observer)
}

fn process_policy() -> PermissionPolicy {
    let mut policy = PermissionPolicy::default();
    policy.allow(EffectClass::ProcessExec);
    policy
}

fn run_git(workspace: &Path, args: &[&str]) {
    let status = std::process::Command::new("git")
        .args(args)
        .current_dir(workspace)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .status()
        .expect("run git fixture command");
    assert!(status.success(), "git fixture command failed: {args:?}");
}

fn initialize_git_workspace(workspace: &Path) {
    run_git(workspace, &["init", "-q"]);
    run_git(workspace, &["add", "."]);
    run_git(
        workspace,
        &[
            "-c",
            "user.name=Haider Tests",
            "-c",
            "user.email=haider-tests@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-qm",
            "fixture",
        ],
    );
}

fn phases(observer: &Arc<Mutex<Vec<EventPayload>>>) -> Vec<EffectPhase> {
    observer
        .lock()
        .expect("journal observer")
        .iter()
        .filter_map(|payload| match payload {
            EventPayload::Effect(phase) => Some(phase.clone()),
            _ => None,
        })
        .collect()
}

async fn wait_for_effect_outcome(
    observer: &Arc<Mutex<Vec<EventPayload>>>,
    changed: &Notify,
    expected_effect: &EffectId,
) -> EffectOutcome {
    loop {
        // Construct the waiter before inspecting the journal. `notify_one`
        // retains a permit if the append lands between this inspection and
        // the await, so the terminal fact cannot be lost.
        let notified = changed.notified();
        if let Some(outcome) = phases(observer).into_iter().find_map(|phase| match phase {
            EffectPhase::Outcome {
                effect, outcome, ..
            } if &effect == expected_effect => Some(outcome),
            _ => None,
        }) {
            return outcome;
        }
        notified.await;
    }
}

fn workspace_mutations(observer: &Arc<Mutex<Vec<EventPayload>>>) -> Vec<Option<WorkspaceMutation>> {
    phases(observer)
        .into_iter()
        .filter_map(|phase| match phase {
            EffectPhase::Outcome {
                workspace_mutation, ..
            } => Some(workspace_mutation),
            _ => None,
        })
        .collect()
}

fn output_bytes(deltas: &[ItemDelta]) -> Vec<u8> {
    deltas
        .iter()
        .flat_map(|delta| match delta {
            ItemDelta::CommandOutput { chunk_b64, .. } => {
                BASE64.decode(chunk_b64).expect("valid base64")
            }
            _ => panic!("process sink only receives command output"),
        })
        .collect()
}

/// Regression: the pre/post execution receipt must not read an arbitrarily
/// large workspace file in full before the command can start or complete.
/// The old full-content snapshot leaves this test before process spawn while
/// reading the sparse tebibyte fixture, exactly like a large `target/` tree.
#[test]
fn process_exec_runs_and_returns_output_with_a_huge_workspace_file() {
    let workspace = tempfile::tempdir().expect("tempdir");
    run_git(workspace.path(), &["init", "-q"]);
    let huge_path = workspace.path().join("huge-sparse.bin");
    let huge_file = fs::File::create(&huge_path).expect("create sparse workspace file");
    huge_file
        .set_len(1024 * 1024 * 1024 * 1024)
        .expect("size sparse workspace file");
    drop(huge_file);

    let (digest_sender, digest_receiver) = std::sync::mpsc::channel();
    let snapshot_root = workspace.path().to_path_buf();
    std::thread::spawn(move || {
        let _ = digest_sender.send(workspace_state_digest(&snapshot_root));
    });
    let digest = digest_receiver
        .recv_timeout(Duration::from_secs(5))
        .expect("workspace receipt must not read a huge file in full");
    assert!(digest.starts_with("blake3:"));
    assert!(
        digest.contains("reason=content_limit")
            || digest.contains("reason=wall_time_limit")
            || digest.contains("reason=redacted_material"),
        "large-file receipt must expose the first hard bound reached: {digest}"
    );

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");
    runtime.block_on(async {
        let (mut broker, _journal) = broker(workspace.path());
        let output = RecordingOutput::default();
        let observer = output.observer();
        let execution = tokio::time::timeout(
            Duration::from_secs(5),
            broker.process_exec(
                &ProcessExec::new("large-workspace", "printf 'scan-complete\\n'"),
                &process_policy(),
                RecordingCas::default(),
                output,
                ProcessBounds::default(),
            ),
        )
        .await
        .expect("large workspace must not block process spawn")
        .expect("process starts");
        let result = tokio::time::timeout(Duration::from_secs(5), execution.wait())
            .await
            .expect("large workspace must not block process completion")
            .expect("process completes");

        assert_eq!(result.status, ToolStatus::Completed);
        assert_eq!(result.exit_code, Some(0));
        assert_eq!(
            output_bytes(&observer.lock().expect("output observer")),
            b"scan-complete\n"
        );
        broker.close().await.expect("broker closes");
    });
}

#[test]
fn process_exec_repository_without_a_git_binary_still_detects_source_mutation() {
    const CHILD: &str = "HAIDER_PROCESS_RECEIPT_NO_GIT_CHILD";
    if std::env::var(CHILD).as_deref() != Ok("1") {
        let status = std::process::Command::new(std::env::current_exe().expect("test executable"))
            .args([
                "--exact",
                "process_exec_repository_without_a_git_binary_still_detects_source_mutation",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env("PATH", "/definitely/no/git/here")
            .status()
            .expect("run no-git child");
        assert!(status.success(), "no-git child must pass");
        return;
    }

    let workspace = tempfile::tempdir().expect("tempdir");
    fs::create_dir(workspace.path().join(".git")).expect("repository marker");
    fs::write(workspace.path().join("source.rs"), "before").expect("seed source");
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");
    runtime.block_on(async {
        let (mut broker, journal) = broker(workspace.path());
        broker
            .process_exec(
                &ProcessExec::new("no-git-source", "printf after > source.rs"),
                &process_policy(),
                RecordingCas::default(),
                RecordingOutput::default(),
                ProcessBounds::default(),
            )
            .await
            .expect("process starts without git")
            .wait()
            .await
            .expect("process completes without git");

        assert!(
            workspace_mutations(&journal)
                .into_iter()
                .next()
                .flatten()
                .is_some(),
            "repository walk fallback must detect the source mutation"
        );
        assert_eq!(
            fs::read_to_string(workspace.path().join("source.rs")).expect("read source"),
            "after"
        );
        broker.close().await.expect("broker closes");
    });
}

#[tokio::test]
async fn process_exec_streams_exact_bytes_freezes_overflow_and_journals_four_phases() {
    let workspace = tempfile::tempdir().expect("tempdir");
    let (mut broker, journal) = broker(workspace.path());
    let cas = RecordingCas::default();
    let cas_observer = cas.observer();
    let output = RecordingOutput::default();
    let output_observer = output.observer();
    let execution = broker
        .process_exec(
            &ProcessExec::new("bytes", "printf '\\377abc'"),
            &process_policy(),
            cas,
            output,
            ProcessBounds {
                max_inline_bytes: 2,
                ..ProcessBounds::default()
            },
        )
        .await
        .expect("process starts");
    let result = execution.wait().await.expect("process completes");

    assert_eq!(result.status, ToolStatus::Completed);
    assert_eq!(result.exit_code, Some(0));
    assert_eq!(result.output_bytes, 4);
    assert_eq!(
        result.output_sha256,
        haider_protocol::tool::ToolTruncation::from_bytes(&[0xff, b'a', b'b', b'c'], 0).sha256,
        "hash original bytes before lossy UTF-8 conversion",
    );
    assert_eq!(
        result.transcript_digest,
        format!(
            "blake3:{}",
            blake3::hash(&[0xff, b'a', b'b', b'c']).to_hex()
        )
    );
    assert_eq!(
        result.inline_output.len(),
        1,
        "adapter tail retains exact bytes"
    );
    assert!(result.artifact.is_some());
    assert_eq!(
        output_bytes(&output_observer.lock().expect("output observer")),
        [0xff, b'a', b'b', b'c']
    );

    {
        let artifacts = cas_observer.lock().expect("CAS observer");
        assert_eq!(artifacts.len(), 1);
        let frozen: Vec<ProcessOutputChunk> =
            serde_json::from_slice(&artifacts[0]).expect("frozen byte transcript");
        let frozen_bytes: Vec<_> = frozen
            .iter()
            .flat_map(|chunk| BASE64.decode(&chunk.chunk_b64).expect("base64"))
            .collect();
        assert_eq!(frozen_bytes, [0xff, b'a', b'b', b'c']);
    }

    let phases = phases(&journal);
    assert_eq!(phases.len(), 4);
    assert!(matches!(phases[0], EffectPhase::Intent(_)));
    assert!(matches!(
        phases[1],
        EffectPhase::Authorized {
            verdict: AuthorizationVerdict::Allow,
            ..
        }
    ));
    assert!(matches!(phases[2], EffectPhase::Dispatched { .. }));
    assert!(matches!(
        phases[3],
        EffectPhase::Outcome {
            outcome: EffectOutcome::Ok,
            ..
        }
    ));
    broker.close().await.expect("broker closes");
}

#[tokio::test]
async fn toolshape_one_mib_stdout_hashes_original_before_model_truncation() {
    let workspace = tempfile::tempdir().expect("workspace");
    let (mut broker, _) = broker(workspace.path());
    let result = broker
        .process_exec(
            &ProcessExec::new("one-mib", "head -c 1048576 /dev/zero | tr '\\000' x"),
            &process_policy(),
            RecordingCas::default(),
            RecordingOutput::default(),
            ProcessBounds::default(),
        )
        .await
        .expect("start process")
        .wait()
        .await
        .expect("process completes");
    assert_eq!(result.status, ToolStatus::Completed);
    assert_eq!(result.output_bytes, 1024 * 1024);
    assert_eq!(result.source_output_elided_bytes_at_least, 0);
    assert_eq!(
        result.output_sha256,
        "8f990ba0b577b51cf009ea049368c16bbda1b21e1b93be07a824758bb253c39b"
    );
    let retained: Vec<u8> = result
        .inline_output
        .iter()
        .flat_map(|chunk| BASE64.decode(&chunk.chunk_b64).expect("base64"))
        .collect();
    assert_eq!(retained.len(), result.output_bytes);
    assert_eq!(retained, vec![b'x'; retained.len()]);
    assert_eq!(
        result.output_sha256,
        haider_protocol::tool::ToolTruncation::from_bytes(&retained, 0).sha256
    );
    broker.close().await.expect("close broker");
}

#[tokio::test]
async fn overlapping_process_receipts_are_conservatively_unknown_for_both_commands() {
    let workspace = tempfile::tempdir().expect("tempdir");
    fs::write(workspace.path().join("source.rs"), "stable").expect("tracked source");
    initialize_git_workspace(workspace.path());
    let (mut broker, journal) = broker(workspace.path());

    let first = broker
        .process_exec(
            &ProcessExec::new("overlap-first", "sleep 0.2"),
            &process_policy(),
            RecordingCas::default(),
            RecordingOutput::default(),
            ProcessBounds::default(),
        )
        .await
        .expect("first starts");
    let second = broker
        .process_exec(
            &ProcessExec::new("overlap-second", "printf stable >/dev/null"),
            &process_policy(),
            RecordingCas::default(),
            RecordingOutput::default(),
            ProcessBounds::default(),
        )
        .await
        .expect("second starts");
    second.wait().await.expect("second completes");
    first.wait().await.expect("first completes");

    let mutations = workspace_mutations(&journal);
    assert_eq!(mutations.len(), 2);
    assert!(mutations.iter().all(Option::is_some));
    assert!(mutations.iter().flatten().all(|mutation| {
        mutation
            .mutation_digest
            .contains("reason=concurrent_or_interleaved_mutation")
    }));
    broker.close().await.expect("broker closes");
}

#[tokio::test]
async fn output_flood_spills_while_streaming_and_completes() {
    let workspace = tempfile::tempdir().expect("tempdir");
    let (mut broker, _journal) = broker(workspace.path());
    let cas = RecordingCas::default();
    let cas_observer = cas.observer();
    let result = broker
        .process_exec(
            &ProcessExec::new("flood", "/usr/bin/head -c 1048576 /dev/zero"),
            &process_policy(),
            cas,
            RecordingOutput::default(),
            ProcessBounds {
                max_inline_bytes: 1024,
                max_output_bytes: 2 * 1024 * 1024,
                kill_grace: Duration::from_secs(1),
                ..ProcessBounds::default()
            },
        )
        .await
        .expect("flood starts")
        .wait()
        .await
        .expect("flood completes");
    assert_eq!(result.status, ToolStatus::Completed);
    assert_eq!(result.output_bytes, 1_048_576);
    assert_eq!(
        result.transcript_digest,
        format!("blake3:{}", blake3::hash(&vec![0_u8; 1_048_576]).to_hex())
    );
    assert!(!result.inline_output.is_empty());
    assert!(result.artifact.is_some());
    assert!(
        result.transcript_high_water_bytes
            <= 1024 + PROCESS_ADAPTER_INPUT_BYTES + PROCESS_OUTPUT_CHUNK_BYTES,
        "transcript payload high-water {} exceeded cap + one read chunk",
        result.transcript_high_water_bytes
    );
    {
        let artifacts = cas_observer.lock().expect("CAS observer");
        assert_eq!(artifacts.len(), 1);
        assert!(
            artifacts[0].len() > 1024,
            "spill file must grow beyond the in-memory cap"
        );
        let transcript: Vec<ProcessOutputChunk> =
            serde_json::from_slice(&artifacts[0]).expect("streamed transcript");
        assert_eq!(
            transcript
                .iter()
                .map(|chunk| BASE64.decode(&chunk.chunk_b64).expect("base64").len())
                .sum::<usize>(),
            1_048_576
        );
    }
    broker.close().await.expect("broker closes");
}

#[tokio::test]
async fn hard_output_cap_terminates_the_process_group_and_reports_the_ledgered_limit() {
    let workspace = tempfile::tempdir().expect("tempdir");
    let (mut broker, journal) = broker(workspace.path());
    let output = RecordingOutput::default();
    let output_observer = output.observer();
    let cas = RecordingCas::default();
    let cas_observer = cas.observer();
    let result = broker
        .process_exec(
            &ProcessExec::new("output-cap", "/usr/bin/head -c 1048576 /dev/zero"),
            &process_policy(),
            cas,
            output,
            ProcessBounds {
                max_inline_bytes: 2048,
                max_output_bytes: 4096,
                wall_timeout: Duration::from_secs(10),
                kill_grace: Duration::from_millis(10),
            },
        )
        .await
        .expect("process starts")
        .wait()
        .await
        .expect("bounded process result");
    assert_eq!(result.status, ToolStatus::Failed);
    assert_eq!(
        result.limit_reached,
        Some(haider_tools::ProcessLimit::OutputCap)
    );
    assert!(result.output_bytes > 4096);
    assert!(result.output_bytes <= 4096 + PROCESS_OUTPUT_CHUNK_BYTES);
    assert_eq!(
        result.transcript_digest,
        format!(
            "blake3:{}",
            blake3::hash(&vec![0_u8; result.output_bytes]).to_hex()
        )
    );
    assert_eq!(result.max_output_bytes, 4096);
    assert_eq!(
        output_bytes(&output_observer.lock().expect("output observer")).len(),
        result.output_bytes,
        "every byte accepted before termination must stay in the durable stream"
    );
    {
        let artifacts = cas_observer.lock().expect("CAS observer");
        assert_eq!(artifacts.len(), 1);
        let transcript: Vec<ProcessOutputChunk> =
            serde_json::from_slice(&artifacts[0]).expect("raw CAS transcript");
        assert_eq!(
            transcript
                .iter()
                .map(|chunk| BASE64.decode(&chunk.chunk_b64).expect("base64").len())
                .sum::<usize>(),
            result.output_bytes,
            "CAS spill must retain the same raw bytes as the journal deltas"
        );
    }
    assert!(phases(&journal).iter().any(|phase| matches!(
        phase,
        EffectPhase::Intent(intent)
            if intent.summary.contains("timeout=10000ms")
                && intent.summary.contains("output_cap=4096 bytes")
    )));
    assert!(phases(&journal).iter().any(|phase| matches!(
        phase,
        EffectPhase::Outcome {
            outcome: EffectOutcome::Failed { error },
            ..
        } if error.contains("OutputCap")
    )));
    broker.close().await.expect("broker closes");
}

// Process-group teardown runs on the real kernel clock. Paused Tokio time can
// exhaust cleanup confirmation before the kernel has processed SIGKILL.
#[tokio::test]
async fn wall_timeout_terminates_the_process_group_and_reports_the_ledgered_limit() {
    let workspace = tempfile::tempdir().expect("tempdir");
    let descendant_started = workspace.path().join("timeout-descendant-started.log");
    let descendant_survived = workspace.path().join("timeout-descendant-survived.log");
    let (mut broker, journal) = broker(workspace.path());
    let wall_timeout = Duration::from_secs(3);
    let kill_grace = Duration::from_secs(1);
    let execution = broker
        .process_exec(
            &ProcessExec::new(
                "wall-timeout",
                concat!(
                    "trap '' TERM; ",
                    "/usr/bin/perl -e '$SIG{TERM}=q(IGNORE); ",
                    "open $started, q(>), q(timeout-descendant-started.log); ",
                    "print $started getpgrp(); close $started; ",
                    "alarm 60; while (!-e q(release-descendant)) { select undef, undef, undef, 0.01 }; ",
                    "open $survived, q(>), q(timeout-descendant-survived.log); ",
                    "print $survived q(survived); close $survived; sleep 30' & ",
                    "while :; do :; done",
                ),
            ),
            &process_policy(),
            RecordingCas::default(),
            RecordingOutput::default(),
            ProcessBounds {
                max_inline_bytes: 1024,
                max_output_bytes: 4096,
                wall_timeout,
                kill_grace,
            },
        )
        .await
        .expect("process starts");
    let deadline = std::time::Instant::now() + haider_platform::TEST_WAIT_TIMEOUT;
    while std::time::Instant::now() < deadline {
        if fs::read_to_string(&descendant_started).is_ok_and(|value| !value.is_empty()) {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(
        descendant_started.exists(),
        "owned descendant starts before the timeout"
    );
    tokio::time::sleep(wall_timeout).await;
    settle().await;
    tokio::time::sleep(kill_grace).await;
    let result = tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, execution.wait())
        .await
        .expect("bounded process completion")
        .expect("bounded process result");
    assert_eq!(result.status, ToolStatus::Failed);
    assert_eq!(
        result.limit_reached,
        Some(haider_tools::ProcessLimit::WallTimeout)
    );
    assert_eq!(
        result.wall_timeout_ms,
        u64::try_from(wall_timeout.as_millis()).expect("test duration fits")
    );
    assert_descendant_group_swept(&descendant_started);
    fs::write(workspace.path().join("release-descendant"), b"released")
        .expect("release descendant");
    assert!(
        !descendant_survived.exists(),
        "timeout must terminate every member of this invocation's group"
    );
    assert!(phases(&journal).iter().any(|phase| matches!(
        phase,
        EffectPhase::Outcome {
            outcome: EffectOutcome::Failed { error },
            ..
        } if error.contains("WallTimeout")
    )));
    broker.close().await.expect("broker closes");
}

#[tokio::test]
async fn late_cancellation_during_cas_preserves_natural_completion_and_descendant() {
    let workspace = tempfile::tempdir().expect("tempdir");
    let descendant_started = workspace.path().join("cas-descendant-started.log");
    let descendant_survived = workspace.path().join("cas-descendant-survived.log");
    let (mut broker, journal) = broker(workspace.path());
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let execution = broker
        .process_exec(
            &ProcessExec::new(
                "late-cancel-cas",
                concat!(
                    "/usr/bin/perl -e '$pid = fork; if ($pid) { print q(x) x 16384; exit 0 } ",
                    "open $started, q(>), q(cas-descendant-started.log); ",
                    "print $started q(started); close $started; ",
                    "close STDIN; close STDOUT; close STDERR; alarm 60; ",
                    "while (!-e q(release-descendant)) { select undef, undef, undef, 0.01 }; ",
                    "open $survived, q(>), q(cas-descendant-survived.log); ",
                    "print $survived q(survived); close $survived'",
                ),
            ),
            &process_policy(),
            GatedCas {
                entered: Arc::clone(&entered),
                release: Arc::clone(&release),
                fail: false,
            },
            RecordingOutput::default(),
            ProcessBounds {
                max_inline_bytes: 1024,
                kill_grace: Duration::from_millis(1),
                ..ProcessBounds::default()
            },
        )
        .await
        .expect("process starts");
    tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, entered.notified())
        .await
        .expect("CAS ingestion starts");
    assert!(
        !execution.is_live(),
        "a command awaiting final CAS bookkeeping is ineligible for handoff"
    );
    let deadline = std::time::Instant::now() + haider_platform::TEST_WAIT_TIMEOUT;
    while std::time::Instant::now() < deadline {
        if fs::read_to_string(&descendant_started).is_ok_and(|value| !value.is_empty()) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(
        descendant_started.exists(),
        "descendant starts before late cancellation"
    );
    execution.cancel();
    release.notify_one();

    let result = execution
        .wait()
        .await
        .expect("natural completion owns successful CAS ingestion");
    assert_eq!(result.status, ToolStatus::Completed);
    assert!(result.artifact.is_some());
    assert!(
        result
            .lifecycle_events
            .contains(&ProcessLifecycleEvent::NormalCompletionDetached)
    );
    assert!(result.lifecycle_events.iter().all(|event| !matches!(
        event,
        ProcessLifecycleEvent::GroupSweepStarted | ProcessLifecycleEvent::GroupSweepCompleted
    )));
    assert!(phases(&journal).iter().any(|phase| matches!(
        phase,
        EffectPhase::Outcome {
            outcome: EffectOutcome::Ok,
            ..
        }
    )));
    fs::write(workspace.path().join("release-descendant"), b"released")
        .expect("release descendant");
    tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, async {
        while !descendant_survived.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("late cancellation re-entered teardown after natural completion");
    broker.close().await.expect("broker closes");
}

#[tokio::test]
async fn late_cancellation_during_failed_cas_preserves_the_cas_failure() {
    let workspace = tempfile::tempdir().expect("tempdir");
    let (mut broker, journal) = broker(workspace.path());
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let execution = broker
        .process_exec(
            &ProcessExec::new("late-cancel-failed-cas", "/usr/bin/head -c 16384 /dev/zero"),
            &process_policy(),
            GatedCas {
                entered: Arc::clone(&entered),
                release: Arc::clone(&release),
                fail: true,
            },
            RecordingOutput::default(),
            ProcessBounds {
                max_inline_bytes: 1024,
                ..ProcessBounds::default()
            },
        )
        .await
        .expect("process starts");
    tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, entered.notified())
        .await
        .expect("CAS ingestion starts");
    execution.cancel();
    release.notify_one();

    let error = execution
        .wait()
        .await
        .expect_err("late cancellation must not mask the CAS failure");
    assert!(matches!(error, ToolError::Cas { .. }));
    assert!(phases(&journal).iter().any(|phase| matches!(
        phase,
        EffectPhase::Outcome {
            outcome: EffectOutcome::Failed { error },
            ..
        } if error.contains("gated CAS failure")
    )));
    broker.close().await.expect("broker closes");
}

#[tokio::test]
async fn cancellation_wins_over_output_sink_and_cas_failures() {
    let workspace = tempfile::tempdir().expect("tempdir");
    let (mut broker, journal) = broker(workspace.path());
    let output = FailingOutput::default();
    let attempted = Arc::clone(&output.attempted);
    let grace = Duration::from_millis(100);
    let execution = broker
        .process_exec(
            &ProcessExec::new(
                "cancel-errors",
                "trap '' TERM; /usr/bin/head -c 16384 /dev/zero; while :; do :; done",
            ),
            &process_policy(),
            FailingCas,
            output,
            ProcessBounds {
                max_inline_bytes: 1024,
                kill_grace: grace,
                ..ProcessBounds::default()
            },
        )
        .await
        .expect("process starts");
    attempted.notified().await;
    execution.cancel();
    let result = execution
        .wait()
        .await
        .expect("cancellation context masks supervisor errors");
    assert_eq!(result.status, ToolStatus::Cancelled);
    assert!(
        result
            .escalation_note
            .as_deref()
            .is_some_and(|note| note.contains("supervisor error after cancellation"))
    );
    assert!(phases(&journal).iter().any(|phase| matches!(
        phase,
        EffectPhase::Outcome {
            outcome: EffectOutcome::CancelledEscalated { note },
            ..
        } if note.contains("injected")
    )));
    broker
        .close()
        .await
        .expect("non-leaked cancellation closes");
}

/// Lane 967-P1 owner decision: natural leader completion is the foreground
/// ownership boundary. Unlike cancellation, bounds, and explicit teardown, it
/// must not start TERM -> grace -> KILL for a descendant in this invocation's
/// group.
#[tokio::test]
async fn shell_exit_leaves_background_members_of_its_process_group_alone() {
    let workspace = tempfile::tempdir().expect("tempdir");
    let (mut broker, _journal) = broker(workspace.path());
    let output = RecordingOutput::default();
    let output_observer = output.observer();
    let result = broker
        .process_exec(
            &ProcessExec::new(
                "background",
                concat!(
                    "/usr/bin/perl -e '$pid = fork; ",
                    "if ($pid) { while (!-e q(descendant-started.log)) { ",
                    "select undef, undef, undef, 0.01 } print q(leader); exit 0 } ",
                    "open $started, q(>), q(descendant-started.log); print $started q(started); ",
                    "close $started; close STDIN; close STDOUT; close STDERR; alarm 60; ",
                    "while (!-e q(release-descendant)) { select undef, undef, undef, 0.01 }; ",
                    "open $survived, q(>), q(descendant-survived.tmp) or die $!; ",
                    "print $survived q(survived) or die $!; close $survived or die $!; ",
                    "rename q(descendant-survived.tmp), q(descendant-survived.log) or die $!'",
                ),
            ),
            &process_policy(),
            RecordingCas::default(),
            output,
            ProcessBounds {
                max_inline_bytes: 1024,
                kill_grace: Duration::from_secs(1),
                ..ProcessBounds::default()
            },
        )
        .await
        .expect("process starts")
        .wait()
        .await
        .expect("leader completion returns");
    assert_eq!(result.status, ToolStatus::Completed);
    assert_eq!(
        output_bytes(&output_observer.lock().expect("output observer")),
        b"leader"
    );
    assert!(workspace.path().join("descendant-started.log").exists());
    assert!(
        result.lifecycle_events.iter().all(|event| !matches!(
            event,
            ProcessLifecycleEvent::GroupSweepStarted | ProcessLifecycleEvent::GroupSweepCompleted
        )),
        "normal completion must not enter group termination: {:?}",
        result.lifecycle_events
    );
    let event_index = |expected| {
        result
            .lifecycle_events
            .iter()
            .position(|event| event == &expected)
            .unwrap_or_else(|| panic!("missing lifecycle event {expected:?}"))
    };
    assert!(
        event_index(ProcessLifecycleEvent::LeaderExitObserved)
            < event_index(ProcessLifecycleEvent::LeaderReaped)
    );
    assert!(
        event_index(ProcessLifecycleEvent::LeaderReaped)
            < event_index(ProcessLifecycleEvent::NormalCompletionDetached)
    );
    assert!(
        event_index(ProcessLifecycleEvent::NormalCompletionDetached)
            < event_index(ProcessLifecycleEvent::RegistryRemoved)
    );
    fs::write(workspace.path().join("release-descendant"), b"released")
        .expect("release descendant after normal completion");
    tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, async {
        while !workspace.path().join("descendant-survived.log").exists() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("unmanaged descendant completes its write");
    assert_eq!(
        fs::read_to_string(workspace.path().join("descendant-survived.log"))
            .expect("unmanaged descendant survives normal leader completion"),
        "survived"
    );
    broker.close().await.expect("broker closes");
}

#[tokio::test]
async fn process_digest_is_exactly_command_canonical_cwd_and_sorted_env_allowlist() {
    let workspace = tempfile::tempdir().expect("tempdir");
    let (mut broker, _journal) = broker(workspace.path());
    let operation = ProcessExec::new("not-digested", "printf ok")
        .with_cwd(".")
        .with_env_allowlist(vec!["ZED".into(), "ALPHA".into(), "ZED".into()]);
    let intent = broker.normalize(&operation).await.expect("normalize");
    let canonical_cwd = std::fs::canonicalize(workspace.path()).expect("canonical workspace");
    let canonical = serde_json::to_vec(&serde_json::json!({
        "command": "printf ok",
        "cwd": canonical_cwd.to_str().expect("UTF-8 test path"),
        "env_allowlist": ["ALPHA", "ZED"],
    }))
    .expect("canonical JSON");
    assert_eq!(
        intent.args_digest,
        format!("blake3:{}", blake3::hash(&canonical))
    );

    let another_call = ProcessExec {
        call_id: "another-id".into(),
        ..operation
    };
    let another = broker
        .normalize(&another_call)
        .await
        .expect("normalize another call id");
    assert_eq!(
        another.args_digest, intent.args_digest,
        "call_id is correlation identity, not an execution argument"
    );
    broker.close().await.expect("broker closes");
}

#[tokio::test]
async fn cwd_identity_change_after_authorization_is_refused_before_spawn() {
    let workspace = tempfile::tempdir().expect("workspace");
    let outside = tempfile::tempdir().expect("outside");
    let target = workspace.path().join("target");
    let anchored = workspace.path().join("authorized-original");
    std::fs::create_dir(&target).expect("target cwd");
    let journal = SwapCwdJournal {
        target: target.clone(),
        anchored: anchored.clone(),
        replacement: outside.path().to_path_buf(),
        swapped: false,
    };
    let mut broker = EffectBroker::new_at(
        Box::new(journal),
        workspace.path(),
        SessionId::new("cwd-race"),
        1,
        1_700_000_000_000,
    )
    .expect("broker");
    let error = broker
        .process_exec(
            &ProcessExec::new("cwd-race", "printf spawned > marker").with_cwd("target"),
            &process_policy(),
            RecordingCas::default(),
            RecordingOutput::default(),
            ProcessBounds::default(),
        )
        .await
        .expect_err("changed cwd identity is rejected");
    assert!(matches!(error, ToolError::PathChanged { .. }));
    assert!(!anchored.join("marker").exists());
    assert!(!outside.path().join("marker").exists());
    broker.close().await.expect("broker closes");
}

#[tokio::test]
async fn same_inode_cwd_moved_outside_and_symlinked_back_is_refused_before_spawn() {
    let workspace = tempfile::tempdir().expect("workspace");
    let outside = tempfile::tempdir().expect("outside");
    let target = workspace.path().join("target");
    let moved = outside.path().join("moved-authorized-cwd");
    std::fs::create_dir(&target).expect("target cwd");
    let journal = SwapCwdJournal {
        target: target.clone(),
        anchored: moved.clone(),
        replacement: moved.clone(),
        swapped: false,
    };
    let mut broker = EffectBroker::new_at(
        Box::new(journal),
        workspace.path(),
        SessionId::new("cwd-same-inode-race"),
        1,
        1_700_000_000_000,
    )
    .expect("broker");
    let error = broker
        .process_exec(
            &ProcessExec::new("cwd-same-inode-race", "printf spawned > marker").with_cwd("target"),
            &process_policy(),
            RecordingCas::default(),
            RecordingOutput::default(),
            ProcessBounds::default(),
        )
        .await
        .expect_err("same-inode cwd relocation is rejected");
    assert!(matches!(error, ToolError::PathChanged { .. }));
    assert!(!moved.join("marker").exists());
    broker.close().await.expect("broker closes");
}

#[tokio::test]
async fn stdin_process_control_is_a_second_effect_bound_to_the_live_execution() {
    let workspace = tempfile::tempdir().expect("tempdir");
    let (mut broker, journal) = broker(workspace.path());
    let output = RecordingOutput::default();
    let output_observer = output.observer();
    let execution = broker
        .process_exec(
            &ProcessExec::new("interactive", "read line; printf '%s' \"$line\""),
            &process_policy(),
            RecordingCas::default(),
            output,
            ProcessBounds::default(),
        )
        .await
        .expect("process starts");
    let original_effect = execution.effect().clone();
    let controlled = broker
        .process_control(
            &ProcessControl::stdin_write("interactive", b"hello\n".to_vec()),
            &process_policy(),
        )
        .await
        .expect("stdin control");
    assert_eq!(controlled.original_effect, original_effect);
    let result = execution.wait().await.expect("process completes");
    assert_eq!(result.status, ToolStatus::Completed);
    assert_eq!(
        output_bytes(&output_observer.lock().expect("output observer")),
        b"hello"
    );

    let phases = phases(&journal);
    assert_eq!(phases.len(), 8);
    let first_effect = match &phases[0] {
        EffectPhase::Intent(intent) => intent.effect.clone(),
        phase => panic!("expected first intent, got {phase:?}"),
    };
    let control_effect = match &phases[3] {
        EffectPhase::Intent(intent) => intent.effect.clone(),
        phase => panic!("expected control intent, got {phase:?}"),
    };
    assert_eq!(first_effect, original_effect);
    assert_ne!(control_effect, original_effect);
    assert!(matches!(phases[6], EffectPhase::Outcome { .. }));
    assert!(matches!(phases[7], EffectPhase::Outcome { .. }));
    broker.close().await.expect("broker closes");
}

#[tokio::test]
async fn cancellation_waits_for_grace_then_kills_the_group_and_is_not_a_failure() {
    let workspace = tempfile::tempdir().expect("tempdir");
    let mut unrelated = std::process::Command::new("/bin/sh")
        .args(["-c", "sleep 10"])
        .spawn()
        .expect("spawn unrelated process outside the invocation group");
    let (mut broker, journal) = broker(workspace.path());
    let grace = Duration::from_millis(200);
    let output = RecordingOutput::default();
    let output_observer = output.observer();
    let execution = broker
        .process_exec(
            &ProcessExec::new(
                "stubborn",
                "trap '' TERM; printf ready; while :; do :; done",
            ),
            &process_policy(),
            RecordingCas::default(),
            output,
            ProcessBounds {
                max_inline_bytes: 1024,
                kill_grace: grace,
                ..ProcessBounds::default()
            },
        )
        .await
        .expect("process starts");
    while output_observer.lock().expect("output observer").is_empty() {
        tokio::task::yield_now().await;
    }
    execution.cancel();
    tokio::time::sleep(grace / 2).await;
    assert!(
        phases(&journal)
            .iter()
            .all(|phase| !matches!(phase, EffectPhase::Outcome { .. })),
        "the original effect stays dispatched until supervised termination"
    );
    let result = tokio::time::timeout(Duration::from_secs(5), execution.wait())
        .await
        .expect("cancellation finishes after the grace window")
        .expect("cancelled result");
    assert_eq!(result.status, ToolStatus::Cancelled);
    assert!(
        result
            .lifecycle_events
            .contains(&ProcessLifecycleEvent::GroupSweepCompleted),
        "cancellation did not complete its group sweep: {result:?}"
    );
    assert!(
        result.escalation_note.is_none(),
        "cancellation reported a sweep fault: {result:?}"
    );
    assert!(
        unrelated
            .try_wait()
            .expect("probe unrelated process")
            .is_none(),
        "cancellation sweep escaped this invocation's process group"
    );
    unrelated.kill().expect("clean up unrelated process");
    unrelated.wait().expect("reap unrelated process");

    let phases = phases(&journal);
    assert_eq!(phases.len(), 4);
    assert!(
        is_cancelled_outcome(&phases[3]),
        "supervised termination is journaled as a cancellation, got {:?}",
        phases[3]
    );
    broker.close().await.expect("broker closes");
}

/// Lane 967-P1 safety half: orderly broker teardown still owns every live
/// foreground invocation and must sweep its whole process group.
#[tokio::test]
async fn broker_teardown_sweeps_a_live_process_group() {
    let workspace = tempfile::tempdir().expect("tempdir");
    let descendant_started = workspace.path().join("teardown-descendant-started.log");
    let descendant_survived = workspace.path().join("teardown-descendant-survived.log");
    let (mut broker, _journal) = broker(workspace.path());
    let execution = broker
        .process_exec(
            &ProcessExec::new(
                "teardown",
                concat!(
                    "trap '' TERM; ",
                    "/usr/bin/perl -e '$SIG{TERM}=q(IGNORE); ",
                    "open $started, q(>), q(teardown-descendant-started.log); ",
                    "print $started getpgrp(); close $started; ",
                    "alarm 60; while (!-e q(release-descendant)) { select undef, undef, undef, 0.01 }; ",
                    "open $survived, q(>), q(teardown-descendant-survived.log); ",
                    "print $survived q(survived); close $survived; sleep 30' & ",
                    "while :; do sleep 1; done",
                ),
            ),
            &process_policy(),
            RecordingCas::default(),
            RecordingOutput::default(),
            ProcessBounds {
                kill_grace: Duration::from_millis(100),
                ..ProcessBounds::default()
            },
        )
        .await
        .expect("process starts");
    let deadline = std::time::Instant::now() + haider_platform::TEST_WAIT_TIMEOUT;
    while std::time::Instant::now() < deadline {
        if fs::read_to_string(&descendant_started).is_ok_and(|value| !value.is_empty()) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(
        descendant_started.exists(),
        "owned descendant starts before broker teardown"
    );

    broker.close().await.expect("broker teardown completes");
    let result = execution.wait().await.expect("teardown process result");
    assert_eq!(result.status, ToolStatus::Cancelled);
    assert!(
        result
            .lifecycle_events
            .contains(&ProcessLifecycleEvent::GroupSweepStarted),
        "broker teardown did not start a group sweep: {:?}",
        result.lifecycle_events
    );
    assert!(
        result
            .lifecycle_events
            .contains(&ProcessLifecycleEvent::GroupSweepCompleted),
        "broker teardown did not complete a group sweep: {:?}",
        result.lifecycle_events
    );
    assert_descendant_group_swept(&descendant_started);
    fs::write(workspace.path().join("release-descendant"), b"released")
        .expect("release descendant");
    assert!(
        !descendant_survived.exists(),
        "broker teardown left a descendant alive outside the sandbox boundary"
    );
}

/// W4a2 cancellation hand-off mutation sentinel.
///
/// MUTATION CHECK: remove the `send_replace(true)` in
/// `ProcessExecution::drop`. The finite Perl alarm or its derived wall limit
/// then terminalizes with a non-cancelled outcome, which this test rejects.
/// Verified by revert in W4a2 and retainfix.
#[tokio::test]
async fn dropping_process_execution_cancels_and_kills_the_child_group() {
    const COMMAND_ALARM_MS: u64 = 1_000;
    const KILL_GRACE_MS: u64 = 10;
    const PIPE_DRAIN_GRACE_MS: u64 = KILL_GRACE_MS;
    // Registry #94: the outer process budget sums the finite command alarm,
    // TERM -> KILL grace, and the post-sweep pipe-drain grace exactly:
    // 1,000 ms + 10 ms + 10 ms = 1,020 ms.
    const TEST_WALL_TIMEOUT: Duration =
        Duration::from_millis(COMMAND_ALARM_MS + KILL_GRACE_MS + PIPE_DRAIN_GRACE_MS);

    let workspace = tempfile::tempdir().expect("tempdir");
    let journal = SharedJournal::default();
    let journal_observer = journal.observer();
    let journal_changed = journal.notifier();
    let mut broker = EffectBroker::new_at(
        Box::new(journal),
        workspace.path(),
        SessionId::new("process-session"),
        3,
        1_700_000_000_000,
    )
    .expect("create broker");
    let output = RecordingOutput::default();
    let output_observer = output.observer();
    let execution = broker
        .process_exec(
            &ProcessExec::new(
                "drop-cancel",
                "exec /usr/bin/perl -MPOSIX -e '$|=1; alarm 1; print q(started); POSIX::pause()'",
            ),
            &process_policy(),
            RecordingCas::default(),
            output,
            ProcessBounds {
                wall_timeout: TEST_WALL_TIMEOUT,
                kill_grace: Duration::from_millis(KILL_GRACE_MS),
                ..ProcessBounds::default()
            },
        )
        .await
        .expect("process starts");
    while output_observer.lock().expect("output observer").is_empty() {
        tokio::task::yield_now().await;
    }
    let effect = execution.effect().clone();
    drop(execution);
    let outcome = wait_for_effect_outcome(&journal_observer, &journal_changed, &effect).await;
    assert!(
        matches!(
            outcome,
            EffectOutcome::Cancelled | EffectOutcome::CancelledEscalated { .. }
        ),
        "dropping the execution must terminalize it as cancelled, got {outcome:?}"
    );
    broker.close().await.expect("broker closes");
}

/// Yield enough times for a spawned supervisor to be scheduled and act on a
/// state change. `yield_now` hands the current-thread runtime ONE chance to
/// run other ready tasks; a supervisor that must wake on a watch, issue a
/// signal and arm a timer can legitimately need more than one, and under
/// load it competes with the output-reader tasks. Bounded, so a genuinely
/// stuck supervisor still fails the test rather than hanging.
async fn settle() {
    for _ in 0..64 {
        tokio::task::yield_now().await;
    }
}

/// The legitimate terminal outcomes of a SUPERVISED cancellation.
///
/// These tests cancel a child that installs `trap '' TERM`, so it can only
/// die to SIGKILL after the grace window. That escalation path runs real
/// syscalls (`killpg` probe, `killpg(SIGKILL)`, reap) against a process
/// that is concurrently being torn down by the kernel. SOME mid-teardown
/// observations record a durable escalation note, which turns the outcome
/// into `CancelledEscalated` (process.rs:689-694); others are normalized
/// to plain completion with NO note — sweep-time ESRCH and the
/// zombie-leader EPERM case are treated as "sweep already complete"
/// (`signal_group_for_sweep`, process.rs:1284-1291). So the race decides
/// WHICH path runs, and thereby whether the outcome is `Cancelled` or
/// `CancelledEscalated`. BOTH mean "cancellation won"; the ordering is the
/// nondeterminism the round-2 review caught.
///
/// The set deliberately EXCLUDES `Ok` and `Failed`: if cancellation stops
/// working the process runs to completion or dies some other way, and this
/// predicate — plus the exact `ToolStatus::Cancelled` assertion each test
/// keeps — fails.
fn is_cancelled_outcome(phase: &EffectPhase) -> bool {
    matches!(
        phase,
        EffectPhase::Outcome {
            outcome: EffectOutcome::Cancelled | EffectOutcome::CancelledEscalated { .. },
            ..
        }
    )
}

#[tokio::test]
async fn process_control_kill_is_brokered_and_cancels_the_original_as_an_outcome() {
    let workspace = tempfile::tempdir().expect("tempdir");
    let (mut broker, journal) = broker(workspace.path());
    let grace = Duration::from_millis(100);
    let output = RecordingOutput::default();
    let output_observer = output.observer();
    let execution = broker
        .process_exec(
            &ProcessExec::new(
                "controlled-kill",
                "trap '' TERM; printf ready; while :; do :; done",
            ),
            &process_policy(),
            RecordingCas::default(),
            output,
            ProcessBounds {
                max_inline_bytes: 1024,
                kill_grace: grace,
                ..ProcessBounds::default()
            },
        )
        .await
        .expect("process starts");
    while output_observer.lock().expect("output observer").is_empty() {
        tokio::task::yield_now().await;
    }
    let control = broker
        .process_control(&ProcessControl::kill("controlled-kill"), &process_policy())
        .await
        .expect("kill control is brokered");
    assert_eq!(control.original_effect, execution.effect().clone());
    let result = tokio::time::timeout(Duration::from_secs(5), execution.wait())
        .await
        .expect("process-control cancellation finishes")
        .expect("cancelled result");
    assert_eq!(result.status, ToolStatus::Cancelled);

    let phases = phases(&journal);
    assert_eq!(phases.len(), 8);
    assert_eq!(
        phases
            .iter()
            .filter(|phase| matches!(phase, EffectPhase::Intent(_)))
            .count(),
        2
    );
    assert_eq!(
        phases
            .iter()
            .filter(|phase| matches!(phase, EffectPhase::Authorized { .. }))
            .count(),
        2
    );
    assert_eq!(
        phases
            .iter()
            .filter(|phase| matches!(phase, EffectPhase::Dispatched { .. }))
            .count(),
        2
    );
    assert_eq!(
        phases
            .iter()
            .filter(|phase| matches!(phase, EffectPhase::Outcome { .. }))
            .count(),
        2
    );
    assert!(
        phases.iter().any(|phase| match phase {
            EffectPhase::Outcome { effect, .. } =>
                effect == &control.original_effect && is_cancelled_outcome(phase),
            _ => false,
        }),
        "the brokered kill cancels the ORIGINAL effect, got {phases:?}"
    );
    broker.close().await.expect("broker closes");
}

#[tokio::test]
async fn shell_builtins_do_not_spawn_and_escaped_commands_are_user_preauthorized() {
    let workspace = tempfile::tempdir().expect("tempdir");
    std::fs::create_dir(workspace.path().join("nested")).expect("nested dir");
    let mut shell =
        ShellSession::new(workspace.path(), vec!["HAIDER_TEST_MISSING_ENV".into()]).expect("shell");
    let changed = shell.submit("!cd nested").expect("cd builtin");
    assert!(matches!(
        changed,
        ComposerSubmission::Builtin(BuiltinResult::ChangedDirectory { .. })
    ));
    assert_eq!(
        shell.cwd(),
        std::fs::canonicalize(workspace.path().join("nested")).expect("canonical nested")
    );
    let viewed = shell.submit("!env-view").expect("env builtin");
    let ComposerSubmission::Builtin(BuiltinResult::Environment { entries }) = viewed else {
        panic!("env-view must resolve without a process");
    };
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].name, "HAIDER_TEST_MISSING_ENV");
    assert_eq!(entries[0].value, None);

    let ComposerSubmission::UserProcess(operation) =
        shell.submit("!printf user").expect("shell process")
    else {
        panic!("non-builtin escape must become a user process");
    };
    let (mut broker, journal) = broker(workspace.path());
    let result = broker
        .process_exec_user(
            &operation,
            RecordingCas::default(),
            RecordingOutput::default(),
            ProcessBounds::default(),
        )
        .await
        .expect("user process starts")
        .wait()
        .await
        .expect("user process completes");
    assert_eq!(result.status, ToolStatus::Completed);
    let phases = phases(&journal);
    assert_eq!(phases.len(), 4);
    assert!(matches!(
        phases[1],
        EffectPhase::Authorized {
            verdict: AuthorizationVerdict::PreAuthorized {
                source: AuthorizationSource::UserTyped,
            },
            ..
        }
    ));
    broker.close().await.expect("broker closes");
}

#[test]
fn env_view_redacts_secret_names_and_preserves_non_secret_values() {
    const CHILD: &str = "HAIDER_ENV_VIEW_TEST_CHILD";
    const SECRET: &str = "HAIDER_SHELL_TEST_API_TOKEN";
    const VISIBLE: &str = "HAIDER_SHELL_TEST_REGION";
    const POSTGRES_SECRET: &str = "PGPASSWORD";
    const MYSQL_SECRET: &str = "MYSQL_PWD";
    const LOWERCASE_SECRET: &str = "github_token";
    if std::env::var(CHILD).as_deref() != Ok("1") {
        let status = std::process::Command::new(std::env::current_exe().expect("test executable"))
            .args([
                "--exact",
                "env_view_redacts_secret_names_and_preserves_non_secret_values",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env(SECRET, "do-not-display")
            .env(VISIBLE, "eu-test-1")
            .env(POSTGRES_SECRET, "postgres-secret")
            .env(MYSQL_SECRET, "mysql-secret")
            .env(LOWERCASE_SECRET, "lowercase-secret")
            .env("PATH", "/visible/test/bin")
            .env("HOME", "/visible/test/home")
            .status()
            .expect("spawn isolated env-view test");
        assert!(status.success());
        return;
    }

    let workspace = tempfile::tempdir().expect("tempdir");
    let mut shell = ShellSession::new(
        workspace.path(),
        vec![
            SECRET.into(),
            VISIBLE.into(),
            POSTGRES_SECRET.into(),
            MYSQL_SECRET.into(),
            LOWERCASE_SECRET.into(),
            "PATH".into(),
            "HOME".into(),
        ],
    )
    .expect("shell");
    let ComposerSubmission::Builtin(BuiltinResult::Environment { entries }) =
        shell.submit("!env-view").expect("env-view")
    else {
        panic!("env-view is a builtin");
    };
    let secret = entries
        .iter()
        .find(|entry| entry.name == SECRET)
        .expect("secret entry");
    let visible = entries
        .iter()
        .find(|entry| entry.name == VISIBLE)
        .expect("visible entry");
    assert_eq!(secret.value.as_deref(), Some(REDACTED_ENV_VALUE));
    for name in [POSTGRES_SECRET, MYSQL_SECRET, LOWERCASE_SECRET] {
        let value = entries
            .iter()
            .find(|entry| entry.name == name)
            .and_then(|entry| entry.value.as_deref());
        assert_eq!(value, Some(REDACTED_ENV_VALUE), "{name} must be redacted");
    }
    assert_eq!(visible.value.as_deref(), Some("eu-test-1"));
    assert_eq!(
        entries
            .iter()
            .find(|entry| entry.name == "PATH")
            .and_then(|entry| entry.value.as_deref()),
        Some("/visible/test/bin")
    );
    assert_eq!(
        entries
            .iter()
            .find(|entry| entry.name == "HOME")
            .and_then(|entry| entry.value.as_deref()),
        Some("/visible/test/home")
    );
}

/// Android differs from desktop: normal completion must sweep ordinary descendants
/// while the unreaped leader still pins group identity.
#[cfg(feature = "android-standalone")]
#[tokio::test]
async fn android_normal_exit_sweeps_descendants_before_reap() {
    let workspace = tempfile::tempdir().expect("workspace");
    let (mut broker, journal) = broker(workspace.path());
    let result = broker.process_exec(
        &ProcessExec::new("android-exit", concat!(
            "/bin/sh -c 'trap \"\" TERM; echo ready > ready; sleep 1; echo survived > survived' & ",
            "while [ ! -f ready ]; do sleep 0.01; done; printf android-ok; exit 7"
        )), &process_policy(), RecordingCas::default(), RecordingOutput::default(),
        ProcessBounds { kill_grace: Duration::from_millis(30), ..ProcessBounds::default() },
    ).await.expect("execution").wait().await.expect("swept result");
    assert_eq!(result.exit_code, Some(7));
    assert!(
        !result
            .lifecycle_events
            .contains(&ProcessLifecycleEvent::NormalCompletionDetached)
    );
    let sweep = result
        .lifecycle_events
        .iter()
        .position(|event| *event == ProcessLifecycleEvent::GroupSweepCompleted)
        .expect("sweep");
    let reap = result
        .lifecycle_events
        .iter()
        .position(|event| *event == ProcessLifecycleEvent::LeaderReaped)
        .expect("reap");
    assert!(sweep < reap);
    tokio::time::sleep(Duration::from_millis(1100)).await;
    assert!(!workspace.path().join("survived").exists());
    assert!(phases(&journal).iter().any(|event| matches!(
        event,
        EffectPhase::Authorized {
            verdict: AuthorizationVerdict::Allow,
            ..
        }
    )));
    broker.close().await.expect("close");
}

#[cfg(feature = "android-standalone")]
#[tokio::test]
async fn android_environment_and_reserved_cwd_are_fail_closed() {
    let workspace = tempfile::tempdir().expect("workspace");
    let (mut broker, _) = broker(workspace.path());
    assert!(
        broker
            .normalize(&ProcessExec::new("env", "true").with_env_allowlist(vec!["PATH".into()]))
            .await
            .is_err()
    );
    fs::create_dir(workspace.path().join(".haider-lockdown")).expect("reserved fixture");
    assert!(
        broker
            .normalize(&ProcessExec::new("cwd", "true").with_cwd(".haider-lockdown"))
            .await
            .is_err()
    );
    let output = RecordingOutput::default();
    let observer = output.observer();
    broker
        .process_exec(
            &ProcessExec::new("fixed-env", "printf '%s|%s' \"$HOME\" \"$LANG\""),
            &process_policy(),
            RecordingCas::default(),
            output,
            ProcessBounds::default(),
        )
        .await
        .expect("start")
        .wait()
        .await
        .expect("finish");
    assert_eq!(
        String::from_utf8(output_bytes(&observer.lock().expect("output"))).expect("utf8"),
        format!(
            "{}|C",
            workspace
                .path()
                .canonicalize()
                .expect("canonical")
                .display()
        )
    );
    broker.close().await.expect("close");
}

#[cfg(feature = "android-standalone")]
#[test]
fn android_runtime_teardown_drops_supervisor_and_kills_its_pinned_group() {
    let workspace = tempfile::tempdir().expect("workspace");
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let (mut broker, _) = broker(workspace.path());
    let execution = runtime.block_on(async {
        let execution = broker.process_exec(&ProcessExec::new("android-runtime-drop", concat!(
            "echo $$ > group-pid; /bin/sh -c 'trap \"\" TERM; echo ready > ready; while :; do sleep 1; done' & ",
            "while :; do sleep 1; done"
        )), &process_policy(), RecordingCas::default(), RecordingOutput::default(), ProcessBounds::default())
            .await.expect("start");
        tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, async {
            while !workspace.path().join("ready").exists() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }).await.expect("real descendant ready");
        execution
    });
    // Keep caller and broker alive: only runtime abort drops the supervisor here.
    runtime.shutdown_timeout(Duration::from_secs(1));
    // A fresh driver only reaps the killed Tokio child; it cannot resume the
    // old supervisor or kill its descendant. This also fences zombie removal
    // on macOS, where the group probe includes unreaped members.
    let reaper = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("orphan reaper runtime");
    assert_descendant_group_swept_with_wait(&workspace.path().join("group-pid"), || {
        reaper.block_on(async { tokio::time::sleep(Duration::from_millis(5)).await });
    });
    drop(execution);
    drop(broker);
}

fn assert_descendant_group_swept(started: &Path) {
    assert_descendant_group_swept_with_wait(started, || {
        std::thread::sleep(Duration::from_millis(5));
    });
}

fn assert_descendant_group_swept_with_wait(started: &Path, mut wait: impl FnMut()) {
    let pid = fs::read_to_string(started)
        .expect("descendant group id")
        .trim()
        .parse()
        .expect("numeric group id");
    let cleanup_pid =
        haider_platform::process_id(u32::try_from(pid).ok()).expect("positive descendant group id");
    let watchdog = std::time::Instant::now() + haider_platform::TEST_WAIT_TIMEOUT;
    while haider_tools::probe_group_liveness(pid) != haider_tools::PidLiveness::Dead {
        if std::time::Instant::now() >= watchdog {
            // The fixture must also clean up when a mutation leaves its own
            // group alive. Preserve the failure before releasing that group.
            let _ = haider_platform::signal_process_group_id(
                cleanup_pid,
                haider_platform::ProcessSignal::Kill,
            );
            panic!("owned group {pid} survived teardown; killed for fixture cleanup");
        }
        wait();
    }
}

/// A clock jump beyond the old 60 s wall cannot terminate productive work.
#[tokio::test(start_paused = true)]
async fn autobackground_default_bounds_survive_ninety_seconds_then_detach_once() {
    let workspace = tempfile::tempdir().expect("workspace");
    let (mut broker, journal) = broker(workspace.path());
    let mut execution = broker.process_exec(
        &ProcessExec::new("no-default-wall", "printf 'once\n' >> starts; while [ ! -f finish ]; do sleep 0.01; done; printf done"),
        &process_policy(), RecordingCas::default(), RecordingOutput::default(), ProcessBounds::default(),
    ).await.expect("spawn");
    let deadline = std::time::Instant::now() + haider_platform::TEST_WAIT_TIMEOUT;
    while std::time::Instant::now() < deadline {
        if std::fs::read_to_string(workspace.path().join("starts"))
            .is_ok_and(|starts| starts == "once\n")
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(
        std::fs::read_to_string(workspace.path().join("starts")).expect("original process ready"),
        "once\n"
    );
    settle().await;
    tokio::time::advance(Duration::from_secs(90)).await;
    settle().await;
    assert!(
        tokio::time::timeout(Duration::from_millis(1), execution.observe())
            .await
            .is_err(),
        "old wall must not terminate the command"
    );
    execution.detach().await.expect("transfer");
    broker.close().await.expect("foreground fence released");
    tokio::time::resume();
    std::fs::write(workspace.path().join("finish"), b"done").expect("release");
    let result = tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, execution.wait())
        .await
        .expect("completion")
        .expect("result");
    assert_eq!(result.exit_code, Some(0));
    assert_eq!(result.limit_reached, None);
    assert_eq!(
        std::fs::read_to_string(workspace.path().join("starts")).expect("starts"),
        "once\n"
    );
    let phases = journal.lock().expect("journal");
    assert_eq!(
        phases
            .iter()
            .filter(|p| matches!(p, EventPayload::Effect(EffectPhase::Intent(_))))
            .count(),
        1,
        "authorization/spawn happens once"
    );
    assert_eq!(
        phases
            .iter()
            .filter(|p| matches!(p, EventPayload::Effect(EffectPhase::Outcome { .. })))
            .count(),
        1,
        "one foreground terminal at handoff"
    );
}

/// A detached sink error must sweep the owned group without a caller cancellation.
#[tokio::test]
async fn autobackground_detached_output_failure_awaits_owned_group_teardown() {
    let workspace = tempfile::tempdir().expect("workspace");
    let (mut broker, _) = broker(workspace.path());
    let mut execution = broker
        .process_exec(
            &ProcessExec::new(
                "detached-output-failure",
                concat!(
                    "echo $$ > group-pid; ",
                    "while [ ! -f emit ]; do sleep 0.01; done; printf late-output; ",
                    "while [ ! -f finish ]; do sleep 0.01; done"
                ),
            ),
            &process_policy(),
            RecordingCas::default(),
            FailingOutput::default(),
            ProcessBounds {
                kill_grace: Duration::from_millis(100),
                ..ProcessBounds::default()
            },
        )
        .await
        .expect("spawn");
    let transfer = execution.detach().await;
    let closed = broker.close().await;
    fs::write(workspace.path().join("emit"), b"emit").expect("release detached output");
    let mut completion = Box::pin(execution.wait());
    let observed =
        tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, completion.as_mut()).await;
    let swept_before_cleanup = observed.is_ok();
    // A broken sweep may leave the original command waiting. Let that same
    // command exit, then await its supervisor before any failing assertion.
    fs::write(workspace.path().join("finish"), b"finish").expect("release fixture cleanup");
    let result = match observed {
        Ok(result) => result,
        Err(_) => tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, completion.as_mut())
            .await
            .expect("released command and supervisor finish during cleanup"),
    };
    assert_descendant_group_swept(&workspace.path().join("group-pid"));
    transfer.expect("transfer");
    closed.expect("foreground fence released");
    assert!(
        swept_before_cleanup,
        "detached output failure must await group teardown before fixture cleanup"
    );
    assert!(matches!(
        result,
        Err(ToolError::Runtime { message }) if message.contains("injected output sink failure")
    ));
}

/// Durable transfer owns supervision before the awaited foreground outcome.
#[tokio::test]
async fn autobackground_broker_close_or_drop_during_terminal_write_keeps_same_process() {
    for abandon in [false, true] {
        let workspace = tempfile::tempdir().expect("workspace");
        let journal = SharedJournal::default();
        let phases = journal.observer();
        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let mut broker = EffectBroker::new_at(
            Box::new(GatedOutcomeJournal {
                inner: journal,
                entered: Arc::clone(&entered),
                release: Arc::clone(&release),
            }),
            workspace.path(),
            SessionId::new("transfer-write-session"),
            3,
            1_700_000_000_000,
        )
        .expect("broker");
        let mut execution = broker.process_exec(
            &ProcessExec::new("transfer-write", "printf 'once\n' >> starts; while [ ! -f finish ]; do sleep 0.01; done; printf done"),
            &process_policy(), RecordingCas::default(), RecordingOutput::default(), ProcessBounds::default(),
        ).await.expect("spawn");
        let transfer = tokio::spawn(async move {
            execution.detach().await.expect("transfer");
            execution
        });
        tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, entered.notified())
            .await
            .expect("terminal write gated");
        let close = if abandon {
            drop(broker);
            None
        } else {
            Some(tokio::spawn(async move { broker.close().await }))
        };
        // Let broker cancellation/abandonment run while the write stays gated.
        tokio::time::sleep(Duration::from_millis(50)).await;
        release.notify_one();
        let execution = transfer.await.expect("registration joins");
        if let Some(close) = close {
            tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, close)
                .await
                .expect("foreground close released")
                .expect("close joins")
                .expect("close");
        }
        std::fs::write(workspace.path().join("finish"), b"done").expect("release process");
        let result = tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, execution.wait())
            .await
            .expect("completion")
            .expect("result");
        assert_eq!(result.status, ToolStatus::Completed, "abandon={abandon}");
        assert_eq!(result.exit_code, Some(0));
        assert_eq!(
            std::fs::read_to_string(workspace.path().join("starts")).expect("starts"),
            "once\n"
        );
        assert_eq!(
            phases
                .lock()
                .expect("phases")
                .iter()
                .filter(|payload| matches!(
                    payload,
                    EventPayload::Effect(EffectPhase::Outcome { .. })
                ))
                .count(),
            1
        );
    }
}

/// Preparing ownership must survive a broker before TaskStarted can commit.
#[tokio::test]
async fn autobackground_handoff_preparation_survives_broker_close_or_drop_before_registration() {
    use std::future::Future as _;
    use std::task::{Context, Poll, Waker};

    struct Cleanup {
        pid: i32,
        finish: std::path::PathBuf,
        armed: bool,
    }
    impl Drop for Cleanup {
        fn drop(&mut self) {
            if self.armed {
                let _ = fs::write(&self.finish, b"finish");
                if let Some(pid) = haider_platform::ProcessId::from_raw(self.pid) {
                    let _ = haider_platform::signal_process_group_id(
                        pid,
                        haider_platform::ProcessSignal::Kill,
                    );
                }
            }
        }
    }

    for abandon in [false, true] {
        let workspace = tempfile::tempdir().expect("workspace");
        let (mut broker, phases) = broker(workspace.path());
        let output = RecordingOutput::default();
        let observed_output = output.observer();
        let mut execution = broker
            .process_exec(
                &ProcessExec::new(
                    "preparing-transfer",
                    "printf 'once\\n' >> starts; printf 'before\\n'; while [ ! -f finish ]; do sleep 0.01; done; printf 'after\\n'; exit 7",
                ),
                &process_policy(),
                RecordingCas::default(),
                output,
                ProcessBounds::default(),
            )
            .await
            .expect("spawn");
        let pid = execution.pid();
        let mut cleanup = Cleanup {
            pid,
            finish: workspace.path().join("finish"),
            armed: true,
        };
        execution.begin_handoff();
        let mut closing = if abandon {
            drop(broker);
            None
        } else {
            Some(Box::pin(broker.close()))
        };
        let mut close_result = None;
        let mut closed_before_registration = false;
        if let Some(close) = closing.as_mut() {
            let mut context = Context::from_waker(Waker::noop());
            if let Poll::Ready(result) = close.as_mut().poll(&mut context) {
                closed_before_registration = true;
                close_result = Some(Ok(result));
            }
        }
        // Let an aborted broker finalizer drop before completing registration.
        settle().await;
        let outcomes_before_registration = phases
            .lock()
            .expect("phases")
            .iter()
            .filter(|payload| matches!(payload, EventPayload::Effect(EffectPhase::Outcome { .. })))
            .count();
        let transfer = execution.detach().await;
        if close_result.is_none()
            && let Some(close) = closing.as_mut()
        {
            close_result = Some(
                tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, close.as_mut()).await,
            );
        }
        fs::write(&cleanup.finish, b"finish").expect("release original process");
        let result =
            tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, execution.wait()).await;
        tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, async {
            while haider_tools::probe_group_liveness(pid) != haider_tools::PidLiveness::Dead {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("owned fixture group exits");
        cleanup.armed = false;

        assert!(
            !closed_before_registration,
            "close must await the durable handoff"
        );
        assert_eq!(
            outcomes_before_registration, 0,
            "preparation is not a durable receipt"
        );
        transfer.expect("durable handoff");
        if let Some(result) = close_result {
            result.expect("close released").expect("close");
        }
        let result = result
            .expect("completion")
            .expect("original supervisor result");
        assert_eq!(result.exit_code, Some(7), "abandon={abandon}");
        assert_eq!(result.limit_reached, None);
        assert_eq!(
            fs::read_to_string(workspace.path().join("starts")).expect("starts"),
            "once\n"
        );
        assert_eq!(
            output_bytes(&observed_output.lock().expect("output")),
            b"before\nafter\n".to_vec(),
        );
        assert_eq!(
            phases
                .lock()
                .expect("phases")
                .iter()
                .filter(|payload| matches!(
                    payload,
                    EventPayload::Effect(EffectPhase::Outcome { .. })
                ))
                .count(),
            1,
        );
    }
}
