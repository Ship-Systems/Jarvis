//! #3643 — messages and notes the owner's sources deleted, and the wiki
//! claims that cite them and wait for the owner's decision.
//!
//! The same review is offered for a sender the owner marked as junk
//! ([`ReviewReason::Junk`]): their messages are queued here as if deleted.
//!
//! * `source_deletions` has one row per explicit deletion event. The path
//!   that removes the stored copy inserts it in the same transaction
//!   ([`record_source_deletion`]), so an event exists exactly when the copy is
//!   gone. Retention purges and citations that never resolve write nothing.
//! * `wiki_claim_reviews` has one row per claim found for a deleted source. A
//!   row holds where the claim is and a hash of it, never its text: the claim
//!   may quote what was deleted.
//! * `wiki_claim_review_posts` has one row per card or summary the owner got,
//!   so the daily budget survives a restart.
//!
//! The scan runs later and may repeat. An event is scanned once right away
//! and once more after [`RESCAN_AFTER_MS`], because a wiki ingest that was
//! already running when the message was deleted writes its claim afterwards.
//! A claim already recorded for a source is never queued twice, so a repeated
//! scan does not reopen a decision.

use std::collections::BTreeMap;

use rusqlite::{params, Connection, OptionalExtension, Row, Transaction, TransactionBehavior};

use crate::store::{Store, StoreError, StoreResult};

/// How long after an event its second and last scan runs.
pub const RESCAN_AFTER_MS: i64 = 60 * 60 * 1000;
const SCANS: i64 = 2;

pub(crate) fn migrate(conn: &Connection) -> StoreResult<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS source_deletions (
            id INTEGER PRIMARY KEY,
            source_id TEXT NOT NULL,
            event_key TEXT NOT NULL,
            platform TEXT NOT NULL,
            deleted_at_ms INTEGER NOT NULL,
            scans INTEGER NOT NULL DEFAULT 0,
            next_scan_at_ms INTEGER NOT NULL,
            UNIQUE(source_id, event_key)
        );
        CREATE INDEX IF NOT EXISTS idx_source_deletions_due
        ON source_deletions(scans, next_scan_at_ms);
        CREATE TABLE IF NOT EXISTS wiki_claim_reviews (
            id INTEGER PRIMARY KEY,
            source_id TEXT NOT NULL,
            platform TEXT NOT NULL,
            deleted_at_ms INTEGER NOT NULL,
            page TEXT NOT NULL,
            kind TEXT NOT NULL CHECK(kind IN ('text', 'field', 'page')),
            claim_hash TEXT NOT NULL,
            page_hash TEXT NOT NULL,
            section TEXT,
            line INTEGER NOT NULL,
            other_sources INTEGER NOT NULL,
            removable INTEGER NOT NULL,
            status TEXT NOT NULL DEFAULT 'pending'
                CHECK(status IN ('pending', 'kept', 'edited', 'removed', 'gone')),
            notified_at_ms INTEGER,
            created_at_ms INTEGER NOT NULL,
            updated_at_ms INTEGER NOT NULL,
            UNIQUE(source_id, page, claim_hash)
        );
        CREATE INDEX IF NOT EXISTS idx_wiki_claim_reviews_status
        ON wiki_claim_reviews(status, page);
        CREATE TABLE IF NOT EXISTS wiki_claim_review_posts (
            id INTEGER PRIMARY KEY,
            kind TEXT NOT NULL CHECK(kind IN ('card', 'summary')),
            posted_at_ms INTEGER NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_wiki_claim_review_posts_kind
        ON wiki_claim_review_posts(kind, posted_at_ms);",
    )?;
    for table in ["source_deletions", "wiki_claim_reviews"] {
        let has_reason = conn
            .prepare("SELECT 1 FROM pragma_table_info(?1) WHERE name = 'reason'")?
            .exists([table])?;
        if !has_reason {
            conn.execute_batch(&format!(
                "ALTER TABLE {table} ADD COLUMN reason TEXT NOT NULL DEFAULT 'deleted'"
            ))?;
        }
    }
    Ok(())
}

