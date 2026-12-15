//! `session reap` (#3497, spec D10): an interactive Claude or Codex session
//! left idle for days while holding gigabytes is ended, its owner told how
//! to resume it.
//!
//! What it protects is RAM: the daemon cannot swap (`MemorySwapMax=0`) and
//! may use up to 8 GiB of a 15 GiB box, so a leaking terminal session pushes
//! the box toward OOM. On 2026-12-13 one 21-day-old session held 7.6 GB.
//! Only terminal sessions qualify (`app-*.scope`); nothing under an
//! `augmentagent*` cgroup, nothing without a terminal, nothing in an SSH
//! `session-*.scope`. `AUGMENTAGENT_SESSION_REAP=0` turns it into a dry run.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

pub const GIB: u64 = 1024 * 1024 * 1024;
pub const IDLE_S: i64 = 72 * 3600;
pub const MIN_TREE_BYTES: u64 = 2 * GIB;
pub const MAX_PER_PASS: usize = 3;
pub const JOURNAL_FILE: &str = "reap-journal.jsonl";
pub const ENABLE_ENV: &str = "AUGMENTAGENT_SESSION_REAP";

/// One `/proc/<pid>/stat` line, the fields this needs.
#[derive(Debug, Clone, PartialEq)]
pub struct Stat {
    pub pid: u32,
    pub comm: String,
    pub ppid: u32,
    pub start_ticks: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Candidate {
    pub pid: u32,
    pub comm: String,
    pub cwd: String,
    pub cgroup: String,
    pub tty: Option<String>,
    pub tty_idle_s: Option<i64>,
    pub age_s: i64,
    pub tree: Vec<u32>,
    pub tree_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    Reap,
    Keep(&'static str),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Reaped {
    pub at: String,
    pub pid: u32,
    pub comm: String,
    pub cwd: String,
    pub tty: String,
    pub idle_s: i64,
    pub freed_bytes: u64,
    pub resume_cmd: String,
    pub outcome: String,
    pub dm_sent: bool,
}

const TOOLS: [&str; 2] = ["claude", "codex"];

/// A terminal session's cgroup: the leaf unit is `app-*.scope` (Ghostty,
/// desktop terminals) and no component belongs to Jarvis. SSH logins live
/// in `session-*.scope` and are never eligible.
pub fn eligible_cgroup(path: &str) -> bool {
    let parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty()).collect();
    if parts.iter().any(|p| p.starts_with("augmentagent")) {
        return false;
    }
    parts.last().is_some_and(|leaf| leaf.starts_with("app-") && leaf.ends_with(".scope"))
}

/// Every condition must hold; the first that fails says why it is kept.
pub fn decide(c: &Candidate) -> Verdict {
    if !TOOLS.contains(&c.comm.as_str()) {
        return Verdict::Keep("not a claude or codex session");
    }
    if !eligible_cgroup(&c.cgroup) {
        return Verdict::Keep("not an interactive terminal session");
    }
    if c.tty.is_none() {
        return Verdict::Keep("no controlling terminal");
    }
    if c.tty_idle_s.is_none_or(|idle| idle <= IDLE_S) {
        return Verdict::Keep("terminal used in the last 72 h");
    }
    if c.age_s <= IDLE_S {
        return Verdict::Keep("process younger than 72 h");
    }
    if c.tree_bytes <= MIN_TREE_BYTES {
        return Verdict::Keep("holds 2 GiB or less");
    }
    Verdict::Reap
}

/// `pid (comm) state ppid ... starttime ...`; comm may contain spaces and
/// parentheses, so it is everything between the first `(` and the last `)`.
pub fn parse_stat(line: &str) -> Option<Stat> {
    let open = line.find('(')?;
    let close = line.rfind(')')?;
    let pid = line[..open].trim().parse().ok()?;
    let comm = line.get(open + 1..close)?.to_string();
    let rest: Vec<&str> = line.get(close + 1..)?.split_whitespace().collect();
    Some(Stat { pid, comm, ppid: rest.get(1)?.parse().ok()?, start_ticks: rest.get(19)?.parse().ok()? })
}

pub fn descendants(root: u32, stats: &[Stat]) -> Vec<u32> {
    let mut children: BTreeMap<u32, Vec<u32>> = BTreeMap::new();
    for s in stats {
        children.entry(s.ppid).or_default().push(s.pid);
    }
    let mut out = vec![root];
    let mut i = 0;
    while i < out.len() {
        if let Some(kids) = children.get(&out[i]) {
            out.extend(kids.iter().copied().filter(|k| *k != root));
        }
        i += 1;
    }
    out
}

/// Claude/Codex processes whose parent is not one: a subagent belongs to
/// its parent's session.
pub fn session_roots(stats: &[Stat]) -> Vec<u32> {
    let comm: BTreeMap<u32, &str> = stats.iter().map(|s| (s.pid, s.comm.as_str())).collect();
    stats
        .iter()
        .filter(|s| TOOLS.contains(&s.comm.as_str()))
        .filter(|s| !comm.get(&s.ppid).is_some_and(|p| TOOLS.contains(p)))
        .map(|s| s.pid)
        .collect()
}

pub fn resume_cmd(comm: &str, cwd: &str) -> String {
    let quoted = format!("'{}'", cwd.replace('\'', "'\\''"));
    match comm {
        "codex" => format!("cd {quoted} && codex resume"),
        _ => format!("cd {quoted} && claude --continue"),
    }
}

pub fn enabled(v: Option<&str>) -> bool {
    !matches!(v.map(|s| s.trim().to_ascii_lowercase()).as_deref(), Some("0" | "false" | "no" | "off"))
}

/// Journal rows from the last seven days, newest first, at most 50.
pub fn recent_from(text: &str, now: chrono::DateTime<chrono::Utc>) -> Vec<Reaped> {
    let mut rows: Vec<Reaped> = text
        .lines()
        .filter_map(|l| serde_json::from_str::<Reaped>(l).ok())
        .filter(|r| {
            chrono::DateTime::parse_from_rfc3339(&r.at)
                .is_ok_and(|at| now - at.with_timezone(&chrono::Utc) <= chrono::Duration::days(7))
        })
        .collect();
    rows.sort_by(|a, b| b.at.cmp(&a.at));
    rows.truncate(50);
    rows
}

/// Reap up to [`MAX_PER_PASS`] eligible sessions: `kill` ends a tree,
/// `tell` reaches the owner. Only a real reap is journalled.
pub fn reap<K, T>(dir: &Path, cands: &[Candidate], enabled: bool, mut kill: K, mut tell: T) -> Vec<Reaped>
where
    K: FnMut(&[u32]) -> bool,
    T: FnMut(&Reaped) -> bool,
{
    let mut out = Vec::new();
    for c in cands.iter().filter(|c| decide(c) == Verdict::Reap).take(MAX_PER_PASS) {
        let mut row = Reaped {
            at: chrono::Utc::now().to_rfc3339(),
            pid: c.pid,
            comm: c.comm.clone(),
            cwd: c.cwd.clone(),
            tty: c.tty.clone().unwrap_or_default(),
            idle_s: c.tty_idle_s.unwrap_or_default(),
            freed_bytes: c.tree_bytes,
            resume_cmd: resume_cmd(&c.comm, &c.cwd),
            outcome: "would-reap".into(),
            dm_sent: false,
        };
        if enabled {
            row.outcome = if kill(&c.tree) { "reaped" } else { "kill-failed" }.into();
            row.dm_sent = tell(&row);
            let line = serde_json::to_string(&row).expect("row serializes");
            let appended = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(dir.join(JOURNAL_FILE))
                .and_then(|mut f| std::io::Write::write_all(&mut f, format!("{line}\n").as_bytes()));
            if let Err(error) = appended {
                tracing::warn!(%error, "could not journal a reap");
            }
        }
        out.push(row);
    }
    out
}

// ---------------------------------------------------------------------------
// Live /proc
// ---------------------------------------------------------------------------

fn proc_stats() -> Vec<Stat> {
    let Ok(entries) = std::fs::read_dir("/proc") else { return Vec::new() };
    entries
        .filter_map(Result::ok)
        .filter(|e| e.file_name().to_str().is_some_and(|n| n.bytes().all(|b| b.is_ascii_digit())))
        .filter_map(|e| parse_stat(&std::fs::read_to_string(e.path().join("stat")).ok()?))
        .collect()
}

fn cgroup_of(pid: u32) -> String {
    std::fs::read_to_string(format!("/proc/{pid}/cgroup"))
        .ok()
        .and_then(|t| t.lines().find_map(|l| l.strip_prefix("0::").map(str::to_string)))
        .unwrap_or_default()
}

fn rss_swap(pid: u32) -> u64 {
    let Ok(text) = std::fs::read_to_string(format!("/proc/{pid}/status")) else { return 0 };
    text.lines()
        .filter(|l| l.starts_with("VmRSS:") || l.starts_with("VmSwap:"))
        .filter_map(|l| l.split_whitespace().nth(1)?.parse::<u64>().ok())
        .map(|kb| kb * 1024)
        .sum()
}

fn boot_time_s() -> Option<i64> {
    std::fs::read_to_string("/proc/stat").ok()?.lines().find_map(|l| l.strip_prefix("btime ")?.trim().parse().ok())
}

fn candidates() -> Vec<Candidate> {
    use std::os::unix::fs::MetadataExt;
    let stats = proc_stats();
    let now = chrono::Utc::now().timestamp();
    // SAFETY: sysconf has no preconditions.
    let ticks = unsafe { libc::sysconf(libc::_SC_CLK_TCK) }.max(1) as u64;
    let boot = boot_time_s().unwrap_or(now);
    let by_pid: BTreeMap<u32, &Stat> = stats.iter().map(|s| (s.pid, s)).collect();
    session_roots(&stats)
        .into_iter()
        .filter_map(|pid| {
            let s = by_pid.get(&pid)?;
            let tty = std::fs::read_link(format!("/proc/{pid}/fd/0"))
                .ok()
                .map(|p| p.display().to_string())
                .filter(|p| p.starts_with("/dev/pts/"));
            let tty_idle_s = tty.as_ref().and_then(|t| std::fs::metadata(t).ok()).map(|m| now - m.atime());
            let tree = descendants(pid, &stats);
            Some(Candidate {
                pid,
                comm: s.comm.clone(),
                cwd: std::fs::read_link(format!("/proc/{pid}/cwd")).map(|p| p.display().to_string()).unwrap_or_default(),
                cgroup: cgroup_of(pid),
                tty,
                tty_idle_s,
                age_s: now - (boot + (s.start_ticks / ticks) as i64),
                tree_bytes: tree.iter().map(|p| rss_swap(*p)).sum(),
                tree,
            })
        })
        .collect()
}

/// SIGTERM the tree, wait once, SIGKILL what is left. The root's cgroup is
/// checked again first, in case the pid was reused.
fn kill_tree(tree: &[u32]) -> bool {
    let Some(root) = tree.first() else { return false };
    if !eligible_cgroup(&cgroup_of(*root)) {
        return false;
    }
    let alive = |pid: u32| Path::new(&format!("/proc/{pid}")).exists();
    for pid in tree {
        // SAFETY: plain signal delivery to a pid we just observed.
        unsafe { libc::kill(*pid as libc::pid_t, libc::SIGTERM) };
    }
    std::thread::sleep(std::time::Duration::from_secs(30));
    for pid in tree.iter().copied().filter(|p| alive(*p)) {
        // SAFETY: as above.
        unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
    }
    std::thread::sleep(std::time::Duration::from_secs(1));
    !alive(*root)
}

/// Entry point for `augmentagent session reap`.
pub async fn run(notify: bool, json: bool) -> anyhow::Result<i32> {
    let dir = augmentagent_channel_core::state_dir::state_dir().ok_or_else(|| anyhow::anyhow!("no HOME to locate the state dir"))?;
    std::fs::create_dir_all(&dir)?;
    let on = enabled(std::env::var(ENABLE_ENV).ok().as_deref());
    let cands = candidates();
    let handle = tokio::runtime::Handle::current();
    let rows = tokio::task::block_in_place(|| {
        reap(&dir, &cands, on, kill_tree, |row| {
            if !notify {
                return false;
            }
            let text = format!(
                "🧹 Ended an idle {} session (pid {}, {} on {}, idle {} h) holding {:.1} GiB. Resume with: {}",
                row.comm,
                row.pid,
                row.cwd,
                row.tty,
                row.idle_s / 3600,
                row.freed_bytes as f64 / GIB as f64,
                row.resume_cmd
            );
            let fan = handle.block_on(crate::notify::notify_owner(crate::notify::Notice::new("session_reap", text)));
            fan.outcomes.iter().any(|(_, o)| {
                matches!(o, crate::notify::Outcome::Delivered(d) if *d != crate::notify::Delivered::NotConfigured)
            })
        })
    });
    if json {
        println!("{}", serde_json::to_string_pretty(&rows)?);
    } else {
        for r in &rows {
            println!("{} {} pid={} {} idle={}h {:.1}GiB  {}", r.at, r.outcome, r.pid, r.comm, r.idle_s / 3600, r.freed_bytes as f64 / GIB as f64, r.resume_cmd);
        }
    }
    Ok(0)
}

#[allow(dead_code)]
fn _paths(_: PathBuf) {}
#[cfg(test)]
mod tests {
    use super::*;

