//! Emails that wait for a calendar event to be approved (#1374). The row holds
//! the composed email, never the event's join link.

use crate::{Store, StoreResult};
use rusqlite::{params, OptionalExtension};

pub(crate) const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS event_drafts (
    event_action_id TEXT PRIMARY KEY, request TEXT NOT NULL,
    state TEXT NOT NULL DEFAULT 'waiting', attempts INTEGER NOT NULL DEFAULT 0,
    updated_ms INTEGER NOT NULL);";

/// Tries before an email is given up.
pub const MAX_ATTEMPTS: i64 = 3;
/// A claim older than this was cut short by a restart.
pub const CLAIM_LEASE_MS: i64 = 10 * 60 * 1000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DueEventDraft {
    pub event_action_id: String,
    pub request: String,
    /// The event's receipt when it was created; `None` when it was skipped,
    /// failed or expired.
    pub receipt: Option<String>,
}

impl Store {
    /// `false` when an email already waits for this event.
    pub fn add_event_draft(&self, event_action_id: &str, request: &str, now_ms: i64) -> StoreResult<bool> {
        self.with_conn(|c| {
            Ok(c.execute(
                "INSERT OR IGNORE INTO event_drafts(event_action_id, request, updated_ms) VALUES (?1, ?2, ?3)",
                params![event_action_id, request, now_ms],
            )? == 1)
        })
    }

    /// Claim one email whose event has been decided.
    pub fn claim_event_draft(&self, now_ms: i64) -> StoreResult<Option<DueEventDraft>> {
        self.with_conn(|c| {
            let tx = rusqlite::Transaction::new_unchecked(c, rusqlite::TransactionBehavior::Immediate)?;
            let due = tx
                .query_row(
                    "SELECT d.event_action_id, d.request, CASE WHEN a.status = 'sent' THEN COALESCE(a.draftBody, '') END
                     FROM event_drafts d LEFT JOIN actions a ON a.id = d.event_action_id
                     WHERE (d.state = 'waiting' OR (d.state = 'posting' AND d.updated_ms <= ?1 - ?2))
                       AND d.attempts < ?3 AND COALESCE(a.status, '') NOT IN ('pending', 'scheduled', 'sending')
                     ORDER BY d.updated_ms LIMIT 1",
                    params![now_ms, CLAIM_LEASE_MS, MAX_ATTEMPTS],
                    |r| Ok(DueEventDraft { event_action_id: r.get(0)?, request: r.get(1)?, receipt: r.get(2)? }),
                )
                .optional()?;
            if let Some(due) = &due {
                tx.execute(
                    "UPDATE event_drafts SET state = 'posting', attempts = attempts + 1, updated_ms = ?2 WHERE event_action_id = ?1",
                    params![due.event_action_id, now_ms],
                )?;
            }
            tx.commit()?;
            Ok(due)
        })
    }

    /// Record a claimed email's result. Returns whether it will be tried again.
    pub fn finish_event_draft(&self, event_action_id: &str, posted: bool, now_ms: i64) -> StoreResult<bool> {
        self.with_conn(|c| {
            c.execute(
                "UPDATE event_drafts SET updated_ms = ?3, state = CASE WHEN ?2 THEN 'posted' WHEN attempts >= ?4 THEN 'failed' ELSE 'waiting' END
                 WHERE event_action_id = ?1 AND state = 'posting'",
                params![event_action_id, posted, now_ms, MAX_ATTEMPTS],
            )?;
            c.query_row("SELECT state = 'waiting' FROM event_drafts WHERE event_action_id = ?1", [event_action_id], |r| r.get(0))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ActionStatus;

    fn event(store: &Store) -> String {
        store.log_action("gcal-create:synthetic", None, "owner@example.test", "Create event: Intro", None, Some("Intro"), ActionStatus::Pending).unwrap()
    }

    #[test]
    fn an_email_waits_until_its_event_is_decided_and_is_claimed_once() {
        let store = Store::open(":memory:").unwrap();
        let id = event(&store);
        assert!(store.add_event_draft(&id, "{}", 1).unwrap());
        assert!(!store.add_event_draft(&id, "other", 1).unwrap(), "one email per event");
        assert_eq!(store.claim_event_draft(2).unwrap(), None, "still pending");
        store.update_action_status(&id, ActionStatus::Sent, Some("Intro\nmeet: https://meet.example.test/a"), None).unwrap();
        let due = store.claim_event_draft(3).unwrap().unwrap();
        assert_eq!(due.request, "{}");
        assert!(due.receipt.unwrap().contains("meet: "));
        assert_eq!(store.claim_event_draft(4).unwrap(), None, "claimed");
        assert!(!store.finish_event_draft(&id, true, 5).unwrap());
        assert_eq!(store.claim_event_draft(i64::MAX / 2).unwrap(), None, "posted once");
    }

    #[test]
    fn a_skipped_failed_or_missing_event_has_no_receipt() {
        for status in [Some(ActionStatus::Rejected), Some(ActionStatus::Error), None] {
            let store = Store::open(":memory:").unwrap();
            let id = event(&store);
            store.add_event_draft(if status.is_some() { &id } else { "gone" }, "{}", 1).unwrap();
            if let Some(status) = status {
                store.update_action_status(&id, status, Some("meet: https://meet.example.test/a"), None).unwrap();
            }
            assert_eq!(store.claim_event_draft(2).unwrap().unwrap().receipt, None);
        }
    }

    #[test]
    fn failures_retry_three_times_and_an_interrupted_claim_is_taken_over() {
        let store = Store::open(":memory:").unwrap();
        store.add_event_draft("gone", "{}", 1).unwrap();
        assert!(store.claim_event_draft(10).unwrap().is_some());
        assert!(store.claim_event_draft(10 + CLAIM_LEASE_MS - 1).unwrap().is_none());
        assert!(store.claim_event_draft(10 + CLAIM_LEASE_MS).unwrap().is_some());
        assert!(store.finish_event_draft("gone", false, 11).unwrap(), "one try left");
        assert!(store.claim_event_draft(12).unwrap().is_some());
        assert!(!store.finish_event_draft("gone", false, 13).unwrap());
        assert!(store.claim_event_draft(i64::MAX / 2).unwrap().is_none());
    }
}
