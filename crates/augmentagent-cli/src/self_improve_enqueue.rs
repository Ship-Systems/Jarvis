//! Approved loop PRs reach `main` through the GitHub merge queue.
//!
//! Once QA (and the independent review, where configured) approved a head,
//! the loop enqueues it with `gh pr merge <n> --auto --match-head-commit
//! <head>`. No method flag: the queue merges with its own method (a merge
//! commit). Pending checks are fine, the queue waits for them. A red required
//! check is CI repair's job, so a red head is never enqueued. A draft is
//! marked ready first, because the queue rejects drafts. A PR that is already
//! queued (or has auto-merge on) is left alone. A failed enqueue is logged and
//! the next merge sweep tries again; nothing is parked for a human.
use super::*;

/// What one read of the PR says to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Step {
    Enqueue { ready_first: bool },
    AlreadyQueued,
    Red,
    HeadMoved,
    NotOpen,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Outcome {
    Queued,
    AlreadyQueued,
    /// A required check is red on this head: CI repair owns it.
    Red,
    /// Not enqueued, nothing failed: head moved, closed, or unreadable.
    Skipped(String),
    /// `gh pr ready` or `gh pr merge --auto` refused; retried next sweep.
    Failed(String),
}

impl Outcome {
    /// The `AwaitChecks` reason a workflow records after this outcome.
    pub(super) fn wait_reason(&self) -> &'static str {
        match self {
            Outcome::Queued | Outcome::AlreadyQueued => "merge_queue_enqueued",
            Outcome::Red => "ci_integrated_failed",
            Outcome::Skipped(_) | Outcome::Failed(_) => "merge_queue_enqueue_retry",
        }
    }

    pub(super) fn summary(&self) -> String {
        match self {
            Outcome::Queued => "enqueued in the merge queue".into(),
            Outcome::AlreadyQueued => "already in the merge queue".into(),
            Outcome::Red => "a required check is red; CI repair owns it".into(),
            Outcome::Skipped(why) => format!("not enqueued ({why}); merge sweep will retry"),
            Outcome::Failed(why) => format!("enqueue failed ({}); merge sweep will retry", truncate(why, 200)),
        }
    }
}

const VIEW_QUERY: &str = "query($owner:String!,$name:String!,$number:Int!){repository(owner:$owner,name:$name){pullRequest(number:$number){state isDraft headRefOid isInMergeQueue autoMergeRequest{enabledAt} commits(last:1){nodes{commit{statusCheckRollup{contexts(first:100){nodes{__typename ... on CheckRun{name status conclusion} ... on StatusContext{context state}}}}}}}}}}";

/// Decide from the GraphQL `pullRequest` object.
pub(super) fn step(pr: &serde_json::Value, head: &str) -> Step {
    let (Some(state), Some(draft), Some(actual)) =
        (pr["state"].as_str(), pr["isDraft"].as_bool(), pr["headRefOid"].as_str()) else {
        return Step::Unknown;
    };
    if state != "OPEN" { return Step::NotOpen; }
    if head.is_empty() || actual != head { return Step::HeadMoved; }
    let checks = &pr["commits"]["nodes"][0]["commit"]["statusCheckRollup"]["contexts"]["nodes"];
    if resume_gate::required_check_failed(checks) { return Step::Red; }
    if pr["isInMergeQueue"].as_bool() == Some(true) || pr["autoMergeRequest"].is_object() {
        return Step::AlreadyQueued;
    }
    Step::Enqueue { ready_first: draft }
}

pub(super) async fn enqueue(repo_root: &Path, repository: &str, pr: u64, head: &str) -> Outcome {
    enqueue_with(&gh_bin(), repo_root, repository, pr, head).await
}

