//! PR #3564 / issue #3519: a workflow at its `--until pr` milestone was
//! resumed every tick for hours, silently, while the merge sweep reported it
//! busy. These pin the selection filter, the no-op backoff and its reset.
use super::*;
use crate::autoship_workflow::{
    submission::{Milestone, Request, Target},
    Binding, Stage, WorkflowStore,
};

const REPO: &str = "nolanmak/jarvis";
const ISSUE: u64 = 3519;
const PR: u64 = 3564;
const BRANCH: &str = "agent-fix/issue-3519";
const T0: i64 = 1_797_330_000_000;
const MIN: i64 = 60_000;

fn head(c: char) -> String {
    c.to_string().repeat(40)
}

/// The live #3519 row: PR published, independently approved, stopped for
/// the owner at `await_checks / pr_milestone_reached / await_merge_authorization`
/// with `eligible_at` 0. `until` None is an ordinary (label-picked) workflow.
fn fixture(path: &Path, until: Option<Milestone>) -> String {
    let mut store = WorkflowStore::open(path).unwrap();
    let id = match until {
        Some(until) => store.submit_authorized("fixture", "github:nolanmak",
            &Request { repository: REPO.into(), target: Target::Issue(ISSUE), provider: None, until }, 1)
            .unwrap().workflow,
        None => crate::autoship_workflow::workflow_id(REPO, ISSUE).unwrap(),
    };
    store.register(&id, BRANCH, Binding { head: head('f'), contract: "plan".into(), evidence_hash: "evidence".into() }, 1).unwrap();
    let lease = store.claim(&id, "fixture", 2, 10_000).unwrap().unwrap();
    store.attach_pr_in_repo(&lease, REPO, PR, 2).unwrap();
    let mut checkpoint = store.snapshot(&id).unwrap().unwrap().checkpoint;
    checkpoint.stage = Stage::AwaitChecks;
    checkpoint.next.reason = "pr_milestone_reached".into();
    checkpoint.next.action = "await_merge_authorization".into();
    checkpoint.next.eligible_at_ms = 0;
    store.checkpoint(&lease, &checkpoint, 3).unwrap();
    store.release(&lease, 4).unwrap();
    id
}

/// Move the workflow's bound head, as a real reverification would.
fn rebind(path: &Path, id: &str, to: &str, now: i64) {
    let mut store = WorkflowStore::open(path).unwrap();
    let lease = store.claim(id, "fixture", now, 10_000).unwrap().unwrap();
    let mut checkpoint = store.snapshot(id).unwrap().unwrap().checkpoint;
    checkpoint.binding.head = to.into();
    store.checkpoint(&lease, &checkpoint, now).unwrap();
    store.release(&lease, now).unwrap();
}

fn candidate() -> adoption::AdoptedPr {
    adoption::AdoptedPr {
        repository: REPO.into(), pr: PR, source_issue: Some(ISSUE), branch: BRANCH.into(),
        // update-branch merged main into the PR twice: GitHub's head moved on.
        head: head('b'), base: "main".into(), author: "nolanmak".into(),
        title: "Fixture".into(), body: "Fixture".into(), dependency: adoption::Dependency::Main,
    }
}

fn resumed(mut report: RunReport) -> RunReport {
    report.resumed = true;
    report
}

fn noop() -> RunReport {
    resumed(RunReport::held(format!("PR #{PR}: durable workflow is leased or deferred")))
}