    const GHOSTTY: &str = "/user.slice/user-1000.slice/user@1000.service/app.slice/app-ghostty-surface-transient-1358198.scope"; // pii-ok: systemd user-manager unit name, not a mailbox

    fn cand() -> Candidate {
        Candidate {
            pid: 42,
            comm: "claude".into(),
            cwd: "/home/u/AugmentAgent".into(),
            cgroup: GHOSTTY.into(),
            tty: Some("/dev/pts/4".into()),
            tty_idle_s: Some(21 * 86400),
            age_s: 21 * 86400,
            tree: vec![42, 43],
            tree_bytes: 7_700 * 1024 * 1024,
        }
    }

    #[test]
    fn the_2026_12_13_session_is_reaped() {
        // 21 days old, tty untouched since Nov 22, 7.6 GB: the session killed by hand.
        assert_eq!(decide(&cand()), Verdict::Reap);
    }

    #[test]
    fn small_idle_sessions_are_kept() {
        let c = Candidate { tree_bytes: GIB / 2, ..cand() };
        assert!(matches!(decide(&c), Verdict::Keep(_)), "the ~0.5 GiB idle sessions stay");
    }

    #[test]
    fn a_session_used_in_the_last_three_days_is_kept() {
        let c = Candidate { tty_idle_s: Some(IDLE_S - 1), ..cand() };
        assert!(matches!(decide(&c), Verdict::Keep(_)));
    }

