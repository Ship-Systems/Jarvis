//! `proactive_signals` + `proactive_scan_runs` query helpers, layered onto
//! `Store` as an extension trait.
//!
//! The *schema* for both tables ships in `augmentagent-store`'s additive
//! `migrate()` (already merged via the #81 scaffold) — this crate never runs
//! DDL of its own. We only add the typed CRUD the proactive engine needs,
//! reusing `Store::with_conn` so we share the daemon's single WAL connection
//! rather than racing it with a second writer.

use augmentagent_store::{rusqlite, Store, StoreResult};
use rusqlite::{params, OptionalExtension};
use uuid::Uuid;

use crate::scan::{ProactiveSignal, SignalKind, SuggestedAction, Urgency};
use crate::suppress::UserAction;

/// Lifecycle state of a stored signal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignalStatus {
    Pending,
    Dispatched,
    Snoozed,
    Dismissed,
}

impl SignalStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Dispatched => "dispatched",
            Self::Snoozed => "snoozed",
            Self::Dismissed => "dismissed",
        }
    }
}

/// A stored row joined back into a typed signal + lifecycle metadata.
#[derive(Debug, Clone)]
pub struct StoredSignal {
    pub signal: ProactiveSignal,
    pub status: String,
    pub created_at_ms: i64,
    pub snooze_until_ms: Option<i64>,
    pub dispatched_at_ms: Option<i64>,
}

const SIGNAL_COLUMNS: &str = "id, kind, person_slug, urgency, headline, detail, \
     suggested_action_json, status, snooze_until_ms, created_at_ms, \
     dispatched_at_ms, dedup_key";

fn stored_signal(row: &rusqlite::Row) -> rusqlite::Result<StoredSignal> {
    let kind: String = row.get(1)?;
    let urgency: String = row.get(3)?;
    let action_json: Option<String> = row.get(6)?;
    Ok(StoredSignal {
        signal: ProactiveSignal {
            id: row.get(0)?,
            kind: SignalKind::parse(&kind).unwrap_or(SignalKind::StaleContact),
            person_slug: row.get(2)?,
            urgency: Urgency::parse(&urgency),
            headline: row.get(4)?,
            detail: row.get(5)?,
            suggested_action: action_json
                .as_deref()
                .and_then(|s| serde_json::from_str::<SuggestedAction>(s).ok()),
            dedup_key: row.get(11)?,
        },
        status: row.get(7)?,
        snooze_until_ms: row.get(8)?,
        created_at_ms: row.get(9)?,
        dispatched_at_ms: row.get(10)?,
    })
}

