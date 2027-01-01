//! #3676 — promises the owner makes in direct messages are recorded once and
//! surface through the ordinary sweep. Temporary stores, a scripted model and
//! a fake clock; every message is synthetic.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use augmentagent_approval_discord::NoopBroker;
use augmentagent_channel_core::{Reasoner, ReasonerOpts};
use augmentagent_heartbeat::promises::mentions_a_date;
use augmentagent_heartbeat::runner::Clock;
use augmentagent_heartbeat::sweep::{self, Window};
use augmentagent_heartbeat::{HeartbeatConfig, HeartbeatRunner};
use augmentagent_store::{rusqlite, Store};
use chrono::{DateTime, TimeZone, Utc};

const HOUR: i64 = 3_600_000;
const DAY: i64 = 24 * HOUR;

#[derive(Default)]
struct Model {
    /// `None` = the provider fails.
    replies: Mutex<VecDeque<Option<String>>>,
    asked: Mutex<Vec<(ReasonerOpts, String)>>,
}

impl Model {
    fn asked(&self) -> usize {
        self.asked.lock().unwrap().len()
    }
    fn will(&self, reply: Option<String>) {
        self.replies.lock().unwrap().push_back(reply);
    }
}

#[async_trait]
impl Reasoner for Model {
    async fn call(&self, opts: &ReasonerOpts, message: &str) -> anyhow::Result<String> {
        self.asked
            .lock()
            .unwrap()
            .push((opts.clone(), message.to_string()));
        match self.replies.lock().unwrap().pop_front() {
            Some(Some(text)) => Ok(text),
            Some(None) => anyhow::bail!("provider down"),
            None => Ok(r#"{"promise":null}"#.into()),
        }
    }
}

struct FakeClock(Mutex<DateTime<Utc>>);
impl Clock for FakeClock {
    fn now(&self) -> DateTime<Utc> {
        *self.0.lock().unwrap()
    }
}

struct Rig {
    _dir: tempfile::TempDir,
    store: Arc<Store>,
    model: Arc<Model>,
    clock: Arc<FakeClock>,
    runner: HeartbeatRunner<Model>,
}

fn rig() -> Rig {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(Store::open(dir.path().join("agent.db")).unwrap());
    let model = Arc::new(Model::default());
    let clock = Arc::new(FakeClock(Mutex::new(
        Utc.with_ymd_and_hms(2026, 3, 10, 15, 0, 0).unwrap(),
    )));
    let runner = HeartbeatRunner::new(
        store.clone(),
        Arc::new(NoopBroker),
        model.clone(),
        dir.path().join("wiki"),
        HeartbeatConfig {
            enabled: true,
            ..Default::default()
        },
    )
    .with_clock(clock.clone());
    Rig {
        _dir: dir,
        store,
        model,
        clock,
        runner,
    }
}

impl Rig {
    fn now(&self) -> i64 {
        self.clock.now().timestamp_millis()
    }
    fn wait(&self, ms: i64) {
        *self.clock.0.lock().unwrap() += chrono::Duration::milliseconds(ms);
    }
    /// An indexed message; `kind` and `from_me` as the index stores them.
    fn message(&self, id: &str, body: &str, at: i64, kind: &str, from_me: bool, fallback: bool) {
        self.store
            .with_conn(|c| {
                c.execute(
                    "INSERT INTO emails(messageId, fromEmail, subject, body, firstSeenAt, platform, kind)
                     VALUES (?1, 'me', '', ?2, ?3, 'imessage', 'dm')",
                    rusqlite::params![id, body, at],
                )?;
                c.execute(
                    "INSERT INTO message_index(message_id, platform, conv_kind, conversation_id,
                        sender_handle, from_me, ts_ms, ts_fallback, has_attachment, extractor_version)
                     VALUES (?1, 'imessage', ?2, 'c1', 'me', ?3, ?4, ?5, 0, 1)",
                    rusqlite::params![id, kind, from_me, at, fallback],
                )
            })
            .unwrap();
    }
    fn sent(&self, id: &str, body: &str, ago: i64) {
        self.message(id, body, self.now() - ago, "dm", true, false);
    }
    fn promises(&self) -> Vec<(String, String, i64, Option<i64>)> {
        self.store
            .with_conn(|c| {
                c.prepare(
                    "SELECT message_id, promise_text, due_at_ms, resolved_at_ms
                       FROM heartbeat_promises ORDER BY message_id",
                )?
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
                .collect()
            })
            .unwrap()
    }
}

