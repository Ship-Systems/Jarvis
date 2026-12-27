//! Bank links the agent asked for on the owner's behalf (#2189). The agent can
//! only file a request here. The daemon creates the link and sends it to the
//! owner; no URL or token is ever stored in a request.
use crate::store::{stamp, FinanceStore};
use anyhow::{Context, Result};
use chrono::{DateTime, Duration, Utc};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde_json::{json, Value};

/// Requests allowed in any 24 hours, whatever became of them.
pub const DAILY_LIMIT: i64 = 3;
/// Sends tried before a request is given up.
const MAX_ATTEMPTS: i64 = 5;
/// An approval nobody answered stops holding the one open slot.
const APPROVAL_HOURS: i64 = 24;
const OPEN: &str = "'approval_required','pending','sending','delivered','importing'";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkRequest {
    pub id: String,
    pub alias: String,
    pub statements: bool,
    pub update_item: Option<String>,
    /// `approval_required`, `pending`, `sending`, `delivered`, `importing`,
    /// `imported`, `expired`, `failed` or `declined`.
    pub state: String,
    pub session_id: Option<String>,
    pub action_id: Option<String>,
    pub attempts: i64,
    pub items: Vec<String>,
}

/// Why a request was not taken. The code is safe to show anywhere.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Refusal(pub &'static str);

pub(crate) fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS finance_link_requests(
        env TEXT NOT NULL,id TEXT NOT NULL,alias TEXT NOT NULL,statements INTEGER NOT NULL,update_item TEXT,
        state TEXT NOT NULL,error TEXT,session_id TEXT,action_id TEXT,attempts INTEGER NOT NULL DEFAULT 0,
        items TEXT NOT NULL DEFAULT '[]',notified INTEGER NOT NULL DEFAULT 0,
        created_at TEXT NOT NULL,next_at TEXT NOT NULL,PRIMARY KEY(env,id));",
    )?;
    Ok(())
}

const COLUMNS: &str = "id,alias,statements,update_item,state,session_id,action_id,attempts,items";
fn request(row: &rusqlite::Row) -> rusqlite::Result<LinkRequest> {
    let items: String = row.get(8)?;
    Ok(LinkRequest {
        id: row.get(0)?,
        alias: row.get(1)?,
        statements: row.get(2)?,
        update_item: row.get(3)?,
        state: row.get(4)?,
        session_id: row.get(5)?,
        action_id: row.get(6)?,
        attempts: row.get(7)?,
        items: serde_json::from_str(&items).unwrap_or_default(),
    })
}

