//! Durable ingest: a stored job outlives a full queue, an outage and a restart.
use super::*;
use crate::ingest::IngestPoolConfig;
use crate::reasoner::ReasonerOpts;
use async_trait::async_trait;
use augmentagent_store::ingest_jobs::IngestJobState;
use std::path::Path;

type Reply = Box<dyn Fn(usize, &Path) -> anyhow::Result<String> + Send + Sync>;

/// Answers each call from a script and records what it was asked.
struct Scripted {
    reply: Reply,
    delay: Duration,
    prompts: Mutex<Vec<String>>,
    sessions: Mutex<Vec<Option<String>>>,
    systems: Mutex<Vec<String>>,
}

#[async_trait]
impl Reasoner for Scripted {
    async fn call(&self, opts: &ReasonerOpts, msg: &str) -> anyhow::Result<String> {
        let n = {
            let mut prompts = self.prompts.lock().unwrap();
            prompts.push(msg.to_string());
            self.systems
                .lock()
                .unwrap()
                .push(opts.system_prompt.clone());
            self.sessions.lock().unwrap().push(opts.session_id.clone());
            prompts.len()
        };
        tokio::time::sleep(self.delay).await;
        (self.reply)(n, opts.cwd.as_deref().unwrap())
    }
}

impl Scripted {
    fn new(
        delay_ms: u64,
        reply: impl Fn(usize, &Path) -> anyhow::Result<String> + Send + Sync + 'static,
    ) -> Arc<Self> {
        Arc::new(Self {
            reply: Box::new(reply),
            delay: Duration::from_millis(delay_ms),
            prompts: Mutex::default(),
            sessions: Mutex::default(),
            systems: Mutex::default(),
        })
    }

    fn ok() -> Arc<Self> {
        Self::new(0, |_, _| Ok("ingested".into()))
    }

    fn calls(&self) -> usize {
        self.prompts.lock().unwrap().len()
    }
}

fn outage() -> anyhow::Error {
    ReasonerError::Unavailable {
        provider: "test".into(),
        message: "synthetic outage".into(),
    }
    .into()
}

struct Fixture {
    dir: tempfile::TempDir,
    store: Arc<Store>,
    /// What the schema file holds right now.
    schema: Arc<Mutex<String>>,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("wiki/people")).unwrap();
        std::fs::write(dir.path().join("wiki/log.md"), "").unwrap();
        let store = Arc::new(Store::open(dir.path().join("d.db")).unwrap());
        Self {
            dir,
            store,
            schema: Arc::new(Mutex::new("schema-v1".into())),
        }
    }

    /// A pool as a freshly started process would build it.
    fn pool(&self, queue: usize, workers: usize) -> Arc<IngestPool> {
        let pool = Arc::new(IngestPool::new(IngestPoolConfig {
            queue_capacity: queue,
            workers,
            index_rebuild_debounce: Duration::from_millis(1),
        }));
        let schema = Arc::clone(&self.schema);
        pool.set_journal_at(
            Arc::clone(&self.store),
            Arc::new(move |id| Some(format!("{} for {}", schema.lock().unwrap(), id.as_str()))),
            Some(self.handoffs()),
        );
        pool
    }

    fn handoffs(&self) -> std::path::PathBuf {
        self.dir.path().join("handoffs")
    }

    fn submit(&self, pool: &Arc<IngestPool>, r: &Arc<Scripted>, email: Email) {
        self.submit_batch(pool, r, email, Vec::new());
    }

    fn submit_batch(
        &self,
        pool: &Arc<IngestPool>,
        r: &Arc<Scripted>,
        email: Email,
        sources: Vec<String>,
    ) {
        let origin = IngestOrigin {
            sources,
            ..Default::default()
        };
        self.submit_as(pool, r, email, IngestTrigger::Triaged, origin);
    }

    fn submit_as(
        &self,
        pool: &Arc<IngestPool>,
        r: &Arc<Scripted>,
        email: Email,
        trigger: IngestTrigger,
        origin: IngestOrigin,
    ) {
        spawn_ingest_from_on(
            Arc::clone(pool),
            Arc::clone(r),
            self.dir.path().join("wiki"),
            "schema passed by the caller".into(),
            email,
            DecisionKind::Skip,
            Some("why".into()),
            None,
            trigger,
            origin,
        );
    }

    fn states(&self) -> Vec<(String, IngestJobState, i64)> {
        self.store
            .ingest_jobs(99)
            .unwrap()
            .into_iter()
            .map(|r| (r.message_id, r.state, r.attempts))
            .collect()
    }

    /// Make every waiting job due, as if its backoff had passed.
    fn elapse(&self) {
        self.store
            .with_conn(|c| {
                c.execute(
                    "UPDATE ingest_jobs SET next_attempt_at_ms = 0, lease_until_ms = 0",
                    [],
                )
            })
            .unwrap();
    }
}