    #[test]
    fn a_young_process_on_an_old_tty_is_kept() {
        let c = Candidate { age_s: IDLE_S - 1, ..cand() };
        assert!(matches!(decide(&c), Verdict::Keep(_)));
    }

    #[test]
    fn no_terminal_means_never() {
        let c = Candidate { tty: None, tty_idle_s: None, ..cand() };
        assert!(matches!(decide(&c), Verdict::Keep(_)));
    }

    #[test]
    fn jarvis_workers_and_ssh_sessions_are_never_eligible() {
        for cg in [
            "/user.slice/user-1000.slice/user@1000.service/augmentagent.slice/augmentagent-runtime.slice/augmentagent.service/daemon", // pii-ok: systemd user-manager unit name, not a mailbox
            "/user.slice/user-1000.slice/user@1000.service/app.slice/augmentagent-dashboard.service", // pii-ok: systemd user-manager unit name, not a mailbox
            "/user.slice/user-1000.slice/session-31873.scope",
            "/user.slice/user-1000.slice/user@1000.service/augmentagent.slice/app-x.scope", // pii-ok: systemd user-manager unit name, not a mailbox
            "/user.slice/user-1000.slice/user@1000.service/app.slice/codex-app-server.scope", // pii-ok: systemd user-manager unit name, not a mailbox
        ] {
            let c = Candidate { cgroup: cg.into(), ..cand() };
            assert!(matches!(decide(&c), Verdict::Keep(_)), "{cg}");
        }
        assert!(eligible_cgroup(GHOSTTY));
    }