impl FinanceStore {
    /// File a request. The limits and the insert are one transaction.
    pub fn request_link(
        &mut self,
        env: &str,
        alias: &str,
        statements: bool,
        update_item: Option<&str>,
        now: DateTime<Utc>,
    ) -> Result<std::result::Result<LinkRequest, Refusal>> {
        let alias = alias.trim();
        if alias.is_empty() || alias.len() > 100 {
            return Ok(Err(Refusal("invalid_alias")));
        }
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "UPDATE finance_link_requests SET state='expired',notified=1
            WHERE env=?1 AND state='approval_required' AND created_at<=?2",
            params![env, stamp(now - Duration::hours(APPROVAL_HOURS))],
        )?;
        if let Some(item) = update_item {
            let known: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM finance_items WHERE env=?1 AND id=?2)",
                params![env, item],
                |r| r.get(0),
            )?;
            if !known {
                return Ok(Err(Refusal("unknown_update_item")));
            }
        }
        let open: bool = tx.query_row(
            &format!(
                "SELECT EXISTS(SELECT 1 FROM finance_link_requests WHERE env=?1 AND state IN ({OPEN}))
                OR EXISTS(SELECT 1 FROM finance_sessions WHERE env=?1 AND complete=0
                    AND state='pending' AND expires_at>?2)"
            ),
            params![env, stamp(now)],
            |r| r.get(0),
        )?;
        if open {
            return Ok(Err(Refusal("link_already_open")));
        }
        let recent: i64 = tx.query_row(
            "SELECT COUNT(*) FROM finance_link_requests WHERE env=?1 AND created_at>?2",
            params![env, stamp(now - Duration::hours(24))],
            |r| r.get(0),
        )?;
        if recent >= DAILY_LIMIT {
            return Ok(Err(Refusal("daily_limit_reached")));
        }
        let id = uuid::Uuid::new_v4().to_string();
        // Statement refreshes can be billed, so they wait for the owner.
        let state = if statements {
            "approval_required"
        } else {
            "pending"
        };
        tx.execute(
            "INSERT INTO finance_link_requests(env,id,alias,statements,update_item,state,created_at,next_at)
            VALUES(?1,?2,?3,?4,?5,?6,?7,?7)",
            params![env, id, alias, statements, update_item, state, stamp(now)],
        )?;
        tx.commit()?;
        Ok(Ok(self
            .link_request(env, &id)?
            .context("request exists")?))
    }

    pub fn link_request(&self, env: &str, id: &str) -> Result<Option<LinkRequest>> {
        Ok(self
            .conn
            .query_row(
                &format!("SELECT {COLUMNS} FROM finance_link_requests WHERE env=?1 AND id=?2"),
                params![env, id],
                request,
            )
            .optional()?)
    }

    /// State and error code only.
    pub fn link_status(&self, env: &str, id: &str) -> Result<Option<Value>> {
        Ok(self
            .conn
            .query_row(
                "SELECT state,error FROM finance_link_requests WHERE env=?1 AND id=?2",
                params![env, id],
                |r| {
                    let state: String = r.get(0)?;
                    let shown = if state == "sending" { "pending" } else { &state };
                    Ok(json!({"request_id":id,"status":shown,"error":r.get::<_, Option<String>>(1)?}))
                },
            )
            .optional()?)
    }

    fn in_state(&self, env: &str, filter: &str) -> Result<Vec<LinkRequest>> {
        let mut q = self.conn.prepare(&format!(
            "SELECT {COLUMNS} FROM finance_link_requests WHERE env=?1 AND {filter} ORDER BY created_at,id"
        ))?;
        let rows = q
            .query_map([env], request)?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    /// Requests waiting for the owner's approval card, or for its answer.
    pub fn link_requests_to_approve(&self, env: &str) -> Result<Vec<LinkRequest>> {
        self.in_state(env, "state='approval_required'")
    }

    pub fn set_link_action(&self, env: &str, id: &str, action_id: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE finance_link_requests SET action_id=?3 WHERE env=?1 AND id=?2",
            params![env, id, action_id],
        )?;
        Ok(())
    }

    pub fn answer_link_approval(&self, env: &str, id: &str, approved: bool) -> Result<()> {
        self.conn.execute(
            "UPDATE finance_link_requests SET state=?3,notified=CASE WHEN ?3='declined' THEN 1 ELSE notified END
            WHERE env=?1 AND id=?2 AND state='approval_required'",
            params![env, id, if approved { "pending" } else { "declined" }],
        )?;
        Ok(())
    }

    /// Take the next request due for a link. One left `sending` by a crash is
    /// due again after two minutes; its link was never recorded, so it gets a
    /// new one.
    pub fn claim_link_request(
        &mut self,
        env: &str,
        now: DateTime<Utc>,
    ) -> Result<Option<LinkRequest>> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let claimed = tx
            .query_row(
                &format!(
                    "SELECT {COLUMNS} FROM finance_link_requests
                    WHERE env=?1 AND state IN ('pending','sending') AND next_at<=?2 ORDER BY created_at LIMIT 1"
                ),
                params![env, stamp(now)],
                request,
            )
            .optional()?;
        if let Some(r) = &claimed {
            if let Some(session) = &r.session_id {
                tx.execute(
                    "UPDATE finance_sessions SET state='expired' WHERE env=?1 AND id=?2 AND complete=0",
                    params![env, session],
                )?;
            }
            tx.execute(
                "UPDATE finance_link_requests SET state='sending',attempts=attempts+1,next_at=?3
                WHERE env=?1 AND id=?2",
                params![env, r.id, stamp(now + Duration::minutes(2))],
            )?;
        }
        tx.commit()?;
        Ok(claimed)
    }

    pub fn set_link_session(&self, env: &str, id: &str, session: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE finance_link_requests SET session_id=?3 WHERE env=?1 AND id=?2",
            params![env, id, session],
        )?;
        Ok(())
    }

    pub fn link_delivered(&self, env: &str, id: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE finance_link_requests SET state='delivered',error=NULL WHERE env=?1 AND id=?2 AND state='sending'",
            params![env, id],
        )?;
        Ok(())
    }

    /// The link was not made or not sent. Tried again later, a few times.
    pub fn link_not_delivered(
        &self,
        env: &str,
        id: &str,
        code: &str,
        now: DateTime<Utc>,
    ) -> Result<()> {
        self.conn.execute(
            "UPDATE finance_link_requests SET error=?3,next_at=?4,
            state=CASE WHEN attempts>=?5 THEN 'failed' ELSE 'pending' END
            WHERE env=?1 AND id=?2 AND state='sending'",
            params![
                env,
                id,
                code,
                stamp(now + Duration::minutes(1)),
                MAX_ATTEMPTS
            ],
        )?;
        Ok(())
    }

    /// The owner finished at the bank; these Items came of it.
    pub fn link_authorized(&self, env: &str, session: &str, items: &[String]) -> Result<()> {
        self.conn.execute(
            "UPDATE finance_link_requests SET state='importing',items=?3
            WHERE env=?1 AND session_id=?2 AND state IN ('sending','delivered')",
            params![env, session, serde_json::to_string(items)?],
        )?;
        Ok(())
    }

    /// Bring requests in line with their sessions and imports, and return
    /// those whose end the owner has not been told about.
    pub fn finished_links(&self, env: &str) -> Result<Vec<LinkRequest>> {
        self.conn.execute(
            "UPDATE finance_link_requests SET state='expired' WHERE env=?1 AND state='delivered' AND session_id IN
            (SELECT id FROM finance_sessions WHERE env=?1 AND state='expired')",
            [env],
        )?;
        for r in self.in_state(env, "state='importing'")? {
            let mut imported = !r.items.is_empty();
            for item in &r.items {
                let synced: Option<String> = self
                    .conn
                    .query_row(
                        "SELECT synced_at FROM finance_items WHERE env=?1 AND id=?2",
                        params![env, item],
                        |row| row.get(0),
                    )
                    .optional()?
                    .flatten();
                imported &= synced.is_some();
            }
            if imported {
                self.conn.execute(
                    "UPDATE finance_link_requests SET state='imported' WHERE env=?1 AND id=?2",
                    params![env, r.id],
                )?;
            }
        }
        self.in_state(
            env,
            "notified=0 AND state IN ('imported','expired','failed')",
        )
    }

    pub fn link_notified(&self, env: &str, id: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE finance_link_requests SET notified=1 WHERE env=?1 AND id=?2",
            params![env, id],
        )?;
        Ok(())
    }

    /// What was imported: account names, last digits, a count and a date
    /// range. Never balances, amounts, merchants or IDs.
    pub fn link_summary(&self, r: &LinkRequest, env: &str) -> Result<String> {
        let mut lines = vec![format!("Connected {}.", r.alias)];
        for item in &r.items {
            let mut q = self.conn.prepare(
                "SELECT name,mask FROM finance_accounts WHERE env=?1 AND item_id=?2 ORDER BY name,id",
            )?;
            let accounts = q
                .query_map(params![env, item], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            for (name, mask) in accounts {
                let ending = mask.map(|m| format!(" ending {m}")).unwrap_or_default();
                lines.push(format!("- {name}{ending}"));
            }
            let (count, first, last): (i64, Option<String>, Option<String>) = self.conn.query_row(
                "SELECT COUNT(*),MIN(date),MAX(date) FROM finance_transactions
                WHERE env=?1 AND item_id=?2 AND removed=0",
                params![env, item],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )?;
            lines.push(match (first, last) {
                (Some(first), Some(last)) => format!("{count} transactions, {first} to {last}."),
                _ => "No transactions yet; more history may still arrive.".into(),
            });
        }
        Ok(lines.join("\n"))
    }

    /// Whether anything here needs the worker, without touching the network.
    pub fn has_link_work(&self, env: &str) -> Result<bool> {
        Ok(self.conn.query_row(
            &format!(
                "SELECT EXISTS(SELECT 1 FROM finance_link_requests WHERE env=?1
                AND (state IN ({OPEN}) OR (notified=0 AND state IN ('imported','expired','failed'))))"
            ),
            [env],
            |r| r.get(0),
        )?)
    }
}
