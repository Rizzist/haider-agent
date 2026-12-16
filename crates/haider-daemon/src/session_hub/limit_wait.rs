//! Durable quota parks retain live daemon ownership.
use super::*;

impl SessionHub {
    /// Runs that entered quota waiting outlive launcher linger, including
    /// degraded-endpoint retirement. Ordinary live work follows the shared
    /// durable-quiescence and detached-delivery rules.
    pub(crate) async fn daemon_has_live_limit_wait_runs(&self) -> Result<bool, SessionHubError> {
        for session_id in self.session_ids().await? {
            if self
                .session_has_run_state_matching(&session_id, |state, limit_wait_seen| {
                    limit_wait_seen && !state.is_terminal()
                })
                .await?
            {
                return Ok(true);
            }
        }
        Ok(false)
    }
}
