//! #2467 — escalate issues that reached their attempt or spend cap, then
//! keep repairing them slowly. Never gives up (2026-12-15).
//!
//! Model-free and run from the worker's sweep tick, so it keeps working while
//! the global model budget is spent. Each stuck episode gets exactly one
//! escalation: an issue comment (reason, what was tried, the last blockers
//! and the calls spent) and one owner notice. No `agent-gave-up` label and no
//! retirement: the issue switches to slow repair and stays queued, one try
//! per round with an exponential backoff capped at a day. The decision is
//! recorded before the comment, so a restart resumes the escalation instead
//! of commenting again; a comment whose reply was lost is looked for by its
//! marker before it is sent again.
//!
//! Progress (a published PR) or an issue edit ends the episode with a fresh
//! count; only then can a later episode escalate again. Workflows the old
//! close-out retired for a cap are reopened once (the label comes off if it
//! is still on). Owner stops hold throughout: `autoship-manual`, an owner
//! pause and a closed issue. Every GitHub read is the one open-issue listing
//! per pass; a pass with nothing due makes no GitHub call at all.
use super::*;
use crate::autoship_workflow::attempt_cap::{self, Caps, GiveUp, GiveUpState};
use crate::autoship_workflow::WorkflowStore;

/// Escalations and slow-repair rounds per pass. Each costs at most a few
/// GitHub writes; the rest wait.
const PER_PASS: usize = 4;
/// Minimum time between passes.
const INTERVAL_MS: i64 = 4 * 60 * 1000;
static LAST_PASS: std::sync::Mutex<i64> = std::sync::Mutex::new(i64::MIN);

/// Reason code the escalation comment records, grouped by `autopr health`.
pub(super) fn reason_code(reason: &str) -> String {
    match reason {
        attempt_cap::ATTEMPTS_REASON => "cap:attempts".into(),
        attempt_cap::CALLS_REASON => "cap:model-calls".into(),
        attempt_cap::DECOMPOSITION_SPENT_REASON => "cap:decomposition".into(),
        other => format!("cap:{}", other.replace(|c: char| !c.is_ascii_alphanumeric() && c != '-', "-")),
    }
}

/// The GitHub side of a pass, so the sequencing is testable without GitHub.
#[async_trait::async_trait]
pub(super) trait Github: Sync {
    async fn issues(&self) -> Option<gh_budget::OpenIssues>;
    /// The stuck episode's one escalation: the issue comment (`None` when a
    /// lost reply already put it on) and the owner notice. Never a label.
    async fn escalate(&self, give_up: &GiveUp, detail: Option<&str>) -> Result<()>;
    async fn comment_recorded(&self, issue: u64, marker: &str) -> Result<bool>;
    async fn unlabel(&self, issue: u64) -> Result<()>;
}

