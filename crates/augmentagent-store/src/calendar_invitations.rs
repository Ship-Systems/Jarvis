//! Calendar invitations the owner has not answered (#2292). The calendar
//! poller replaces an account's set on each check; the heartbeat sweep reads
//! the ones that have waited.
use crate::{Store, StoreResult};
use rusqlite::{params, Connection, OptionalExtension, Transaction, TransactionBehavior};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CalendarInvitation {
    pub account: String,
    /// The event, or its series, so a repeating meeting is one invitation.
    pub invite_id: String,
    pub summary: String,
    pub organizer: String,
    /// The next occurrence.
    pub start_ms: i64,
    /// When a check first saw it unanswered. The invitation may be older.
    pub first_seen_ms: i64,
}

pub(crate) fn migrate(c: &Connection) -> StoreResult<()> {
    c.execute_batch(
        "CREATE TABLE IF NOT EXISTS calendar_invitations (
        account TEXT NOT NULL, invite_id TEXT NOT NULL, summary TEXT NOT NULL,
        organizer TEXT NOT NULL, start_ms INTEGER NOT NULL, first_seen_ms INTEGER NOT NULL,
        PRIMARY KEY(account, invite_id));
        CREATE TABLE IF NOT EXISTS calendar_invitation_checks (
        account TEXT PRIMARY KEY, checked_at_ms INTEGER NOT NULL);",
    )?;
    Ok(())
}

impl Store {
    /// Whether `account` was last checked more than `every_ms` ago, or never.
    pub fn calendar_invitations_due(
        &self,
        account: &str,
        every_ms: i64,
        now: i64,
    ) -> StoreResult<bool> {
        let last: Option<i64> = self.with_conn(|c| {
            c.query_row(
                "SELECT checked_at_ms FROM calendar_invitation_checks WHERE account=?1",
                [account],
                |r| r.get(0),
            )
            .optional()
        })?;
        Ok(last.is_none_or(|at| now - at >= every_ms))
    }

    /// Record a completed check. `open` is everything still unanswered, so an
    /// invitation missing from it was answered, withdrawn or has passed.
    pub fn replace_calendar_invitations(
        &self,
        account: &str,
        open: &[CalendarInvitation],
        now: i64,
    ) -> StoreResult<()> {
        self.with_conn(|c| {
            let tx = Transaction::new_unchecked(c, TransactionBehavior::Immediate)?;
            for i in open {
                tx.execute(
                    "INSERT INTO calendar_invitations(account,invite_id,summary,organizer,start_ms,first_seen_ms)
                    VALUES(?1,?2,?3,?4,?5,?6) ON CONFLICT(account,invite_id) DO UPDATE SET
                    summary=excluded.summary,organizer=excluded.organizer,start_ms=excluded.start_ms",
                    params![account, i.invite_id, i.summary, i.organizer, i.start_ms, now],
                )?;
            }
            let known: Vec<String> = {
                let mut q = tx.prepare("SELECT invite_id FROM calendar_invitations WHERE account=?1")?;
                let rows = q.query_map([account], |r| r.get(0))?;
                rows.collect::<rusqlite::Result<_>>()?
            };
            for id in known.iter().filter(|id| !open.iter().any(|i| i.invite_id == **id)) {
                tx.execute("DELETE FROM calendar_invitations WHERE account=?1 AND invite_id=?2", params![account, id])?;
            }
            tx.execute(
                "INSERT INTO calendar_invitation_checks VALUES(?1,?2)
                ON CONFLICT(account) DO UPDATE SET checked_at_ms=excluded.checked_at_ms",
                params![account, now],
            )?;
            tx.commit()
        })
    }
}
