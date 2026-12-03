//! Current or explicitly named delegation facts, without terminal-history replay.

use super::*;
use haider_platform::phase_trace::{Phase, StoreReadCaller, store_scope_for};

#[cfg(test)]
thread_local! {
    pub(super) static DELEGATION_EVENT_ROWS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

impl Store {
    /// Select the newest eligible state, preserving queued-child steering.
    pub fn delegation_active_run(
        &self,
        session: &SessionId,
    ) -> StoreResult<Option<(RunId, RunState)>> {
        let _phase = store_scope_for(Phase::StoreQueryPoint, StoreReadCaller::Delegation);
        let connection = self.connection()?;
        require_session(&connection, session)?;
        let (heads, _) = checked_live_run_heads(&connection, session, None)?;
        Ok(heads
            .into_iter()
            .filter(|(_, head)| head.state_seq.is_some() && head.state != RunState::Cancelling)
            .max_by_key(|(_, head)| head.state_seq)
            .map(|(run, head)| (run, head.state)))
    }

    /// Deterministic message and parent-projection IDs already name the facts
    /// needed for replay. Select those IDs, retaining journal sequence order.
    pub fn delegation_events_by_ids(
        &self,
        session: &SessionId,
        event_ids: &[EventId],
    ) -> StoreResult<Vec<RawEnvelope>> {
        let connection = self.connection()?;
        require_session(&connection, session)?;
        let mut events = Vec::new();
        let mut selected = HashSet::new();
        for id in event_ids {
            if !selected.insert(id.as_str()) {
                continue;
            }
            events.extend(read_delegation_events(
                &connection,
                session,
                "SELECT seq, envelope_json, event_id, committed_at_ms
                 FROM events WHERE session_id = ?1 AND event_id = ?2",
                params![session.as_str(), id.as_str()],
            )?);
        }
        events.sort_by_key(|event| event.seq);
        canonicalize_reply_page(&mut events);
        Ok(events)
    }

    pub fn delegation_headless_configurations(
        &self,
        session: &SessionId,
        run: &RunId,
    ) -> StoreResult<Vec<RawEnvelope>> {
        let connection = self.connection()?;
        require_session(&connection, session)?;
        backfill_event_scopes(&connection)?;
        let events = read_delegation_events(
            &connection,
            session,
            "SELECT event.seq, event.envelope_json, event.event_id, event.committed_at_ms
             FROM event_scopes AS scope INDEXED BY event_scopes_run
             JOIN events AS event ON event.session_id = scope.session_id AND event.seq = scope.seq
             WHERE scope.session_id = ?1 AND scope.run_id = ?2
                AND event.payload_kind = 'headless_run_configured'
             ORDER BY event.seq",
            params![session.as_str(), run.as_str()],
        )?;
        validate_delegation_run(&events, run)?;
        Ok(events)
    }

    /// Collector projections and menu answers belong to the named parent
    /// run. Page that run directly instead of replaying earlier parent turns.
    pub fn delegation_run_events(
        &self,
        session: &SessionId,
        run: &RunId,
        since_seq: u64,
        limit: usize,
    ) -> StoreResult<Vec<RawEnvelope>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let connection = self.connection()?;
        require_session(&connection, session)?;
        backfill_event_scopes(&connection)?;
        let events = read_delegation_events(
            &connection,
            session,
            "SELECT event.seq, event.envelope_json, event.event_id, event.committed_at_ms
             FROM event_scopes AS scope INDEXED BY event_scopes_run
             JOIN events AS event ON event.session_id = scope.session_id AND event.seq = scope.seq
             WHERE scope.session_id = ?1 AND scope.run_id = ?2 AND scope.seq > ?3
             ORDER BY scope.seq LIMIT ?4",
            params![
                session.as_str(),
                run.as_str(),
                to_sqlite_integer(since_seq)?,
                i64::try_from(limit).unwrap_or(i64::MAX),
            ],
        )?;
        validate_delegation_run(&events, run)?;
        Ok(events)
    }

    /// Preserve the journal oracle's minimum committed time, even when wall
    /// time went backwards or a legacy import reordered timestamps.
    pub fn delegation_parent_start_ms(
        &self,
        session: &SessionId,
        run: &RunId,
    ) -> StoreResult<Option<u64>> {
        let connection = self.connection()?;
        require_session(&connection, session)?;
        backfill_event_scopes(&connection)?;
        let events = read_delegation_events(
            &connection,
            session,
            "SELECT event.seq, event.envelope_json, event.event_id, event.committed_at_ms
             FROM event_scopes AS scope INDEXED BY event_scopes_run
             JOIN events AS event ON event.session_id = scope.session_id AND event.seq = scope.seq
             WHERE scope.session_id = ?1 AND scope.run_id = ?2
             ORDER BY event.committed_at_ms, event.seq LIMIT 1",
            params![session.as_str(), run.as_str()],
        )?;
        validate_delegation_run(&events, run)?;
        Ok(events.first().map(|event| event.committed_at_ms))
    }
}

fn validate_delegation_run(events: &[RawEnvelope], run: &RunId) -> StoreResult<()> {
    if events
        .iter()
        .any(|event| event.run_id.as_ref() != Some(run))
    {
        return Err(corrupt("delegation scope references a different run"));
    }
    Ok(())
}

fn read_delegation_events<P: rusqlite::Params>(
    connection: &Connection,
    session: &SessionId,
    sql: &str,
    parameters: P,
) -> StoreResult<Vec<RawEnvelope>> {
    let mut query_phase = store_scope_for(Phase::StoreQueryPoint, StoreReadCaller::Delegation);
    let mut decode_phase = query_phase
        .enabled()
        .then(|| store_scope_for(Phase::StoreEventDecode, StoreReadCaller::Delegation));
    let mut statement = connection.prepare_cached(sql).map_err(map_sqlite_error)?;
    let mut rows = statement.query(parameters).map_err(map_sqlite_error)?;
    let mut events = Vec::new();
    while let Some(row) = rows.next().map_err(map_sqlite_error)? {
        let seq: i64 = row.get(0).map_err(map_sqlite_error)?;
        let event = decode_envelope_column(connection, row, 1)
            .map_err(|error| corrupt(format!("invalid selected delegation fact: {error}")))?;
        let event_id: String = row.get(2).map_err(map_sqlite_error)?;
        let committed_at_ms: i64 = row.get(3).map_err(map_sqlite_error)?;
        validate_stored_envelope(session, seq, &event_id, committed_at_ms, &event)?;
        let weight = envelope_weight_bytes(&event);
        query_phase.note_rows_read(1);
        query_phase.note_payload_bytes(weight);
        if let Some(phase) = decode_phase.as_mut() {
            phase.note_rows_read(1);
            phase.note_payload_bytes(weight);
            phase.note_event_decoded();
        }
        #[cfg(test)]
        DELEGATION_EVENT_ROWS.with(|count| count.set(count.get().saturating_add(1)));
        events.push(event);
    }
    Ok(events)
}
