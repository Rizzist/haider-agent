#![allow(clippy::expect_used)]
use crate::session_hub::{SessionHub, SessionHubConfig};
use crate::tasks_runtime_tests::{
    create_task_session, prepare_tool_run, read_all, task_dispatcher_on_lease,
    task_dispatcher_with_grant, workspace,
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
    let mut first_read = None;
    let mut first_dispatch = None;
    for fact in facts {
        match fact.payload.decode_event().expect("event") {
            EventPayload::Effect(EffectPhase::Intent(i)) if i.class == EffectClass::FsRead => {
                reads += 1;
                first_read.get_or_insert(i.effect);
            }
            EventPayload::Effect(EffectPhase::Dispatched { effect })
                if Some(&effect) == first_read.as_ref() =>
            {
                first_dispatch = Some(fact.seq);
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
    let draft = std::path::Path::new("draft");
    let pages = hub.refusal_pages((session.clone(), None, cwd.clone(), 0));
    let seq = first_dispatch.expect("refusal read dispatch");
    pages.replay("draft", seq - 1);
    assert!(pages.has_delivered(draft));
    pages.replay("draft", seq);
    assert!(
        !pages.has_delivered(draft),
        "delivery must not renew the read"
    );
    d.note_delivered_tool_results(vec!["second".into()]).await;
    assert!(pages.has_delivered(draft), "a newer read still counts");
    let branch = haider_protocol::ids::BranchId::new("other");
    assert!(
        !hub.refusal_pages((session.clone(), Some(branch), cwd.clone(), 0))
            .has_delivered(draft)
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
    pages.replay("draft", seq);
    assert!(pages.has_delivered(draft), "later read remains current");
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
    Read,
    Partial,
    ReadOther,
    OwnWrite,
    OwnEdit,
    Replace,
    Revert,
    Refuse,
    RefuseOther,
    FailedRequest,
    Deliver,
    DeliverOldestFirst,
}

async fn call(
    d: &Arc<dyn ToolDispatcher>,
    run: &RunId,
    id: &str,
    name: &str,
    args: serde_json::Value,
) -> BoundedResult {
    let result = d
        .execute(
            run,
            &ItemId::new(format!("{id}-item")),
            id,
            name,
            args,
            &CancelToken::new(),
        )
        .await
        .expect("tool");
    let ToolDispatchResult::Completed(result) = result else {
        panic!("unexpected approval")
    };
    result
}

async fn change(d: &Arc<dyn ToolDispatcher>, run: &RunId, id: &str, name: &str) -> BoundedResult {
    let args = match name {
        "fs_edit" => serde_json::json!({"path":"draft","edits":[{"old":"TAIL","new":id}]}),
        "edit" => serde_json::json!({"file_path":"draft","old_string":"TAIL","new_string":id}),
        "write" => serde_json::json!({"file_path":"draft","content":id}),
        "fs_write" => return write(d, run, id, "draft").await,
        _ => unreachable!(),
    };
    call(d, run, id, name, args).await
}

const ORIGINAL: &str = "original\nTAIL\n";
const NEW: &str = "new\nTAIL\n";

async fn replay_read_history(tool: &str, steps: &[Step], page: bool) -> bool {
    use haider_protocol::workspace::{
        WorkspaceEventPayload, WorkspaceSelected, WorkspaceUnavailable, WorkspaceUnavailableReason,
    };
    let profile = tempfile::tempdir().expect("profile");
    let (dir, cwd) = workspace();
    let path = dir.path().join("draft");
    fs::write(&path, ORIGINAL).expect("seed");
    fs::write(dir.path().join("other"), "other").expect("other");
    let store = SqliteStoreHandle::open(profile.path())
        .await
        .expect("store");
    let mut hub = SessionHub::new(store.clone(), SessionHubConfig::default()).expect("hub");
    let (session, run, mut d) = writer(&hub, &cwd, "history", None).await;
    // A resumed turn may start while the original request is opening.
    // Deliver to the dispatcher which actually produced each result.
    let mut waiting = Vec::new();
    for (i, step) in std::iter::once(&Step::Refuse).chain(steps).enumerate() {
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
                let mut fact = read_all(&store, &session).await.pop().expect("last");
                fact.seq = 0;
                fact.event_id = haider_protocol::ids::EventId::new(label.clone());
                fact.run_id = matches!(step, Step::Unavailable).then(|| run.clone());
                fact.payload = event.to_payload_value().expect("workspace").into();
                hub.append(&mut [fact]).await.expect("selection");
            }
            Step::Resume => {}
            Step::Restart => {
                waiting.clear();
                hub = SessionHub::new(store.clone(), SessionHubConfig::default()).expect("restart");
            }
            Step::Refuse | Step::RefuseOther => {
                let other = *step == Step::RefuseOther;
                if page {
                    let result = if other {
                        write(&d, &run, &label, "other").await
                    } else {
                        change(&d, &run, &label, tool).await
                    };
                    assert!(
                        result.preview.contains(REFUSAL_PAGE),
                        "{steps:?}: {result:?}"
                    );
                    waiting.push((d.clone(), label));
                } else {
                    observe(&d, &run, &label, if other { "other" } else { "draft" }).await;
                }
                continue;
            }
            Step::FailedRequest => {
                d.note_provider_request_after_tool_results().await;
                continue;
            }
            Step::Deliver | Step::DeliverOldestFirst => {
                if *step == Step::Deliver {
                    waiting.reverse();
                }
                // Provider results for each dispatcher arrive in one batch.
                while let Some((owner, _)) = waiting.first().cloned() {
                    let mut ids = Vec::new();
                    waiting.retain(|(source, id)| {
                        if Arc::ptr_eq(source, &owner) {
                            ids.push(id.clone());
                            false
                        } else {
                            true
                        }
                    });
                    owner.note_delivered_tool_results(ids.clone()).await;
                    owner.note_delivered_tool_results(ids).await;
                }
                continue;
            }
            Step::Read | Step::ReadOther | Step::Partial => {
                let args = match step {
                    Step::Partial => serde_json::json!({"path":"draft","limit":1}),
                    Step::ReadOther => serde_json::json!({"path":"other"}),
                    _ => serde_json::json!({"path":"draft"}),
                };
                let read = call(&d, &run, &label, "fs_read", args).await;
                assert_eq!(read.status, ToolResultStatus::Completed);
                if *step == Step::Partial {
                    assert!(!read.preview.contains("TAIL"));
                }
                continue;
            }
            Step::OwnWrite | Step::OwnEdit => {
                let (name, args) = if *step == Step::OwnWrite {
                    (
                        "fs_write",
                        serde_json::json!({"path":"draft","content":NEW}),
                    )
                } else {
                    (
                        "fs_edit",
                        serde_json::json!({"path":"draft","edits":[{"old":"original","new":"new"}]}),
                    )
                };
                let own = call(&d, &run, &label, name, args).await;
                assert_eq!(own.status, ToolResultStatus::Completed, "{steps:?}");
                assert!(read_all(&store, &session).await.iter().any(|e| matches!(
                    e.payload.decode_event(),
                    Ok(EventPayload::CheckpointRecorded(_))
                )));
                continue;
            }
            Step::Replace | Step::Revert => {
                fs::write(
                    &path,
                    if *step == Step::Replace {
                        NEW
                    } else {
                        ORIGINAL
                    },
                )
                .expect("outside");
                continue;
            }
        }
        d = task_dispatcher_with_grant(&hub, &session, &cwd, &label, &run, None).await;
    }
    let before = fs::read(&path).expect("before");
    let result = change(&d, &run, "retry", tool).await;
    if result.status == ToolResultStatus::Completed {
        true
    } else {
        assert!(
            result.preview.contains("unread_file") || result.preview.contains("stale_read"),
            "{result:?}"
        );
        assert_eq!(fs::read(path).expect("after"), before);
        false
    }
}

async fn observe(d: &Arc<dyn ToolDispatcher>, run: &RunId, id: &str, path: &str) {
    let result = call(d, run, id, "fs_read", serde_json::json!({"path":path})).await;
    assert_eq!(result.status, ToolResultStatus::Completed);
}

async fn check_history(tool: &str, steps: &[Step], expected: bool) {
    for resume in [false, true] {
        let mut trace = steps.to_vec();
        if resume {
            trace.push(Step::Resume);
        }
        assert_eq!(
            replay_read_history(tool, &trace, false).await,
            expected,
            "explicit {trace:?}"
        );
        assert_eq!(
            replay_read_history(tool, &trace, true).await,
            expected,
            "{tool} {trace:?}"
        );
    }
}

#[tokio::test]
async fn a_checkpointed_write_supersedes_waiting_write() {
    use Step::*;
    for tool in ["fs_write", "write"] {
        check_history(tool, &[Read, OwnWrite, Deliver, Revert], false).await;
    }
}

#[tokio::test]
async fn b_checkpointed_edit_supersedes_waiting_edit() {
    use Step::*;
    for tool in ["fs_edit", "edit"] {
        check_history(tool, &[Read, OwnEdit, Deliver, Revert], false).await;
    }
}

#[tokio::test]
async fn c_partial_read_then_edit_supersedes_waiting_write() {
    use Step::*;
    check_history("fs_write", &[Partial, OwnEdit, Deliver, Revert], false).await;
}

#[tokio::test]
async fn d_read_of_changed_file_supersedes_waiting_edit() {
    use Step::*;
    check_history("fs_edit", &[Replace, Read, Deliver, Revert], false).await;
}

#[tokio::test]
async fn e_last_refusal_wins_in_either_result_order() {
    use Step::*;
    for order in [Deliver, DeliverOldestFirst] {
        check_history("fs_edit", &[Replace, Refuse, order], true).await;
    }
}

#[tokio::test]
async fn f_returning_first_text_cannot_revive_first_refusal() {
    use Step::*;
    for order in [Deliver, DeliverOldestFirst] {
        check_history("fs_edit", &[Replace, Refuse, order, Revert], false).await;
    }
}

#[tokio::test]
async fn delivery_controls() {
    use Step::*;
    for trace in [
        &[Deliver][..],
        &[Read, OwnWrite, Deliver],
        &[Replace, Read, Deliver],
        &[FailedRequest, Deliver, Deliver],
        &[ReadOther, Deliver],
    ] {
        check_history("fs_edit", trace, true).await;
    }
    assert!(!replay_read_history("write", &[FailedRequest], true).await);
}

#[tokio::test]
async fn randomized_page_never_outlives_the_equivalent_read() {
    use Step::*;
    async fn compare(steps: &[Step]) {
        let explicit = replay_read_history("fs_write", steps, false).await;
        let delivered = replay_read_history("fs_write", steps, true).await;
        assert!(!delivered || explicit, "page alone authorized {steps:?}");
        if !steps.contains(&Restart) {
            assert_eq!(delivered, explicit, "lost a valid read for {steps:?}");
        }
    }

    let mut seed = 0x0009_7322_u32;
    let mut next = || {
        seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
        (seed >> 28) as usize
    };
    // These prefixes keep own changes legal and further refusals real.
    // Delivery, other-file activity and dispatcher changes vary independently.
    let prefixes: &[&[Step]] = &[
        &[Read, OwnWrite],
        &[Read, OwnEdit],
        &[Partial, OwnEdit],
        &[Replace, Read],
        &[Replace, Refuse],
        &[Replace, Refuse, Revert],
        &[Replace, Partial],
        &[RefuseOther, Replace, Refuse],
        &[Resume, Replace, Read],
        &[Select],
        &[Restart],
        &[Unavailable],
        &[Replace, Revert],
        &[FailedRequest],
        &[],
    ];
    let noise = [
        Select,
        Unavailable,
        Resume,
        Restart,
        Replace,
        Revert,
        ReadOther,
        FailedRequest,
    ];
    for prefix in prefixes {
        for i in 0..4 {
            let mut steps = prefix.to_vec();
            for _ in 0..i {
                steps.push(noise[next() % noise.len()]);
            }
            steps.push(if i % 2 == 0 {
                Deliver
            } else {
                DeliverOldestFirst
            });
            if i == 0 || next() & 1 == 0 {
                steps.push(Revert);
            }
            if next() & 1 == 0 {
                steps.push(Resume);
            }
            compare(&steps).await;
        }
    }
    // Keep the original delivery-first histories too. Here the page itself
    // can enable a subsequent edit, including after a dispatcher change.
    for first in [
        &[Select][..],
        &[Resume],
        &[Replace, Read],
        &[OwnWrite],
        &[OwnEdit],
        &[Unavailable],
        &[Replace],
        &[ReadOther],
        &[Restart],
    ] {
        let mut steps = vec![Deliver];
        steps.extend_from_slice(first);
        steps.push(Revert);
        for _ in 0..4 {
            compare(&steps).await;
            steps.push(noise[next() % noise.len()]);
        }
    }
}

#[tokio::test]
async fn late_delivery_cannot_follow_a_workspace_reset() {
    use Step::*;
    assert!(!replay_read_history("fs_write", &[Select, Deliver, Resume], true).await);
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

#[tokio::test]
async fn own_creation_alone_cancels_waiting_page() {
    // Creating a missing target needs no read. This isolates invalidation
    // by the checkpointed write from invalidation by an enabling read.
    let profile = tempfile::tempdir().expect("profile");
    let (dir, cwd) = workspace();
    let path = dir.path().join("draft");
    fs::write(&path, ORIGINAL).expect("seed");
    let store = SqliteStoreHandle::open(profile.path())
        .await
        .expect("store");
    let hub = SessionHub::new(store.clone(), SessionHubConfig::default()).expect("hub");
    let (session, run, d) = writer(&hub, &cwd, "creation", None).await;
    assert!(
        write(&d, &run, "first", "draft")
            .await
            .preview
            .contains(REFUSAL_PAGE)
    );
    fs::remove_file(&path).expect("outside removal");
    assert_eq!(
        write(&d, &run, "create", "draft").await.status,
        ToolResultStatus::Completed
    );
    assert!(read_all(&store, &session).await.iter().any(|e| matches!(
        e.payload.decode_event(),
        Ok(EventPayload::CheckpointRecorded(_))
    )));
    fs::write(&path, ORIGINAL).expect("restore");
    d.note_delivered_tool_results(vec!["first".into()]).await;
    assert!(
        write(&d, &run, "again", "draft")
            .await
            .preview
            .contains("stale_read")
    );
    assert_eq!(fs::read_to_string(path).expect("after"), ORIGINAL);
}

#[tokio::test]
async fn parallel_read_in_another_dispatcher_retires_waiting_page() {
    let profile = tempfile::tempdir().expect("profile");
    let (dir, cwd) = workspace();
    let path = dir.path().join("draft");
    fs::write(&path, ORIGINAL).expect("seed");
    fs::write(dir.path().join("other"), ORIGINAL).expect("other");
    let store = SqliteStoreHandle::open(profile.path())
        .await
        .expect("store");
    let hub = SessionHub::new(store, SessionHubConfig::default()).expect("hub");
    let session = create_task_session(&hub, "parallel", &cwd).await;
    let run = RunId::new("parallel-run");
    prepare_tool_run(&hub, &session, &run, "parallel").await;
    // Both dispatchers are live. Acquiring a successor lease would end the
    // first dispatcher's ability to append even its initial refusal.
    let lease = hub
        .acquire_worker_lease(session.clone())
        .await
        .expect("lease");
    let d = task_dispatcher_on_lease(lease.clone(), &cwd, "first", &run, None, None).await;
    let second = task_dispatcher_on_lease(lease, &cwd, "second", &run, None, None).await;
    assert!(
        write(&d, &run, "first", "draft")
            .await
            .preview
            .contains(REFUSAL_PAGE)
    );
    fs::write(&path, NEW).expect("outside");
    let ((), other) = tokio::join!(
        observe(&second, &run, "observe", "./draft"),
        write(&d, &run, "other", "other")
    );
    assert!(other.preview.contains(REFUSAL_PAGE));
    d.note_delivered_tool_results(vec!["other".into(), "first".into()])
        .await;
    fs::write(&path, ORIGINAL).expect("restore");
    assert_eq!(
        write(&d, &run, "again", "draft").await.status,
        ToolResultStatus::Rejected
    );
    assert_eq!(
        write(&d, &run, "ok", "other").await.status,
        ToolResultStatus::Completed
    );
    let next = task_dispatcher_with_grant(&hub, &session, &cwd, "resume", &run, None).await;
    assert!(
        write(&next, &run, "after", "draft")
            .await
            .preview
            .contains("stale_read")
    );
    assert_eq!(fs::read_to_string(path).expect("after"), ORIGINAL);
}

#[tokio::test]
async fn seen_mismatch_retires_even_an_undelivered_page() {
    let profile = tempfile::tempdir().expect("profile");
    let (dir, cwd) = workspace();
    let path = dir.path().join("draft");
    fs::write(&path, ORIGINAL).expect("seed");
    let store = SqliteStoreHandle::open(profile.path())
        .await
        .expect("store");
    let hub = SessionHub::new(store, SessionHubConfig::default()).expect("hub");
    let (_, run, d) = writer(&hub, &cwd, "waiting", None).await;
    assert!(
        write(&d, &run, "first", "draft")
            .await
            .preview
            .contains(REFUSAL_PAGE)
    );
    fs::write(
        &path,
        "large\n".repeat(haider_tools::FILE_PREVIEW_MAX_LINES + 1),
    )
    .expect("grow");
    let large = write(&d, &run, "large", "draft").await;
    assert_eq!(large.status, ToolResultStatus::Rejected);
    assert!(!large.preview.contains(REFUSAL_PAGE));
    fs::write(&path, ORIGINAL).expect("restore");
    d.note_delivered_tool_results(vec!["first".into()]).await;
    assert_eq!(
        write(&d, &run, "retry", "draft").await.status,
        ToolResultStatus::Rejected
    );
}
