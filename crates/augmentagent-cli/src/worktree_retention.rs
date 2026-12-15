//! `worktrees prune` (#3496, spec D7): hourly retention for Autoship
//! worktrees under `.self-improve-worktrees/`.
//!
//! The pressure-only cleanup (`autoship_worktree_cleanup`) removes a
//! worktree only when its HEAD is an ancestor of `origin/main`. This repo
//! squash-merges, so a merged PR's head never is, and 218 worktrees (7.6
//! GiB) had piled up on Legion by 2026-12-13. This pass asks GitHub instead:
//! a worktree goes only when its PR is merged or closed, everything in it is
//! on the PR's head (nothing unpushed), the tree is clean, it has been idle
//! for 14 days, nothing is running in it, and the Autoship lanes are free.
//! Any doubt keeps it.

use std::path::{Path, PathBuf};
use std::process::Command;

use serde::Serialize;

pub const IDLE_DAYS: f64 = 14.0;
const SKIP_DIRS: [&str; 3] = ["target", "node_modules", ".git"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Pr {
    /// GitHub could not be asked, or the answer was unreadable.
    Unknown,
    /// No PR for this worktree's branch.
    None,
    Open,
    Merged,
    Closed,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Worktree {
    pub path: String,
    pub pr: Pr,
    /// HEAD is the PR's head commit or an ancestor of it.
    pub pushed: bool,
    /// No tracked change and no untracked file (ignored build output is fine).
    pub clean: bool,
    pub idle_days: f64,
    pub live: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Verdict {
    Remove,
    Keep(&'static str),
}

/// Every condition must hold; the first that fails says why it is kept.
pub fn decide(w: &Worktree) -> Verdict {
    // Local reasons first, so a kept worktree says why without asking GitHub.
    if w.live {
        return Verdict::Keep("a process is running in it");
    }
    if !w.clean {
        return Verdict::Keep("uncommitted or untracked files");
    }
    if w.idle_days <= IDLE_DAYS {
        return Verdict::Keep("used in the last 14 days");
    }
    match w.pr {
        Pr::Unknown => return Verdict::Keep("PR state unavailable"),
        Pr::None => return Verdict::Keep("no PR for this worktree"),
        Pr::Open => return Verdict::Keep("PR is open"),
        Pr::Merged | Pr::Closed => {}
    }
    if !w.pushed {
        return Verdict::Keep("has commits the PR does not");
    }
    Verdict::Remove
}

pub fn pr_from_name(name: &str) -> Option<u64> {
    let n = name.strip_prefix("resume-pr-")?;
    (!n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())).then(|| n.parse().ok()).flatten()
}

/// `gh pr view --json state,headRefOid` (an object) or `gh pr list` (an
/// array, newest first; empty means no PR).
pub fn parse_pr(json: &str) -> Option<(Pr, String)> {
    let value: serde_json::Value = serde_json::from_str(json).ok()?;
    let pr = match &value {
        serde_json::Value::Array(list) => match list.first() {
            None => return Some((Pr::None, String::new())),
            Some(first) => first.clone(),
        },
        other => other.clone(),
    };
    let state = match pr["state"].as_str()? {
        "MERGED" => Pr::Merged,
        "CLOSED" => Pr::Closed,
        "OPEN" => Pr::Open,
        _ => return None,
    };
    Some((state, pr["headRefOid"].as_str().unwrap_or_default().to_string()))
}

fn newest(dir: &Path) -> Option<std::time::SystemTime> {
    let mut best = std::fs::symlink_metadata(dir).and_then(|m| m.modified()).ok();
    for entry in std::fs::read_dir(dir).ok()?.filter_map(Result::ok) {
        let Ok(kind) = entry.file_type() else { continue };
        let t = if kind.is_dir() {
            if entry.file_name().to_str().is_some_and(|n| SKIP_DIRS.contains(&n)) {
                continue;
            }
            newest(&entry.path())
        } else {
            entry.metadata().and_then(|m| m.modified()).ok()
        };
        best = best.max(t);
    }
    best
}

/// Days since anything outside build output changed.
pub fn idle_days(dir: &Path, now: std::time::SystemTime) -> f64 {
    let files = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .filter(|e| !e.file_name().to_str().is_some_and(|n| SKIP_DIRS.contains(&n)))
        .filter_map(|e| if e.file_type().ok()?.is_dir() { newest(&e.path()) } else { e.metadata().ok()?.modified().ok() })
        .max();
    files.map_or(0.0, |t| now.duration_since(t).unwrap_or_default().as_secs_f64() / 86400.0)
}

fn git_ok(dir: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new("git").args(["-c", "core.hooksPath=/dev/null"]).args(args).current_dir(dir).output().ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// HEAD is the PR's head or an ancestor of it: nothing here is missing
/// from the PR. An unknown PR head is never "pushed".
pub fn is_pushed(dir: &Path, pr_head: &str) -> bool {
    if pr_head.is_empty() {
        return false;
    }
    let Some(head) = git_ok(dir, &["rev-parse", "--verify", "HEAD"]) else { return false };
    head == pr_head || git_ok(dir, &["merge-base", "--is-ancestor", "HEAD", pr_head]).is_some()
}

pub fn is_clean(dir: &Path) -> bool {
    git_ok(dir, &["status", "--porcelain=v1", "--untracked-files=all"]).is_some_and(|s| s.is_empty())
}

fn live(path: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir("/proc") else { return true };
    entries.filter_map(Result::ok).any(|e| std::fs::read_link(e.path().join("cwd")).is_ok_and(|cwd| cwd.starts_with(path)))
}

fn lookup(repo: &Path, path: &Path) -> (Pr, String) {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or_default();
    let out = if let Some(n) = pr_from_name(name) {
        Command::new("gh").args(["pr", "view", &n.to_string(), "--json", "state,headRefOid"]).current_dir(repo).output()
    } else {
        let Some(branch) = git_ok(path, &["symbolic-ref", "--short", "-q", "HEAD"]) else {
            return (Pr::Unknown, String::new());
        };
        Command::new("gh")
            .args(["pr", "list", "--head", &branch, "--state", "all", "--limit", "1", "--json", "state,headRefOid"])
            .current_dir(repo)
            .output()
    };
    match out {
        Ok(o) if o.status.success() => parse_pr(&String::from_utf8_lossy(&o.stdout)).unwrap_or((Pr::Unknown, String::new())),
        _ => (Pr::Unknown, String::new()),
    }
}

#[derive(Debug, Serialize)]
struct Row {
    #[serde(flatten)]
    worktree: Worktree,
    verdict: Verdict,
    removed: bool,
    freed_bytes: u64,
}

/// Entry point for `augmentagent worktrees prune`.
pub async fn run(dry_run: bool, json: bool) -> anyhow::Result<i32> {
    let repo = std::env::current_dir()?;
    let parent = repo.join(".self-improve-worktrees");
    let Ok(entries) = std::fs::read_dir(&parent) else {
        return Ok(0);
    };
    // The same lane locks the pressure cleanup takes: never while a lane runs.
    let Some(_lanes) = crate::autoship_worktree_cleanup::acquire(&crate::disk::lane_locks())? else {
        println!("worktrees prune: an Autoship lane is active; nothing touched");
        return Ok(0);
    };
    let now = std::time::SystemTime::now();
    let mut rows = Vec::new();
    let mut paths: Vec<PathBuf> = entries.filter_map(Result::ok).map(|e| e.path()).filter(|p| p.join(".git").is_file()).collect();
    paths.sort();
    for path in paths {
        let mut w = Worktree {
            path: path.display().to_string(),
            pr: Pr::Unknown,
            pushed: false,
            clean: is_clean(&path),
            idle_days: idle_days(&path, now),
            live: live(&path),
        };
        // Ask GitHub only about worktrees that could go.
        if w.clean && w.idle_days > IDLE_DAYS && !w.live {
            let (pr, head) = lookup(&repo, &path);
            w.pr = pr;
            w.pushed = is_pushed(&path, &head);
        }
        let verdict = decide(&w);
        let mut removed = false;
        let mut freed = 0;
        if verdict == Verdict::Remove && !dry_run {
            let bytes = crate::disk::disk_bytes(&path);
            let branch = git_ok(&path, &["symbolic-ref", "--short", "-q", "HEAD"]);
            removed = git_ok(&repo, &["worktree", "remove", &w.path]).is_some();
            if removed {
                freed = bytes;
                if let (Some(branch), Pr::Merged) = (branch, w.pr) {
                    let _ = git_ok(&repo, &["branch", "-D", &branch]);
                }
            }
        }
        rows.push(Row { worktree: w, verdict, removed, freed_bytes: freed });
    }
    let total: u64 = rows.iter().map(|r| r.freed_bytes).sum();
    let count = rows.iter().filter(|r| r.removed || (dry_run && r.verdict == Verdict::Remove)).count();
    if json {
        println!("{}", serde_json::to_string_pretty(&rows)?);
    } else {
        println!(
            "worktrees prune: {} {count} of {} worktrees, {:.1} GiB",
            if dry_run { "would remove" } else { "removed" },
            rows.len(),
            if dry_run {
                rows.iter().filter(|r| r.verdict == Verdict::Remove).map(|r| crate::disk::disk_bytes(Path::new(&r.worktree.path))).sum::<u64>()
            } else {
                total
            } as f64
                / (1u64 << 30) as f64
        );
    }
    Ok(0)
}
#[cfg(test)]
mod tests {
    use super::*;

    fn wt() -> Worktree {
        Worktree { path: "/r/.self-improve-worktrees/current-issue-1392".into(), pr: Pr::Merged, pushed: true, clean: true, idle_days: 30.0, live: false }
    }

    #[test]
    fn a_squash_merged_clean_idle_worktree_is_removed() {
        assert_eq!(decide(&wt()), Verdict::Remove);
        assert_eq!(decide(&Worktree { pr: Pr::Closed, ..wt() }), Verdict::Remove, "closed and fully pushed: nothing lost");
    }

    #[test]
    fn anything_unpushed_is_kept() {
        assert!(matches!(decide(&Worktree { pushed: false, ..wt() }), Verdict::Keep(_)));
        assert!(matches!(decide(&Worktree { pushed: false, pr: Pr::Closed, ..wt() }), Verdict::Keep(_)));
    }

    #[test]
    fn open_unknown_or_missing_prs_are_kept() {
        for pr in [Pr::Open, Pr::Unknown, Pr::None] {
            assert!(matches!(decide(&Worktree { pr, ..wt() }), Verdict::Keep(_)), "{pr:?}");
        }
    }

    #[test]
    fn dirty_recent_or_live_worktrees_are_kept() {
        assert!(matches!(decide(&Worktree { clean: false, ..wt() }), Verdict::Keep(_)));
        assert!(matches!(decide(&Worktree { idle_days: 13.9, ..wt() }), Verdict::Keep(_)));
        assert!(matches!(decide(&Worktree { live: true, ..wt() }), Verdict::Keep(_)));
    }

    #[test]
    fn a_resume_worktree_names_its_pr() {
        assert_eq!(pr_from_name("resume-pr-3025"), Some(3025));
        assert_eq!(pr_from_name("resume-pr-"), None);
        assert_eq!(pr_from_name("current-issue-2325"), None);
        assert_eq!(pr_from_name("resume-pr-12x"), None);
    }

    #[test]
    fn github_answers_parse() {
        assert_eq!(parse_pr(r#"{"state":"MERGED","headRefOid":"abc"}"#), Some((Pr::Merged, "abc".into())));
        assert_eq!(parse_pr(r#"[{"state":"CLOSED","headRefOid":"def"}]"#), Some((Pr::Closed, "def".into())));
        assert_eq!(parse_pr(r#"[]"#), Some((Pr::None, String::new())));
        assert_eq!(parse_pr(r#"{"state":"OPEN","headRefOid":"x"}"#), Some((Pr::Open, "x".into())));
        assert_eq!(parse_pr("not json"), None);
    }

    #[test]
    fn idle_ignores_build_output() {
        let dir = tempfile::tempdir().unwrap();
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(40 * 86400);
        std::fs::write(dir.path().join("src.rs"), "x").unwrap();
        std::fs::File::options().write(true).open(dir.path().join("src.rs")).unwrap().set_modified(old).unwrap();
        std::fs::create_dir_all(dir.path().join("target/debug")).unwrap();
        std::fs::write(dir.path().join("target/debug/fresh.rlib"), "x").unwrap();
        let days = idle_days(dir.path(), std::time::SystemTime::now());
        assert!(days > 39.0, "a recent build does not make a worktree active: {days}");
    }

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid", "-c", "init.defaultBranch=main", "-c", "commit.gpgsign=false"])
            .args(args)
            .current_dir(dir)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    #[test]
    fn pushed_means_head_is_on_the_pr_head() {
        let dir = tempfile::tempdir().unwrap();
        git(dir.path(), &["init", "-q"]);
        std::fs::write(dir.path().join("a"), "1").unwrap();
        git(dir.path(), &["add", "."]);
        git(dir.path(), &["commit", "-qm", "one"]);
        let first = git(dir.path(), &["rev-parse", "HEAD"]);
        std::fs::write(dir.path().join("a"), "2").unwrap();
        git(dir.path(), &["commit", "-qam", "two"]);
        let second = git(dir.path(), &["rev-parse", "HEAD"]);
        assert!(is_pushed(dir.path(), &second), "HEAD is the PR head");
        git(dir.path(), &["checkout", "-q", &first]);
        assert!(is_pushed(dir.path(), &second), "HEAD is behind the PR head");
        git(dir.path(), &["checkout", "-q", &second]);
        std::fs::write(dir.path().join("a"), "3").unwrap();
        git(dir.path(), &["commit", "-qam", "local only"]);
        assert!(!is_pushed(dir.path(), &second), "a commit the PR never had");
        assert!(!is_pushed(dir.path(), ""), "no PR head: not pushed");
        assert!(!is_pushed(dir.path(), "0000000000000000000000000000000000000000"), "unknown commit: not pushed");
    }

    #[test]
    fn clean_ignores_ignored_files_but_not_untracked_ones() {
        let dir = tempfile::tempdir().unwrap();
        git(dir.path(), &["init", "-q"]);
        std::fs::write(dir.path().join(".gitignore"), "target/\n").unwrap();
        git(dir.path(), &["add", "."]);
        git(dir.path(), &["commit", "-qm", "init"]);
        std::fs::create_dir(dir.path().join("target")).unwrap();
        std::fs::write(dir.path().join("target/x"), "built").unwrap();
        assert!(is_clean(dir.path()));
        std::fs::write(dir.path().join("notes.md"), "mine").unwrap();
        assert!(!is_clean(dir.path()));
    }

    #[allow(dead_code)]
    fn _types(_: PathBuf) {}
}