/// Set a signal's status and record the owner's choice for its dedup key, or
/// change nothing when the id is unknown. `until_ms` ends both together.
fn close_signal(
    store: &Store,
    id: &str,
    status: &str,
    action: UserAction,
    now_ms: i64,
    until_ms: Option<i64>,
) -> StoreResult<bool> {
    store.with_conn(|c| {
        let tx = c.unchecked_transaction()?;
        let scope: Option<String> = tx
            .query_row(
                "UPDATE proactive_signals \
                    SET status = ?2, snooze_until_ms = COALESCE(?3, snooze_until_ms) \
                  WHERE id = ?1 RETURNING dedup_key",
                params![id, status, until_ms],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(scope) = &scope {
            tx.execute(
                "INSERT INTO proactive_user_actions \
                    (id, action, scope, created_at_ms, expires_at_ms) \
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![Uuid::new_v4().to_string(), action.as_str(), scope, now_ms, until_ms],
            )?;
        }
        tx.commit()?;
        Ok(scope.is_some())
    })
}

/// Proactive-engine query surface, implemented for `Store`.
pub trait ProactiveStore {
    fn insert_signal(&self, sig: &ProactiveSignal) -> StoreResult<String>;
    fn recent_signal_exists(
        &self,
        dedup_key: &str,
        now_ms: i64,
        window_ms: i64,
    ) -> StoreResult<bool>;
    fn mark_signal_dispatched(&self, id: &str, now_ms: i64) -> StoreResult<()>;
    fn list_signals(
        &self,
        limit: u32,
        now_ms: i64,
        include_terminal: bool,
    ) -> StoreResult<Vec<StoredSignal>>;
    fn get_signal(&self, id: &str) -> StoreResult<Option<StoredSignal>>;
    /// Snooze or dismiss as the dashboard does: the row changes and the
    /// matching user action is recorded for its dedup key, in one transaction,
    /// so the rule can't bring it back (#3669). False for an unknown id.
    fn snooze_signal(&self, id: &str, now_ms: i64, days: u32) -> StoreResult<bool>;
    fn dismiss_signal(&self, id: &str) -> StoreResult<bool>;
    fn scan_last_run(&self, scan_id: &str) -> StoreResult<Option<i64>>;
    fn set_scan_last_run(&self, scan_id: &str, now_ms: i64) -> StoreResult<()>;
}

impl ProactiveStore for Store {
    fn insert_signal(&self, sig: &ProactiveSignal) -> StoreResult<String> {
        let id = if sig.id.is_empty() {
            Uuid::new_v4().to_string()
        } else {
            sig.id.clone()
        };
        let action_json = sig
            .suggested_action
            .as_ref()
            .map(|a| serde_json::to_string(a).unwrap_or_default());
        let now = now_ms();
        self.with_conn(|c| {
            c.execute(
                "INSERT INTO proactive_signals \
                    (id, kind, person_slug, urgency, headline, detail, \
                     suggested_action_json, status, snooze_until_ms, dedup_key, \
                     created_at_ms, dispatched_at_ms) \
                 VALUES (?1,?2,?3,?4,?5,?6,?7,'pending',NULL,?8,?9,NULL)",
                params![
                    id,
                    sig.kind.as_str(),
                    sig.person_slug,
                    sig.urgency.as_str(),
                    sig.headline,
                    sig.detail,
                    action_json,
                    sig.dedup_key,
                    now,
                ],
            )?;
            Ok(())
        })?;
        Ok(id)
    }

    fn recent_signal_exists(
        &self,
        dedup_key: &str,
        now_ms: i64,
        window_ms: i64,
    ) -> StoreResult<bool> {
        let since = now_ms - window_ms;
        self.with_conn(|c| {
            let n: i64 = c.query_row(
                "SELECT COUNT(*) FROM proactive_signals \
                 WHERE dedup_key = ?1 AND created_at_ms >= ?2 \
                   AND status != 'dismissed'",
                params![dedup_key, since],
                |r| r.get(0),
            )?;
            Ok(n > 0)
        })
    }

    fn mark_signal_dispatched(&self, id: &str, now_ms: i64) -> StoreResult<()> {
        self.with_conn(|c| {
            c.execute(
                "UPDATE proactive_signals \
                    SET status = 'dispatched', dispatched_at_ms = ?2 \
                  WHERE id = ?1 AND status = 'pending'",
                params![id, now_ms],
            )?;
            Ok(())
        })
    }

    fn list_signals(
        &self,
        limit: u32,
        now_ms: i64,
        include_terminal: bool,
    ) -> StoreResult<Vec<StoredSignal>> {
        self.with_conn(|c| {
            let filter = if include_terminal {
                ""
            } else {
                "WHERE status != 'dismissed' \
                   AND (snooze_until_ms IS NULL OR snooze_until_ms <= ?2)"
            };
            let mut stmt = c.prepare(&format!(
                "SELECT {SIGNAL_COLUMNS} FROM proactive_signals {filter} \
                  ORDER BY created_at_ms DESC LIMIT ?1"
            ))?;
            let rows = if include_terminal {
                stmt.query_map(params![limit], stored_signal)?
                    .collect::<rusqlite::Result<Vec<_>>>()?
            } else {
                stmt.query_map(params![limit, now_ms], stored_signal)?
                    .collect::<rusqlite::Result<Vec<_>>>()?
            };
            Ok(rows)
        })
    }

    fn get_signal(&self, id: &str) -> StoreResult<Option<StoredSignal>> {
        self.with_conn(|c| {
            c.query_row(
                &format!("SELECT {SIGNAL_COLUMNS} FROM proactive_signals WHERE id = ?1"),
                params![id],
                stored_signal,
            )
            .optional()
        })
    }

    fn snooze_signal(&self, id: &str, now_ms: i64, days: u32) -> StoreResult<bool> {
        let until = now_ms + (days as i64) * 24 * 60 * 60 * 1000;
        close_signal(self, id, "snoozed", UserAction::Snooze, now_ms, Some(until))
    }

    fn dismiss_signal(&self, id: &str) -> StoreResult<bool> {
        close_signal(self, id, "dismissed", UserAction::Dismiss, now_ms(), None)
    }

    fn scan_last_run(&self, scan_id: &str) -> StoreResult<Option<i64>> {
        self.with_conn(|c| {
            c.query_row(
                "SELECT last_run_at_ms FROM proactive_scan_runs WHERE scan_id = ?1",
                params![scan_id],
                |r| r.get(0),
            )
            .optional()
        })
    }

    fn set_scan_last_run(&self, scan_id: &str, now_ms: i64) -> StoreResult<()> {
        self.with_conn(|c| {
            c.execute(
                "INSERT INTO proactive_scan_runs (scan_id, last_run_at_ms) \
                 VALUES (?1, ?2) \
                 ON CONFLICT(scan_id) DO UPDATE SET last_run_at_ms = ?2",
                params![scan_id, now_ms],
            )?;
            Ok(())
        })
    }
}

/// #57 opt-in + rate-limit gate helpers, on `Store`. The opt-in flag lives
/// in the Node-owned generic `config` table (key `proactive_enabled`,
/// value `"1"`/`"true"` to enable). Read-through only — we never write it
/// (the dashboard does).
pub trait ProactiveGateStore {
    /// True iff the user has explicitly opted into proactive nudges.
    fn proactive_opted_in(&self) -> bool;
    /// Count signals dispatched since `since_ms` (rolling rate-limit window).
    fn dispatched_since(&self, since_ms: i64) -> StoreResult<i64>;
}

impl ProactiveGateStore for Store {
    fn proactive_opted_in(&self) -> bool {
        self.with_conn(|c| {
            let v: Option<String> = c
                .query_row(
                    "SELECT value FROM config WHERE key = 'proactive_enabled'",
                    [],
                    |r| r.get(0),
                )
                .optional()?;
            Ok(matches!(
                v.as_deref(),
                Some("1") | Some("true") | Some("yes") | Some("on")
            ))
        })
        .unwrap_or(false)
    }

    fn dispatched_since(&self, since_ms: i64) -> StoreResult<i64> {
        self.with_conn(|c| {
            let n: i64 = c.query_row(
                "SELECT COUNT(*) FROM proactive_signals \
                 WHERE dispatched_at_ms IS NOT NULL AND dispatched_at_ms >= ?1",
                params![since_ms],
                |r| r.get(0),
            )?;
            Ok(n)
        })
    }
}

/// What `proactive dismiss` tells the owner: this is permanent.
pub fn dismissed_note(person: Option<&str>) -> String {
    let whom = person.map(|p| format!(" for {p}")).unwrap_or_default();
    format!(
        "This nudge will not come back{whom}. For a pause instead, use `proactive snooze <id> --days 7`."
    )
}

/// Epoch-millis now.
pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scan::{ProactiveSignal, SignalKind, Urgency};

    fn store() -> (tempfile::TempDir, std::sync::Arc<Store>) {
        crate::testutil::test_store()
    }

    fn sig(dedup: &str) -> ProactiveSignal {
        ProactiveSignal::new(
            SignalKind::StaleContact,
            Urgency::Normal,
            "Reach out to Jane",
            "No contact in 45 days (cadence 30)",
            dedup,
        )
        .with_person("jane_at_corp_example_com")
    }

    #[test]
    fn insert_and_list_roundtrip() {
        let (_d, s) = store();
        let id = s.insert_signal(&sig("jane#stale")).unwrap();
        assert!(!id.is_empty());
        let rows = s.list_signals(10, now_ms(), false).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].signal.headline, "Reach out to Jane");
        assert_eq!(rows[0].status, "pending");
        assert_eq!(
            rows[0].signal.person_slug.as_deref(),
            Some("jane_at_corp_example_com")
        );
    }

    #[test]
    fn dedup_window_detects_recent() {
        let (_d, s) = store();
        s.insert_signal(&sig("jane#stale")).unwrap();
        let now = now_ms();
        assert!(s.recent_signal_exists("jane#stale", now, 60_000).unwrap());
        assert!(!s.recent_signal_exists("bob#stale", now, 60_000).unwrap());
        assert!(!s.recent_signal_exists("jane#stale", now, -1).unwrap());
    }

    #[test]
    fn dispatch_then_snooze_then_dismiss() {
        let (_d, s) = store();
        let id = s.insert_signal(&sig("k")).unwrap();
        let now = now_ms();
        s.mark_signal_dispatched(&id, now).unwrap();
        let rows = s.list_signals(10, now, true).unwrap();
        assert_eq!(rows[0].status, "dispatched");
        assert!(rows[0].dispatched_at_ms.is_some());

        assert!(s.snooze_signal(&id, now, 7).unwrap());
        assert_eq!(s.list_signals(10, now, false).unwrap().len(), 0);
        let future = now + 8 * 24 * 60 * 60 * 1000;
        assert_eq!(s.list_signals(10, future, false).unwrap().len(), 1);

        assert!(s.dismiss_signal(&id).unwrap());
        assert_eq!(s.list_signals(10, future, false).unwrap().len(), 0);
        assert_eq!(s.list_signals(10, future, true).unwrap().len(), 1);
    }

    /// The runner, with the real suppression table and an always-stale person.
    fn runner(
        s: &std::sync::Arc<Store>,
    ) -> (tempfile::TempDir, crate::runner::ProactiveRunner) {
        let wiki = tempfile::tempdir().unwrap();
        let layout = augmentagent_wiki::WikiLayout::new(wiki.path().to_path_buf());
        layout.bootstrap().unwrap();
        std::fs::write(
            layout.person_page("jane@x.example.com"),
            "---\nname: Jane\ncadence: weekly\nupdated: 2020-01-01\n---\n# Jane\n",
        )
        .unwrap();
        let runner = crate::runner::ProactiveRunner::new(
            std::sync::Arc::clone(s),
            std::sync::Arc::new(augmentagent_approval_discord::NoopBroker),
            wiki.path().to_path_buf(),
            vec![std::sync::Arc::new(crate::rules::stale_contact::StaleContactScan)],
        )
        .with_suppression(std::sync::Arc::new(crate::TableSuppression::new(
            std::sync::Arc::clone(s),
        )));
        (wiki, runner)
    }

    /// (action, scope, expires_at_ms) rows, as the dashboard writes them.
    fn actions(s: &Store) -> Vec<(String, String, Option<i64>)> {
        s.with_conn(|c| {
            c.prepare("SELECT action, scope, expires_at_ms FROM proactive_user_actions")?
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                .collect()
        })
        .unwrap()
    }

    #[tokio::test]
    async fn cli_dismissed_signal_does_not_return() {
        let (_d, s) = store();
        let (_w, runner) = runner(&s);
        assert_eq!(runner.run_once(false).await.persisted, 1);
        let id = s.list_signals(1, now_ms(), false).unwrap()[0].signal.id.clone();
        assert!(s.dismiss_signal(&id).unwrap());
        let again = runner.run_once(false).await;
        assert_eq!((again.persisted, again.suppressed), (0, 1));
    }

    #[tokio::test]
    async fn cli_snoozed_signal_returns_only_after_expiry() {
        let (_d, s) = store();
        let (_w, runner) = runner(&s);
        runner.run_once(false).await;
        let stored = s.list_signals(1, now_ms(), false).unwrap().remove(0).signal;
        let now = now_ms();
        assert!(s.snooze_signal(&stored.id, now, 7).unwrap());
        // Past the rule's own 23-hour repeat window, still inside the snooze.
        s.with_conn(|c| {
            c.execute("UPDATE proactive_signals SET created_at_ms = created_at_ms - 172800000", [])
        })
        .unwrap();
        let again = runner.run_once(false).await;
        assert_eq!((again.persisted, again.suppressed), (0, 1));
        let suppression = crate::TableSuppression::new(std::sync::Arc::clone(&s));
        use crate::runner::SuppressionCheck;
        let week = 7 * 24 * 60 * 60 * 1000;
        assert!(suppression.is_suppressed(&stored, now + week - 1));
        assert!(!suppression.is_suppressed(&stored, now + week));
    }

    #[test]
    fn dashboard_and_cli_write_the_same_action() {
        use crate::suppress::{ProactiveActionsStore, UserAction};
        let (_d, s) = store();
        let id = s.insert_signal(&sig("stale_contact:jane")).unwrap();
        // What the dashboard records for "Stop tracking": action, dedup key, no expiry.
        s.record_user_action(UserAction::Dismiss, "stale_contact:jane", None)
            .unwrap();
        s.dismiss_signal(&id).unwrap();
        let rows = actions(&s);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0], rows[1]);

        let now = now_ms();
        s.snooze_signal(&id, now, 3).unwrap();
        let until = now + 3 * 24 * 60 * 60 * 1000;
        assert_eq!(
            actions(&s)[2],
            ("snooze".into(), "stale_contact:jane".into(), Some(until))
        );
        assert_eq!(s.get_signal(&id).unwrap().unwrap().snooze_until_ms, Some(until));
    }

    #[test]
    fn dismissing_says_it_is_permanent_and_offers_a_pause() {
        let note = dismissed_note(Some("jane"));
        assert!(note.contains("will not come back for jane") && note.contains("snooze"));
        assert!(dismissed_note(None).starts_with("This nudge will not come back. "));
    }

    #[test]
    fn unknown_id_writes_nothing() {
        let (_d, s) = store();
        s.insert_signal(&sig("k")).unwrap();
        assert!(!s.dismiss_signal("nope").unwrap());
        assert!(!s.snooze_signal("nope", now_ms(), 7).unwrap());
        assert!(actions(&s).is_empty());
        assert_eq!(s.list_signals(10, now_ms(), false).unwrap()[0].status, "pending");
    }

    #[test]
    fn scan_cursor_upserts() {
        let (_d, s) = store();
        assert_eq!(s.scan_last_run("stale_contact").unwrap(), None);
        s.set_scan_last_run("stale_contact", 1000).unwrap();
        assert_eq!(s.scan_last_run("stale_contact").unwrap(), Some(1000));
        s.set_scan_last_run("stale_contact", 2000).unwrap();
        assert_eq!(s.scan_last_run("stale_contact").unwrap(), Some(2000));
    }

    #[test]
    fn dismissed_row_not_counted_as_recent() {
        let (_d, s) = store();
        let id = s.insert_signal(&sig("k")).unwrap();
        let now = now_ms();
        s.dismiss_signal(&id).unwrap();
        assert!(!s.recent_signal_exists("k", now, 60_000).unwrap());
    }
}
