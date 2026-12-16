#![allow(clippy::expect_used)]
use crate::session_hub::{SessionHub, SessionHubConfig};
use crate::tasks_runtime_tests::{
    create_task_session, prepare_tool_run, read_all, task_dispatcher_with_grant, workspace,
};
use haider_core::{
    CancelToken, REFUSAL_PAGE, SqliteStoreHandle, ToolDispatchResult, ToolDispatcher,
};
use haider_protocol::EventPayload;
use haider_protocol::agent::Grant;
use haider_protocol::effect::{EffectClass, EffectPhase};
use haider_protocol::ids::{ItemId, RunId, SessionId};
use haider_protocol::tool::{BoundedResult, ToolResultStatus};
use haider_provider::Message;
use std::fs;
use std::sync::Arc;

async fn writer(
    hub: &SessionHub,
    cwd: &str,
    name: &str,
    grant: Option<Grant>,
) -> (SessionId, RunId, Arc<dyn ToolDispatcher>) {
    let session = create_task_session(hub, name, cwd).await;
    let run = RunId::new(format!("{name}-run"));
    prepare_tool_run(hub, &session, &run, name).await;
    let dispatcher = task_dispatcher_with_grant(hub, &session, cwd, name, &run, grant).await;
    (session, run, dispatcher)
}

async fn write(d: &Arc<dyn ToolDispatcher>, run: &RunId, id: &str, path: &str) -> BoundedResult {
    let dispatched = d
        .execute(
            run,
            &ItemId::new(format!("{id}-item")),
            id,
            "fs_write",
            serde_json::json!({"path": path, "content": id}),
            &CancelToken::new(),
        )
        .await
        .expect("execute");
    let ToolDispatchResult::Completed(result) = dispatched else {
        panic!("unexpected approval")
    };
    result
}

fn result_message(id: &str, preview: &str) -> Message {
    Message::tool_result_with_receipt(id, preview, false, Vec::new(), ToolResultStatus::Rejected)
}

