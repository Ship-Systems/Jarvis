//! `disk scan` (#3495, spec D6): what fills the disk, and what is growing that
//! nothing owns.
//!
//! Runs hourly in the prune pass and writes `disk-scan.json`, which `resource
//! watch` folds into its status file. It only measures; it never removes.
//!
//! - **Top consumers:** bytes per registry entry (a path some retention rule
//!   or another prune step already owns).
//! - **Unowned growth:** a path outside every entry that grew by 500 MiB or
//!   more since the previous scan. Paths are cut at depth 3 under `$HOME` and
//!   depth 2 under the store and build volumes. The first scan has nothing to
//!   compare with and reports none.
//!
//! Limits: growth is per scan, so a path that grows by less than the threshold
//! every hour is never reported. Symlinks are not followed and a walk stays on
//! the volume it started on.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

const MIB: u64 = 1024 * 1024;
pub const FILE: &str = "disk-scan.json";
pub const GROWTH_MIN: u64 = 500 * MIB;
pub const TOP: usize = 20;
/// Smaller paths are left out of the stored baseline, so one of them reads as
/// zero next time. That overstates growth by under 1 MiB.
const BASELINE_MIN: u64 = MIB;
/// A scan that runs longer is cut off; the previous baseline stays.
const DEADLINE: Duration = Duration::from_secs(20 * 60);

/// A path with a known owner.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub name: String,
    pub path: PathBuf,
}