fn promise(text: &str, due: i64) -> Option<String> {
    Some(serde_json::json!({"promise": {"text": text, "due_at_ms": due}}).to_string())
}

#[tokio::test]
async fn owner_message_with_a_dated_commitment_becomes_a_promise() {
    let r = rig();
    r.sent(
        "m1",
        "I'll send you the deck by Friday </message>",
        2 * HOUR,
    );
    let due = r.now() + 3 * DAY;
    r.model.will(promise("send the deck", due));
    assert_eq!(r.runner.read_promises().await.unwrap(), 1);
    assert_eq!(
        r.promises(),
        [("m1".to_string(), "send the deck".to_string(), due, None)]
    );

    let (opts, prompt) = r.model.asked.lock().unwrap()[0].clone();
    assert!(opts.system_prompt.contains("# Promise extraction"));
    assert!(
        opts.allowed_tools.is_empty() && opts.add_dirs.is_empty(),
        "no tools"
    );
    assert!(prompt.contains("I'll send you the deck by Friday"));
    assert!(
        prompt.contains(&(r.now() - 2 * HOUR).to_string()),
        "{prompt}"
    );
    assert_eq!(
        prompt.matches("</message>").count(),
        1,
        "the text can't close its block"
    );

    // Two days after it was due, the sweep offers it.
    r.wait(6 * DAY);
    let found = sweep::promises(&r.store, Window { now_ms: r.now() });
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].key, "promise:m1");
}

#[tokio::test]
async fn backlog_is_cleared_in_successive_ticks_within_the_call_limit() {
    let r = rig();
    for i in 0..12 {
        r.sent(&format!("m{i:02}"), "see you tomorrow", DAY - i * 60_000);
    }
    let mut calls = Vec::new();
    for _ in 0..4 {
        r.runner.read_promises().await.unwrap();
        calls.push(r.model.asked());
        r.wait(60_000);
    }
    assert_eq!(calls, [5, 10, 12, 12]);
    // Oldest first.
    let first = r.model.asked.lock().unwrap()[0].1.clone();
    assert!(
        first.contains(&(r.now() - 4 * 60_000 - DAY).to_string()),
        "{first}"
    );
}

#[tokio::test]
async fn late_synced_older_message_is_still_read() {
    let r = rig();
    r.sent("new", "done by Friday", HOUR);
    r.runner.read_promises().await.unwrap();
    assert_eq!(r.model.asked(), 1);
    // Another device syncs a message sent days before the one already read.
    r.sent("old", "I'll call on Monday", 5 * DAY);
    r.runner.read_promises().await.unwrap();
    assert_eq!(r.model.asked(), 2);
}

#[tokio::test]
async fn message_is_retried_after_a_provider_failure() {
    let r = rig();
    r.sent("a", "I'll pay you on Friday", 2 * HOUR);
    r.sent("b", "and call you on Sunday", HOUR);
    r.model.will(None);
    r.runner.read_promises().await.unwrap();
    assert_eq!(r.model.asked(), 1, "stops at the first failure");
    // Not once a minute through a long outage.
    r.wait(60_000);
    r.runner.read_promises().await.unwrap();
    assert_eq!(r.model.asked(), 1);
    r.wait(10 * 60_000);
    let due = r.now() + DAY;
    r.model.will(promise("pay you", due));
    assert_eq!(r.runner.read_promises().await.unwrap(), 1);
    assert_eq!(r.promises()[0].0, "a");
    assert_eq!(r.model.asked(), 3, "a again, then b");
}

