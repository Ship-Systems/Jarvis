//! Proactive runner: a ~30-min loop that runs every enabled [`ScheduledScan`],
//! de-duplicates + persists each emitted [`ProactiveSignal`], and dispatches
//! the fresh, non-suppressed ones through the existing `ApprovalBroker` as a
//! heads-up notice.
//!
//! Dispatch policy:
//! - `Urgency::High` / `Normal` -> one card, at most five in 24 hours. What
//!   the cap or an outage holds back stays pending for the next pass.
//! - `Urgency::Low` -> persisted only; surfaced later by the #57 daily
//!   `## Relationships` digest section, never as its own card.
//!
//! Suppression (mute / dismiss / snooze read-through) is applied via the
//! injected [`SuppressionCheck`] so the #57 `proactive_user_actions` table can
//! gate dispatch without this crate depending on the Express side.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use augmentagent_approval_discord::ApprovalBroker;
use augmentagent_store::{Email, Store};
use tokio::time::interval;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use crate::call_proposal::{CallProposal, CallProposer};
use crate::scan::{Cadence, ProactiveSignal, ScanCtx, ScheduledScan, Urgency};
use crate::store_ext::{now_ms, ProactiveGateStore, ProactiveStore, StoredSignal};

/// Default tick interval — issue #81 specifies a 30-minute loop.
pub const DEFAULT_TICK: Duration = Duration::from_secs(30 * 60);

/// How long a weekly rule's signal can still be posted after its window.
const WEEKLY_GRACE_MS: i64 = 48 * 60 * 60 * 1000;

/// Read-through suppression hook. Returns `true` if a freshly-built signal
/// should NOT be dispatched. Default impl never suppresses; #57 wires the
/// real one.
pub trait SuppressionCheck: Send + Sync {
    fn is_suppressed(&self, sig: &ProactiveSignal, now_ms: i64) -> bool;
}

/// No-op suppression — used until #57's `proactive_user_actions` is wired.
pub struct NoSuppression;
impl SuppressionCheck for NoSuppression {
    fn is_suppressed(&self, _sig: &ProactiveSignal, _now_ms: i64) -> bool {
        false
    }
}

pub struct ProactiveRunner {
    store: Arc<Store>,
    broker: Arc<dyn ApprovalBroker>,
    wiki_root: std::path::PathBuf,
    scans: Vec<Arc<dyn ScheduledScan>>,
    suppression: Arc<dyn SuppressionCheck>,
    tick: Duration,
    /// #57 — require explicit opt-in (config `proactive_enabled`) before any
    /// card is dispatched. Persistence still happens (so the dashboard /
    /// digest can show signals), but no Discord card until opted in.
    require_opt_in: bool,
    /// #57 — max heads-up cards dispatched per rolling 24h. 0 = unlimited.
    daily_dispatch_cap: i64,
    /// #1553 — optional: turn a pass's dispatched follow-ups into one call
    /// proposal. The proposer only asks the owner; it cannot dial.
    call_proposer: Option<Arc<dyn CallProposer>>,
}

/// Outcome of a single full scan pass — surfaced by the CLI `scan-once`.
#[derive(Debug, Default, Clone)]
pub struct ScanReport {
    pub emitted: usize,
    pub persisted: usize,
    pub dispatched: usize,
    pub suppressed: usize,
    /// #1553 — a call proposal was accepted by the proposer this pass.
    pub call_proposed: bool,
}

impl ProactiveRunner {
    pub fn new(
        store: Arc<Store>,
        broker: Arc<dyn ApprovalBroker>,
        wiki_root: std::path::PathBuf,
        scans: Vec<Arc<dyn ScheduledScan>>,
    ) -> Self {
        Self {
            store,
            broker,
            wiki_root,
            scans,
            suppression: Arc::new(NoSuppression),
            tick: DEFAULT_TICK,
            require_opt_in: true,
            daily_dispatch_cap: 5,
            call_proposer: None,
        }
    }

    /// #1553 — propose a call covering each pass's dispatched follow-ups.
    pub fn with_call_proposer(mut self, proposer: Arc<dyn CallProposer>) -> Self {
        self.call_proposer = Some(proposer);
        self
    }

    /// Override the opt-in requirement (tests / `scan-once --force`).
    pub fn with_opt_in_required(mut self, required: bool) -> Self {
        self.require_opt_in = required;
        self
    }

    /// Override the rolling 24h dispatch cap (0 = unlimited).
    pub fn with_daily_cap(mut self, cap: i64) -> Self {
        self.daily_dispatch_cap = cap;
        self
    }

    pub fn with_suppression(mut self, s: Arc<dyn SuppressionCheck>) -> Self {
        self.suppression = s;
        self
    }

    pub fn with_tick(mut self, t: Duration) -> Self {
        self.tick = t;
        self
    }