    #[test]
    fn only_claude_and_codex() {
        let c = Candidate { comm: "chrome".into(), ..cand() };
        assert!(matches!(decide(&c), Verdict::Keep(_)));
        assert_eq!(decide(&Candidate { comm: "codex".into(), ..cand() }), Verdict::Reap);
    }

    #[test]
    fn stat_lines_parse_even_with_odd_names() {
        let line = "100162 (claude (x) y) S 1358200 100162 1358200 34823 100162 4194560 1 2 3 4 5 6 7 8 20 0 12 0 847347634 1 2";
        assert_eq!(parse_stat(line), Some(Stat { pid: 100162, comm: "claude (x) y".into(), ppid: 1358200, start_ticks: 847347634 }));
        assert_eq!(parse_stat("garbage"), None);
    }

    #[test]
    fn descendants_are_found_through_ppid() {
        let stats = vec![
            Stat { pid: 1, comm: "systemd".into(), ppid: 0, start_ticks: 0 },
            Stat { pid: 10, comm: "claude".into(), ppid: 1, start_ticks: 0 },
            Stat { pid: 11, comm: "node".into(), ppid: 10, start_ticks: 0 },
            Stat { pid: 12, comm: "tabagent".into(), ppid: 11, start_ticks: 0 },
            Stat { pid: 20, comm: "bash".into(), ppid: 1, start_ticks: 0 },
        ];
        let mut tree = descendants(10, &stats);
        tree.sort();
        assert_eq!(tree, vec![10, 11, 12]);
    }