/// Why the owner is asked about a source.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ReviewReason {
    Deleted,
    /// The owner marked its sender as junk.
    Junk,
}

impl ReviewReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Deleted => "deleted",
            Self::Junk => "junk",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "deleted" => Self::Deleted,
            "junk" => Self::Junk,
            _ => return None,
        })
    }
}

fn unknown(index: usize, value: String) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(
        index,
        rusqlite::types::Type::Text,
        format!("unknown value {value:?}").into(),
    )
}

/// Record one explicit deletion of `source_id` (an `emails.messageId`). Call
/// it inside the transaction that removes the stored copy. `event_key` tells
/// two deletions of one source apart (a note restored and deleted again); a
/// repeated event returns `false` and changes nothing.
pub fn record_source_deletion(
    conn: &Connection,
    source_id: &str,
    platform: &str,
    event_key: &str,
    deleted_at_ms: i64,
) -> rusqlite::Result<bool> {
    let added = conn.execute(
        "INSERT OR IGNORE INTO source_deletions
             (source_id, event_key, platform, deleted_at_ms, next_scan_at_ms)
         VALUES (?1, ?2, ?3, ?4, 0)",
        params![source_id, event_key, platform, deleted_at_ms],
    )?;
    Ok(added > 0)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceDeletion {
    pub id: i64,
    pub source_id: String,
    pub platform: String,
    /// When it was deleted, or its sender marked as junk.
    pub deleted_at_ms: i64,
    pub reason: ReviewReason,
}

/// What a claim is on its page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClaimKind {
    /// A bullet, table row or paragraph in the body.
    Text,
    /// An entry of a frontmatter list (`events`, `affiliations`).
    Field,
    /// The page lists the source, but no single claim cites it.
    Page,
}

impl ClaimKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Field => "field",
            Self::Page => "page",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "text" => Self::Text,
            "field" => Self::Field,
            "page" => Self::Page,
            _ => return None,
        })
    }
}

/// Where a scan found a claim. Never its text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaimLocation {
    /// Wiki-relative path, e.g. `people/ada.md`.
    pub page: String,
    pub kind: ClaimKind,
    pub claim_hash: String,
    pub page_hash: String,
    /// A known section name, or `None` for any other heading.
    pub section: Option<String>,
    /// 1-based line in the file.
    pub line: i64,
    /// Other sources the same claim cites (for [`ClaimKind::Page`], the
    /// page).
    pub other_sources: i64,
    pub removable: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClaimReviewStatus {
    Pending,
    Kept,
    Edited,
    Removed,
    /// The claim or its citation left the page without a decision here.
    Gone,
}

impl ClaimReviewStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Kept => "kept",
            Self::Edited => "edited",
            Self::Removed => "removed",
            Self::Gone => "gone",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "pending" => Self::Pending,
            "kept" => Self::Kept,
            "edited" => Self::Edited,
            "removed" => Self::Removed,
            "gone" => Self::Gone,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaimReview {
    pub id: i64,
    pub source_id: String,
    pub platform: String,
    pub deleted_at_ms: i64,
    pub reason: ReviewReason,
    pub at: ClaimLocation,
    pub status: ClaimReviewStatus,
    pub notified: bool,
}

const REVIEW_COLUMNS: &str = "id, source_id, platform, deleted_at_ms, page, kind, claim_hash, \
     page_hash, section, line, other_sources, removable, status, notified_at_ms, reason";

fn review(row: &Row<'_>) -> rusqlite::Result<ClaimReview> {
    let kind: String = row.get(5)?;
    let status: String = row.get(12)?;
    let reason: String = row.get(14)?;
    Ok(ClaimReview {
        id: row.get(0)?,
        source_id: row.get(1)?,
        platform: row.get(2)?,
        deleted_at_ms: row.get(3)?,
        reason: ReviewReason::parse(&reason).ok_or_else(|| unknown(14, reason))?,
        at: ClaimLocation {
            page: row.get(4)?,
            kind: ClaimKind::parse(&kind).ok_or_else(|| unknown(5, kind))?,
            claim_hash: row.get(6)?,
            page_hash: row.get(7)?,
            section: row.get(8)?,
            line: row.get(9)?,
            other_sources: row.get(10)?,
            removable: row.get(11)?,
        },
        status: ClaimReviewStatus::parse(&status).ok_or_else(|| unknown(12, status))?,
        notified: row.get::<_, Option<i64>>(13)?.is_some(),
    })
}