    /// Run every rule once. `dispatch = false` (a dry run) writes nothing.
    pub async fn run_once(&self, dispatch: bool) -> ScanReport {
        self.run_at(now_ms(), dispatch).await
    }

    /// [`Self::run_once`] at a given time.
    ///
    /// Two phases (#3671): store what every rule produced, then choose what to
    /// post from everything still waiting. A card held back by the cap, the
    /// opt-in or an outage stays pending and is considered again next pass.
    pub async fn run_at(&self, now: i64, dispatch: bool) -> ScanReport {
        let mut report = ScanReport::default();
        let produced = self.store_pass(now, dispatch, &mut report).await;
        let headlines = if dispatch {
            self.post_pass(now, &produced, &mut report).await
        } else {
            Vec::new()
        };

        // #1553 — one question per pass; the phone service applies quiet
        // hours and rate limits, so a refusal here is routine.
        if let (Some(proposer), Some(proposal)) =
            (&self.call_proposer, CallProposal::from_headlines(&headlines))
        {
            match proposer.propose_call(proposal).await {
                Ok(outcome) => {
                    report.call_proposed = true;
                    info!(deferred = outcome.deferred, "proactive: call proposed");
                }
                Err(e) => debug!("proactive: call not proposed: {e}"),
            }
        }

        info!(
            emitted = report.emitted,
            persisted = report.persisted,
            dispatched = report.dispatched,
            suppressed = report.suppressed,
            "proactive scan pass"
        );
        report
    }

    /// Phase one. Returns the dedup keys the rules produced this pass, and
    /// expires waiting signals that no longer apply.
    async fn store_pass(
        &self,
        now: i64,
        write: bool,
        report: &mut ScanReport,
    ) -> HashSet<String> {
        let mut produced = HashSet::new();
        let mut healthy: Vec<&Arc<dyn ScheduledScan>> = Vec::new();
        for scan in &self.scans {
            let ctx = ScanCtx::new(Arc::clone(&self.store), self.wiki_root.clone(), now);
            let signals = match scan.scan(&ctx).await {
                Ok(s) => s,
                Err(e) => {
                    warn!(scan = scan.id(), "proactive scan failed: {e:#}");
                    continue;
                }
            };
            healthy.push(scan);
            report.emitted += signals.len();
            let window = scan.cadence().dedup_window_ms();
            for sig in signals {
                produced.insert(sig.dedup_key.clone());
                if self.suppression.is_suppressed(&sig, now) {
                    report.suppressed += 1;
                    debug!(scan = scan.id(), "proactive: suppressed");
                    continue;
                }
                if !write {
                    continue;
                }
                let stored = match self.store.repeat_blocked(&sig.dedup_key, now, window) {
                    Ok(true) => {
                        debug!(scan = scan.id(), dedup = %sig.dedup_key, "proactive: posted recently");
                        continue;
                    }
                    Ok(false) => self.store.record_signal(&sig, now),
                    Err(e) => Err(e),
                };
                match stored {
                    Ok(added) => report.persisted += usize::from(added),
                    Err(e) => warn!("proactive store failed: {e:#}"),
                }
            }
        }
        if write {
            self.expire_stale(now, &produced, &healthy);
        }
        produced
    }

    /// A waiting signal its rule no longer produces is out of date. A rule
    /// that failed says nothing about its signals.
    fn expire_stale(
        &self,
        now: i64,
        produced: &HashSet<String>,
        healthy: &[&Arc<dyn ScheduledScan>],
    ) {
        for row in self.pending() {
            let key = &row.signal.dedup_key;
            let gone = !produced.contains(key)
                && !self.in_weekly_grace(&row, now)
                && healthy.iter().any(|scan| scan.owns(key));
            if gone {
                if let Err(e) = self.store.expire_signal(&row.signal.id) {
                    warn!("proactive expire failed: {e:#}");
                }
            }
        }
    }

    /// Weekly rules produce only inside a Sunday window, so their signal can
    /// still be posted for two days after it was stored.
    fn in_weekly_grace(&self, row: &StoredSignal, now: i64) -> bool {
        now - row.created_at_ms <= WEEKLY_GRACE_MS
            && self
                .scans
                .iter()
                .any(|s| s.cadence() == Cadence::Weekly && s.owns(&row.signal.dedup_key))
    }

    fn pending(&self) -> Vec<StoredSignal> {
        self.store.pending_signals().unwrap_or_else(|e| {
            warn!("proactive pending query failed: {e:#}");
            Vec::new()
        })
    }

