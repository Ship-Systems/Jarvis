//! #3655 — Gmail that was stored but never triaged. The inbound poll reaches
//! back only to its last successful fetch, so a message whose triage failed
//! during a longer outage was never looked at again. This module finds those
//! rows and keeps the durable attempt count.
//!
//! Only rows stored after the feature first ran count, so the first deploy
//! does not answer old mail.
use rusqlite::{params, Connection, OptionalExtension};

use crate::{Email, Store, StoreResult};

const HOUR_MS: i64 = 60 * 60 * 1000;
/// The ordinary poll retries a newer row by itself.
pub const TRIAGE_RETRY_MIN_AGE_MS: i64 = HOUR_MS;
/// Past this a row is flagged instead of retried.
pub const TRIAGE_RETRY_MAX_AGE_MS: i64 = 7 * 24 * HOUR_MS;

pub(crate) fn migrate(conn: &Connection) -> StoreResult<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS email_triage_retry_start (
            id INTEGER PRIMARY KEY CHECK(id = 1),
            started_at_ms INTEGER NOT NULL);
         CREATE TABLE IF NOT EXISTS email_triage_retries (
            message_id TEXT PRIMARY KEY,
            attempts INTEGER NOT NULL);",
    )?;
    Ok(())
}

impl Store {
    /// When the retry pass first ran; `now_ms` is recorded on the first call.
    pub fn triage_retry_started_ms(&self, now_ms: i64) -> StoreResult<i64> {
        self.with_conn(|c| {
            c.execute(
                "INSERT OR IGNORE INTO email_triage_retry_start(id, started_at_ms) VALUES (1, ?1)",
                [now_ms],
            )?;
            c.query_row(
                "SELECT started_at_ms FROM email_triage_retry_start WHERE id = 1",
                [],
                |r| r.get(0),
            )
        })
    }

    /// Untriaged Gmail due another try, oldest first: stored between an hour
    /// and seven days ago, for an active account, with no `actions` row.
    pub fn untriaged_emails(&self, now_ms: i64, limit: usize) -> StoreResult<Vec<Email>> {
        self.untriaged(
            now_ms,
            now_ms - TRIAGE_RETRY_MAX_AGE_MS,
            now_ms - TRIAGE_RETRY_MIN_AGE_MS,
            limit,
        )
    }

    /// Untriaged Gmail that ran out of time, oldest first.
    pub fn expired_untriaged_emails(&self, now_ms: i64, limit: usize) -> StoreResult<Vec<Email>> {
        self.untriaged(now_ms, i64::MIN, now_ms - TRIAGE_RETRY_MAX_AGE_MS - 1, limit)
    }

    /// Rows first seen in `[from_ms, to_ms]`.
    fn untriaged(
        &self,
        now_ms: i64,
        from_ms: i64,
        to_ms: i64,
        limit: usize,
    ) -> StoreResult<Vec<Email>> {
        let from_ms = from_ms.max(self.triage_retry_started_ms(now_ms)?);
        self.with_conn(|c| {
            c.prepare(&format!(
                "SELECT e.messageId, e.threadId, e.fromEmail, e.subject, COALESCE(e.body, ''),
                        COALESCE(e.receivedAt, ''), e.accountEntityId, e.kind
                   FROM emails e
                  WHERE e.platform = 'gmail' AND e.agentProcessedAt IS NULL
                    AND NOT {draft}
                    AND e.firstSeenAt BETWEEN ?1 AND ?2
                    AND EXISTS (SELECT 1 FROM gmail_accounts g
                                 WHERE g.entityId = e.accountEntityId AND g.active = 1)
                    AND NOT EXISTS (SELECT 1 FROM actions a WHERE a.messageId = e.messageId)
                  ORDER BY e.firstSeenAt, e.messageId LIMIT ?3",
                draft = crate::draft_rows::draft_row_sql("e")
            ))?
            .query_map(
                params![from_ms, to_ms, i64::try_from(limit).unwrap_or(i64::MAX)],
                |r| {
                    Ok(Email {
                        attachments: Vec::new(),
                        to: String::new(),
                        cc: String::new(),
                        message_id: r.get(0)?,
                        thread_id: r.get(1)?,
                        from: r.get(2)?,
                        subject: r.get(3)?,
                        body: r.get(4)?,
                        date: r.get(5)?,
                        account_entity_id: r.get(6)?,
                        platform: "gmail".into(),
                        kind: r.get::<_, Option<String>>(7)?.unwrap_or_default(),
                    })
                },
            )?
            .collect()
        })
    }

    /// Count an attempt before it runs, so a crash in the middle still counts.
    /// Returns the total.
    pub fn begin_triage_retry(&self, message_id: &str) -> StoreResult<i64> {
        self.with_conn(|c| {
            c.query_row(
                "INSERT INTO email_triage_retries(message_id, attempts) VALUES (?1, 1)
                 ON CONFLICT(message_id) DO UPDATE SET attempts = attempts + 1
                 RETURNING attempts",
                [message_id],
                |r| r.get(0),
            )
        })
    }

    /// Take back an attempt that failed because the provider went down.
    pub fn forgive_triage_retry(&self, message_id: &str) -> StoreResult<()> {
        self.with_conn(|c| {
            c.execute(
                "UPDATE email_triage_retries SET attempts = attempts - 1
                  WHERE message_id = ?1 AND attempts > 0",
                [message_id],
            )?;
            Ok(())
        })
    }

    /// Whether this message was ever triaged by the retry pass. A reply to it
    /// always waits for the owner, on every later path too.
    pub fn was_triaged_late(&self, message_id: &str) -> StoreResult<bool> {
        self.with_conn(|c| {
            c.query_row(
                "SELECT 1 FROM email_triage_retries WHERE message_id = ?1",
                [message_id],
                |_| Ok(()),
            )
            .optional()
            .map(|r| r.is_some())
        })
    }
}
