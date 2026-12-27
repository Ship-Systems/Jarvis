//! Durable ingest jobs: stored before they are queued, deleted on success.
//!
//! With a journal set ([`IngestPool::set_journal`]) every job is a row in the
//! store's `ingest_jobs` table first, and the pool only holds its id. A full
//! queue, a provider outage or a restart leaves the row waiting, and the
//! daemon's [`replay_ingest_jobs`] loop picks it up. Without a journal
//! (tests, embedders) ingest stays in-memory and best-effort.
//!
//! - **Bounded.** [`MAX_ATTEMPTS`] with growing waits, then a `failed` row the
//!   owner can see and retry. An attempt is counted when it starts, so a job
//!   that kills the process is bounded too.
//! - **No burst.** Replay fills free workers only. A provider-side failure
//!   holds every stored job; afterwards one job probes before the rest run.
//! - **No repeated edits.** A retry reuses its turn id, so the operation
//!   journal supplies receipts and can prove the work complete. A turn cut off
//!   in the middle of an edit can no longer write, so its retry gets a new id,
//!   and no reply counts as done while such an edit is open. Any other retry
//!   runs, and is told which files already cite the message: a mention
//!   in the wiki names the message, not the job, so it proves nothing.
//! - **Current rules.** The trust verdict and the schema are read again on
//!   every attempt; the row holds only the schema's name.

use std::path::Path;

use anyhow::Context as _;
use augmentagent_store::ingest_jobs::{IngestJob, IngestJobState, NewIngestJob};
use augmentagent_store::Store;
use augmentagent_trust::{gate, Purpose};
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use super::*;

pub const MAX_ATTEMPTS: i64 = 10;
/// How often the daemon looks for stored jobs that are due.
const REPLAY_EVERY: Duration = Duration::from_secs(15);
const PURGE_EVERY: Duration = Duration::from_secs(60 * 60);
const BACKLOG_WARN_EVERY: Duration = Duration::from_secs(60 * 60);
const LEASE_MS: i64 = 2 * 60 * 1000;
const LEASE_RENEW: Duration = Duration::from_secs(30);
const MINUTE_MS: i64 = 60 * 1000;
const MAX_HOLD_MS: i64 = 30 * MINUTE_MS;
/// Waiting jobs worth a log line. Nothing is dropped: each one costs a model
/// call sooner or later, so the owner should see the bill coming.
const BACKLOG_WARN: i64 = 100;
const DUE_BATCH: usize = 50;
const MAX_CITED_PAGES: usize = 20;

/// Wait after failed attempt `attempts` (1-based). Stays under the operation
/// journal's 24h retention, so a retry still finds its receipts.
fn backoff_ms(attempts: i64) -> i64 {
    const MINUTES: [i64; 7] = [1, 5, 15, 60, 180, 360, 720];
    let index = usize::try_from(attempts - 1)
        .unwrap_or(0)
        .min(MINUTES.len() - 1);
    MINUTES[index] * MINUTE_MS
}

/// When to ask a rate-limited provider again: its reset, but at most
/// [`MAX_HOLD_MS`] away. A chain reports the reset of its last provider, which
/// can be days off while an earlier one is back in minutes.
fn retry_at(now: i64, reset_ms: Option<i64>) -> i64 {
    reset_ms.unwrap_or(0).min(now + MAX_HOLD_MS)
}

/// The pause after provider-side failures. Lives in memory: a restarted
/// daemon finds out with its first jobs, at most one per worker.
#[derive(Debug, Default)]
pub(super) struct Hold {
    pub(super) until_ms: i64,
    failures: u32,
    probing: bool,
}

impl Hold {
    fn held(&self, now: i64) -> bool {
        self.failures > 0 && (now < self.until_ms || self.probing)
    }

    /// May a job call the provider now? After a hold, only one at a time.
    fn enter(&mut self, now: i64) -> bool {
        if self.held(now) {
            return false;
        }
        self.probing = self.failures > 0;
        true
    }

