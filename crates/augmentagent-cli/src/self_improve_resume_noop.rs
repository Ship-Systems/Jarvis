//! A resume pass that changes nothing must not come straight back.
//!
//! PR #3564 (issue #3519) was resumed every ~30 s for hours: its workflow had
//! reached its `--until pr` milestone (`await_checks / pr_milestone_reached /
//! await_merge_authorization`), so the productive claim refused it, the run
//! returned a held report the loop dropped without a word, and nothing moved
//! the workflow's schedule. The finish-first ranking handed it out again on
//! the next tick, ahead of everything else.
use super::*;

/// Where the resume lane's no-op backoff lives: next to the workflow store.
pub(super) fn path_for(workflow_db: &Path) -> PathBuf {
    workflow_db.with_file_name("autopr-resume-noop-backoff.json")
}

/// Why resume has nothing to do on this issue's workflow right now.
pub(super) fn hold(_state: &Path, _repository: &str, _issue: u64, _now: i64) -> Option<String> {
    None
}

/// Drop own-PR candidates whose workflow waits on something resume cannot
/// provide, or that are inside a no-op backoff.
pub(super) fn retain_resumable(_state: &Path, _adopted: &mut Vec<adoption::AdoptedPr>, _now: i64) {}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Outcome {
    /// Not a resume pass.
    Ignored,
    /// The resume did paid work; any backoff is cleared.
    Progress,
    /// The resume did nothing; it is not handed out again before `until_ms`.
    NoOp { count: u32, until_ms: i64 },
}

/// Record a resume pass's outcome against its issue's workflow.
pub(super) fn settle(_state: &Path, _repository: &str, _issue: u64, _report: &RunReport, _now: i64) -> Outcome {
    Outcome::Ignored
}
