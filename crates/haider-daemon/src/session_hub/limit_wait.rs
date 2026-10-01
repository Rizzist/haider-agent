//! Stop-all owns the selected run's child trees, including durable quota parks.
use super::rpc::agent_cancel_command;
use super::*;
use haider_protocol::ids::RunId;

impl SessionHub {
    /// Runs that entered quota waiting outlive launcher linger without changing the existing
    /// absolute retirement deadline for ordinary stalled/cancelling runs.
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

    pub(crate) async fn cancel_headless_run_descendants(
        &self,
        session_id: &SessionId,
        run_id: &RunId,
        command_id: &str,
    ) -> Result<(), HaiderError> {
        let mut pending = self
            .delegations_for_parent_run(session_id.clone(), run_id.clone())
            .await?;
        let mut children = Vec::new();
        while let Some(child) = pending.pop() {
            pending.extend(
                self.delegations_for_parent_run(
                    child.child_session_id.clone(),
                    child.child_run_id.clone(),
                )
                .await?,
            );
            children.push(child);
        }
        // Child-first cancellation keeps a parent's collector from winning
        // over the explicit stop-all receipt for a parked descendant.
        for child in children.into_iter().rev() {
            if matches!(
                child.state,
                haider_core::DelegationState::Reported | haider_core::DelegationState::Collected
            ) {
                // A failed launch can be reported without ever accepting a
                // child run. Its bookkeeping must not block stopping the main.
                continue;
            }
            let child_command = format!("{command_id}-stop-child-{}", child.agent_id);
            let command = agent_cancel_command(
                &child,
                &child_command,
                "stop_all",
                self.worker_generation(),
                self.device_id(),
            )?;
            match self.cancel_internal_turn(command).await {
                Ok(_) => {}
                Err(error)
                    if child.state == haider_core::DelegationState::Spawned
                        && error.code == ErrorCode::RunNotActive =>
                {
                    // The link can precede its first accepted child turn.
                    // Preserve the base's parent-cancel/launch recovery rather
                    // than blocking the main stop on an unaccepted run.
                }
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }
}
