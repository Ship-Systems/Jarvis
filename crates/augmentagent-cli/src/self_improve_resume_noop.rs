//! A resume pass that changes nothing must not come straight back.
//!
//! PR #3564 (issue #3519) was resumed every ~30 s for hours: its workflow had
//! reached its `--until pr` milestone (`await_checks / pr_milestone_reached /
//! await_merge_authorization`), so the productive claim refused it, the run
//! returned a held report the loop dropped without a word, and nothing moved
//! the workflow's schedule. The finish-first ranking handed it out again on
//! the next tick, ahead of everything else.
//!
//! Two defenses: selection skips a workflow that waits on something resume
//! cannot provide ([`WorkflowStore::productive_wait`]), and any resume pass
//! that does no paid work backs its issue off (30 min doubling to 6 h). The
//! backoff is the resume lane's own record, not the workflow's `eligible_at`,
//! which also gates the merge sweep: an `--until` upgrade to merge must be
//! able to merge at once. It resets when the workflow's bound head, its
//! progress or its `--until` milestone changes, and on paid progress.
use super::*;
use crate::autoship_workflow::{Snapshot, WorkflowStore};
use std::collections::BTreeMap;

const BASE_MS: i64 = 30 * 60 * 1000;
const MAX_MS: i64 = 6 * 60 * 60 * 1000;

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct Entry {
    count: u32,
    until_ms: i64,
    fingerprint: String,
    reason: String,
}

#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
struct State {
    issues: BTreeMap<u64, Entry>,
}

/// Where the resume lane's no-op backoff lives: next to the workflow store.
pub(super) fn path_for(workflow_db: &Path) -> PathBuf {
    workflow_db.with_file_name("autopr-resume-noop-backoff.json")
}

/// Unreadable or corrupt state is empty: the backoff only ever withholds work.
fn load(path: &Path) -> State {
    std::fs::read(path).ok().and_then(|bytes| serde_json::from_slice(&bytes).ok()).unwrap_or_default()
}

/// Read-modify-write under a sibling flock (the lanes are separate processes).
fn update<T>(path: &Path, edit: impl FnOnce(&mut State) -> T) -> Result<T> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let lock = std::fs::OpenOptions::new().create(true).truncate(false).write(true)
        .open(path.with_extension("lock"))?;
    // SAFETY: `lock` owns the fd; flock neither reads nor writes it.
    let rc = unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) };
    anyhow::ensure!(rc == 0, "resume backoff lock failed");
    let mut state = load(path);
    let out = edit(&mut state);
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, serde_json::to_vec(&state)?)?;
    std::fs::rename(&tmp, path)?;
    Ok(out)
}

/// The issue workflow's state as far as a no-op is concerned: anything that
/// makes a new resume worth trying changes it.
fn fingerprint(store: &WorkflowStore, id: &str, snapshot: Option<&Snapshot>) -> String {
    let until = store.command_request(id).ok().flatten().map(|request| format!("{:?}", request.until));
    match snapshot {
        Some(s) => format!("{}|{}|{}", s.checkpoint.binding.head, s.progress_at_ms, until.unwrap_or_default()),
        None => "no-workflow".into(),
    }
}

fn observe(state: &Path, repository: &str, issue: u64) -> Option<(WorkflowStore, String, Option<Snapshot>)> {
    let store = WorkflowStore::open_read_only(state).ok().flatten()?;
    let id = crate::autoship_workflow::workflow_id(repository, issue).ok()?;
    let snapshot = store.snapshot(&id).ok().flatten();
    Some((store, id, snapshot))
}

fn backed_off(state: &Path, store: &WorkflowStore, id: &str, snapshot: Option<&Snapshot>, issue: u64, now: i64) -> Option<String> {
    let entry = load(&path_for(state)).issues.get(&issue).cloned()?;
    (entry.until_ms > now && entry.fingerprint == fingerprint(store, id, snapshot)).then(|| {
        format!("no-op resume backoff #{} until {} ({})", entry.count, at(entry.until_ms), entry.reason)
    })
}

fn at(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms).map(|at| at.format("%Y-%m-%dT%H:%M:%SZ").to_string()).unwrap_or_default()
}

