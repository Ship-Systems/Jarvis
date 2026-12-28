//! #3632: autoship can hold its own safeguards for the owner.
//!
//! A builder that fails a gate can pass it by relaxing the gate. With
//! `AUGMENTAGENT_AUTOPR_SAFEGUARD_HOLD=1|true` autoship never merges a PR that
//! touches the code which constrains it; the PR waits for a person. Off by
//! default: the owner delegated merging on 2026-12-15, so narrowing that is the
//! owner's choice. The check runs in the installed binary, outside any builder
//! session, so a PR cannot change the rule that judges it.
//!
//! Known limit: it goes by path. A safeguard moved to a new file is held once,
//! for the move, and has to be added here to stay covered. Weakened assertions
//! in other files are not detected.
use super::*;

/// One `*` stays within a path segment, as in `VERIFY_GATED_PATHS`.
const SAFEGUARD_PATHS: &[&str] = &[
    // The loop itself: merge policy, gates, reviews, scope, repair rounds.
    "crates/augmentagent-cli/src/self_improve*.rs",
    "crates/augmentagent-cli/src/autoship_*.rs",
    "crates/augmentagent-channel-core/src/autoship_*.rs",
    "autoship_verifiers/*",
    "scripts/autoship-*",
    // The checks a PR must pass, and what decides which of them run.
    ".github/workflows/*",
    "scripts/ci-*",
    // Hooks and command guards on agent sessions.
    ".claude/settings.json",
    "scripts/agent-pr-verify-gate.sh",
    "scripts/cargo-target-guard.py",
    "scripts/aa-*",
    // What a model may do: provider fallback, presets and their invariant tests.
    "crates/augmentagent-channel-core/src/fallback.rs",
    "crates/augmentagent-channel-core/src/reasoner.rs",
    "crates/augmentagent-channel-core/src/yolo*",
    // Approval, trust and autonomy.
    "crates/augmentagent-approval-discord/src/broker.rs",
    "crates/augmentagent-trust/src/*.rs",
    "crates/augmentagent-autonomy/src/*.rs",
];

pub(super) fn hold_enabled() -> bool {
    automerge_enabled_value(std::env::var("AUGMENTAGENT_AUTOPR_SAFEGUARD_HOLD").ok().as_deref())
}

/// The first safeguard file in a `--name-only` list.
fn touched(names: &str) -> Option<String> {
    names.lines().map(str::trim)
        .find(|file| SAFEGUARD_PATHS.iter().any(|pattern| glob_matches(pattern, file)))
        .map(str::to_string)
}

/// The safeguard file a branch touches, for `MergePolicy::safeguard_file`.
/// `None` without reading anything while the hold is off. A diff that cannot
/// be read is held.
pub(super) async fn in_worktree(worktree: &Path) -> Option<String> {
    if !hold_enabled() { return None; }
    read_worktree(worktree).await
}

async fn read_worktree(worktree: &Path) -> Option<String> {
    // --no-renames lists the old path too, so moving a safeguard away is seen.
    match run("git", &["diff", "--name-only", "--no-renames", "origin/main...HEAD"], worktree).await {
        Ok((true, names, _)) => touched(&names),
        _ => Some(UNREADABLE_DIFF.to_string()),
    }
}

/// The same for an open PR, from GitHub.
pub(super) async fn in_pr(repo_root: &Path, gh: &str, pr: u64) -> Option<String> {
    if !hold_enabled() { return None; }
    read_pr(repo_root, gh, pr).await
}

