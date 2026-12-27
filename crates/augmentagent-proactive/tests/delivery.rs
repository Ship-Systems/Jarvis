//! #3671 — which nudges are posted, and when: undelivered cards are retried,
//! the daily cap is shared fairly, and a signal that no longer applies goes
//! away. Scripted rules, an injected clock and a temporary store.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use augmentagent_approval_discord::{ApprovalBroker, ApprovalError, NoopBroker};
use augmentagent_proactive::runner::ProactiveRunner;
use augmentagent_proactive::scan::{
    Cadence, ProactiveSignal, ScanCtx, ScheduledScan, SignalKind, Urgency,
};
use augmentagent_proactive::store_ext::StoredSignal;
use augmentagent_proactive::{ProactiveStore, TableSuppression};
use augmentagent_store::{Email, Store};

const HOUR: i64 = 3_600_000;
const DAY: i64 = 24 * HOUR;
const T0: i64 = 1_800_000_000_000;

/// A rule that reports whatever the test last gave it.
struct Rule {
    id: &'static str,
    cadence: Cadence,
    found: Mutex<Vec<ProactiveSignal>>,
    broken: AtomicBool,
}

impl Rule {
    fn new(id: &'static str, cadence: Cadence) -> Arc<Self> {
        Arc::new(Self {
            id,
            cadence,
            found: Default::default(),
            broken: Default::default(),
        })
    }
    fn finds(&self, signals: Vec<ProactiveSignal>) {
        *self.found.lock().unwrap() = signals;
    }
}

#[async_trait]
impl ScheduledScan for Rule {
    fn id(&self) -> &'static str {
        self.id
    }
    fn cadence(&self) -> Cadence {
        self.cadence
    }
    async fn scan(&self, _: &ScanCtx) -> anyhow::Result<Vec<ProactiveSignal>> {
        anyhow::ensure!(!self.broken.load(Ordering::SeqCst), "rule failed");
        Ok(self.found.lock().unwrap().clone())
    }
}

/// Records posted headlines with their notice key.
#[derive(Default)]
struct Surface {
    down: AtomicBool,
    posts: Mutex<Vec<(String, String)>>,
    tried: Mutex<Vec<String>>,
}

impl Surface {
    /// Headlines posted since the last call.
    fn take(&self) -> Vec<String> {
        std::mem::take(&mut *self.posts.lock().unwrap())
            .into_iter()
            .map(|(headline, _)| headline)
            .collect()
    }
}

#[async_trait]
impl ApprovalBroker for Surface {
    async fn post_approval(&self, _: &str, _: &Email, _: &str) -> Result<(), ApprovalError> {
        Ok(())
    }
    async fn post_flag_notice(&self, _: &Email, _: &str) -> Result<(), ApprovalError> {
        panic!("a nudge is retried, so it must use post_notice_once")
    }
    async fn post_notice_once(
        &self,
        key: &str,
        email: &Email,
        reason: &str,
    ) -> Result<(), ApprovalError> {
        self.tried.lock().unwrap().push(key.into());
        if self.down.load(Ordering::SeqCst) {
            return Err(ApprovalError::Discord("offline".into()));
        }
        self.posts
            .lock()
            .unwrap()
            .push((format!("{}: {reason}", email.subject), key.into()));
        Ok(())
    }
}

struct Rig {
    _dir: tempfile::TempDir,
    store: Arc<Store>,
    surface: Arc<Surface>,
    runner: ProactiveRunner,
}

fn rig(rules: &[Arc<Rule>]) -> Rig {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(Store::open(dir.path().join("agent.db")).unwrap());
    let surface = Arc::new(Surface::default());
    let runner = runner(&store, surface.clone(), rules);
    Rig {
        _dir: dir,
        store,
        surface,
        runner,
    }
}

fn runner(
    store: &Arc<Store>,
    broker: Arc<dyn ApprovalBroker>,
    rules: &[Arc<Rule>],
) -> ProactiveRunner {
    ProactiveRunner::new(
        store.clone(),
        broker,
        std::env::temp_dir(),
        rules
            .iter()
            .map(|r| r.clone() as Arc<dyn ScheduledScan>)
            .collect(),
    )
    .with_suppression(Arc::new(TableSuppression::new(store.clone())))
    .with_opt_in_required(false)
}

