//! `registry apply` (#3495, spec D2/D3/D8/D9): retention for bulky paths that
//! nothing else owns, applied hourly in the prune pass.
//!
//! - Claude transcripts idle past `claude_archive_days` move, a session at a
//!   time (`<id>.jsonl` and its `<id>/` dir), to the archive volume; a
//!   symlink stays at each old path so readers and `claude --resume` still
//!   find them.
//! - Tool caches are held under a group cap, oldest first.
//! - Safety copies (hand-made backups) move to
//!   `/mnt/archive/augmentagent/backups/<kind>/`, keeping the last three or
//!   anything under 30 days, within 20 GiB per kind.
//!
//! Nothing is ever written under an archive path that is not a real mount:
//! an unmounted archive would otherwise fill the root volume it protects.
//! A file some process holds open is skipped.

use std::path::{Path, PathBuf};

use serde::Serialize;

pub const GIB: u64 = 1024 * 1024 * 1024;
pub const ARCHIVE_MIN_FREE: u64 = 50 * GIB;
pub const MAX_MOVES_PER_PASS: usize = 2000;
pub const CACHE_CAP: u64 = 6 * GIB;
pub const BACKUP_KEEP: usize = 3;
pub const BACKUP_KEEP_DAYS: f64 = 30.0;
pub const BACKUP_KIND_CAP: u64 = 20 * GIB;

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Step {
    pub entry: &'static str,
    pub path: String,
    pub action: String,
    pub bytes: u64,
}

/// D9: archive before Claude Code's own cleanup deletes the transcript.
/// `cleanupPeriodDays` unset means its default of 30. `None` means there is
/// under a week of margin: skip and say so.
pub fn claude_archive_days(cleanup_period_days: Option<u32>) -> Option<u32> {
    let days = cleanup_period_days.unwrap_or(30).saturating_sub(9).min(21);
    (days >= 7).then_some(days)
}

pub fn cleanup_period(settings_json: &str) -> Option<u32> {
    let v: serde_json::Value = serde_json::from_str(settings_json).ok()?;
    v.get("cleanupPeriodDays")?.as_u64().map(|d| d.min(u32::MAX as u64) as u32)
}

fn statvfs_free(path: &Path) -> Option<u64> {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    // SAFETY: valid NUL-terminated path; `buf` is written by a successful call.
    let mut buf: libc::statvfs = unsafe { std::mem::zeroed() };
    (unsafe { libc::statvfs(c.as_ptr(), &mut buf) } == 0).then(|| (buf.f_bavail as u64).saturating_mul(buf.f_frsize as u64))
}

