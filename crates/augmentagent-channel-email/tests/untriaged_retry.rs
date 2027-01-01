//! #3655 — stored mail that was never triaged is offered to triage again.
//! Drives the poll loop's own handler: `handle` per item, then
//! `batch_finished`. Temporary stores, scripted model, synthetic mail.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use augmentagent_approval_discord::{ApprovalBroker, ApprovalError};
use augmentagent_channel_core::trigger::WorkItemHandler;
use augmentagent_channel_core::{Reasoner, ReasonerOpts};
use augmentagent_channel_email::gmail::{GmailApi, GmailError};
use augmentagent_channel_email::inbound::email_to_work_item;
use augmentagent_channel_email::{GmailChannel, GmailChannelConfig, GmailWorkHandler};
use augmentagent_store::{rusqlite, Email, Store};

const HOUR: i64 = 3_600_000;
const DAY: i64 = 24 * HOUR;
const ENTITY: &str = "acc1";
const SKIP: &str = r#"{"decision":"skip","reason":"routine"}"#;
const REPLY: &str = r#"{"decision":"reply","reason":"asked a question"}"#;
/// What a failing model returns: not a triage decision.
const OUTAGE: &str = "upstream overloaded";

struct Mailbox;
#[async_trait]
impl GmailApi for Mailbox {
    async fn fetch_unread(&self, _: &str, _: u32) -> Result<Vec<Email>, GmailError> {
        Ok(Vec::new())
    }
    async fn fetch_with_query(&self, _: &str, _: &str, _: u32) -> Result<Vec<Email>, GmailError> {
        Ok(Vec::new())
    }
    async fn create_draft(
        &self,
        _: &str,
        _: &str,
        _: &str,
        _: &str,
        _: Option<&str>,
    ) -> Result<String, GmailError> {
        Ok("draft-1".into())
    }
    async fn send_draft(&self, _: &str, _: &str) -> Result<Option<String>, GmailError> {
        panic!("nothing is sent without the owner")
    }
    async fn delete_draft(&self, _: &str, _: &str) -> Result<(), GmailError> {
        Ok(())
    }
}

/// Answers triage from a script (then `skip`); `latched` = provider known down.
#[derive(Default)]
struct Model {
    script: Mutex<VecDeque<&'static str>>,
    triaged: Mutex<Vec<String>>,
    latched: std::sync::atomic::AtomicBool,
    latch_on_call: bool,
}

