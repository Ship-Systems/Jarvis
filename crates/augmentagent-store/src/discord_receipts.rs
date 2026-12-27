//! Which Discord messages a daemon process has taken. Discord never resends
//! what a new gateway session missed, so a starting daemon reads its
//! conversations back and needs to know which messages nobody took.
use rusqlite::{params, Connection, OptionalExtension};

use crate::{Store, StoreResult};

const KEEP_MS: i64 = 7 * 24 * 3_600_000;

pub(crate) fn migrate(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS discord_message_receipts (
             message_id TEXT PRIMARY KEY,
             channel_id TEXT NOT NULL,
             taken_at_ms INTEGER NOT NULL
         );
         CREATE INDEX IF NOT EXISTS idx_discord_message_receipts_taken
             ON discord_message_receipts(taken_at_ms);
         CREATE TABLE IF NOT EXISTS discord_receipts_start (
             id INTEGER PRIMARY KEY CHECK(id = 1),
             since_ms INTEGER NOT NULL
         );",
    )
}

impl Store {
    /// Take a message. `false` when it was already taken, by any process.
    pub fn discord_take_message(&self, message_id: u64, channel_id: u64, now_ms: i64) -> StoreResult<bool> {
        self.with_conn(|conn| {
            conn.execute("DELETE FROM discord_message_receipts WHERE taken_at_ms < ?1", [now_ms - KEEP_MS])?;
            let new = conn.execute(
                "INSERT INTO discord_message_receipts (message_id, channel_id, taken_at_ms)
                 VALUES (?1, ?2, ?3) ON CONFLICT(message_id) DO NOTHING",
                params![message_id.to_string(), channel_id.to_string(), now_ms],
            )?;
            Ok(new == 1)
        })
    }

    /// Give a taken message back: it waits behind a running turn, and only the
    /// process that starts its turn takes it (#390).
    pub fn discord_release_message(&self, message_id: u64) -> StoreResult<()> {
        self.with_conn(|conn| {
            conn.execute("DELETE FROM discord_message_receipts WHERE message_id = ?1", [message_id.to_string()])
                .map(|_| ())
        })
    }

    pub fn discord_message_taken(&self, message_id: u64) -> StoreResult<bool> {
        self.with_conn(|conn| {
            conn.query_row(
                "SELECT 1 FROM discord_message_receipts WHERE message_id = ?1",
                [message_id.to_string()],
                |_| Ok(()),
            )
            .optional()
            .map(|row| row.is_some())
        })
    }

    /// The time from which untaken messages count as missed: `max_age_ms` ago,
    /// but never before receipts began (the first call), because messages
    /// answered by an older build have none.
    pub fn discord_catch_up_since(&self, now_ms: i64, max_age_ms: i64) -> StoreResult<i64> {
        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO discord_receipts_start (id, since_ms) VALUES (1, ?1) ON CONFLICT(id) DO NOTHING",
                [now_ms],
            )?;
            let began: i64 =
                conn.query_row("SELECT since_ms FROM discord_receipts_start WHERE id = 1", [], |row| row.get(0))?;
            Ok(began.max(now_ms - max_age_ms))
        })
    }
}