pub(super) async fn enqueue_with(gh: &str, repo_root: &Path, repository: &str, pr: u64, head: &str) -> Outcome {
    let Some((owner, name)) = repository.split_once('/') else {
        return Outcome::Skipped(format!("repository {repository:?} unreadable"));
    };
    let read = run(gh, &["api", "graphql", "-f", &format!("query={VIEW_QUERY}"),
        "-F", &format!("owner={owner}"), "-F", &format!("name={name}"), "-F", &format!("number={pr}")], repo_root).await;
    let view = match read {
        Ok((true, out, _)) => serde_json::from_str::<serde_json::Value>(&out)
            .map(|v| v["data"]["repository"]["pullRequest"].clone()).unwrap_or_default(),
        Ok((false, _, err)) => return Outcome::Failed(format!("PR read: {}", err.trim())),
        Err(error) => return Outcome::Failed(format!("PR read: {error:#}")),
    };
    let ready_first = match step(&view, head) {
        Step::Enqueue { ready_first } => ready_first,
        Step::AlreadyQueued => return Outcome::AlreadyQueued,
        Step::Red => return Outcome::Red,
        Step::HeadMoved => return Outcome::Skipped("head moved past the approved commit".into()),
        Step::NotOpen => return Outcome::Skipped("PR is not open".into()),
        Step::Unknown => return Outcome::Skipped("PR state unreadable".into()),
    };
    let number = pr.to_string();
    if ready_first {
        match run(gh, &["pr", "ready", &number], repo_root).await {
            Ok((true, ..)) => {}
            Ok((false, _, err)) => return Outcome::Failed(format!("gh pr ready: {}", err.trim())),
            Err(error) => return Outcome::Failed(format!("gh pr ready: {error:#}")),
        }
    }
    match run(gh, &["pr", "merge", &number, "--auto", "--match-head-commit", head], repo_root).await {
        Ok((true, ..)) => Outcome::Queued,
        Ok((false, out, err)) => Outcome::Failed(format!("gh pr merge --auto: {} {}", err.trim(), out.trim())),
        Err(error) => Outcome::Failed(format!("gh pr merge --auto: {error:#}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEAD: &str = "1111111111111111111111111111111111111111";

    fn view(draft: bool, queued: bool, auto: bool, checks: serde_json::Value) -> serde_json::Value {
        serde_json::json!({
            "state": "OPEN", "isDraft": draft, "headRefOid": HEAD,
            "isInMergeQueue": queued,
            "autoMergeRequest": if auto { serde_json::json!({"enabledAt": "2026-12-15T00:00:00Z"}) } else { serde_json::Value::Null },
            "commits": {"nodes": [{"commit": {"statusCheckRollup": {"contexts": {"nodes": checks}}}}]}
        })
    }

    fn pending() -> serde_json::Value {
        serde_json::json!([
            {"__typename": "CheckRun", "name": "targeted", "status": "IN_PROGRESS", "conclusion": null},
            {"__typename": "CheckRun", "name": "gitleaks", "status": "COMPLETED", "conclusion": "SUCCESS"},
        ])
    }

    fn red() -> serde_json::Value {
        serde_json::json!([
            {"__typename": "CheckRun", "name": "targeted", "status": "COMPLETED", "conclusion": "FAILURE"},
        ])
    }

    #[test]
    fn approved_pending_head_is_enqueued_and_a_draft_is_readied_first() {
        assert_eq!(step(&view(false, false, false, pending()), HEAD), Step::Enqueue { ready_first: false });
        assert_eq!(step(&view(true, false, false, pending()), HEAD), Step::Enqueue { ready_first: true });
        // No checks reported yet is pending, not red.
        assert_eq!(step(&view(true, false, false, serde_json::json!([])), HEAD), Step::Enqueue { ready_first: true });
    }

    #[test]
    fn red_required_check_is_never_enqueued() {
        assert_eq!(step(&view(false, false, false, red()), HEAD), Step::Red);
        // A legacy commit status counts too.
        let status = serde_json::json!([{"__typename": "StatusContext", "context": "privacy", "state": "ERROR"}]);
        assert_eq!(step(&view(true, false, false, status), HEAD), Step::Red);
        // A red optional check is not CI repair's business; the queue waits on required ones only.
        let optional = serde_json::json!([{"__typename": "CheckRun", "name": "CodeRabbit", "status": "COMPLETED", "conclusion": "FAILURE"}]);
        assert_eq!(step(&view(false, false, false, optional), HEAD), Step::Enqueue { ready_first: false });
    }

    #[test]
    fn already_queued_or_auto_merging_pr_is_left_alone() {
        assert_eq!(step(&view(false, true, false, pending()), HEAD), Step::AlreadyQueued);
        assert_eq!(step(&view(false, false, true, pending()), HEAD), Step::AlreadyQueued);
    }

    #[test]
    fn moved_closed_or_unreadable_pr_is_not_enqueued() {
        let mut moved = view(false, false, false, pending());
        moved["headRefOid"] = "2222222222222222222222222222222222222222".into();
        assert_eq!(step(&moved, HEAD), Step::HeadMoved);
        let mut merged = view(false, false, false, pending());
        merged["state"] = "MERGED".into();
        assert_eq!(step(&merged, HEAD), Step::NotOpen);
        assert_eq!(step(&serde_json::Value::Null, HEAD), Step::Unknown);
        let mut no_draft = view(false, false, false, pending());
        no_draft.as_object_mut().unwrap().remove("isDraft");
        assert_eq!(step(&no_draft, HEAD), Step::Unknown);
    }

    /// Scripted `gh`: answers the GraphQL read with `view.json`, fails
    /// `pr merge` when `merge.fail` exists, and logs every call.
    fn fake_gh(dir: &Path, view: &serde_json::Value) -> String {
        std::fs::write(dir.join("view.json"), serde_json::json!({"data": {"repository": {"pullRequest": view}}}).to_string()).unwrap();
        let script = dir.join("gh");
        std::fs::write(&script, format!(r#"#!/bin/sh
d='{}'
echo "$*" >> "$d/calls"
case "$1 $2" in
  "api graphql") cat "$d/view.json" ;;
  "pr ready") exit 0 ;;
  "pr merge") if [ -e "$d/merge.fail" ]; then echo "GraphQL: merge queue unavailable" >&2; exit 1; fi ;;
  *) echo "unexpected: $*" >&2; exit 2 ;;
esac
"#, dir.display())).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        script.to_string_lossy().into_owned()
    }

    fn calls(dir: &Path) -> Vec<String> {
        std::fs::read_to_string(dir.join("calls")).unwrap_or_default().lines().map(str::to_string).collect()
    }

    #[tokio::test]
    async fn draft_is_readied_then_enqueued_with_auto_pinned_to_the_head() {
        let dir = tempfile::tempdir().unwrap();
        let gh = fake_gh(dir.path(), &view(true, false, false, pending()));
        let outcome = enqueue_with(&gh, dir.path(), "Ship-Systems/Jarvis", 3471, HEAD).await;
        assert_eq!(outcome, Outcome::Queued);
        let calls = calls(dir.path());
        assert_eq!(calls.len(), 3, "{calls:?}");
        assert!(calls[0].starts_with("api graphql"));
        assert!(calls[0].contains("owner=Ship-Systems") && calls[0].contains("name=Jarvis") && calls[0].contains("number=3471"), "{calls:?}");
        assert_eq!(calls[1], "pr ready 3471");
        assert_eq!(calls[2], format!("pr merge 3471 --auto --match-head-commit {HEAD}"));
    }

    #[tokio::test]
    async fn queued_pr_is_not_re_enqueued() {
        let dir = tempfile::tempdir().unwrap();
        let gh = fake_gh(dir.path(), &view(false, true, false, pending()));
        assert_eq!(enqueue_with(&gh, dir.path(), "Ship-Systems/Jarvis", 3476, HEAD).await, Outcome::AlreadyQueued);
        assert_eq!(calls(dir.path()).len(), 1, "only the read; no ready, no merge, no comment");
    }

    #[tokio::test]
    async fn red_head_is_left_for_ci_repair_without_any_mutation() {
        let dir = tempfile::tempdir().unwrap();
        let gh = fake_gh(dir.path(), &view(true, false, false, red()));
        assert_eq!(enqueue_with(&gh, dir.path(), "Ship-Systems/Jarvis", 3478, HEAD).await, Outcome::Red);
        assert_eq!(calls(dir.path()).len(), 1);
    }

    /// Main's merge queue refuses direct merges, so every production
    /// `gh pr merge` must ask for auto-merge. Test code and test-only
    /// modules (`#[cfg(test)] #[path = ..]`) are exempt.
    #[test]
    fn no_production_code_path_merges_without_auto() {
        let crates = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let mut files = Vec::new();
        let mut stack = vec![crates.clone()];
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(&dir).unwrap().flatten() {
                let path = entry.path();
                let name = entry.file_name().to_string_lossy().to_string();
                if path.is_dir() {
                    if !matches!(name.as_str(), "tests" | "target") && !name.starts_with('.') { stack.push(path); }
                } else if name.ends_with(".rs") && !name.ends_with("_tests.rs") && path.to_string_lossy().contains("/src/") {
                    files.push(path);
                }
            }
        }
        let texts: Vec<(std::path::PathBuf, String)> =
            files.into_iter().map(|p| { let t = std::fs::read_to_string(&p).unwrap(); (p, t) }).collect();
        // Files mounted only under `#[cfg(test)]`.
        let mut test_only = std::collections::BTreeSet::new();
        for (path, text) in &texts {
            let lines: Vec<&str> = text.lines().collect();
            for (i, line) in lines.iter().enumerate() {
                if !line.trim_start().starts_with("#[cfg(test)]") { continue; }
                for next in lines.iter().skip(i + 1).take(2) {
                    if let Some(rest) = next.trim_start().strip_prefix("#[path") {
                        if let Some(name) = rest.split('"').nth(1) { test_only.insert(path.parent().unwrap().join(name)); }
                    }
                }
            }
        }
        let mut offenders = Vec::new();
        for (path, text) in &texts {
            if test_only.contains(path) { continue; }
            let code: String = crate::notify::non_test_lines(text).into_iter()
                .filter(|l| !l.trim_start().starts_with("//"))
                .flat_map(|l| l.chars().filter(|c| !c.is_whitespace()))
                .collect();
            let mut from = 0;
            while let Some(i) = code[from..].find(r#""pr","merge""#) {
                let at = from + i;
                let call = &code[at..at + code[at..].find(']').unwrap_or(code.len() - at)];
                if !call.contains(r#""--auto""#) { offenders.push(format!("{}: {call}", path.display())); }
                from = at + 1;
            }
        }
        assert!(offenders.is_empty(), "direct merges bypass the merge queue: {offenders:#?}");
    }

    #[tokio::test]
    async fn refused_enqueue_fails_softly_and_keeps_the_pr_ready() {
        let dir = tempfile::tempdir().unwrap();
        let gh = fake_gh(dir.path(), &view(false, false, false, pending()));
        std::fs::write(dir.path().join("merge.fail"), "").unwrap();
        match enqueue_with(&gh, dir.path(), "Ship-Systems/Jarvis", 3471, HEAD).await {
            Outcome::Failed(why) => assert!(why.contains("merge queue unavailable"), "{why}"),
            other => panic!("expected Failed, got {other:?}"),
        }
        assert!(!calls(dir.path()).iter().any(|c| c.contains("--undo")), "a failed enqueue must not re-draft the PR");
    }
}