    /// Phase two: post what still applies, within the opt-in and the rolling
    /// 24-hour cap. Returns the posted headlines.
    async fn post_pass(
        &self,
        now: i64,
        produced: &HashSet<String>,
        report: &mut ScanReport,
    ) -> Vec<String> {
        let mut headlines = Vec::new();
        if self.require_opt_in && !self.store.proactive_opted_in() {
            return headlines;
        }
        if !self.broker.is_available() || !self.broker.can_post_notices() {
            debug!("proactive: no notice surface is available; signals stay pending");
            return headlines;
        }
        let mut budget = if self.daily_dispatch_cap == 0 {
            i64::MAX
        } else {
            // An unreadable count must not lift the cap.
            let used = self
                .store
                .dispatched_since(now - 24 * 60 * 60 * 1000)
                .unwrap_or(self.daily_dispatch_cap);
            self.daily_dispatch_cap - used
        };
        for row in self.pending() {
            if budget <= 0 {
                break;
            }
            let sig = &row.signal;
            let applies = produced.contains(&sig.dedup_key) || self.in_weekly_grace(&row, now);
            // Checked again: the owner may have muted it while it waited.
            if sig.urgency == Urgency::Low || !applies || self.suppression.is_suppressed(sig, now) {
                continue;
            }
            if let Err(e) = self.dispatch(sig).await {
                warn!(id = %sig.id, "proactive dispatch failed, will retry next pass: {e}");
                continue;
            }
            if let Err(e) = self.store.mark_signal_dispatched(&sig.id, now) {
                warn!(id = %sig.id, "proactive: posted but not recorded: {e:#}");
            }
            report.dispatched += 1;
            budget -= 1;
            headlines.push(sig.headline.clone());
        }
        headlines
    }

    async fn dispatch(&self, sig: &ProactiveSignal) -> anyhow::Result<()> {
        let pseudo = Email {
            attachments: Vec::new(),
            to: String::new(),
            cc: String::new(),
            message_id: format!("proactive:{}", sig.dedup_key),
            thread_id: None,
            from: sig.person_slug.clone().unwrap_or_else(|| "proactive".into()),
            subject: sig.headline.clone(),
            body: sig.detail.clone(),
            date: String::new(),
            account_entity_id: None,
            platform: "proactive".into(),
            kind: "proactive_signal".into(),
        };
        let mut reason = sig.detail.clone();
        if let Some(a) = &sig.suggested_action {
            reason.push_str(&format!("\n\nSuggested: {}", a.label));
        }
        // Keyed by row: a retry of this card is one Inbox entry.
        self.broker
            .post_notice_once(&format!("proactive:{}", sig.id), &pseudo, &reason)
            .await
            .map_err(|e| anyhow::anyhow!("broker: {e}"))?;
        Ok(())
    }