pub(super) async fn read_pr(repo_root: &Path, gh: &str, pr: u64) -> Option<String> {
    // `gh pr diff --name-only` omits the old path of a rename.
    let endpoint = format!("repos/{{owner}}/{{repo}}/pulls/{pr}/files?per_page=100");
    match run(gh, &["api", "--paginate", &endpoint, "--jq", ".[] | .filename, (.previous_filename // empty)"], repo_root).await {
        // GitHub lists at most 3000 files; a longer diff is not fully known.
        Ok((true, names, _)) if !names.trim().is_empty() && names.lines().count() < 3000 => touched(&names),
        _ => Some(UNREADABLE_DIFF.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn safeguards_are_named_and_ordinary_changes_are_not() {
        for file in ["crates/augmentagent-cli/src/self_improve.rs",
            "crates/augmentagent-cli/src/self_improve_safeguards.rs",
            "crates/augmentagent-cli/src/autoship_review.rs",
            "crates/augmentagent-channel-core/src/fallback.rs",
            "crates/augmentagent-channel-core/src/reasoner.rs",
            "crates/augmentagent-approval-discord/src/broker.rs",
            "crates/augmentagent-trust/src/gate.rs",
            "crates/augmentagent-autonomy/src/gate.rs",
            ".github/workflows/targeted.yml", "scripts/ci-contract.json", "scripts/ci-contract.py",
            "scripts/agent-pr-verify-gate.sh", "scripts/cargo-target-guard.py", "scripts/aa-journal-guard.sh",
            ".claude/settings.json"] {
            assert_eq!(touched(&format!("README.md\n{file}\n")).as_deref(), Some(file));
        }
        assert_eq!(touched("crates/augmentagent-store/src/store.rs\nscripts/daily-digest.sh\ndocs/DISK.md\nCargo.lock\n"), None);
        // Known limit: only the listed files, not every test that pins them.
        assert_eq!(touched("crates/augmentagent-channel-core/tests/capability_inventory.rs\n"), None);
    }

    /// A pattern whose files were renamed away would protect nothing.
    #[test]
    fn every_pattern_still_matches_a_file() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        for pattern in SAFEGUARD_PATHS {
            let (dir, _) = pattern.rsplit_once('/').unwrap();
            let found = std::fs::read_dir(root.join(dir)).unwrap_or_else(|e| panic!("{pattern}: {e}"))
                .any(|entry| glob_matches(pattern, &format!("{dir}/{}", entry.unwrap().file_name().to_string_lossy())));
            assert!(found, "{pattern} matches nothing");
        }
    }

    fn fake_gh(dir: &Path, body: &str) -> String {
        let gh = dir.join("gh");
        augmentagent_test_support::write_executable(&gh, format!("#!/bin/sh\n{body}\n")).unwrap();
        gh.to_string_lossy().into_owned()
    }

    #[tokio::test]
    async fn a_pr_whose_files_are_unknown_is_held() {
        let dir = tempfile::tempdir().unwrap();
        for body in ["exit 1", "exit 0", "yes docs/a.md | head -3000"] {
            let gh = fake_gh(dir.path(), body);
            assert_eq!(read_pr(dir.path(), &gh, 7).await.as_deref(), Some(UNREADABLE_DIFF), "{body}");
        }
        let missing = dir.path().join("none").to_string_lossy().into_owned();
        assert_eq!(read_pr(dir.path(), &missing, 7).await.as_deref(), Some(UNREADABLE_DIFF));
        let gh = fake_gh(dir.path(), "echo docs/new-name.sh; echo scripts/aa-journal-guard.sh");
        assert_eq!(read_pr(dir.path(), &gh, 7).await.as_deref(), Some("scripts/aa-journal-guard.sh"));
        assert_eq!(read_pr(dir.path(), &fake_gh(dir.path(), "echo docs/a.md"), 7).await, None);
    }

    /// Off by default: nothing is read, so nothing is held.
    #[tokio::test]
    async fn the_hold_is_off_unless_it_is_set() {
        assert!(std::env::var_os("AUGMENTAGENT_AUTOPR_SAFEGUARD_HOLD").is_none());
        assert!(!hold_enabled());
        assert_eq!(in_pr(Path::new("/nonexistent"), "/nonexistent/gh", 7).await, None);
        assert_eq!(in_worktree(Path::new("/nonexistent")).await, None);
    }

    #[tokio::test]
    async fn moving_a_safeguard_away_is_still_seen() {
        let dir = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git").current_dir(dir.path())
                .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"]).args(args).output().unwrap();
            assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
        };
        assert_eq!(read_worktree(dir.path()).await.as_deref(), Some(UNREADABLE_DIFF), "not a repository");
        git(&["init", "-q", "-b", "main"]);
        std::fs::create_dir(dir.path().join("scripts")).unwrap();
        std::fs::write(dir.path().join("scripts/aa-guard.sh"), "a guard long enough to be seen as a rename\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "base"]);
        git(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
        assert_eq!(read_worktree(dir.path()).await, None);
        git(&["mv", "scripts/aa-guard.sh", "guard.sh"]);
        git(&["commit", "-qm", "move"]);
        assert_eq!(read_worktree(dir.path()).await.as_deref(), Some("scripts/aa-guard.sh"));
    }
}