    fn provider_failed(&mut self, now: i64, reset_ms: Option<i64>) {
        let wait = (MINUTE_MS << self.failures.min(5)).min(MAX_HOLD_MS);
        self.failures += 1;
        self.until_ms = self
            .until_ms
            .max(now + wait)
            .max(retry_at(now, reset_ms));
        self.probing = false;
    }

    fn provider_answered(&mut self) {
        *self = Self::default();
    }
}

/// Which system prompt a job runs with. Stored by name and loaded when the
/// job runs, so a retry after an update follows the current rules.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum IngestSchema {
    /// The wiki schema as it is.
    #[default]
    Wiki,
    /// The wiki schema plus the relevance gate for recorded meetings.
    Meeting,
}

impl IngestSchema {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Wiki => "wiki",
            Self::Meeting => "meeting",
        }
    }

    fn parse(id: &str) -> Option<Self> {
        [Self::Wiki, Self::Meeting]
            .into_iter()
            .find(|s| s.as_str() == id)
    }
}

/// Reads the current text of a schema; `None` when it is not available.
pub type SchemaLoader = Arc<dyn Fn(IngestSchema) -> Option<String> + Send + Sync>;

/// Where jobs are stored and how their schema is read back.
pub(super) struct Journal {
    store: Arc<Store>,
    load_schema: SchemaLoader,
    /// Where the reasoner keeps each turn's operation journal.
    handoffs: Option<PathBuf>,
}

/// What a stored job must remember about where its text came from.
#[derive(Debug, Clone, Default)]
pub struct IngestOrigin {
    /// Message ids behind text built from several messages, so every attempt
    /// can check each one's trust verdict. Empty: the email's own id.
    pub sources: Vec<String>,
    pub schema: IngestSchema,
}

/// What a stored job needs besides its schema and wiki root. Text is masked
/// before it gets here; the callers have already applied the trust gate.
#[derive(Serialize, Deserialize)]
struct Payload {
    email: Email,
    decision: DecisionKind,
    reason: Option<String>,
    draft: Option<String>,
    trigger: String,
    /// Message ids behind a batch, for the trust check. Empty: the email's own.
    sources: Vec<String>,
}

fn now() -> i64 {
    now_ms() as i64
}

impl IngestPool {
    /// Store jobs in `store` from now on, and read their schema with
    /// `load_schema` at every attempt. First call wins.
    pub fn set_journal(&self, store: Arc<Store>, load_schema: SchemaLoader) {
        self.set_journal_at(store, load_schema, crate::handoff::system_root());
    }

    fn set_journal_at(
        &self,
        store: Arc<Store>,
        load_schema: SchemaLoader,
        handoffs: Option<PathBuf>,
    ) {
        let _ = self.journal.set(Journal {
            store,
            load_schema,
            handoffs,
        });
    }

    /// The current text of a stored job's schema.
    fn load_schema(&self, id: &str) -> anyhow::Result<String> {
        let schema = IngestSchema::parse(id)
            .ok_or_else(|| anyhow::anyhow!("unknown ingest schema `{id}`"))?;
        let journal = self.journal.get().context("ingest pool has no journal")?;
        (journal.load_schema)(schema)
            .filter(|text| !text.trim().is_empty())
            .with_context(|| format!("ingest schema `{id}` is missing or empty"))
    }

