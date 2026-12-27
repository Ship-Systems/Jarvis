//! #3674 — "remind me about X in 3 days unless they reply". This module only
//! stores follow-ups; `augmentagent-proactive` decides what a due one becomes.
//!
//! `open` ends as `replied`, `reminded` or `cancelled`, and all three are
//! final: to be reminded again, create a new one.
use rusqlite::{params, Connection, OptionalExtension, Row};
use uuid::Uuid;

use crate::{Store, StoreError, StoreResult};

pub const MAX_NOTE_CHARS: usize = 200;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FollowUpStatus {
    Open,
    Replied,
    Reminded,
    Cancelled,
}

impl FollowUpStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Replied => "replied",
            Self::Reminded => "reminded",
            Self::Cancelled => "cancelled",
        }
    }
    fn parse(s: &str) -> Self {
        match s {
            "replied" => Self::Replied,
            "reminded" => Self::Reminded,
            "cancelled" => Self::Cancelled,
            _ => Self::Open,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FollowUp {
    pub id: String,
    pub person_key: String,
    pub person_name: String,
    /// The person's `message_people` handles when this was created.
    pub handles: Vec<String>,
    pub note: String,
    /// A reply counts if it arrived after this.
    pub created_at_ms: i64,
    pub due_at_ms: i64,
    /// When every email account first failed to answer.
    pub first_check_failed_at_ms: Option<i64>,
    pub status: FollowUpStatus,
    pub closed_at_ms: Option<i64>,
}

#[derive(Debug, Clone, Copy)]
pub struct NewFollowUp<'a> {
    pub person_key: &'a str,
    pub person_name: &'a str,
    pub note: &'a str,
    pub due_at_ms: i64,
}

const COLUMNS: &str = "id, person_key, person_name, handles, note, created_at_ms, due_at_ms, \
     first_check_failed_at_ms, status, closed_at_ms";

pub(crate) fn migrate(conn: &Connection) -> StoreResult<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS follow_ups (
            id TEXT PRIMARY KEY,
            person_key TEXT NOT NULL,
            person_name TEXT NOT NULL,
            handles TEXT NOT NULL,
            note TEXT NOT NULL,
            created_at_ms INTEGER NOT NULL,
            due_at_ms INTEGER NOT NULL,
            first_check_failed_at_ms INTEGER,
            status TEXT NOT NULL CHECK(status IN ('open','replied','reminded','cancelled')),
            closed_at_ms INTEGER);
         CREATE INDEX IF NOT EXISTS idx_follow_ups_open ON follow_ups(due_at_ms) WHERE status = 'open';",
    )?;
    Ok(())
}

fn from_row(r: &Row<'_>) -> rusqlite::Result<FollowUp> {
    let handles: String = r.get(3)?;
    let status: String = r.get(8)?;
    Ok(FollowUp {
        id: r.get(0)?,
        person_key: r.get(1)?,
        person_name: r.get(2)?,
        handles: serde_json::from_str(&handles).unwrap_or_default(),
        note: r.get(4)?,
        created_at_ms: r.get(5)?,
        due_at_ms: r.get(6)?,
        first_check_failed_at_ms: r.get(7)?,
        status: FollowUpStatus::parse(&status),
        closed_at_ms: r.get(9)?,
    })
}