struct Production<'a> {
    root: &'a Path,
    repository: &'a str,
}
#[async_trait::async_trait]
impl Github for Production<'_> {
    async fn issues(&self) -> Option<gh_budget::OpenIssues> {
        gh_budget::OpenIssues::read(self.root, self.repository).await
    }
    async fn escalate(&self, give_up: &GiveUp, detail: Option<&str>) -> Result<()> {
        let reason = reason_code(&give_up.reason);
        if let Some(detail) = detail {
            post_stuck_escalation(self.root, give_up.issue, &reason, true, give_up.pr, detail).await?;
        }
        notify_stuck(give_up.issue, &reason).await;
        Ok(())
    }
    async fn comment_recorded(&self, issue: u64, marker: &str) -> Result<bool> {
        let (ok, raw, _) = run(&gh_bin(), &["issue", "view", &issue.to_string(), "--repo", self.repository, "--json", "comments"], self.root).await?;
        anyhow::ensure!(ok, "escalation comment reconciliation unavailable");
        Ok(raw.contains(marker))
    }
    async fn unlabel(&self, issue: u64) -> Result<()> {
        let (ok, _, error) = run(&gh_bin(), &["issue", "edit", &issue.to_string(), "--repo", self.repository, "--remove-label", GAVE_UP_LABEL], self.root).await?;
        anyhow::ensure!(ok, "removing `{GAVE_UP_LABEL}` from #{issue} failed: {}", truncate(&error, 300));
        Ok(())
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Pass {
    /// Issues whose stuck episode was escalated to the owner this pass.
    pub escalated: Vec<u64>,
    /// Issues that entered (another round of) slow repair this pass.
    pub slow_repair: Vec<u64>,
    /// Issues back in the pool with a fresh count.
    pub cleared: Vec<u64>,
}

/// One pass against `path` with an injected GitHub.
pub(super) async fn pass_with(path: &Path, repository: &str, now: i64, caps: Caps, github: &impl Github) -> Result<Pass> {
    let mut pass = Pass::default();
    let (due, clearable, progressed, retired) = {
        let Some(store) = WorkflowStore::open_read_only(path)? else { return Ok(pass) };
        (
            store.give_ups_due(repository, now, caps)?,
            store.clearable_give_ups(repository)?,
            store.progressed_episodes(repository)?,
            store.retired_for_caps(repository)?,
        )
    };
    if due.is_empty() && clearable.is_empty() && progressed.is_empty() && retired.is_empty() {
        return Ok(pass);
    }
    let mut store = WorkflowStore::open(path)?;
    // Progress ends the episode. Nothing on GitHub changes.
    for workflow in progressed {
        if store.end_episode(&workflow, now)? {
            if let Some(number) = attempt_cap::issue_number(&workflow) {
                info!(issue = number, "stuck episode ended by progress; fresh count");
                pass.cleared.push(number);
            }
        }
    }
    if due.is_empty() && clearable.is_empty() && retired.is_empty() {
        return Ok(pass);
    }
    // One listing serves every half. Without it nothing is decided: a closed,
    // edited or manually routed issue must not be acted on from stale state.
    let Some(issues) = github.issues().await else { return Ok(pass) };
    let held = |number: u64| !issues.is_open(number) || issues.get(number).is_some_and(|row| agent_claims::routed_away(row).is_some());
    for give_up in clearable {
        let number = give_up.issue;
        if !issues.is_open(number) {
            continue;
        }
        let request = issues.request(number);
        let edited = matches!((&give_up.request, &request), (Some(then), Some(now)) if then != now);
        if give_up.request.is_none() {
            if let Some(request) = &request {
                store.note_give_up_request(&give_up.workflow, request)?;
            }
        }
        if !edited {
            continue;
        }
        if issues.get(number).is_some_and(has_gave_up_label) {
            if let Err(error) = github.unlabel(number).await {
                warn!(issue = number, "stuck episode clear deferred: {error:#}");
                continue;
            }
        }
        if store.clear_give_up(&give_up.workflow, "issue_edited", now)? {
            info!(issue = number, "issue edited; stuck episode cleared with a fresh count");
            pass.cleared.push(number);
        }
    }
    // One-time migration: the old close-out retired these for a cap.
    for (workflow, reason) in retired {
        let Some(number) = attempt_cap::issue_number(&workflow) else { continue };
        if held(number) {
            continue;
        }
        if issues.get(number).is_some_and(has_gave_up_label) {
            if let Err(error) = github.unlabel(number).await {
                warn!(issue = number, "reopening the retired workflow deferred: {error:#}");
                continue;
            }
        }
        if store.clear_give_up(&workflow, "never_give_up_reopen", now)? {
            info!(issue = number, %reason, "workflow retired for a cap reopened with a fresh count");
            pass.cleared.push(number);
        }
    }
    for (workflow, reason) in due.into_iter().take(PER_PASS) {
        let Some(number) = attempt_cap::issue_number(&workflow) else { continue };
        // A closed issue is for the closed-target sweep. A manually routed
        // issue is a person's and a CI agent issue is that agent's; their
        // paid claims are already refused.
        if held(number) {
            continue;
        }
        let give_up = store.decide_give_up(&workflow, &reason, issues.request(number).as_deref(), now)?;
        let first = give_up.state != GiveUpState::Escalated;
        if let Err(error) = escalate(&mut store, github, &give_up, caps, now).await {
            warn!(issue = number, "stuck escalation deferred: {error:#}");
            continue;
        }
        if first {
            info!(issue = number, reason = %give_up.reason, "autoship is stuck on the issue; escalated to the owner once");
            pass.escalated.push(number);
        }
        match store.enter_slow_repair(&workflow, now)? {
            Some(next_at) => {
                info!(issue = number, reason = %give_up.reason, next_at, "issue in slow repair; next try after its backoff");
                pass.slow_repair.push(number);
            }
            None => tracing::debug!(issue = number, "slow repair waits for the workflow to drain"),
        }
    }
    Ok(pass)
}

/// Drive one stuck episode's escalation from wherever it stopped.
async fn escalate(store: &mut WorkflowStore, github: &impl Github, give_up: &GiveUp, caps: Caps, now: i64) -> Result<()> {
    match give_up.state {
        GiveUpState::Decided | GiveUpState::Commenting => {
            let detail = attempt_cap::comment_detail(give_up, caps);
            let posted = give_up.state == GiveUpState::Commenting
                && github.comment_recorded(give_up.issue, &attempt_cap::comment_marker(give_up)).await?;
            store.set_give_up_state(&give_up.workflow, GiveUpState::Commenting, now)?;
            github.escalate(give_up, (!posted).then_some(detail.as_str())).await?;
        }
        // The old close-out already commented on these.
        GiveUpState::Commented | GiveUpState::Labelled => {}
        GiveUpState::Escalated | GiveUpState::Retired => return Ok(()),
    }
    store.set_give_up_state(&give_up.workflow, GiveUpState::Escalated, now)
}

/// Run from the worker's sweep tick, at most every [`INTERVAL_MS`].
pub(super) async fn sweep(root: &Path, path: &Path) -> Result<Pass> {
    let now = chrono::Utc::now().timestamp_millis();
    {
        let mut last = LAST_PASS.lock().unwrap_or_else(|e| e.into_inner());
        if now.saturating_sub(*last) < INTERVAL_MS {
            return Ok(Pass::default());
        }
        *last = now;
    }
    let repository = workflow::canonical_repository(root).await?;
    pass_with(path, &repository, now, Caps::configured(), &Production { root, repository: &repository }).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::autoship_workflow::{Binding, NextAction, ResourceCharge, Stage};
    use std::sync::Mutex;

    const CAPS: Caps = Caps { tries: 3, issue_calls: 300, global_calls: 1_500 };
    const HOUR: i64 = 3_600_000;
    /// After `over_spend`'s checkpoint becomes eligible (10 h).
    const T: i64 = 11 * HOUR;

    #[derive(Default)]
    struct Fake {
        rows: Mutex<Vec<serde_json::Value>>,
        comments: Mutex<Vec<(u64, String)>>,
        notices: Mutex<Vec<u64>>,
        unlabels: Mutex<Vec<u64>>,
        lose_reply: std::sync::atomic::AtomicBool,
    }
    impl Fake {
        fn issue_with(&self, number: u64, body: &str, labels: &[&str], open: bool) {
            let labels: Vec<_> = labels.iter().map(|name| serde_json::json!({"name": name})).collect();
            let mut rows = self.rows.lock().unwrap();
            rows.retain(|r| r["number"] != number);
            rows.push(serde_json::json!({"number": number, "state": if open {"OPEN"} else {"CLOSED"}, "title": "Widget", "body": body, "labels": labels}));
        }
        fn issue(&self, number: u64, body: &str, labelled: bool) {
            self.issue_with(number, body, if labelled { &[GAVE_UP_LABEL] } else { &[] }, true);
        }
        fn body(&self, number: u64) -> String {
            self.rows.lock().unwrap().iter().find(|r| r["number"] == number).unwrap()["body"].as_str().unwrap().to_owned()
        }
        fn labelled(&self) -> bool {
            self.rows.lock().unwrap().iter().any(has_gave_up_label)
        }
    }
    #[async_trait::async_trait]
    impl Github for Fake {
        async fn issues(&self) -> Option<gh_budget::OpenIssues> {
            gh_budget::OpenIssues::from_rows(self.rows.lock().unwrap().clone())
        }
        async fn escalate(&self, give_up: &GiveUp, detail: Option<&str>) -> Result<()> {
            if let Some(detail) = detail {
                self.comments.lock().unwrap().push((give_up.issue, stuck_escalation_note(&reason_code(&give_up.reason), detail)));
            }
            if self.lose_reply.swap(false, std::sync::atomic::Ordering::SeqCst) {
                bail!("lost reply");
            }
            self.notices.lock().unwrap().push(give_up.issue);
            Ok(())
        }
        async fn comment_recorded(&self, issue: u64, marker: &str) -> Result<bool> {
            Ok(self.comments.lock().unwrap().iter().any(|(n, body)| *n == issue && body.contains(marker)))
        }
        async fn unlabel(&self, issue: u64) -> Result<()> {
            self.unlabels.lock().unwrap().push(issue);
            let body = self.body(issue);
            self.issue(issue, &body, false);
            Ok(())
        }
    }

    fn over_spend(path: &Path, id: &str, calls: u64) {
        let mut store = WorkflowStore::open(path).unwrap();
        let binding = Binding { head: "a".repeat(40), contract: "contract".into(), evidence_hash: "env".into() };
        store.register(id, "agent-fix/issue-2329", binding, 1).unwrap();
        let lease = store.claim(id, "worker", 2, 1_000).unwrap().unwrap();
        store.register_native_owner(&lease, "/tmp/audit-2329", 2).unwrap();
        store.charge(&lease, "paid", ResourceCharge { model_calls: calls, tokens: 1, wall_ms: 1 }, 2).unwrap();
        let mut cp = store.snapshot(id).unwrap().unwrap().checkpoint;
        cp.stage = Stage::Scope;
        cp.next = NextAction { reason: "own_pr_rescope_exhausted".into(), action: "rescope_wait_fixture".into(), eligible_at_ms: 10 * 3_600_000 };
        store.checkpoint(&lease, &cp, 3).unwrap();
        store.release(&lease, 4).unwrap();
    }
    fn charge_at(path: &Path, id: &str, receipt: &str, calls: u64, at: i64) {
        let mut store = WorkflowStore::open(path).unwrap();
        let lease = store.claim(id, "worker", at, 1_000).unwrap().unwrap();
        store.charge(&lease, receipt, ResourceCharge { model_calls: calls, tokens: 1, wall_ms: 1 }, at).unwrap();
        store.release(&lease, at).unwrap();
    }
    fn stage_at(path: &Path, id: &str, stage: Stage, at: i64) {
        let mut store = WorkflowStore::open(path).unwrap();
        let lease = store.claim(id, "worker", at, 1_000).unwrap().unwrap();
        let mut cp = store.snapshot(id).unwrap().unwrap().checkpoint;
        cp.stage = stage;
        cp.next = NextAction { reason: "fixture".into(), action: "fixture".into(), eligible_at_ms: 0 };
        store.checkpoint(&lease, &cp, at).unwrap();
        store.release(&lease, at).unwrap();
    }

    /// The deploy case (#2329 at 803 calls; #2619 at its attempt cap): one
    /// escalation comment (what was tried, the blockers, the calls) and one
    /// owner notice, no `agent-gave-up` label, no retirement. The issue stays
    /// queued in slow repair; later rounds never escalate again.
    #[tokio::test]
    async fn the_cap_is_reached_then_one_escalation_no_label_and_slow_repair() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("workflow.db");
        let id = "owner/repo#2329";
        over_spend(&path, id, 803);
        let fake = Fake::default();
        fake.issue(2329, "Fix the widget.", false);
        let first = pass_with(&path, "owner/repo", T + 100, CAPS, &fake).await.unwrap();
        assert_eq!((first.escalated.clone(), first.slow_repair.clone()), (vec![2329], vec![2329]));
        for later in [T + 200, T + 300] {
            assert_eq!(pass_with(&path, "owner/repo", later, CAPS, &fake).await.unwrap(), Pass::default());
        }
        {
            let comments = fake.comments.lock().unwrap().clone();
            assert_eq!(comments.len(), 1, "exactly one escalation comment");
            let body = &comments[0].1;
            assert!(body.starts_with(&format!("{STUCK_ESCALATION_MARKER_PREFIX}cap:model-calls -->")), "{body}");
            assert!(body.contains("803 since the last reset") && body.contains("`own_pr_rescope_exhausted`"), "{body}");
            assert!(body.contains("slow repair") && !body.contains("retired"), "{body}");
        }
        assert_eq!(*fake.notices.lock().unwrap(), vec![2329], "one owner notice");
        assert!(!fake.labelled(), "never labelled `agent-gave-up`");
        let store = WorkflowStore::open(&path).unwrap();
        let s = store.snapshot(id).unwrap().unwrap();
        assert_ne!(s.checkpoint.stage, Stage::Retired);
        assert_eq!(store.slow_repair(id).unwrap().unwrap().next_at, T + 100 + HOUR);
        drop(store);
        // The next round spends its share and reaches the cap again: a longer
        // wait, and still no second comment or notice.
        let round = T + 100 + HOUR + 1;
        charge_at(&path, id, "round-2", 100, round);
        let second = pass_with(&path, "owner/repo", round + 1, CAPS, &fake).await.unwrap();
        assert_eq!((second.escalated.clone(), second.slow_repair.clone()), (vec![], vec![2329]));
        assert_eq!(WorkflowStore::open(&path).unwrap().slow_repair(id).unwrap().unwrap().next_at, round + 1 + 2 * HOUR);
        assert_eq!((fake.comments.lock().unwrap().len(), fake.notices.lock().unwrap().len()), (1, 1));
        assert!(!fake.labelled());
    }

    #[tokio::test]
    async fn a_lost_reply_resumes_the_escalation_without_a_second_comment() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("workflow.db");
        over_spend(&path, "owner/repo#7", 300);
        let fake = Fake::default();
        fake.issue(7, "Fix it.", false);
        fake.lose_reply.store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(pass_with(&path, "owner/repo", 100, CAPS, &fake).await.unwrap().escalated.is_empty());
        assert_eq!(pass_with(&path, "owner/repo", 200, CAPS, &fake).await.unwrap().escalated, vec![7]);
        assert_eq!(fake.comments.lock().unwrap().len(), 1);
        assert_eq!(*fake.notices.lock().unwrap(), vec![7]);
        assert!(!fake.labelled());
    }

    /// Progress ends the episode; a later stuck episode escalates once more.
    #[tokio::test]
    async fn progress_resets_the_episode_and_a_new_episode_escalates_again() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("workflow.db");
        let id = "owner/repo#11";
        over_spend(&path, id, 400);
        let fake = Fake::default();
        fake.issue(11, "Fix it.", false);
        assert_eq!(pass_with(&path, "owner/repo", T + 100, CAPS, &fake).await.unwrap().escalated, vec![11]);
        stage_at(&path, id, Stage::Publish, T + 200 + HOUR);
        let progressed = pass_with(&path, "owner/repo", T + 300 + HOUR, CAPS, &fake).await.unwrap();
        assert_eq!(progressed.cleared, vec![11], "a published PR is progress");
        assert!(WorkflowStore::open(&path).unwrap().give_up(id).unwrap().is_none());
        stage_at(&path, id, Stage::Scope, T + 400 + HOUR);
        charge_at(&path, id, "again", 300, T + 400 + HOUR);
        assert_eq!(pass_with(&path, "owner/repo", T + 500 + HOUR, CAPS, &fake).await.unwrap().escalated, vec![11]);
        assert_eq!(fake.comments.lock().unwrap().len(), 2);
    }

    /// An issue edit is an owner's answer: the episode ends with a fresh count.
    #[tokio::test]
    async fn an_issue_edit_clears_the_episode() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("workflow.db");
        let id = "owner/repo#9";
        over_spend(&path, id, 400);
        let fake = Fake::default();
        fake.issue(9, "Fix it.", false);
        assert_eq!(pass_with(&path, "owner/repo", T + 100, CAPS, &fake).await.unwrap().escalated, vec![9]);
        assert_eq!(pass_with(&path, "owner/repo", T + 200, CAPS, &fake).await.unwrap(), Pass::default());
        fake.issue(9, "Fix it, and here is the missing detail.", false);
        let cleared = pass_with(&path, "owner/repo", T + 300, CAPS, &fake).await.unwrap();
        assert_eq!(cleared.cleared, vec![9]);
        assert!(fake.unlabels.lock().unwrap().is_empty());
        let mut store = WorkflowStore::open(&path).unwrap();
        assert!(store.give_up(id).unwrap().is_none() && store.slow_repair(id).unwrap().is_none());
        assert_eq!(store.attempt_usage(id).unwrap().calls, 0, "a fresh count");
        assert!(store.claim_productive(id, "worker", T + 301, 100).unwrap().is_some(), "no backoff left");
        assert_eq!(fake.comments.lock().unwrap().len(), 1);
    }

    /// One-time migration: workflows the old close-out retired for a cap
    /// (2026-12-12..15: #2619, #2296, #2598, #2521, #3472) are reopened with a
    /// fresh budget on the next pass, labelled or not, with or without their
    /// give-up row. Owner stops still hold: `autoship-manual` and a closed
    /// issue are left alone.
    #[tokio::test]
    async fn workflows_retired_for_a_cap_are_reopened_automatically() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("workflow.db");
        let fake = Fake::default();
        for (n, row, labels, open) in [
            (2619, true, vec![], true),
            (2296, true, vec![GAVE_UP_LABEL], true),
            (3472, false, vec![], true),
            (2598, true, vec![MANUAL_ENGINEERING_LABEL], true),
            (2521, true, vec![], false),
        ] {
            let id = format!("owner/repo#{n}");
            over_spend(&path, &id, 10);
            let mut store = WorkflowStore::open(&path).unwrap();
            crate::autoship_workflow::attempt_cap::tests::retire_legacy(&mut store, &id, attempt_cap::ATTEMPTS_REASON, row, 50);
            fake.issue_with(n, "Fix it.", &labels, open);
        }
        let pass = pass_with(&path, "owner/repo", 100, CAPS, &fake).await.unwrap();
        let mut cleared = pass.cleared.clone();
        cleared.sort_unstable();
        assert_eq!(cleared, vec![2296, 2619, 3472]);
        assert_eq!(*fake.unlabels.lock().unwrap(), vec![2296]);
        let mut store = WorkflowStore::open(&path).unwrap();
        for n in [2296, 2619, 3472] {
            let id = format!("owner/repo#{n}");
            let s = store.snapshot(&id).unwrap().unwrap();
            assert_eq!((s.checkpoint.stage, s.checkpoint.next.reason.as_str()), (Stage::Intake, attempt_cap::CLEARED_REASON), "#{n}");
            assert!(store.claim_productive(&id, "worker", 101, 100).unwrap().is_some(), "#{n} is selected again");
        }
        for n in [2598, 2521] {
            assert_eq!(store.snapshot(&format!("owner/repo#{n}")).unwrap().unwrap().checkpoint.stage, Stage::Retired, "#{n}");
        }
        assert!(fake.comments.lock().unwrap().is_empty() && fake.notices.lock().unwrap().is_empty());
        drop(store);
        assert_eq!(pass_with(&path, "owner/repo", 200, CAPS, &fake).await.unwrap(), Pass::default(), "one-time");
    }

    /// With the global budget spent no new paid turn is claimed and a run
    /// holds before selecting work, but merge reconciliation (finalize) still
    /// claims, and the model-free escalation still runs.
    #[tokio::test]
    async fn the_global_budget_exhausted_stops_paid_turns_but_finalize_still_runs() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("workflow.db");
        let now = chrono::Utc::now().timestamp_millis();
        let binding = Binding { head: "a".repeat(40), contract: "contract".into(), evidence_hash: "env".into() };
        let mut store = WorkflowStore::open(&path).unwrap();
        let spender = "owner/repo/pr/5";
        store.register(spender, "owner-branch", binding.clone(), now).unwrap();
        let lease = store.claim(spender, "worker", now, 1_000).unwrap().unwrap();
        let cap = attempt_cap::global_daily_model_calls();
        store.charge(&lease, "paid", ResourceCharge { model_calls: cap - 1, tokens: 1, wall_ms: 1 }, now).unwrap();
        store.release(&lease, now).unwrap();
        let fresh = "owner/repo#6";
        store.register(fresh, "agent-fix/issue-6", binding.clone(), now).unwrap();
        assert!(global_budget_hold(&path, now + 1).unwrap().is_none());
        let lease = store.claim_productive(fresh, "worker", now + 1, 1_000).unwrap().expect("budget left");
        store.charge(&lease, "last", ResourceCharge { model_calls: 1, tokens: 1, wall_ms: 1 }, now + 1).unwrap();
        store.release(&lease, now + 1).unwrap();
        let held = global_budget_hold(&path, now + 2).unwrap().expect("a run holds with the budget spent");
        assert!(held.message.contains("no new paid work"), "{}", held.message);
        assert!(store.claim_productive(fresh, "worker", now + 2, 1_000).unwrap().is_none(), "a paid turn started");
        let finalize = store.claim_reconciliation(fresh, "merge-sweep", now + 2, 1_000).unwrap();
        assert!(finalize.is_some(), "merge reconciliation must keep running");
        store.release(&finalize.unwrap(), now + 2).unwrap();
        // The model-free escalation is not paid work either.
        over_spend(&path, "owner/repo#8", 300);
        let fake = Fake::default();
        fake.issue(8, "Fix it.", false);
        assert_eq!(pass_with(&path, "owner/repo", now + 3, CAPS, &fake).await.unwrap().escalated, vec![8]);
        assert!(global_budget_hold(&path, now + retry_policy_day() + 2).unwrap().is_none(), "the window reopens");
    }
    fn retry_policy_day() -> i64 {
        crate::autoship_workflow::retry_policy::DAY_MS
    }

    #[tokio::test]
    async fn nothing_due_makes_no_github_call() {
        struct Never;
        #[async_trait::async_trait]
        impl Github for Never {
            async fn issues(&self) -> Option<gh_budget::OpenIssues> { panic!("listing with nothing due") }
            async fn escalate(&self, _: &GiveUp, _: Option<&str>) -> Result<()> { unreachable!() }
            async fn comment_recorded(&self, _: u64, _: &str) -> Result<bool> { unreachable!() }
            async fn unlabel(&self, _: u64) -> Result<()> { unreachable!() }
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("workflow.db");
        assert_eq!(pass_with(&path, "owner/repo", 1, CAPS, &Never).await.unwrap(), Pass::default());
        over_spend(&path, "owner/repo#3", 12);
        assert_eq!(pass_with(&path, "owner/repo", 5, CAPS, &Never).await.unwrap(), Pass::default());
    }
}