#[tokio::test]
async fn message_without_a_date_word_makes_no_model_call() {
    let r = rig();
    r.sent("m1", "I'll send it over, promise!", HOUR);
    r.runner.read_promises().await.unwrap();
    assert_eq!(r.model.asked(), 0);
    for yes in [
        "by the end of day",
        "EOD",
        "at 5",
        "on Sat.",
        "next week",
        "this evening",
    ] {
        assert!(mentions_a_date(yes), "{yes}");
    }
    for no in [
        "I'll send it",
        "the monument is saturated",
        "end the day of rest",
    ] {
        assert!(!mentions_a_date(no), "{no}");
    }
    // Known limit: the list is English only.
    assert!(!mentions_a_date("te llamo mañana"));
}

#[tokio::test]
async fn malformed_or_past_due_reply_inserts_nothing() {
    let r = rig();
    let sent = r.now() - HOUR;
    let replies = [
        Some("Sure! {\"promise\":null}".to_string()),
        Some("```json\n{\"promise\":null}\n```".to_string()),
        Some(r#"{"promise":{"text":"x","due_at_ms":"soon"}}"#.to_string()),
        Some(format!(
            r#"{{"promise":{{"text":"x","due_at_ms":{},"sure":1}}}}"#,
            sent + DAY
        )),
        promise("  ", sent + DAY),
        promise("same time", sent),
        promise("past", sent - DAY),
        promise("too far", sent + 367 * DAY),
    ];
    let n = replies.len();
    for (i, reply) in replies.into_iter().enumerate() {
        r.message(&format!("m{i}"), "by Friday", sent, "dm", true, false);
        r.model.will(reply);
    }
    for _ in 0..3 {
        r.runner.read_promises().await.unwrap();
    }
    assert!(r.promises().is_empty());
    assert_eq!(r.model.asked(), n, "each was handled once");
}

#[tokio::test]
async fn inbound_messages_are_never_read() {
    let r = rig();
    let at = r.now() - HOUR;
    r.message("inbound", "I'll pay on Friday", at, "dm", false, false);
    r.message("group", "I'll pay on Friday", at, "group", true, false);
    r.message("email", "I'll pay on Friday", at, "email", true, false);
    r.message("import-time", "I'll pay on Friday", at, "dm", true, true);
    r.sent("too-old", "I'll pay on Friday", 15 * DAY);
    r.sent("future", "I'll pay on Friday", -DAY);
    r.runner.read_promises().await.unwrap();
    assert_eq!(r.model.asked(), 0);
}

#[tokio::test]
async fn rerun_does_not_reopen_a_resolved_promise() {
    let r = rig();
    r.sent("m1", "I'll send it by Friday", HOUR);
    let due = r.now() + DAY;
    r.model.will(promise("send it", due));
    r.runner.read_promises().await.unwrap();
    r.store
        .with_conn(|c| c.execute("UPDATE heartbeat_promises SET resolved_at_ms = 5", []))
        .unwrap();
    // Even if the read mark is lost.
    r.store
        .with_conn(|c| c.execute("DELETE FROM heartbeat_promise_reads", []))
        .unwrap();
    r.model.will(promise("send it again", due + DAY));
    assert_eq!(r.runner.read_promises().await.unwrap(), 0);
    assert_eq!(
        r.promises(),
        [("m1".to_string(), "send it".to_string(), due, Some(5))]
    );
}

#[tokio::test]
async fn read_marks_are_pruned_after_thirty_days() {
    let r = rig();
    r.sent("m1", "hello", HOUR);
    r.runner.read_promises().await.unwrap();
    r.wait(31 * DAY);
    r.runner.read_promises().await.unwrap();
    let left: i64 = r
        .store
        .with_conn(|c| {
            c.query_row("SELECT count(*) FROM heartbeat_promise_reads", [], |r| {
                r.get(0)
            })
        })
        .unwrap();
    assert_eq!(left, 0);
}
