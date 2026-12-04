//! Posting state for the Linux notification helper. The D-Bus loop owns the
//! actual notification and Stop router; this state decides if it may post.

use std::future::Future;
use std::time::Duration;

/// A close that never receives the notification server's reply cannot
/// authorize an image capture. The caller emits the typed failure on Err.
pub(super) async fn confirm_close<F>(close: F, deadline: Duration) -> Result<(), String>
where
    F: Future<Output = Result<(), String>>,
{
    tokio::time::timeout(deadline, close)
        .await
        .map_err(|_| "desktop notification close timed out".to_owned())?
}

/// The settle delay is owed only when a popup actually existed. A burst
/// after the first close must neither re-post nor add 200 ms per capture.
pub(super) async fn conceal_popup<F>(had_popup: bool, close: F) -> Result<(), String>
where
    F: Future<Output = Result<(), String>>,
{
    confirm_close(close, Duration::from_millis(300)).await?;
    if had_popup {
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    Ok(())
}

#[derive(Default)]
pub(super) struct LinuxPopupState {
    concealed: bool,
    last_body: String,
    update_pending: bool,
}

impl LinuxPopupState {
    pub(super) fn show(&mut self, body: &str) -> bool {
        self.last_body = body.to_owned();
        self.update_pending |= self.concealed;
        !self.concealed
    }

    pub(super) fn pointer(&mut self, body: &str, due: bool) -> bool {
        self.last_body = body.to_owned();
        self.update_pending |= self.concealed;
        due && !self.concealed
    }

    pub(super) fn conceal(&mut self) {
        self.concealed = true;
    }

    pub(super) fn reveal(&mut self, active: bool, stopping: bool) -> Option<String> {
        let concealed = std::mem::take(&mut self.concealed);
        let update_pending = std::mem::take(&mut self.update_pending);
        if !concealed || !active || stopping {
            return None;
        }
        // Capture-only cycles must not announce presence again. Only an
        // actual Show/Pointer received while concealed needs a deferred post.
        update_pending.then(|| self.last_body.clone())
    }

    pub(super) fn hide(&mut self) {
        self.concealed = false;
        self.last_body.clear();
        self.update_pending = false;
    }
}

#[cfg(test)]
#[path = "overlay_linux_logic_tests.rs"]
mod tests;
