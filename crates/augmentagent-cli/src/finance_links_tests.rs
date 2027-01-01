//! Fake Discord and fake bank links; nothing contacts Plaid.
use super::*;
use async_trait::async_trait;
use chrono::{DateTime, Duration, Utc};
use rusqlite::params;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
use std::sync::Mutex;

const ENV: &str = "sandbox";
const URL: &str = "https://secure.plaid.com/hl/synthetic-token";

#[derive(Default)]
struct Discord {
    dms: Mutex<Vec<OwnerDm>>,
    cards: Mutex<Vec<String>>,
    down: AtomicBool,
}
#[async_trait]
impl ApprovalBroker for Discord {
    async fn post_approval(&self, id: &str, _: &Email, _: &str) -> Result<(), ApprovalError> {
        self.cards.lock().unwrap().push(id.into());
        Ok(())
    }
    async fn post_flag_notice(&self, _: &Email, _: &str) -> Result<(), ApprovalError> {
        Ok(())
    }
    async fn post_owner_dm(&self, message: OwnerDm) -> Result<(), ApprovalError> {
        if self.down.load(SeqCst) {
            return Err(ApprovalError::Discord(format!("could not send {message:?}")));
        }
        self.dms.lock().unwrap().push(message);
        Ok(())
    }
}

struct Fixture {
    dir: tempfile::TempDir,
    store: Store,
    discord: Discord,
    links: AtomicUsize,
    now: DateTime<Utc>,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("test.db")).unwrap();
        Self { store, discord: Discord::default(), links: AtomicUsize::new(0), now: Utc::now(), dir }
    }
    fn db(&self) -> std::path::PathBuf {
        self.dir.path().join("test.db")
    }
    fn finance(&self) -> FinanceStore {
        FinanceStore::open(&self.db()).unwrap()
    }
    fn request(&self, statements: bool) -> String {
        self.finance().request_link(ENV, "Household", statements, None, self.now).unwrap().unwrap().id
    }
    fn state(&self, id: &str) -> String {
        self.finance().link_request(ENV, id).unwrap().unwrap().state
    }
    async fn pass(&mut self) {
        self.now += Duration::minutes(3);
        let (db, now) = (self.db(), self.now);
        let make = |request: LinkRequest| {
            let session = format!("session-{}", self.links.fetch_add(1, SeqCst));
            let db = db.clone();
            async move {
                FinanceStore::open(&db)?.add_session(ENV, &session, &request.alias, None, now + Duration::hours(4), None)?;
                Ok(Link { session, url: URL.into() })
            }
        };
        pass(&db, ENV, &self.store, &self.discord, now, make).await.unwrap();
    }
    /// Everything stored about finance, to prove a URL is not in it.
    fn stored(&self) -> String {
        let conn = rusqlite::Connection::open(self.db()).unwrap();
        let mut all = String::new();
        for table in ["finance_link_requests", "finance_sessions", "emails", "actions"] {
            let mut q = conn.prepare(&format!("SELECT * FROM {table}")).unwrap();
            let columns = q.column_count();
            let mut rows = q.query([]).unwrap();
            while let Some(row) = rows.next().unwrap() {
                for i in 0..columns {
                    all.push_str(&format!("{:?} ", row.get_ref(i).unwrap()));
                }
            }
        }
        all
    }
}

#[tokio::test]
async fn request_becomes_session_and_dm_has_url_only_in_button() {
    let mut f = Fixture::new();
    f.pass().await;
    assert!(f.discord.dms.lock().unwrap().is_empty(), "nothing asked for");
    let id = f.request(false);
    f.pass().await;
    f.pass().await;
    assert_eq!(*f.discord.dms.lock().unwrap(), [OwnerDm::Link { url: URL.into() }], "sent once");
    assert_eq!((f.state(&id).as_str(), f.links.load(SeqCst)), ("delivered", 1));
    assert!(f.discord.cards.lock().unwrap().is_empty(), "no card without statements");
    assert!(!f.stored().contains("plaid.com"));
}

