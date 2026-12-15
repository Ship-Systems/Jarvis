use crate::{Store, StoreError, StoreResult};
use rusqlite::{params, Connection, OptionalExtension};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeSuggestion {
    pub stub_slug: String,
    pub candidate_slug: String,
    pub signal: String,
    pub evidence: String,
    pub status: String,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProposeOutcome {
    Inserted,
    AlreadyPending,
    PreviouslyRejected,
    AlreadyApproved,
}

pub(crate) fn migrate(conn: &Connection) -> StoreResult<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS merge_suggestions (
            stub_slug TEXT NOT NULL,
            candidate_slug TEXT NOT NULL,
            signal TEXT NOT NULL,
            evidence TEXT NOT NULL,
            status TEXT NOT NULL CHECK(status IN ('proposed','approved','rejected')),
            created_at_ms INTEGER NOT NULL,
            updated_at_ms INTEGER NOT NULL,
            PRIMARY KEY(stub_slug, candidate_slug)
        )",
    )?;
    Ok(())
}

fn valid_status(status: &str) -> StoreResult<()> {
    if matches!(status, "proposed" | "approved" | "rejected") {
        Ok(())
    } else {
        Err(StoreError::InvalidInput(format!("invalid merge suggestion status: {status}")))
    }
}

fn row(row: &rusqlite::Row<'_>) -> rusqlite::Result<MergeSuggestion> {
    Ok(MergeSuggestion {
        stub_slug: row.get(0)?,
        candidate_slug: row.get(1)?,
        signal: row.get(2)?,
        evidence: row.get(3)?,
        status: row.get(4)?,
        created_at_ms: row.get(5)?,
        updated_at_ms: row.get(6)?,
    })
}

impl Store {
    pub fn propose_merge_suggestion(
        &self,
        stub_slug: &str,
        candidate_slug: &str,
        signal: &str,
        evidence: &str,
        now: i64,
    ) -> StoreResult<ProposeOutcome> {
        self.with_conn(|conn| {
            let inserted = conn.execute(
                "INSERT INTO merge_suggestions
                    (stub_slug, candidate_slug, signal, evidence, status, created_at_ms, updated_at_ms)
                 VALUES (?1, ?2, ?3, ?4, 'proposed', ?5, ?5)
                 ON CONFLICT(stub_slug, candidate_slug) DO NOTHING",
                params![stub_slug, candidate_slug, signal, evidence, now],
            )?;
            if inserted == 1 {
                return Ok(ProposeOutcome::Inserted);
            }

            let status: String = conn.query_row(
                "SELECT status FROM merge_suggestions WHERE stub_slug = ?1 AND candidate_slug = ?2",
                params![stub_slug, candidate_slug],
                |row| row.get(0),
            )?;
            match status.as_str() {
                "proposed" => Ok(ProposeOutcome::AlreadyPending),
                "rejected" => Ok(ProposeOutcome::PreviouslyRejected),
                "approved" => Ok(ProposeOutcome::AlreadyApproved),
                _ => Err(rusqlite::Error::InvalidQuery),
            }
        })
    }

    pub fn set_merge_suggestion_status(
        &self,
        stub_slug: &str,
        candidate_slug: &str,
        status: &str,
        now: i64,
    ) -> StoreResult<bool> {
        valid_status(status)?;
        self.with_conn(|conn| {
            Ok(conn.execute(
                "UPDATE merge_suggestions SET status = ?3, updated_at_ms = ?4
                 WHERE stub_slug = ?1 AND candidate_slug = ?2",
                params![stub_slug, candidate_slug, status, now],
            )? == 1)
        })
    }

    pub fn merge_suggestion(
        &self,
        stub_slug: &str,
        candidate_slug: &str,
    ) -> StoreResult<Option<MergeSuggestion>> {
        self.with_conn(|conn| {
            conn.query_row(
                "SELECT stub_slug, candidate_slug, signal, evidence, status, created_at_ms, updated_at_ms
                 FROM merge_suggestions WHERE stub_slug = ?1 AND candidate_slug = ?2",
                params![stub_slug, candidate_slug],
                row,
            )
            .optional()
        })
    }

    pub fn list_merge_suggestions(
        &self,
        status: Option<&str>,
    ) -> StoreResult<Vec<MergeSuggestion>> {
        if let Some(status) = status {
            valid_status(status)?;
        }
        self.with_conn(|conn| {
            let mut statement = if status.is_some() {
                conn.prepare(
                    "SELECT stub_slug, candidate_slug, signal, evidence, status, created_at_ms, updated_at_ms
                     FROM merge_suggestions WHERE status = ?1 ORDER BY created_at_ms, stub_slug, candidate_slug",
                )?
            } else {
                conn.prepare(
                    "SELECT stub_slug, candidate_slug, signal, evidence, status, created_at_ms, updated_at_ms
                     FROM merge_suggestions ORDER BY created_at_ms, stub_slug, candidate_slug",
                )?
            };
            let rows = if let Some(status) = status {
                statement.query_map([status], row)?
            } else {
                statement.query_map([], row)?
            };
            rows.collect()
        })
    }
}