#[derive(Clone, Default)]
struct Buffer(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
impl std::io::Write for Buffer {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn logged<T>(run: impl FnOnce() -> T) -> (T, String) {
    let buffer = Buffer::default();
    let writer = buffer.clone();
    let subscriber = tracing_subscriber::fmt().with_ansi(false).with_max_level(tracing::Level::INFO)
        .with_writer(move || writer.clone()).finish();
    let out = tracing::subscriber::with_default(subscriber, run);
    let text = String::from_utf8(buffer.0.lock().unwrap().clone()).unwrap();
    (out, text)
}

#[test]
fn pr_milestone_workflow_is_not_handed_back_to_resume_every_tick() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("workflow.db");
    let id = fixture(&path, Some(Milestone::Pr));

    let mut store = WorkflowStore::open(&path).unwrap();
    assert_eq!(store.productive_wait(&id).unwrap(), Some("pr_milestone_reached"));
    // The wait mirrors the claim gate: resume could never have claimed it.
    assert!(store.claim_productive(&id, "resume", T0, 10_000).unwrap().is_none());
    drop(store);

    for tick in 0..10 {
        let now = T0 + tick * 30_000;
        let mut adopted = vec![candidate()];
        resume_noop::retain_resumable(&path, &mut adopted, now);
        assert!(adopted.is_empty(), "tick {tick}: the PR lane handed out a workflow awaiting merge authorization");
        let why = resume_noop::hold(&path, REPO, ISSUE, now).expect("the issue picker selected it for the PR lane");
        assert!(why.contains("pr_milestone_reached"), "{why}");
    }
}

#[test]
fn ordinary_await_checks_workflow_stays_resumable() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("workflow.db");
    let id = fixture(&path, None);
    assert_eq!(WorkflowStore::open(&path).unwrap().productive_wait(&id).unwrap(), None);
    let mut adopted = vec![candidate()];
    resume_noop::retain_resumable(&path, &mut adopted, T0);
    assert_eq!(adopted.len(), 1, "a workflow resume can advance was filtered out");
    assert_eq!(resume_noop::hold(&path, REPO, ISSUE, T0), None);
}

#[test]
fn owner_pause_is_a_dependency_resume_cannot_provide() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("workflow.db");
    let id = fixture(&path, None);
    WorkflowStore::open(&path).unwrap().set_owner_pause(&id, "github:nolanmak", 0, true, 5).unwrap();
    assert_eq!(WorkflowStore::open(&path).unwrap().productive_wait(&id).unwrap(), Some("owner_paused"));
    let mut adopted = vec![candidate()];
    resume_noop::retain_resumable(&path, &mut adopted, T0);
    assert!(adopted.is_empty());
}

#[test]
fn until_upgrade_to_merge_hands_the_reached_milestone_to_the_merge_sweep() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("workflow.db");
    let id = fixture(&path, Some(Milestone::Pr));
    let mut store = WorkflowStore::open(&path).unwrap();
    assert!(store.claim_reconciliation(&id, "sweep", T0, 10_000).unwrap().is_none(),
        "until=pr: the owner has not authorized a merge");
    let snapshot = store.snapshot(&id).unwrap().unwrap();
    let why = workflow::sweep_decline_reason(Some(&snapshot), T0);
    assert!(!why.contains("busy"), "nobody holds the lease, yet the sweep logged it busy: {why}");
    drop(store);
    // A resume no-op backoff must never gate the sweep after an upgrade.
    resume_noop::settle(&path, REPO, ISSUE, &noop(), T0);

    // The `--until` upgrade rewrites the command's milestone.
    rusqlite::Connection::open(&path).unwrap()
        .execute("UPDATE command_job SET until_milestone=?2 WHERE workflow=?1",
            rusqlite::params![id, serde_json::to_string(&Milestone::Merged).unwrap()]).unwrap();
    let mut store = WorkflowStore::open(&path).unwrap();
    assert_eq!(store.productive_wait(&id).unwrap(), Some("merge_reconciliation"),
        "still not resume's work: merging an approved PR is the sweep's");
    assert!(store.claim_reconciliation(&id, "sweep", T0 + MIN, 10_000).unwrap().is_some(),
        "the upgraded workflow is eligible for the merge sweep at once");
}

#[test]
fn held_sweep_lease_is_still_reported_busy() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("workflow.db");
    let id = fixture(&path, None);
    let mut store = WorkflowStore::open(&path).unwrap();
    store.claim(&id, "worker", T0, 10_000).unwrap().unwrap();
    let snapshot = store.snapshot(&id).unwrap().unwrap();
    assert!(workflow::sweep_decline_reason(Some(&snapshot), T0 + 1).contains("busy"));
}