    /// 30-min loop. Records the cursor each pass; honors the shutdown token.
    pub async fn run(&self, shutdown: CancellationToken) -> anyhow::Result<()> {
        let mut ticker = interval(self.tick);
        info!(
            tick_secs = self.tick.as_secs(),
            scans = self.scans.len(),
            "proactive runner started"
        );
        loop {
            tokio::select! {
                _ = shutdown.cancelled() => {
                    info!("proactive runner: shutdown");
                    return Ok(());
                }
                _ = ticker.tick() => {
                    self.run_once(true).await;
                    for scan in &self.scans {
                        let _ = self.store.set_scan_last_run(scan.id(), now_ms());
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rules::default_scans;
    use async_trait::async_trait;
    use augmentagent_approval_discord::{ApprovalError, NoopBroker};
    use augmentagent_wiki::WikiLayout;
    use chrono::Utc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct CountingBroker(Arc<AtomicUsize>);
    #[async_trait]
    impl ApprovalBroker for CountingBroker {
        async fn post_approval(
            &self,
            _: &str,
            _: &Email,
            _: &str,
        ) -> Result<(), ApprovalError> {
            Ok(())
        }
        async fn post_flag_notice(
            &self,
            _: &Email,
            _: &str,
        ) -> Result<(), ApprovalError> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    fn seed_wiki() -> (tempfile::TempDir, std::path::PathBuf) {
        let wd = tempfile::tempdir().unwrap();
        let layout = WikiLayout::new(wd.path().to_path_buf());
        layout.bootstrap().unwrap();
        let old = (Utc::now().date_naive() - chrono::Duration::days(120))
            .format("%Y-%m-%d")
            .to_string();
        std::fs::write(
            layout.person_page("jane@x.example.com"),
            format!("---\nname: Jane\ncadence: weekly\nupdated: {old}\n---\n# Jane\n"),
        )
        .unwrap();
        let root = wd.path().to_path_buf();
        (wd, root)
    }

    #[tokio::test]
    async fn run_once_persists_and_dispatches_then_dedups() {
        let (_dbd, store) = crate::testutil::test_store();
        let (_wd, root) = seed_wiki();
        let count = Arc::new(AtomicUsize::new(0));
        let broker: Arc<dyn ApprovalBroker> = Arc::new(CountingBroker(Arc::clone(&count)));
        let runner = ProactiveRunner::new(Arc::clone(&store), broker, root, default_scans())
            .with_opt_in_required(false);

        let r1 = runner.run_once(true).await;
        assert!(r1.persisted >= 1, "stale Jane should persist");
        assert!(r1.dispatched >= 1);
        assert_eq!(count.load(Ordering::SeqCst), r1.dispatched);

        let r2 = runner.run_once(true).await;
        assert_eq!(r2.persisted, 0, "deduped on second pass");
        assert_eq!(r2.dispatched, 0);
    }

    struct MuteAll;
    impl SuppressionCheck for MuteAll {
        fn is_suppressed(&self, _: &ProactiveSignal, _: i64) -> bool {
            true
        }
    }

    #[tokio::test]
    async fn suppression_blocks_persist_and_dispatch() {
        let (_dbd, store) = crate::testutil::test_store();
        let (_wd, root) = seed_wiki();
        let runner = ProactiveRunner::new(store, Arc::new(NoopBroker), root, default_scans())
            .with_suppression(Arc::new(MuteAll));
        let r = runner.run_once(true).await;
        assert!(r.emitted >= 1);
        assert_eq!(r.persisted, 0);
        assert!(r.suppressed >= 1);
    }

    // #1553: dispatched follow-ups may become one call proposal. The runner
    // only asks; the phone service decides delivery and never dials here.
    #[derive(Default)]
    struct SpyProposer(std::sync::Mutex<Vec<crate::call_proposal::CallProposal>>);
    #[async_trait]
    impl crate::call_proposal::CallProposer for SpyProposer {
        async fn propose_call(
            &self,
            proposal: crate::call_proposal::CallProposal,
        ) -> Result<crate::call_proposal::ProposalOutcome, crate::call_proposal::ProposalError> {
            self.0.lock().unwrap().push(proposal);
            Ok(crate::call_proposal::ProposalOutcome { deliver_at_ms: 0, deferred: false })
        }
    }

    #[tokio::test]
    async fn dispatched_signals_become_one_call_proposal() {
        let (_dbd, store) = crate::testutil::test_store();
        let (_wd, root) = seed_wiki();
        let proposer = Arc::new(SpyProposer::default());
        let runner = ProactiveRunner::new(Arc::clone(&store), Arc::new(CountingBroker(Default::default())), root, default_scans())
            .with_opt_in_required(false)
            .with_call_proposer(proposer.clone());
        let r1 = runner.run_once(true).await;
        assert!(r1.dispatched >= 1);
        assert!(r1.call_proposed);
        {
            let proposals = proposer.0.lock().unwrap();
            assert_eq!(proposals.len(), 1);
            assert!(!proposals[0].agenda.is_empty() && proposals[0].agenda.len() <= 5);
            assert!(proposals[0].agenda.iter().any(|item| item.contains("Jane")), "{:?}", proposals[0].agenda);
        }
        // Nothing new dispatched: no new proposal.
        let r2 = runner.run_once(true).await;
        assert!(!r2.call_proposed);
        assert_eq!(proposer.0.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn dry_run_and_unconfigured_runners_never_propose() {
        let (_dbd, store) = crate::testutil::test_store();
        let (_wd, root) = seed_wiki();
        let proposer = Arc::new(SpyProposer::default());
        let runner = ProactiveRunner::new(store, Arc::new(NoopBroker), root, default_scans())
            .with_opt_in_required(false)
            .with_call_proposer(proposer.clone());
        assert!(!runner.run_once(false).await.call_proposed);
        assert!(proposer.0.lock().unwrap().is_empty());
    }

    #[test]
    fn agenda_is_bounded_to_five_single_line_items() {
        let headlines: Vec<String> = (1..=8).map(|n| format!("Item {n}\nsecond line")).collect();
        let proposal = crate::call_proposal::CallProposal::from_headlines(&headlines).unwrap();
        assert_eq!(proposal.agenda.len(), 5);
        assert_eq!(proposal.agenda[0], "Item 1 second line");
        assert_eq!(proposal.reason, "8 follow-ups need your attention");
        assert!(crate::call_proposal::CallProposal::from_headlines(&[]).is_none());
        let blank = vec!["  ".to_string(), "\n\t".to_string()];
        assert!(crate::call_proposal::CallProposal::from_headlines(&blank).is_none());
        let mixed = vec![" ".to_string(), "Real item".to_string()];
        let proposal = crate::call_proposal::CallProposal::from_headlines(&mixed).unwrap();
        assert_eq!(proposal.agenda, vec!["Real item"]);
        assert_eq!(proposal.reason, "A follow-up needs your attention");
    }
}