/// Queue claims not yet recorded for this source. A claim that had left the
/// page and is back is pending again; an owner decision is never reopened. A
/// page-level entry is skipped when the page already had a claim: `sources:`
/// keeps listing the message after its claims were dealt with.
fn queue(
    conn: &Connection,
    (source_id, platform, deleted_at_ms, reason): (&str, &str, i64, ReviewReason),
    found: &[ClaimLocation],
    now_ms: i64,
) -> rusqlite::Result<usize> {
    let mut stmt = conn.prepare(
        "INSERT INTO wiki_claim_reviews
             (source_id, platform, deleted_at_ms, page, kind, claim_hash, page_hash, section,
              line, other_sources, removable, created_at_ms, updated_at_ms, reason)
         SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?12, ?13
          WHERE NOT (?5 = 'page' AND EXISTS (
                SELECT 1 FROM wiki_claim_reviews
                 WHERE source_id = ?1 AND page = ?4 AND claim_hash <> ?6))
         ON CONFLICT(source_id, page, claim_hash) DO UPDATE SET
              status = 'pending', notified_at_ms = NULL, page_hash = excluded.page_hash,
              section = excluded.section, line = excluded.line,
              other_sources = excluded.other_sources, removable = excluded.removable,
              deleted_at_ms = excluded.deleted_at_ms, updated_at_ms = excluded.updated_at_ms,
              reason = excluded.reason
          WHERE wiki_claim_reviews.status = 'gone'",
    )?;
    let mut new = 0;
    for at in found {
        new += stmt.execute(params![
            source_id,
            platform,
            deleted_at_ms,
            at.page,
            at.kind.as_str(),
            at.claim_hash,
            at.page_hash,
            at.section,
            at.line,
            at.other_sources,
            at.removable,
            now_ms,
            reason.as_str(),
        ])?;
    }
    Ok(new)
}

/// What the owner was sent about pending reviews.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReviewPost {
    Card,
    Summary,
}

impl ReviewPost {
    fn as_str(self) -> &'static str {
        match self {
            Self::Card => "card",
            Self::Summary => "summary",
        }
    }
}

fn record_post(conn: &Connection, kind: ReviewPost, now_ms: i64) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO wiki_claim_review_posts (kind, posted_at_ms) VALUES (?1, ?2)",
        params![kind.as_str(), now_ms],
    )?;
    Ok(())
}

impl Store {
    /// Queue every message of `sender` that is withheld as junk (or scam) for
    /// the same review as a deleted one. `sender` is the handle
    /// `message_trust` holds, so classify the sender's messages first. Returns
    /// how many are new; marking the sender again adds nothing.
    pub fn review_junk_sender(&self, platform: &str, sender: &str, now_ms: i64) -> StoreResult<usize> {
        self.with_conn(|c| {
            c.execute(
                "INSERT OR IGNORE INTO source_deletions
                     (source_id, event_key, platform, deleted_at_ms, next_scan_at_ms, reason)
                 SELECT message_id, 'junk', platform, ?3, 0, 'junk' FROM message_trust
                  WHERE platform = ?1 AND sender = ?2 AND level IN ('junk', 'scam')
                  ORDER BY message_id",
                params![platform, sender, now_ms],
            )
        })
    }

