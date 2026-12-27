//! A weekly owner reminder of workflows still paused by `autopr pause`.
//!
//! An owner pause is a legitimate hold: the worker skips the workflow every
//! tick and nothing ever resumes it. Without a reminder it can sit forgotten.
//! At most once a week the owner gets ONE notice (the ordinary owner router,
//! as the stuck escalation uses) listing every paused workflow, how long it
//! has been paused, and the exact resume command. Nothing is unpaused here.
//! The send time lives in the workflow store, so a restart does not resend.
//! Nothing paused, nothing sent.
use super::*;
use crate::autoship_workflow::owner_control::OwnerPaused;
use crate::autoship_workflow::WorkflowStore;

pub(super) const WEEK_MS: i64 = 7 * 24 * 3_600_000;
/// Lines listed before the notice says how many more there are.
const MAX_LISTED: usize = 25;
/// Minimum time between store reads from the sweep tick.
const INTERVAL_MS: i64 = 3_600_000;
static LAST_CHECK: std::sync::Mutex<i64> = std::sync::Mutex::new(i64::MIN);

/// The reminder text when one is due at `now`, else `None`.
pub(super) fn due(path: &Path, now: i64) -> Result<Option<String>> {
    let Some(store) = WorkflowStore::open_read_only(path)? else { return Ok(None) };
    if store.owner_pause_reminder_sent_at()?.is_some_and(|at| now.saturating_sub(at) < WEEK_MS) {
        return Ok(None);
    }
    let paused = store.owner_paused()?;
    Ok((!paused.is_empty()).then(|| message(&paused, now)))
}

/// Record that the reminder went out at `now`.
pub(super) fn sent(path: &Path, now: i64) -> Result<()> {
    WorkflowStore::open(path)?.record_owner_pause_reminder(now)
}

fn age(ms: i64) -> String {
    let hours = ms.max(0) / 3_600_000;
    match hours / 24 {
        0 => format!("{hours} hour{}", if hours == 1 { "" } else { "s" }),
        days => format!("{days} day{}", if days == 1 { "" } else { "s" }),
    }
}

fn message(paused: &[OwnerPaused], now: i64) -> String {
    let count = paused.len();
    let mut text = format!(
        "⏸️ Weekly reminder: {count} autoship workflow{} still paused by you. Nothing resumes {} automatically.\n",
        if count == 1 { " is" } else { "s are" }, if count == 1 { "it" } else { "them" });
    for item in paused.iter().take(MAX_LISTED) {
        let pr = match item.pr {
            Some(pr) => format!(" (PR #{pr})"),
            None => String::new(),
        };
        text.push_str(&format!("• {}{pr} — paused {} — `augmentagent autopr resume --workflow {}`\n",
            item.workflow, age(now - item.paused_at_ms), item.workflow));
    }
    if count > MAX_LISTED {
        text.push_str(&format!("…and {} more.\n", count - MAX_LISTED));
    }
    text
}