    fn hold(&self) -> std::sync::MutexGuard<'_, Hold> {
        self.hold.lock().expect("ingest pool hold mutex poisoned")
    }

    /// Give a stored job to the pool. False when it has to wait in the store.
    fn offer<R: Reasoner + 'static>(
        self: &Arc<Self>,
        store: &Arc<Store>,
        reasoner: &Arc<R>,
        job_id: String,
        message_id: String,
    ) -> bool {
        if self.hold().held(now()) {
            return false;
        }
        match self.admit(&message_id) {
            Admission::Admitted => {}
            Admission::Duplicate => return false,
            Admission::Full => {
                self.deferred.fetch_add(1, Ordering::SeqCst);
                return false;
            }
        }
        let (pool, store, reasoner) = (Arc::clone(self), Arc::clone(store), Arc::clone(reasoner));
        tokio::spawn(async move {
            let _worker = Arc::clone(&pool.workers)
                .acquire_owned()
                .await
                .expect("ingest pool semaphore is never closed");
            pool.started();
            if !pool.hold().enter(now()) {
                pool.release(&message_id);
                return;
            }
            let ran = run_stored(&pool, &store, &reasoner, &job_id).await;
            // Whatever happened, this job is no longer the probe.
            pool.hold().probing = false;
            match ran {
                Ok(Some(wiki_root)) => {
                    pool.finished(&message_id);
                    pool.schedule_index_rebuild(wiki_root);
                }
                Ok(None) => pool.release(&message_id),
                Err(e) => {
                    warn!(message_id, "stored wiki ingest could not run: {e:#}");
                    pool.release(&message_id);
                }
            }
        });
        true
    }
}

/// Fire-and-forget ingest of text that is not a single message under the
/// plain wiki schema; `origin` says what it is.
#[allow(clippy::too_many_arguments)]
pub fn spawn_ingest_from<R: Reasoner + 'static>(
    reasoner: Arc<R>,
    wiki_root: PathBuf,
    schema: String,
    email: Email,
    decision: DecisionKind,
    reason: Option<String>,
    draft: Option<String>,
    trigger: IngestTrigger,
    origin: IngestOrigin,
) {
    spawn_ingest_from_on(
        IngestPool::global(),
        reasoner,
        wiki_root,
        schema,
        email,
        decision,
        reason,
        draft,
        trigger,
        origin,
    );
}

/// [`spawn_ingest_from`] on a specific pool.
#[allow(clippy::too_many_arguments)]
pub fn spawn_ingest_from_on<R: Reasoner + 'static>(
    pool: Arc<IngestPool>,
    reasoner: Arc<R>,
    wiki_root: PathBuf,
    schema: String,
    email: Email,
    decision: DecisionKind,
    reason: Option<String>,
    draft: Option<String>,
    trigger: IngestTrigger,
    origin: IngestOrigin,
) {
    let Some(store) = pool.journal.get().map(|j| Arc::clone(&j.store)) else {
        spawn_in_memory(
            pool, reasoner, wiki_root, schema, email, decision, reason, draft, trigger,
        );
        return;
    };
    let mut stored = email.clone();
    stored.subject = mask(&email.subject).into_owned();
    stored.body = mask(&email.body).into_owned();
    let payload = Payload {
        email: stored,
        decision,
        reason: reason.as_deref().map(|r| mask(r).into_owned()),
        draft: draft.as_deref().map(|d| mask(d).into_owned()),
        trigger: trigger.label().to_string(),
        sources: origin.sources,
    };
    match persist(&store, &payload, origin.schema, &wiki_root) {
        Ok(job_id) => {
            pool.offer(&store, &reasoner, job_id, email.message_id);
        }
        Err(e) => {
            // Better one unprotected attempt than none.
            warn!(message_id = %email.message_id, "wiki ingest job not stored, running unprotected: {e:#}");
            spawn_in_memory(
                pool, reasoner, wiki_root, schema, email, decision, reason, draft, trigger,
            );
        }
    }
}

fn persist(
    store: &Store,
    payload: &Payload,
    schema: IngestSchema,
    wiki_root: &Path,
) -> anyhow::Result<String> {
    // Another process, with another cwd, may be the one that runs it.
    let root = std::fs::canonicalize(wiki_root).unwrap_or_else(|_| wiki_root.to_path_buf());
    Ok(store.enqueue_ingest_job(
        &NewIngestJob {
            message_id: &payload.email.message_id,
            platform: &payload.email.platform,
            trigger: &payload.trigger,
            payload: &serde_json::to_string(payload)?,
            schema_id: schema.as_str(),
            wiki_root: &root.to_string_lossy(),
        },
        now(),
    )?)
}