impl Store {
    /// Create an open follow-up, with the person's known handles as they are now.
    pub fn create_follow_up(&self, new: NewFollowUp<'_>, now_ms: i64) -> StoreResult<FollowUp> {
        let note = new.note.trim();
        if new.due_at_ms <= now_ms {
            return Err(StoreError::InvalidInput(
                "a follow-up must be due in the future".into(),
            ));
        }
        if note.chars().count() > MAX_NOTE_CHARS {
            return Err(StoreError::InvalidInput(format!(
                "a follow-up note is at most {MAX_NOTE_CHARS} characters"
            )));
        }
        if new.person_key.trim().is_empty() || new.person_name.trim().is_empty() {
            return Err(StoreError::InvalidInput("a follow-up needs a person".into()));
        }
        let id = Uuid::new_v4().to_string();
        self.with_conn(|c| {
            let handles: Vec<String> = c
                .prepare("SELECT handle FROM message_people WHERE person_key = ?1 ORDER BY handle")?
                .query_map([new.person_key], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            c.query_row(
                &format!(
                    "INSERT INTO follow_ups(id, person_key, person_name, handles, note,
                        created_at_ms, due_at_ms, status)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'open') RETURNING {COLUMNS}"
                ),
                params![
                    id,
                    new.person_key,
                    new.person_name.trim(),
                    serde_json::to_string(&handles).unwrap_or_else(|_| "[]".into()),
                    note,
                    now_ms,
                    new.due_at_ms
                ],
                from_row,
            )
        })
    }

    pub fn follow_up(&self, id: &str) -> StoreResult<Option<FollowUp>> {
        self.with_conn(|c| {
            c.query_row(
                &format!("SELECT {COLUMNS} FROM follow_ups WHERE id = ?1"),
                [id],
                from_row,
            )
            .optional()
        })
    }

    /// Open follow-ups, soonest due first; with `due_by_ms`, only those due.
    pub fn open_follow_ups(&self, due_by_ms: Option<i64>) -> StoreResult<Vec<FollowUp>> {
        self.with_conn(|c| {
            c.prepare(&format!(
                "SELECT {COLUMNS} FROM follow_ups WHERE status = 'open' AND due_at_ms <= ?1
                  ORDER BY due_at_ms, created_at_ms, id"
            ))?
            .query_map([due_by_ms.unwrap_or(i64::MAX)], from_row)?
            .collect()
        })
    }

    /// Close an open follow-up. False when it is unknown or already closed.
    pub fn close_follow_up(
        &self,
        id: &str,
        status: FollowUpStatus,
        now_ms: i64,
    ) -> StoreResult<bool> {
        if status == FollowUpStatus::Open {
            return Err(StoreError::InvalidInput(
                "a closed follow-up is never reopened".into(),
            ));
        }
        self.with_conn(|c| {
            Ok(c.execute(
                "UPDATE follow_ups SET status = ?2, closed_at_ms = ?3 WHERE id = ?1 AND status = 'open'",
                params![id, status.as_str(), now_ms],
            )? > 0)
        })
    }

    /// Note that no email account could be checked. Returns when that first
    /// happened.
    pub fn follow_up_check_failed(&self, id: &str, now_ms: i64) -> StoreResult<i64> {
        self.with_conn(|c| {
            c.query_row(
                "UPDATE follow_ups SET first_check_failed_at_ms = COALESCE(first_check_failed_at_ms, ?2)
                  WHERE id = ?1 RETURNING first_check_failed_at_ms",
                params![id, now_ms],
                |r| r.get(0),
            )
        })
    }

    /// The people `handles` belong to now; a merge can have moved them.
    pub fn people_for_handles(&self, handles: &[String]) -> StoreResult<Vec<String>> {
        let handles = serde_json::to_string(handles).unwrap_or_else(|_| "[]".into());
        self.with_conn(|c| {
            c.prepare(
                "SELECT DISTINCT person_key FROM message_people
                  WHERE handle IN (SELECT value FROM json_each(?1)) ORDER BY person_key",
            )?
            .query_map([handles], |r| r.get(0))?
            .collect()
        })
    }

    /// Subjects of every 1:1 message or email from `person_key` after
    /// `since_ms`, newest first (empty for chats).
    pub fn inbound_subjects_since(
        &self,
        person_key: &str,
        since_ms: i64,
    ) -> StoreResult<Vec<String>> {
        self.with_conn(|c| {
            c.prepare(
                "SELECT COALESCE(e.subject, '')
                   FROM message_people mp
                   JOIN message_index mi ON mi.sender_handle = mp.handle
                   LEFT JOIN emails e ON e.messageId = mi.message_id
                  WHERE mp.person_key = ?1 AND mi.from_me = 0 AND mi.ts_fallback = 0
                    AND mi.conv_kind IN ('dm', 'email') AND mi.ts_ms > ?2
                  ORDER BY mi.ts_ms DESC",
            )?
            .query_map(params![person_key, since_ms], |r| r.get(0))?
            .collect()
        })
    }
}