impl Model {
    fn new(script: &[&'static str]) -> Arc<Self> {
        Arc::new(Self {
            script: Mutex::new(script.iter().copied().collect()),
            ..Default::default()
        })
    }
    fn calls(&self) -> usize {
        self.triaged.lock().unwrap().len()
    }
}

#[async_trait]
impl Reasoner for Model {
    async fn call(&self, opts: &ReasonerOpts, message: &str) -> anyhow::Result<String> {
        if opts
            .system_prompt
            .starts_with("You select evidence for a messaging draft")
        {
            return Ok(r#"{"action":"ready","facts":[],"gaps":[]}"#.into());
        }
        self.triaged.lock().unwrap().push(message.to_owned());
        if self.latch_on_call {
            self.latched
                .store(true, std::sync::atomic::Ordering::SeqCst);
        }
        Ok(self
            .script
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(SKIP)
            .into())
    }
    fn chain_latched_until(&self) -> Option<chrono::DateTime<chrono::Utc>> {
        self.latched
            .load(std::sync::atomic::Ordering::SeqCst)
            .then(|| chrono::Utc::now() + chrono::Duration::minutes(10))
    }
}

/// Records cards and notices, and whether the message was marked as triaged
/// late when its card was posted (what keeps the autonomy gate from sending).
struct Cards {
    store: Arc<Store>,
    cards: Mutex<Vec<(String, bool)>>,
    notices: Mutex<Vec<(String, String)>>,
}

#[async_trait]
impl ApprovalBroker for Cards {
    async fn post_approval(&self, _: &str, email: &Email, _: &str) -> Result<(), ApprovalError> {
        let late = self.store.was_triaged_late(&email.message_id).unwrap();
        self.cards
            .lock()
            .unwrap()
            .push((email.message_id.clone(), late));
        Ok(())
    }
    async fn post_flag_notice(&self, email: &Email, reason: &str) -> Result<(), ApprovalError> {
        self.notices
            .lock()
            .unwrap()
            .push((email.message_id.clone(), reason.into()));
        Ok(())
    }
}

struct Rig {
    store: Arc<Store>,
    model: Arc<Model>,
    cards: Arc<Cards>,
    handler: GmailWorkHandler<Mailbox, Model>,
}

fn rig(path: &Path, model: Arc<Model>) -> Rig {
    std::env::set_var("AUGMENTAGENT_GH_DISABLE", "1");
    let store = Arc::new(Store::open(path).unwrap());
    store
        .with_conn(|c| {
            c.execute(
                "INSERT OR IGNORE INTO gmail_accounts(id, connectionId, email, entityId, active, createdAt)
                 VALUES ('a1', 'c1', 'owner@example.com', ?1, 1, 0)",
                [ENTITY],
            )
        })
        .unwrap();
    let cards = Arc::new(Cards {
        store: store.clone(),
        cards: Default::default(),
        notices: Default::default(),
    });
    let channel = GmailChannel::new(
        store.clone(),
        Arc::new(Mailbox),
        model.clone(),
        cards.clone(),
        GmailChannelConfig {
            skill_dir: PathBuf::from("/nonexistent-skill"),
            dry_run: false,
            ..Default::default()
        },
    );
    Rig {
        store,
        model,
        cards,
        handler: GmailWorkHandler::new(Arc::new(channel)),
    }
}

impl Rig {
    /// The feature has been running for `ago` milliseconds.
    fn started(&self, ago: i64) -> &Self {
        self.store.triage_retry_started_ms(now() - ago).unwrap();
        self
    }
    /// A stored row first seen `age` milliseconds ago.
    fn stored(&self, id: &str, age: i64) -> Email {
        let email = mail(id);
        self.store.upsert_email(&email).unwrap();
        self.sql(
            "UPDATE emails SET firstSeenAt = ?2 WHERE messageId = ?1",
            rusqlite::params![id, now() - age],
        );
        email
    }
    fn sql(&self, sql: &str, params: impl rusqlite::Params) {
        self.store.with_conn(|c| c.execute(sql, params)).unwrap();
    }
    fn done(&self, id: &str) -> bool {
        self.store.is_email_complete(id).unwrap()
    }
    fn notices(&self) -> Vec<(String, String)> {
        self.cards.notices.lock().unwrap().clone()
    }
}

fn now() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn mail(id: &str) -> Email {
    Email {
        attachments: Vec::new(),
        to: "owner@example.com".into(),
        cc: String::new(),
        message_id: id.into(),
        thread_id: Some(format!("t-{id}")),
        from: "Robin Vale <robin@example.com>".into(),
        subject: format!("Question {id}"),
        body: "Hi, are you free on Thursday?".into(),
        date: (now() - 2 * HOUR).to_string(),
        account_entity_id: Some(ENTITY.into()),
        platform: "gmail".into(),
        kind: "dm".into(),
    }
}

fn db() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("agent.db");
    (dir, path)
}

#[tokio::test]
async fn untriaged_row_is_retried_after_the_poll_window() {
    let (_d, path) = db();
    let r = rig(&path, Model::new(&[]));
    r.started(3 * DAY);
    r.stored("old", 2 * DAY);
    r.stored("recent", HOUR / 2);
    r.handler.batch_finished().await;
    assert!(r.done("old"));
    assert!(!r.done("recent"), "the ordinary poll still has this one");
    assert_eq!(r.model.calls(), 1);
}

#[tokio::test]
async fn retried_mail_keeps_cc_and_attachments() {
    let (_d, path) = db();
    let r = rig(&path, Model::new(&[REPLY]));
    r.started(3 * DAY);
    let mut email = mail("cc");
    email.to = "gary@example.com".into();
    email.cc = "owner@example.com".into();
    email.body = "Hi Gary, can you send the menu?".into();
    email.attachments = vec!["menu.pdf".into()];
    r.store.upsert_email(&email).unwrap();
    r.sql(
        "UPDATE emails SET firstSeenAt = ?1",
        [now() - 2 * HOUR],
    );
    r.handler.batch_finished().await;
    assert!(r.cards.cards.lock().unwrap().is_empty(), "no draft");
    let notices = r.notices();
    assert_eq!(notices.len(), 1);
    assert!(notices[0].1.starts_with("cc_only"), "{notices:?}");
    assert!(r.model.triaged.lock().unwrap()[0].contains("menu.pdf"));
}

#[tokio::test]
async fn unreadable_recipients_count_as_a_failed_attempt() {
    let (_d, path) = db();
    let r = rig(&path, Model::new(&[]));
    r.started(3 * DAY);
    r.stored("legacy", 2 * HOUR);
    // A row whose recipients were never stored, in a thread Gmail can't give back.
    r.sql("UPDATE emails SET retryGuardContext = NULL", []);
    for _ in 0..5 {
        r.handler.batch_finished().await;
    }
    assert_eq!(r.model.calls(), 0, "never triaged on a guess");
    assert_eq!(r.notices().len(), 1);
}

#[tokio::test]
async fn retried_mail_is_never_sent_automatically() {
    let (_d, path) = db();
    let r = rig(&path, Model::new(&[REPLY, "Thursday works."]));
    r.started(3 * DAY);
    r.stored("late", 2 * HOUR);
    r.handler.batch_finished().await;
    // One card, and the mark the autonomy gate holds on was there first.
    assert_eq!(*r.cards.cards.lock().unwrap(), [("late".to_string(), true)]);
}

#[tokio::test]
async fn row_is_flagged_once_after_five_failures() {
    let (_d, path) = db();
    {
        let r = rig(&path, Model::new(&[OUTAGE; 3]));
        r.started(3 * DAY);
        r.stored("stuck", 2 * HOUR);
        for _ in 0..3 {
            r.handler.batch_finished().await;
        }
        assert!(!r.done("stuck"));
        assert!(r.notices().is_empty());
    }
    let r = rig(&path, Model::new(&[OUTAGE; 9]));
    r.handler.batch_finished().await;
    assert!(!r.done("stuck"), "four failures");
    for _ in 0..3 {
        r.handler.batch_finished().await;
    }
    assert!(r.done("stuck"));
    assert_eq!(r.model.calls(), 2, "attempts four and five");
    let notices = r.notices();
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0].0, "stuck");
    assert!(notices[0].1.contains("5 attempts"), "{notices:?}");
}