/// The archive root must be a mounted volume (its device differs from its
/// parent's) with room. Anything else is refused, never written to.
pub fn archive_ready(root: &Path) -> Result<(), String> {
    use std::os::unix::fs::MetadataExt;
    let here = std::fs::metadata(root).map_err(|e| format!("{}: {e}", root.display()))?;
    let parent = root.parent().ok_or("archive root has no parent")?;
    let up = std::fs::metadata(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    if here.dev() == up.dev() {
        return Err(format!("{} is not a mounted volume", root.display()));
    }
    let free = statvfs_free(root).ok_or("cannot measure archive free space")?;
    if free < ARCHIVE_MIN_FREE {
        return Err(format!("{} has under 50 GiB free", root.display()));
    }
    Ok(())
}

/// Some process holds `path` open (a `/proc/*/fd` link resolves to it).
pub fn held_open(path: &Path) -> bool {
    let Ok(procs) = std::fs::read_dir("/proc") else { return true };
    procs.filter_map(Result::ok).any(|p| {
        std::fs::read_dir(p.path().join("fd"))
            .map(|fds| fds.filter_map(Result::ok).any(|fd| std::fs::read_link(fd.path()).is_ok_and(|t| t == path)))
            .unwrap_or(false)
    })
}

fn bytes_of(path: &Path) -> u64 {
    match std::fs::symlink_metadata(path) {
        Ok(m) if m.is_dir() => std::fs::read_dir(path).map(|it| it.filter_map(Result::ok).map(|e| bytes_of(&e.path())).sum()).unwrap_or(0),
        Ok(m) if m.is_file() => m.len(),
        _ => 0,
    }
}

/// Newest mtime (or atime) of the files in a tree. Directory timestamps are
/// ignored: creating or listing an entry touches them.
fn newest(path: &Path, atime: bool) -> Option<SystemTime> {
    let m = std::fs::symlink_metadata(path).ok()?;
    if m.is_dir() {
        return std::fs::read_dir(path).ok()?.filter_map(Result::ok).filter_map(|e| newest(&e.path(), atime)).max();
    }
    if atime { m.accessed().ok() } else { m.modified().ok() }
}

use std::time::SystemTime;

/// Days since anything in `path` changed; `None` when it holds no files.
fn idle_days(path: &Path) -> Option<f64> {
    newest(path, false).map(|t| SystemTime::now().duration_since(t).unwrap_or_default().as_secs_f64() / 86400.0)
}

/// Copy a tree preserving mtimes, then remove the source. Rename first when
/// both sides share a volume.
fn move_path(src: &Path, dst: &Path) -> std::io::Result<()> {
    if std::fs::rename(src, dst).is_ok() {
        return Ok(());
    }
    copy_tree(src, dst)?;
    if std::fs::symlink_metadata(src)?.is_dir() { std::fs::remove_dir_all(src) } else { std::fs::remove_file(src) }
}

fn copy_tree(src: &Path, dst: &Path) -> std::io::Result<()> {
    let m = std::fs::symlink_metadata(src)?;
    if m.is_dir() {
        std::fs::create_dir_all(dst)?;
        for e in std::fs::read_dir(src)? {
            let e = e?;
            copy_tree(&e.path(), &dst.join(e.file_name()))?;
        }
    } else if m.file_type().is_symlink() {
        std::os::unix::fs::symlink(std::fs::read_link(src)?, dst)?;
    } else {
        std::fs::copy(src, dst)?;
        let f = std::fs::File::options().write(true).open(dst)?;
        f.set_modified(m.modified()?)?;
        f.sync_all()?;
    }
    Ok(())
}

/// D8/D9: move each idle session (`<id>.jsonl` plus its `<id>/` dir) under
/// `archive/<project>/`, leaving symlinks behind. Oldest first, bounded.
pub fn archive_transcripts(projects: &Path, archive: &Path, days: u32, dry_run: bool, held: &dyn Fn(&Path) -> bool) -> Vec<Step> {
    let mut sessions: Vec<(f64, PathBuf, PathBuf)> = Vec::new();
    for project in std::fs::read_dir(projects).into_iter().flatten().filter_map(Result::ok) {
        if !project.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        for e in std::fs::read_dir(project.path()).into_iter().flatten().filter_map(Result::ok) {
            let path = e.path();
            let real_file = std::fs::symlink_metadata(&path).is_ok_and(|m| m.is_file());
            if !real_file || path.extension().and_then(|x| x.to_str()) != Some("jsonl") {
                continue;
            }
            let dir = path.with_extension("");
            let idle = idle_days(&path).unwrap_or(0.0).min(idle_days(&dir).unwrap_or(f64::MAX));
            if idle > days as f64 {
                sessions.push((idle, path, project.path()));
            }
        }
    }
    sessions.sort_by(|a, b| b.0.total_cmp(&a.0));
    let mut steps = Vec::new();
    for (_, jsonl, project) in sessions.into_iter().take(MAX_MOVES_PER_PASS) {
        let canonical = jsonl.canonicalize().unwrap_or_else(|_| jsonl.clone());
        if held(&canonical) {
            continue;
        }
        let dir = jsonl.with_extension("");
        let bytes = bytes_of(&jsonl) + bytes_of(&dir);
        let dest = archive.join(project.file_name().unwrap_or_default());
        if dry_run {
            steps.push(Step { entry: "claude-transcripts", path: jsonl.display().to_string(), action: "would archive".into(), bytes });
            continue;
        }
        let moved = (|| -> std::io::Result<()> {
            std::fs::create_dir_all(&dest)?;
            for item in [&jsonl, &dir] {
                if std::fs::symlink_metadata(item).is_ok() {
                    let target = dest.join(item.file_name().unwrap_or_default());
                    move_path(item, &target)?;
                    std::os::unix::fs::symlink(&target, item)?;
                }
            }
            Ok(())
        })();
        steps.push(Step {
            entry: "claude-transcripts",
            path: jsonl.display().to_string(),
            action: match moved {
                Ok(()) => "archived".into(),
                Err(e) => format!("failed: {e}"),
            },
            bytes,
        });
    }
    steps
}

/// D8: keep the cache units under `cap`, removing the least recently used
/// (newest access in the unit) first.
pub fn trim_caches(units: &[PathBuf], cap: u64, dry_run: bool, held: &dyn Fn(&Path) -> bool) -> Vec<Step> {
    let mut sized: Vec<(Option<SystemTime>, u64, &PathBuf)> = units.iter().filter(|u| u.exists()).map(|u| (newest(u, true), bytes_of(u), u)).collect();
    let mut total: u64 = sized.iter().map(|s| s.1).sum();
    if total <= cap {
        return Vec::new();
    }
    sized.sort_by_key(|s| s.0);
    let mut steps = Vec::new();
    for (_, bytes, unit) in sized {
        if total <= cap {
            break;
        }
        if held(unit) {
            continue;
        }
        let action = if dry_run {
            "would delete".to_string()
        } else {
            match std::fs::remove_dir_all(unit) {
                Ok(()) => "deleted".into(),
                Err(e) => format!("failed: {e}"),
            }
        };
        total = total.saturating_sub(bytes);
        steps.push(Step { entry: "tool-caches", path: unit.display().to_string(), action, bytes });
    }
    steps
}

#[derive(Debug, Clone, PartialEq)]
pub struct Backup {
    pub path: PathBuf,
    pub age_s: f64,
    pub bytes: u64,
}

/// D3: keep the newest three or anything under 30 days, then hold the kind
/// under its cap, newest first. Returns what goes, newest first.
pub fn backups_to_drop(mut set: Vec<Backup>, cap: u64) -> Vec<Backup> {
    set.sort_by(|a, b| a.age_s.total_cmp(&b.age_s));
    let mut kept_bytes = 0u64;
    let mut drop = Vec::new();
    for (i, b) in set.into_iter().enumerate() {
        let wanted = i < BACKUP_KEEP || b.age_s < BACKUP_KEEP_DAYS * 86400.0;
        if wanted && kept_bytes + b.bytes <= cap {
            kept_bytes += b.bytes;
        } else {
            drop.push(b);
        }
    }
    drop
}

/// The kind of a known safety copy (D3), by file name.
pub fn kind_of(name: &str) -> Option<&'static str> {
    if !name.ends_with(".zst") {
        return None;
    }
    if name.starts_with("autopr-workflow.") && name.contains("frozen") {
        Some("autopr-frozen")
    } else if name.starts_with("data.db.bak-discord-reset") {
        Some("discord-reset")
    } else if name.starts_with("before-guild-binding-") {
        Some("phone-rollout-before-guild-binding")
    } else {
        None
    }
}