impl Rig {
    async fn pass(&self, at: i64) -> Vec<String> {
        self.runner.run_at(at, true).await;
        self.surface.take()
    }
    /// Every stored row, hidden ones included.
    fn all(&self) -> Vec<(String, String)> {
        self.store
            .with_conn(|c| {
                c.prepare("SELECT headline, status FROM proactive_signals ORDER BY rowid")?
                    .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                    .collect()
            })
            .unwrap()
    }
    fn listed(&self, at: i64) -> Vec<StoredSignal> {
        self.store.list_signals(50, at, false).unwrap()
    }
}

fn overdue(person: &str) -> ProactiveSignal {
    signal("stale_contact", person, Urgency::Normal)
}

fn signal(rule: &str, person: &str, urgency: Urgency) -> ProactiveSignal {
    ProactiveSignal::new(
        SignalKind::StaleContact,
        urgency,
        person,
        "overdue",
        format!("{rule}:{person}"),
    )
    .with_person(person)
}

fn people(n: std::ops::RangeInclusive<usize>) -> Vec<ProactiveSignal> {
    n.map(|i| overdue(&format!("p{i}"))).collect()
}

#[tokio::test]
async fn signal_blocked_by_the_cap_is_posted_when_budget_returns() {
    let rule = Rule::new("stale_contact", Cadence::Daily);
    let r = rig(&[rule.clone()]);
    rule.finds(people(1..=6));
    assert_eq!(r.pass(T0).await.len(), 5);
    assert!(r.pass(T0 + HOUR).await.is_empty(), "the cap holds");
    rule.finds(vec![overdue("p6")]);
    // Not 23 hours after it was stored: as soon as the cap allows.
    assert_eq!(r.pass(T0 + DAY + 1).await, ["p6: overdue"]);
}

#[tokio::test]
async fn eight_overdue_people_are_all_posted_within_two_days() {
    let rule = Rule::new("stale_contact", Cadence::Daily);
    let r = rig(&[rule.clone()]);
    rule.finds(people(1..=8));
    let mut posted = Vec::new();
    // The daemon's own cadence: every 30 minutes for two days.
    for tick in 0..96 {
        posted.extend(r.pass(T0 + tick * HOUR / 2 + 1).await);
    }
    for i in 1..=8 {
        let headline = format!("p{i}: overdue");
        assert!(posted.contains(&headline), "{headline} in {posted:?}");
    }
    assert_eq!(posted.len(), 10, "five a day");
}

#[tokio::test]
async fn failed_post_is_retried() {
    let rule = Rule::new("stale_contact", Cadence::Daily);
    let r = rig(&[rule.clone()]);
    rule.finds(vec![overdue("robin")]);
    r.surface.down.store(true, Ordering::SeqCst);
    assert!(r.pass(T0).await.is_empty());
    assert_eq!(r.all()[0].1, "pending");
    r.surface.down.store(false, Ordering::SeqCst);
    assert_eq!(r.pass(T0 + HOUR / 2).await, ["robin: overdue"]);
    // Both tries carried one key, so the Inbox has one entry.
    let tried = r.surface.tried.lock().unwrap().clone();
    assert_eq!(tried.len(), 2);
    assert_eq!(tried[0], tried[1]);
}

#[tokio::test]
async fn late_post_is_not_repeated_within_its_window() {
    let rule = Rule::new("stale_contact", Cadence::Daily);
    let r = rig(&[rule.clone()]);
    rule.finds(vec![overdue("robin")]);
    r.surface.down.store(true, Ordering::SeqCst);
    r.pass(T0).await;
    r.surface.down.store(false, Ordering::SeqCst);
    let late = T0 + 3 * DAY;
    assert_eq!(r.pass(late).await.len(), 1);
    assert!(r.pass(late + HOUR).await.is_empty());
    assert!(r.pass(late + 22 * HOUR).await.is_empty());
    assert_eq!(r.pass(late + DAY + 1).await.len(), 1, "due again after its window");
}