/// Why resume has nothing to do on this issue's workflow right now.
pub(super) fn hold(state: &Path, repository: &str, issue: u64, now: i64) -> Option<String> {
    let (store, id, snapshot) = observe(state, repository, issue)?;
    if snapshot.is_some() {
        if let Ok(Some(why)) = store.productive_wait(&id) {
            return Some(format!("workflow awaits {why}; resume cannot provide it"));
        }
    }
    backed_off(state, &store, &id, snapshot.as_ref(), issue, now)
}

/// Drop own-PR candidates whose workflow waits on something resume cannot
/// provide, or that are inside a no-op backoff.
pub(super) fn retain_resumable(state: &Path, adopted: &mut Vec<adoption::AdoptedPr>, now: i64) {
    let Some(store) = WorkflowStore::open_read_only(state).ok().flatten() else { return };
    adopted.retain(|candidate| {
        let why = store.resolve_pr(&candidate.repository, candidate.pr).ok().flatten()
            .and_then(|id| store.productive_wait(&id).ok().flatten())
            .map(|why| format!("workflow awaits {why}; resume cannot provide it"))
            .or_else(|| candidate.source_issue.and_then(|issue| {
                let id = crate::autoship_workflow::workflow_id(&candidate.repository, issue).ok()?;
                let snapshot = store.snapshot(&id).ok().flatten();
                backed_off(state, &store, &id, snapshot.as_ref(), issue, now)
            }));
        if let Some(why) = &why {
            tracing::debug!(pr = candidate.pr, issue = ?candidate.source_issue, %why, "skip: resume has nothing to do");
        }
        why.is_none()
    });
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Outcome {
    /// Not a resume pass.
    Ignored,
    /// The resume did paid work; any backoff is cleared.
    Progress,
    /// The resume did nothing; it is not handed out again before `until_ms`.
    NoOp { count: u32, until_ms: i64 },
}

/// Record a resume pass's outcome against its issue's workflow and log it.
pub(super) fn settle(state: &Path, repository: &str, issue: u64, report: &RunReport, now: i64) -> Outcome {
    let (outcome, line) = record(state, repository, issue, report, now);
    match (&outcome, line) {
        (Outcome::Ignored, Some(line)) => warn!(issue, "{line}"),
        (_, Some(line)) => info!(issue, "{line}"),
        (_, None) => {}
    }
    outcome
}

/// The outcome and the line [`settle`] logs for it, so tests need no
/// process-global subscriber.
pub(super) fn record(state: &Path, repository: &str, issue: u64, report: &RunReport, now: i64) -> (Outcome, Option<String>) {
    if !report.resumed || issue == 0 {
        return (Outcome::Ignored, None);
    }
    let path = path_for(state);
    if report.billed {
        if let Err(error) = update(&path, |s| s.issues.remove(&issue)) {
            warn!(issue, "resume backoff not cleared: {error:#}");
        }
        return (Outcome::Progress, Some(format!("resume outcome: progress on issue #{issue}; backoff cleared: {}", report.message)));
    }
    let print = observe(state, repository, issue)
        .map_or_else(|| "no-workflow".to_string(), |(store, id, snapshot)| fingerprint(&store, &id, snapshot.as_ref()));
    let reason = truncate(&report.message, 300);
    let entry = update(&path, |s| {
        let entry = s.issues.entry(issue).or_default();
        if entry.fingerprint != print {
            *entry = Entry { fingerprint: print, ..Entry::default() };
        }
        entry.count = entry.count.saturating_add(1);
        let wait = BASE_MS.saturating_mul(1_i64 << (entry.count - 1).min(16)).min(MAX_MS);
        entry.until_ms = now.saturating_add(wait);
        entry.reason = reason.clone();
        entry.clone()
    });
    match entry {
        Ok(entry) => (Outcome::NoOp { count: entry.count, until_ms: entry.until_ms },
            Some(format!("resume outcome: no-op on issue #{issue} ({reason}); backoff #{} until {} before it is resumed again",
                entry.count, at(entry.until_ms)))),
        Err(error) => (Outcome::Ignored, Some(format!("resume outcome: no-op on issue #{issue} ({reason}); backoff not recorded: {error:#}"))),
    }
}
