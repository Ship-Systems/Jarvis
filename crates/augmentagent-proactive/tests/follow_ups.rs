//! #3674 — a due follow-up reminds the owner unless the person replied.
//! Temporary stores, a scripted mailbox and explicit clocks; synthetic people.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use augmentagent_approval_discord::{ApprovalBroker, ApprovalError, NoopBroker};
use augmentagent_proactive::follow_ups::{
    AccountCheck, FollowUpReport, FollowUpRunner, FoundMail, ReplySearch,
};
use augmentagent_store::follow_ups::{FollowUp, FollowUpStatus, NewFollowUp};
use augmentagent_store::{rusqlite, Email, Store};

const HOUR: i64 = 3_600_000;
const DAY: i64 = 24 * HOUR;
const T0: i64 = 1_800_000_000_000;
const PHONE: &str = "phone:+15550100001";
const EMAIL: &str = "email:robin@example.com";

#[derive(Default)]
struct Surface {
    down: AtomicBool,
    posts: Mutex<Vec<(String, String)>>,
}

impl Surface {
    fn posts(&self) -> Vec<(String, String)> {
        self.posts.lock().unwrap().clone()
    }
}

#[async_trait]
impl ApprovalBroker for Surface {
    async fn post_approval(&self, _: &str, _: &Email, _: &str) -> Result<(), ApprovalError> {
        Ok(())
    }
    async fn post_flag_notice(&self, _: &Email, _: &str) -> Result<(), ApprovalError> {
        panic!("a follow-up is retried, so it must use post_notice_once")
    }
    async fn post_notice_once(
        &self,
        key: &str,
        _: &Email,
        reason: &str,
    ) -> Result<(), ApprovalError> {
        if self.down.load(Ordering::SeqCst) {
            return Err(ApprovalError::Discord("offline".into()));
        }
        self.posts.lock().unwrap().push((key.into(), reason.into()));
        Ok(())
    }
}

/// Mailboxes by address; `Err` is an account that can't be searched.
#[derive(Default)]
struct Mailboxes {
    accounts: Mutex<Vec<(String, Result<Vec<FoundMail>, String>)>>,
    asked: Mutex<Vec<(Vec<String>, i64)>>,
}

impl Mailboxes {
    fn set(&self, accounts: Vec<(&str, Result<Vec<FoundMail>, &str>)>) {
        *self.accounts.lock().unwrap() = accounts
            .into_iter()
            .map(|(a, r)| (a.to_string(), r.map_err(str::to_string)))
            .collect();
    }
}

#[async_trait]
impl ReplySearch for Mailboxes {
    async fn mail_from(&self, addresses: &[String], since_ms: i64) -> Vec<AccountCheck> {
        self.asked
            .lock()
            .unwrap()
            .push((addresses.to_vec(), since_ms));
        self.accounts
            .lock()
            .unwrap()
            .iter()
            .map(|(account, found)| AccountCheck {
                account: account.clone(),
                found: found.clone(),
            })
            .collect()
    }
}

struct Rig {
    dir: tempfile::TempDir,
    store: Arc<Store>,
    surface: Arc<Surface>,
    mail: Arc<Mailboxes>,
}

fn rig() -> Rig {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(Store::open(dir.path().join("agent.db")).unwrap());
    let r = Rig {
        dir,
        store,
        surface: Arc::default(),
        mail: Arc::default(),
    };
    r.person(PHONE, "robin");
    r.person(EMAIL, "robin");
    r.mail.set(vec![("owner@example.com", Ok(vec![]))]);
    r
}

impl Rig {
    fn person(&self, handle: &str, key: &str) {
        self.sql(
            "INSERT OR REPLACE INTO message_people(handle, person_key) VALUES (?1, ?2)",
            [handle, key],
        );
    }
    fn sql(&self, sql: &str, params: impl rusqlite::Params) {
        self.store.with_conn(|c| c.execute(sql, params)).unwrap();
    }
    /// A follow-up made at T0, due three days later.
    fn follow(&self, note: &str) -> FollowUp {
        self.store
            .create_follow_up(
                NewFollowUp {
                    person_key: "robin",
                    person_name: "Robin Vale",
                    note,
                    due_at_ms: T0 + 3 * DAY,
                },
                T0,
            )
            .unwrap()
    }
    fn inbound(&self, id: &str, handle: &str, kind: &str, subject: &str, at_ms: i64) {
        self.sql(
            "INSERT INTO emails(messageId, fromEmail, subject, body, firstSeenAt, platform, kind)
             VALUES (?1, ?2, ?3, 'text', ?4, 'x', 'dm')",
            rusqlite::params![id, handle, subject, at_ms],
        );
        self.sql(
            "INSERT INTO message_index(message_id, platform, conv_kind, conversation_id,
                sender_handle, from_me, ts_ms, has_attachment, extractor_version)
             VALUES (?1, 'x', ?2, 'c1', ?3, 0, ?4, 0, 1)",
            rusqlite::params![id, kind, handle, at_ms],
        );
    }
    async fn check(&self, at_ms: i64) -> FollowUpReport {
        self.runner(self.surface.clone(), false)
            .check(at_ms)
            .await
            .unwrap()
    }
    fn runner(&self, broker: Arc<dyn ApprovalBroker>, dry_run: bool) -> FollowUpRunner {
        FollowUpRunner::new(self.store.clone(), broker, self.mail.clone(), dry_run)
    }
    fn status(&self, f: &FollowUp) -> FollowUpStatus {
        self.store.follow_up(&f.id).unwrap().unwrap().status
    }
}

