//! `InboundSource` adapter for Gmail (#25).
//!
//! Wraps `GmailApi::fetch_unread` across every active account into the generic
//! [`WorkItem`] shape so Gmail can be driven by
//! [`augmentagent_channel_core::ChannelRunner`] instead of a bespoke poll loop.
//!
//! `#25 — complete`: this raw-inbox view is now the *production* source.
//! [`GmailChannel::run_arc`](crate::GmailChannel) wraps it in an
//! `InboundMessageTrigger` and drives it via `ChannelRunner` +
//! `GmailWorkHandler`, which feeds each rehydrated email through the channel's
//! shared `process_email` (the same triage → draft → approve → ingest
//! dispatch the removed bespoke poll loop ran). `poll_once` is retained for
//! the CLI `poll-once` subcommand and the existing channel tests, sharing
//! that same `process_email` path so the two stay behavior-equivalent.
//!
//! Dedup contract: Gmail's `fetch_unread` only returns messages still carrying
//! the `UNREAD` label, and the channel marks handled mail processed, so
//! successive `fetch_new` calls don't re-yield already-handled items — the
//! same "source owns dedup" guarantee `InboundSource` requires.

use std::sync::Arc;

use async_trait::async_trait;
use tracing::{error, warn};

use augmentagent_channel_core::{InboundSource, WorkItem};
use augmentagent_store::Store;

use crate::cooldown_log::{is_cooldown, CooldownLog};
use crate::gmail::{GmailApi, UnreadFetch};

/// Platform discriminator for Gmail rows / work items. Matches
/// `Email::platform`'s default.
pub const PLATFORM: &str = "gmail";

/// Raw-inbox adapter over Gmail. One `fetch_new` call fans out over every
/// active account, exactly like `GmailChannel::poll_once`'s account loop.
pub struct GmailInbound<G: GmailApi> {
    pub store: Arc<Store>,
    pub gmail: Arc<G>,
    /// Per-account fetch cap — same knob as `GmailChannelConfig::per_account_limit`.
    pub per_account_limit: u32,
    cooldowns: CooldownLog,
}

impl<G: GmailApi> GmailInbound<G> {
    pub fn new(store: Arc<Store>, gmail: Arc<G>, per_account_limit: u32) -> Self {
        Self {
            store,
            gmail,
            per_account_limit,
            cooldowns: CooldownLog::default(),
        }
    }
}

/// Most messages one catch-up poll fetches for an account (#3654). An outage
/// that left more than this unread still loses the oldest, but says so.
const CATCH_UP_LIMIT: u32 = 1_000;

/// What to log when a poll could not fetch everything new, without any
/// message content. A first connection leaves its backlog on purpose.
fn shortfall(account: &str, since_ms: Option<i64>, fetched: &UnreadFetch) -> Option<String> {
    let n = fetched.messages.len();
    (since_ms.is_some() && fetched.more_remained).then(|| {
        format!(
            "gmail inbound: {account} has more new mail than one poll fetches; got the newest {n} message{}, the older rest will not be read",
            if n == 1 { "" } else { "s" }
        )
    })
}

/// Build the `WorkItem` for one unread email. `payload` carries the fully
/// serialized `Email` so a handler can reconstruct the typed struct without a
/// re-fetch, exactly as the Telegram adapter embeds the full `Update`.
pub fn email_to_work_item(email: &augmentagent_store::Email) -> WorkItem {
    WorkItem {
        platform: PLATFORM.to_string(),
        kind: if email.kind.is_empty() {
            "dm".to_string()
        } else {
            email.kind.clone()
        },
        external_id: email.message_id.clone(),
        payload: serde_json::to_value(email).unwrap_or(serde_json::Value::Null),
    }
}

