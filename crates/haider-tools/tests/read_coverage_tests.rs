//! Behavioral read-coverage contract through the public broker API: what a
//! session may change after reading a file with redactions or in pages.
#![allow(clippy::expect_used)]

use haider_protocol::EventPayload;
use haider_protocol::effect::EffectClass;
use haider_protocol::ids::{ArtifactRef, RunId, SessionId};
use haider_tools::{
    CasSink, ChangeLedger, EffectBroker, FsEdit, FsRead, FsWrite, JournalSink, PermissionPolicy,
    ResultBounds, ToolResult, TurnAttribution,
};
use std::fs;
use std::path::Path;

#[derive(Default)]
struct Journal;

#[async_trait::async_trait]
impl JournalSink for Journal {
    async fn append(&mut self, _payload: EventPayload) -> ToolResult<()> {
        Ok(())
    }
    fn supports_checkpoint_batches(&self) -> bool {
        true
    }
    fn supports_checkpoint_artifacts(&self) -> bool {
        true
    }
    async fn put_checkpoint_artifact(&mut self, bytes: &[u8]) -> ToolResult<ArtifactRef> {
        Ok(ArtifactRef::new(format!(
            "blake3:{}",
            blake3::hash(bytes).to_hex()
        )))
    }
    async fn append_checkpointed(
        &mut self,
        _outcome: EventPayload,
        _checkpoint: EventPayload,
    ) -> ToolResult<()> {
        Ok(())
    }
}

#[derive(Default)]
struct Cas;

#[async_trait::async_trait]
impl CasSink for Cas {
    async fn put(&mut self, bytes: &[u8]) -> ToolResult<ArtifactRef> {
        Ok(ArtifactRef::new(format!(
            "blake3:{}",
            blake3::hash(bytes).to_hex()
        )))
    }
    async fn put_file(&mut self, _path: &Path) -> ToolResult<ArtifactRef> {
        Ok(ArtifactRef::new("blake3:unused"))
    }
}

struct Session {
    _directory: tempfile::TempDir,
    root: std::path::PathBuf,
    broker: EffectBroker,
    policy: PermissionPolicy,
    ledger: ChangeLedger,
    turn: TurnAttribution,
}

impl Session {
    fn new(files: &[(&str, &str)]) -> Self {
        let directory = tempfile::tempdir().expect("workspace");
        let root = directory.path().to_path_buf();
        for (name, contents) in files {
            fs::write(root.join(name), contents).expect("seed file");
        }
        let broker = EffectBroker::new_at(
            Box::new(Journal),
            &root,
            SessionId::new("session"),
            1,
            1_700_000_000_000,
        )
        .expect("broker");
        let mut policy = PermissionPolicy::default();
        policy.allow(EffectClass::FsRead);
        policy.allow(EffectClass::FsWrite);
        Self {
            _directory: directory,
            root,
            broker,
            policy,
            ledger: ChangeLedger::new(),
            turn: TurnAttribution::new(SessionId::new("session"), RunId::new("run")),
        }
    }

    async fn read(&mut self, operation: FsRead, max_preview_bytes: usize) -> String {
        self.broker
            .fs_read(
                &operation,
                &self.policy,
                &mut Cas,
                ResultBounds { max_preview_bytes },
            )
            .await
            .expect("read")
            .preview
    }

    async fn edit(&mut self, path: &str, old: &str, new: &str) -> Result<(), String> {
        self.broker
            .fs_edit(
                &FsEdit::new(path, old, new),
                &self.policy,
                &self.turn,
                &self.ledger,
            )
            .await
            .map(|_| ())
            .map_err(|error| error.to_string())
    }

    async fn overwrite(&mut self, path: &str, content: &str) -> Result<(), String> {
        self.broker
            .fs_write(
                &FsWrite::new(path, content),
                &self.policy,
                &self.turn,
                &self.ledger,
            )
            .await
            .map(|_| ())
            .map_err(|error| error.to_string())
    }

    fn contents(&self, path: &str) -> String {
        fs::read_to_string(self.root.join(path)).expect("contents")
    }
}

