//! Task recovery reads live starts; explicit terminal reads select one task.
//! The coordinates track the same last-start/last-completion fold as the
//! journal oracle without materializing terminal history during submission.

use super::*;
use haider_protocol::ids::TaskId;
use haider_protocol::task::TaskEventPayload;

#[cfg(test)]
thread_local! {
    pub(super) static TASK_FACT_ROWS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

impl Store {
    pub fn task_adoption_facts(&self, session: &SessionId) -> StoreResult<Vec<RawEnvelope>> {
        let connection = self.connection()?;
        backfill_event_scopes(&connection)?;
        read_task_facts(
            &connection,
            session,
            "SELECT p.start_seq, e.envelope_json, e.event_id, e.committed_at_ms, p.task_id, 0
             FROM task_orphan_starts AS p
             LEFT JOIN events AS e ON e.session_id = p.session_id AND e.seq = p.start_seq
             WHERE p.session_id = ?1 ORDER BY e.seq",
            params![session.as_str()],
        )
    }

    /// Identity belongs to the session after a durable start, independently
    /// of completion or the live recovery cache. Decode only that start.
    pub fn task_started_fact(
        &self,
        session: &SessionId,
        task: &TaskId,
    ) -> StoreResult<Option<RawEnvelope>> {
        let connection = self.connection()?;
        backfill_event_scopes(&connection)?;
        Ok(read_task_facts(
            &connection,
            session,
            "SELECT p.start_seq, e.envelope_json, e.event_id,
                e.committed_at_ms, p.task_id, 0
             FROM task_fact_heads AS p
             LEFT JOIN events AS e ON e.session_id = p.session_id AND e.seq = p.start_seq
             WHERE p.session_id = ?1 AND p.task_id = ?2 AND p.start_seq IS NOT NULL",
            params![session.as_str(), task.as_str()],
        )?
        .into_iter()
        .next())
    }

    pub fn task_terminal_facts(
        &self,
        session: &SessionId,
        task: &TaskId,
    ) -> StoreResult<Vec<RawEnvelope>> {
        let connection = self.connection()?;
        backfill_event_scopes(&connection)?;
        read_task_facts(
            &connection,
            session,
            "SELECT p.start_seq AS fact_seq, e.envelope_json, e.event_id,
                e.committed_at_ms, p.task_id, 0
             FROM task_fact_heads AS p
             LEFT JOIN events AS e ON e.session_id = p.session_id AND e.seq = p.start_seq
             WHERE p.session_id = ?1 AND p.task_id = ?2
                AND p.start_seq IS NOT NULL AND p.completed_seq IS NOT NULL
             UNION ALL
             SELECT p.completed_seq AS fact_seq, e.envelope_json, e.event_id,
                e.committed_at_ms, p.task_id, 1
             FROM task_fact_heads AS p
             LEFT JOIN events AS e ON e.session_id = p.session_id AND e.seq = p.completed_seq
             WHERE p.session_id = ?1 AND p.task_id = ?2
                AND p.start_seq IS NOT NULL AND p.completed_seq IS NOT NULL
             ORDER BY fact_seq",
            params![session.as_str(), task.as_str()],
        )
    }

    /// Preserve task-completion steering's most recently changed live run,
    /// including its exact branch, without decoding terminal run history.
    pub fn task_active_run(
        &self,
        session: &SessionId,
    ) -> StoreResult<Option<(RunId, Option<BranchId>)>> {
        let _phase = haider_platform::phase_trace::store_scope_for(
            haider_platform::phase_trace::Phase::StoreQueryPoint,
            haider_platform::phase_trace::StoreReadCaller::Tasks,
        );
        let connection = self.connection()?;
        match require_session(&connection, session) {
            Ok(()) => {}
            Err(error) if error.code == ErrorCode::SessionNotFound => return Ok(None),
            Err(error) => return Err(error),
        }
        let (heads, _) = checked_live_run_heads(&connection, session, None)?;
        Ok(heads
            .into_iter()
            .filter(|(_, head)| {
                head.state != RunState::Cancelling && head.state != RunState::Queued
            })
            .max_by_key(|(_, head)| head.state_seq)
            .map(|(run, head)| (run, head.branch_id)))
    }
}

pub(super) fn project_task_facts(
    connection: &Connection,
    envelope: &RawEnvelope,
) -> StoreResult<()> {
    if !matches!(payload_kind(envelope), "task_started" | "task_completed") {
        return Ok(());
    }
    let Some(fact) = TaskEventPayload::from_payload_value(&envelope.payload) else {
        return Ok(());
    };
    let seq = to_sqlite_integer(envelope.seq)?;
    match fact {
        TaskEventPayload::TaskStarted(started) => {
            connection
                .execute(
                    "INSERT INTO task_fact_heads(session_id, task_id, start_seq)
                 VALUES (?1, ?2, ?3)
                 ON CONFLICT(session_id, task_id) DO UPDATE SET start_seq = excluded.start_seq",
                    params![envelope.session_id.as_str(), started.task.as_str(), seq],
                )
                .map_err(map_sqlite_error)?;
            // The journal oracle retains any completion even if a later start
            // reuses the ID. Do not turn that terminal task into an orphan.
            connection
                .execute(
                    "INSERT INTO task_orphan_starts(session_id, task_id, start_seq)
                 SELECT session_id, task_id, start_seq FROM task_fact_heads
                 WHERE session_id = ?1 AND task_id = ?2 AND completed_seq IS NULL
                 ON CONFLICT(session_id, task_id) DO UPDATE SET start_seq = excluded.start_seq",
                    params![envelope.session_id.as_str(), started.task.as_str()],
                )
                .map_err(map_sqlite_error)?;
        }
        TaskEventPayload::TaskCompleted(completed) => {
            connection.execute(
                "INSERT INTO task_fact_heads(session_id, task_id, completed_seq)
                 VALUES (?1, ?2, ?3)
                 ON CONFLICT(session_id, task_id) DO UPDATE SET completed_seq = excluded.completed_seq",
                params![envelope.session_id.as_str(), completed.task.as_str(), seq],
            ).map_err(map_sqlite_error)?;
            connection
                .execute(
                    "DELETE FROM task_orphan_starts WHERE session_id = ?1 AND task_id = ?2",
                    params![envelope.session_id.as_str(), completed.task.as_str()],
                )
                .map_err(map_sqlite_error)?;
        }
    }
    Ok(())
}

fn read_task_facts<P: rusqlite::Params>(
    connection: &Connection,
    session: &SessionId,
    sql: &str,
    parameters: P,
) -> StoreResult<Vec<RawEnvelope>> {
    use haider_platform::phase_trace::{Phase, StoreReadCaller, store_scope_for};
    let mut query_phase = store_scope_for(Phase::StoreQueryPoint, StoreReadCaller::Tasks);
    let mut decode_phase = query_phase
        .enabled()
        .then(|| store_scope_for(Phase::StoreEventDecode, StoreReadCaller::Tasks));
    let mut statement = connection.prepare_cached(sql).map_err(map_sqlite_error)?;
    let mut rows = statement.query(parameters).map_err(map_sqlite_error)?;
    let mut envelopes = Vec::new();
    while let Some(row) = rows.next().map_err(map_sqlite_error)? {
        let seq: i64 = row.get(0).map_err(map_sqlite_error)?;
        // LEFT JOIN retains a damaged coordinate so NULL authority fails closed
        // instead of quietly hiding a live or requested terminal task.
        let envelope = decode_envelope_column(connection, row, 1)
            .map_err(|error| corrupt(format!("invalid projected task fact: {error}")))?;
        let event_id: String = row.get(2).map_err(map_sqlite_error)?;
        let committed_at_ms: i64 = row.get(3).map_err(map_sqlite_error)?;
        let projected_task: String = row.get(4).map_err(map_sqlite_error)?;
        validate_stored_envelope(session, seq, &event_id, committed_at_ms, &envelope)?;
        let expected_kind: i64 = row.get(5).map_err(map_sqlite_error)?;
        let task = match (
            expected_kind,
            TaskEventPayload::from_payload_value(&envelope.payload),
        ) {
            (0, Some(TaskEventPayload::TaskStarted(started))) => started.task,
            (1, Some(TaskEventPayload::TaskCompleted(completed))) => completed.task,
            _ => {
                return Err(corrupt(
                    "task projection references the wrong task fact kind",
                ));
            }
        };
        if task.as_str() != projected_task {
            return Err(corrupt("task projection references a different task"));
        }
        let weight = envelope_weight_bytes(&envelope);
        query_phase.note_rows_read(1);
        query_phase.note_payload_bytes(weight);
        if let Some(phase) = decode_phase.as_mut() {
            phase.note_rows_read(1);
            phase.note_payload_bytes(weight);
            phase.note_event_decoded();
        }
        #[cfg(test)]
        TASK_FACT_ROWS.with(|count| count.set(count.get().saturating_add(1)));
        envelopes.push(envelope);
    }
    canonicalize_reply_page(&mut envelopes);
    Ok(envelopes)
}