#[tokio::test]
async fn same_response_parallel_calls_and_reduced_pages_cannot_authorize_each_other() {
    let profile = tempfile::tempdir().expect("profile");
    let (dir, cwd) = workspace();
    let store = SqliteStoreHandle::open(profile.path())
        .await
        .expect("store");
    let hub = SessionHub::new(store.clone(), SessionHubConfig::default()).expect("hub");
    let (session, run, d) = writer(&hub, &cwd, "same", None).await;
    for name in ["draft", "other"] {
        fs::write(dir.path().join(name), "original\n").expect("seed");
    }
    let first = write(&d, &run, "first", "draft").await;
    let (second, third, other) = tokio::join!(
        write(&d, &run, "second", "draft"),
        write(&d, &run, "third", "draft"),
        write(&d, &run, "other", "other")
    );
    for result in [&first, &second, &third, &other] {
        assert_eq!(result.status, ToolResultStatus::Rejected);
        assert!(result.preview.contains("unread_file"));
    }
    assert_eq!(
        fs::read_to_string(dir.path().join("draft")).expect("draft"),
        "original\n"
    );
    let facts = read_all(&store, &session).await;
    let mut reads = 0;
    for fact in facts {
        match fact.payload.decode_event().expect("event") {
            EventPayload::Effect(EffectPhase::Intent(i)) if i.class == EffectClass::FsRead => {
                reads += 1
            }
            EventPayload::Effect(EffectPhase::Outcome { freshness, .. }) => assert!(
                freshness.is_none(),
                "automatic reads must never journal credit"
            ),
            _ => {}
        }
    }
    assert_eq!(reads, 4);
    let (reason, page) = first
        .preview
        .split_once(REFUSAL_PAGE)
        .expect("plain text attachment");
    assert_eq!(page, "1: original\n");
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(reason).expect("wave refusal")["error"]["message"],
        first.reason.expect("reason")
    );
    let full = result_message("first", &first.preview);
    assert!(d.pending_tool_results(&[]).is_empty());
    assert!(
        d.pending_tool_results(&[result_message("first", first.preview.trim_end())])
            .is_empty()
    );
    assert!(
        d.pending_tool_results(&[result_message("wrong", &first.preview)])
            .is_empty()
    );
    assert!(
        d.pending_tool_results(&[
            full.clone(),
            Message::assistant(vec![]),
            result_message("first", "shortened"),
        ])
        .is_empty()
    );
    assert_eq!(d.pending_tool_results(&[full]).len(), 1);
    d.note_provider_request_after_tool_results().await;
    assert_eq!(
        write(&d, &run, "failed-open", "draft").await.status,
        ToolResultStatus::Rejected
    );
    d.note_delivered_tool_results(vec!["first".into()]).await;
    assert_eq!(
        hub.delivered_reads(&(session.clone(), None, cwd.clone()))
            .len(),
        1
    );
    let branch = haider_protocol::ids::BranchId::new("other");
    assert!(
        hub.delivered_reads(&(session.clone(), Some(branch), cwd.clone()))
            .is_empty()
    );
    assert_eq!(
        write(&d, &run, "unrelated", "other").await.status,
        ToolResultStatus::Rejected
    );
    let (_, child_run, child) = writer(&hub, &cwd, "child", None).await;
    assert_eq!(
        write(&child, &child_run, "child-call", "draft")
            .await
            .status,
        ToolResultStatus::Rejected
    );
    fs::write(dir.path().join("draft"), "changed").expect("external rewrite");
    let stale = write(&d, &run, "stale", "draft").await;
    assert_eq!(stale.status, ToolResultStatus::Rejected);
    assert!(stale.preview.contains("stale_read"));
    assert!(!stale.preview.contains("_digest"));
    d.note_delivered_tool_results(vec!["stale".into()]).await;
    assert_eq!(
        write(&d, &run, "retry", "draft").await.status,
        ToolResultStatus::Completed
    );
    assert_eq!(
        fs::read_to_string(dir.path().join("draft")).expect("result"),
        "retry"
    );
}

#[tokio::test]
async fn grant_must_admit_both_read_tool_and_effect() {
    let profile = tempfile::tempdir().expect("profile");
    let (dir, cwd) = workspace();
    let store = SqliteStoreHandle::open(profile.path())
        .await
        .expect("store");
    let hub = SessionHub::new(store, SessionHubConfig::default()).expect("hub");
    fs::write(dir.path().join("draft"), "private").expect("seed");
    assert!(!crate::worker::refusal_read_admitted(true, None));
    for (name, tools, effects) in [
        (
            "no-tool",
            vec!["fs_write"],
            vec![EffectClass::FsWrite, EffectClass::FsRead],
        ),
        (
            "no-effect",
            vec!["fs_write", "fs_read"],
            vec![EffectClass::FsWrite],
        ),
    ] {
        let grant = Grant {
            tools: tools.into_iter().map(String::from).collect(),
            effect_ceiling: effects,
        };
        let (_, run, d) = writer(&hub, &cwd, name, Some(grant)).await;
        let denied = write(&d, &run, name, "draft").await;
        assert!(denied.preview.contains("unread_file"));
        assert!(!denied.preview.contains(REFUSAL_PAGE));
    }
}