const SECRET: &str = "sk-liveEXAMPLEexample0123456789";
const FULL_PAGE: usize = 64 * 1024;

#[tokio::test]
async fn a_complete_read_with_a_redacted_span_authorizes_visible_edits_and_overwrite() {
    let original = format!("DEBUG=false\nAPI_KEY={SECRET}\nNAME=demo\n");
    let mut session = Session::new(&[("settings.conf", &original)]);
    let preview = session.read(FsRead::new("settings.conf"), FULL_PAGE).await;
    assert!(!preview.contains(SECRET), "{preview}");
    assert!(preview.contains("[REDACTED:"), "{preview}");

    session
        .edit("settings.conf", "NAME=demo", "NAME=prod")
        .await
        .expect("an anchor in visible text after the redacted span edits normally");
    assert!(session.contents("settings.conf").contains("NAME=prod"));

    let marker = session
        .edit("settings.conf", "API_KEY=[REDACTED:", "API_KEY=")
        .await
        .expect_err("an anchor naming the redacted span is refused");
    assert!(
        marker.contains("is not in visible text clear of redacted content"),
        "{marker}"
    );

    let guess = session
        .edit("settings.conf", SECRET, "sk-rotated")
        .await
        .expect_err("redacted bytes are never an anchor");
    assert_eq!(guess, marker, "a raw guess and a marker anchor read alike");
    assert!(!guess.contains(SECRET), "{guess}");
    assert!(session.contents("settings.conf").contains(SECRET));

    session
        .overwrite("settings.conf", "DEBUG=true\n")
        .await
        .expect("overwrite after a complete read is allowed as before");
    assert_eq!(session.contents("settings.conf"), "DEBUG=true\n");
}

#[tokio::test]
async fn a_wholly_redacted_env_file_read_is_complete_for_overwrite() {
    let original = format!("OPENAI_API_KEY={SECRET}\nDEBUG=false\n");
    let mut session = Session::new(&[(".env", &original)]);
    let preview = session.read(FsRead::new(".env"), FULL_PAGE).await;
    assert!(preview.contains("[REDACTED:sensitive_file]"), "{preview}");

    let anchor = session
        .edit(".env", "DEBUG=false", "DEBUG=true")
        .await
        .expect_err("no text of a wholly redacted file is visible");
    assert!(
        anchor.contains("every byte of [REDACTED:sensitive_path] is redacted"),
        "{anchor}"
    );
    assert_eq!(session.contents(".env"), original);

    session
        .overwrite(".env", "DEBUG=true\n")
        .await
        .expect("a complete read of a redacted file still allows overwrite");
    assert_eq!(session.contents(".env"), "DEBUG=true\n");
}

#[tokio::test]
async fn after_a_partial_read_anchor_mistakes_get_the_anchor_diagnostic() {
    let original = format!("alpha\n{}omega\n", "padding\n".repeat(100));
    let mut session = Session::new(&[("paged.txt", &original)]);
    let preview = session.read(FsRead::new("paged.txt"), 80).await;
    assert!(preview.contains("continue with fs_read"), "{preview}");

    let missing = session
        .edit("paged.txt", "alpah", "beta")
        .await
        .expect_err("typo");
    assert!(missing.contains("matched 0 locations"), "{missing}");
    assert!(missing.contains("alpha"), "nearest candidate: {missing}");
    let ambiguous = session
        .edit("paged.txt", "padding", "x")
        .await
        .expect_err("ambiguous");
    assert!(ambiguous.contains("matched 100 locations"), "{ambiguous}");
    let hidden = session
        .edit("paged.txt", "omega", "x")
        .await
        .expect_err("unshown anchor");
    assert!(hidden.contains("unread from line"), "{hidden}");

    let overwrite = session
        .overwrite("paged.txt", "replacement\n")
        .await
        .expect_err("overwrite needs every page");
    assert!(
        overwrite.contains("paged.txt was only partly read; unread from line"),
        "{overwrite}"
    );
    assert!(
        overwrite.contains(&format!("of {} bytes unread", original.len())),
        "{overwrite}"
    );
    assert!(overwrite.contains("continue with fs_read("), "{overwrite}");
    assert_eq!(session.contents("paged.txt"), original);
}