#[tokio::test]
async fn weekly_digest_blocked_on_sunday_is_posted_later() {
    let daily = Rule::new("stale_contact", Cadence::Daily);
    let weekly = Rule::new("drifting_digest", Cadence::Weekly);
    let r = rig(&[daily.clone(), weekly.clone()]);
    daily.finds(people(1..=5));
    assert_eq!(r.pass(T0).await.len(), 5);
    let digest = signal("drifting_digest", "2027-02", Urgency::Normal);
    weekly.finds(vec![digest.clone()]);
    assert!(r.pass(T0 + HOUR).await.is_empty());
    // Its Sunday window closed, and everyone else is up to date.
    weekly.finds(vec![]);
    daily.finds(vec![]);
    assert_eq!(r.pass(T0 + DAY + 1).await, ["2027-02: overdue"]);

    // Never posted: it waits 48 hours, then goes.
    let r = rig(&[weekly.clone()]);
    weekly.finds(vec![digest]);
    r.surface.down.store(true, Ordering::SeqCst);
    r.pass(T0).await;
    weekly.finds(vec![]);
    r.pass(T0 + 48 * HOUR).await;
    assert_eq!(r.all()[0].1, "pending");
    r.surface.down.store(false, Ordering::SeqCst);
    assert!(r.pass(T0 + 48 * HOUR + 1).await.is_empty());
    assert_eq!(r.all()[0].1, "expired");
}

#[tokio::test]
async fn reused_row_is_posted_with_current_text() {
    let rule = Rule::new("stale_contact", Cadence::Daily);
    let r = rig(&[rule.clone()]);
    r.surface.down.store(true, Ordering::SeqCst);
    rule.finds(vec![overdue("robin")]);
    r.pass(T0).await;
    let mut now = overdue("robin");
    now.headline = "Robin".into();
    now.detail = "overdue by 12 days".into();
    now.urgency = Urgency::High;
    rule.finds(vec![now]);
    r.surface.down.store(false, Ordering::SeqCst);
    assert_eq!(r.pass(T0 + DAY).await, ["Robin: overdue by 12 days"]);
    assert_eq!(r.all().len(), 1, "one row, updated");
    assert_eq!(r.listed(T0 + DAY)[0].signal.urgency, Urgency::High);
}

#[tokio::test]
async fn never_posted_comes_first_then_urgency_then_age() {
    let rule = Rule::new("stale_contact", Cadence::Daily);
    let r = rig(&[rule.clone()]);
    rule.finds(vec![overdue("seen")]);
    assert_eq!(r.pass(T0).await.len(), 1);
    r.surface.down.store(true, Ordering::SeqCst);
    let mut seen = overdue("seen");
    seen.urgency = Urgency::High;
    rule.finds(vec![seen.clone(), overdue("older")]);
    r.pass(T0 + DAY).await;
    let urgent = signal("stale_contact", "urgent", Urgency::High);
    let low = signal("stale_contact", "low", Urgency::Low);
    rule.finds(vec![seen, overdue("older"), overdue("newer"), urgent, low]);
    r.surface.down.store(false, Ordering::SeqCst);
    let order: Vec<String> = r.pass(T0 + DAY + HOUR).await;
    let names: Vec<&str> = order.iter().map(|h| h.split(':').next().unwrap()).collect();
    assert_eq!(names, ["urgent", "older", "newer", "seen"], "low is never a card");
}

#[tokio::test]
async fn dry_run_stores_nothing() {
    let rule = Rule::new("stale_contact", Cadence::Daily);
    let r = rig(&[rule.clone()]);
    rule.finds(vec![overdue("robin")]);
    let report = r.runner.run_at(T0, false).await;
    assert_eq!((report.emitted, report.persisted, report.dispatched), (1, 0, 0));
    assert!(r.all().is_empty());
    // Nor does it expire what is there.
    r.surface.down.store(true, Ordering::SeqCst);
    r.pass(T0).await;
    rule.finds(vec![]);
    r.runner.run_at(T0 + DAY, false).await;
    assert_eq!(r.all()[0].1, "pending");
}