fn email(id: &str) -> Email {
    Email {
        message_id: id.into(),
        thread_id: None,
        from: "sender@example.com".into(),
        subject: "subject".into(),
        body: "body".into(),
        date: "2026-09-01T00:00:00Z".into(),
        to: String::new(),
        cc: String::new(),
        attachments: Vec::new(),
        account_entity_id: None,
        platform: "gmail".into(),
        kind: "email".into(),
    }
}

async fn idle(pool: &IngestPool) {
    assert!(
        pool.wait_idle(Duration::from_secs(10)).await,
        "{:?}",
        pool.stats()
    );
}

fn quarantine(store: &Store, platform: &str, id: &str) {
    store
        .upsert_message_trust(platform, id, "s", "junk", &[], 1, 1)
        .unwrap();
}

#[tokio::test]
async fn a_successful_job_is_deleted() {
    let f = Fixture::new();
    let (pool, r) = (
        f.pool(8, 1),
        Scripted::new(100, |_, _| Ok("ingested".into())),
    );
    f.submit(&pool, &r, email("m1"));
    assert_eq!(f.states().len(), 1, "persisted before spawn_ingest returns");
    idle(&pool).await;
    assert_eq!((r.calls(), f.states().len()), (1, 0));
}

#[tokio::test]
async fn a_full_queue_defers_jobs_instead_of_dropping_them() {
    let f = Fixture::new();
    let (pool, r) = (f.pool(1, 1), Scripted::new(5, |_, _| Ok("ingested".into())));
    for i in 0..6 {
        f.submit(&pool, &r, email(&format!("m{i}")));
    }
    let stats = pool.stats();
    assert_eq!((stats.dropped, stats.deferred), (0, 4));
    for _ in 0..6 {
        idle(&pool).await;
        replay_once(&pool, &r).unwrap();
    }
    idle(&pool).await;
    assert_eq!((r.calls(), f.states().len()), (6, 0));
}

