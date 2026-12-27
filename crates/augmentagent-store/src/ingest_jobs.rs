//! Durable wiki-ingest jobs. A row exists from before a job is queued until it
//! succeeds, so a full queue, a provider outage or a restart cannot lose one.
//!
//! A claim takes a lease: only the holder may settle the row, and a dead
//! process's lease expires so the next one can take over. `failed` and
//! `withheld` rows stay visible for [`FAILED_RETENTION_MS`] after their last
//! change, then are purged. `pending` and `running` rows are never purged.
//!
//! The caller stores only masked, trust-gated text. All timestamps are epoch
//! milliseconds.
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use sha2::{Digest, Sha256};

use crate::{redact, Store, StoreResult};

/// How long a `failed` or `withheld` row is kept.
pub const FAILED_RETENTION_MS: i64 = 30 * 24 * 60 * 60 * 1000;
const MAX_ERROR_CHARS: usize = 500;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IngestJobState {
    Pending,
    Running,
    /// Out of attempts. Kept so the loss is visible and can be retried.
    Failed,
    /// The sender was quarantined after the job was stored; text erased.
    Withheld,
}

impl IngestJobState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Running => "running",
            Self::Failed => "failed",
            Self::Withheld => "withheld",
        }
    }

    fn parse(s: &str) -> Self {
        match s {
            "running" => Self::Running,
            "failed" => Self::Failed,
            "withheld" => Self::Withheld,
            _ => Self::Pending,
        }
    }
}

pub struct NewIngestJob<'a> {
    pub message_id: &'a str,
    pub platform: &'a str,
    pub trigger: &'a str,
    pub payload: &'a str,
    /// Which schema to load when the job runs; never the text.
    pub schema_id: &'a str,
    pub wiki_root: &'a str,
}

/// A claimed job, with everything needed to run it.
#[derive(Debug, Clone)]
pub struct IngestJob {
    pub job_id: String,
    pub message_id: String,
    pub platform: String,
    pub payload: String,
    pub schema_id: String,
    pub wiki_root: String,
    /// Attempts including this one.
    pub attempts: i64,
    /// An earlier attempt started, even if the attempts were reset since.
    pub retried: bool,
    pub created_at_ms: i64,
}

/// A job without its text, for reports.
#[derive(Debug, Clone)]
pub struct IngestJobRow {
    pub job_id: String,
    pub message_id: String,
    pub trigger: String,
    pub state: IngestJobState,
    pub attempts: i64,
    pub next_attempt_at_ms: i64,
    pub last_error: String,
    pub updated_at_ms: i64,
}

pub(crate) fn migrate(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS ingest_jobs (
            job_id TEXT PRIMARY KEY,
            message_id TEXT NOT NULL,
            platform TEXT NOT NULL,
            trigger_label TEXT NOT NULL,
            payload TEXT NOT NULL,
            schema_id TEXT NOT NULL,
            wiki_root TEXT NOT NULL,
            state TEXT NOT NULL DEFAULT 'pending'
                CHECK(state IN ('pending','running','failed','withheld')),
            attempts INTEGER NOT NULL DEFAULT 0,
            next_attempt_at_ms INTEGER NOT NULL,
            lease_token TEXT NULL,
            lease_until_ms INTEGER NOT NULL DEFAULT 0,
            last_error TEXT NOT NULL DEFAULT '',
            created_at_ms INTEGER NOT NULL,
            updated_at_ms INTEGER NOT NULL);
        CREATE INDEX IF NOT EXISTS idx_ingest_jobs_due ON ingest_jobs(state, next_attempt_at_ms);
        CREATE INDEX IF NOT EXISTS idx_ingest_jobs_message ON ingest_jobs(message_id);",
    )
}

/// Same message, trigger and text: the same job.
fn job_id(job: &NewIngestJob<'_>) -> String {
    let mut hash = Sha256::new();
    for part in [job.message_id, job.trigger, job.payload] {
        hash.update((part.len() as u64).to_le_bytes());
        hash.update(part.as_bytes());
    }
    format!("{:x}", hash.finalize())
}

fn error_text(error: &str) -> String {
    redact::mask(error).chars().take(MAX_ERROR_CHARS).collect()
}

