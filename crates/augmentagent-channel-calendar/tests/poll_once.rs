//! One-shot calendar polling: which accounts are polled (#3652) and when the
//! process may exit (#3651).

use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use augmentagent_channel_calendar::{
    finish_poll, CalendarApi, CalendarChannel, CalendarChannelConfig, CalendarError, CalendarEvent,
    ComposioCalendarClient, CreatedEvent, EventDraft, EventTime, GoogleCalendar, GoogleTokens,
    PollOutcome, RawAttendee,
};
use augmentagent_channel_core::ingest::{IngestPool, IngestPoolConfig};
use augmentagent_channel_core::{Reasoner, ReasonerOpts};
use augmentagent_store::Store;
use chrono::{DateTime, Utc};

const DIRECT: &str = "google:direct@example.com";
const COMPOSIO: &str = "composio-entity-1";

/// Lists one meeting per account; accounts named in `failing` error instead.
#[derive(Default)]
struct FakeCalendar {
    failing: Vec<&'static str>,
    listed: Mutex<Vec<String>>,
}

fn meeting(id: &str) -> CalendarEvent {
    let start = Utc::now() + chrono::Duration::hours(1);
    let at = |t: DateTime<Utc>| {
        Some(EventTime {
            date_time: Some(t.to_rfc3339()),
            ..Default::default()
        })
    };
    let attendee = |email: &str| RawAttendee {
        email: Some(email.into()),
        response_status: Some("accepted".into()),
        ..Default::default()
    };
    CalendarEvent {
        id: id.into(),
        status: Some("confirmed".into()),
        summary: Some("Planning".into()),
        start: at(start),
        end: at(start + chrono::Duration::hours(1)),
        attendees: Some(vec![
            RawAttendee {
                self_: Some(true),
                ..attendee("owner@example.com")
            },
            attendee("guest@example.com"),
        ]),
        ..Default::default()
    }
}

#[async_trait]
impl CalendarApi for FakeCalendar {
    async fn list_events(
        &self,
        entity_id: &str,
        _calendar: &str,
        _from: DateTime<Utc>,
        _to: DateTime<Utc>,
    ) -> Result<Vec<CalendarEvent>, CalendarError> {
        self.listed.lock().unwrap().push(entity_id.into());
        if self.failing.contains(&entity_id) {
            return Err(CalendarError::Forbidden {
                message: "insufficient scope".into(),
            });
        }
        Ok(vec![meeting(&format!("evt-{}", entity_id.replace(':', "-")))])
    }
    async fn get_event(
        &self,
        _entity: &str,
        _calendar: &str,
        _id: &str,
    ) -> Result<CalendarEvent, CalendarError> {
        Err(CalendarError::Decode("unused".into()))
    }
    async fn create_event(
        &self,
        _entity: &str,
        _calendar: &str,
        _draft: &EventDraft,
    ) -> Result<CreatedEvent, CalendarError> {
        Err(CalendarError::Decode("unused".into()))
    }
}

#[derive(Default)]
struct SlowReasoner {
    delay: Duration,
    fail: bool,
    finished: AtomicUsize,
}

#[async_trait]
impl Reasoner for SlowReasoner {
    async fn call(&self, _opts: &ReasonerOpts, _message: &str) -> anyhow::Result<String> {
        tokio::time::sleep(self.delay).await;
        self.finished.fetch_add(1, Ordering::SeqCst);
        anyhow::ensure!(!self.fail, "synthetic ingest failure");
        Ok("ok".into())
    }
}

fn store(dir: &Path, entities: &[&str]) -> Arc<Store> {
    let path = dir.join("agent.db");
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute_batch(
        "CREATE TABLE actions (id TEXT PRIMARY KEY, messageId TEXT NOT NULL, threadId TEXT,
            fromEmail TEXT NOT NULL, subject TEXT NOT NULL, originalBody TEXT, draftBody TEXT,
            status TEXT NOT NULL DEFAULT 'pending', errorMessage TEXT,
            createdAt INTEGER NOT NULL, updatedAt INTEGER NOT NULL);
         CREATE TABLE emails (messageId TEXT PRIMARY KEY, threadId TEXT, fromEmail TEXT NOT NULL,
            subject TEXT NOT NULL, body TEXT, receivedAt TEXT, accountEntityId TEXT,
            firstSeenAt INTEGER NOT NULL, triageResult TEXT, agentProcessedAt INTEGER,
            platform TEXT, kind TEXT);
         CREATE TABLE gmail_accounts (id TEXT PRIMARY KEY, connectionId TEXT NOT NULL, email TEXT,
            label TEXT, entityId TEXT NOT NULL, active INTEGER DEFAULT 1, createdAt INTEGER NOT NULL);",
    )
    .unwrap();
    for (i, entity) in entities.iter().enumerate() {
        conn.execute(
            "INSERT INTO gmail_accounts VALUES (?1, ?1, ?2, NULL, ?3, 1, ?4)",
            rusqlite::params![
                format!("a{i}"),
                format!("owner{i}@example.com"),
                entity,
                i as i64
            ],
        )
        .unwrap();
    }
    drop(conn);
    Arc::new(Store::open(&path).unwrap())
}