/// Run stored jobs until shutdown: what a full queue deferred, what failed
/// and is due again, and what a previous process left behind.
pub async fn replay_ingest_jobs<R: Reasoner + 'static>(
    pool: Arc<IngestPool>,
    reasoner: Arc<R>,
    shutdown: CancellationToken,
) -> anyhow::Result<()> {
    let mut tick = tokio::time::interval(REPLAY_EVERY);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut purged_at: Option<std::time::Instant> = None;
    let mut warned_at: Option<std::time::Instant> = None;
    loop {
        tokio::select! { _ = shutdown.cancelled() => return Ok(()), _ = tick.tick() => {} }
        if let Err(e) = replay_once(&pool, &reasoner) {
            warn!("stored wiki ingest jobs could not be read: {e:#}");
        }
        if warned_at.is_none_or(|at| at.elapsed() >= BACKLOG_WARN_EVERY) {
            let backlog = pool.journal.get().map(|j| j.store.ingest_backlog());
            if let Some(line) = backlog_warning(backlog.and_then(Result::ok).flatten(), now()) {
                warned_at = Some(std::time::Instant::now());
                warn!("{line} (`augmentagent wiki jobs`)");
            }
        }
        if purged_at.is_none_or(|at| at.elapsed() >= PURGE_EVERY) {
            purged_at = Some(std::time::Instant::now());
            match pool
                .journal
                .get()
                .map(|journal| journal.store.purge_ingest_jobs(now()))
            {
                Some(Ok(n)) if n > 0 => info!(purged = n, "old failed wiki ingest jobs removed"),
                Some(Err(e)) => warn!("wiki ingest job purge failed: {e:#}"),
                _ => {}
            }
        }
    }
}

/// The log line for a large backlog; `backlog` is the waiting count and when
/// the oldest job was stored.
fn backlog_warning(backlog: Option<(i64, i64)>, now: i64) -> Option<String> {
    let (count, oldest) = backlog.filter(|(count, _)| *count >= BACKLOG_WARN)?;
    Some(format!(
        "many wiki ingest jobs wait for a model call: {}",
        waiting_text(count, oldest, now)
    ))
}

/// `12 waiting, oldest 3h`, for logs and reports.
pub fn waiting_text(count: i64, oldest_ms: i64, now_ms: i64) -> String {
    let minutes = (now_ms - oldest_ms).max(0) / MINUTE_MS;
    let age = match minutes {
        0..=59 => format!("{minutes}m"),
        60..=2879 => format!("{}h", minutes / 60),
        _ => format!("{}d", minutes / 1440),
    };
    format!("{count} waiting, oldest {age}")
}

/// Offer due jobs to free workers only, so live messages keep the queue and a
/// backlog drains at the pool's own pace.
fn replay_once<R: Reasoner + 'static>(
    pool: &Arc<IngestPool>,
    reasoner: &Arc<R>,
) -> anyhow::Result<()> {
    let Some(store) = pool.journal.get().map(|j| &j.store) else {
        return Ok(());
    };
    let stats = pool.stats();
    let mut free = pool
        .config
        .workers
        .saturating_sub(stats.queued + stats.in_flight);
    {
        let hold = pool.hold();
        if hold.held(now()) {
            return Ok(());
        }
        if hold.failures > 0 {
            free = free.min(1);
        }
    }
    if free == 0 {
        return Ok(());
    }
    for (job_id, message_id) in store.due_ingest_jobs(now(), DUE_BATCH)? {
        if pool.offer(store, reasoner, job_id, message_id) {
            free -= 1;
            if free == 0 {
                break;
            }
        }
    }
    Ok(())
}

