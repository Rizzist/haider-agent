#![allow(clippy::unwrap_used)]
use haider_protocol::EventPayload;
use haider_protocol::envelope::{EventEnvelope, PromptRender, RawEnvelope, RenderTargets};
use haider_protocol::ids::{DeviceId, EventId, ItemId, SessionId};
use haider_protocol::item::{ItemEvent, ToolStatus, TurnItem};
use haider_protocol::presence::PresenceSurface;
use haider_tui::projection::SessionProjection;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}
fn action(id: &str, name: &str) -> EventPayload {
    EventPayload::Item(ItemEvent::Started {
        item_id: ItemId::new(id),
        item: TurnItem::ToolCall {
            call_id: id.into(),
            name: name.into(),
            args: serde_json::json!({"action":"screenshot"}),
            status: ToolStatus::InProgress,
            activity: None,
        },
    })
}
fn raw(seq: u64, at: u64, payload: &EventPayload) -> RawEnvelope {
    EventEnvelope {
        schema_version: 1,
        event_id: EventId::new(format!("event-{seq}")),
        seq,
        session_id: SessionId::new("event-time"),
        branch_id: None,
        run_id: None,
        agent_id: None,
        device_id: DeviceId::new("test"),
        authority_epoch: 1,
        worker_generation: 1,
        causation_id: None,
        correlation_id: None,
        committed_at_ms: at,
        render: RenderTargets {
            ui: true,
            durable: true,
            prompt: PromptRender::Omit,
        },
        payload: serde_json::to_value(payload).unwrap().into(),
    }
}

#[test]
fn delayed_presence_uses_event_age_and_replay_cannot_revive_expired_presence() {
    for name in ["computer", "mobile"] {
        let expected = if name == "computer" {
            PresenceSurface::Screen
        } else {
            PresenceSurface::Phone
        };
        let mut projection = SessionProjection::default();
        projection.apply_raw(&raw(1, now_ms() - 25_000, &action("delayed", name)));
        assert_eq!(projection.cu_presence(), Some(expected));
        assert_eq!(
            projection.cu_presence_at(Instant::now() + Duration::from_secs(6)),
            None
        );
        projection.apply_raw(&raw(2, now_ms() - 60_000, &action("replayed", name)));
        assert_eq!(
            projection.cu_presence_at(Instant::now() + Duration::from_secs(6)),
            None
        );
        let mut expired = SessionProjection::default();
        for at in [0, now_ms() - 30_001, now_ms() - 60_000] {
            expired.apply_at(&action(&format!("expired-{at}"), name), at);
            assert_eq!(expired.cu_presence(), None);
        }
    }
}

#[test]
fn old_events_duplicates_and_skipped_events_cannot_change_recent_surface() {
    let mut projection = SessionProjection::default();
    projection.apply_raw(&raw(1, now_ms() - 1_000, &action("phone", "mobile")));
    projection.apply_raw(&raw(
        2,
        now_ms() - 10_000,
        &action("old-screen", "computer"),
    ));
    assert_eq!(projection.cu_presence(), Some(PresenceSurface::Phone));
    projection.apply_raw(&raw(2, now_ms(), &action("duplicate", "computer")));
    let mut skipped = raw(3, now_ms(), &action("hidden", "computer"));
    skipped.render.ui = false;
    projection.apply_raw(&skipped);
    assert_eq!(projection.cu_presence(), Some(PresenceSurface::Phone));
    projection.apply_raw(&raw(4, u64::MAX, &action("future", "computer")));
    assert_eq!(projection.cu_presence(), Some(PresenceSurface::Screen));
    assert_eq!(
        projection.cu_presence_at(Instant::now() + Duration::from_secs(31)),
        None
    );
    projection.apply_raw(&raw(5, now_ms(), &action("after-future", "mobile")));
    assert_eq!(projection.cu_presence(), Some(PresenceSurface::Phone));

    let mut equal = SessionProjection::default();
    let at = now_ms() - 1_000;
    equal.apply_raw(&raw(1, at, &action("same-time-phone", "mobile")));
    equal.apply_raw(&raw(2, at, &action("same-time-screen", "computer")));
    assert_eq!(
        equal.cu_presence(),
        Some(PresenceSurface::Screen),
        "equal committed stamps follow admitted event order"
    );
}

#[test]
fn parked_session_and_branch_use_the_committed_clock() {
    use haider_tui::identity::UiGeneration;
    use haider_tui::session::SessionState;
    let mut session = SessionState::neutral(SessionId::new("event-time"), UiGeneration::new(1));
    session.absorb_raw(&raw(1, now_ms() - 60_000, &action("parked", "computer")));
    assert_eq!(session.projection.cu_presence(), None);
    let mut branch = haider_tui::branch::BranchSurfaces::default();
    let payload = action("branch", "mobile");
    haider_tui::branch::absorb_into_view(
        &mut branch,
        &payload,
        &raw(1, now_ms() - 60_000, &payload),
    );
    assert_eq!(branch.projection.cu_presence(), None);
}

#[test]
fn active_and_child_routes_use_event_time_without_changing_the_other_owner() {
    use haider_protocol::agent::{AgentManifest, AgentRole, Grant, Placement};
    use haider_protocol::ids::{AgentId, LeaseId};
    use haider_tui::app::AppModel;
    let mut model = AppModel::new();
    model.upsert_live_session(&SessionId::new("event-time"));
    model.open_session(&SessionId::new("event-time"));
    model.route_raw(&raw(
        1,
        now_ms() - 60_000,
        &action("active-old", "computer"),
    ));
    assert_eq!(model.projection.cu_presence(), None);
    model.projection.apply(&action("parent-fresh", "computer"));
    let spawned = EventPayload::AgentSpawned(AgentManifest {
        agent: AgentId::new("child"),
        role: AgentRole::Subagent,
        task: String::new(),
        callsign: Some("child".into()),
        model_profile: "fake".into(),
        grant: Grant {
            tools: vec![],
            effect_ceiling: vec![],
        },
        budget_tokens: None,
        placement: Placement::Local,
        lease: LeaseId::new("test-lease"),
        fencing_epoch: 1,
        attempt: 0,
        parent: None,
        coordinates: None,
        cli_scope: None,
    });
    model.route_raw(&raw(2, now_ms(), &spawned));
    let mut child_old = raw(3, now_ms() - 60_000, &action("child-old", "mobile"));
    child_old.agent_id = Some(AgentId::new("child"));
    model.route_raw(&child_old);
    assert_eq!(model.chips[0].transcript.cu_presence(), None);
    assert_eq!(
        model.projection.cu_presence(),
        Some(PresenceSurface::Screen)
    );
    let mut child_fresh = raw(4, now_ms(), &action("child-fresh", "mobile"));
    child_fresh.agent_id = Some(AgentId::new("child"));
    model.route_raw(&child_fresh);
    assert_eq!(
        model.chips[0].transcript.cu_presence(),
        Some(PresenceSurface::Phone)
    );
    assert_eq!(
        model.projection.cu_presence(),
        Some(PresenceSurface::Screen)
    );
}