const DUE: i64 = T0 + 3 * DAY;

fn mail(subject: &str, at_ms: i64) -> FoundMail {
    FoundMail {
        subject: subject.into(),
        at_ms,
    }
}

#[tokio::test]
async fn no_reply_posts_one_notice() {
    let r = rig();
    let f = r.follow("the venue deposit");
    assert_eq!(r.check(DUE - 1).await, FollowUpReport::default(), "not due yet");
    r.check(DUE).await;
    r.check(DUE + HOUR).await;
    let posts = r.surface.posts();
    assert_eq!(posts.len(), 1);
    assert_eq!(posts[0].0, format!("follow_up:{}", f.id));
    assert_eq!(
        posts[0].1,
        "No reply from Robin Vale. Ask Jarvis to draft a message.\nthe venue deposit"
    );
    let closed = r.store.follow_up(&f.id).unwrap().unwrap();
    assert_eq!((closed.status, closed.closed_at_ms), (FollowUpStatus::Reminded, Some(DUE)));
    // It asked for mail since the follow-up was made, by bare address.
    let asked = r.mail.asked.lock().unwrap()[0].clone();
    assert_eq!(asked, (vec!["robin@example.com".to_string()], T0));
}

#[tokio::test]
async fn reply_on_another_channel_closes_it_silently() {
    let r = rig();
    let f = r.follow("");
    r.inbound("m1", PHONE, "dm", "", T0 + DAY);
    r.check(DUE).await;
    assert_eq!(r.status(&f), FollowUpStatus::Replied);
    assert!(r.surface.posts().is_empty());
    assert!(r.mail.asked.lock().unwrap().is_empty(), "no search needed");
}

#[tokio::test]
async fn a_meeting_or_group_message_is_not_a_reply() {
    let r = rig();
    let f = r.follow("");
    r.inbound("meet", EMAIL, "meeting", "", T0 + DAY);
    r.inbound("group", PHONE, "group", "", T0 + DAY);
    r.check(DUE).await;
    assert_eq!(r.status(&f), FollowUpStatus::Reminded);
}

#[tokio::test]
async fn email_reply_already_read_elsewhere_closes_it() {
    let r = rig();
    let f = r.follow("");
    // Never ingested: it was read on a phone before the poll saw it.
    r.mail.set(vec![
        ("one@example.com", Err("signed out")),
        ("two@example.com", Ok(vec![mail("Re: deposit", T0 + DAY)])),
    ]);
    r.check(DUE).await;
    assert_eq!(r.status(&f), FollowUpStatus::Replied);
    assert!(r.surface.posts().is_empty());
}

#[tokio::test]
async fn reply_filed_under_a_merged_page_is_found() {
    let r = rig();
    let f = r.follow("");
    // Their pages were merged, then split so the handles belong to two people.
    r.person(PHONE, "robin-vale");
    r.person(EMAIL, "robin-work");
    r.person("phone:+15550100002", "robin-vale");
    r.inbound("m1", "phone:+15550100002", "dm", "", T0 + DAY);
    r.check(DUE).await;
    assert_eq!(r.status(&f), FollowUpStatus::Replied);
}

#[tokio::test]
async fn older_message_imported_later_is_not_a_reply() {
    let r = rig();
    r.follow("");
    r.inbound("old", PHONE, "dm", "", T0 - DAY);
    r.inbound("same", PHONE, "dm", "", T0);
    r.mail
        .set(vec![("owner@example.com", Ok(vec![mail("Re: x", T0 - HOUR)]))]);
    r.check(DUE).await;
    assert_eq!(r.surface.posts().len(), 1);
}

