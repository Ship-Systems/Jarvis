//! #3406 — per-call timing for chat turns.
//!
//! One row per reasoner call made inside a chat turn (Discord, web, Slack,
//! WhatsApp and iMessage owner text; never voice). A turn that was never
//! claimed as a surface turn (legacy and fallback routes, Discord DMs) still
//! gets rows, grouped by `turn_uid`, with NULL surface keys. Content-free:
//! tool names and timings only, never arguments, results or message text.
use crate::{Store, StoreResult};
use rusqlite::{params, Connection, Row};

pub(crate) fn migrate(conn: &Connection) -> StoreResult<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS chat_turn_metrics (
            turn_uid TEXT NOT NULL,
            call_seq INTEGER NOT NULL CHECK(call_seq >= 0),
            platform TEXT,
            account_id TEXT,
            conversation_id TEXT,
            thread_id TEXT,
            turn_id TEXT,
            provider TEXT NOT NULL,
            model TEXT,
            effort TEXT,
            received_at_ms INTEGER NOT NULL,
            call_started_at_ms INTEGER NOT NULL,
            spawn_at_ms INTEGER,
            admitted_at_ms INTEGER,
            prompt_written_at_ms INTEGER,
            init_at_ms INTEGER,
            first_event_at_ms INTEGER,
            first_text_at_ms INTEGER,
            result_at_ms INTEGER,
            ended_at_ms INTEGER NOT NULL,
            tool_calls INTEGER NOT NULL DEFAULT 0 CHECK(tool_calls >= 0),
            parallel_messages INTEGER NOT NULL DEFAULT 0 CHECK(parallel_messages >= 0),
            tool_names TEXT NOT NULL DEFAULT '[]',
            mcp_servers TEXT NOT NULL DEFAULT '[]',
            primer_ms INTEGER,
            primer_outcome TEXT,
            primer_chars INTEGER,
            outcome TEXT NOT NULL,
            PRIMARY KEY(turn_uid, call_seq)
        );
        CREATE INDEX IF NOT EXISTS idx_chat_turn_metrics_received
            ON chat_turn_metrics(received_at_ms);",
    )?;
    Ok(())
}

/// The five keys of a claimed `surface_native_turns` row.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ChatTurnKeys {
    pub platform: String,
    pub account_id: String,
    pub conversation_id: String,
    pub thread_id: String,
    pub turn_id: String,
}

/// One reasoner call inside a chat turn. Timestamps are ms since the epoch on
/// the daemon clock; `None` means the phase was not observed (a non-Claude
/// provider, or a call that failed before it).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ChatTurnMetric {
    pub turn_uid: String,
    pub call_seq: u32,
    pub keys: Option<ChatTurnKeys>,
    pub provider: String,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub received_at_ms: i64,
    pub call_started_at_ms: i64,
    pub spawn_at_ms: Option<i64>,
    pub admitted_at_ms: Option<i64>,
    pub prompt_written_at_ms: Option<i64>,
    pub init_at_ms: Option<i64>,
    pub first_event_at_ms: Option<i64>,
    pub first_text_at_ms: Option<i64>,
    pub result_at_ms: Option<i64>,
    pub ended_at_ms: i64,
    pub tool_calls: u32,
    pub parallel_messages: u32,
    /// Tool names per assistant message, in order.
    pub tool_names: Vec<Vec<String>>,
    /// MCP servers from the init event, as `name:status`.
    pub mcp_servers: Vec<String>,
    pub primer_ms: Option<i64>,
    pub primer_outcome: Option<String>,
    pub primer_chars: Option<i64>,
    pub outcome: String,
}

/// A stored row plus the user-visible surface turn time
/// (`finished_at_ms - created_at_ms`) when the turn was claimed and finished.
#[derive(Debug, Clone, PartialEq)]
pub struct ChatTurnMetricRow {
    pub metric: ChatTurnMetric,
    pub surface_turn_ms: Option<i64>,
}

const COLUMNS: &str = "turn_uid, call_seq, platform, account_id, conversation_id, thread_id, turn_id, \
    provider, model, effort, received_at_ms, call_started_at_ms, spawn_at_ms, admitted_at_ms, \
    prompt_written_at_ms, init_at_ms, first_event_at_ms, first_text_at_ms, result_at_ms, ended_at_ms, \
    tool_calls, parallel_messages, tool_names, mcp_servers, primer_ms, primer_outcome, primer_chars, outcome";

