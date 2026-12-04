//! Shallow selectors for commit-time reducers. Opaque additive item bodies
//! must not be cloned merely to discover that a reducer does not consume them.

use haider_protocol::envelope::RawPayload;

pub(crate) fn completed_extension_kind(payload: &RawPayload) -> Option<&str> {
    if payload.get("type")?.as_str()? != "item" || payload.get("event")?.as_str()? != "completed" {
        return None;
    }
    let item = payload.get("item")?;
    if item.get("item")?.as_str()? != "extension" {
        return None;
    }
    item.get("kind")?.as_str()
}
