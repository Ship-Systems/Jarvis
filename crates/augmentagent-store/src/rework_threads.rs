//! #3491 (spec D6) — "Rework in full mode" threads: one Discord thread per
//! approval card, so a second press links to the same conversation.
use crate::{Store, StoreResult};
use rusqlite::{params, OptionalExtension};

const TABLE: &str = "CREATE TABLE IF NOT EXISTS rework_threads (\
    action_id TEXT PRIMARY KEY,\
    thread_id TEXT NOT NULL UNIQUE,\
    created_at_ms INTEGER NOT NULL)";

impl Store {
    /// Record `thread_id` as the rework thread for `action_id`, unless the
    /// card already has one. Returns the card's rework thread either way.
    pub fn record_rework_thread(&self, action_id: &str, thread_id: u64) -> StoreResult<u64> {
        let now = chrono::Utc::now().timestamp_millis();
        let stored: String = self.with_conn(|c| {
            c.execute_batch(TABLE)?;
            c.execute(
                "INSERT OR IGNORE INTO rework_threads (action_id, thread_id, created_at_ms) VALUES (?1, ?2, ?3)",
                params![action_id, thread_id.to_string(), now],
            )?;
            c.query_row(
                "SELECT thread_id FROM rework_threads WHERE action_id = ?1",
                params![action_id],
                |row| row.get(0),
            )
        })?;
        Ok(stored.parse().unwrap_or(thread_id))
    }

    /// The card's rework thread, if it has one.
    pub fn rework_thread(&self, action_id: &str) -> StoreResult<Option<u64>> {
        let stored: Option<String> = self.with_conn(|c| {
            c.execute_batch(TABLE)?;
            c.query_row(
                "SELECT thread_id FROM rework_threads WHERE action_id = ?1",
                params![action_id],
                |row| row.get(0),
            )
            .optional()
        })?;
        Ok(stored.and_then(|id| id.parse().ok()))
    }

    /// The card a rework thread belongs to, if `thread_id` is one.
    pub fn rework_card_for_thread(&self, thread_id: u64) -> StoreResult<Option<String>> {
        Ok(self.with_conn(|c| {
            c.execute_batch(TABLE)?;
            c.query_row(
                "SELECT action_id FROM rework_threads WHERE thread_id = ?1",
                params![thread_id.to_string()],
                |row| row.get(0),
            )
            .optional()
        })?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_card_keeps_its_first_rework_thread_and_lookups_go_both_ways() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("data.db")).unwrap();
        assert_eq!(store.rework_thread("act-1").unwrap(), None);
        assert_eq!(store.record_rework_thread("act-1", 111).unwrap(), 111);
        assert_eq!(store.record_rework_thread("act-1", 222).unwrap(), 111, "a second press keeps the first thread");
        assert_eq!(store.rework_thread("act-1").unwrap(), Some(111));
        assert_eq!(store.rework_card_for_thread(111).unwrap().as_deref(), Some("act-1"));
        assert_eq!(store.rework_card_for_thread(222).unwrap(), None);
    }
}
