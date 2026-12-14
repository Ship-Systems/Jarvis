//! `mirrors maintain` (#3494, spec D4): the channel git mirrors Jarvis only
//! reads stay shallow and packed.
//!
//! The Mac commits a 50 MB `messages.md` every two minutes and Legion pulls
//! it. Fetches under `fetch.unpackLimit` (default 100) objects are exploded
//! into loose objects, and nothing repacked them: 35 GiB filled root on
//! 2026-12-13. Each hourly pass re-asserts the pack config, lets git gc, and
//! re-shallows a mirror over its cap. A mirror Legion has written to (local
//! commits, a dirty tree) is never rewritten; the owner is told instead.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde::{Deserialize, Serialize};

pub const MIRRORS_ENV: &str = "AUGMENTAGENT_MIRRORS";
pub const CAP_ENV: &str = "AUGMENTAGENT_MIRROR_CAP_GIB";
pub const LAST_FILE: &str = "mirrors-last.json";
const DEFAULT_NAMES: [&str; 4] = ["imessage-bundle", "apple-notes-bundle", "whatsapp-bundle", "transcripts"];
/// Repos Legion writes to are never mirrors, whatever a list says.
const NEVER: [&str; 1] = ["ops-archive"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Action {
    Kept,
    Reshallowed,
    Recloned,
    StillOverCap,
    NeedsOwner,
    SkippedLocked,
    Excluded,
    NotARepo,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Outcome {
    pub path: String,
    pub action: Action,
    pub config_fixed: bool,
    pub git_bytes: u64,
    pub detail: String,
}

/// The mirror list: `AUGMENTAGENT_MIRRORS` (comma-separated paths) or the four
/// channel mirrors under the share dir.
pub fn mirror_paths(list: Option<&str>, home: &Path) -> Vec<PathBuf> {
    match list {
        Some(list) => list.split(',').map(str::trim).filter(|p| !p.is_empty()).map(PathBuf::from).collect(),
        None => {
            let share = home.join(".local/share/augmentagent");
            DEFAULT_NAMES.iter().map(|name| share.join(name)).collect()
        }
    }
}

/// Bytes in files under `dir` (symlinks not followed).
pub fn dir_bytes(dir: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(dir) else { return 0 };
    entries
        .filter_map(Result::ok)
        .map(|e| match e.file_type() {
            Ok(t) if t.is_dir() => dir_bytes(&e.path()),
            Ok(t) if t.is_file() => e.metadata().map(|m| m.len()).unwrap_or(0),
            _ => 0,
        })
        .sum()
}

fn git(dir: &Path, args: &[&str]) -> Result<String, String> {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .map_err(|e| format!("git {}: {e}", args.join(" ")))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    } else {
        Err(format!("git {}: {}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim()))
    }
}

/// Clean tree and no commit ever made here: only then may the mirror be
/// rewritten from origin. Any `commit…` entry in HEAD's reflog means
/// someone wrote to this checkout.
fn safe_to_rewrite(mirror: &Path) -> Result<bool, String> {
    let dirty = !git(mirror, &["status", "--porcelain"])?.is_empty();
    let reflog = git(mirror, &["reflog", "--format=%gs", "HEAD"]).unwrap_or_default();
    let wrote_here = reflog.lines().any(|l| l.starts_with("commit"));
    Ok(!dirty && !wrote_here)
}

/// Replace history with origin's current snapshot of the branch.
fn reshallow(mirror: &Path, branch: &str) -> Result<(), String> {
    git(mirror, &["fetch", "-q", "--depth", "1", "origin", branch])?;
    git(mirror, &["reset", "-q", "--hard", "FETCH_HEAD"])?;
    let keep = format!("refs/remotes/origin/{branch}");
    git(mirror, &["update-ref", &keep, "HEAD"])?;
    // Anything else that names an old commit would pin the history.
    for r in git(mirror, &["for-each-ref", "--format=%(refname)", "refs/tags", "refs/remotes"])?.lines() {
        if r != keep && !r.ends_with("/HEAD") {
            git(mirror, &["update-ref", "-d", r])?;
        }
    }
    for pseudo in ["ORIG_HEAD", "FETCH_HEAD"] {
        let _ = std::fs::remove_file(mirror.join(".git").join(pseudo));
    }
    git(mirror, &["reflog", "expire", "--expire=now", "--all"])?;
    git(mirror, &["gc", "-q", "--prune=now"])?;
    Ok(())
}

fn ensure_pack_config(mirror: &Path) -> Result<bool, String> {
    let mut fixed = false;
    for key in ["fetch.unpackLimit", "transfer.unpackLimit"] {
        if git(mirror, &["config", "--get", key]).unwrap_or_default() != "1" {
            git(mirror, &["config", key, "1"])?;
            fixed = true;
        }
    }
    Ok(fixed)
}

/// One mirror's pass. Never touches the ops archive, a locked repo, or a
/// mirror Legion has written to.
pub fn maintain_one(mirror: &Path, cap_bytes: u64) -> Outcome {
    let path = mirror.display().to_string();
    let done = |action, config_fixed, detail: String| Outcome {
        path: path.clone(),
        action,
        config_fixed,
        git_bytes: dir_bytes(&mirror.join(".git")),
        detail,
    };
    if mirror.file_name().and_then(|n| n.to_str()).is_some_and(|n| NEVER.contains(&n)) {
        return done(Action::Excluded, false, "written to by Legion; not a mirror".into());
    }
    let dot_git = mirror.join(".git");
    if !dot_git.is_dir() {
        return done(Action::NotARepo, false, String::new());
    }
    if ["index.lock", "shallow.lock"].iter().any(|l| dot_git.join(l).exists()) {
        return done(Action::SkippedLocked, false, "a git operation holds the lock; retried next pass".into());
    }
    let result = (|| -> Result<(Action, bool, String), String> {
        let fixed = ensure_pack_config(mirror)?;
        git(mirror, &["gc", "--auto", "-q"])?;
        let branch = git(mirror, &["symbolic-ref", "--short", "HEAD"])?;
        let upstream = format!("origin/{branch}");
        let diverged = git(mirror, &["rev-list", "--left-right", "--count", &format!("HEAD...{upstream}")])
            .ok()
            .and_then(|c| {
                let mut it = c.split_whitespace().map(|n| n.parse::<u64>().unwrap_or(0));
                Some((it.next()?, it.next()?))
            })
            .is_some_and(|(ahead, behind)| ahead > 0 && behind > 0);
        let over = dir_bytes(&mirror.join(".git")) > cap_bytes;
        if !diverged && !over {
            return Ok((Action::Kept, fixed, String::new()));
        }
        if !safe_to_rewrite(mirror)? {
            let why = if diverged { "diverged from origin" } else { "over its size cap" };
            return Ok((Action::NeedsOwner, fixed, format!("{why}, but it has local commits or changes; not rewritten")));
        }
        reshallow(mirror, &branch)?;
        if diverged {
            return Ok((Action::Recloned, fixed, format!("origin rewrote {branch}; reset to its current snapshot")));
        }
        if dir_bytes(&mirror.join(".git")) > cap_bytes {
            return Ok((Action::StillOverCap, fixed, "one snapshot is larger than the cap".into()));
        }
        Ok((Action::Reshallowed, fixed, String::new()))
    })();
    match result {
        Ok((action, fixed, detail)) => done(action, fixed, detail),
        Err(error) => done(Action::Failed, false, error),
    }
}

fn is_trouble(a: Action) -> bool {
    matches!(a, Action::StillOverCap | Action::NeedsOwner | Action::Failed)
}

/// Outcomes worth telling the owner: trouble that was not already reported
/// for that mirror on the previous pass, so a stuck mirror alerts once.
pub fn new_trouble<'a>(prev: &BTreeMap<String, Action>, now: &'a [Outcome]) -> Vec<&'a Outcome> {
    now.iter().filter(|o| is_trouble(o.action) && prev.get(&o.path) != Some(&o.action)).collect()
}

#[derive(Debug, Serialize, Deserialize)]
struct Last {
    at: String,
    outcomes: Vec<Outcome>,
}

/// Entry point for `augmentagent mirrors maintain`.
pub async fn run(notify: bool, json: bool) -> anyhow::Result<i32> {
    let home = std::env::var_os("HOME").map(PathBuf::from).ok_or_else(|| anyhow::anyhow!("no HOME"))?;
    let list = std::env::var(MIRRORS_ENV).ok();
    let cap_gib: f64 = std::env::var(CAP_ENV).ok().and_then(|v| v.parse().ok()).filter(|v: &f64| *v > 0.0).unwrap_or(1.0);
    let cap_bytes = (cap_gib * 1024.0 * 1024.0 * 1024.0) as u64;
    let outcomes: Vec<Outcome> = mirror_paths(list.as_deref(), &home)
        .iter()
        .filter(|p| p.exists())
        .map(|p| maintain_one(p, cap_bytes))
        .collect();

    let state = augmentagent_channel_core::state_dir::state_dir().map(|d| d.join(LAST_FILE));
    let prev: BTreeMap<String, Action> = state
        .as_ref()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|t| serde_json::from_str::<Last>(&t).ok())
        .map(|l| l.outcomes.into_iter().map(|o| (o.path, o.action)).collect())
        .unwrap_or_default();
    let trouble = new_trouble(&prev, &outcomes);
    if notify && !trouble.is_empty() {
        let text = trouble
            .iter()
            .map(|o| format!("⚠️ Mirror {}: {:?} ({} MiB). {}", o.path, o.action, o.git_bytes >> 20, o.detail))
            .collect::<Vec<_>>()
            .join("\n");
        let _ = crate::notify::notify_owner(crate::notify::Notice::new("mirrors_maintain", text)).await;
    }
    if let Some(path) = &state {
        let last = Last { at: chrono::Utc::now().to_rfc3339(), outcomes: outcomes.clone() };
        if let Err(error) = std::fs::write(path, serde_json::to_string_pretty(&last)?) {
            tracing::warn!(%error, "could not record the mirror pass");
        }
    }
    if json {
        println!("{}", serde_json::to_string_pretty(&outcomes)?);
    } else {
        for o in &outcomes {
            println!("{:<14} {:>6} MiB  {}{}  {}", format!("{:?}", o.action), o.git_bytes >> 20, o.path, if o.config_fixed { " (pack config restored)" } else { "" }, o.detail);
        }
    }
    Ok(0)
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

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

    /// An origin whose history holds `versions` copies of an incompressible
    /// 64 KiB file, and a full clone of it, as a mirror is left by `git clone`.
    fn origin_and_mirror(root: &Path, versions: usize) -> (PathBuf, PathBuf) {
        let work = root.join("work");
        std::fs::create_dir_all(&work).unwrap();
        git(&work, &["init", "-q"]);
        for i in 0..versions {
            let mut x: u64 = 0x9E37_79B9_7F4A_7C15 ^ (i as u64 + 1);
            let bytes: Vec<u8> = (0..65536)
                .map(|_| {
                    x ^= x << 13;
                    x ^= x >> 7;
                    x ^= x << 17;
                    x as u8
                })
                .collect();
            std::fs::write(work.join("messages.md"), bytes).unwrap();
            git(&work, &["add", "."]);
            git(&work, &["commit", "-qm", &format!("sync {i}")]);
        }
        let origin = root.join("origin.git");
        git(root, &["clone", "-q", "--bare", work.to_str().unwrap(), origin.to_str().unwrap()]);
        let mirror = root.join("imessage-bundle");
        git(root, &["clone", "-q", &format!("file://{}", origin.display()), mirror.to_str().unwrap()]);
        (origin, mirror)
    }

    fn config(mirror: &Path, key: &str) -> String {
        Command::new("git").args(["config", "--get", key]).current_dir(mirror).output().map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).unwrap()
    }

    #[test]
    fn drifted_pack_config_is_put_back() {
        let root = tempfile::tempdir().unwrap();
        let (_, mirror) = origin_and_mirror(root.path(), 2);
        let out = maintain_one(&mirror, 1 << 40);
        assert_eq!(config(&mirror, "fetch.unpackLimit"), "1");
        assert_eq!(config(&mirror, "transfer.unpackLimit"), "1");
        assert!(out.config_fixed, "{out:?}");
        let again = maintain_one(&mirror, 1 << 40);
        assert!(!again.config_fixed, "already right: nothing to fix");
        assert_eq!(again.action, Action::Kept);
    }

    #[test]
    fn a_locked_mirror_is_left_alone() {
        let root = tempfile::tempdir().unwrap();
        let (_, mirror) = origin_and_mirror(root.path(), 2);
        std::fs::write(mirror.join(".git/index.lock"), "").unwrap();
        let out = maintain_one(&mirror, 1);
        assert_eq!(out.action, Action::SkippedLocked);
        assert!(config(&mirror, "fetch.unpackLimit").is_empty(), "nothing touched while locked");
    }

    #[test]
    fn a_mirror_over_the_cap_is_reshallowed_to_the_current_snapshot() {
        let root = tempfile::tempdir().unwrap();
        let (origin, mirror) = origin_and_mirror(root.path(), 30);
        let before = dir_bytes(&mirror.join(".git"));
        let cap = 600 * 1024;
        assert!(before > cap, "fixture is over the cap: {before}");
        let out = maintain_one(&mirror, cap);
        assert_eq!(out.action, Action::Reshallowed, "{out:?}");
        let after = dir_bytes(&mirror.join(".git"));
        assert!(after <= cap, "{after} > {cap}");
        assert!(mirror.join(".git/shallow").exists());
        assert_eq!(git(&mirror, &["rev-parse", "HEAD"]), git(&origin, &["rev-parse", "main"]), "still at origin's head");
    }

    #[test]
    fn still_over_the_cap_after_reshallowing_is_reported() {
        let root = tempfile::tempdir().unwrap();
        let (_, mirror) = origin_and_mirror(root.path(), 3);
        let out = maintain_one(&mirror, 1);
        assert_eq!(out.action, Action::StillOverCap, "{out:?}");
    }

    #[test]
    fn a_rewritten_origin_recloned_when_the_mirror_is_clean() {
        let root = tempfile::tempdir().unwrap();
        let (origin, mirror) = origin_and_mirror(root.path(), 3);
        // Origin rewrites history (e.g. the messages file is split, OT9).
        let work = root.path().join("work");
        git(&work, &["checkout", "-q", "--orphan", "fresh"]);
        std::fs::write(work.join("messages.md"), "split").unwrap();
        git(&work, &["add", "."]);
        git(&work, &["commit", "-qm", "fresh start"]);
        git(&work, &["push", "-q", "--force", origin.to_str().unwrap(), "fresh:main"]);
        git(&mirror, &["fetch", "-q", "origin"]);
        let out = maintain_one(&mirror, 1 << 40);
        assert_eq!(out.action, Action::Recloned, "{out:?}");
        assert_eq!(git(&mirror, &["rev-parse", "HEAD"]), git(&origin, &["rev-parse", "main"]));
    }

    #[test]
    fn a_mirror_with_local_commits_is_never_rewritten() {
        let root = tempfile::tempdir().unwrap();
        let (origin, mirror) = origin_and_mirror(root.path(), 30);
        std::fs::write(mirror.join("note.md"), "written here").unwrap();
        git(&mirror, &["add", "."]);
        git(&mirror, &["commit", "-qm", "local"]);
        let head = git(&mirror, &["rev-parse", "HEAD"]);
        let out = maintain_one(&mirror, 1);
        assert_eq!(out.action, Action::NeedsOwner, "{out:?}");
        assert_eq!(git(&mirror, &["rev-parse", "HEAD"]), head, "the local commit survives");
        let _ = origin;
    }

    #[test]
    fn a_dirty_tree_is_never_rewritten() {
        let root = tempfile::tempdir().unwrap();
        let (_, mirror) = origin_and_mirror(root.path(), 30);
        std::fs::write(mirror.join("messages.md"), "edited by hand").unwrap();
        let out = maintain_one(&mirror, 1);
        assert_eq!(out.action, Action::NeedsOwner);
        assert_eq!(std::fs::read_to_string(mirror.join("messages.md")).unwrap(), "edited by hand");
    }

    #[test]
    fn the_ops_archive_and_non_repos_are_never_touched() {
        let root = tempfile::tempdir().unwrap();
        let (_, mirror) = origin_and_mirror(root.path(), 2);
        let ops = root.path().join("ops-archive");
        std::fs::rename(&mirror, &ops).unwrap();
        assert_eq!(maintain_one(&ops, 1).action, Action::Excluded);
        assert!(config(&ops, "fetch.unpackLimit").is_empty());
        let plain = root.path().join("transcripts");
        std::fs::create_dir(&plain).unwrap();
        assert_eq!(maintain_one(&plain, 1).action, Action::NotARepo);
    }

    #[test]
    fn the_default_list_is_the_four_mirrors_under_the_share_dir() {
        let list = mirror_paths(None, Path::new("/home/u"));
        let names: Vec<_> = list.iter().map(|p| p.file_name().unwrap().to_str().unwrap()).collect();
        assert_eq!(names, ["imessage-bundle", "apple-notes-bundle", "whatsapp-bundle", "transcripts"]);
        assert!(list.iter().all(|p| p.starts_with("/home/u/.local/share/augmentagent")));
        let custom = mirror_paths(Some("/a, /b ,"), Path::new("/home/u"));
        assert_eq!(custom, [PathBuf::from("/a"), PathBuf::from("/b")]);
    }

    #[test]
    fn only_new_trouble_alerts() {
        let prev = BTreeMap::from([("/m/a".to_string(), Action::StillOverCap)]);
        let now = vec![
            Outcome { path: "/m/a".into(), action: Action::StillOverCap, config_fixed: false, git_bytes: 9, detail: String::new() },
            Outcome { path: "/m/b".into(), action: Action::NeedsOwner, config_fixed: false, git_bytes: 9, detail: String::new() },
            Outcome { path: "/m/c".into(), action: Action::Kept, config_fixed: false, git_bytes: 9, detail: String::new() },
        ];
        let alerts = new_trouble(&prev, &now);
        assert_eq!(alerts.iter().map(|o| o.path.as_str()).collect::<Vec<_>>(), ["/m/b"], "a/still-over-cap was already reported");
    }
}
