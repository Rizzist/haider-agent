#![allow(clippy::unwrap_used)]
use haider_protocol::presence::PresenceSurface;

#[test]
fn presence_surface_wire_bytes_and_labels_are_unchanged() {
    for (surface, json, noun, badge) in [
        (
            PresenceSurface::Screen,
            "\"screen\"",
            "screen",
            "Haider is controlling this screen",
        ),
        (
            PresenceSurface::Phone,
            "\"phone\"",
            "phone",
            "Haider is controlling your phone",
        ),
        (
            PresenceSurface::Browser,
            "\"browser\"",
            "browser",
            "Haider is controlling this browser",
        ),
    ] {
        assert_eq!(serde_json::to_string(&surface).unwrap(), json);
        assert_eq!(
            serde_json::from_str::<PresenceSurface>(json).unwrap(),
            surface
        );
        assert_eq!(surface.noun(), noun);
        assert_eq!(surface.badge_label(), badge);
    }
}

#[test]
fn shared_surface_preserves_named_actor_labels_with_and_without_emoji() {
    for (surface, emoji, object) in [
        (PresenceSurface::Screen, "🖥️", "your screen"),
        (PresenceSurface::Phone, "📱", "your phone"),
        (PresenceSurface::Browser, "🌐", "this browser"),
    ] {
        assert_eq!(
            surface.actor_label("Ammar", true),
            format!("{emoji} Ammar is using {object}")
        );
        assert_eq!(
            surface.actor_label("Ammar", false),
            format!("Ammar is using {object}")
        );
    }
}