#[async_trait]
impl<G: GmailApi + 'static> InboundSource for GmailInbound<G> {
    async fn fetch_new(&self) -> anyhow::Result<Vec<WorkItem>> {
        let accounts = self.store.get_active_gmail_accounts()?;
        if accounts.is_empty() {
            warn!("gmail inbound: no active accounts");
            return Ok(Vec::new());
        }
        let mut items = Vec::new();
        for account in accounts {
            // Bound the query to mail newer than the last successful tick.
            // A cursor read failure degrades to the unbounded query rather
            // than skipping the account — correctness over cost.
            let since_ms = match self.store.gmail_inbound_cursor_ms(&account.entity_id) {
                Ok(c) => c,
                Err(e) => {
                    warn!(account = %account.entity_id, "gmail_inbound_cursor_ms failed; polling unbounded: {e}");
                    None
                }
            };
            // A mailbox we have polled before catches up on everything since;
            // a new one starts small, so its backlog is not triaged.
            let limit = match since_ms {
                Some(_) => self.per_account_limit.max(CATCH_UP_LIMIT),
                None => self.per_account_limit,
            };
            // Recording the poll moves the cursor, so everything fetched is
            // stored first: a restart mid-batch then loses nothing (#3655
            // triages what was left waiting).
            let fetched = self
                .gmail
                .fetch_new_unread_since(&account.entity_id, since_ms, limit, &|id| {
                    // Unsure means fetch it: a repeat is dropped later.
                    self.store.is_email_complete(id).unwrap_or(false)
                })
                .await;
            self.cooldowns.observe(&account.entity_id, &fetched);
            let cooling_down = matches!(&fetched, Err(e) if is_cooldown(e));
            let fetch_result = match fetched {
                Ok(fetched) => fetched
                    .messages
                    .iter()
                    .try_for_each(|email| self.store.upsert_email(email).map(|_| ()))
                    .map(|()| fetched)
                    .map_err(|e| anyhow::anyhow!("fetched mail could not be stored: {e}")),
                Err(e) => Err(anyhow::Error::from(e)),
            };
            // #179 — record liveness so the dashboard can show *actually
            // connected* instead of trusting the static `active` flag.
            // Failure to record is downgraded to a warn: a missed write
            // here just leaves the indicator briefly stale; the next
            // tick fixes it.
            let now_ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as i64)
                .unwrap_or(0);
            if let Err(e) = self.store.set_gmail_account_poll_outcome(
                &account.entity_id,
                fetch_result.is_ok(),
                now_ms,
            ) {
                warn!(account = %account.entity_id, "set_gmail_account_poll_outcome failed: {e}");
            }
            match fetch_result {
                Err(_) if cooling_down => {}
                Ok(fetched) => {
                    if let Some(text) = shortfall(&account.entity_id, since_ms, &fetched) {
                        error!("{text}");
                    }
                    for email in &fetched.messages {
                        items.push(email_to_work_item(email));
                    }
                }
                Err(e) => {
                    // Mirror poll_once: a single account's fetch failure is
                    // logged and skipped, never aborts the whole tick.
                    error!(account = %account.entity_id, "gmail inbound poll failed: {e:#}");
                }
            }
        }
        Ok(items)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gmail::GmailError;
    use augmentagent_store::Email;
    use std::sync::Mutex;

    struct FakeGmail {
        by_entity: Mutex<std::collections::HashMap<String, Vec<Email>>>,
        fail_entities: Mutex<std::collections::HashSet<String>>,
        limited_entities: Mutex<std::collections::HashSet<String>>,
    }

    impl FakeGmail {
        fn new() -> Self {
            Self {
                by_entity: Mutex::new(std::collections::HashMap::new()),
                fail_entities: Mutex::new(std::collections::HashSet::new()),
                limited_entities: Mutex::new(std::collections::HashSet::new()),
            }
        }
    }

    #[async_trait]
    impl GmailApi for FakeGmail {
        async fn fetch_unread(
            &self,
            entity_id: &str,
            _limit: u32,
        ) -> Result<Vec<Email>, GmailError> {
            if self.fail_entities.lock().unwrap().contains(entity_id) {
                return Err(GmailError::Composio { message: "boom".into() });
            }
            if self.limited_entities.lock().unwrap().contains(entity_id) {
                return Err(GmailError::RateLimited {
                    retry_after_ms: 1,
                    retry_after: "2026-07-09T20:48:03Z".into(),
                    log_id: "cached".into(),
                });
            }
            Ok(self
                .by_entity
                .lock()
                .unwrap()
                .get(entity_id)
                .cloned()
                .unwrap_or_default())
        }

        async fn fetch_with_query(
            &self,
            _entity_id: &str,
            _query: &str,
            _limit: u32,
        ) -> Result<Vec<Email>, GmailError> {
            Ok(Vec::new())
        }

        async fn create_draft(
            &self,
            _e: &str,
            _t: &str,
            _s: &str,
            _b: &str,
            _th: Option<&str>,
        ) -> Result<String, GmailError> {
            Ok("draft".into())
        }

        async fn send_draft(&self, _e: &str, _d: &str) -> Result<Option<String>, GmailError> {
            Ok(None)
        }

        async fn delete_draft(&self, _e: &str, _d: &str) -> Result<(), GmailError> {
            Ok(())
        }
    }

    /// Mirror `channel::tests::tmp_store`: real base schema incl.
    /// `gmail_accounts`, seeded with `entities`. `Store::open` layers the
    /// additive migrations on top.
    fn mk_store(entities: &[&str]) -> (Arc<Store>, tempfile::NamedTempFile) {
        use rusqlite::Connection;
        let file = tempfile::NamedTempFile::new().unwrap();
        {
            let conn = Connection::open(file.path()).unwrap();
            conn.execute_batch(
                r#"
                CREATE TABLE actions (
                    id TEXT PRIMARY KEY, messageId TEXT NOT NULL, threadId TEXT,
                    fromEmail TEXT NOT NULL, subject TEXT NOT NULL,
                    originalBody TEXT, draftBody TEXT,
                    status TEXT NOT NULL DEFAULT 'pending', errorMessage TEXT,
                    createdAt INTEGER NOT NULL, updatedAt INTEGER NOT NULL
                );
                CREATE TABLE emails (
                    messageId TEXT PRIMARY KEY, threadId TEXT,
                    fromEmail TEXT NOT NULL, subject TEXT NOT NULL,
                    body TEXT, receivedAt TEXT, accountEntityId TEXT,
                    firstSeenAt INTEGER NOT NULL, triageResult TEXT, agentProcessedAt INTEGER
                );
                CREATE TABLE gmail_accounts (
                    id TEXT PRIMARY KEY, connectionId TEXT NOT NULL, email TEXT,
                    label TEXT, entityId TEXT NOT NULL, active INTEGER DEFAULT 1,
                    createdAt INTEGER NOT NULL
                );
                "#,
            )
            .unwrap();
            for (i, ent) in entities.iter().enumerate() {
                conn.execute(
                    "INSERT INTO gmail_accounts VALUES (?1, ?2, ?3, NULL, ?4, 1, 0)",
                    rusqlite::params![
                        format!("a{i}"),
                        format!("c{i}"),
                        format!("{ent}@x.example.com"),
                        ent
                    ],
                )
                .unwrap();
            }
        }
        (Arc::new(Store::open(file.path()).unwrap()), file)
    }

    fn mk_email(id: &str, entity: &str) -> Email {
        Email {
            attachments: Vec::new(),
            to: String::new(),
            cc: String::new(),
            message_id: id.to_string(),
            thread_id: Some(format!("t-{id}")),
            from: "alice@example.com".to_string(),
            subject: format!("subject {id}"),
            body: format!("body {id}"),
            date: "2026-05-18".to_string(),
            account_entity_id: Some(entity.to_string()),
            platform: "gmail".to_string(),
            kind: "dm".to_string(),
        }
    }

    /// Records the cursor each account was polled with.
    #[derive(Default)]
    struct CursorGmail {
        seen: Mutex<Vec<(String, Option<i64>)>>,
        limits: Mutex<Vec<(String, u32)>>,
        answer: Mutex<UnreadFetch>,
    }

    #[async_trait]
    impl GmailApi for CursorGmail {
        async fn fetch_unread(&self, _e: &str, _l: u32) -> Result<Vec<Email>, GmailError> {
            panic!("poller must go through fetch_unread_since");
        }
        async fn fetch_unread_since(
            &self,
            entity_id: &str,
            since_ms: Option<i64>,
            limit: u32,
        ) -> Result<UnreadFetch, GmailError> {
            self.seen.lock().unwrap().push((entity_id.to_string(), since_ms));
            self.limits.lock().unwrap().push((entity_id.to_string(), limit));
            Ok(self.answer.lock().unwrap().clone())
        }
        async fn fetch_with_query(&self, _e: &str, _q: &str, _l: u32) -> Result<Vec<Email>, GmailError> {
            Ok(Vec::new())
        }
        async fn create_draft(&self, _e: &str, _t: &str, _s: &str, _b: &str, _th: Option<&str>) -> Result<String, GmailError> {
            Ok("draft".into())
        }
        async fn send_draft(&self, _e: &str, _d: &str) -> Result<Option<String>, GmailError> {
            Ok(None)
        }
        async fn delete_draft(&self, _e: &str, _d: &str) -> Result<(), GmailError> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn fetch_new_bounds_each_account_by_its_last_successful_poll() {
        let (store, _f) = mk_store(&["ent-1", "ent-2"]);
        // ent-1 has completed a poll before; ent-2 never has (fresh connect).
        store
            .set_gmail_account_poll_outcome("ent-1", true, 1_792_850_400_000)
            .unwrap();
        // A *failed* poll must not move the cursor.
        store
            .set_gmail_account_poll_outcome("ent-1", false, 1_792_850_999_000)
            .unwrap();

        let gmail = Arc::new(CursorGmail::default());
        let inbound = GmailInbound::new(Arc::clone(&store), Arc::clone(&gmail), 50);
        inbound.fetch_new().await.unwrap();

        let mut seen = gmail.seen.lock().unwrap().clone();
        seen.sort();
        assert_eq!(
            seen,
            vec![
                ("ent-1".to_string(), Some(1_792_850_400_000)),
                ("ent-2".to_string(), None),
            ]
        );
        // The successful tick just recorded becomes the next cursor for both.
        assert!(store.gmail_inbound_cursor_ms("ent-2").unwrap().is_some());
        assert!(store.gmail_inbound_cursor_ms("ent-1").unwrap().unwrap() > 1_792_850_400_000);
    }

    #[tokio::test]
    async fn first_poll_keeps_the_small_limit() {
        let (store, _f) = mk_store(&["caught-up", "new"]);
        store
            .set_gmail_account_poll_outcome("caught-up", true, 1_792_850_400_000)
            .unwrap();
        let gmail = Arc::new(CursorGmail::default());
        GmailInbound::new(store, Arc::clone(&gmail), 100).fetch_new().await.unwrap();
        let limits = gmail.limits.lock().unwrap().clone();
        assert_eq!(limits, [("caught-up".to_string(), 1_000), ("new".to_string(), 100)]);
    }

    /// Handled mail is not offered again; mail stored but never triaged is.
    #[tokio::test]
    async fn a_repeat_poll_offers_only_unhandled_mail() {
        let (store, _f) = mk_store(&["ent-1"]);
        let gmail = Arc::new(CursorGmail::default());
        gmail.answer.lock().unwrap().messages = ["done", "waiting"].map(|id| mk_email(id, "ent-1")).to_vec();
        let inbound = GmailInbound::new(Arc::clone(&store), gmail, 100);
        assert_eq!(inbound.fetch_new().await.unwrap().len(), 2);
        store.mark_email_processed("done", augmentagent_store::TriageResult::Skip).unwrap();
        let again = inbound.fetch_new().await.unwrap();
        assert_eq!(again.len(), 1);
        assert!(format!("{:?}", again[0]).contains("waiting"));
    }

    /// The daemon may stop at any point after the fetch; the mail is already stored.
    #[tokio::test]
    async fn restart_after_fetch_keeps_unprocessed_mail() {
        let (store, file) = mk_store(&["ent-1"]);
        let gmail = Arc::new(CursorGmail::default());
        gmail.answer.lock().unwrap().messages = (0..150).map(|i| mk_email(&format!("m{i}"), "ent-1")).collect();
        let items = GmailInbound::new(Arc::clone(&store), gmail, 100).fetch_new().await.unwrap();
        assert_eq!(items.len(), 150);
        assert!(store.gmail_inbound_cursor_ms("ent-1").unwrap().is_some());
        drop((items, store));
        let reopened = Store::open(file.path()).unwrap();
        for i in 0..150 {
            assert!(reopened.email_first_seen_at(&format!("m{i}")).unwrap().is_some(), "m{i}");
        }
    }

    #[tokio::test]
    async fn a_storage_failure_is_a_failed_poll() {
        let (store, _f) = mk_store(&["ent-1"]);
        store
            .with_conn(|c| {
                c.execute_batch(
                    "CREATE TRIGGER full BEFORE INSERT ON emails WHEN NEW.messageId = 'm1'
                     BEGIN SELECT RAISE(FAIL, 'disk full'); END;",
                )
            })
            .unwrap();
        let gmail = Arc::new(CursorGmail::default());
        gmail.answer.lock().unwrap().messages = vec![mk_email("m0", "ent-1"), mk_email("m1", "ent-1")];
        let items = GmailInbound::new(Arc::clone(&store), gmail, 100).fetch_new().await.unwrap();
        assert!(items.is_empty(), "the next poll fetches them all again");
        assert_eq!(store.gmail_inbound_cursor_ms("ent-1").unwrap(), None, "the cursor did not move");
    }

    #[test]
    fn a_shortfall_names_the_account_and_count_but_no_content() {
        let full = UnreadFetch { messages: vec![mk_email("m1", "ent-1")], more_remained: true };
        let text = shortfall("ent-1", Some(1), &full).unwrap();
        assert!(text.contains("ent-1") && text.contains("1 message"), "{text}");
        assert!(!text.contains("subject") && !text.contains("alice"), "{text}");
        // A first connection leaves its backlog on purpose.
        assert_eq!(shortfall("ent-1", None, &full), None);
        let all = UnreadFetch { more_remained: false, ..full };
        assert_eq!(shortfall("ent-1", Some(1), &all), None);
    }

    #[tokio::test]
    async fn fetch_new_fans_out_over_active_accounts() {
        let (store, _f) = mk_store(&["ent-1", "ent-2"]);

        let gmail = Arc::new(FakeGmail::new());
        gmail
            .by_entity
            .lock()
            .unwrap()
            .insert("ent-1".into(), vec![mk_email("m1", "ent-1")]);
        gmail
            .by_entity
            .lock()
            .unwrap()
            .insert("ent-2".into(), vec![mk_email("m2", "ent-2"), mk_email("m3", "ent-2")]);

        let inbound = GmailInbound::new(Arc::clone(&store), gmail, 50);
        let items = inbound.fetch_new().await.unwrap();
        let mut ids: Vec<_> = items.iter().map(|w| w.external_id.clone()).collect();
        ids.sort();
        assert_eq!(ids, vec!["m1", "m2", "m3"]);
        assert!(items.iter().all(|w| w.platform == "gmail" && w.kind == "dm"));
        // Payload round-trips back into a typed Email.
        let back: Email = serde_json::from_value(items[0].payload.clone()).unwrap();
        assert_eq!(back.message_id, items[0].external_id);
    }

    #[tokio::test]
    async fn fetch_new_skips_a_failing_account_but_keeps_the_rest() {
        let (store, _f) = mk_store(&["ent-1", "ent-2"]);

        let gmail = Arc::new(FakeGmail::new());
        gmail.fail_entities.lock().unwrap().insert("ent-1".into());
        gmail
            .by_entity
            .lock()
            .unwrap()
            .insert("ent-2".into(), vec![mk_email("ok", "ent-2")]);

        let inbound = GmailInbound::new(Arc::clone(&store), gmail, 50);
        let items = inbound.fetch_new().await.unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].external_id, "ok");
    }

    /// Counts tracing events at ERROR and INFO level that mention Gmail.
    #[derive(Clone, Default)]
    struct Levels(Arc<Mutex<Vec<tracing::Level>>>);

    impl tracing::Subscriber for Levels {
        fn enabled(&self, m: &tracing::Metadata<'_>) -> bool {
            m.target().starts_with("augmentagent_channel_email")
        }
        fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }
        fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
        fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
        fn event(&self, e: &tracing::Event<'_>) {
            self.0.lock().unwrap().push(*e.metadata().level());
        }
        fn enter(&self, _: &tracing::span::Id) {}
        fn exit(&self, _: &tracing::span::Id) {}
    }

    /// #416 — two ticks inside one window say so once, and the other account
    /// keeps being read.
    #[tokio::test]
    async fn a_rate_limited_account_logs_once_per_window_and_never_as_an_error() {
        let (store, _f) = mk_store(&["ent-1", "ent-2"]);
        let gmail = Arc::new(FakeGmail::new());
        gmail.limited_entities.lock().unwrap().insert("ent-1".into());
        gmail.by_entity.lock().unwrap().insert("ent-2".into(), vec![mk_email("ok", "ent-2")]);
        let inbound = GmailInbound::new(store, Arc::clone(&gmail), 50);

        let levels = Levels::default();
        let _guard = tracing::subscriber::set_default(levels.clone());
        for _ in 0..2 {
            assert_eq!(inbound.fetch_new().await.unwrap().len(), 1);
        }
        assert_eq!(*levels.0.lock().unwrap(), [tracing::Level::INFO]);
        gmail.limited_entities.lock().unwrap().clear();
        inbound.fetch_new().await.unwrap();
        assert_eq!(*levels.0.lock().unwrap(), [tracing::Level::INFO, tracing::Level::INFO]);
    }

    #[tokio::test]
    async fn fetch_new_empty_when_no_accounts() {
        let (store, _f) = mk_store(&[]);
        let gmail = Arc::new(FakeGmail::new());
        let inbound = GmailInbound::new(store, gmail, 50);
        assert!(inbound.fetch_new().await.unwrap().is_empty());
    }
}
