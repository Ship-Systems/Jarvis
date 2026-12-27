//! `resource watch` (#3493): this host's free space, measured live every few
//! minutes, alerted on before anything is written, and published for the
//! dashboard. Spec: `docs/resource-protection.md` (D5, D6, D12).
//!
//! It runs on its own timer at normal priority, separate from the hourly
//! prune pass, so a dead or starved prune unit cannot silence it; the daemon
//! watches *this* command's `generated_at` in turn. Alerts go out from
//! memory first, so a full root that cannot take the status file still
//! hears about it.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

pub const GIB: u64 = 1024 * 1024 * 1024;
/// Readers treat an older `generated_at` as "monitor not reporting".
pub const STALE_AFTER_S: i64 = 900;
pub const STATUS_FILE: &str = "resource-status.json";
pub const ALERT_STATE_FILE: &str = "alert-state.json";
/// Present while any governed volume is critical; the auto-PR loop starts no
/// new run while it exists (#3493 follow-up wires the loop).
pub const INTAKE_MARKER: &str = "autoship-intake-paused";
/// Present while any mounted governed volume is urgent or worse.
pub const EMERGENCY_MARKER: &str = "prune-emergency";
pub const VOLUMES_ENV: &str = "AUGMENTAGENT_WATCH_VOLUMES";
/// `mount:role` pairs. A mount whose directory does not exist on this host
/// is skipped; one that exists but is not a mount point is "not mounted".
pub const DEFAULT_VOLUMES: &str = "/:governed,/mnt/build:governed,/mnt/store:governed,/mnt/archive:archive";

const WARN_GIB: u64 = 25;
const URGENT_GIB: u64 = 15;
const CRITICAL_GIB: u64 = 5;
/// Hysteresis: "recovered" only once a volume is back above this.
const RECOVER_GIB: u64 = 30;
/// Hysteresis: a paused intake resumes only once every governed volume has this.
const RESUME_INTAKE_BYTES: u64 = CRITICAL_GIB * GIB * 3 / 2;
const ARCHIVE_WARN_GIB: u64 = 100;
const ARCHIVE_RECOVER_GIB: u64 = 110;
const CRITICAL_REPEAT_MS: i64 = 6 * 3600 * 1000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Level {
    #[default]
    Ok,
    Warn,
    Urgent,
    Critical,
}

impl Level {
    pub fn as_str(self) -> &'static str {
        match self {
            Level::Ok => "ok",
            Level::Warn => "warn",
            Level::Urgent => "urgent",
            Level::Critical => "critical",
        }
    }
}