#[tokio::test]
async fn signal_that_no_longer_applies_expires() {
    let rule = Rule::new("stale_contact", Cadence::Daily);
    let other = Rule::new("event_reminder", Cadence::Daily);
    let r = rig(&[rule.clone(), other.clone()]);
    r.surface.down.store(true, Ordering::SeqCst);
    let low = signal("stale_contact", "quiet", Urgency::Low);
    rule.finds(vec![overdue("robin"), low]);
    other.finds(vec![signal("event_reminder", "party", Urgency::Normal)]);
    r.pass(T0).await;
    assert_eq!(r.listed(T0).len(), 3);

    // The owner called Robin; the other rule is broken, so nothing is known.
    rule.finds(vec![]);
    other.broken.store(true, Ordering::SeqCst);
    r.surface.down.store(false, Ordering::SeqCst);
    assert!(r.pass(T0 + HOUR).await.is_empty(), "not posted");
    let listed: Vec<String> = r
        .listed(T0 + HOUR)
        .into_iter()
        .map(|s| s.signal.headline)
        .collect();
    assert_eq!(listed, ["party"], "not listed");
    let with_terminal = r.store.list_signals(50, T0 + HOUR, true).unwrap();
    assert_eq!(with_terminal.len(), 1, "nor in the CLI list");

    // It does not block the next one.
    rule.finds(vec![overdue("robin")]);
    assert_eq!(r.pass(T0 + 2 * HOUR).await, ["robin: overdue"]);
}

#[tokio::test]
async fn a_snoozed_signal_returns_once_and_retires_its_old_row() {
    let rule = Rule::new("stale_contact", Cadence::Daily);
    let r = rig(&[rule.clone()]);
    rule.finds(vec![overdue("robin")]);
    r.pass(T0).await;
    let id = r.listed(T0)[0].signal.id.clone();
    r.store.snooze_signal(&id, T0, 2).unwrap();
    assert!(r.pass(T0 + DAY + HOUR).await.is_empty());
    assert_eq!(r.pass(T0 + 2 * DAY + HOUR).await, ["robin: overdue"]);
    let statuses: Vec<String> = r.all().into_iter().map(|(_, s)| s).collect();
    assert_eq!(statuses, ["dismissed", "dispatched"]);
}

#[tokio::test]
async fn muted_signals_are_neither_stored_nor_posted() {
    use augmentagent_proactive::suppress::{ProactiveActionsStore, UserAction};
    let rule = Rule::new("stale_contact", Cadence::Daily);
    let r = rig(&[rule.clone()]);
    r.surface.down.store(true, Ordering::SeqCst);
    rule.finds(vec![overdue("robin")]);
    r.pass(T0).await;
    // Muted while its card was still waiting.
    r.store
        .record_user_action(UserAction::MutePerson, "robin", None)
        .unwrap();
    r.store
        .record_user_action(UserAction::MutePerson, "casey", None)
        .unwrap();
    rule.finds(vec![overdue("robin"), overdue("casey")]);
    r.surface.down.store(false, Ordering::SeqCst);
    assert!(r.pass(T0 + HOUR).await.is_empty());
    assert_eq!(r.all().len(), 1);
}

#[tokio::test]
async fn nothing_is_posted_without_a_surface_or_opt_in() {
    let rule = Rule::new("stale_contact", Cadence::Daily);
    let r = rig(&[rule.clone()]);
    rule.finds(vec![overdue("robin")]);
    let silent = runner(&r.store, Arc::new(NoopBroker), &[rule.clone()]);
    let report = silent.run_at(T0, true).await;
    assert_eq!((report.persisted, report.dispatched), (1, 0));
    let not_opted_in =
        runner(&r.store, r.surface.clone(), &[rule.clone()]).with_opt_in_required(true);
    not_opted_in.run_at(T0 + 1, true).await;
    assert!(r.surface.take().is_empty());
    assert_eq!(r.all(), [("robin".to_string(), "pending".to_string())]);
    // Once it can be posted, it is.
    assert_eq!(r.pass(T0 + HOUR).await.len(), 1);
}