#[test]
fn noop_resume_logs_its_outcome_and_backs_off_exponentially_to_a_cap() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("workflow.db");
    fixture(&path, None);

    let (outcome, log) = logged(|| resume_noop::settle(&path, REPO, ISSUE, &noop(), T0));
    assert_eq!(outcome, resume_noop::Outcome::NoOp { count: 1, until_ms: T0 + 30 * MIN });
    assert!(log.contains("resume outcome") && log.contains("no-op") && log.contains("durable workflow is leased or deferred")
        && log.contains("issue=3519"), "no outcome line with a reason: {log}");

    assert!(resume_noop::hold(&path, REPO, ISSUE, T0 + MIN).is_some_and(|why| why.contains("backoff")));
    let mut adopted = vec![candidate()];
    resume_noop::retain_resumable(&path, &mut adopted, T0 + MIN);
    assert!(adopted.is_empty(), "the PR lane re-resumed inside the backoff");
    assert_eq!(resume_noop::hold(&path, REPO, ISSUE, T0 + 30 * MIN), None, "the backoff ends");

    let mut now = T0;
    let mut waits = Vec::new();
    for _ in 0..7 {
        now += 7 * 60 * MIN;
        let resume_noop::Outcome::NoOp { until_ms, .. } = resume_noop::settle(&path, REPO, ISSUE, &noop(), now) else { panic!() };
        waits.push((until_ms - now) / MIN);
    }
    assert_eq!(waits, vec![60, 120, 240, 360, 360, 360, 360], "30 min doubling, capped at 6 h");
}

#[test]
fn head_change_or_progress_resets_the_backoff() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("workflow.db");
    let id = fixture(&path, None);
    for step in 0..3 {
        resume_noop::settle(&path, REPO, ISSUE, &noop(), T0 + step);
    }
    assert!(resume_noop::hold(&path, REPO, ISSUE, T0 + 10).is_some());

    // A new bound head is new work: due at once, and its backoff starts over.
    rebind(&path, &id, &head('c'), T0 + 20);
    assert_eq!(resume_noop::hold(&path, REPO, ISSUE, T0 + 21), None, "a head change did not reset the backoff");
    assert_eq!(resume_noop::settle(&path, REPO, ISSUE, &noop(), T0 + 22),
        resume_noop::Outcome::NoOp { count: 1, until_ms: T0 + 22 + 30 * MIN });

    // Paid work is progress: the backoff is cleared.
    let (outcome, log) = logged(|| resume_noop::settle(&path, REPO, ISSUE, &resumed(RunReport::built("PR #3564: revised".into())), T0 + 23));
    assert_eq!(outcome, resume_noop::Outcome::Progress);
    assert!(log.contains("resume outcome") && log.contains("progress"), "{log}");
    assert_eq!(resume_noop::hold(&path, REPO, ISSUE, T0 + 24), None);
    assert_eq!(resume_noop::settle(&path, REPO, ISSUE, &noop(), T0 + 25),
        resume_noop::Outcome::NoOp { count: 1, until_ms: T0 + 25 + 30 * MIN });

    // An issue-lane turn is not a resume pass.
    assert_eq!(resume_noop::settle(&path, REPO, ISSUE, &RunReport::held("issue lane".into()), T0 + 26),
        resume_noop::Outcome::Ignored);
}

#[test]
fn every_selection_and_outcome_site_uses_the_resume_filter() {
    let src = include_str!("self_improve.rs");
    let body = |start: &str| {
        let at = src.find(start).expect(start);
        &src[at..at + src[at..].find("\n}\n").expect("fn end")]
    };
    assert!(body("async fn find_resumable_draft(").contains("resume_noop::retain_resumable("),
        "the PR lane must skip dependency waits and no-op backoffs");
    assert!(body("async fn pick_issue(repo_root: &Path").contains("resume_noop::hold("),
        "the issue picker must not route a waiting workflow to the PR lane");
    let looped = &src[src.find("let completed_day = utc_day_of((self.clock)());").expect("loop")..];
    let looped = &looped[..looped.find("#[cfg(test)]").unwrap()];
    assert!(looped.contains("resume_noop::settle("), "resume outcomes are not recorded");
    assert!(looped.contains("auto-PR held"), "held turns still end the tick silently");
    let sweep = include_str!("self_improve_workflow.rs");
    assert!(sweep.contains("merge sweep lease declined: {}\", sweep_decline_reason(") ,
        "the sweep still calls every refused claim busy");
}