#[tokio::test]
async fn a_job_interrupted_by_a_restart_is_recovered() {
    let f = Fixture::new();
    let hung = Scripted::new(60_000, |_, _| Ok("never".into()));
    let old = f.pool(8, 1);
    f.submit(&old, &hung, email("m1"));
    f.submit(&old, &hung, email("m2"));
    while hung.calls() == 0 {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    // The old process is gone; its lease has not expired yet.
    let (new, r) = (f.pool(8, 1), Scripted::ok());
    replay_once(&new, &r).unwrap();
    idle(&new).await;
    assert_eq!(
        f.states(),
        [("m1".into(), IngestJobState::Running, 1)],
        "a live lease is respected"
    );
    f.elapse();
    replay_once(&new, &r).unwrap();
    idle(&new).await;
    assert_eq!((r.calls(), f.states().len()), (2, 0));
}

#[tokio::test]
async fn an_outage_keeps_every_job_and_recovery_starts_with_one_probe() {
    let f = Fixture::new();
    let (pool, down) = (f.pool(8, 2), Scripted::new(0, |_, _| Err(outage())));
    f.submit(&pool, &down, email("m0"));
    idle(&pool).await;
    for i in 1..5 {
        f.submit(&pool, &down, email(&format!("m{i}")));
    }
    f.elapse();
    replay_once(&pool, &down).unwrap();
    idle(&pool).await;
    assert_eq!(
        down.calls(),
        1,
        "nothing is sent while the provider is held"
    );
    assert_eq!(
        f.states().iter().map(|s| s.2).sum::<i64>(),
        1,
        "held jobs use no attempts"
    );

    pool.hold.lock().unwrap().until_ms = 0;
    let up = Scripted::new(20, |_, _| Ok("ingested".into()));
    replay_once(&pool, &up).unwrap();
    idle(&pool).await;
    assert_eq!(up.calls(), 1, "one probe, not a burst");
    for _ in 0..4 {
        replay_once(&pool, &up).unwrap();
        idle(&pool).await;
    }
    assert_eq!((up.calls(), f.states().len()), (5, 0));
}

/// The reset belongs to the last provider of a chain that may recover much
/// sooner, and it can be days away. The single probe keeps asking cheap.
#[tokio::test]
async fn a_far_rate_limit_reset_does_not_hold_the_queue_until_then() {
    let f = Fixture::new();
    let reset = chrono::Utc::now() + chrono::Duration::days(7);
    let r = Scripted::new(0, move |_, _| {
        Err(ReasonerError::RateLimited {
            provider: "t".into(),
            message: "x".into(),
            reset_at: Some(reset),
        }
        .into())
    });
    let pool = f.pool(8, 1);
    f.submit(&pool, &r, email("m1"));
    idle(&pool).await;
    let latest = now() + MAX_HOLD_MS;
    let held = pool.hold.lock().unwrap().until_ms;
    assert!(held > now() + 29 * MINUTE_MS && held <= latest, "{held}");
    let next = f.store.ingest_jobs(9).unwrap()[0].next_attempt_at_ms;
    assert!(next > now() + 29 * MINUTE_MS && next <= latest, "{next}");
}

#[test]
fn a_near_rate_limit_reset_is_honoured() {
    let mut hold = Hold::default();
    hold.provider_failed(0, Some(10 * MINUTE_MS));
    assert_eq!(hold.until_ms, 10 * MINUTE_MS);
}

#[tokio::test]
async fn a_job_out_of_attempts_stays_as_a_visible_failed_row() {
    let f = Fixture::new();
    let (pool, r) = (
        f.pool(8, 1),
        Scripted::new(0, |_, _| Err(anyhow::anyhow!("synthetic fault"))),
    );
    f.submit(&pool, &r, email("m1"));
    for _ in 0..MAX_ATTEMPTS + 3 {
        idle(&pool).await;
        f.elapse();
        replay_once(&pool, &r).unwrap();
    }
    idle(&pool).await;
    assert_eq!(r.calls() as i64, MAX_ATTEMPTS);
    assert_eq!(
        f.states(),
        [("m1".into(), IngestJobState::Failed, MAX_ATTEMPTS)]
    );
}

#[test]
fn backoff_grows_and_is_capped_below_the_receipt_retention() {
    let waits: Vec<i64> = (1..=MAX_ATTEMPTS).map(backoff_ms).collect();
    assert!(waits.windows(2).all(|w| w[0] <= w[1]), "{waits:?}");
    assert_eq!(waits[0], 60_000);
    // Each retry refreshes the operation journal, which is swept after 24h.
    assert!(*waits.last().unwrap() < crate::handoff::DEFAULT_RETENTION_HOURS as i64 * 3_600_000);
}

#[tokio::test]
async fn only_masked_text_is_stored() {
    let f = Fixture::new();
    let token = format!("ghp_{}", "Fake0123456789Fake0123456789");
    let mut e = email("m1");
    e.subject = format!("s {token}");
    e.body = format!("b {token}");
    let pool = f.pool(8, 1);
    spawn_ingest_from_on(
        Arc::clone(&pool),
        Scripted::new(100, |_, _| Err(anyhow::anyhow!("x"))),
        f.dir.path().join("wiki"),
        "schema".into(),
        e,
        DecisionKind::Reply,
        Some(format!("r {token}")),
        Some(format!("d {token}")),
        IngestTrigger::Drafted,
        IngestOrigin::default(),
    );
    let stored: String = f
        .store
        .with_conn(|c| c.query_row("SELECT payload FROM ingest_jobs", [], |r| r.get(0)))
        .unwrap();
    assert!(!stored.contains(&token), "{stored}");
    assert_eq!(stored.matches("[REDACTED]").count(), 4, "{stored}");
}

#[tokio::test]
async fn a_sender_quarantined_meanwhile_is_not_ingested() {
    let f = Fixture::new();
    let (pool, down) = (
        f.pool(8, 1),
        Scripted::new(0, |_, _| Err(anyhow::anyhow!("x"))),
    );
    f.submit(&pool, &down, email("m1"));
    let mut batch = email("imessage:c:batch:2");
    batch.platform = "imessage".into();
    f.submit_batch(
        &pool,
        &down,
        batch,
        vec!["imessage:c:1".into(), "imessage:c:2".into()],
    );
    idle(&pool).await;
    quarantine(&f.store, "gmail", "m1");
    quarantine(&f.store, "imessage", "imessage:c:1");
    let r = Scripted::ok();
    for _ in 0..2 {
        f.elapse();
        replay_once(&pool, &r).unwrap();
        idle(&pool).await;
    }
    assert_eq!(r.calls(), 0);
    assert!(
        f.states().iter().all(|s| s.1 == IngestJobState::Withheld),
        "{:?}",
        f.states()
    );
    assert_eq!(f.states().len(), 2);
}

/// Add the workflow's closing log entry for `id`, as the model does.
fn log_entry(wiki: &Path, id: &str) {
    let log = wiki.join("log.md");
    let old = std::fs::read_to_string(&log).unwrap();
    std::fs::write(&log, format!("- **Ingest** source: {id}\n{old}")).unwrap();
}

/// The log names messages, not jobs, and an in-memory run or another command
/// can add an entry for the same message at any time.
#[tokio::test]
async fn a_log_entry_from_outside_a_job_never_completes_it() {
    for killed in [false, true] {
        let f = Fixture::new();
        let first = Scripted::new(if killed { 60_000 } else { 0 }, |_, _| {
            Err(anyhow::anyhow!("cut off"))
        });
        let pool = f.pool(8, 1);
        f.submit(&pool, &first, email("m1"));
        while first.calls() == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        if !killed {
            idle(&pool).await;
        }

        // No journal: this run has no row.
        let memory = Arc::new(IngestPool::new(IngestPoolConfig::default()));
        let logs = Scripted::new(0, |_, wiki| {
            log_entry(wiki, "m1");
            Ok("ingested".into())
        });
        f.submit(&memory, &logs, email("m1"));
        idle(&memory).await;
        assert_eq!(logs.calls(), 1);

        f.elapse();
        let (new, r) = (f.pool(8, 1), Scripted::ok());
        replay_once(&new, &r).unwrap();
        idle(&new).await;
        assert_eq!((r.calls(), f.states().len()), (1, 0), "killed: {killed}");
        let prompts = r.prompts.lock().unwrap();
        let note = prompts[0].split("<earlier_attempt>").nth(1);
        assert!(note.is_some_and(|n| n.contains("log.md")), "{}", prompts[0]);
    }
}

/// Known cost of the rule above: an attempt that fails after its own log
/// entry is repeated, with the note, unless the operation journal proves it.
#[tokio::test]
async fn an_error_after_the_log_entry_is_retried_with_the_note() {
    let f = Fixture::new();
    let r = Scripted::new(0, |n, wiki| {
        if n > 1 {
            return Ok("ingested".into());
        }
        log_entry(wiki, "m1");
        Err(anyhow::anyhow!("died after the last step"))
    });
    let pool = f.pool(8, 1);
    f.submit(&pool, &r, email("m1"));
    idle(&pool).await;
    f.elapse();
    replay_once(&pool, &r).unwrap();
    idle(&pool).await;
    assert_eq!((r.calls(), f.states().len()), (2, 0));
    let prompts = r.prompts.lock().unwrap();
    assert!(!prompts[0].contains("<earlier_attempt>"));
    assert!(prompts[1].contains("<earlier_attempt>") && prompts[1].contains("log.md"));
}

/// `wiki jobs --retry` resets the attempts, not the wiki.
#[tokio::test]
async fn a_failed_job_the_owner_retries_still_gets_the_note() {
    let f = Fixture::new();
    let r = Scripted::new(0, |n, wiki| {
        if n > 1 {
            return Ok("ingested".into());
        }
        std::fs::write(wiki.join("people/p.md"), "---\nkind: person\n---\na fact (m: m1)")?;
        Err(anyhow::anyhow!("cut off"))
    });
    let pool = f.pool(8, 1);
    f.submit(&pool, &r, email("m1"));
    idle(&pool).await;
    f.store
        .with_conn(|c| c.execute("UPDATE ingest_jobs SET state = 'failed'", []))
        .unwrap();
    f.store.retry_failed_ingest_jobs(0).unwrap();
    replay_once(&pool, &r).unwrap();
    idle(&pool).await;
    assert_eq!((r.calls(), f.states().len()), (2, 0));
    assert!(r.prompts.lock().unwrap()[1].contains("people/p.md"));
}

#[tokio::test]
async fn a_job_waits_while_its_schema_is_missing_or_empty() {
    for text in [None, Some(""), Some(" \n")] {
        let f = Fixture::new();
        let pool = Arc::new(IngestPool::new(IngestPoolConfig::default()));
        pool.set_journal(
            Arc::clone(&f.store),
            Arc::new(move |_| text.map(str::to_string)),
        );
        let r = Scripted::ok();
        f.submit(&pool, &r, email("m1"));
        idle(&pool).await;
        assert_eq!(r.calls(), 0, "never run without rules: {text:?}");
        assert_eq!(f.states(), [("m1".into(), IngestJobState::Pending, 1)]);
        f.elapse();
        let new = f.pool(8, 1);
        replay_once(&new, &r).unwrap();
        idle(&new).await;
        assert_eq!((r.calls(), f.states().len()), (1, 0));
    }
}

#[tokio::test]
async fn the_replay_loop_runs_what_a_dead_process_left_and_stops_on_shutdown() {
    let f = Fixture::new();
    let fails = Scripted::new(0, |_, _| Err(anyhow::anyhow!("x")));
    let old = f.pool(8, 1);
    f.submit(&old, &fails, email("m1"));
    idle(&old).await;
    f.elapse();
    let (new, r, stop) = (f.pool(8, 1), Scripted::ok(), CancellationToken::new());
    let daemon = tokio::spawn(replay_ingest_jobs(
        Arc::clone(&new),
        Arc::clone(&r),
        stop.clone(),
    ));
    let done = async {
        while !f.states().is_empty() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(10), done)
        .await
        .expect("the loop runs the stored job");
    assert_eq!(r.calls(), 1);
    stop.cancel();
    tokio::time::timeout(Duration::from_secs(10), daemon)
        .await
        .expect("the loop stops")
        .unwrap()
        .unwrap();
}

#[test]
fn a_large_backlog_is_reported_with_its_oldest_age() {
    let hour = 60 * MINUTE_MS;
    assert_eq!(backlog_warning(None, 5 * hour), None);
    assert_eq!(backlog_warning(Some((BACKLOG_WARN - 1, 0)), 5 * hour), None);
    let line = backlog_warning(Some((BACKLOG_WARN, hour)), 5 * hour + 1).unwrap();
    assert!(
        line.contains(&BACKLOG_WARN.to_string()) && line.contains("4h"),
        "{line}"
    );
}

/// Another job for the same message writes its own log entry between two
/// attempts of this one. That entry says nothing about this job.
#[tokio::test]
async fn another_jobs_log_entry_never_completes_an_unfinished_job() {
    // The other job succeeds, or logs and is then killed without settling.
    for other_is_killed in [false, true] {
        let f = Fixture::new();
        let (pool, fails) = (
            f.pool(8, 1),
            Scripted::new(0, |_, _| Err(anyhow::anyhow!("cut off"))),
        );
        f.submit(&pool, &fails, email("m1"));
        idle(&pool).await;

        let delay = if other_is_killed { 60_000 } else { 0 };
        let other = Scripted::new(delay, |_, wiki| {
            log_entry(wiki, "m1");
            Ok("ingested".into())
        });
        let second = f.pool(8, 1);
        f.submit_as(
            &second,
            &other,
            email("m1"),
            IngestTrigger::Sent,
            IngestOrigin::default(),
        );
        while other.calls() == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        if other_is_killed {
            log_entry(&f.dir.path().join("wiki"), "m1");
        } else {
            idle(&second).await;
        }

        f.elapse();
        let (new, r) = (f.pool(8, 1), Scripted::ok());
        for _ in 0..3 {
            replay_once(&new, &r).unwrap();
            idle(&new).await;
        }
        let triggers = r
            .prompts
            .lock()
            .unwrap()
            .iter()
            .filter(|p| p.contains("trigger: triaged"))
            .count();
        assert_eq!(
            triggers, 1,
            "the unfinished job must run (other killed: {other_is_killed})"
        );
        assert!(f.states().is_empty(), "{:?}", f.states());
    }
}

#[tokio::test]
async fn a_retry_uses_the_current_schema_and_keeps_its_variant() {
    let f = Fixture::new();
    let r = Scripted::new(0, |_, _| Err(anyhow::anyhow!("x")));
    let pool = f.pool(8, 1);
    let origin = IngestOrigin {
        schema: IngestSchema::Meeting,
        ..Default::default()
    };
    f.submit_as(&pool, &r, email("m1"), IngestTrigger::Meeting, origin);
    idle(&pool).await;
    *f.schema.lock().unwrap() = "schema-v2".into();
    f.elapse();
    replay_once(&pool, &r).unwrap();
    idle(&pool).await;
    let systems = r.systems.lock().unwrap();
    assert!(
        systems[0].starts_with("schema-v1 for meeting"),
        "{}",
        systems[0]
    );
    assert!(
        systems[1].starts_with("schema-v2 for meeting"),
        "{}",
        systems[1]
    );
    assert_eq!(IngestSchema::parse("meeting"), Some(IngestSchema::Meeting));
    assert_eq!(IngestSchema::parse("wiki"), Some(IngestSchema::Wiki));
    assert_eq!(IngestSchema::parse("from a newer build"), None);
}

#[tokio::test]
async fn an_older_log_entry_does_not_hide_an_unfinished_job() {
    let f = Fixture::new();
    std::fs::write(
        f.dir.path().join("wiki/log.md"),
        "source: m1\nsource: m12\n",
    )
    .unwrap();
    let r = Scripted::new(0, |n, _| {
        if n == 1 {
            Err(anyhow::anyhow!("x"))
        } else {
            Ok("ingested".into())
        }
    });
    let pool = f.pool(8, 1);
    f.submit(&pool, &r, email("m1"));
    idle(&pool).await;
    f.elapse();
    replay_once(&pool, &r).unwrap();
    idle(&pool).await;
    assert_eq!((r.calls(), f.states().len()), (2, 0));
}

#[tokio::test]
async fn a_partial_ingest_resumes_the_same_turn_and_names_the_cited_pages() {
    let f = Fixture::new();
    let r = Scripted::new(0, |n, wiki| {
        std::fs::write(wiki.join("people/ada.md"), "---\nkind: person\n---\nx-jarvis-message-id: \"m1\"")?;
        std::fs::write(wiki.join("people/bo.md"), "---\nkind: person\n---\nx-jarvis-message-id: \"m12\"")?;
        if n == 1 {
            Err(anyhow::anyhow!("cut off"))
        } else {
            Ok("ingested".into())
        }
    });
    let pool = f.pool(8, 1);
    f.submit(&pool, &r, email("m1"));
    idle(&pool).await;
    f.elapse();
    replay_once(&pool, &r).unwrap();
    idle(&pool).await;
    let prompts = r.prompts.lock().unwrap();
    assert!(!prompts[0].contains("<earlier_attempt>"), "{}", prompts[0]);
    assert!(
        prompts[1].contains("<earlier_attempt>") && prompts[1].contains("people/ada.md"),
        "{}",
        prompts[1]
    );
    assert!(!prompts[1].contains("people/bo.md"), "{}", prompts[1]);
    // One turn id, so the operation journal supplies receipts on the retry.
    let sessions = r.sessions.lock().unwrap();
    assert!(
        sessions[0]
            .as_deref()
            .is_some_and(|s| s.starts_with("wiki-ingest:")),
        "{sessions:?}"
    );
    assert_eq!(sessions[0], sessions[1]);
}

/// Write the operation journal of the turn `session`, one row per status.
fn journal(root: &Path, session: &str, statuses: &[&str]) {
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(root)
        .unwrap();
    let mut opts = ingest_opts("s".into(), root.to_path_buf());
    opts.session_id = Some(session.into());
    let path = crate::handoff::request_path(root, &opts).unwrap();
    let rows: Vec<_> = statuses
        .iter()
        .map(|s| serde_json::json!({"tool": "Edit", "arguments": {}, "status": s, "result": {}}))
        .collect();
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .mode(0o600)
        .open(path)
        .unwrap();
    let state = serde_json::json!({"version": 1, "operations": rows});
    std::io::Write::write_all(&mut file, state.to_string().as_bytes()).unwrap();
}

/// An edit cut off by a restart leaves a `started` row, and the tool bridge
/// then denies every further edit of that turn.
#[tokio::test]
async fn a_retry_after_an_unfinished_edit_gets_a_turn_that_can_write() {
    let f = Fixture::new();
    let r = Scripted::new(0, |n, _| {
        if n == 1 {
            Err(anyhow::anyhow!("killed"))
        } else {
            Ok("ingested".into())
        }
    });
    let pool = f.pool(8, 1);
    f.submit(&pool, &r, email("m1"));
    idle(&pool).await;
    let first = r.sessions.lock().unwrap()[0].clone().unwrap();
    journal(&f.handoffs(), &first, &["completed", "started"]);
    f.elapse();
    replay_once(&pool, &r).unwrap();
    idle(&pool).await;
    let second = r.sessions.lock().unwrap()[1].clone().unwrap();
    assert_ne!(first, second);
    assert!(second.starts_with(&first), "{second}");
    assert_eq!(f.states().len(), 0);
}

/// The model reports refused edits in its reply, so a reply alone does not
/// show that the job finished.
#[tokio::test]
async fn a_reply_over_an_unfinished_edit_is_not_success() {
    let f = Fixture::new();
    let root = f.handoffs();
    let sessions = Arc::new(Mutex::new(Vec::<String>::new()));
    struct LeavesRow(std::path::PathBuf, Arc<Mutex<Vec<String>>>);
    #[async_trait]
    impl Reasoner for LeavesRow {
        async fn call(&self, opts: &ReasonerOpts, _: &str) -> anyhow::Result<String> {
            let id = opts.session_id.clone().unwrap();
            let mut seen = self.1.lock().unwrap();
            if seen.is_empty() {
                journal(&self.0, &id, &["started"]);
            }
            seen.push(id);
            Ok("I could not edit the page".into())
        }
    }
    let r = Arc::new(LeavesRow(root, Arc::clone(&sessions)));
    let pool = f.pool(8, 1);
    spawn_ingest_from_on(
        Arc::clone(&pool),
        Arc::clone(&r),
        f.dir.path().join("wiki"),
        "s".into(),
        email("m1"),
        DecisionKind::Skip,
        None,
        None,
        IngestTrigger::Triaged,
        IngestOrigin::default(),
    );
    idle(&pool).await;
    assert_eq!(f.states(), [("m1".into(), IngestJobState::Pending, 1)]);
    f.elapse();
    replay_once(&pool, &r).unwrap();
    idle(&pool).await;
    assert_eq!((sessions.lock().unwrap().len(), f.states().len()), (2, 0));
}

/// Some edits done, one failed, and no closing line: not finished. The verdict
/// would answer for that turn for good, so the retry gets a new one.
#[test]
fn a_turn_that_ended_with_a_failed_edit_is_not_reused() {
    let f = Fixture::new();
    let root = f.handoffs();
    let reusable = |statuses: &[&str], verdict: bool| {
        let id = format!("t-{}-{verdict}", statuses.join("-"));
        journal(&root, &id, statuses);
        if verdict {
            let mut opts = ingest_opts("s".into(), root.clone());
            opts.session_id = Some(id.clone());
            let path = crate::handoff::request_path(&root, &opts).unwrap();
            crate::handoff_outcome::settle(&path).unwrap();
        }
        turn_id(&id, Some(&root)) == id
    };
    assert!(reusable(&["completed"], true));
    assert!(!reusable(&["completed", "failed"], true));
    // Without a verdict the turn goes on, and a failed edit can be redone.
    assert!(reusable(&["completed", "failed"], false));
    assert!(!reusable(&["started"], false));
    assert_eq!(turn_id("never-ran", Some(&root)), "never-ran");
}

#[tokio::test]
async fn work_that_completed_without_a_summary_counts_as_done() {
    let f = Fixture::new();
    let (pool, r) = (
        f.pool(8, 1),
        Scripted::new(0, |_, _| {
            Err(crate::handoff_outcome::CompletedWithoutSummary { completed: 2 }.into())
        }),
    );
    f.submit(&pool, &r, email("m1"));
    idle(&pool).await;
    assert_eq!((r.calls(), f.states().len()), (1, 0));
}

#[tokio::test]
async fn a_replay_rebuilds_the_same_prompt_and_schema() {
    let f = Fixture::new();
    let r = Scripted::new(0, |n, _| {
        if n == 1 {
            Err(anyhow::anyhow!("x"))
        } else {
            Ok("ingested".into())
        }
    });
    let pool = f.pool(8, 1);
    f.submit(&pool, &r, email("m1"));
    idle(&pool).await;
    f.elapse();
    replay_once(&pool, &r).unwrap();
    idle(&pool).await;
    let prompts = r.prompts.lock().unwrap();
    assert!(prompts[1].starts_with(prompts[0].as_str()), "{prompts:?}");
}

#[test]
fn every_trigger_label_round_trips() {
    for trigger in IngestTrigger::ALL {
        assert_eq!(
            IngestTrigger::from_label(trigger.label()).map(|t| t.label()),
            Some(trigger.label())
        );
    }
    assert!(IngestTrigger::from_label("nope").is_none());
    // #3673 — a stored cold email must keep its limit when it is replayed.
    assert!(matches!(
        IngestTrigger::from_label(IngestTrigger::GmailUpdateOnly.label()),
        Some(IngestTrigger::GmailUpdateOnly)
    ));
}
