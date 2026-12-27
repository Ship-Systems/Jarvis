//! Durable per-account health for the outbound Gmail observer.

use rusqlite::{params, Connection, OptionalExtension};

use crate::redact;
use crate::store::{Store, StoreResult};

/// Failed polls in a row that stop looking like a passing outage.
pub const FAILING_AFTER: u32 = 3;

pub(crate) fn migrate(conn: &Connection) -> StoreResult<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS outbound_observer_health (
            entity_id TEXT PRIMARY KEY,
            last_ok_ms INTEGER,
            last_failure_ms INTEGER,
            consecutive_failures INTEGER NOT NULL DEFAULT 0,
            last_error TEXT
        )",
    )?;
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutboundObserverHealth {
    pub entity_id: String,
    pub last_ok_ms: Option<i64>,
    pub last_failure_ms: Option<i64>,
    pub consecutive_failures: u32,
    pub last_error: Option<String>,
}

impl Store {
    pub fn record_outbound_poll_ok(&self, entity_id: &str, now_ms: i64) -> StoreResult<()> {
        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO outbound_observer_health
                 (entity_id, last_ok_ms, consecutive_failures)
                 VALUES (?1, ?2, 0)
                 ON CONFLICT(entity_id) DO UPDATE SET
                   last_ok_ms = excluded.last_ok_ms, consecutive_failures = 0",
                params![entity_id, now_ms],
            )?;
            Ok(())
        })
    }

    pub fn record_outbound_poll_failure(
        &self,
        entity_id: &str,
        error: &str,
        now_ms: i64,
    ) -> StoreResult<u32> {
        let error = redact::mask(error).chars().take(200).collect::<String>();
        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO outbound_observer_health
                 (entity_id, last_failure_ms, consecutive_failures, last_error)
                 VALUES (?1, ?2, 1, ?3)
                 ON CONFLICT(entity_id) DO UPDATE SET
                   last_failure_ms = excluded.last_failure_ms,
                   consecutive_failures = outbound_observer_health.consecutive_failures + 1,
                   last_error = excluded.last_error",
                params![entity_id, now_ms, error],
            )?;
            conn.query_row(
                "SELECT consecutive_failures FROM outbound_observer_health WHERE entity_id = ?1",
                params![entity_id],
                |row| row.get(0),
            )
        })
    }

    pub fn outbound_observer_health(
        &self,
        entity_id: &str,
    ) -> StoreResult<Option<OutboundObserverHealth>> {
        self.with_conn(|conn| {
            conn.query_row(
                "SELECT entity_id, last_ok_ms, last_failure_ms, consecutive_failures, last_error
                 FROM outbound_observer_health WHERE entity_id = ?1",
                params![entity_id],
                |row| {
                    Ok(OutboundObserverHealth {
                        entity_id: row.get(0)?,
                        last_ok_ms: row.get(1)?,
                        last_failure_ms: row.get(2)?,
                        consecutive_failures: row.get(3)?,
                        last_error: row.get(4)?,
                    })
                },
            )
            .optional()
        })
    }
}