#[tokio::test]
async fn unsent_draft_is_not_a_reply() {
    let r = rig();
    let f = r.follow("");
    // Jarvis composes a message to Robin: the row's sender is the recipient.
    r.store
        .upsert_email(&Email {
            attachments: Vec::new(),
            to: String::new(),
            cc: String::new(),
            message_id: "compose:imessage:1".into(),
            thread_id: Some("imessage:+15550100001".into()), // pii-ok synthetic
            from: "+15550100001".into(),                     // pii-ok synthetic
            subject: "draft".into(),
            body: "Hi Robin, any news?".into(),
            date: (T0 + DAY).to_string(),
            account_entity_id: None,
            platform: "imessage".into(),
            kind: "compose".into(),
        })
        .unwrap();
    augmentagent_messages::index::drain(&r.store, 100, std::time::Duration::ZERO).unwrap();
    r.check(DUE).await;
    assert_eq!(r.status(&f), FollowUpStatus::Reminded);
}

#[tokio::test]
async fn failed_email_check_is_retried_then_worded_honestly() {
    let r = rig();
    let f = r.follow("deposit");
    r.mail.set(vec![("owner@example.com", Err("signed out"))]);
    assert_eq!(r.check(DUE).await.waiting, 1);
    assert_eq!(r.check(DUE + 6 * HOUR - 1).await.waiting, 1);
    assert!(r.surface.posts().is_empty());
    // The first failure is remembered across a restart.
    let reopened = Store::open(r.dir.path().join("agent.db")).unwrap();
    let saved = reopened.follow_up(&f.id).unwrap().unwrap();
    assert_eq!(saved.first_check_failed_at_ms, Some(DUE));
    r.check(DUE + 6 * HOUR).await;
    let posts = r.surface.posts();
    assert_eq!(posts.len(), 1);
    assert!(posts[0].1.contains("I couldn't check your email for a reply"), "{posts:?}");
    assert!(!posts[0].1.contains("No reply"), "{posts:?}");
    assert!(posts[0].1.ends_with("\ndeposit"));
}

#[tokio::test]
async fn one_disconnected_account_is_named_not_waited_for() {
    let r = rig();
    r.follow("");
    r.mail.set(vec![
        ("one@example.com", Ok(vec![])),
        ("two@example.com", Err("signed out")),
    ]);
    r.check(DUE).await;
    let posts = r.surface.posts();
    assert_eq!(posts.len(), 1);
    assert!(posts[0].1.contains("couldn't check two@example.com"), "{posts:?}");
    assert!(!posts[0].1.contains("one@example.com"));
}

#[tokio::test]
async fn unknown_handles_never_claim_there_was_no_reply() {
    let r = rig();
    r.sql("DELETE FROM message_people", []);
    let nobody = r.follow("");
    assert!(nobody.handles.is_empty());
    r.check(DUE).await;
    let posts = r.surface.posts();
    assert!(posts[0].1.contains("I couldn't check for a reply"), "{posts:?}");
    assert!(!posts[0].1.contains("No reply"));
}

#[tokio::test]
async fn failed_post_stays_open_and_is_retried() {
    let r = rig();
    let f = r.follow("");
    r.surface.down.store(true, Ordering::SeqCst);
    assert_eq!(r.check(DUE).await.waiting, 1);
    assert_eq!(r.status(&f), FollowUpStatus::Open);
    r.surface.down.store(false, Ordering::SeqCst);
    assert_eq!(r.check(DUE + HOUR).await.reminded, 1);
    assert_eq!(r.surface.posts().len(), 1);
}

#[tokio::test]
async fn posts_with_nudges_off_and_the_nudge_cap_used_up() {
    use augmentagent_proactive::{ProactiveActionsStore, ProactiveGateStore, UserAction};
    let r = rig();
    r.follow("");
    assert!(!r.store.proactive_opted_in());
    for i in 0..5 {
        r.sql(
            "INSERT INTO proactive_signals(id, kind, urgency, headline, detail, status, dedup_key,
                created_at_ms, dispatched_at_ms)
             VALUES (?1, 'stale_contact', 'normal', 'h', 'd', 'dispatched', ?1, ?2, ?2)",
            rusqlite::params![format!("s{i}"), DUE - HOUR],
        );
    }
    r.store
        .record_user_action(UserAction::MutePerson, "robin", None)
        .unwrap();
    r.check(DUE).await;
    assert_eq!(r.surface.posts().len(), 1);
}

#[tokio::test]
async fn reminded_row_is_not_repeated_after_restart() {
    let r = rig();
    r.follow("");
    r.check(DUE).await;
    let store = Arc::new(Store::open(r.dir.path().join("agent.db")).unwrap());
    let again = FollowUpRunner::new(store, r.surface.clone(), r.mail.clone(), false);
    assert_eq!(again.check(DUE + DAY).await.unwrap(), FollowUpReport::default());
    assert_eq!(r.surface.posts().len(), 1);
}