#[tokio::test]
async fn known_provider_outage_skips_the_pass_without_counting() {
    let (_d, path) = db();
    let model = Arc::new(Model {
        script: Mutex::new([OUTAGE; 9].into()),
        latch_on_call: true,
        ..Default::default()
    });
    let r = rig(&path, model.clone());
    r.started(3 * DAY);
    r.stored("a", 3 * HOUR);
    r.stored("b", 2 * HOUR);
    for _ in 0..6 {
        r.handler.batch_finished().await;
    }
    // The first call found the outage: that attempt is taken back and the
    // pass stops; later passes do not call the model.
    assert_eq!(r.model.calls(), 1);
    assert_eq!(r.store.begin_triage_retry("a").unwrap(), 1);
    assert!(r.notices().is_empty());
}

#[tokio::test]
async fn row_with_an_action_is_not_retried() {
    let (_d, path) = db();
    let r = rig(&path, Model::new(&[]));
    r.started(3 * DAY);
    let email = r.stored("carded", 2 * HOUR);
    r.store
        .log_action(
            &email.message_id,
            None,
            &email.from,
            &email.subject,
            None,
            None,
            augmentagent_store::ActionStatus::Error,
        )
        .unwrap();
    // A draft Jarvis composed, an inactive mailbox and another platform.
    r.stored("compose:1", 2 * HOUR);
    r.stored("gone", 2 * HOUR);
    r.sql("UPDATE emails SET accountEntityId = 'left' WHERE messageId = 'gone'", []);
    r.stored("slack-1", 2 * HOUR);
    r.sql("UPDATE emails SET platform = 'slack' WHERE messageId = 'slack-1'", []);
    r.handler.batch_finished().await;
    assert_eq!(r.model.calls(), 0);
}

#[tokio::test]
async fn rows_from_before_the_feature_are_left_alone() {
    let (_d, path) = db();
    let r = rig(&path, Model::new(&[]));
    r.stored("before", 2 * HOUR);
    r.stored("ancient", 30 * DAY);
    // The first pass records the start; a later one does not move it.
    r.handler.batch_finished().await;
    r.handler.batch_finished().await;
    assert_eq!(r.model.calls(), 0);
    assert!(!r.done("before") && !r.done("ancient"));
    assert!(r.notices().is_empty());
}

#[tokio::test]
async fn mail_waiting_in_a_long_batch_is_triaged_once() {
    let (_d, path) = db();
    let r = rig(&path, Model::new(&[OUTAGE, SKIP, OUTAGE]));
    r.started(3 * DAY);
    // Both were stored when the batch was fetched, two hours ago.
    let first = r.stored("first", 2 * HOUR);
    let second = r.stored("second", 2 * HOUR);
    r.handler.handle(email_to_work_item(&first)).await.unwrap();
    r.handler.handle(email_to_work_item(&second)).await.unwrap();
    r.handler.batch_finished().await;
    assert_eq!(r.model.calls(), 2, "each message had its one turn this tick");
    assert!(!r.done("first") && r.done("second"));
    // The next tick may try the failed one again.
    r.handler.batch_finished().await;
    assert_eq!(r.model.calls(), 3);
}

#[tokio::test]
async fn at_most_twenty_per_tick_oldest_first() {
    let (_d, path) = db();
    let r = rig(&path, Model::new(&[]));
    r.started(6 * DAY);
    for i in 0..23 {
        r.stored(&format!("m{i:02}"), 2 * HOUR + i * HOUR);
    }
    r.handler.batch_finished().await;
    assert_eq!(r.model.calls(), 20);
    assert!(r.done("m22") && !r.done("m02"));
    r.handler.batch_finished().await;
    assert_eq!(r.model.calls(), 23);
}

#[tokio::test]
async fn expired_rows_are_flagged_not_dropped() {
    let (_d, path) = db();
    let r = rig(&path, Model::new(&[]));
    r.started(30 * DAY);
    for id in ["x1", "x2", "x3"] {
        r.stored(id, 8 * DAY);
    }
    r.handler.batch_finished().await;
    r.handler.batch_finished().await;
    assert_eq!(r.model.calls(), 0, "too old to answer");
    let results: Vec<Option<String>> = ["x1", "x2", "x3"]
        .iter()
        .map(|id| r.store.email_triage_result(id).unwrap())
        .collect();
    assert_eq!(results, vec![Some("flag".to_string()); 3]);
    let notices = r.notices();
    assert_eq!(notices.len(), 1, "one summary");
    assert!(notices[0].1.contains("3 emails"), "{notices:?}");
}