#[test]
fn compact_transcripts_never_cut_a_page_in_the_middle_of_a_token() {
    for error in [
        haider_tools::ToolError::UnreadFile { path: "a".into() },
        haider_tools::ToolError::StaleRead {
            path: "a".into(),
            current_digest: "new".into(),
            recorded_digest: "old".into(),
        },
    ] {
        let mut result = crate::worker::typed_tool_result(&error).expect("refusal");
        if let Some(stripped) =
            haider_protocol::pipe::stale_read_preview_without_digests(&result.preview)
        {
            result.preview = stripped;
        }
        let prefix = result.preview.clone() + REFUSAL_PAGE;
        assert!(
            prefix
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .chars()
                .count()
                >= haider_protocol::pipe::TOOL_PREVIEW_CHARS
        );
        result.preview = prefix + "1: Android-API-Reference-v2";
        assert!(
            !haider_protocol::pipe::result_preview(&result)
                .expect("preview")
                .contains("Android")
        );
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Step {
    Select,
    Unavailable,
    Resume,
    Restart,
    ReadNewBytes,
    ReadOther,
    OwnWrite,
    OwnEdit,
    Replace,
    Revert,
}

async fn replay_read_history(steps: &[Step], page: bool, late: bool) -> bool {
    use haider_protocol::workspace::{
        WorkspaceEventPayload, WorkspaceSelected, WorkspaceUnavailable, WorkspaceUnavailableReason,
    };
    let profile = tempfile::tempdir().expect("profile");
    let (dir, cwd) = workspace();
    let path = dir.path().join("draft");
    fs::write(&path, "original").expect("seed");
    fs::write(dir.path().join("other"), "other").expect("other");
    let store = SqliteStoreHandle::open(profile.path())
        .await
        .expect("store");
    let mut hub = SessionHub::new(store.clone(), SessionHubConfig::default()).expect("hub");
    let (session, run, mut d) = writer(&hub, &cwd, "history", None).await;
    if page {
        let refused = write(&d, &run, "first", "draft").await;
        assert!(refused.preview.ends_with("1: original"));
        if !late {
            d.note_delivered_tool_results(vec!["first".into()]).await;
        }
    } else {
        observe(&d, &run, "first", "draft").await;
    }
    for (i, step) in steps.iter().enumerate() {
        let label = format!("step-{i}");
        match step {
            Step::Select | Step::Unavailable => {
                let event = if matches!(step, Step::Select) {
                    WorkspaceEventPayload::WorkspaceSelected(WorkspaceSelected {
                        previous_path: Some(cwd.clone()),
                        path: cwd.clone(),
                    })
                } else {
                    WorkspaceEventPayload::WorkspaceUnavailable(WorkspaceUnavailable {
                        path: cwd.clone(),
                        reason: WorkspaceUnavailableReason::Missing,
                        detail: "gone".into(),
                    })
                };
                // Selection normally requires an idle session. Append the event
                // directly to exercise a late response from the old dispatcher.
                let mut fact = read_all(&store, &session).await.pop().expect("last");
                fact.seq = 0;
                fact.event_id = haider_protocol::ids::EventId::new(label.clone());
                fact.run_id = matches!(step, Step::Unavailable).then(|| run.clone());
                fact.payload = event.to_payload_value().expect("workspace").into();
                hub.append(&mut [fact]).await.expect("selection");
                if late && page {
                    d.note_delivered_tool_results(vec!["first".into()]).await;
                }
            }
            Step::Resume => {}
            Step::Restart => {
                hub = SessionHub::new(store.clone(), SessionHubConfig::default()).expect("restart");
            }
            Step::ReadNewBytes => {
                fs::write(&path, "new").expect("replace");
                observe(&d, &run, &label, "draft").await;
                continue;
            }
            Step::ReadOther => {
                observe(&d, &run, &label, "other").await;
                continue;
            }
            Step::OwnWrite => {
                assert_eq!(
                    write(&d, &run, &label, "draft").await.status,
                    ToolResultStatus::Completed
                );
                continue;
            }
            Step::OwnEdit => {
                let args = serde_json::json!({
                    "path": "draft", "edits": [{"old": "original", "new": "edited"}]
                });
                let result = d
                    .execute(
                        &run,
                        &ItemId::new("edit-item"),
                        "edit",
                        "fs_edit",
                        args,
                        &CancelToken::new(),
                    )
                    .await
                    .expect("edit");
                assert!(
                    matches!(result, ToolDispatchResult::Completed(r) if r.status == ToolResultStatus::Completed)
                );
                continue;
            }
            Step::Replace | Step::Revert => {
                fs::write(
                    &path,
                    if matches!(step, Step::Replace) {
                        "new"
                    } else {
                        "original"
                    },
                )
                .expect("external");
                continue;
            }
        }
        d = task_dispatcher_with_grant(&hub, &session, &cwd, &label, &run, None).await;
    }
    write(&d, &run, "retry", "draft").await.status == ToolResultStatus::Completed
}

async fn observe(d: &Arc<dyn ToolDispatcher>, run: &RunId, id: &str, path: &str) {
    let result = d
        .execute(
            run,
            &ItemId::new(format!("{id}-item")),
            id,
            "fs_read",
            serde_json::json!({"path":path}),
            &CancelToken::new(),
        )
        .await
        .expect("read");
    assert!(
        matches!(result, ToolDispatchResult::Completed(r) if r.status == ToolResultStatus::Completed)
    );
}

#[tokio::test]
async fn randomized_page_never_outlives_the_equivalent_read() {
    use Step::*;
    // Fixed seed for reproducibility. Each trace starts with one known event
    // and ends with a random suffix. Probe both before and after broker replay.
    let mut seed = 0x0009_7321_u32;
    let suffix = [
        Select,
        Unavailable,
        Resume,
        Restart,
        ReadNewBytes,
        ReadOther,
        Replace,
        Revert,
    ];
    for first in [
        Select,
        Resume,
        ReadNewBytes,
        OwnWrite,
        OwnEdit,
        Unavailable,
        Replace,
        ReadOther,
        Restart,
    ] {
        let mut steps = vec![first, Revert];
        for _ in 0..4 {
            let explicit = replay_read_history(&steps, false, false).await;
            let delivered = replay_read_history(&steps, true, false).await;
            assert!(!delivered || explicit, "page alone authorized {steps:?}");
            if !steps.contains(&Restart) {
                assert_eq!(delivered, explicit, "lost a valid read for {steps:?}");
            }
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            steps.push(suffix[(seed >> 29) as usize]);
        }
    }
}

#[tokio::test]
async fn late_delivery_cannot_follow_a_workspace_reset() {
    assert!(!replay_read_history(&[Step::Select], true, true).await);
}

#[tokio::test]
async fn observed_change_retires_a_page_even_when_the_new_file_is_too_large() {
    let profile = tempfile::tempdir().expect("profile");
    let (dir, cwd) = workspace();
    let store = SqliteStoreHandle::open(profile.path())
        .await
        .expect("store");
    let hub = SessionHub::new(store, SessionHubConfig::default()).expect("hub");
    let (session, run, d) = writer(&hub, &cwd, "large", None).await;
    for path in ["live", "resumed"] {
        let file = dir.path().join(path);
        fs::write(&file, "draft").expect("seed");
        let refusal = write(&d, &run, path, path).await;
        assert!(refusal.preview.ends_with("1: draft"));
        d.note_delivered_tool_results(vec![path.into()]).await;
        fs::write(
            &file,
            "line\n".repeat(haider_tools::FILE_PREVIEW_MAX_LINES + 1),
        )
        .expect("grow");
        let stale = write(&d, &run, &format!("stale-{path}"), path).await;
        assert!(stale.preview.contains("stale_read"));
        assert!(!stale.preview.contains(REFUSAL_PAGE));
        fs::write(&file, "draft").expect("restore");
    }
    assert_eq!(
        write(&d, &run, "retry", "live").await.status,
        ToolResultStatus::Rejected
    );
    let next = task_dispatcher_with_grant(&hub, &session, &cwd, "next", &run, None).await;
    assert_eq!(
        write(&next, &run, "again", "resumed").await.status,
        ToolResultStatus::Rejected
    );
}
