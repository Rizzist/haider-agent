//! Select the route owned by this quota wait, never today's next-turn intent.
use super::*;

/// A model choice belongs to a wait only when committed while that run was
/// parked. Reconstruct its captured route, rather than combining its pair with
/// a newer session route. Explicit rebinds and completed quota admissions are
/// already represented by the active pair.
impl SessionHub {
    pub(crate) async fn restore_quota_wait_choice(
        &self,
        session_id: &SessionId,
        run_id: &RunId,
        metadata: &mut haider_protocol::session::SessionMetadataV1,
    ) -> Result<(), HaiderError> {
        let pair = self.run_output_pair(session_id, run_id).await?;
        if let Some(pair) = &pair {
            pair.restore_metadata(metadata)?;
            if pair.quota_resume_pending {
                return Ok(());
            }
        }
        let automatic_runs = self
            .inner
            .store
            .automatic_run_switches(session_id.clone())
            .await?;
        let mut cursor = 0;
        let mut waiting = false;
        let mut choice = None;
        loop {
            let page = self
                .inner
                .store
                .read_for(
                    haider_platform::phase_trace::StoreReadCaller::ProviderRebind,
                    session_id,
                    cursor,
                    256,
                )
                .await?;
            let count = page.len();
            for event in page {
                cursor = event.seq;
                if event.run_id.as_ref() == Some(run_id) {
                    match event.payload.decode_event() {
                        Ok(EventPayload::RunParked(_)) => {
                            waiting = true;
                            choice = None;
                        }
                        Ok(EventPayload::RunState(RunState::Waiting {
                            reason: haider_protocol::state::WaitReason::UsageLimit { .. },
                        })) if !waiting => {
                            waiting = true;
                            choice = None;
                        }
                        Ok(EventPayload::RunResumed(_)) => {
                            waiting = false;
                            choice = None;
                        }
                        Ok(EventPayload::RunState(state)) if state.is_terminal() => {
                            waiting = false;
                            choice = None;
                        }
                        _ => {}
                    }
                }
                if waiting
                    && event.run_id.is_none()
                    && !automatic_runs.contains_key(&event.seq)
                    && pair
                        .as_ref()
                        .is_none_or(|pair| event.seq > pair.latest_rebind_seq)
                    && let Some(selected) =
                        haider_protocol::session::ModelSelected::from_payload_value(&event.payload)
                    && !selected.route_only
                {
                    choice = Some((
                        event.seq,
                        selected,
                        event.payload.get("route_snapshot").cloned(),
                    ));
                }
            }
            if count < 256 {
                break;
            }
        }
        if let Some((seq, selected, route)) = choice {
            if let Some(route) = route {
                let route: haider_protocol::session::RunOutputRouteSnapshotV1 =
                    serde_json::from_value(route).map_err(|error| {
                        haider_protocol::session::run_route_history_unavailable(&format!(
                            "invalid quota choice route: {error}"
                        ))
                    })?;
                route.restore(metadata);
            } else {
                // Older model-selection facts still carry the fields needed to
                // reconstruct their route from the admitted run's witness.
                self.inner
                    .store
                    .session_output_pair_at(session_id.clone(), seq)
                    .await?
                    .ok_or_else(|| {
                        haider_protocol::session::run_route_history_unavailable(
                            "quota choice has no historical route",
                        )
                    })?
                    .route
                    .restore(metadata)?;
            }
            metadata.provider = selected.provider;
            metadata.model = selected.model;
            metadata.resolved_model = None;
            metadata.model_catalog_key = selected.model_catalog_key;
        }
        Ok(())
    }
}