/// Claim, check and run one stored job, then settle its row. `Some(root)` when
/// the model was called, `None` when there was nothing to run.
async fn run_stored<R: Reasoner + 'static>(
    pool: &Arc<IngestPool>,
    store: &Arc<Store>,
    reasoner: &Arc<R>,
    job_id: &str,
) -> anyhow::Result<Option<PathBuf>> {
    let token = uuid::Uuid::new_v4().to_string();
    let Some(job) = store.claim_ingest_job(job_id, &token, now(), LEASE_MS, MAX_ATTEMPTS)? else {
        return Ok(None);
    };
    let wiki_root = PathBuf::from(&job.wiki_root);
    let result = tokio::select! {
        result = attempt(pool, store, reasoner, &job) => result,
        _ = lose_lease(store, job_id, &token) => {
            warn!(message_id = %job.message_id, "wiki ingest stopped: another process took the job over");
            return Ok(None);
        }
    };
    let error = match result {
        Ok(Attempt::Done) => {
            pool.hold().provider_answered();
            store.finish_ingest_job(job_id, &token)?;
            return Ok(Some(wiki_root));
        }
        Ok(Attempt::Withheld) => {
            info!(message_id = %job.message_id, "wiki ingest withheld: the sender is now quarantined");
            store.withhold_ingest_job(job_id, &token, now())?;
            return Ok(None);
        }
        Err(e) => e,
    };
    let reasoner_error = ReasonerError::find_in(&error);
    let reset_ms = match reasoner_error {
        Some(ReasonerError::RateLimited { reset_at, .. }) => {
            reset_at.map(|at| at.timestamp_millis())
        }
        _ => None,
    };
    if reasoner_error.is_some_and(ReasonerError::is_provider_side) {
        pool.hold().provider_failed(now(), reset_ms);
    }
    let next = (now() + backoff_ms(job.attempts)).max(retry_at(now(), reset_ms));
    let state = store.retry_ingest_job(
        job_id,
        &token,
        now(),
        next,
        MAX_ATTEMPTS,
        &format!("{error:#}"),
    )?;
    if state == IngestJobState::Failed {
        warn!(
            message_id = %job.message_id,
            attempts = job.attempts,
            "wiki ingest gave up; the job is kept as failed (`augmentagent wiki jobs`)"
        );
    } else {
        info!(message_id = %job.message_id, attempt = job.attempts, "wiki ingest will be retried");
    }
    Ok(Some(wiki_root))
}

/// The turn id for a job's next attempt: `base`, or the first later one whose
/// turn can still finish. Bounded, because every attempt can use up one.
fn turn_id(base: &str, handoffs: Option<&Path>) -> String {
    let Some(root) = handoffs else {
        return base.to_string();
    };
    std::iter::once(base.to_string())
        .chain((1..=MAX_ATTEMPTS).map(|n| format!("{base}:again-{n}")))
        .find(|id| !crate::handoff::turn_is_stuck(root, id))
        .unwrap_or_else(|| base.to_string())
}

enum Attempt {
    Done,
    Withheld,
}

async fn attempt<R: Reasoner + 'static>(
    pool: &Arc<IngestPool>,
    store: &Arc<Store>,
    reasoner: &Arc<R>,
    job: &IngestJob,
) -> anyhow::Result<Attempt> {
    let mut payload: Payload = serde_json::from_str(&job.payload)?;
    let trigger = IngestTrigger::from_label(&payload.trigger)
        .ok_or_else(|| anyhow::anyhow!("unknown ingest trigger `{}`", payload.trigger))?;
    if !recheck(store, &mut payload) {
        return Ok(Attempt::Withheld);
    }
    let schema = pool.load_schema(&job.schema_id)?;
    let cited = if job.retried {
        let (root, id) = (PathBuf::from(&job.wiki_root), job.message_id.clone());
        tokio::task::spawn_blocking(move || files_citing(&root, &id)).await?
    } else {
        Vec::new()
    };
    let note = (!cited.is_empty()).then(|| {
        format!(
            "\n<earlier_attempt>\nAn earlier attempt at this ingest was cut off. These files already cite this message: {}. Read them first, do not add a fact, citation or log entry that is already there, and complete only what is missing.\n</earlier_attempt>\n",
            cited.join(", ")
        )
    });
    let handoffs = pool.journal.get().and_then(|j| j.handoffs.clone());
    // The creation time keeps a later, separate job with the same text from
    // inheriting this one's receipts.
    let turn = turn_id(
        &format!("wiki-ingest:{}:{}", job.job_id, job.created_at_ms),
        handoffs.as_deref(),
    );
    let run = Run {
        wiki_root: PathBuf::from(&job.wiki_root),
        schema,
        email: payload.email,
        decision: payload.decision,
        reason: payload.reason,
        draft: payload.draft,
        trigger,
        session_id: Some(turn.clone()),
        note,
    };
    match run_ingest(pool, reasoner.as_ref(), run).await {
        // The edits are in the wiki; only the closing line is missing.
        Err(e)
            if e.downcast_ref::<crate::handoff_outcome::CompletedWithoutSummary>()
                .is_some() => {}
        result => result?,
    }
    // Refused edits are only mentioned in the reply, so ask the journal.
    anyhow::ensure!(
        !handoffs.is_some_and(|root| crate::handoff::turn_is_stuck(&root, &turn)),
        "the ingest ended with an unfinished or failed edit"
    );
    Ok(Attempt::Done)
}