fn safety_copies(state: &Path) -> Vec<PathBuf> {
    let mut dirs = vec![state.to_path_buf(), state.join("backups")];
    dirs.extend(std::fs::read_dir(state).into_iter().flatten().filter_map(Result::ok).map(|e| e.path()).filter(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("phone-rollout-"))));
    dirs.iter()
        .flat_map(|d| std::fs::read_dir(d).into_iter().flatten().filter_map(Result::ok).map(|e| e.path()))
        .filter(|p| std::fs::symlink_metadata(p).is_ok_and(|m| m.is_file()))
        .filter(|p| p.file_name().and_then(|n| n.to_str()).and_then(kind_of).is_some())
        .collect()
}

fn move_safety_copies(state: &Path, backups: &Path, dry_run: bool, held: &dyn Fn(&Path) -> bool) -> Vec<Step> {
    let mut steps = Vec::new();
    for src in safety_copies(state) {
        let name = src.file_name().and_then(|n| n.to_str()).unwrap_or_default().to_string();
        let Some(kind) = kind_of(&name) else { continue };
        if held(&src) {
            continue;
        }
        let dest = backups.join(kind).join(&name);
        let bytes = bytes_of(&src);
        let action = if dry_run {
            "would move to archive".to_string()
        } else {
            match std::fs::create_dir_all(backups.join(kind)).and_then(|_| move_path(&src, &dest)) {
                Ok(()) => format!("moved to {}", dest.display()),
                Err(e) => format!("failed: {e}"),
            }
        };
        steps.push(Step { entry: "safety-copies", path: src.display().to_string(), action, bytes });
    }
    // Retention per kind.
    for kind_dir in std::fs::read_dir(backups).into_iter().flatten().filter_map(Result::ok).map(|e| e.path()).filter(|p| p.is_dir()) {
        let set: Vec<Backup> = std::fs::read_dir(&kind_dir)
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
            .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
            .map(|e| Backup { path: e.path(), age_s: idle_days(&e.path()).unwrap_or(0.0) * 86400.0, bytes: bytes_of(&e.path()) })
            .collect();
        for b in backups_to_drop(set, BACKUP_KIND_CAP) {
            let action = if dry_run { "would delete (retention)".to_string() } else { std::fs::remove_file(&b.path).map(|_| "deleted (retention)".to_string()).unwrap_or_else(|e| format!("failed: {e}")) };
            steps.push(Step { entry: "safety-copies", path: b.path.display().to_string(), action, bytes: b.bytes });
        }
    }
    steps
}