fn read(row: &Row<'_>) -> rusqlite::Result<ChatTurnMetricRow> {
    let platform: Option<String> = row.get(2)?;
    let keys = match platform {
        Some(platform) => Some(ChatTurnKeys {
            platform,
            account_id: row.get(3)?,
            conversation_id: row.get(4)?,
            thread_id: row.get(5)?,
            turn_id: row.get(6)?,
        }),
        None => None,
    };
    let tool_names: String = row.get(22)?;
    let mcp_servers: String = row.get(23)?;
    Ok(ChatTurnMetricRow {
        metric: ChatTurnMetric {
            turn_uid: row.get(0)?,
            call_seq: row.get(1)?,
            keys,
            provider: row.get(7)?,
            model: row.get(8)?,
            effort: row.get(9)?,
            received_at_ms: row.get(10)?,
            call_started_at_ms: row.get(11)?,
            spawn_at_ms: row.get(12)?,
            admitted_at_ms: row.get(13)?,
            prompt_written_at_ms: row.get(14)?,
            init_at_ms: row.get(15)?,
            first_event_at_ms: row.get(16)?,
            first_text_at_ms: row.get(17)?,
            result_at_ms: row.get(18)?,
            ended_at_ms: row.get(19)?,
            tool_calls: row.get(20)?,
            parallel_messages: row.get(21)?,
            tool_names: serde_json::from_str(&tool_names).unwrap_or_default(),
            mcp_servers: serde_json::from_str(&mcp_servers).unwrap_or_default(),
            primer_ms: row.get(24)?,
            primer_outcome: row.get(25)?,
            primer_chars: row.get(26)?,
            outcome: row.get(27)?,
        },
        surface_turn_ms: row.get(28)?,
    })
}

impl Store {
    /// Record one call. A row already stored for the same `(turn_uid,
    /// call_seq)` is kept: the first write wins.
    pub fn record_chat_turn_metric(&self, m: &ChatTurnMetric) -> StoreResult<()> {
        let keys = m.keys.as_ref();
        let tool_names = serde_json::to_string(&m.tool_names).unwrap_or_else(|_| "[]".into());
        let mcp_servers = serde_json::to_string(&m.mcp_servers).unwrap_or_else(|_| "[]".into());
        self.with_conn(|c| {
            c.execute(
                &format!(
                    "INSERT INTO chat_turn_metrics ({COLUMNS}) VALUES \
                     (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22,?23,?24,?25,?26,?27,?28) \
                     ON CONFLICT(turn_uid, call_seq) DO NOTHING"
                ),
                params![
                    m.turn_uid,
                    m.call_seq,
                    keys.map(|k| &k.platform),
                    keys.map(|k| &k.account_id),
                    keys.map(|k| &k.conversation_id),
                    keys.map(|k| &k.thread_id),
                    keys.map(|k| &k.turn_id),
                    m.provider,
                    m.model,
                    m.effort,
                    m.received_at_ms,
                    m.call_started_at_ms,
                    m.spawn_at_ms,
                    m.admitted_at_ms,
                    m.prompt_written_at_ms,
                    m.init_at_ms,
                    m.first_event_at_ms,
                    m.first_text_at_ms,
                    m.result_at_ms,
                    m.ended_at_ms,
                    m.tool_calls,
                    m.parallel_messages,
                    tool_names,
                    mcp_servers,
                    m.primer_ms,
                    m.primer_outcome,
                    m.primer_chars,
                    m.outcome,
                ],
            )
        })?;
        Ok(())
    }