#[tokio::test]
async fn two_follow_ups_for_one_person_are_independent() {
    let r = rig();
    let first = r.follow("first");
    let second = r
        .store
        .create_follow_up(
            NewFollowUp {
                person_key: "robin",
                person_name: "Robin Vale",
                note: "second",
                due_at_ms: T0 + 5 * DAY,
            },
            T0 + 2 * DAY,
        )
        .unwrap();
    // After the first was made, before the second.
    r.inbound("m1", PHONE, "dm", "", T0 + DAY);
    r.check(T0 + 5 * DAY).await;
    assert_eq!(r.status(&first), FollowUpStatus::Replied);
    assert_eq!(r.status(&second), FollowUpStatus::Reminded);
    assert!(r.surface.posts()[0].1.ends_with("second"));
}

#[tokio::test]
async fn out_of_office_and_calendar_responses_are_not_replies() {
    let r = rig();
    let f = r.follow("");
    let automatic = [
        "Accepted: Lunch",
        "Declined: Lunch",
        "Tentative: Lunch",
        "Automatic reply: deposit",
        "Auto-reply: away",
        "Out of Office until Monday",
    ];
    for (i, subject) in automatic.iter().enumerate() {
        r.inbound(&format!("a{i}"), EMAIL, "email", subject, T0 + DAY + i as i64);
    }
    r.mail.set(vec![(
        "owner@example.com",
        Ok(automatic.iter().map(|s| mail(s, T0 + DAY)).collect()),
    )]);
    r.check(DUE).await;
    assert_eq!(r.status(&f), FollowUpStatus::Reminded);

    // A real answer behind an automatic one is found.
    let r = rig();
    let f = r.follow("");
    r.inbound("real", EMAIL, "email", "Re: deposit", T0 + DAY);
    r.inbound("away", EMAIL, "email", "Automatic reply: deposit", T0 + 2 * DAY);
    r.check(DUE).await;
    assert_eq!(r.status(&f), FollowUpStatus::Replied);
}

/// Known limit: automatic replies are recognised by subject prefix only.
#[tokio::test]
async fn an_automatic_reply_with_another_subject_counts_as_a_reply() {
    let r = rig();
    let f = r.follow("");
    r.inbound("away", EMAIL, "email", "I am on leave", T0 + DAY);
    r.check(DUE).await;
    assert_eq!(r.status(&f), FollowUpStatus::Replied);
}

#[tokio::test]
async fn no_surface_configured_leaves_it_open() {
    let r = rig();
    let f = r.follow("");
    let report = r
        .runner(Arc::new(NoopBroker), false)
        .check(DUE)
        .await
        .unwrap();
    assert_eq!(report.waiting, 1);
    assert_eq!(r.status(&f), FollowUpStatus::Open);
    r.check(DUE + HOUR).await;
    assert_eq!(r.status(&f), FollowUpStatus::Reminded);
}

#[tokio::test]
async fn dry_run_changes_nothing() {
    let r = rig();
    let quiet = r.follow("");
    let answered = r.follow("");
    r.sql("UPDATE follow_ups SET created_at_ms = ?1 WHERE id = ?2", rusqlite::params![T0 - 2 * DAY, answered.id]);
    r.inbound("m1", PHONE, "dm", "", T0 - DAY);
    let dry = r.runner(r.surface.clone(), true);
    dry.check(DUE).await.unwrap();
    r.mail.set(vec![("owner@example.com", Err("signed out"))]);
    dry.check(DUE).await.unwrap();
    assert!(r.surface.posts().is_empty());
    for f in [&quiet, &answered] {
        let now = r.store.follow_up(&f.id).unwrap().unwrap();
        assert_eq!((now.status, now.first_check_failed_at_ms), (FollowUpStatus::Open, None));
    }
}

#[test]
fn creation_and_closing_rules() {
    let r = rig();
    let make = |note: &str, due_at_ms: i64, key: &str| {
        r.store.create_follow_up(
            NewFollowUp { person_key: key, person_name: "Robin", note, due_at_ms },
            T0,
        )
    };
    assert!(make("", T0, "robin").is_err(), "not in the future");
    assert!(make(&"x".repeat(201), T0 + 1, "robin").is_err());
    assert!(make("", T0 + 1, " ").is_err());
    let f = make(&"é".repeat(200), T0 + 1, "robin").unwrap();
    assert_eq!(f.handles, [EMAIL, PHONE]);
    assert!(r.store.close_follow_up(&f.id, FollowUpStatus::Cancelled, T0).unwrap());
    // Final: it can't be cancelled again, reminded or reopened.
    assert!(!r.store.close_follow_up(&f.id, FollowUpStatus::Reminded, T0).unwrap());
    assert!(r.store.close_follow_up(&f.id, FollowUpStatus::Open, T0).is_err());
    assert!(!r.store.close_follow_up("nope", FollowUpStatus::Cancelled, T0).unwrap());
}