    #[test]
    fn a_claude_under_a_claude_is_part_of_its_parent_not_its_own_session() {
        let stats = vec![
            Stat { pid: 10, comm: "claude".into(), ppid: 1, start_ticks: 0 },
            Stat { pid: 11, comm: "claude".into(), ppid: 10, start_ticks: 0 },
        ];
        assert_eq!(session_roots(&stats), vec![10]);
    }

    #[test]
    fn resume_commands_match_the_tool() {
        assert_eq!(resume_cmd("claude", "/home/u/proj"), "cd '/home/u/proj' && claude --continue");
        assert_eq!(resume_cmd("codex", "/home/u/proj"), "cd '/home/u/proj' && codex resume");
    }

    #[test]
    fn a_pass_reaps_at_most_three_and_journals_each() {
        let dir = tempfile::tempdir().unwrap();
        let cands: Vec<_> = (0..5).map(|i| Candidate { pid: 100 + i, tree: vec![100 + i], ..cand() }).collect();
        let mut killed = Vec::new();
        let out = reap(dir.path(), &cands, true, |tree| { killed.extend_from_slice(tree); true }, |_| false);
        assert_eq!(out.len(), 3);
        assert_eq!(killed, vec![100, 101, 102]);
        let journal = std::fs::read_to_string(dir.path().join(JOURNAL_FILE)).unwrap();
        let rows: Vec<Reaped> = journal.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].outcome, "reaped");
        assert_eq!(rows[0].freed_bytes, cand().tree_bytes);
        assert!(rows[0].resume_cmd.contains("claude --continue"));
        assert!(!rows[0].dm_sent, "set only after the owner was told");
        let told = reap(dir.path(), &[cand()], true, |_| true, |_| true);
        assert!(told[0].dm_sent);
    }

    #[test]
    fn a_dry_run_kills_nothing_but_says_what_it_would_do() {
        let dir = tempfile::tempdir().unwrap();
        let mut killed = 0;
        let out = reap(dir.path(), &[cand()], false, |_| { killed += 1; true }, |_| true);
        assert_eq!(killed, 0);
        assert_eq!(out[0].outcome, "would-reap");
        assert!(!out[0].dm_sent, "nothing to tell about a dry run");
        assert!(!dir.path().join(JOURNAL_FILE).exists(), "a dry run records nothing as reaped");
    }

    #[test]
    fn kept_candidates_are_never_signalled() {
        let dir = tempfile::tempdir().unwrap();
        let mut killed = 0;
        let small = Candidate { tree_bytes: GIB, ..cand() };
        assert!(reap(dir.path(), &[small], true, |_| { killed += 1; true }, |_| true).is_empty());
        assert_eq!(killed, 0);
    }

    #[test]
    fn enable_flag_defaults_on() {
        assert!(enabled(None));
        assert!(enabled(Some("1")));
        assert!(!enabled(Some("0")));
        assert!(!enabled(Some("false")));
    }

    #[test]
    fn journal_rows_from_the_last_week_newest_first() {
        let now = chrono::Utc::now();
        let row = |days: i64, pid: u32| Reaped { at: (now - chrono::Duration::days(days)).to_rfc3339(), pid, comm: "claude".into(), cwd: String::new(), tty: String::new(), idle_s: 0, freed_bytes: 0, resume_cmd: String::new(), outcome: "reaped".into(), dm_sent: true };
        let text = [row(9, 1), row(3, 2), row(1, 3)].iter().map(|r| serde_json::to_string(r).unwrap()).collect::<Vec<_>>().join("\n");
        let recent = recent_from(&text, now);
        assert_eq!(recent.iter().map(|r| r.pid).collect::<Vec<_>>(), vec![3, 2]);
    }

    #[allow(dead_code)]
    fn _types(_: BTreeMap<u32, u32>, _: PathBuf, _: &Path) {}
}
