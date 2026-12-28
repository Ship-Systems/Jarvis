//! Which Discord messages a daemon process has taken. Discord never resends
//! what a new gateway session missed, so a starting daemon reads its
//! conversations back and needs to know which messages nobody took.
use rusqlite::{params, Connection, OptionalExtension};

use crate::{Store, StoreResult};

const KEEP_MS: i64 = 7 * 24 * 3_600_000;
const KEEP_CLICKS_MS: i64 = 3_600_000;
/// Discord accepts the answer to an acknowledged click for 15 minutes.
const ACKNOWLEDGED_CLICK_MS: i64 = 14 * 60_000;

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
         );
         CREATE TABLE IF NOT EXISTS discord_recorded_clicks (
             interaction_id TEXT PRIMARY KEY,
             payload TEXT NOT NULL,
             recorded_at_ms INTEGER NOT NULL
         );
         CREATE TABLE IF NOT EXISTS discord_acknowledged_clicks (
             interaction_id TEXT PRIMARY KEY
         );
         CREATE TABLE IF NOT EXISTS discord_gateway_ready (
             role TEXT PRIMARY KEY,
             ready_at_ms INTEGER NOT NULL
         );",
    )
}

impl Store {
    /// The click relay saw this button, form or slash command.
    pub fn discord_record_click(&self, interaction_id: u64, payload: &str, now_ms: i64) -> StoreResult<()> {
        self.with_conn(|conn| {
            conn.execute("DELETE FROM discord_recorded_clicks WHERE recorded_at_ms < ?1", [now_ms - KEEP_CLICKS_MS])?;
            conn.execute(
                "DELETE FROM discord_acknowledged_clicks
                 WHERE interaction_id NOT IN (SELECT interaction_id FROM discord_recorded_clicks)",
                [],
            )?;
            conn.execute(
                "INSERT INTO discord_recorded_clicks (interaction_id, payload, recorded_at_ms)
                 VALUES (?1, ?2, ?3) ON CONFLICT(interaction_id) DO NOTHING",
                params![interaction_id.to_string(), payload, now_ms],
            )?;
            Ok(())
        })
    }

    /// The relay told Discord that the answer to a recorded click is coming.
    pub fn discord_click_acknowledged(&self, interaction_id: u64) -> StoreResult<()> {
        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO discord_acknowledged_clicks (interaction_id) VALUES (?1)
                 ON CONFLICT(interaction_id) DO NOTHING",
                [interaction_id.to_string()],
            )?;
            Ok(())
        })
    }

    /// Clicks that no process has taken ([`Self::discord_take_message`] with
    /// the interaction's ID) and Discord still accepts an answer to, oldest
    /// first: recorded since `since_ms`, or acknowledged and not much older.
    pub fn discord_untaken_clicks(&self, since_ms: i64) -> StoreResult<Vec<String>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare_cached(
                "SELECT payload FROM discord_recorded_clicks WHERE (recorded_at_ms >= ?1
                     OR (recorded_at_ms >= ?1 - ?2
                         AND interaction_id IN (SELECT interaction_id FROM discord_acknowledged_clicks)))
                 AND interaction_id NOT IN (SELECT message_id FROM discord_message_receipts)
                 ORDER BY recorded_at_ms, interaction_id",
            )?;
            let rows = stmt.query_map([since_ms, ACKNOWLEDGED_CLICK_MS], |row| row.get(0))?;
            rows.collect()
        })
    }

    /// The gateway connection of `role` ("daemon" or "relay") is up.
    pub fn discord_gateway_ready(&self, role: &str, now_ms: i64) -> StoreResult<()> {
        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO discord_gateway_ready (role, ready_at_ms) VALUES (?1, ?2)
                 ON CONFLICT(role) DO UPDATE SET ready_at_ms = excluded.ready_at_ms",
                params![role, now_ms],
            )?;
            Ok(())
        })
    }

    pub fn discord_gateway_ready_since(&self, role: &str, since_ms: i64) -> StoreResult<bool> {
        self.with_conn(|conn| {
            conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM discord_gateway_ready WHERE role = ?1 AND ready_at_ms >= ?2)",
                params![role, since_ms],
                |row| row.get(0),
            )
        })
    }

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