impl Store {
    /// Persist a job and return its id. An identical unfinished job is left
    /// alone; an identical failed one starts over.
    pub fn enqueue_ingest_job(&self, job: &NewIngestJob<'_>, now_ms: i64) -> StoreResult<String> {
        let id = job_id(job);
        self.with_conn(|c| {
            c.execute(
                "INSERT INTO ingest_jobs (job_id, message_id, platform, trigger_label, payload,
                     schema_id, wiki_root, next_attempt_at_ms, created_at_ms, updated_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?8, ?8)
                 ON CONFLICT(job_id) DO UPDATE SET state = 'pending', attempts = 0,
                     next_attempt_at_ms = excluded.next_attempt_at_ms,
                     updated_at_ms = excluded.updated_at_ms
                 WHERE ingest_jobs.state = 'failed'",
                params![
                    id,
                    job.message_id,
                    job.platform,
                    job.trigger,
                    job.payload,
                    job.schema_id,
                    job.wiki_root,
                    now_ms
                ],
            )
        })?;
        Ok(id)
    }

    /// `(job_id, message_id)` of jobs that may be claimed now, oldest first.
    /// Includes jobs whose holder's lease has expired.
    pub fn due_ingest_jobs(&self, now_ms: i64, limit: usize) -> StoreResult<Vec<(String, String)>> {
        self.with_conn(|c| {
            c.prepare(
                "SELECT job_id, message_id FROM ingest_jobs
                 WHERE (state = 'pending' AND next_attempt_at_ms <= ?1)
                    OR (state = 'running' AND lease_until_ms < ?1)
                 ORDER BY next_attempt_at_ms, created_at_ms, rowid LIMIT ?2",
            )?
            .query_map(params![now_ms, limit as i64], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })?
            .collect()
        })
    }

    /// Take the lease on one due job and count the attempt. `None` when it is
    /// not due, someone holds it, or another job for the message is running.
    /// A job interrupted on its last attempt becomes `failed` here.
    pub fn claim_ingest_job(
        &self,
        job_id: &str,
        token: &str,
        now_ms: i64,
        lease_ms: i64,
        max_attempts: i64,
    ) -> StoreResult<Option<IngestJob>> {
        let mut guard = self.conn.lock().expect("store mutex poisoned");
        let tx = guard.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "UPDATE ingest_jobs SET state = 'failed', lease_token = NULL, updated_at_ms = ?2,
                 last_error = 'interrupted on the last attempt'
             WHERE job_id = ?1 AND state = 'running' AND lease_until_ms < ?2 AND attempts >= ?3",
            params![job_id, now_ms, max_attempts],
        )?;
        let changed = tx.execute(
            "UPDATE ingest_jobs SET state = 'running', attempts = attempts + 1, lease_token = ?2,
                 lease_until_ms = ?3 + ?4, updated_at_ms = ?3
             WHERE job_id = ?1
               AND ((state = 'pending' AND next_attempt_at_ms <= ?3)
                 OR (state = 'running' AND lease_until_ms < ?3))
               AND NOT EXISTS (SELECT 1 FROM ingest_jobs AS other
                   WHERE other.message_id = ingest_jobs.message_id AND other.job_id <> ?1
                     AND other.state = 'running' AND other.lease_until_ms >= ?3)",
            params![job_id, token, now_ms, lease_ms],
        )?;
        let job = if changed == 0 {
            None
        } else {
            // A holder whose lease ran out may still be alive. Taking its token
            // makes its next renewal stop it, so two runs for one message do
            // not go on side by side.
            tx.execute(
                "UPDATE ingest_jobs SET lease_token = NULL
                 WHERE message_id = (SELECT message_id FROM ingest_jobs WHERE job_id = ?1)
                   AND job_id <> ?1 AND lease_token IS NOT NULL",
                [job_id],
            )?;
            tx.query_row(
                "SELECT job_id, message_id, platform, payload, schema_id, wiki_root, attempts,
                     attempts > 1 OR last_error <> '', created_at_ms FROM ingest_jobs WHERE job_id = ?1",
                [job_id],
                |r| {
                    Ok(IngestJob {
                        job_id: r.get(0)?,
                        message_id: r.get(1)?,
                        platform: r.get(2)?,
                        payload: r.get(3)?,
                        schema_id: r.get(4)?,
                        wiki_root: r.get(5)?,
                        attempts: r.get(6)?,
                        retried: r.get(7)?,
                        created_at_ms: r.get(8)?,
                    })
                },
            )
            .optional()?
        };
        tx.commit()?;
        Ok(job)
    }

    /// Extend a held lease. False when it is no longer held.
    pub fn renew_ingest_lease(
        &self,
        job_id: &str,
        token: &str,
        until_ms: i64,
    ) -> StoreResult<bool> {
        self.update_held_ingest_job(
            "UPDATE ingest_jobs SET lease_until_ms = ?3
             WHERE job_id = ?1 AND lease_token = ?2 AND state = 'running'",
            params![job_id, token, until_ms],
        )
    }

    /// The job succeeded: delete it.
    pub fn finish_ingest_job(&self, job_id: &str, token: &str) -> StoreResult<bool> {
        self.update_held_ingest_job(
            "DELETE FROM ingest_jobs WHERE job_id = ?1 AND lease_token = ?2 AND state = 'running'",
            params![job_id, token],
        )
    }

    /// The attempt failed: wait until `next_ms`, or become `failed` when the
    /// attempts are used up. Returns the resulting state.
    pub fn retry_ingest_job(
        &self,
        job_id: &str,
        token: &str,
        now_ms: i64,
        next_ms: i64,
        max_attempts: i64,
        error: &str,
    ) -> StoreResult<IngestJobState> {
        let state = self.with_conn(|c| {
            c.query_row(
                "UPDATE ingest_jobs SET lease_token = NULL, lease_until_ms = 0,
                     state = CASE WHEN attempts >= ?5 THEN 'failed' ELSE 'pending' END,
                     next_attempt_at_ms = ?4, last_error = ?6, updated_at_ms = ?3
                 WHERE job_id = ?1 AND lease_token = ?2 AND state = 'running' RETURNING state",
                params![
                    job_id,
                    token,
                    now_ms,
                    next_ms,
                    max_attempts,
                    error_text(error)
                ],
                |r| r.get::<_, String>(0),
            )
            .optional()
        })?;
        // No row: the lease was lost, and its new holder decides.
        Ok(state.map_or(IngestJobState::Running, |s| IngestJobState::parse(&s)))
    }

    /// The sender is quarantined now: never run the job, and erase its text.
    pub fn withhold_ingest_job(&self, job_id: &str, token: &str, now_ms: i64) -> StoreResult<bool> {
        self.update_held_ingest_job(
            "UPDATE ingest_jobs SET state = 'withheld', payload = '', lease_token = NULL,
                 last_error = 'sender is now quarantined', updated_at_ms = ?3
             WHERE job_id = ?1 AND lease_token = ?2 AND state = 'running'",
            params![job_id, token, now_ms],
        )
    }

    /// Give every failed job a fresh set of attempts, starting now.
    pub fn retry_failed_ingest_jobs(&self, now_ms: i64) -> StoreResult<usize> {
        self.with_conn(|c| {
            c.execute(
                "UPDATE ingest_jobs SET state = 'pending', attempts = 0, next_attempt_at_ms = ?1,
                     updated_at_ms = ?1 WHERE state = 'failed'",
                [now_ms],
            )
        })
    }

    /// Delete `failed` and `withheld` rows past their retention.
    pub fn purge_ingest_jobs(&self, now_ms: i64) -> StoreResult<usize> {
        self.with_conn(|c| {
            c.execute(
                "DELETE FROM ingest_jobs WHERE state IN ('failed','withheld') AND updated_at_ms < ?1",
                [now_ms.saturating_sub(FAILED_RETENTION_MS)],
            )
        })
    }

    /// Unfinished and failed jobs, failed first, without message text.
    pub fn ingest_jobs(&self, limit: usize) -> StoreResult<Vec<IngestJobRow>> {
        self.with_conn(|c| {
            c.prepare(
                "SELECT job_id, message_id, trigger_label, state, attempts, next_attempt_at_ms,
                     last_error, updated_at_ms FROM ingest_jobs
                 ORDER BY state <> 'failed', created_at_ms, rowid LIMIT ?1",
            )?
            .query_map([limit as i64], |r| {
                Ok(IngestJobRow {
                    job_id: r.get(0)?,
                    message_id: r.get(1)?,
                    trigger: r.get(2)?,
                    state: IngestJobState::parse(&r.get::<_, String>(3)?),
                    attempts: r.get(4)?,
                    next_attempt_at_ms: r.get(5)?,
                    last_error: r.get(6)?,
                    updated_at_ms: r.get(7)?,
                })
            })?
            .collect()
        })
    }

    /// How many jobs are waiting and when the oldest was stored; `None` when
    /// none is.
    pub fn ingest_backlog(&self) -> StoreResult<Option<(i64, i64)>> {
        self.with_conn(|c| {
            c.query_row(
                "SELECT COUNT(*), MIN(created_at_ms) FROM ingest_jobs WHERE state = 'pending'",
                [],
                |r| {
                    let (count, oldest): (i64, Option<i64>) = (r.get(0)?, r.get(1)?);
                    Ok(oldest.map(|at| (count, at)))
                },
            )
        })
    }

    /// `(state, count)` for each state that has jobs.
    pub fn ingest_job_counts(&self) -> StoreResult<Vec<(IngestJobState, i64)>> {
        self.with_conn(|c| {
            c.prepare("SELECT state, COUNT(*) FROM ingest_jobs GROUP BY state ORDER BY state")?
                .query_map([], |r| {
                    Ok((IngestJobState::parse(&r.get::<_, String>(0)?), r.get(1)?))
                })?
                .collect()
        })
    }

    fn update_held_ingest_job(
        &self,
        sql: &str,
        params: impl rusqlite::Params,
    ) -> StoreResult<bool> {
        Ok(self.with_conn(|c| c.execute(sql, params))? > 0)
    }
}