#[tokio::test]
async fn completion_triggers_import_and_summary_dm() {
    let mut f = Fixture::new();
    let id = f.request(false);
    f.pass().await;
    let finance = f.finance();
    finance.add_item(ENV, "item-1", "Household").unwrap();
    finance.finish_session(ENV, "session-0").unwrap();
    finance.link_authorized(ENV, "session-0", &["item-1".into()]).unwrap();
    f.pass().await;
    assert_eq!((f.state(&id).as_str(), f.discord.dms.lock().unwrap().len()), ("importing", 1), "not imported yet");

    let conn = rusqlite::Connection::open(f.db()).unwrap();
    conn.execute("INSERT INTO finance_accounts VALUES(?1,'item-1','account-id','Everyday Checking','4321')", [ENV]).unwrap();
    for (n, date) in ["2026-01-02", "2026-03-04"].iter().enumerate() {
        conn.execute("INSERT INTO finance_transactions(env,item_id,id,account_id,date,amount,currency,pending,payload)
            VALUES(?1,'item-1',?2,'account-id',?3,'98.76','USD',0,'{\"merchant\":\"Secret Shop\"}')", params![ENV, n.to_string(), date]).unwrap();
    }
    conn.execute("UPDATE finance_items SET synced_at='2026-03-05T00:00:00Z'", []).unwrap();
    f.discord.down.store(true, SeqCst);
    f.pass().await;
    assert_eq!(f.discord.dms.lock().unwrap().len(), 1);
    f.discord.down.store(false, SeqCst);
    f.pass().await;
    f.pass().await;
    let dms = f.discord.dms.lock().unwrap().clone();
    assert_eq!(dms.len(), 2, "one summary, sent once Discord is back");
    let OwnerDm::Text { body } = &dms[1] else { panic!("a summary is text") };
    assert_eq!(body, "Connected Household.\n- Everyday Checking ending 4321\n2 transactions, 2026-01-02 to 2026-03-04.");
    for private in ["98.76", "Secret Shop", "account-id", "item-1", "plaid"] {
        assert!(!body.contains(private), "{private}");
    }
    assert_eq!(f.state(&id), "imported");
}

#[tokio::test]
async fn expiry_dms_once() {
    let mut f = Fixture::new();
    let id = f.request(false);
    f.pass().await;
    f.finance().expire_session(ENV, "session-0").unwrap();
    f.pass().await;
    f.pass().await;
    let dms = f.discord.dms.lock().unwrap().clone();
    assert_eq!((dms.len(), f.state(&id).as_str()), (2, "expired"));
    assert!(matches!(&dms[1], OwnerDm::Text { body } if body.contains("expired") && !body.contains("http")));
}

#[tokio::test]
async fn dm_failure_leaves_request_retryable() {
    let mut f = Fixture::new();
    let id = f.request(false);
    f.discord.down.store(true, SeqCst);
    f.pass().await;
    assert_eq!(f.state(&id), "pending");
    assert_eq!(f.finance().link_status(ENV, &id).unwrap().unwrap()["error"], "dm_not_delivered");
    assert!(!f.stored().contains("plaid.com"));
    f.discord.down.store(false, SeqCst);
    f.pass().await;
    assert_eq!((f.state(&id).as_str(), f.discord.dms.lock().unwrap().len()), ("delivered", 1));
    // The link that was never seen is no longer polled.
    assert_eq!(f.finance().session(ENV, "session-0").unwrap().state, "expired");
    assert_eq!(f.finance().session(ENV, "session-1").unwrap().state, "pending");

    // It gives up in the end, and says so once Discord answers.
    let mut f = Fixture::new();
    let id = f.request(false);
    f.discord.down.store(true, SeqCst);
    for _ in 0..8 {
        f.pass().await;
    }
    assert_eq!((f.state(&id).as_str(), f.links.load(SeqCst)), ("failed", 5));
    f.discord.down.store(false, SeqCst);
    f.pass().await;
    assert!(matches!(&f.discord.dms.lock().unwrap()[..], [OwnerDm::Text { body }] if body.contains("could not send")));
}

#[tokio::test]
async fn statements_wait_for_the_owners_card() {
    for approved in [true, false] {
        let mut f = Fixture::new();
        let id = f.request(true);
        f.pass().await;
        f.pass().await;
        let cards = f.discord.cards.lock().unwrap().clone();
        assert_eq!((cards.len(), f.links.load(SeqCst), f.state(&id).as_str()), (1, 0, "approval_required"));
        let action = f.store.get_action_with_email(&cards[0]).unwrap().unwrap();
        if approved {
            assert!(matches!(approve(&f.store, &cards[0], &action), ApprovalActionOutcome::Approved));
            assert!(!matches!(approve(&f.store, &cards[0], &action), ApprovalActionOutcome::Approved), "answered once");
        } else {
            f.store.try_resolve_action(&cards[0], ActionStatus::Rejected, "test", None).unwrap();
        }
        f.pass().await;
        f.pass().await;
        let expected = if approved { ("delivered", 1, 1) } else { ("declined", 0, 0) };
        assert_eq!((f.state(&id).as_str(), f.links.load(SeqCst), f.discord.dms.lock().unwrap().len()), expected);
    }
}

#[test]
fn rejects_second_open_request_and_daily_cap() {
    let f = Fixture::new();
    let mut finance = f.finance();
    let ask = |finance: &mut FinanceStore, now| finance.request_link(ENV, "Bank", false, None, now).unwrap().map(|r| r.id).map_err(|r| r.0);
    for n in 0..3 {
        let now = f.now + Duration::minutes(n);
        let id = ask(&mut finance, now).unwrap();
        assert_eq!(ask(&mut finance, now), Err("link_already_open"));
        rusqlite::Connection::open(f.db()).unwrap().execute("UPDATE finance_link_requests SET state='imported' WHERE id=?1", [id]).unwrap();
    }
    assert_eq!(ask(&mut finance, f.now + Duration::hours(23)), Err("daily_limit_reached"));
    let next_day = f.now + Duration::hours(25);
    // A link made on the command line holds the slot too.
    finance.add_session(ENV, "cli", "Bank", None, next_day + Duration::hours(1), None).unwrap();
    assert_eq!(ask(&mut finance, next_day), Err("link_already_open"));
    finance.expire_session(ENV, "cli").unwrap();
    assert!(ask(&mut finance, next_day).is_ok());

    // An approval card nobody answers frees the slot after a day.
    let f = Fixture::new();
    let id = f.request(true);
    let mut finance = f.finance();
    assert_eq!(ask(&mut finance, f.now + Duration::hours(23)), Err("link_already_open"));
    assert!(ask(&mut finance, f.now + Duration::hours(25)).is_ok());
    assert_eq!(f.state(&id), "expired");
}