/// A governed volume sets the overall level; the archive only warns.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    Governed,
    Archive,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchedVolume {
    pub mount: PathBuf,
    pub role: Role,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Volume {
    pub mount: String,
    pub mounted: bool,
    pub free_bytes: u64,
    pub total_bytes: u64,
    pub governs_level: bool,
    pub level: Level,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Swap {
    pub used_bytes: u64,
    pub total_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Offender {
    pub pid: u32,
    pub comm: String,
    pub rss_bytes: u64,
    pub swap_bytes: u64,
    pub cgroup: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct VolumeAlert {
    pub last_level: Level,
    #[serde(default)]
    pub last_critical_sent_ms: Option<i64>,
}

/// What has been *delivered* to the owner, per volume, plus whether the
/// intake pause has been announced.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct AlertState {
    #[serde(default)]
    pub volumes: BTreeMap<String, VolumeAlert>,
    #[serde(default)]
    pub intake_paused: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Alert {
    Worse { mount: String, from: Level, to: Level, free_bytes: u64, mounted: bool },
    StillCritical { mount: String, free_bytes: u64, mounted: bool },
    Recovered { mount: String, free_bytes: u64 },
}

#[derive(Debug, Clone, PartialEq)]
pub struct Report {
    pub level: Level,
    pub sent: Option<String>,
    pub delivered: bool,
    pub status_error: Option<String>,
}

/// Parse `mount:role` pairs; anything malformed is skipped.
pub fn volumes_from(spec: &str) -> Vec<WatchedVolume> {
    spec.split(',')
        .filter_map(|pair| {
            let (mount, role) = pair.trim().rsplit_once(':')?;
            let role = match role.trim() {
                "governed" => Role::Governed,
                "archive" => Role::Archive,
                _ => return None,
            };
            let mount = mount.trim();
            (!mount.is_empty()).then(|| WatchedVolume { mount: PathBuf::from(mount), role })
        })
        .collect()
}

/// Levels in GiB of free space (D5). A governed volume that is not mounted
/// is critical: everything that writes there is landing on its parent.
pub fn level_for(role: Role, mounted: bool, free_bytes: u64) -> Level {
    match role {
        Role::Governed if !mounted => Level::Critical,
        Role::Governed if free_bytes < CRITICAL_GIB * GIB => Level::Critical,
        Role::Governed if free_bytes < URGENT_GIB * GIB => Level::Urgent,
        Role::Governed if free_bytes < WARN_GIB * GIB => Level::Warn,
        Role::Governed => Level::Ok,
        Role::Archive if !mounted || free_bytes < ARCHIVE_WARN_GIB * GIB => Level::Warn,
        Role::Archive => Level::Ok,
    }
}

/// The worst level across governed volumes (D12).
pub fn overall(vols: &[Volume]) -> Level {
    vols.iter().filter(|v| v.governs_level).map(|v| v.level).max().unwrap_or(Level::Ok)
}

fn gib(bytes: u64) -> String {
    format!("{:.1} GiB", bytes as f64 / GIB as f64)
}

impl Alert {
    pub fn text(&self) -> String {
        let where_ = |mount: &str, free: u64, mounted: bool| {
            if mounted {
                format!("{mount} has {} free", gib(free))
            } else {
                format!("{mount} is not mounted (anything written there lands on its parent volume)")
            }
        };
        match self {
            Alert::Worse { mount, to, free_bytes, mounted, .. } => {
                let icon = if *to >= Level::Urgent { "🚨" } else { "⚠️" };
                let then = match to {
                    Level::Urgent => " An emergency prune pass has started.",
                    Level::Critical => " Builds will fail; free space now.",
                    _ => "",
                };
                format!("{icon} Disk {}: {}.{then}", to.as_str(), where_(mount, *free_bytes, *mounted))
            }
            Alert::StillCritical { mount, free_bytes, mounted } => {
                format!("🚨 Disk still critical: {}.", where_(mount, *free_bytes, *mounted))
            }
            Alert::Recovered { mount, free_bytes } => {
                format!("✅ Disk recovered: {mount} has {} free.", gib(*free_bytes))
            }
        }
    }

    fn mount(&self) -> &str {
        match self {
            Alert::Worse { mount, .. } | Alert::StillCritical { mount, .. } | Alert::Recovered { mount, .. } => mount,
        }
    }
}

fn recover_bytes(v: &Volume) -> u64 {
    if v.governs_level { RECOVER_GIB * GIB } else { ARCHIVE_RECOVER_GIB * GIB }
}

/// Pure: what to tell the owner this tick, and the state with only the
/// changes that need no delivery (an improvement short of recovery). Alerts
/// change the state only once delivered (see [`deliver`]), so a failed post
/// is planned again on the next tick.
pub fn plan(state: &AlertState, vols: &[Volume], now_ms: i64) -> (Vec<Alert>, AlertState) {
    let mut next = state.clone();
    let mut alerts = Vec::new();
    for v in vols {
        let prev = state.volumes.get(&v.mount).cloned().unwrap_or_default();
        if v.level > prev.last_level {
            alerts.push(Alert::Worse {
                mount: v.mount.clone(),
                from: prev.last_level,
                to: v.level,
                free_bytes: v.free_bytes,
                mounted: v.mounted,
            });
        } else if v.level == Level::Critical {
            let due = prev.last_critical_sent_ms.map_or(true, |at| now_ms - at >= CRITICAL_REPEAT_MS);
            if due {
                alerts.push(Alert::StillCritical { mount: v.mount.clone(), free_bytes: v.free_bytes, mounted: v.mounted });
            }
        } else if v.level < prev.last_level {
            if v.level == Level::Ok {
                if v.mounted && v.free_bytes >= recover_bytes(v) {
                    alerts.push(Alert::Recovered { mount: v.mount.clone(), free_bytes: v.free_bytes });
                }
                // Between the threshold and the recovery line: hold.
            } else {
                next.volumes.insert(v.mount.clone(), VolumeAlert { last_level: v.level, ..prev });
            }
        }
    }
    (alerts, next)
}

/// Record alerts that reached the owner.
pub fn deliver(state: &AlertState, alerts: &[Alert], now_ms: i64) -> AlertState {
    let mut next = state.clone();
    for a in alerts {
        let entry = next.volumes.entry(a.mount().to_string()).or_default();
        match a {
            Alert::Worse { to, .. } => {
                entry.last_level = *to;
                if *to == Level::Critical {
                    entry.last_critical_sent_ms = Some(now_ms);
                }
            }
            Alert::StillCritical { .. } => entry.last_critical_sent_ms = Some(now_ms),
            Alert::Recovered { .. } => *entry = VolumeAlert::default(),
        }
    }
    next
}

/// Pause at critical on any governed volume; once paused, resume only when
/// every governed volume has 1.5× the critical line, so 5 GiB does not flap.
pub fn wants_intake_pause(vols: &[Volume], paused: bool) -> bool {
    let governed = || vols.iter().filter(|v| v.governs_level);
    if governed().any(|v| v.level == Level::Critical) {
        return true;
    }
    paused && governed().any(|v| v.free_bytes < RESUME_INTAKE_BYTES)
}

/// Pruning can only help a mounted volume that is urgent or worse.
pub fn wants_emergency(vols: &[Volume]) -> bool {
    vols.iter().any(|v| v.governs_level && v.mounted && v.level >= Level::Urgent)
}

/// A status file is fresh when `generated_at` is within its own
/// `stale_after_s`. Anything unreadable counts as stale.
pub fn is_fresh(status: &serde_json::Value, now: chrono::DateTime<chrono::Utc>) -> bool {
    let Some(at) = status["generated_at"].as_str().and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok()) else {
        return false;
    };
    let limit = status["stale_after_s"].as_i64().unwrap_or(STALE_AFTER_S);
    (now - at.with_timezone(&chrono::Utc)).num_seconds() <= limit
}

/// Whether `resource watch` runs on this host, and is keeping up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WatchState {
    /// No status file: the watcher was never installed here.
    Absent,
    /// A fresh status: disk alerts are its job.
    Reporting,
    /// Installed, but its status is old or unreadable: it stopped.
    Stale,
}

pub fn watch_state_at(path: &Path, now: chrono::DateTime<chrono::Utc>) -> WatchState {
    let Ok(text) = std::fs::read_to_string(path) else { return WatchState::Absent };
    match serde_json::from_str::<serde_json::Value>(&text) {
        Ok(status) if is_fresh(&status, now) => WatchState::Reporting,
        _ => WatchState::Stale,
    }
}

pub fn watch_state(now: chrono::DateTime<chrono::Utc>) -> WatchState {
    augmentagent_channel_core::state_dir::state_dir().map_or(WatchState::Absent, |dir| watch_state_at(&dir.join(STATUS_FILE), now))
}

/// Whether `resource watch` on this host published a fresh status, so other
/// checks can leave disk alerting to it (one home for each alert).
pub fn is_reporting(now: chrono::DateTime<chrono::Utc>) -> bool {
    watch_state(now) == WatchState::Reporting
}

/// `/proc/swaps`: sizes are KiB.
pub fn parse_swaps(text: &str) -> Option<Swap> {
    let mut total = 0u64;
    let mut used = 0u64;
    let mut any = false;
    for line in text.lines().skip(1) {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() < 4 {
            continue;
        }
        total += cols[2].parse::<u64>().ok()? * 1024;
        used += cols[3].parse::<u64>().ok()? * 1024;
        any = true;
    }
    any.then_some(Swap { used_bytes: used, total_bytes: total })
}

/// `(name, rss_bytes, swap_bytes)` from `/proc/<pid>/status`.
pub fn parse_proc_status(text: &str) -> Option<(String, u64, u64)> {
    let mut name = None;
    let mut rss = 0;
    let mut swap = 0;
    for line in text.lines() {
        let (key, value) = line.split_once(':')?;
        let kb = || value.split_whitespace().next().and_then(|n| n.parse::<u64>().ok()).map(|n| n * 1024);
        match key {
            "Name" => name = Some(value.trim().to_string()),
            "VmRSS" => rss = kb()?,
            "VmSwap" => swap = kb()?,
            _ => {}
        }
    }
    Some((name?, rss, swap))
}

/// The five largest processes by RSS + swap, of at least 1 GiB.
pub fn top_offenders(mut all: Vec<Offender>) -> Vec<Offender> {
    all.retain(|o| o.rss_bytes + o.swap_bytes >= GIB);
    all.sort_by(|a, b| (b.rss_bytes + b.swap_bytes).cmp(&(a.rss_bytes + a.swap_bytes)));
    all.truncate(5);
    all
}

fn read_state(path: &Path) -> AlertState {
    match std::fs::read_to_string(path) {
        Ok(text) => serde_json::from_str(&text).unwrap_or_else(|error| {
            tracing::warn!(%error, "alert state unreadable; starting fresh");
            AlertState::default()
        }),
        Err(_) => AlertState::default(),
    }
}

pub(crate) fn write_atomic(path: &Path, body: &str) -> std::io::Result<()> {
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, body)?;
    std::fs::rename(&tmp, path).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

fn set_marker(path: &Path, on: bool) -> bool {
    let was = path.exists();
    if on && !was {
        let _ = std::fs::write(path, chrono::Utc::now().to_rfc3339());
    } else if !on && was {
        let _ = std::fs::remove_file(path);
    }
    was
}

/// One watch tick: plan and send alerts first, then persist state, markers
/// and the status file. `notify` returns whether the owner was reached.
pub async fn tick<F, Fut, P>(
    dir: &Path,
    vols: Vec<Volume>,
    swap: Option<Swap>,
    offenders: Vec<Offender>,
    now_ms: i64,
    notify: F,
    mut start_prune: P,
) -> Report
where
    F: Fn(String) -> Fut,
    Fut: std::future::Future<Output = bool>,
    P: FnMut(),
{
    let state_path = dir.join(ALERT_STATE_FILE);
    let state = read_state(&state_path);
    let level = overall(&vols);
    let (alerts, mut next) = plan(&state, &vols, now_ms);
    let paused = wants_intake_pause(&vols, state.intake_paused);

    let mut lines: Vec<String> = alerts.iter().map(Alert::text).collect();
    if paused != state.intake_paused {
        lines.push(if paused {
            "⏸️ Autoship intake paused: a governed volume is critical. Runs in flight finish; no new run starts.".into()
        } else {
            "▶️ Autoship intake resumed.".into()
        });
    }
    let mut sent = None;
    let mut delivered = false;
    if !lines.is_empty() {
        let text = lines.join("\n");
        delivered = notify(text.clone()).await;
        if delivered {
            next = deliver(&next, &alerts, now_ms);
            next.intake_paused = paused;
        }
        sent = Some(text);
    }
    if let Err(error) = write_atomic(&state_path, &serde_json::to_string_pretty(&next).expect("state serializes")) {
        tracing::warn!(%error, "could not save alert state");
    }

    // Markers follow the measurement, whether or not the owner was reached.
    set_marker(&dir.join(INTAKE_MARKER), paused);
    let emergency = wants_emergency(&vols);
    if !set_marker(&dir.join(EMERGENCY_MARKER), emergency) && emergency {
        start_prune();
    }

    let generated_at = chrono::DateTime::from_timestamp_millis(now_ms).unwrap_or_else(chrono::Utc::now);
    // Hourly, from the prune pass; missing or unreadable means none yet.
    let scan = crate::disk_scan::read(dir);
    let status = serde_json::json!({
        "schema": 1,
        "generated_at": generated_at.to_rfc3339(),
        "stale_after_s": STALE_AFTER_S,
        "level": level,
        "volumes": vols,
        "autoship_intake_paused": paused,
        "swap": swap,
        "memory_offenders": offenders,
        // The first three are filled by later stages (#3494-#3497); present so
        // readers need no version check.
        "reaped_sessions": [],
        "prune_steps": [],
        "registry_skips": [],
        "top_consumers": scan.as_ref().map(|s| s.top_consumers.as_slice()).unwrap_or_default(),
        "unowned_growth": scan.as_ref().map(|s| s.unowned_growth.as_slice()).unwrap_or_default(),
        "disk_scan_at": scan.as_ref().map(|s| s.at.as_str()),
    });
    let status_error = write_atomic(&dir.join(STATUS_FILE), &serde_json::to_string_pretty(&status).expect("status serializes"))
        .err()
        .map(|e| e.to_string());
    Report { level, sent, delivered, status_error }
}

// ---------------------------------------------------------------------------
// Live probes
// ---------------------------------------------------------------------------

fn statvfs(path: &Path) -> Option<(u64, u64)> {
    use std::os::unix::ffi::OsStrExt;
    let c_path = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    // SAFETY: `c_path` is a valid NUL-terminated string; `buf` is zeroed and
    // fully written by a successful call.
    let mut buf: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(c_path.as_ptr(), &mut buf) } != 0 {
        return None;
    }
    let frsize = buf.f_frsize as u64;
    Some(((buf.f_bavail as u64).saturating_mul(frsize), (buf.f_blocks as u64).saturating_mul(frsize)))
}

/// A path is a mount point when its device differs from its parent's.
fn is_mount_point(path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let Some(parent) = path.parent() else { return true };
    match (std::fs::metadata(path), std::fs::metadata(parent)) {
        (Ok(here), Ok(up)) => here.dev() != up.dev(),
        _ => false,
    }
}

/// Measure every configured volume that exists on this host.
pub fn measure(watched: &[WatchedVolume]) -> Vec<Volume> {
    watched
        .iter()
        .filter(|w| w.mount.is_dir())
        .map(|w| {
            let mounted = is_mount_point(&w.mount);
            let (free, total) = if mounted { statvfs(&w.mount).unwrap_or((0, 0)) } else { (0, 0) };
            Volume {
                mount: w.mount.display().to_string(),
                mounted,
                free_bytes: free,
                total_bytes: total,
                governs_level: w.role == Role::Governed,
                level: level_for(w.role, mounted, free),
            }
        })
        .collect()
}

fn read_offenders() -> Vec<Offender> {
    let Ok(entries) = std::fs::read_dir("/proc") else { return Vec::new() };
    let all = entries
        .filter_map(|e| {
            let e = e.ok()?;
            let pid: u32 = e.file_name().to_str()?.parse().ok()?;
            let (comm, rss, swap) = parse_proc_status(&std::fs::read_to_string(e.path().join("status")).ok()?)?;
            let cgroup = std::fs::read_to_string(e.path().join("cgroup"))
                .ok()
                .and_then(|c| c.lines().last().map(|l| l.rsplit('/').next().unwrap_or("").to_string()))
                .unwrap_or_default();
            Some(Offender { pid, comm, rss_bytes: rss, swap_bytes: swap, cgroup })
        })
        .collect();
    top_offenders(all)
}

fn start_emergency_prune() {
    let result = std::process::Command::new("systemctl")
        .args(["--user", "start", "--no-block", "augmentagent-disk-prune.service"])
        .status();
    if !matches!(result, Ok(s) if s.success()) {
        tracing::warn!(?result, "could not start the emergency prune pass");
    }
}

fn reached_owner(fan: &crate::notify::FanOut) -> bool {
    use crate::notify::{Delivered, Outcome};
    fan.outcomes.iter().any(|(_, outcome)| {
        matches!(outcome, Outcome::Delivered(Delivered::Posted | Delivered::Queued | Delivered::Duplicate))
    })
}

/// Entry point for `augmentagent resource watch`.
pub async fn run(notify: bool, json: bool) -> anyhow::Result<i32> {
    let dir = augmentagent_channel_core::state_dir::state_dir()
        .ok_or_else(|| anyhow::anyhow!("no HOME to locate the state dir"))?;
    std::fs::create_dir_all(&dir)?;
    let watched = volumes_from(&std::env::var(VOLUMES_ENV).unwrap_or_else(|_| DEFAULT_VOLUMES.to_string()));
    let vols = measure(&watched);
    let swap = std::fs::read_to_string("/proc/swaps").ok().and_then(|t| parse_swaps(&t));
    let offenders = read_offenders();
    let now_ms = chrono::Utc::now().timestamp_millis();
    let report = tick(
        &dir,
        vols.clone(),
        swap,
        offenders,
        now_ms,
        |text| async move {
            if !notify {
                return false;
            }
            let fan = crate::notify::notify_owner(crate::notify::Notice::new("resource_watch", text)).await;
            reached_owner(&fan)
        },
        start_emergency_prune,
    )
    .await;
    if json {
        println!("{}", serde_json::json!({ "level": report.level, "volumes": vols, "sent": report.sent, "delivered": report.delivered, "status_error": report.status_error }));
    } else if let Some(text) = &report.sent {
        // Quiet when nothing changed: this runs every five minutes.
        println!("{} level={} delivered={}\n{text}", chrono::Utc::now().to_rfc3339(), report.level.as_str(), report.delivered);
    }
    if let Some(error) = &report.status_error {
        eprintln!("resource watch: could not write {STATUS_FILE}: {error}");
    }
    Ok(0)
}
#[cfg(test)]
mod tests {
    use super::*;

    const H: i64 = 3600 * 1000;

    fn vol(mount: &str, role: Role, free_gib: f64) -> Volume {
        let free_bytes = (free_gib * GIB as f64) as u64;
        Volume {
            mount: mount.into(),
            mounted: true,
            free_bytes,
            total_bytes: 200 * GIB,
            governs_level: role == Role::Governed,
            level: level_for(role, true, free_bytes),
        }
    }

    fn unmounted(mount: &str) -> Volume {
        Volume { mounted: false, level: level_for(Role::Governed, false, 0), ..vol(mount, Role::Governed, 0.0) }
    }

    #[test]
    fn levels_follow_the_gib_thresholds() {
        let g = |gib: f64| level_for(Role::Governed, true, (gib * GIB as f64) as u64);
        assert_eq!(g(25.0), Level::Ok);
        assert_eq!(g(24.99), Level::Warn);
        assert_eq!(g(15.0), Level::Warn);
        assert_eq!(g(14.99), Level::Urgent);
        assert_eq!(g(5.0), Level::Urgent);
        assert_eq!(g(4.99), Level::Critical);
        assert_eq!(g(0.0), Level::Critical);
        // GiB, not GB: 25e9 bytes is under 25 GiB.
        assert_eq!(level_for(Role::Governed, true, 25_000_000_000), Level::Warn);
    }

    #[test]
    fn an_unmounted_governed_volume_is_critical() {
        assert_eq!(level_for(Role::Governed, false, 900 * GIB), Level::Critical);
    }

    #[test]
    fn the_archive_only_warns_and_never_sets_the_level() {
        assert_eq!(level_for(Role::Archive, true, 99 * GIB), Level::Warn);
        assert_eq!(level_for(Role::Archive, true, 2 * GIB), Level::Warn);
        assert_eq!(level_for(Role::Archive, true, 100 * GIB), Level::Ok);
        let vols = [vol("/", Role::Governed, 40.0), vol("/mnt/archive", Role::Archive, 1.0)];
        assert_eq!(overall(&vols), Level::Ok);
    }

    #[test]
    fn overall_is_the_worst_governed_volume() {
        let vols = [vol("/", Role::Governed, 40.0), vol("/mnt/build", Role::Governed, 10.0), vol("/mnt/store", Role::Governed, 20.0)];
        assert_eq!(overall(&vols), Level::Urgent);
        assert_eq!(overall(&[vol("/", Role::Governed, 40.0), unmounted("/mnt/store")]), Level::Critical);
        assert_eq!(overall(&[]), Level::Ok);
    }

    #[test]
    fn volume_spec_parses_and_skips_junk() {
        let v = volumes_from("/:governed, /mnt/archive:archive,bad,/x:nope");
        assert_eq!(v, vec![
            WatchedVolume { mount: "/".into(), role: Role::Governed },
            WatchedVolume { mount: "/mnt/archive".into(), role: Role::Archive },
        ]);
        assert_eq!(volumes_from(DEFAULT_VOLUMES).len(), 4);
    }

    #[test]
    fn a_downward_crossing_alerts_once_and_jumps_are_one_alert() {
        let state = AlertState::default();
        let (alerts, _) = plan(&state, &[vol("/", Role::Governed, 3.0)], 0);
        assert_eq!(alerts.len(), 1, "ok -> critical in one tick is one alert: {alerts:?}");
        assert!(matches!(&alerts[0], Alert::Worse { to: Level::Critical, .. }));
        let state = deliver(&state, &alerts, 0);
        let (again, _) = plan(&state, &[vol("/", Role::Governed, 3.0)], H);
        assert!(again.is_empty(), "same level an hour later: silent");
    }

    #[test]
    fn each_step_down_is_its_own_crossing() {
        let mut state = AlertState::default();
        for (gib, want) in [(20.0, Level::Warn), (10.0, Level::Urgent), (2.0, Level::Critical)] {
            let (alerts, next) = plan(&state, &[vol("/", Role::Governed, gib)], 0);
            assert!(matches!(&alerts[..], [Alert::Worse { to, .. }] if *to == want), "{alerts:?}");
            state = deliver(&next, &alerts, 0);
        }
    }

    #[test]
    fn an_undelivered_alert_is_retried_next_tick() {
        let state = AlertState::default();
        let (alerts, next) = plan(&state, &[vol("/", Role::Governed, 10.0)], 0);
        assert_eq!(alerts.len(), 1);
        // Post failed: `next` (silent changes only) is what gets saved.
        let (retry, _) = plan(&next, &[vol("/", Role::Governed, 10.0)], 5 * 60 * 1000);
        assert_eq!(retry, alerts, "the same crossing is planned again");
    }

    #[test]
    fn critical_repeats_at_most_every_six_hours() {
        let state = deliver(&AlertState::default(), &plan(&AlertState::default(), &[vol("/", Role::Governed, 1.0)], 0).0, 0);
        assert!(plan(&state, &[vol("/", Role::Governed, 1.0)], 6 * H - 1).0.is_empty());
        let (alerts, _) = plan(&state, &[vol("/", Role::Governed, 1.0)], 6 * H);
        assert!(matches!(&alerts[..], [Alert::StillCritical { .. }]), "{alerts:?}");
    }

    #[test]
    fn recovery_needs_thirty_gib_so_twenty_five_does_not_flap() {
        let start = deliver(&AlertState::default(), &plan(&AlertState::default(), &[vol("/", Role::Governed, 20.0)], 0).0, 0);
        // Back to ok by level (27 GiB) but under the 30 GiB recovery line: silent, still "warn" for alerting.
        let (alerts, held) = plan(&start, &[vol("/", Role::Governed, 27.0)], H);
        assert!(alerts.is_empty(), "{alerts:?}");
        let (dip, _) = plan(&held, &[vol("/", Role::Governed, 24.0)], 2 * H);
        assert!(dip.is_empty(), "dipping under 25 again is not a new crossing: {dip:?}");
        let (rec, _) = plan(&held, &[vol("/", Role::Governed, 31.0)], 3 * H);
        assert!(matches!(&rec[..], [Alert::Recovered { .. }]), "{rec:?}");
        let after = deliver(&held, &rec, 3 * H);
        let (fresh, _) = plan(&after, &[vol("/", Role::Governed, 24.0)], 4 * H);
        assert!(matches!(&fresh[..], [Alert::Worse { to: Level::Warn, .. }]), "after recovery a new dip alerts: {fresh:?}");
    }

    #[test]
    fn improving_without_recovering_is_silent_and_rearms_the_lower_step() {
        let mut state = AlertState::default();
        state = deliver(&state, &plan(&state, &[vol("/", Role::Governed, 2.0)], 0).0, 0);
        let (alerts, next) = plan(&state, &[vol("/", Role::Governed, 20.0)], H);
        assert!(alerts.is_empty(), "critical -> warn says nothing: {alerts:?}");
        let (down, _) = plan(&next, &[vol("/", Role::Governed, 10.0)], 2 * H);
        assert!(matches!(&down[..], [Alert::Worse { to: Level::Urgent, .. }]), "{down:?}");
    }

    #[test]
    fn alert_text_names_the_volume_and_free_space() {
        let a = Alert::Worse { mount: "/mnt/store".into(), from: Level::Ok, to: Level::Critical, free_bytes: 3 * GIB, mounted: true };
        let t = a.text();
        assert!(t.contains("/mnt/store") && t.contains("3.0 GiB") && t.contains("critical"), "{t}");
        let gone = Alert::Worse { mount: "/mnt/store".into(), from: Level::Ok, to: Level::Critical, free_bytes: 0, mounted: false };
        assert!(gone.text().contains("not mounted"), "{}", gone.text());
    }

    #[test]
    fn intake_pauses_at_critical_and_resumes_with_headroom() {
        let crit = [vol("/", Role::Governed, 40.0), vol("/mnt/build", Role::Governed, 4.0)];
        assert!(wants_intake_pause(&crit, false));
        let edge = [vol("/", Role::Governed, 40.0), vol("/mnt/build", Role::Governed, 6.0)];
        assert!(!wants_intake_pause(&edge, false), "urgent alone never pauses");
        assert!(wants_intake_pause(&edge, true), "stays paused until 7.5 GiB, so 5 GiB does not flap");
        let ok = [vol("/", Role::Governed, 40.0), vol("/mnt/build", Role::Governed, 8.0)];
        assert!(!wants_intake_pause(&ok, true));
        let archive_low = [vol("/", Role::Governed, 40.0), vol("/mnt/archive", Role::Archive, 1.0)];
        assert!(!wants_intake_pause(&archive_low, false), "the archive never pauses intake");
    }

    #[test]
    fn emergency_prune_is_wanted_at_urgent_or_worse() {
        assert!(!wants_emergency(&[vol("/", Role::Governed, 20.0)]));
        assert!(wants_emergency(&[vol("/", Role::Governed, 14.0)]));
        assert!(wants_emergency(&[unmounted("/mnt/store")]) == false, "an unmounted volume is not fixed by pruning");
    }

    #[test]
    fn freshness_uses_generated_at_and_stale_after() {
        let now = chrono::Utc::now();
        let fresh = serde_json::json!({"generated_at": (now - chrono::Duration::seconds(60)).to_rfc3339(), "stale_after_s": 900});
        let stale = serde_json::json!({"generated_at": (now - chrono::Duration::seconds(901)).to_rfc3339(), "stale_after_s": 900});
        assert!(is_fresh(&fresh, now));
        assert!(!is_fresh(&stale, now));
        assert!(!is_fresh(&serde_json::json!({"schema": 1}), now), "malformed counts as stale");
    }

    fn harness() -> (tempfile::TempDir, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        (tempfile::tempdir().unwrap(), std::sync::Arc::new(std::sync::Mutex::new(Vec::new())))
    }

    #[tokio::test]
    async fn a_tick_copies_the_last_disk_scan_into_the_status() {
        let (dir, _) = harness();
        let status = || async {
            tick(dir.path(), vec![vol("/", Role::Governed, 90.0)], None, vec![], 0, |_| async { true }, || {}).await;
            serde_json::from_str::<serde_json::Value>(&std::fs::read_to_string(dir.path().join(STATUS_FILE)).unwrap()).unwrap()
        };
        let none = status().await;
        assert!(none["disk_scan_at"].is_null());
        assert_eq!(none["unowned_growth"], serde_json::json!([]));

        let growth = serde_json::json!([{"path": "/home/u/big", "bytes": 2, "delta": 1, "kind": "growth"}]);
        let consumers = serde_json::json!([{"entry": "tool-caches", "path": "/home/u/.cache/x", "bytes": 3}]);
        std::fs::write(
            dir.path().join(crate::disk_scan::FILE),
            serde_json::json!({"schema": 1, "at": "2026-12-27T00:00:00Z", "complete": true, "top_consumers": consumers, "unowned_growth": growth, "baseline": {}}).to_string(),
        )
        .unwrap();
        let read = status().await;
        assert_eq!(read["disk_scan_at"], "2026-12-27T00:00:00Z");
        assert_eq!(read["unowned_growth"], growth);
        assert_eq!(read["top_consumers"], consumers);
        assert!(read.get("baseline").is_none(), "the baseline stays in the scan file");
    }

    #[tokio::test]
    async fn a_tick_alerts_writes_status_and_sets_markers() {
        let (dir, sent) = harness();
        let vols = vec![vol("/", Role::Governed, 3.0), vol("/mnt/archive", Role::Archive, 500.0)];
        let prunes = std::sync::Arc::new(std::sync::Mutex::new(0));
        let (s, p) = (sent.clone(), prunes.clone());
        let report = tick(dir.path(), vols.clone(), None, vec![], 0, |t| { let s = s.clone(); async move { s.lock().unwrap().push(t); true } }, || *p.lock().unwrap() += 1).await;
        assert_eq!(report.level, Level::Critical);
        let sent = sent.lock().unwrap().clone();
        assert_eq!(sent.len(), 1, "one notice per tick: {sent:?}");
        assert!(sent[0].contains("intake paused"), "{}", sent[0]);
        assert!(dir.path().join(INTAKE_MARKER).exists());
        assert!(dir.path().join(EMERGENCY_MARKER).exists());
        assert_eq!(*prunes.lock().unwrap(), 1, "prune started once when the marker appears");
        let status: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(dir.path().join(STATUS_FILE)).unwrap()).unwrap();
        assert_eq!(status["level"], "critical");
        assert_eq!(status["stale_after_s"], STALE_AFTER_S);
        assert_eq!(status["autoship_intake_paused"], true);
        assert_eq!(status["volumes"].as_array().unwrap().len(), 2);
        for key in ["reaped_sessions", "prune_steps", "registry_skips", "top_consumers", "unowned_growth", "memory_offenders"] {
            assert!(status[key].is_array(), "{key} present for later stages");
        }

        // Next tick, still critical: no repeat, no second prune start.
        let (s, p) = (std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new())), prunes.clone());
        let s2 = s.clone();
        tick(dir.path(), vols, None, vec![], 5 * 60 * 1000, |t| { let s = s2.clone(); async move { s.lock().unwrap().push(t); true } }, || *p.lock().unwrap() += 1).await;
        assert!(s.lock().unwrap().is_empty());
        assert_eq!(*prunes.lock().unwrap(), 1);

        // Recovered: markers cleared, resume and recovery announced.
        let s3 = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let s4 = s3.clone();
        tick(dir.path(), vec![vol("/", Role::Governed, 40.0)], None, vec![], 10 * 60 * 1000, |t| { let s = s4.clone(); async move { s.lock().unwrap().push(t); true } }, || {}).await;
        assert!(!dir.path().join(INTAKE_MARKER).exists());
        assert!(!dir.path().join(EMERGENCY_MARKER).exists());
        let text = s3.lock().unwrap().join("\n");
        assert!(text.contains("recovered") && text.contains("intake resumed"), "{text}");
    }

    #[tokio::test]
    async fn a_failed_status_write_still_alerts() {
        let (dir, sent) = harness();
        // A directory where the status file should be: the rename fails.
        std::fs::create_dir(dir.path().join(STATUS_FILE)).unwrap();
        let s = sent.clone();
        let report = tick(dir.path(), vec![vol("/", Role::Governed, 1.0)], None, vec![], 0, |t| { let s = s.clone(); async move { s.lock().unwrap().push(t); true } }, || {}).await;
        assert_eq!(sent.lock().unwrap().len(), 1, "the alert went out first");
        assert!(report.status_error.is_some());
    }

    #[tokio::test]
    async fn an_unreached_owner_is_retried() {
        let (dir, _) = harness();
        let tries = std::sync::Arc::new(std::sync::Mutex::new(0));
        for at in [0, 5 * 60 * 1000] {
            let t = tries.clone();
            tick(dir.path(), vec![vol("/", Role::Governed, 10.0)], None, vec![], at, |_| { let t = t.clone(); async move { *t.lock().unwrap() += 1; false } }, || {}).await;
        }
        assert_eq!(*tries.lock().unwrap(), 2, "nothing delivered, so the crossing is sent again");
    }

    #[test]
    fn watch_state_tells_absent_from_stale() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(STATUS_FILE);
        let now = chrono::Utc::now();
        assert_eq!(watch_state_at(&path, now), WatchState::Absent, "never installed: not an alarm");
        std::fs::write(&path, serde_json::json!({"generated_at": now.to_rfc3339(), "stale_after_s": 900}).to_string()).unwrap();
        assert_eq!(watch_state_at(&path, now), WatchState::Reporting);
        assert_eq!(watch_state_at(&path, now + chrono::Duration::seconds(901)), WatchState::Stale);
        std::fs::write(&path, "{broken").unwrap();
        assert_eq!(watch_state_at(&path, now), WatchState::Stale, "unreadable counts as not reporting");
    }

    #[test]
    fn swaps_and_process_status_parse() {
        let swaps = "Filename\tType\tSize\tUsed\tPriority\n/swap.img file 4194300 3245468 -1\n/dev/zram0 partition 8137792 3250804 100\n";
        let s = parse_swaps(swaps).unwrap();
        assert_eq!(s.total_bytes, (4194300 + 8137792) * 1024);
        assert_eq!(s.used_bytes, (3245468 + 3250804) * 1024);
        let status = "Name:\tclaude\nVmRSS:\t  115712 kB\nVmSwap:\t 7792640 kB\n";
        assert_eq!(parse_proc_status(status), Some(("claude".into(), 115712 * 1024, 7792640 * 1024)));
    }

    #[test]
    fn offenders_are_the_top_five_over_one_gib() {
        let procs: Vec<Offender> = (0..8)
            .map(|i| Offender { pid: i, comm: format!("p{i}"), rss_bytes: i as u64 * GIB / 2, swap_bytes: 0, cgroup: String::new() })
            .collect();
        let top = top_offenders(procs);
        assert_eq!(top.iter().map(|o| o.pid).collect::<Vec<_>>(), vec![7, 6, 5, 4, 3]);
        assert!(top.iter().all(|o| o.rss_bytes + o.swap_bytes >= GIB));
    }
}