/// Run from the worker's sweep tick; reads the store at most hourly.
pub(super) async fn sweep(path: &Path) -> Result<()> {
    let now = chrono::Utc::now().timestamp_millis();
    {
        let mut last = LAST_CHECK.lock().unwrap_or_else(|e| e.into_inner());
        if now.saturating_sub(*last) < INTERVAL_MS {
            return Ok(());
        }
        *last = now;
    }
    let Some(text) = due(path, now)? else { return Ok(()) };
    notify_review(&text).await;
    sent(path, now)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::autoship_workflow::Binding;

    const DAY: i64 = 24 * 3_600_000;

    fn binding() -> Binding {
        Binding { head: "head".into(), contract: "contract".into(), evidence_hash: "proof".into() }
    }

    /// #1996 paused on day 1, #1981 on day 3, PR 1580 (adopted, no workflow
    /// row yet) on day 6; #5 was paused and resumed.
    fn fixture(path: &Path) {
        let mut store = WorkflowStore::open(path).unwrap();
        for issue in [1996, 1981, 5] {
            store.register(&format!("owner/repo#{issue}"), &format!("agent-fix/issue-{issue}"), binding(), 0).unwrap();
        }
        store.observe_adoption("owner/repo", 1580, "head", "{}", 0).unwrap();
        store.set_owner_pause("owner/repo#1996", "github:owner", 0, true, DAY).unwrap();
        store.set_owner_pause("owner/repo#1981", "github:owner", 0, true, 3 * DAY).unwrap();
        store.set_owner_pause("owner/repo/pr/1580", "github:owner", 0, true, 6 * DAY).unwrap();
        store.set_owner_pause("owner/repo#5", "github:owner", 0, true, DAY).unwrap();
        store.set_owner_pause("owner/repo#5", "github:owner", 1, false, 2 * DAY).unwrap();
    }

    #[test]
    fn sends_once_listing_every_paused_workflow_with_its_resume_command() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("workflow.db");
        fixture(&path);
        let now = 10 * DAY;
        let text = due(&path, now).unwrap().expect("three workflows are paused");
        for (id, age) in [("owner/repo#1996", "9 days"), ("owner/repo#1981", "7 days"), ("owner/repo/pr/1580", "4 days")] {
            let line = text.lines().find(|l| l.contains(id)).unwrap_or_else(|| panic!("{id} missing: {text}"));
            assert!(line.contains(&format!("paused {age}")), "{line}");
            assert!(line.contains(&format!("`augmentagent autopr resume --workflow {id}`")), "{line}");
        }
        assert!(text.contains("PR #1580"), "{text}");
        assert!(!text.contains("owner/repo#5"), "a resumed workflow is not listed: {text}");
        sent(&path, now).unwrap();
        assert_eq!(due(&path, now + 3_600_000).unwrap(), None, "one notice, not one per tick");
        let store = WorkflowStore::open(&path).unwrap();
        assert!(store.owner_control("owner/repo#1996").unwrap().unwrap().paused, "never auto-unpaused");
    }

    #[test]
    fn resends_only_after_a_week() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("workflow.db");
        fixture(&path);
        sent(&path, 10 * DAY).unwrap();
        assert_eq!(due(&path, 10 * DAY + WEEK_MS - 1).unwrap(), None);
        assert!(due(&path, 10 * DAY + WEEK_MS).unwrap().is_some());
    }

    #[test]
    fn nothing_paused_sends_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("workflow.db");
        assert_eq!(due(&path, 10 * DAY).unwrap(), None, "no store yet");
        let mut store = WorkflowStore::open(&path).unwrap();
        store.register("owner/repo#7", "agent-fix/issue-7", binding(), 0).unwrap();
        store.set_owner_pause("owner/repo#7", "github:owner", 0, true, DAY).unwrap();
        store.set_owner_pause("owner/repo#7", "github:owner", 1, false, 2 * DAY).unwrap();
        drop(store);
        assert_eq!(due(&path, 10 * DAY).unwrap(), None);
    }

    #[test]
    fn the_send_time_survives_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("workflow.db");
        fixture(&path);
        sent(&path, 10 * DAY).unwrap();
        // A restarted worker reads the store afresh.
        let store = WorkflowStore::open(&path).unwrap();
        assert_eq!(store.owner_pause_reminder_sent_at().unwrap(), Some(10 * DAY));
        drop(store);
        assert_eq!(due(&path, 11 * DAY).unwrap(), None);
    }

    #[test]
    fn a_long_list_is_capped() {
        let paused: Vec<_> = (1..=30).map(|n| OwnerPaused { workflow: format!("owner/repo#{n}"), pr: None, paused_at_ms: 0 }).collect();
        let text = message(&paused, 2 * DAY);
        assert_eq!(text.lines().filter(|l| l.contains("autopr resume --workflow")).count(), MAX_LISTED);
        assert!(text.contains("and 5 more"), "{text}");
    }
}