fn pool(queue_capacity: usize) -> Arc<IngestPool> {
    Arc::new(IngestPool::new(IngestPoolConfig {
        queue_capacity,
        workers: 1,
        index_rebuild_debounce: Duration::from_secs(60),
    }))
}

async fn poll<C: CalendarApi>(
    dir: &Path,
    entities: &[&str],
    api: Arc<C>,
    reasoner: Arc<SlowReasoner>,
    pool: Arc<IngestPool>,
) -> anyhow::Result<PollOutcome> {
    let schema = dir.join("schema.md");
    std::fs::write(&schema, "schema").unwrap();
    CalendarChannel::new(
        store(dir, entities),
        api,
        reasoner,
        CalendarChannelConfig {
            dry_run: false,
            wiki_root: Some(dir.join("wiki")),
            wiki_schema_path: Some(schema),
            ..Default::default()
        },
    )
    .with_ingest_pool(pool)
    .poll_once()
    .await
}

const PATIENT: Duration = Duration::from_secs(20);

// ---- #3652: account selection ---------------------------------------------

#[tokio::test]
async fn poll_once_includes_direct_google_accounts() {
    let dir = tempfile::tempdir().unwrap();
    let api = Arc::new(FakeCalendar::default());
    let outcome = poll(
        dir.path(),
        &[DIRECT, COMPOSIO],
        api.clone(),
        Default::default(),
        pool(8),
    )
    .await
    .unwrap();
    assert_eq!(outcome.accounts_polled, 2);
    assert_eq!(outcome.new_events, 2);
    // An account can be read twice in a row: the poll itself, and the throttled
    // look-ahead for unanswered invitations.
    let mut polled = api.listed.lock().unwrap().clone();
    polled.dedup();
    assert_eq!(polled, [DIRECT, COMPOSIO]);
}

#[tokio::test]
async fn one_account_failure_does_not_stop_the_rest() {
    let dir = tempfile::tempdir().unwrap();
    let api = Arc::new(FakeCalendar {
        failing: vec![DIRECT],
        ..Default::default()
    });
    let outcome = poll(
        dir.path(),
        &[DIRECT, COMPOSIO],
        api,
        Default::default(),
        pool(8),
    )
    .await
    .unwrap();
    assert_eq!(outcome.forbidden_accounts, 1);
    assert_eq!(outcome.new_events, 1);
}

struct Tokens;
#[async_trait]
impl GoogleTokens for Tokens {
    async fn access_token(&self, _email: &str) -> Result<String, String> {
        Ok("test".into())
    }
}

/// The real client with no Composio key: Google is mocked, and any call that
/// reaches the Composio mock fails the test.
async fn poll_without_key(entities: &[&str]) -> PollOutcome {
    let mut google = mockito::Server::new_async().await;
    let mut composio = mockito::Server::new_async().await;
    let _events = google
        .mock("GET", "/calendars/primary/events")
        .match_query(mockito::Matcher::Any)
        .with_body(r#"{"items":[]}"#)
        .create_async()
        .await;
    let never = composio
        .mock("POST", mockito::Matcher::Any)
        .expect(0)
        .create_async()
        .await;
    let client = ComposioCalendarClient::with_optional_key(None)
        .with_base_url(composio.url())
        .with_google(GoogleCalendar::new(Arc::new(Tokens)).with_base_url(google.url()));
    let dir = tempfile::tempdir().unwrap();
    let outcome = poll(
        dir.path(),
        entities,
        Arc::new(client),
        Default::default(),
        pool(8),
    )
    .await
    .unwrap();
    never.assert_async().await;
    outcome
}

#[tokio::test]
async fn google_only_setup_needs_no_composio_key() {
    let outcome = poll_without_key(&[DIRECT]).await;
    assert_eq!((outcome.accounts_polled, outcome.errors), (1, 0));
    finish_poll(Ok(outcome), &pool(8), PATIENT, false)
        .await
        .unwrap();
}

#[tokio::test]
async fn missing_composio_key_skips_only_composio_accounts() {
    let outcome = poll_without_key(&[COMPOSIO, "composio-entity-2", DIRECT]).await;
    assert_eq!((outcome.accounts_polled, outcome.errors), (3, 2));
    let err = finish_poll(Ok(outcome), &pool(8), PATIENT, false)
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("2 of 3 calendar accounts failed"), "{err}");
}

