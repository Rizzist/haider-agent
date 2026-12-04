//! Small durable attach facts, independent of the evictable observe digest.

use super::*;
use haider_protocol::context::ContextFootprint;
use haider_protocol::item::ItemEvent;
use haider_protocol::task::TaskEventPayload;

#[derive(Debug, Clone)]
pub struct SessionReadSnapshot {
    pub head_seq: u64,
    pub running_tasks: Vec<(String, String)>,
    pub latest_context_footprint: Option<ContextFootprint>,
}

#[cfg(test)]
thread_local! {
    pub(super) static SNAPSHOT_FACT_ROWS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

impl Store {
    /// Reads a coherent head and its live task/footprint facts under the same
    /// connection lock that serializes append. An observe-cache eviction or
    /// an append racing the request cannot turn this into a journal replay.
    pub fn session_read_snapshot(
        &self,
        session_id: &SessionId,
    ) -> StoreResult<Option<SessionReadSnapshot>> {
        let mut phase = haider_platform::phase_trace::store_scope_for(
            haider_platform::phase_trace::Phase::StoreQueryPoint,
            haider_platform::phase_trace::StoreReadCaller::SessionHubRpc,
        );
        let connection = self.connection()?;
        backfill_event_scopes(&connection)?;
        let head_seq = latest_seq_in_connection(&connection, session_id)?;
        if head_seq == 0 {
            return Ok(None);
        }
        let mut statement = connection
            .prepare_cached(
                "SELECT task_id, name FROM session_read_live_tasks
                 WHERE session_id = ?1 ORDER BY task_id",
            )
            .map_err(map_sqlite_error)?;
        let running_tasks = statement
            .query_map([session_id.as_str()], |row| Ok((row.get(0)?, row.get(1)?)))
            .map_err(map_sqlite_error)?
            .collect::<Result<Vec<(String, String)>, _>>()
            .map_err(map_sqlite_error)?;
        let footprint_json: Option<String> = connection
            .query_row(
                "SELECT footprint_json FROM session_read_footprints WHERE session_id = ?1",
                [session_id.as_str()],
                |row| row.get(0),
            )
            .optional()
            .map_err(map_sqlite_error)?;
        let fact_rows = running_tasks.len() + usize::from(footprint_json.is_some());
        phase.note_rows_read(fact_rows);
        #[cfg(test)]
        SNAPSHOT_FACT_ROWS.with(|rows| rows.set(rows.get().saturating_add(fact_rows)));
        let latest_context_footprint = footprint_json
            .map(|json| {
                serde_json::from_str(&json)
                    .map_err(|error| corrupt(format!("invalid session-read footprint: {error}")))
            })
            .transpose()?;
        Ok(Some(SessionReadSnapshot {
            head_seq,
            running_tasks,
            latest_context_footprint,
        }))
    }
}

pub(super) fn project_snapshot_facts(
    connection: &Connection,
    envelope: &RawEnvelope,
) -> StoreResult<()> {
    if matches!(payload_kind(envelope), "task_started" | "task_completed")
        && let Some(fact) = TaskEventPayload::from_payload_value(&envelope.payload)
    {
        match fact {
            TaskEventPayload::TaskStarted(started) => {
                // Match the live fold's first-start-wins duplicate behavior.
                connection
                    .execute(
                        "INSERT OR IGNORE INTO session_read_live_tasks(session_id, task_id, name)
                         VALUES (?1, ?2, ?3)",
                        params![
                            envelope.session_id.as_str(),
                            started.task.as_str(),
                            started.name
                        ],
                    )
                    .map_err(map_sqlite_error)?;
            }
            TaskEventPayload::TaskCompleted(completed) => {
                connection
                    .execute(
                        "DELETE FROM session_read_live_tasks WHERE session_id = ?1 AND task_id = ?2",
                        params![envelope.session_id.as_str(), completed.task.as_str()],
                    )
                    .map_err(map_sqlite_error)?;
            }
        }
    }
    // Inspect the carrier before decoding: provider-view items can be large.
    if payload_kind(envelope) == "item"
        && envelope
            .payload
            .get("event")
            .and_then(serde_json::Value::as_str)
            == Some("completed")
        && envelope.payload.get("item").is_some_and(|item| {
            item.get("item").and_then(serde_json::Value::as_str) == Some("extension")
                && item.get("kind").and_then(serde_json::Value::as_str)
                    == Some(haider_protocol::context::CONTEXT_FOOTPRINT_EXTENSION_KIND)
        })
        && let Ok(EventPayload::Item(ItemEvent::Completed { item, .. })) =
            envelope.payload.decode_event()
        && let Some(footprint) = ContextFootprint::from_extension_item(&item)
    {
        let json = serde_json::to_string(&footprint).map_err(|error| corrupt(error.to_string()))?;
        connection
            .execute(
                "INSERT INTO session_read_footprints(session_id, footprint_json) VALUES (?1, ?2)
                 ON CONFLICT(session_id) DO UPDATE SET footprint_json = excluded.footprint_json",
                params![envelope.session_id.as_str(), json],
            )
            .map_err(map_sqlite_error)?;
    }
    Ok(())
}
