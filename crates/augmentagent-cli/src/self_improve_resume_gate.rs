//! #3280 — one resume LGTM per head, and a red required check means repair.
//!
//! A sitting draft whose required check failed was re-reviewed every resume
//! tick (PR #3268: a QA pass and a fresh "Auto-resume: LGTM" comment every
//! ~15 minutes) while the merge sweep skipped it as not green. Nothing ever
//! repaired the check. This module records the head (and the `main`) each
//! resume LGTM covered, and the heads parked red, so selection and the resume
//! itself can tell "already approved, waiting on CI" from "needs work".
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use tracing::warn;

/// The branch-protection contexts a merge waits on.
pub(super) const REQUIRED_CHECKS: [&str; 4] = ["privacy", "node-release", "targeted", "gitleaks"];

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Marker {
    /// The PR head the last resume LGTM approved, if any.
    #[serde(default)]
    pub lgtm_head: String,
    /// `origin/main` when that LGTM was recorded.
    #[serde(default)]
    pub lgtm_main: String,
    /// A head parked because its required check is red and no repair input
    /// was available. Its single park comment is already posted.
    #[serde(default)]
    pub parked_red_head: String,
}

/// What draft selection and the resume do with a draft's current head.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Decision {
    /// Resume normally (review, revise, publish).
    Resume,
    /// A required check is red on this head: repair, do not re-review.
    Repair,
    /// This head was already approved against this `main`: nothing to do.
    SkipApproved,
    /// This red head was already parked with its one comment.
    SkipParked,
}

pub(super) fn decide(marker: Option<&Marker>, head: &str, main: &str, red: bool) -> Decision {
    let marker = marker.filter(|_| !head.is_empty());
    if red {
        if marker.is_some_and(|m| m.parked_red_head == head) {
            return Decision::SkipParked;
        }
        return Decision::Repair;
    }
    if marker.is_some_and(|m| m.lgtm_head == head && !main.is_empty() && m.lgtm_main == main) {
        return Decision::SkipApproved;
    }
    Decision::Resume
}

/// Does a `statusCheckRollup` show a required check failed on this head?
pub(super) fn required_check_failed(rollup: &serde_json::Value) -> bool {
    rollup.as_array().is_some_and(|rows| {
        rows.iter().any(|row| {
            let name = row.get("name").or_else(|| row.get("context")).and_then(|v| v.as_str()).unwrap_or("");
            let outcome = row
                .get("conclusion")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .or_else(|| row.get("state").and_then(|v| v.as_str()))
                .unwrap_or("")
                .to_ascii_uppercase();
            REQUIRED_CHECKS.contains(&name)
                && matches!(outcome.as_str(), "FAILURE" | "TIMED_OUT" | "STARTUP_FAILURE" | "ACTION_REQUIRED" | "ERROR")
        })
    })
}

fn path() -> PathBuf {
    if let Ok(p) = std::env::var("AUGMENTAGENT_AUTOPR_RESUME_GATE_FILE") {
        if !p.trim().is_empty() {
            return PathBuf::from(p);
        }
    }
    augmentagent_channel_core::state_dir::state_dir_or(".").join("autopr-resume-gate.json")
}