#[tokio::test]
async fn a_page_cut_before_a_newline_does_not_present_the_newline() {
    let original = "aaaa\nbbbb\n";
    let mut session = Session::new(&[("cut.txt", original)]);
    let preview = session.read(FsRead::new("cut.txt"), 7).await;
    assert!(
        preview.starts_with("1: aaaa\n[File preview truncated"),
        "{preview}"
    );
    session
        .edit("cut.txt", "aaaa\n", "AAAA\n")
        .await
        .expect_err("the page never showed the line feed");
    assert_eq!(session.contents("cut.txt"), original);
    session
        .edit("cut.txt", "aaaa", "AAAA")
        .await
        .expect("the shown bytes are editable");
}

#[cfg(unix)]
struct RefusalAliasFlip {
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    worker: Option<std::thread::JoinHandle<std::io::Result<usize>>>,
}

#[cfg(unix)]
impl Drop for RefusalAliasFlip {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

#[cfg(unix)]
async fn check_refusal_alias_binding(directory_alias: bool, absolute: bool) {
    use haider_protocol::effect::EffectPhase;
    use haider_tools::{
        PartialReadGap, PartialReadNeed, RefusalRead, RefusalReadWithheld, ToolError,
    };
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    let mut session = Session::new(&[]);
    for directory in ["left", "right"] {
        fs::create_dir(session.root.join(directory)).expect("target directory");
        fs::write(session.root.join(directory).join("data.txt"), "initial\n")
            .expect("initial target bytes");
    }
    let targets = if directory_alias {
        [
            std::path::PathBuf::from("left"),
            std::path::PathBuf::from("right"),
        ]
    } else {
        [
            std::path::PathBuf::from("left/data.txt"),
            std::path::PathBuf::from("right/data.txt"),
        ]
    };
    let alias = session.root.join("alias");
    std::os::unix::fs::symlink(&targets[0], &alias).expect("initial alias");
    let next = session.root.join("next-alias");
    let stop = Arc::new(AtomicBool::new(false));
    let worker_stop = Arc::clone(&stop);
    let (ready_sender, ready_receiver) = std::sync::mpsc::sync_channel(1);
    let mut flipper = RefusalAliasFlip {
        stop,
        worker: Some(std::thread::spawn(move || {
            let mut changes = 0;
            while !worker_stop.load(Ordering::SeqCst) {
                std::os::unix::fs::symlink(&targets[changes % 2], &next)?;
                fs::rename(&next, &alias)?;
                changes += 1;
                if changes == 2 {
                    let _ = ready_sender.send(());
                }
            }
            Ok(changes)
        })),
    };
    ready_receiver
        .recv()
        .expect("both alias targets are reachable before reads start");
    let spelling = if directory_alias {
        "alias/data.txt"
    } else {
        "alias"
    };
    let requested = if absolute {
        session.root.join(spelling)
    } else {
        std::path::PathBuf::from(spelling)
    };
    let mut presented = [[0usize; 2]; 3];
    for round in 0..192 {
        let left = format!("left round {round}\nordinary tail\n");
        let right = format!("right round {round}\nordinary tail\n");
        fs::write(session.root.join("left/data.txt"), &left).expect("new left bytes");
        fs::write(session.root.join("right/data.txt"), &right).expect("new right bytes");
        let refusal = match round % 3 {
            0 => ToolError::UnreadFile {
                path: requested.clone(),
            },
            1 => ToolError::StaleRead {
                path: requested.clone(),
                recorded_digest: "previous".into(),
                current_digest: "changed".into(),
            },
            _ => ToolError::PartialRead(PartialReadGap {
                path: requested.clone(),
                need: PartialReadNeed::Overwrite,
                unread_from_line: 1,
                unread_from_column: 1,
                total_lines: 2,
                shown_bytes: Some(0),
                total_bytes: Some(left.len()),
            }),
        };
        let journal_before = session.broker.journal_snapshot().len();
        let page = session
            .broker
            .read_for_refusal(
                &refusal,
                &session.policy,
                &mut Cas,
                ResultBounds {
                    max_preview_bytes: if round % 2 == 0 { FULL_PAGE } else { 24 },
                },
            )
            .await;
        // An alias can become temporarily unavailable while it is changing.
        // Such a read must not grant coverage and is not a presented page.
        if matches!(page, RefusalRead::Withheld(RefusalReadWithheld::ReadFailed)) {
            let phases = session.broker.journal_snapshot();
            assert!(
                phases[journal_before..].iter().all(|phase| !matches!(
                    phase,
                    EffectPhase::Outcome {
                        freshness: Some(_),
                        ..
                    }
                )),
                "an unavailable read must not grant coverage"
            );
            continue;
        }
        let RefusalRead::Page(page) = page else {
            panic!(
                "fresh refusal-read target must return its presented page; round={round}, directory_alias={directory_alias}, absolute={absolute}, result={page:?}"
            );
        };
        assert!(
            page.preview
                .starts_with(&format!("1: left round {round}\n"))
                || page
                    .preview
                    .starts_with(&format!("1: right round {round}\n")),
            "a page must contain the current bytes of the target actually read: {}",
            page.preview
        );
        presented[round % 3][round % 2] += 1;
    }
    flipper.stop.store(true, Ordering::SeqCst);
    let changes = flipper
        .worker
        .take()
        .expect("alias worker")
        .join()
        .expect("alias worker completed")
        .expect("alias changes succeeded");
    assert!(changes >= 2, "both alias targets were exercised");
    assert!(
        presented.iter().flatten().all(|count| *count >= 8),
        "every refusal kind and page budget must present enough actual pages: {presented:?}"
    );
    println!("presented pages by refusal kind and budget: {presented:?}; alias changes: {changes}");
}

#[cfg(unix)]
#[tokio::test]
async fn refusal_read_alias_binding_leaf_relative() {
    check_refusal_alias_binding(false, false).await;
}

#[cfg(unix)]
#[tokio::test]
async fn refusal_read_alias_binding_leaf_absolute() {
    check_refusal_alias_binding(false, true).await;
}

#[cfg(unix)]
#[tokio::test]
async fn refusal_read_alias_binding_directory_relative() {
    check_refusal_alias_binding(true, false).await;
}

#[cfg(unix)]
#[tokio::test]
async fn refusal_read_alias_binding_directory_absolute() {
    check_refusal_alias_binding(true, true).await;
}

#[cfg(unix)]
#[tokio::test]
async fn refusal_read_alias_binding_stable_control() {
    use haider_tools::{RefusalRead, RefusalReadWithheld, ToolError};
    let mut session = Session::new(&[("ordinary.txt", "before\n")]);
    std::os::unix::fs::symlink("ordinary.txt", session.root.join("alias")).expect("stable alias");
    let refusal = ToolError::UnreadFile {
        path: "alias".into(),
    };
    let first = session
        .broker
        .read_for_refusal(
            &refusal,
            &session.policy,
            &mut Cas,
            ResultBounds::file_read(),
        )
        .await;
    assert!(matches!(first, RefusalRead::Page(ref page) if page.preview == "1: before\n"));
    let second = session
        .broker
        .read_for_refusal(
            &refusal,
            &session.policy,
            &mut Cas,
            ResultBounds::file_read(),
        )
        .await;
    assert!(matches!(
        second,
        RefusalRead::Withheld(RefusalReadWithheld::NoNewContent)
    ));
    let journal_before = session.broker.journal_snapshot().len();
    let withheld = session
        .broker
        .read_for_refusal(
            &refusal,
            &PermissionPolicy::default(),
            &mut Cas,
            ResultBounds::file_read(),
        )
        .await;
    assert!(matches!(
        withheld,
        RefusalRead::Withheld(RefusalReadWithheld::NotPermitted)
    ));
    assert_eq!(session.broker.journal_snapshot().len(), journal_before);
    session
        .edit("alias", "before", "after")
        .await
        .expect("the presented target can be edited");
    assert_eq!(session.contents("ordinary.txt"), "after\n");

    let mut bounded = Session::new(&[("ordinary.txt", "before\nan ordinary longer tail\n")]);
    std::os::unix::fs::symlink("ordinary.txt", bounded.root.join("alias"))
        .expect("bounded stable alias");
    let page = bounded
        .broker
        .read_for_refusal(
            &refusal,
            &bounded.policy,
            &mut Cas,
            ResultBounds {
                max_preview_bytes: 24,
            },
        )
        .await;
    assert!(
        matches!(page, RefusalRead::Page(ref page)
        if page.truncated && page.preview.starts_with("1: before\n")),
        "a stable bounded read must present a positive prefix: {page:?}"
    );
}

#[tokio::test]
async fn reviewer_changed_current_bytes_never_gain_edit_credit() {
    for mode in [
        "in_place",
        "rename_over",
        "hardlink_swap",
        "case_alias",
        "unicode_alias",
    ] {
        let mut s = Session::new(&[("Mixed-é.txt", "old\n")]);
        s.read(FsRead::new("Mixed-é.txt"), FULL_PAGE).await;
        match mode {
            "rename_over" => {
                fs::write(s.root.join("new.txt"), "old\nunseen\n").expect("fixture operation");
                fs::rename(s.root.join("new.txt"), s.root.join("Mixed-é.txt"))
                    .expect("fixture operation");
            }
            "hardlink_swap" => {
                fs::write(s.root.join("new.txt"), "old\nunseen\n").expect("fixture operation");
                fs::remove_file(s.root.join("Mixed-é.txt")).expect("fixture operation");
                fs::hard_link(s.root.join("new.txt"), s.root.join("Mixed-é.txt"))
                    .expect("fixture operation");
            }
            _ => fs::write(s.root.join("Mixed-é.txt"), "old\nunseen\n").expect("fixture operation"),
        }
        let requested = match mode {
            "case_alias" => "mixed-é.txt",
            "unicode_alias" => "Mixed-e\u{301}.txt",
            _ => "Mixed-é.txt",
        };
        let requested = if s.root.join(requested).exists() {
            requested
        } else {
            "Mixed-é.txt"
        };
        let out = s.edit(requested, "unseen", "changed").await;
        println!("{mode}: {out:?}");
        assert!(
            out.is_err(),
            "{mode}: edited current bytes that were never shown"
        );
        assert_eq!(s.contents("Mixed-é.txt"), "old\nunseen\n");
    }
}

#[cfg(unix)]
#[tokio::test]
async fn reviewer_alias_swap_and_outside_target_never_transfer_edit_credit() {
    use std::os::unix::fs::symlink;
    let mut s = Session::new(&[("a.txt", "old\n"), ("b.txt", "old\nunseen\n")]);
    symlink("a.txt", s.root.join("alias")).expect("fixture operation");
    s.read(FsRead::new("alias"), FULL_PAGE).await;
    fs::remove_file(s.root.join("alias")).expect("fixture operation");
    symlink("b.txt", s.root.join("alias")).expect("fixture operation");
    assert!(s.edit("alias", "unseen", "changed").await.is_err());
    let outside = tempfile::tempdir().expect("fixture operation");
    fs::write(outside.path().join("outside.txt"), "unseen\n").expect("fixture operation");
    fs::remove_file(s.root.join("alias")).expect("fixture operation");
    symlink(outside.path().join("outside.txt"), s.root.join("alias")).expect("fixture operation");
    assert!(s.edit("alias", "unseen", "changed").await.is_err());
    assert_eq!(
        fs::read_to_string(outside.path().join("outside.txt")).expect("fixture operation"),
        "unseen\n"
    );
}

#[tokio::test]
async fn reviewer_partial_read_and_edit_keep_unshown_tail_uneditable() {
    let mut s = Session::new(&[("f.txt", "known\nunseen\n")]);
    s.read(
        FsRead::new("f.txt").with_line_range(Some(1), Some(1)),
        FULL_PAGE,
    )
    .await;
    assert!(s.edit("f.txt", "unseen", "changed").await.is_err());
    assert!(s.edit("f.txt", "known", "larger_known").await.is_ok());
    assert!(s.edit("f.txt", "unseen", "changed").await.is_err());
    assert!(s.overwrite("f.txt", "overwrite").await.is_err());
    assert_eq!(s.contents("f.txt"), "larger_known\nunseen\n");
}

#[tokio::test]
async fn refusal_pages_are_exactly_the_ordinary_redacted_read() {
    use haider_tools::{RefusalRead, ToolError};
    for path in ["notes.txt", "password=synthetic-name", ".env"] {
        let contents = "first\npassword=synthetic-value\nlast\n";
        for kind in ["unread", "stale", "partial"] {
            if path == ".env" && kind == "partial" {
                // A single sensitive-file marker is always complete.
                continue;
            }
            let mut session = Session::new(&[(path, contents)]);
            let mut ordinary = FsRead::new(path);
            if kind == "stale" {
                fs::write(session.root.join(path), "earlier\n").expect("old bytes");
                session.read(FsRead::new(path), FULL_PAGE).await;
                fs::write(session.root.join(path), contents).expect("current bytes");
            } else if kind == "partial" {
                session
                    .read(
                        FsRead::new(path).with_line_range(Some(1), Some(1)),
                        FULL_PAGE,
                    )
                    .await;
                ordinary = ordinary.with_line_range(Some(2), None).with_column(Some(1));
            }
            let error = session
                .broker
                .fs_write(
                    &FsWrite::new(path, "replacement"),
                    &session.policy,
                    &session.turn,
                    &session.ledger,
                )
                .await
                .expect_err("needs a current read");
            assert!(matches!(
                (kind, &error),
                ("unread", ToolError::UnreadFile { .. })
                    | ("stale", ToolError::StaleRead { .. })
                    | ("partial", ToolError::PartialRead(_))
            ));
            let RefusalRead::Page(page) = session
                .broker
                .read_for_refusal(&error, &session.policy, &mut Cas, ResultBounds::file_read())
                .await
            else {
                panic!("missing page for {kind}")
            };
            let expected = session
                .broker
                .fs_read(
                    &ordinary,
                    &session.policy,
                    &mut Cas,
                    ResultBounds::file_read(),
                )
                .await
                .expect("ordinary read");
            assert_eq!(page, expected);
            assert!(page.preview.contains("[REDACTED:"), "{}", page.preview);
            let visible = format!("{error} {page:?}");
            assert!(!visible.contains("synthetic-value") && !visible.contains("synthetic-name"));
            assert_eq!(session.contents(path), contents);
        }
    }
}

#[tokio::test]
async fn a_read_after_a_partial_edit_joins_only_the_same_post_edit_bytes() {
    let path = "settings.conf";
    let content = "alpha\npassword=hidden-value\nomega\n";
    for changed in [false, true] {
        let mut session = Session::new(&[(path, content)]);
        session
            .read(
                FsRead::new(path).with_line_range(Some(1), Some(1)),
                FULL_PAGE,
            )
            .await;
        session
            .edit(path, "alpha", "longer")
            .await
            .expect("visible");
        assert!(session.edit(path, "omega", "changed").await.is_err());
        if changed {
            fs::write(session.root.join(path), content.replace("alpha", "unseen"))
                .expect("other writer");
        }
        let page = session
            .read(FsRead::new(path).with_line_range(Some(2), None), FULL_PAGE)
            .await;
        assert!(!page.contains("hidden-value"));
        assert_eq!(
            session.edit(path, "omega", "changed").await.is_ok(),
            !changed
        );
    }
}

#[tokio::test]
async fn a_clipped_sensitive_file_marker_never_grants_overwrite_credit() {
    let mut session = Session::new(&[(".env", "hidden\n")]);
    let page = session.read(FsRead::new(".env"), 4).await;
    assert!(!page.contains("[REDACTED:sensitive_file]"));
    assert!(session.overwrite(".env", "replacement").await.is_err());
    assert_eq!(session.contents(".env"), "hidden\n");
}
