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