// ---- #3651: exit only after the ingests -----------------------------------

#[tokio::test]
async fn poll_once_waits_for_slow_ingest() {
    let dir = tempfile::tempdir().unwrap();
    let reasoner = Arc::new(SlowReasoner {
        delay: Duration::from_millis(300),
        ..Default::default()
    });
    let pool = pool(8);
    let polled = poll(
        dir.path(),
        &[COMPOSIO],
        Arc::new(FakeCalendar::default()),
        reasoner.clone(),
        pool.clone(),
    )
    .await;
    finish_poll(polled, &pool, PATIENT, false).await.unwrap();
    assert_eq!(reasoner.finished.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn undrained_ingest_is_an_error_with_counts() {
    let dir = tempfile::tempdir().unwrap();
    let reasoner = Arc::new(SlowReasoner {
        delay: Duration::from_secs(60),
        ..Default::default()
    });
    let pool = pool(8);
    let polled = poll(
        dir.path(),
        &[COMPOSIO, DIRECT],
        Arc::new(FakeCalendar::default()),
        reasoner,
        pool.clone(),
    )
    .await;
    let err = finish_poll(polled, &pool, Duration::from_millis(100), false)
        .await
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("1 queued, 1 in flight, 0 dropped, 0 failed"),
        "{err}"
    );
}

#[tokio::test]
async fn dropped_or_failed_ingest_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let failing = Arc::new(SlowReasoner {
        fail: true,
        ..Default::default()
    });
    let one = pool(8);
    let polled = poll(
        dir.path(),
        &[COMPOSIO],
        Arc::new(FakeCalendar::default()),
        failing,
        one.clone(),
    )
    .await;
    let err = finish_poll(polled, &one, PATIENT, false)
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("0 dropped, 1 failed"), "{err}");

    // No waiting room and one busy worker: the second account's job is refused.
    let dir = tempfile::tempdir().unwrap();
    let slow = Arc::new(SlowReasoner {
        delay: Duration::from_millis(200),
        ..Default::default()
    });
    let full = pool(0);
    let polled = poll(
        dir.path(),
        &[COMPOSIO, DIRECT],
        Arc::new(FakeCalendar::default()),
        slow,
        full.clone(),
    )
    .await;
    let err = finish_poll(polled, &full, PATIENT, false)
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("1 dropped, 0 failed"), "{err}");
}

#[tokio::test]
async fn one_account_failing_still_drains_the_others() {
    let dir = tempfile::tempdir().unwrap();
    let reasoner = Arc::new(SlowReasoner {
        delay: Duration::from_millis(300),
        ..Default::default()
    });
    let pool = pool(8);
    let polled = poll(
        dir.path(),
        &[DIRECT, COMPOSIO],
        Arc::new(FakeCalendar {
            failing: vec![DIRECT],
            ..Default::default()
        }),
        reasoner.clone(),
        pool.clone(),
    )
    .await;
    let err = finish_poll(polled, &pool, PATIENT, false)
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("1 of 2 calendar accounts failed"), "{err}");
    assert_eq!(reasoner.finished.load(Ordering::SeqCst), 1);

    // A poll that failed outright still drains, then reports its own error.
    let err = finish_poll(Err(anyhow::anyhow!("store offline")), &pool, PATIENT, false)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("store offline"), "{err}");
}

#[tokio::test]
async fn dry_run_does_not_wait() {
    let dir = tempfile::tempdir().unwrap();
    let reasoner = Arc::new(SlowReasoner {
        delay: Duration::from_secs(60),
        ..Default::default()
    });
    let pool = pool(8);
    let polled = poll(
        dir.path(),
        &[COMPOSIO],
        Arc::new(FakeCalendar::default()),
        reasoner,
        pool.clone(),
    )
    .await;
    // The pool is busy on purpose: a dry run must not look at it.
    tokio::time::timeout(
        Duration::from_secs(1),
        finish_poll(polled, &pool, PATIENT, true),
    )
    .await
    .expect("returned without waiting")
    .unwrap();
}