fn read(path: &Path) -> BTreeMap<String, Marker> {
    std::fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

fn update_at(path: &Path, pr: u64, change: impl FnOnce(&mut Marker)) {
    let mut map = read(path);
    change(map.entry(pr.to_string()).or_default());
    let tmp = path.with_extension("json.tmp");
    let written = serde_json::to_vec_pretty(&map)
        .map_err(anyhow::Error::from)
        .and_then(|bytes| {
            if let Some(dir) = path.parent() {
                std::fs::create_dir_all(dir)?;
            }
            std::fs::write(&tmp, bytes)?;
            std::fs::rename(&tmp, path)?;
            Ok(())
        });
    if let Err(error) = written {
        warn!(pr, path = %path.display(), "cannot record resume gate marker: {error:#}");
    }
}

pub(super) fn get_at(path: &Path, pr: u64) -> Option<Marker> {
    read(path).remove(&pr.to_string())
}
pub(super) fn record_lgtm_at(path: &Path, pr: u64, head: &str, main: &str) {
    update_at(path, pr, |m| {
        m.lgtm_head = head.to_owned();
        m.lgtm_main = main.to_owned();
    });
}
pub(super) fn record_parked_at(path: &Path, pr: u64, head: &str) {
    update_at(path, pr, |m| m.parked_red_head = head.to_owned());
}

pub(super) fn get(pr: u64) -> Option<Marker> {
    get_at(&path(), pr)
}
pub(super) fn record_lgtm(pr: u64, head: &str, main: &str) {
    record_lgtm_at(&path(), pr, head, main)
}
pub(super) fn record_parked(pr: u64, head: &str) {
    record_parked_at(&path(), pr, head)
}

/// Decision for one inventory row (`headRefOid`, `statusCheckRollup`).
pub(super) fn decide_row(pr: u64, row: &serde_json::Value, main: &str) -> Decision {
    let head = row.get("headRefOid").and_then(|v| v.as_str()).unwrap_or("");
    let red = row.get("statusCheckRollup").is_some_and(required_check_failed);
    decide(get(pr).as_ref(), head, main, red)
}

/// The local `origin/main` (worktrees share the clone's refs).
pub(super) async fn local_main(root: &Path) -> String {
    match super::run("git", &["rev-parse", "--verify", "--quiet", "refs/remotes/origin/main^{commit}"], root).await {
        Ok((true, out, _)) => out.trim().to_owned(),
        _ => String::new(),
    }
}

/// The PR's current head and its inventory-shaped row, from one `gh` read.
pub(super) async fn pr_row(root: &Path, pr: u64) -> Option<serde_json::Value> {
    let gh = super::gh_bin();
    match super::run(&gh, &["pr", "view", &pr.to_string(), "--json", "headRefOid,statusCheckRollup"], root).await {
        Ok((true, out, _)) => serde_json::from_str(&out).ok(),
        _ => None,
    }
}

/// How the resume treats its bound head's hosted checks once the existing
/// CI-repair preparation produced no repair input.
pub(super) enum Red {
    /// No required check is red on the PR's head: review as usual.
    Green,
    /// Repair the red check with the hosted diagnosis.
    Repair(super::ci_repair::RepairInput),
    /// Red, but no diagnosis to repair from: park the PR's `head` once.
    Park { head: String },
}

/// Has the resume already posted its LGTM note for this head?
pub(super) fn lgtm_posted(marker: Option<&Marker>, head: &str) -> bool {
    marker.is_some_and(|m| !head.is_empty() && m.lgtm_head == head)
}

/// The routing behind [`red_repair`], from a fresh PR row and the hosted
/// diagnosis of the PR's head.
///
/// PR #3383: a red head is not made green by merging the moved `main` into
/// it. The resume does that merge locally before review, so its bound head
/// differs from the PR's red head. Calling that a new candidate let QA approve
/// it and post "Auto-resume: LGTM" before any CI ran on it, every tick. While
/// the PR's current head (read after integration) is red, the bound head that
/// descends from it inherits the red: repair it, or park the PR's head once.
pub(super) fn route_red(
    row: Option<&serde_json::Value>,
    bound_head: &str,
    observation: Option<&super::ci_repair::Observation>,
) -> Red {
    let Some(row) = row else { return Red::Green };
    let published = row.get("headRefOid").and_then(|v| v.as_str()).unwrap_or("");
    if published.is_empty() || !row.get("statusCheckRollup").is_some_and(required_check_failed) {
        return Red::Green;
    }
    match observation {
        Some(observation) if observation.head == published && !observation.failures.is_empty() => {
            // The diagnosis is of the PR's head; the repair round runs on the
            // bound head (that head, plus any `main` merged into it).
            let mut input = super::ci_repair::unpaired_input(observation);
            input.head = bound_head.to_owned();
            Red::Repair(input)
        }
        _ => Red::Park { head: published.to_owned() },
    }
}

/// `row` must be read after integration (see [`route_red`]): a head this
/// resume already published (a checkpointed push or a conflict resolution)
/// is then the PR's head, pending CI, and is reviewed normally.
pub(super) async fn red_repair(worktree: &Path, pr: u64, bound_head: &str, row: Option<&serde_json::Value>) -> Red {
    let red = row.is_some_and(|row| row.get("statusCheckRollup").is_some_and(required_check_failed));
    let observation = if red { super::failed_ci_findings(worktree, pr).await.ok() } else { None };
    route_red(row, bound_head, observation.as_ref())
}

#[cfg(test)]
#[path = "self_improve_resume_gate_tests.rs"]
mod tests;