/// Where to look for unowned paths, and how deep paths are told apart.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Area {
    pub root: PathBuf,
    pub depth: usize,
    /// Also flag large backups and databases at any depth (D3's backstop).
    pub backstop: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Consumer {
    pub entry: String,
    pub path: String,
    pub bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Growth {
    pub path: String,
    pub bytes: u64,
    /// Bytes gained since the previous scan.
    pub delta: u64,
    /// `growth`, or `backup-or-database` for a large file of that kind, which
    /// is listed on every scan until something owns it.
    pub kind: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Scan {
    pub schema: u32,
    pub at: String,
    /// False when the walk was cut off: nothing is reported as growth then.
    pub complete: bool,
    pub top_consumers: Vec<Consumer>,
    pub unowned_growth: Vec<Growth>,
    /// Unowned sizes the next scan compares with.
    pub baseline: BTreeMap<String, u64>,
}

struct Walk {
    /// Hard links are counted once per scan.
    linked: HashSet<(u64, u64)>,
    until: Instant,
}

struct CutOff;

impl Walk {
    /// Allocated bytes under `path` on its own volume. Files matching the
    /// backstop are added to `flagged`.
    fn bytes(&mut self, path: &Path, dev: u64, owned: &BTreeSet<PathBuf>, flagged: &mut Option<&mut BTreeMap<String, u64>>) -> Result<u64, CutOff> {
        use std::os::unix::fs::MetadataExt;
        if Instant::now() >= self.until {
            return Err(CutOff);
        }
        if owned.contains(path) {
            return Ok(0);
        }
        let Ok(meta) = std::fs::symlink_metadata(path) else { return Ok(0) };
        if meta.dev() != dev {
            return Ok(0);
        }
        let own = meta.blocks().saturating_mul(512);
        if !meta.is_dir() {
            if meta.nlink() > 1 && !self.linked.insert((meta.dev(), meta.ino())) {
                return Ok(0);
            }
            if own >= GROWTH_MIN && meta.is_file() && backup_or_database(path) {
                if let Some(flagged) = flagged {
                    flagged.insert(path.display().to_string(), own);
                }
            }
            return Ok(own);
        }
        let mut total = own;
        for child in children(path) {
            total += self.bytes(&child, dev, owned, flagged)?;
        }
        Ok(total)
    }

    /// Sizes of the unowned paths under `dir`, cut at `depth` levels.
    fn units(&mut self, dir: &Path, depth: usize, dev: u64, owned: &BTreeSet<PathBuf>, flagged: &mut Option<&mut BTreeMap<String, u64>>, out: &mut BTreeMap<String, u64>) -> Result<(), CutOff> {
        for child in children(dir) {
            if owned.contains(&child) {
                continue;
            }
            let is_dir = std::fs::symlink_metadata(&child).is_ok_and(|m| m.is_dir());
            if is_dir && depth > 1 {
                self.units(&child, depth - 1, dev, owned, flagged, out)?;
                continue;
            }
            let bytes = self.bytes(&child, dev, owned, flagged)?;
            if bytes >= BASELINE_MIN {
                out.insert(child.display().to_string(), bytes);
            }
        }
        Ok(())
    }
}

fn children(dir: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(dir).into_iter().flatten().filter_map(Result::ok).map(|e| e.path()).collect()
}

/// `*.bak*`, `*.sqlite3*` or `*.db*`.
fn backup_or_database(path: &Path) -> bool {
    path.file_name().and_then(|n| n.to_str()).is_some_and(|n| [".bak", ".sqlite3", ".db"].iter().any(|part| n.contains(part)))
}

/// Largest first, at most [`TOP`]. A path new since the last scan grew from
/// zero. `None` for the baseline means there is nothing to compare with.
fn growth(before: Option<&BTreeMap<String, u64>>, now: &BTreeMap<String, u64>, flagged: &BTreeMap<String, u64>) -> Vec<Growth> {
    let Some(before) = before else { return Vec::new() };
    let delta = |path: &String, bytes: u64| bytes.saturating_sub(before.get(path).copied().unwrap_or(0));
    let mut found: Vec<Growth> = now
        .iter()
        .filter(|(path, bytes)| delta(path, **bytes) >= GROWTH_MIN && !flagged.contains_key(*path))
        .map(|(path, bytes)| Growth { path: path.clone(), bytes: *bytes, delta: delta(path, *bytes), kind: "growth".into() })
        .chain(flagged.iter().map(|(path, bytes)| Growth { path: path.clone(), bytes: *bytes, delta: delta(path, *bytes), kind: "backup-or-database".into() }))
        .collect();
    found.sort_by(|a, b| (b.delta, b.bytes).cmp(&(a.delta, a.bytes)).then_with(|| a.path.cmp(&b.path)));
    found.truncate(TOP);
    found
}

/// Measure every entry and area. `previous` is the last scan, if it can be
/// read.
pub fn scan(entries: &[Entry], areas: &[Area], previous: Option<&Scan>, at: String, limit: Duration) -> Scan {
    use std::os::unix::fs::MetadataExt;
    let mut walk = Walk { linked: HashSet::new(), until: Instant::now() + limit };
    let owned: BTreeSet<PathBuf> = entries.iter().map(|e| e.path.clone()).collect();
    let mut consumers = Vec::new();
    let mut now = BTreeMap::new();
    let mut flagged = BTreeMap::new();
    let done = (|| -> Result<(), CutOff> {
        for entry in entries {
            // An entry inside another one is counted by itself, not twice.
            let mut others = owned.clone();
            others.remove(&entry.path);
            let Ok(meta) = std::fs::symlink_metadata(&entry.path) else { continue };
            let bytes = walk.bytes(&entry.path, meta.dev(), &others, &mut None)?;
            if bytes > 0 {
                consumers.push(Consumer { entry: entry.name.clone(), path: entry.path.display().to_string(), bytes });
            }
        }
        for area in areas {
            let Ok(meta) = std::fs::metadata(&area.root) else { continue };
            let mut flags = area.backstop.then_some(&mut flagged);
            walk.units(&area.root, area.depth, meta.dev(), &owned, &mut flags, &mut now)?;
        }
        Ok(())
    })();
    consumers.sort_by(|a: &Consumer, b| b.bytes.cmp(&a.bytes).then_with(|| a.path.cmp(&b.path)));
    consumers.truncate(TOP);
    let before = previous.map(|p| &p.baseline);
    match done {
        Ok(()) => {
            let unowned_growth = growth(before, &now, &flagged);
            // Flagged files sit below the unit that holds them, so they keep
            // their own baseline.
            now.extend(flagged);
            Scan { schema: 1, at, complete: true, top_consumers: consumers, unowned_growth, baseline: now }
        }
        Err(CutOff) => Scan { schema: 1, at, complete: false, top_consumers: consumers, unowned_growth: Vec::new(), baseline: before.cloned().unwrap_or_default() },
    }
}

/// The last scan, or `None` when there is none this version can read.
pub fn read(state: &Path) -> Option<Scan> {
    serde_json::from_str::<Scan>(&std::fs::read_to_string(state.join(FILE)).ok()?).ok().filter(|s| s.schema == 1)
}

/// Everything another rule or prune step already owns.
fn entries(repo: &Path, home: &Path, state: &Path, archive: &Path) -> Vec<Entry> {
    let mut out: Vec<Entry> = Vec::new();
    let mut add = |name: &str, path: PathBuf| {
        if path.exists() && !out.iter().any(|e| e.path == path) {
            out.push(Entry { name: name.to_string(), path });
        }
    };
    add("claude-transcripts", home.join(".claude/projects"));
    for dir in ["sessions", "task-evidence", "packages"] {
        add(&format!("codex-{dir}"), home.join(".codex").join(dir));
    }
    for unit in crate::registry::cache_units(home) {
        add("tool-caches", unit);
    }
    add("safety-copies", archive.join("augmentagent/backups"));
    for mirror in crate::mirrors::mirror_paths(std::env::var(crate::mirrors::MIRRORS_ENV).ok().as_deref(), home) {
        add("channel-mirrors", mirror);
    }
    let share = home.join(".local/share/augmentagent");
    if let Some(root) = crate::deploy_snapshot::snapshot_root() {
        add("deploy-snapshots", root);
    }
    for dir in crate::deploy_snapshot::stray_dirs(Some(&share), Some(state)) {
        add("deploy-backups", dir);
    }
    add("state-dir", state.to_path_buf());
    add("autoship-worktrees", repo.join(".self-improve-worktrees"));
    let extra = crate::disk::extra_roots_from(&std::env::var("AUGMENTAGENT_PRUNE_TARGET_DIRS").unwrap_or_default());
    for root in crate::disk::discover_roots(repo, &extra) {
        add("build-output", root.path);
    }
    out
}

fn areas(home: &Path) -> Vec<Area> {
    vec![
        Area { root: home.to_path_buf(), depth: 3, backstop: true },
        Area { root: "/mnt/store".into(), depth: 2, backstop: false },
        Area { root: "/mnt/build".into(), depth: 2, backstop: false },
    ]
}

/// Entry point for `augmentagent disk scan`.
pub fn run(repo: &Path, json: bool, out: &mut dyn std::io::Write) -> anyhow::Result<()> {
    let home = std::env::var_os("HOME").map(PathBuf::from).ok_or_else(|| anyhow::anyhow!("no HOME"))?;
    let state = augmentagent_channel_core::state_dir::state_dir().ok_or_else(|| anyhow::anyhow!("no state dir"))?;
    let archive = std::env::var_os("AUGMENTAGENT_ARCHIVE_ROOT").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/mnt/archive"));
    let result = scan(&entries(repo, &home, &state, &archive), &areas(&home), read(&state).as_ref(), chrono::Utc::now().to_rfc3339(), DEADLINE);
    std::fs::create_dir_all(&state)?;
    crate::resource_watch::write_atomic(&state.join(FILE), &serde_json::to_string_pretty(&result)?)?;
    if json {
        writeln!(out, "{}", serde_json::to_string_pretty(&result)?)?;
        return Ok(());
    }
    let gib = |bytes: u64| bytes as f64 / (1024 * MIB) as f64;
    if !result.complete {
        writeln!(out, "disk scan: cut off after {} minutes; the previous sizes stay as the baseline", DEADLINE.as_secs() / 60)?;
    }
    for c in result.top_consumers.iter().take(5) {
        writeln!(out, "  {:>8.2} GiB  {} ({})", gib(c.bytes), c.path, c.entry)?;
    }
    for g in &result.unowned_growth {
        writeln!(out, "  unowned: {} is {:.2} GiB, up {:.2} GiB", g.path, gib(g.bytes), gib(g.delta))?;
    }
    writeln!(out, "disk scan: {} entries measured, {} unowned path(s) growing", result.top_consumers.len(), result.unowned_growth.len())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOUR: Duration = Duration::from_secs(3600);

    fn map(items: &[(&str, u64)]) -> BTreeMap<String, u64> {
        items.iter().map(|(path, bytes)| (path.to_string(), *bytes)).collect()
    }

    fn write(path: &Path, mib: usize) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        // Non-zero bytes: some filesystems store a run of zeros as a hole.
        std::fs::write(path, vec![7u8; mib * MIB as usize]).unwrap();
    }

    fn area(root: &Path, depth: usize) -> Vec<Area> {
        vec![Area { root: root.to_path_buf(), depth, backstop: true }]
    }

    #[test]
    fn growth_starts_at_500_mib_and_lists_the_top_20() {
        let before = map(&[("/h/a", 1000 * MIB), ("/h/b", 1000 * MIB), ("/h/shrunk", 900 * MIB)]);
        let now = map(&[("/h/a", 1500 * MIB), ("/h/b", 1500 * MIB - 1), ("/h/new", 700 * MIB), ("/h/shrunk", 100 * MIB)]);
        let found = growth(Some(&before), &now, &map(&[]));
        assert_eq!(found.iter().map(|g| (g.path.as_str(), g.delta / MIB)).collect::<Vec<_>>(), [("/h/new", 700), ("/h/a", 500)]);

        let many: BTreeMap<String, u64> = (0..30).map(|i| (format!("/h/{i}"), (600 + i) * MIB)).collect();
        let found = growth(Some(&map(&[])), &many, &map(&[]));
        assert_eq!(found.len(), TOP);
        assert_eq!(found[0].path, "/h/29", "largest growth first");
    }

    #[test]
    fn the_first_scan_reports_no_growth() {
        let big = map(&[("/h/a", 9000 * MIB)]);
        assert!(growth(None, &big, &map(&[("/h/x.db", 900 * MIB)])).is_empty());
        let root = tempfile::tempdir().unwrap();
        write(&root.path().join("a/file"), 2);
        let first = scan(&[], &area(root.path(), 3), None, "t0".into(), HOUR);
        assert!(first.complete && first.unowned_growth.is_empty());
        assert_eq!(first.baseline.len(), 1);
    }

    #[test]
    fn a_large_backup_or_database_is_listed_until_something_owns_it() {
        let copy = map(&[("/h/x/y/z/data.db.bak-1", 600 * MIB)]);
        let unit = [("/h/x/y/z", 600 * MIB)];
        let mut before = copy.clone();
        before.extend(map(&unit));
        let found = growth(Some(&before), &map(&unit), &copy);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!((found[0].kind.as_str(), found[0].delta), ("backup-or-database", 0));
        for (name, wanted) in [("data.db", true), ("data.db-wal", true), ("a.sqlite3", true), ("x.bak.zst", true), ("notes.sqlite", false), ("video.mp4", false)] {
            assert_eq!(backup_or_database(Path::new(name)), wanted, "{name}");
        }
    }

    #[test]
    fn owned_paths_count_for_their_entry_and_never_as_unowned() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path();
        write(&home.join("work/owned/deep/file"), 3);
        write(&home.join("work/other/deep/deeper/file"), 2);
        write(&home.join("top-file"), 2);
        // An owned path below the cut is taken out of the path that holds it.
        write(&home.join("a/b/c/d/owned/file"), 4);
        write(&home.join("a/b/c/rest"), 2);
        let entries = vec![
            Entry { name: "one".into(), path: home.join("work/owned") },
            Entry { name: "two".into(), path: home.join("a/b/c/d/owned") },
        ];
        let result = scan(&entries, &area(home, 3), None, "t".into(), HOUR);
        assert_eq!(result.top_consumers.iter().map(|c| c.entry.as_str()).collect::<Vec<_>>(), ["two", "one"]);
        let paths: Vec<_> = result.baseline.keys().map(|p| Path::new(p).strip_prefix(home).unwrap().display().to_string()).collect();
        assert_eq!(paths, ["a/b/c", "top-file", "work/other/deep"]);
        let c = result.baseline[&home.join("a/b/c").display().to_string()];
        assert!((2 * MIB..3 * MIB).contains(&c), "{c}");
    }

    #[test]
    fn a_nested_entry_is_not_counted_twice() {
        let root = tempfile::tempdir().unwrap();
        write(&root.path().join("outer/inner/file"), 3);
        write(&root.path().join("outer/file"), 1);
        let entries = vec![
            Entry { name: "outer".into(), path: root.path().join("outer") },
            Entry { name: "inner".into(), path: root.path().join("outer/inner") },
        ];
        let result = scan(&entries, &[], None, "t".into(), HOUR);
        assert_eq!(result.top_consumers[0].entry, "inner");
        assert!(result.top_consumers[1].bytes < 2 * MIB, "{:?}", result.top_consumers);
    }

    #[test]
    fn links_are_counted_once_and_symlinks_not_followed() {
        let root = tempfile::tempdir().unwrap();
        write(&root.path().join("a/file"), 2);
        std::fs::create_dir(root.path().join("b")).unwrap();
        std::fs::hard_link(root.path().join("a/file"), root.path().join("b/file")).unwrap();
        std::os::unix::fs::symlink(root.path().join("a"), root.path().join("c")).unwrap();
        let result = scan(&[], &area(root.path(), 1), None, "t".into(), HOUR);
        assert_eq!(result.baseline.len(), 1, "{:?}", result.baseline);
    }

    #[test]
    fn a_scan_that_is_cut_off_keeps_the_previous_baseline() {
        let root = tempfile::tempdir().unwrap();
        write(&root.path().join("a/file"), 2);
        let previous = Scan { schema: 1, at: "t0".into(), complete: true, top_consumers: vec![], unowned_growth: vec![], baseline: map(&[("/kept", 5)]) };
        let result = scan(&[], &area(root.path(), 3), Some(&previous), "t1".into(), Duration::ZERO);
        assert!(!result.complete && result.unowned_growth.is_empty());
        assert_eq!(result.baseline, previous.baseline);
    }

    #[test]
    fn an_unreadable_or_newer_file_reads_as_no_previous_scan() {
        let state = tempfile::tempdir().unwrap();
        assert!(read(state.path()).is_none());
        std::fs::write(state.path().join(FILE), "{").unwrap();
        assert!(read(state.path()).is_none());
        let newer = Scan { schema: 2, at: "t".into(), complete: true, top_consumers: vec![], unowned_growth: vec![], baseline: map(&[]) };
        std::fs::write(state.path().join(FILE), serde_json::to_string(&newer).unwrap()).unwrap();
        assert!(read(state.path()).is_none());
    }

    #[test]
    fn the_hourly_unit_scans_after_the_build_prune() {
        let unit = std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/systemd/augmentagent-disk-prune.service")).unwrap();
        let steps: Vec<&str> = unit.lines().filter_map(|l| l.strip_prefix("ExecStart=-%h/AugmentAgent/target/release/augmentagent ")).collect();
        assert_eq!(steps[..3], ["disk prune", "disk scan", "registry apply"]);
    }
}