    /// Rows for turns received at or after `since_ms`, oldest first, each
    /// with its surface turn time when the turn was claimed and finished.
    /// `platform` keeps only claimed turns on that platform.
    pub fn chat_turn_metrics(
        &self,
        since_ms: i64,
        platform: Option<&str>,
    ) -> StoreResult<Vec<ChatTurnMetricRow>> {
        let cols = COLUMNS
            .split(", ")
            .map(|c| format!("m.{}", c.trim()))
            .collect::<Vec<_>>()
            .join(", ");
        self.with_conn(|c| {
            let mut stmt = c.prepare(&format!(
                "SELECT {cols}, s.finished_at_ms - s.created_at_ms
                 FROM chat_turn_metrics m
                 LEFT JOIN surface_native_turns s
                   ON s.platform = m.platform AND s.account_id = m.account_id
                  AND s.conversation_id = m.conversation_id AND s.thread_id = m.thread_id
                  AND s.turn_id = m.turn_id AND s.finished_at_ms IS NOT NULL
                 WHERE m.received_at_ms >= ?1 AND (?2 IS NULL OR m.platform = ?2)
                 ORDER BY m.received_at_ms, m.turn_uid, m.call_seq"
            ))?;
            let rows = stmt
                .query_map(params![since_ms, platform], read)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
    }

    /// Delete rows received before `before_ms`. Returns how many went.
    pub fn prune_chat_turn_metrics(&self, before_ms: i64) -> StoreResult<usize> {
        self.with_conn(|c| {
            c.execute(
                "DELETE FROM chat_turn_metrics WHERE received_at_ms < ?1",
                params![before_ms],
            )
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> (Store, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        (Store::open(dir.path().join("data.db")).unwrap(), dir)
    }

    fn keys() -> ChatTurnKeys {
        ChatTurnKeys {
            platform: "discord".into(),
            account_id: "guild".into(),
            conversation_id: "channel".into(),
            thread_id: String::new(),
            turn_id: "turn-1".into(),
        }
    }

    fn metric(uid: &str, seq: u32, received: i64) -> ChatTurnMetric {
        ChatTurnMetric {
            turn_uid: uid.into(),
            call_seq: seq,
            keys: Some(keys()),
            provider: "claude".into(),
            model: Some("claude-opus-5-5".into()),
            received_at_ms: received,
            call_started_at_ms: received + 10,
            spawn_at_ms: Some(received + 20),
            init_at_ms: Some(received + 900),
            result_at_ms: Some(received + 5_000),
            ended_at_ms: received + 5_010,
            tool_calls: 3,
            parallel_messages: 1,
            tool_names: vec![vec!["Read".into(), "Grep".into()], vec!["Bash".into()]],
            mcp_servers: vec!["memory:connected".into()],
            primer_outcome: Some("none".into()),
            outcome: "ok".into(),
            ..Default::default()
        }
    }

    #[test]
    fn a_recorded_call_reads_back_with_its_surface_turn_time() {
        let (store, _dir) = store();
        store
            .with_conn(|c| {
                c.execute(
                    "INSERT INTO surface_native_turns (platform, account_id, conversation_id, thread_id, turn_id, status, created_at_ms, finished_at_ms)
                     VALUES ('discord','guild','channel','','turn-1','complete',1000,24000)",
                    [],
                )
            })
            .unwrap();
        let m = metric("uid-1", 0, 1_000);
        store.record_chat_turn_metric(&m).unwrap();
        let rows = store.chat_turn_metrics(0, None).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].metric, m);
        assert_eq!(rows[0].surface_turn_ms, Some(23_000));
    }

    #[test]
    fn an_unclaimed_turn_keeps_null_keys_and_no_surface_time() {
        let (store, _dir) = store();
        let mut m = metric("uid-2", 0, 1_000);
        m.keys = None;
        store.record_chat_turn_metric(&m).unwrap();
        let rows = store.chat_turn_metrics(0, None).unwrap();
        assert_eq!(rows[0].metric.keys, None);
        assert_eq!(rows[0].surface_turn_ms, None);
        // A platform filter keeps claimed turns only.
        assert!(store
            .chat_turn_metrics(0, Some("discord"))
            .unwrap()
            .is_empty());
    }

    #[test]
    fn the_first_write_for_a_call_wins() {
        let (store, _dir) = store();
        store
            .record_chat_turn_metric(&metric("uid-3", 0, 1_000))
            .unwrap();
        let mut again = metric("uid-3", 0, 1_000);
        again.outcome = "error".into();
        store.record_chat_turn_metric(&again).unwrap();
        let rows = store.chat_turn_metrics(0, None).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].metric.outcome, "ok");
    }

    #[test]
    fn since_and_platform_filter_rows_and_order_is_by_receipt_then_call() {
        let (store, _dir) = store();
        store
            .record_chat_turn_metric(&metric("late", 1, 3_000))
            .unwrap();
        store
            .record_chat_turn_metric(&metric("late", 0, 3_000))
            .unwrap();
        store
            .record_chat_turn_metric(&metric("early", 0, 1_000))
            .unwrap();
        let mut web = metric("web", 0, 2_000);
        web.keys = Some(ChatTurnKeys {
            platform: "web".into(),
            ..keys()
        });
        store.record_chat_turn_metric(&web).unwrap();
        let all: Vec<_> = store
            .chat_turn_metrics(0, None)
            .unwrap()
            .into_iter()
            .map(|r| (r.metric.turn_uid, r.metric.call_seq))
            .collect();
        assert_eq!(
            all,
            vec![
                ("early".into(), 0),
                ("web".into(), 0),
                ("late".into(), 0),
                ("late".into(), 1)
            ]
        );
        assert_eq!(store.chat_turn_metrics(2_500, None).unwrap().len(), 2);
        assert_eq!(store.chat_turn_metrics(0, Some("web")).unwrap().len(), 1);
    }

    #[test]
    fn prune_deletes_only_rows_older_than_the_cutoff() {
        let (store, _dir) = store();
        store
            .record_chat_turn_metric(&metric("old", 0, 1_000))
            .unwrap();
        store
            .record_chat_turn_metric(&metric("new", 0, 9_000))
            .unwrap();
        assert_eq!(store.prune_chat_turn_metrics(5_000).unwrap(), 1);
        let left = store.chat_turn_metrics(0, None).unwrap();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].metric.turn_uid, "new");
    }
}