    /// The owner no longer treats `sender` as junk: drop the messages still to
    /// be looked up and the reviews still open. Decisions stand.
    pub fn withdraw_junk_sender(&self, platform: &str, sender: &str, now_ms: i64) -> StoreResult<()> {
        const THEIRS: &str = "reason = 'junk' AND platform = ?1 AND source_id IN
             (SELECT message_id FROM message_trust WHERE platform = ?1 AND sender = ?2)";
        self.with_conn(|c| {
            let tx = Transaction::new_unchecked(c, TransactionBehavior::Immediate)?;
            tx.execute(&format!("DELETE FROM source_deletions WHERE {THEIRS}"), params![platform, sender])?;
            tx.execute(
                &format!("UPDATE wiki_claim_reviews SET status = 'gone', updated_at_ms = ?3
                           WHERE status = 'pending' AND {THEIRS}"),
                params![platform, sender, now_ms],
            )?;
            tx.commit()
        })
    }

    /// Events whose next scan is due at `now_ms`, deletions first and then
    /// oldest first: a junk sender may have thousands of messages.
    pub fn due_source_deletions(
        &self,
        now_ms: i64,
        limit: usize,
    ) -> StoreResult<Vec<SourceDeletion>> {
        self.with_conn(|c| {
            c.prepare(
                "SELECT id, source_id, platform, deleted_at_ms, reason FROM source_deletions
                  WHERE scans < ?1 AND next_scan_at_ms <= ?2
                  ORDER BY reason = 'junk', id LIMIT ?3",
            )?
            .query_map(params![SCANS, now_ms, limit as i64], |r| {
                let reason: String = r.get(4)?;
                Ok(SourceDeletion {
                    reason: ReviewReason::parse(&reason).ok_or_else(|| unknown(4, reason))?,
                    id: r.get(0)?,
                    source_id: r.get(1)?,
                    platform: r.get(2)?,
                    deleted_at_ms: r.get(3)?,
                })
            })?
            .collect()
        })
    }

    /// Queue `found` for `event` and mark this scan done, in one
    /// transaction. Returns how many claims are new.
    pub fn finish_source_deletion_scan(
        &self,
        event: &SourceDeletion,
        found: &[ClaimLocation],
        now_ms: i64,
    ) -> StoreResult<usize> {
        self.with_conn(|c| {
            let tx = Transaction::new_unchecked(c, TransactionBehavior::Immediate)?;
            let source = (
                event.source_id.as_str(),
                event.platform.as_str(),
                event.deleted_at_ms,
                event.reason,
            );
            let new = queue(&tx, source, found, now_ms)?;
            tx.execute(
                "UPDATE source_deletions SET scans = scans + 1, next_scan_at_ms = ?2 WHERE id = ?1",
                params![event.id, now_ms + RESCAN_AFTER_MS],
            )?;
            tx.commit()?;
            Ok(new)
        })
    }

    /// The claim of a pending review left its page: settle it as gone and
    /// queue `found`, the claims on that page that cite the same source now.
    /// Returns how many of those are new.
    pub fn replace_gone_claim_review(
        &self,
        gone: &ClaimReview,
        found: &[ClaimLocation],
        now_ms: i64,
    ) -> StoreResult<usize> {
        self.with_conn(|c| {
            let tx = Transaction::new_unchecked(c, TransactionBehavior::Immediate)?;
            let source = (
                gone.source_id.as_str(),
                gone.platform.as_str(),
                gone.deleted_at_ms,
                gone.reason,
            );
            let new = queue(&tx, source, found, now_ms)?;
            tx.execute(
                "UPDATE wiki_claim_reviews SET status = 'gone', updated_at_ms = ?2
                  WHERE id = ?1 AND status = 'pending'",
                params![gone.id, now_ms],
            )?;
            // The claim may have moved to another page, or its page may be
            // missing for a moment: look through the wiki once more.
            tx.execute(
                "UPDATE source_deletions SET scans = ?2, next_scan_at_ms = ?3
                  WHERE source_id = ?1 AND scans >= ?4",
                params![gone.source_id, SCANS - 1, now_ms + RESCAN_AFTER_MS, SCANS],
            )?;
            tx.commit()?;
            Ok(new)
        })
    }

    pub fn claim_review(&self, id: i64) -> StoreResult<Option<ClaimReview>> {
        self.with_conn(|c| {
            c.query_row(
                &format!("SELECT {REVIEW_COLUMNS} FROM wiki_claim_reviews WHERE id = ?1"),
                [id],
                review,
            )
            .optional()
        })
    }

    /// Undecided reviews, oldest first.
    pub fn pending_claim_reviews(&self) -> StoreResult<Vec<ClaimReview>> {
        self.with_conn(|c| {
            c.prepare(&format!(
                "SELECT {REVIEW_COLUMNS} FROM wiki_claim_reviews
                  WHERE status = 'pending' ORDER BY id"
            ))?
            .query_map([], review)?
            .collect()
        })
    }

    /// Pages with an undecided review, and how many each has.
    pub fn pages_awaiting_source_review(&self) -> StoreResult<BTreeMap<String, usize>> {
        self.with_conn(|c| {
            c.prepare(
                "SELECT page, COUNT(*) FROM wiki_claim_reviews
                  WHERE status = 'pending' GROUP BY page",
            )?
            .query_map([], |r| Ok((r.get(0)?, r.get::<_, i64>(1)? as usize)))?
            .collect()
        })
    }

    /// One card with these reviews reached the owner. The card counts toward
    /// the owner's budget ([`Self::claim_review_posts_since`]).
    pub fn mark_claim_reviews_notified(&self, ids: &[i64], now_ms: i64) -> StoreResult<()> {
        self.with_conn(|c| {
            let tx = Transaction::new_unchecked(c, TransactionBehavior::Immediate)?;
            for id in ids {
                tx.execute(
                    "UPDATE wiki_claim_reviews SET notified_at_ms = ?2 WHERE id = ?1",
                    params![id, now_ms],
                )?;
            }
            record_post(&tx, ReviewPost::Card, now_ms)?;
            tx.commit()
        })
    }

    /// The summary of claims still waiting for a card reached the owner.
    pub fn record_claim_review_summary(&self, now_ms: i64) -> StoreResult<()> {
        self.with_conn(|c| record_post(c, ReviewPost::Summary, now_ms))
    }

    /// How many posts of this kind the owner got after `since_ms`.
    pub fn claim_review_posts_since(&self, kind: ReviewPost, since_ms: i64) -> StoreResult<usize> {
        self.with_conn(|c| {
            c.query_row(
                "SELECT COUNT(*) FROM wiki_claim_review_posts
                  WHERE kind = ?1 AND posted_at_ms > ?2",
                params![kind.as_str(), since_ms],
                |r| r.get::<_, i64>(0),
            )
            .map(|n| n as usize)
        })
    }

    /// Settle a pending review. `false` when it was already settled.
    /// `new_hash` is the hash of an edited claim, so a later scan recognises
    /// it.
    pub fn settle_claim_review(
        &self,
        id: i64,
        status: ClaimReviewStatus,
        new_hash: Option<&str>,
        now_ms: i64,
    ) -> StoreResult<bool> {
        if status == ClaimReviewStatus::Pending {
            return Err(StoreError::InvalidInput(
                "a review cannot be settled as pending".into(),
            ));
        }
        self.with_conn(|c| {
            let settled = c.execute(
                "UPDATE wiki_claim_reviews SET status = ?2, updated_at_ms = ?3
                  WHERE id = ?1 AND status = 'pending'",
                params![id, status.as_str(), now_ms],
            )? > 0;
            if let (true, Some(hash)) = (settled, new_hash) {
                // Ignored when another review already covers the same text.
                c.execute(
                    "UPDATE OR IGNORE wiki_claim_reviews SET claim_hash = ?2 WHERE id = ?1",
                    params![id, hash],
                )?;
            }
            Ok(settled)
        })
    }

    /// The claim is still there but its page changed: point the pending
    /// review at the page as it is now.
    pub fn move_claim_review(&self, id: i64, at: &ClaimLocation, now_ms: i64) -> StoreResult<()> {
        self.with_conn(|c| {
            c.execute(
                "UPDATE wiki_claim_reviews
                    SET page_hash = ?2, section = ?3, line = ?4, other_sources = ?5,
                        removable = ?6, updated_at_ms = ?7
                  WHERE id = ?1 AND status = 'pending'",
                params![
                    id,
                    at.page_hash,
                    at.section,
                    at.line,
                    at.other_sources,
                    at.removable,
                    now_ms
                ],
            )?;
            Ok(())
        })
    }
}