/// Everything decided anew before each attempt, because it may have changed
/// since the job was stored. False: the job must not run.
///
/// Today that is the wiki gate, with the verdicts as they are now: false when
/// a source is quarantined. A batch's text is already joined, so one
/// quarantined member withholds all of it.
fn recheck(store: &Store, payload: &mut Payload) -> bool {
    let platform = payload.email.platform.clone();
    if !gate::classified(&platform) {
        return true;
    }
    if !payload.sources.is_empty() {
        return !payload
            .sources
            .iter()
            .any(|id| gate::level_of(store, &platform, id).quarantined());
    }
    let email = &mut payload.email;
    let view = gate::view(
        store,
        &platform,
        &email.message_id,
        &email.body,
        Purpose::WikiWrite,
        None,
    );
    match view.text() {
        Some(text) => {
            email.body = text.to_string();
            true
        }
        None => false,
    }
}

/// Renew the lease until it is lost.
async fn lose_lease(store: &Store, job_id: &str, token: &str) {
    loop {
        tokio::time::sleep(LEASE_RENEW).await;
        // A store error is not a lost lease; the next renewal may succeed.
        if let Ok(false) = store.renew_ingest_lease(job_id, token, now() + LEASE_MS) {
            return;
        }
    }
}

/// Whole-id occurrences of `id`: `m1` is not in `m12`.
fn mentions(text: &str, id: &str) -> i64 {
    if id.is_empty() {
        return 0;
    }
    let part_of_id = |c: char| c.is_alphanumeric() || c == '_' || c == '-';
    text.match_indices(id)
        .filter(|(at, _)| {
            !text[..*at].chars().next_back().is_some_and(part_of_id)
                && !text[at + id.len()..].chars().next().is_some_and(part_of_id)
        })
        .count() as i64
}

/// Wiki-relative paths of pages that already cite `id`, and the log if it
/// does. A hint for the prompt, never proof that a job finished: another job,
/// an in-memory run or a hand edit can cite the same message.
fn files_citing(root: &Path, id: &str) -> Vec<String> {
    let mut found = Vec::new();
    for dir in ["people", "orgs", "threads", "projects", "about"] {
        let Ok(entries) = std::fs::read_dir(root.join(dir)) else {
            continue;
        };
        for path in entries.flatten().map(|e| e.path()) {
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if name.ends_with(".md")
                && std::fs::read_to_string(&path).is_ok_and(|page| mentions(&page, id) > 0)
            {
                found.push(format!("{dir}/{name}"));
            }
        }
    }
    found.sort();
    found.truncate(MAX_CITED_PAGES);
    if std::fs::read_to_string(root.join("log.md")).is_ok_and(|log| mentions(&log, id) > 0) {
        found.push("log.md".into());
    }
    found
}

#[cfg(test)]
#[path = "durable_tests.rs"]
mod tests;