/// The tool caches held under [`CACHE_CAP`], one path per version or profile.
pub fn cache_units(home: &Path) -> Vec<PathBuf> {
    let cache = home.join(".cache");
    let mut units: Vec<PathBuf> = ["ms-playwright", "deno", "pip", "node-gyp"]
        .iter()
        .flat_map(|d| std::fs::read_dir(cache.join(d)).into_iter().flatten().filter_map(Result::ok).map(|e| e.path()))
        .collect();
    units.extend(std::fs::read_dir(cache.join("google-chrome")).into_iter().flatten().filter_map(Result::ok).map(|e| e.path().join("Cache")).filter(|p| p.is_dir()));
    units
}

/// Entry point for `augmentagent registry apply`.
pub async fn run(dry_run: bool, json: bool) -> anyhow::Result<i32> {
    let home = std::env::var_os("HOME").map(PathBuf::from).ok_or_else(|| anyhow::anyhow!("no HOME"))?;
    let state = augmentagent_channel_core::state_dir::state_dir().ok_or_else(|| anyhow::anyhow!("no state dir"))?;
    let archive_root = std::env::var_os("AUGMENTAGENT_ARCHIVE_ROOT").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/mnt/archive"));
    let held = |p: &Path| held_open(p);
    let mut steps = Vec::new();
    let mut notes = Vec::new();

    match archive_ready(&archive_root) {
        Ok(()) => {
            let settings = std::fs::read_to_string(home.join(".claude/settings.json")).ok();
            match claude_archive_days(settings.as_deref().and_then(cleanup_period)) {
                Some(days) => steps.extend(archive_transcripts(&home.join(".claude/projects"), &archive_root.join("claude-transcripts"), days, dry_run, &held)),
                None => notes.push("claude-transcripts skipped: cleanupPeriodDays leaves under 7 days to archive".to_string()),
            }
            steps.extend(move_safety_copies(&state, &archive_root.join("augmentagent/backups"), dry_run, &held));
        }
        Err(why) => notes.push(format!("archive entries skipped: {why}")),
    }

    let units = cache_units(&home);
    steps.extend(trim_caches(&units, CACHE_CAP, dry_run, &held));

    let report_only: Vec<(String, u64)> = ["sessions", "task-evidence", "packages"]
        .iter()
        .map(|d| (format!("~/.codex/{d}"), bytes_of(&home.join(".codex").join(d))))
        .collect();
    let record = serde_json::json!({ "at": chrono::Utc::now().to_rfc3339(), "dry_run": dry_run, "steps": steps, "notes": notes, "report_only": report_only });
    if !dry_run {
        let _ = std::fs::write(state.join("registry-last.json"), serde_json::to_string_pretty(&record)?);
    }
    if json {
        println!("{}", serde_json::to_string_pretty(&record)?);
    } else {
        let moved: u64 = steps.iter().filter(|s| !s.action.starts_with("failed")).map(|s| s.bytes).sum();
        println!("registry apply: {} step(s), {:.2} GiB{}", steps.len(), moved as f64 / GIB as f64, if dry_run { " (dry run)" } else { "" });
        for n in &notes {
            println!("  note: {n}");
        }
        for s in steps.iter().filter(|s| s.action.starts_with("failed")) {
            println!("  {} {}: {}", s.entry, s.path, s.action);
        }
    }
    Ok(0)
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, SystemTime};

    fn age(path: &Path, days: u64) {
        let t = SystemTime::now() - Duration::from_secs(days * 86400);
        std::fs::File::options().write(true).open(path).unwrap().set_modified(t).unwrap();
    }

    #[test]
    fn archive_days_stay_ahead_of_claude_cleanup() {
        assert_eq!(claude_archive_days(None), Some(21), "unset: Claude Code deletes at 30 d");
        assert_eq!(claude_archive_days(Some(30)), Some(21));
        assert_eq!(claude_archive_days(Some(20)), Some(11));
        assert_eq!(claude_archive_days(Some(365)), Some(21));
        assert_eq!(claude_archive_days(Some(15)), None, "under 7 days of margin: skip and warn");
        assert_eq!(cleanup_period(r#"{"cleanupPeriodDays": 20, "x": 1}"#), Some(20));
        assert_eq!(cleanup_period(r#"{"model": "opus"}"#), None);
        assert_eq!(cleanup_period("not json"), None);
    }

    fn projects() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let root = tempfile::tempdir().unwrap();
        let projects = root.path().join("projects");
        let archive = root.path().join("archive");
        std::fs::create_dir_all(projects.join("-home-u-proj/old-id")).unwrap();
        std::fs::create_dir_all(&archive).unwrap();
        std::fs::write(projects.join("-home-u-proj/old-id.jsonl"), "{\"a\":1}\n").unwrap();
        std::fs::write(projects.join("-home-u-proj/old-id/tool-result.txt"), "r").unwrap();
        age(&projects.join("-home-u-proj/old-id.jsonl"), 40);
        age(&projects.join("-home-u-proj/old-id/tool-result.txt"), 40);
        std::fs::write(projects.join("-home-u-proj/new-id.jsonl"), "{}\n").unwrap();
        (root, projects, archive)
    }

    #[test]
    fn an_idle_session_moves_with_its_dir_and_leaves_symlinks() {
        let (_root, projects, archive) = projects();
        let steps = archive_transcripts(&projects, &archive, 21, false, &|_| false);
        assert_eq!(steps.len(), 1, "{steps:?}");
        let old = projects.join("-home-u-proj/old-id.jsonl");
        assert!(old.symlink_metadata().unwrap().file_type().is_symlink());
        assert_eq!(std::fs::read_to_string(&old).unwrap(), "{\"a\":1}\n", "still readable at the old path");
        assert!(archive.join("-home-u-proj/old-id.jsonl").is_file());
        assert!(archive.join("-home-u-proj/old-id/tool-result.txt").is_file());
        assert!(projects.join("-home-u-proj/old-id").symlink_metadata().unwrap().file_type().is_symlink());
        assert!(projects.join("-home-u-proj/new-id.jsonl").symlink_metadata().unwrap().is_file(), "recent session untouched");
        assert!(archive_transcripts(&projects, &archive, 21, false, &|_| false).is_empty(), "a symlink is never moved again");
    }

    #[test]
    fn an_open_transcript_and_a_dry_run_are_left_in_place() {
        let (_root, projects, archive) = projects();
        assert!(archive_transcripts(&projects, &archive, 21, false, &|_| true).is_empty());
        let dry = archive_transcripts(&projects, &archive, 21, true, &|_| false);
        assert_eq!(dry.len(), 1);
        assert!(dry[0].action.starts_with("would"));
        assert!(projects.join("-home-u-proj/old-id.jsonl").symlink_metadata().unwrap().is_file());
    }

    #[test]
    fn an_archive_that_is_not_a_real_mount_is_refused() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("mnt-archive");
        std::fs::create_dir(&dir).unwrap();
        assert!(archive_ready(&dir).is_err(), "a plain directory is not the archive volume");
        assert!(archive_ready(&root.path().join("missing")).is_err());
    }

    #[test]
    fn caches_are_trimmed_oldest_first_to_the_cap() {
        let root = tempfile::tempdir().unwrap();
        for (name, days) in [("a", 30), ("b", 10), ("c", 1)] {
            let d = root.path().join(name);
            std::fs::create_dir(&d).unwrap();
            std::fs::write(d.join("blob"), vec![0u8; 1000]).unwrap();
            let t = SystemTime::now() - Duration::from_secs(days * 86400);
            std::fs::File::options().write(true).open(d.join("blob")).unwrap().set_times(std::fs::FileTimes::new().set_accessed(t).set_modified(t)).unwrap();
        }
        let dirs = vec![root.path().join("a"), root.path().join("b"), root.path().join("c")];
        let steps = trim_caches(&dirs, 2500, false, &|_| false);
        assert_eq!(steps.iter().map(|s| s.path.rsplit('/').next().unwrap().to_string()).collect::<Vec<_>>(), ["a"], "{steps:?}");
        assert!(!root.path().join("a").exists() && root.path().join("b").exists());
        assert!(trim_caches(&dirs, 1 << 40, false, &|_| false).is_empty(), "under the cap: nothing");
    }

    #[test]
    fn backups_keep_three_or_young_within_the_kind_cap() {
        let day = 86400.0;
        let b = |name: &str, age_days: f64, bytes: u64| Backup { path: PathBuf::from(name), age_s: age_days * day, bytes };
        let set = vec![b("1", 90.0, 10), b("2", 80.0, 10), b("3", 70.0, 10), b("4", 60.0, 10), b("5", 5.0, 10)];
        let drop = backups_to_drop(set, 1 << 40);
        assert_eq!(drop.iter().map(|b| b.path.to_str().unwrap()).collect::<Vec<_>>(), ["2", "1"], "newest three kept; 5 is young anyway");
        let big = vec![b("new", 1.0, 15 * GIB), b("older", 2.0, 15 * GIB)];
        assert_eq!(backups_to_drop(big, BACKUP_KIND_CAP).iter().map(|b| b.path.to_str().unwrap()).collect::<Vec<_>>(), ["older"], "the cap wins over age");
    }

    #[test]
    fn the_existing_safety_copies_have_kinds() {
        assert_eq!(kind_of("autopr-workflow.legion-frozen.sqlite3.zst"), Some("autopr-frozen"));
        assert_eq!(kind_of("data.db.bak-discord-reset-202611281641.zst"), Some("discord-reset"));
        assert_eq!(kind_of("before-guild-binding-1792688054.tar.zst"), Some("phone-rollout-before-guild-binding"));
        assert_eq!(kind_of("stderr.log"), None);
    }

    /// #2983: without /proc nothing is ever moved or expired as unused.
    #[cfg(not(target_os = "linux"))]
    #[test]
    fn a_file_counts_as_open_where_that_cannot_be_checked() {
        assert!(held_open(Path::new("/nonexistent/never-opened")));
    }

    #[test]
    #[cfg_attr(not(target_os = "linux"), ignore = "open files are only visible in /proc; elsewhere every file counts as open")]
    fn open_files_are_seen_through_proc() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("held.jsonl");
        std::fs::write(&path, "x").unwrap();
        let canonical = path.canonicalize().unwrap();
        let _held = std::fs::File::open(&path).unwrap();
        assert!(held_open(&canonical), "this test process holds it");
        drop(_held);
        assert!(!held_open(&canonical));
    }
}
