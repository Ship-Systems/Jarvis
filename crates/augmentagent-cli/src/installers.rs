//! `augmentagent install <component>` / `augmentagent uninstall <component>` —
//! thin Rust shims that shell out to the idempotent `scripts/install-*.sh` /
//! `scripts/uninstall-*.sh` family (plus the systemd unit-template copy for
//! the browser sidecar stack).
//!
//! Pattern mirrors `invoice.rs`: env-resolved script dir, `tokio::process::Command`,
//! `Stdio::inherit()` for live stream, anyhow errors with stderr inlined.
//!
//! The shell installers branch on `uname -s` themselves (systemd user units
//! on Linux, launchd agents on macOS). The browser-sidecar stack is the one
//! component installed from Rust: systemd unit templates on Linux, generated
//! launchd agents on macOS (#1079), where there is a real display and so no
//! Xvfb.
//!
//! Install logic is NOT reimplemented in Rust — every component delegates to
//! the existing shell installer, which owns argument validation, idempotency,
//! and systemd interactions.

use std::path::PathBuf;
use std::process::Stdio;

use anyhow::{Context, Result};
use clap::{Args, Subcommand};
use tokio::process::Command;

/// Where the shell installers live. Override with `AUGMENTAGENT_SCRIPTS_DIR`
/// (daemon cwd is the repo root). Default matches `invoice.rs`'s convention.
fn scripts_dir() -> String {
    std::env::var("AUGMENTAGENT_SCRIPTS_DIR").unwrap_or_else(|_| "scripts".to_string())
}

pub(crate) fn valid_tenant_name(name: &str) -> Result<(), String> {
    if name.is_empty()
        || name.len() > 63
        || name.starts_with('-')
        || name.ends_with('-')
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
    {
        return Err(
            "tenant name must be 1-63 lowercase letters, digits, or internal hyphens".into(),
        );
    }
    Ok(())
}

fn parse_tenant_name(name: &str) -> Result<String, String> {
    valid_tenant_name(name)?;
    Ok(name.to_owned())
}

/// Where the systemd unit templates live (browser-sidecar uses these directly
/// rather than via a shell installer). Override with `AUGMENTAGENT_SYSTEMD_DIR`.
fn systemd_dir() -> String {
    std::env::var("AUGMENTAGENT_SYSTEMD_DIR").unwrap_or_else(|_| "systemd".to_string())
}

/// Per-user systemd unit directory (`$XDG_CONFIG_HOME/systemd/user`, default
/// `~/.config/systemd/user`). Matches what every install-*.sh script targets.
fn user_unit_dir() -> Result<PathBuf> {
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
        if !xdg.is_empty() {
            return Ok(PathBuf::from(xdg).join("systemd").join("user"));
        }
    }
    let home = std::env::var("HOME").context(
        "HOME unset — cannot resolve ~/.config/systemd/user. Set HOME or XDG_CONFIG_HOME.",
    )?;
    Ok(PathBuf::from(home).join(".config").join("systemd").join("user"))
}

/// Sibling unit files copied as a set for `browser-sidecar` (matches
/// `systemd/README.md`'s install incantation, ~lines 34-47).
const BROWSER_SIDECAR_UNITS: &[&str] = &[
    "augmentagent-xvfb.service",
    "augmentagent-chromium.service",
    "augmentagent-browser-sidecar.service",
];

/// Flags every install variant accepts. Flattened into each `Component`
/// variant so the user can write `install dashboard --rebuild --json`
/// (clap-style: parent flags must precede the subcommand otherwise).
#[derive(Args, Clone, Debug, Default)]
pub struct InstallFlags {
    /// Run `cargo build --release -p augmentagent-cli && npm run build`
    /// before invoking the install script. No-op for uninstall.
    #[arg(long, default_value_t = false)]
    pub rebuild: bool,
    /// Suppress live stream; emit one JSON summary at end:
    /// `{component, action, succeeded, stdout_tail, stderr_tail}`.
    #[arg(long, default_value_t = false)]
    pub json: bool,
}

/// Flags every uninstall variant accepts (subset of `InstallFlags` —
/// `--rebuild` doesn't apply when tearing down).
#[derive(Args, Clone, Debug, Default)]
pub struct UninstallFlags {
    /// Suppress live stream; emit one JSON summary at end:
    /// `{component, action, succeeded, stdout_tail, stderr_tail}`.
    #[arg(long, default_value_t = false)]
    pub json: bool,
}

/// One component the `/setup` skill can install. Each variant maps 1:1 to a
/// `scripts/install-<name>.sh` (or the systemd unit-file copy for
/// `BrowserSidecar`).
///
/// Each variant carries its own `InstallFlags` (rebuild + json) so the flags
/// can be passed positionally after the component name, matching the issue's
/// acceptance criteria (`install dashboard --rebuild`, `install dashboard --json`).
#[derive(Subcommand, Clone, Debug)]
pub enum InstallComponent {
    /// systemd user unit for the Rust daemon (`scripts/install-autostart.sh`).
    Autostart {
        #[command(flatten)]
        flags: InstallFlags,
    },
    /// 5-minute auto-update timer (`scripts/install-autoupdate.sh`).
    Autoupdate {
        #[command(flatten)]
        flags: InstallFlags,
    },
    /// Dashboard systemd unit on `$DASHBOARD_PORT`
    /// (`scripts/install-dashboard.sh`). NOTE: no uninstall script exists
    /// upstream; `uninstall dashboard` surfaces that as an explicit error.
    Dashboard {
        #[command(flatten)]
        flags: InstallFlags,
    },
    /// Daily digest timer (`scripts/install-digest.sh`). Honours
    /// `AUGMENTAGENT_DIGEST_HOUR` / `AUGMENTAGENT_DIGEST_MINUTE` from the
    /// caller's environment.
    Digest {
        #[command(flatten)]
        flags: InstallFlags,
    },
    /// Calendar ingest timer (`scripts/install-calendar.sh`, #376). The
    /// calendar channel is not spawned by `serve` — this timer drives it.
    /// Honours `AUGMENTAGENT_CALENDAR_INTERVAL_MIN` (default 30).
    Calendar {
        #[command(flatten)]
        flags: InstallFlags,
    },
    /// Multi-tenant daemon (`scripts/install-tenant.sh <name>`). The slug
    /// must be lowercase `[a-z0-9-]`; the underlying script enforces this.
    Tenant {
        /// Tenant slug (lowercase `[a-z0-9-]`, no leading/trailing `-`).
        #[arg(long, value_parser = parse_tenant_name)]
        name: String,
        #[command(flatten)]
        flags: InstallFlags,
    },
    /// Xvfb + headed Chromium + Python browser sidecar stack. Copies the
    /// three `.service` files from `systemd/` to `~/.config/systemd/user/`,
    /// reloads, and enables them.
    BrowserSidecar {
        #[command(flatten)]
        flags: InstallFlags,
    },
}

/// One component the `/setup` skill can uninstall. Mirrors `InstallComponent`
/// but carries `UninstallFlags` (no `--rebuild`).
#[derive(Subcommand, Clone, Debug)]
pub enum UninstallComponent {
    /// systemd user unit for the Rust daemon (`scripts/uninstall-autostart.sh`).
    Autostart {
        #[command(flatten)]
        flags: UninstallFlags,
    },
    /// 5-minute auto-update timer (`scripts/uninstall-autoupdate.sh`).
    Autoupdate {
        #[command(flatten)]
        flags: UninstallFlags,
    },
    /// Dashboard. NO upstream `uninstall-dashboard.sh` exists — this errors
    /// out with manual-removal instructions rather than silently no-opping.
    Dashboard {
        #[command(flatten)]
        flags: UninstallFlags,
    },
    /// Daily digest timer (`scripts/uninstall-digest.sh`).
    Digest {
        #[command(flatten)]
        flags: UninstallFlags,
    },
    /// Calendar ingest timer (`scripts/uninstall-calendar.sh`).
    Calendar {
        #[command(flatten)]
        flags: UninstallFlags,
    },
    /// Multi-tenant daemon (`scripts/uninstall-tenant.sh <name>`).
    Tenant {
        /// Tenant slug (lowercase `[a-z0-9-]`, no leading/trailing `-`).
        #[arg(long, value_parser = parse_tenant_name)]
        name: String,
        #[command(flatten)]
        flags: UninstallFlags,
    },
    /// Xvfb + headed Chromium + Python browser sidecar stack. Disables +
    /// stops the three units, removes the copied unit files, reloads.
    BrowserSidecar {
        #[command(flatten)]
        flags: UninstallFlags,
    },
}

impl InstallComponent {
    fn flags(&self) -> &InstallFlags {
        match self {
            InstallComponent::Autostart { flags }
            | InstallComponent::Autoupdate { flags }
            | InstallComponent::Dashboard { flags }
            | InstallComponent::Digest { flags }
            | InstallComponent::Calendar { flags }
            | InstallComponent::Tenant { flags, .. }
            | InstallComponent::BrowserSidecar { flags } => flags,
        }
    }
    fn label(&self) -> String {
        match self {
            InstallComponent::Autostart { .. } => "autostart".into(),
            InstallComponent::Autoupdate { .. } => "autoupdate".into(),
            InstallComponent::Dashboard { .. } => "dashboard".into(),
            InstallComponent::Digest { .. } => "digest".into(),
            InstallComponent::Calendar { .. } => "calendar".into(),
            InstallComponent::Tenant { name, .. } => format!("tenant:{name}"),
            InstallComponent::BrowserSidecar { .. } => "browser-sidecar".into(),
        }
    }
}

impl UninstallComponent {
    fn flags(&self) -> &UninstallFlags {
        match self {
            UninstallComponent::Autostart { flags }
            | UninstallComponent::Autoupdate { flags }
            | UninstallComponent::Dashboard { flags }
            | UninstallComponent::Digest { flags }
            | UninstallComponent::Calendar { flags }
            | UninstallComponent::Tenant { flags, .. }
            | UninstallComponent::BrowserSidecar { flags } => flags,
        }
    }
    fn label(&self) -> String {
        match self {
            UninstallComponent::Autostart { .. } => "autostart".into(),
            UninstallComponent::Autoupdate { .. } => "autoupdate".into(),
            UninstallComponent::Dashboard { .. } => "dashboard".into(),
            UninstallComponent::Digest { .. } => "digest".into(),
            UninstallComponent::Calendar { .. } => "calendar".into(),
            UninstallComponent::Tenant { name, .. } => format!("tenant:{name}"),
            UninstallComponent::BrowserSidecar { .. } => "browser-sidecar".into(),
        }
    }
}

/// Captured output from a child process (only populated in `--json` mode).
#[derive(Default)]
struct Captured {
    stdout: String,
    stderr: String,
}

/// Tail the last `max` chars of `s`, prefixing with `…` on truncation. Used
/// to keep the JSON summary small while preserving the actionable tail.
fn tail(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let cut = s.len().saturating_sub(max);
    let mut start = cut;
    while start < s.len() && !s.is_char_boundary(start) {
        start += 1;
    }
    format!("…{}", &s[start..])
}

/// JSON summary emitted to stdout when `--json` is set. Field shape matches
/// the issue spec verbatim.
fn emit_summary(component_label: &str, action: &str, succeeded: bool, cap: &Captured) {
    let summary = serde_json::json!({
        "component": component_label,
        "action": action,
        "succeeded": succeeded,
        "stdout_tail": tail(&cap.stdout, 4096),
        "stderr_tail": tail(&cap.stderr, 4096),
    });
    println!("{summary}");
}

/// Spawn `cmd` either streaming live (Stdio::inherit) or capturing both
/// streams for the JSON summary. Returns whether the child exited 0 and
/// the captured output (empty strings when streaming).
async fn run_child(mut cmd: Command, json: bool, cap: &mut Captured) -> Result<bool> {
    cmd.stdin(Stdio::null());
    if json {
        cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
        let out = cmd.output().await.context("spawning child process")?;
        cap.stdout.push_str(&String::from_utf8_lossy(&out.stdout));
        cap.stderr.push_str(&String::from_utf8_lossy(&out.stderr));
        Ok(out.status.success())
    } else {
        cmd.stdout(Stdio::inherit()).stderr(Stdio::inherit());
        let mut child = cmd.spawn().context("spawning child process")?;
        let status = child.wait().await.context("waiting on child process")?;
        Ok(status.success())
    }
}

/// `cargo build --release -p augmentagent-cli && npm run build`. Invoked
/// before the install script when `--rebuild` is set.
async fn rebuild(json: bool, cap: &mut Captured) -> Result<()> {
    let mut cargo = Command::new("cargo");
    cargo
        .arg("build")
        .arg("--release")
        .arg("-p")
        .arg("augmentagent-cli");
    if !run_child(cargo, json, cap).await? {
        anyhow::bail!(
            "rebuild failed: `cargo build --release -p augmentagent-cli` exited non-zero"
        );
    }
    let mut npm = Command::new("npm");
    npm.arg("run").arg("build");
    if !run_child(npm, json, cap).await? {
        anyhow::bail!("rebuild failed: `npm run build` exited non-zero");
    }
    Ok(())
}

/// Run a `scripts/<script>` invocation with optional extra args. The script
/// must already be executable (the repo's `install-git-hooks.sh` does that).
async fn run_script(
    script: &str,
    extra_args: &[&str],
    json: bool,
    cap: &mut Captured,
) -> Result<bool> {
    let dir = scripts_dir();
    let path = format!("{dir}/{script}");
    let mut cmd = Command::new(&path);
    for a in extra_args {
        cmd.arg(a);
    }
    run_child(cmd, json, cap)
        .await
        .with_context(|| format!("running {path}"))
}

/// Append a progress line to the live stream or the JSON capture.
fn note(json: bool, cap: &mut Captured, tag: &str, msg: String) {
    if json {
        cap.stdout.push_str(&msg);
        cap.stdout.push('\n');
    } else {
        eprintln!("[{tag}] {msg}");
    }
}

/// #1079 — the macOS browser stack: a headed Chrome/Chromium on the real
/// display plus the Python sidecar, each a launchd agent. Paths are absolute
/// because launchd has no `%h`.
mod macos_browser {
    use std::path::{Path, PathBuf};

    use anyhow::{Context, Result};

    use crate::platform::{self, gui_domain, launchd_job, plist_path, service_target, AgentPlist};

    pub const CHROMIUM_LABEL: &str = "com.nolanmak.augmentagent.chromium";
    pub const SIDECAR_LABEL: &str = "com.nolanmak.augmentagent.browser-sidecar";

    const CHROME_CANDIDATES: &[&str] = &[
        "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
        "/Applications/Chromium.app/Contents/MacOS/Chromium",
    ];

    /// `AUGMENTAGENT_CHROMIUM_BIN`, else the first installed Chrome/Chromium.
    fn chromium_bin() -> Result<String> {
        if let Ok(p) = std::env::var("AUGMENTAGENT_CHROMIUM_BIN") {
            if !p.is_empty() {
                return Ok(p);
            }
        }
        CHROME_CANDIDATES
            .iter()
            .find(|p| Path::new(p).exists())
            .map(|p| p.to_string())
            .context(
                "no Chrome or Chromium in /Applications — install one or set AUGMENTAGENT_CHROMIUM_BIN",
            )
    }

    fn state_dir() -> Result<PathBuf> {
        augmentagent_channel_core::state_dir::state_dir()
            .context("cannot resolve the state dir (HOME unset)")
    }

    /// Both plists, rendered. Pure apart from path lookups, so it is testable.
    pub fn render(repo_root: &Path, chromium: &str, state: &Path, home: &str) -> Vec<(&'static str, String)> {
        let path_env = format!("{home}/.local/bin:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin");
        let profile = state.join("browser-profile").to_string_lossy().to_string();
        let log = |name: &str| state.join(name).to_string_lossy().to_string();
        let chromium_args: Vec<String> = [
            chromium,
            "--remote-debugging-port=9223",
            "--remote-debugging-address=127.0.0.1",
            &format!("--user-data-dir={profile}"),
            "--no-first-run",
            "--no-default-browser-check",
            "--disable-features=IsolateOrigins,site-per-process",
            "--window-size=1600,1200",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let chromium_env = [("PATH", path_env.clone())];
        let chromium_log = log("chromium.log");
        let chromium_plist = AgentPlist {
            label: CHROMIUM_LABEL,
            program_arguments: &chromium_args,
            working_directory: None,
            environment: &chromium_env,
            stdout_path: &chromium_log,
            stderr_path: &chromium_log,
            resource_limits: None,
        }
        .render();

        let sidecar_dir = repo_root.join("sidecars/browser");
        let sock = augmentagent_browser_client::default_socket_path()
            .to_string_lossy()
            .to_string();
        let python = sidecar_dir.join(".venv/bin/python").to_string_lossy().to_string();
        let sidecar_args = vec![
            python.clone(),
            repo_root.join("scripts/start-sidecar.py").to_string_lossy().to_string(),
            "browser".to_string(),
            sock.clone(),
            python,
            sidecar_dir.join("sidecar.py").to_string_lossy().to_string(),
        ];
        let sidecar_env = [
            ("PATH", path_env),
            ("PYTHONUNBUFFERED", "1".to_string()),
            ("AUGMENTAGENT_BROWSER_CDP", "http://127.0.0.1:9223".to_string()),
            ("AUGMENTAGENT_BROWSER_SOCK", sock),
        ];
        let sidecar_log = log("browser-sidecar.log");
        let sidecar_dir_s = sidecar_dir.to_string_lossy().to_string();
        let sidecar_plist = AgentPlist {
            label: SIDECAR_LABEL,
            program_arguments: &sidecar_args,
            working_directory: Some(&sidecar_dir_s),
            environment: &sidecar_env,
            stdout_path: &sidecar_log,
            stderr_path: &sidecar_log,
            resource_limits: None,
        }
        .render();
        vec![(CHROMIUM_LABEL, chromium_plist), (SIDECAR_LABEL, sidecar_plist)]
    }

    fn launchctl_ok(args: &[&str], notes: &mut Vec<String>) -> bool {
        match platform::launchctl(args) {
            Ok((true, _)) => true,
            Ok((false, err)) => {
                notes.push(format!("launchctl {} failed: {err}", args.join(" ")));
                false
            }
            Err(e) => {
                notes.push(format!("spawning launchctl failed: {e}"));
                false
            }
        }
    }

    pub fn install(notes: &mut Vec<String>) -> Result<bool> {
        let repo_root = std::env::current_dir().context("resolving the repo root (cwd)")?;
        let python = repo_root.join("sidecars/browser/.venv/bin/python");
        if !python.exists() {
            anyhow::bail!(
                "{} missing — run sidecars/browser/setup.sh first",
                python.display()
            );
        }
        let home = std::env::var("HOME").context("HOME unset")?;
        let state = state_dir()?;
        std::fs::create_dir_all(state.join("browser-profile"))
            .with_context(|| format!("creating {}", state.display()))?;
        let chromium = chromium_bin()?;
        let dir = platform::launch_agents_dir().context("HOME unset")?;
        std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
        let mut ok = true;
        for (label, body) in render(&repo_root, &chromium, &state, &home) {
            let plist = plist_path(label).context("HOME unset")?;
            if launchd_job(label).loaded {
                launchctl_ok(&["bootout", &service_target(label)], notes);
            }
            std::fs::write(&plist, body).with_context(|| format!("writing {}", plist.display()))?;
            notes.push(format!("wrote {}", plist.display()));
            let plist_s = plist.to_string_lossy().to_string();
            ok &= launchctl_ok(&["bootstrap", &gui_domain(), &plist_s], notes);
        }
        Ok(ok)
    }

    pub fn uninstall(notes: &mut Vec<String>) -> Result<bool> {
        let mut ok = true;
        for label in [SIDECAR_LABEL, CHROMIUM_LABEL] {
            if launchd_job(label).loaded {
                ok &= launchctl_ok(&["bootout", &service_target(label)], notes);
            }
            let plist = plist_path(label).context("HOME unset")?;
            if plist.exists() {
                match std::fs::remove_file(&plist) {
                    Ok(()) => notes.push(format!("removed {}", plist.display())),
                    Err(e) => notes.push(format!("failed to remove {}: {e}", plist.display())),
                }
            }
        }
        Ok(ok)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn renders_chromium_and_sidecar_agents_without_xvfb() {
            let plists = render(
                Path::new("/Users/op/AugmentAgent"),
                "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
                Path::new("/Users/op/.local/state/augmentagent"),
                "/Users/op",
            );
            let labels: Vec<_> = plists.iter().map(|(l, _)| *l).collect();
            assert_eq!(labels, vec![CHROMIUM_LABEL, SIDECAR_LABEL]);
            let (_, chromium) = &plists[0];
            assert!(chromium.contains("<string>--remote-debugging-port=9223</string>"));
            assert!(chromium.contains(
                "--user-data-dir=/Users/op/.local/state/augmentagent/browser-profile"
            ));
            assert!(!chromium.contains("DISPLAY"));
            let (_, sidecar) = &plists[1];
            assert!(sidecar.contains(
                "<string>/Users/op/AugmentAgent/sidecars/browser/.venv/bin/python</string>"
            ));
            assert!(sidecar.contains("/Users/op/AugmentAgent/scripts/start-sidecar.py"));
            assert!(sidecar.contains("<key>AUGMENTAGENT_BROWSER_SOCK</key>"));
            assert!(sidecar.contains("/Users/op/.local/state/augmentagent/browser-sidecar.log"));
        }
    }
}

mod macos_tenant {
    use std::fs::{self, OpenOptions};
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};

    use anyhow::{Context, Result};

    use crate::platform::{self, gui_domain, launchd_job, service_target, AgentPlist, ResourceLimits};

    /// The Linux unit's defaults (`scripts/install-autostart.sh`), so a
    /// tenant gets the same ceilings on either platform.
    pub const DEFAULT_LIMITS: ResourceLimits = ResourceLimits { processes: 2048, open_files: 4096 };

    /// Ceilings from the same variables the Linux unit reads; an override
    /// that is not a positive integer refuses the install.
    pub fn resource_limits_from_env() -> Result<ResourceLimits> {
        let read = |variable: &str, default: u32| match std::env::var(variable) {
            Ok(value) => parse_resource_limit(variable, Some(&value), default),
            Err(std::env::VarError::NotPresent) => parse_resource_limit(variable, None, default),
            Err(std::env::VarError::NotUnicode(_)) => anyhow::bail!("{variable} must be a positive integer"),
        };
        Ok(ResourceLimits {
            processes: read("AUGMENTAGENT_UNIT_TASKS_MAX", DEFAULT_LIMITS.processes)?,
            open_files: read("AUGMENTAGENT_UNIT_NOFILE", DEFAULT_LIMITS.open_files)?,
        })
    }

    pub fn parse_resource_limit(variable: &str, value: Option<&str>, default: u32) -> Result<u32> {
        match value {
            None => Ok(default),
            Some(value) => match value.trim().parse::<u32>() {
                Ok(value) if value > 0 => Ok(value),
                _ => anyhow::bail!("{variable} must be a positive integer"),
            },
        }
    }

    pub struct TenantPlan {
        pub creates: Vec<PathBuf>,
        pub writes: Vec<PathBuf>,
        pub removes: Vec<PathBuf>,
        pub data_dir: PathBuf,
        pub wiki_dir: PathBuf,
        pub log_dir: PathBuf,
        pub env_file: PathBuf,
        pub plist: PathBuf,
        label: String,
        pub(super) plist_body: String,
        pub(super) env_body: Option<String>,
    }

    fn label(name: &str) -> String {
        format!("com.nolanmak.augmentagent.tenant-{name}")
    }

    fn validate_name(name: &str) -> Result<()> {
        if name.is_empty()
            || name.starts_with('-')
            || name.ends_with('-')
            || !name.bytes().all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
        {
            anyhow::bail!("tenant name must be lowercase [a-z0-9-], without leading or trailing '-'");
        }
        Ok(())
    }

    fn env_skeleton(name: &str, db: &Path) -> String {
        format!(
            "# Per-tenant configuration for {name}.\n\
             # Fill in the blank credentials before starting this tenant.\n\n\
             AUGMENTAGENT_DB={}\n\n\
             DISCORD_BOT_TOKEN=\n\
             DISCORD_CHANNEL_ID=\n\n\
             COMPOSIO_API_KEY=\n",
            db.display()
        )
    }

    /// Produce a tenant-only lifecycle plan. `.env` is loaded by dotenv from
    /// the plist's working directory.
    pub fn plan(home: &Path, name: &str, env_exists: bool) -> TenantPlan {
        plan_with_limits(home, name, env_exists, DEFAULT_LIMITS)
    }

    pub fn plan_with_limits(home: &Path, name: &str, env_exists: bool, limits: ResourceLimits) -> TenantPlan {
        let data_dir = home
            .join(".local/share")
            .join(format!("augmentagent-tenant-{name}"));
        let wiki_dir = data_dir.join("wiki");
        let log_dir = home
            .join(".local/state")
            .join(format!("augmentagent-tenant-{name}"));
        let env_file = data_dir.join(".env");
        let tenant_label = label(name);
        let plist = home
            .join("Library/LaunchAgents")
            .join(format!("{tenant_label}.plist"));
        let db = data_dir.join("data.db");
        let plist_body = render(
            home,
            name,
            &data_dir,
            &wiki_dir,
            &log_dir,
            &db,
            env_exists,
            limits,
        );
        let mut writes = vec![plist.clone()];
        if !env_exists {
            writes.push(env_file.clone());
        }
        TenantPlan {
            creates: vec![data_dir.clone(), wiki_dir.clone(), log_dir.clone()],
            writes,
            removes: Vec::new(),
            data_dir,
            wiki_dir,
            log_dir,
            env_file,
            plist,
            label: tenant_label,
            plist_body,
            env_body: (!env_exists).then(|| env_skeleton(name, &db)),
        }
    }

    pub fn render(
        home: &Path,
        name: &str,
        data_dir: &Path,
        wiki_dir: &Path,
        log_dir: &Path,
        db: &Path,
        start_at_load: bool,
        limits: ResourceLimits,
    ) -> String {
        let binary = home.join(".local/bin/augmentagent").to_string_lossy().to_string();
        let args = vec![
            binary,
            "--db".to_string(),
            db.to_string_lossy().to_string(),
            "--wiki-dir".to_string(),
            wiki_dir.to_string_lossy().to_string(),
            "serve".to_string(),
            "--no-email".to_string(),
            "true".to_string(),
            "--dry-run".to_string(),
            "false".to_string(),
            "--interval-secs".to_string(),
            "120".to_string(),
        ];
        let working_directory = data_dir.to_string_lossy().to_string();
        let stdout = log_dir.join("stdout.log").to_string_lossy().to_string();
        let stderr = log_dir.join("stderr.log").to_string_lossy().to_string();
        let plist_body = AgentPlist {
            label: &label(name),
            program_arguments: &args,
            working_directory: Some(&working_directory),
            environment: &[],
            stdout_path: &stdout,
            stderr_path: &stderr,
            resource_limits: Some(limits),
        }
        .render();
        if start_at_load {
            plist_body
        } else {
            let plist_body = plist_body.replacen(
                "<key>RunAtLoad</key>\n    <true/>",
                "<key>RunAtLoad</key>\n    <false/>",
                1,
            );
            plist_body.replacen(
                "<key>KeepAlive</key>\n    <dict>\n        <key>SuccessfulExit</key>\n        <false/>\n        <key>Crashed</key>\n        <true/>\n    </dict>",
                "<key>KeepAlive</key>\n    <false/>",
                1,
            )
        }
    }

    pub fn uninstall_plan(home: &Path, name: &str) -> TenantPlan {
        let mut plan = plan(home, name, true);
        plan.creates.clear();
        plan.writes.clear();
        plan.removes.push(plan.plist.clone());
        plan
    }

    fn owner_only(path: &Path) -> Result<()> {
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))
            .with_context(|| format!("setting owner-only permissions on {}", path.display()))
    }

    fn atomic_write(path: &Path, body: &str) -> Result<()> {
        let temporary = path.with_extension(format!("tmp-{}", std::process::id()));
        fs::write(&temporary, body).with_context(|| format!("writing {}", temporary.display()))?;
        fs::set_permissions(&temporary, fs::Permissions::from_mode(0o600))
            .with_context(|| format!("setting permissions on {}", temporary.display()))?;
        fs::rename(&temporary, path).with_context(|| format!("replacing {}", path.display()))
    }

    fn launchctl(args: &[&str]) -> Result<bool> {
        let (ok, stderr) = platform::launchctl(args).context("spawning launchctl")?;
        if !ok {
            anyhow::bail!("launchctl {} failed: {stderr}", args.join(" "));
        }
        Ok(true)
    }

    fn execute_install(plan: &TenantPlan, notes: &mut Vec<String>) -> Result<bool> {
        for directory in &plan.creates {
            fs::create_dir_all(directory).with_context(|| format!("creating {}", directory.display()))?;
            owner_only(directory)?;
        }
        if let Some(body) = &plan.env_body {
            match OpenOptions::new().write(true).create_new(true).open(&plan.env_file) {
                Ok(mut file) => {
                    file.write_all(body.as_bytes())
                        .with_context(|| format!("writing {}", plan.env_file.display()))?;
                    file.set_permissions(fs::Permissions::from_mode(0o600))
                        .with_context(|| format!("setting permissions on {}", plan.env_file.display()))?;
                    notes.push(format!("wrote skeleton {}; not starting tenant", plan.env_file.display()));
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    notes.push(format!("keeping existing {}", plan.env_file.display()));
                }
                Err(e) => return Err(e).with_context(|| format!("creating {}", plan.env_file.display())),
            }
        }
        let dir = platform::launch_agents_dir().context("HOME unset")?;
        fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
        atomic_write(&plan.plist, &plan.plist_body)?;
        notes.push(format!("wrote {}", plan.plist.display()));
        if launchd_job(&plan.label).loaded {
            launchctl(&["bootout", &service_target(&plan.label)])?;
        }
        let plist = plan.plist.to_string_lossy().to_string();
        launchctl(&["bootstrap", &gui_domain(), &plist])
    }

    fn execute_uninstall(plan: &TenantPlan, notes: &mut Vec<String>) -> Result<bool> {
        if launchd_job(&plan.label).loaded {
            launchctl(&["bootout", &service_target(&plan.label)])?;
        }
        if plan.plist.exists() {
            fs::remove_file(&plan.plist).with_context(|| format!("removing {}", plan.plist.display()))?;
            notes.push(format!("removed {}", plan.plist.display()));
        }
        Ok(true)
    }

    pub fn install(name: &str, notes: &mut Vec<String>) -> Result<bool> {
        validate_name(name)?;
        let home = PathBuf::from(std::env::var("HOME").context("HOME unset")?);
        let env_exists = home
            .join(".local/share")
            .join(format!("augmentagent-tenant-{name}/.env"))
            .exists();
        let limits = resource_limits_from_env()?;
        execute_install(&plan_with_limits(&home, name, env_exists, limits), notes)
    }

    pub fn uninstall(name: &str, notes: &mut Vec<String>) -> Result<bool> {
        validate_name(name)?;
        let home = PathBuf::from(std::env::var("HOME").context("HOME unset")?);
        execute_uninstall(&uninstall_plan(&home, name), notes)
    }
}

async fn install_macos_tenant(name: &str, json: bool, cap: &mut Captured) -> Result<bool> {
    let mut notes = Vec::new();
    let res = macos_tenant::install(name, &mut notes);
    for note_text in notes {
        note(json, cap, "install tenant", note_text);
    }
    res
}

async fn uninstall_macos_tenant(name: &str, json: bool, cap: &mut Captured) -> Result<bool> {
    let mut notes = Vec::new();
    let res = macos_tenant::uninstall(name, &mut notes);
    for note_text in notes {
        note(json, cap, "uninstall tenant", note_text);
    }
    res
}

async fn install_browser_sidecar(json: bool, cap: &mut Captured) -> Result<bool> {
    if crate::platform::ServiceManager::detect().is_launchd() {
        let mut notes = Vec::new();
        let res = macos_browser::install(&mut notes);
        for n in notes {
            note(json, cap, "install browser-sidecar", n);
        }
        return res;
    }
    install_browser_sidecar_systemd(json, cap).await
}

async fn uninstall_browser_sidecar(json: bool, cap: &mut Captured) -> Result<bool> {
    if crate::platform::ServiceManager::detect().is_launchd() {
        let mut notes = Vec::new();
        let res = macos_browser::uninstall(&mut notes);
        for n in notes {
            note(json, cap, "uninstall browser-sidecar", n);
        }
        return res;
    }
    uninstall_browser_sidecar_systemd(json, cap).await
}

/// Copy the three browser-sidecar unit files into `~/.config/systemd/user/`,
/// reload systemd, then enable + start them. Mirrors `systemd/README.md`.
async fn install_browser_sidecar_systemd(json: bool, cap: &mut Captured) -> Result<bool> {
    let dest = user_unit_dir()?;
    std::fs::create_dir_all(&dest)
        .with_context(|| format!("creating {}", dest.display()))?;
    let src_dir = systemd_dir();
    for unit in BROWSER_SIDECAR_UNITS {
        let src = PathBuf::from(&src_dir).join(unit);
        let dst = dest.join(unit);
        std::fs::copy(&src, &dst).with_context(|| {
            format!("copying {} → {}", src.display(), dst.display())
        })?;
        if !json {
            eprintln!("[install browser-sidecar] copied {} → {}", src.display(), dst.display());
        } else {
            cap.stdout
                .push_str(&format!("copied {} → {}\n", src.display(), dst.display()));
        }
    }
    let mut reload = Command::new("systemctl");
    reload.arg("--user").arg("daemon-reload");
    if !run_child(reload, json, cap).await? {
        return Ok(false);
    }
    let mut enable = Command::new("systemctl");
    enable.arg("--user").arg("enable").arg("--now");
    for unit in BROWSER_SIDECAR_UNITS {
        enable.arg(unit);
    }
    run_child(enable, json, cap).await
}

/// Inverse of `install_browser_sidecar`: disable + stop, remove unit files,
/// reload. Safe to re-run on a system that was never installed (systemctl
/// no-ops on missing units; we tolerate copy-removal failures).
async fn uninstall_browser_sidecar_systemd(json: bool, cap: &mut Captured) -> Result<bool> {
    let mut disable = Command::new("systemctl");
    disable.arg("--user").arg("disable").arg("--now");
    for unit in BROWSER_SIDECAR_UNITS {
        disable.arg(unit);
    }
    // Disable may fail if units don't exist — that's fine, keep going.
    let _ = run_child(disable, json, cap).await?;

    let dest = user_unit_dir()?;
    for unit in BROWSER_SIDECAR_UNITS {
        let path = dest.join(unit);
        if path.exists() {
            if let Err(e) = std::fs::remove_file(&path) {
                if json {
                    cap.stderr
                        .push_str(&format!("failed to remove {}: {e}\n", path.display()));
                } else {
                    eprintln!(
                        "[uninstall browser-sidecar] failed to remove {}: {e}",
                        path.display()
                    );
                }
            } else if !json {
                eprintln!("[uninstall browser-sidecar] removed {}", path.display());
            } else {
                cap.stdout
                    .push_str(&format!("removed {}\n", path.display()));
            }
        }
    }
    let mut reload = Command::new("systemctl");
    reload.arg("--user").arg("daemon-reload");
    run_child(reload, json, cap).await
}

/// Public entry point — `augmentagent install <component> [--rebuild] [--json]`.
pub async fn run_install(component: InstallComponent) -> Result<()> {
    let label = component.label();
    let flags = component.flags().clone();
    let mut cap = Captured::default();
    if flags.rebuild {
        if let Err(e) = rebuild(flags.json, &mut cap).await {
            if flags.json {
                emit_summary(&label, "install", false, &cap);
            }
            return Err(e);
        }
    }
    let ok = match &component {
        InstallComponent::Autostart { .. } => {
            run_script("install-autostart.sh", &[], flags.json, &mut cap).await?
        }
        InstallComponent::Autoupdate { .. } => {
            run_script("install-autoupdate.sh", &[], flags.json, &mut cap).await?
        }
        InstallComponent::Dashboard { .. } => {
            let script_ok =
                run_script("install-dashboard.sh", &[], flags.json, &mut cap).await?;
            // #33 — idempotently initialise the sqlite db so the very next
            // `augmentagent status --json` doesn't fail on a fresh box. Opening
            // the store creates the file (if missing) and runs migrations; on
            // a re-run it's a near no-op. Failure here MUST NOT fail the
            // install — the dashboard itself opens the db on first start, so
            // we log + continue.
            //
            // #45: Rust now owns the base schema (no longer waits for Node to
            // CREATE the tables Rust ALTERs), so the "no such table" race PR
            // #39 worked around is gone. The guard is retained because other
            // errors are still possible (disk full, permission denied, lock
            // contention).
            let db_path = std::env::var("AUGMENTAGENT_DB")
                .unwrap_or_else(|_| "./data.db".to_string());
            match augmentagent_store::Store::open(&db_path) {
                Ok(_) => {
                    tracing::info!(target: "augmentagent_cli::installers", "sqlite db ready at {db_path}");
                    if flags.json {
                        cap.stdout
                            .push_str(&format!("sqlite db ready at {db_path}\n"));
                    }
                }
                Err(e) => {
                    tracing::warn!(
                        target: "augmentagent_cli::installers",
                        "could not init sqlite db at {db_path}: {e}. Dashboard will init on first run."
                    );
                    if flags.json {
                        cap.stderr.push_str(&format!(
                            "could not init sqlite db at {db_path}: {e}. Dashboard will init on first run.\n"
                        ));
                    }
                }
            }
            script_ok
        }
        InstallComponent::Digest { .. } => {
            run_script("install-digest.sh", &[], flags.json, &mut cap).await?
        }
        InstallComponent::Calendar { .. } => {
            run_script("install-calendar.sh", &[], flags.json, &mut cap).await?
        }
        InstallComponent::Tenant { name, .. } => {
            if crate::platform::ServiceManager::detect().is_launchd() {
                install_macos_tenant(name, flags.json, &mut cap).await?
            } else {
                run_script("install-tenant.sh", &[name.as_str()], flags.json, &mut cap).await?
            }
        }
        InstallComponent::BrowserSidecar { .. } => {
            install_browser_sidecar(flags.json, &mut cap).await?
        }
    };
    if flags.json {
        emit_summary(&label, "install", ok, &cap);
        if !ok {
            anyhow::bail!("install {label} failed (see stderr_tail in JSON summary)");
        }
        Ok(())
    } else if ok {
        Ok(())
    } else {
        anyhow::bail!("install {label} exited non-zero");
    }
}

/// Public entry point — `augmentagent uninstall <component> [--json]`.
pub async fn run_uninstall(component: UninstallComponent) -> Result<()> {
    let label = component.label();
    let json = component.flags().json;
    let mut cap = Captured::default();
    let ok = match &component {
        UninstallComponent::Autostart { .. } => {
            run_script("uninstall-autostart.sh", &[], json, &mut cap).await?
        }
        UninstallComponent::Autoupdate { .. } => {
            run_script("uninstall-autoupdate.sh", &[], json, &mut cap).await?
        }
        UninstallComponent::Dashboard { .. } => {
            // No uninstall-dashboard.sh exists upstream. Surface the gap
            // explicitly rather than silently no-op or scope-creep a new
            // script in this change.
            let msg = if crate::platform::ServiceManager::detect().is_launchd() {
                "no `scripts/uninstall-dashboard.sh` exists — \
                 remove the dashboard agent manually \
                 (`launchctl bootout gui/$(id -u)/com.nolanmak.augmentagent-dashboard && \
                 rm ~/Library/LaunchAgents/com.nolanmak.augmentagent-dashboard.plist`)"
            } else {
                "no `scripts/uninstall-dashboard.sh` exists — \
                 remove the dashboard unit manually \
                 (`systemctl --user disable --now augmentagent-dashboard.service && \
                 rm ~/.config/systemd/user/augmentagent-dashboard.service && \
                 systemctl --user daemon-reload`)"
            };
            if json {
                cap.stderr.push_str(msg);
                emit_summary(&label, "uninstall", false, &cap);
            }
            anyhow::bail!(msg);
        }
        UninstallComponent::Digest { .. } => {
            run_script("uninstall-digest.sh", &[], json, &mut cap).await?
        }
        UninstallComponent::Calendar { .. } => {
            run_script("uninstall-calendar.sh", &[], json, &mut cap).await?
        }
        UninstallComponent::Tenant { name, .. } => {
            if crate::platform::ServiceManager::detect().is_launchd() {
                uninstall_macos_tenant(name, json, &mut cap).await?
            } else {
                run_script("uninstall-tenant.sh", &[name.as_str()], json, &mut cap).await?
            }
        }
        UninstallComponent::BrowserSidecar { .. } => {
            uninstall_browser_sidecar(json, &mut cap).await?
        }
    };
    if json {
        emit_summary(&label, "uninstall", ok, &cap);
        if !ok {
            anyhow::bail!("uninstall {label} failed (see stderr_tail in JSON summary)");
        }
        Ok(())
    } else if ok {
        Ok(())
    } else {
        anyhow::bail!("uninstall {label} exited non-zero");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[test]
    fn tenant_name_parser_rejects_traversal_and_bad_slugs() {
        for name in ["acme", "code-coffee"] {
            assert!(
                crate::Cli::try_parse_from(["augmentagent", "install", "tenant", "--name", name])
                    .is_ok()
            );
            assert!(
                crate::Cli::try_parse_from(["augmentagent", "uninstall", "tenant", "--name", name])
                    .is_ok()
            );
        }

        let too_long = "a".repeat(64);
        for name in ["..", "../x", "a/b", "-x", "x-", "Acme", "a b", "", too_long.as_str()] {
            assert!(
                crate::Cli::try_parse_from(["augmentagent", "install", "tenant", "--name", name])
                    .is_err()
            );
            assert!(
                crate::Cli::try_parse_from(["augmentagent", "uninstall", "tenant", "--name", name])
                    .is_err()
            );
        }
    }

    #[test]
    fn macos_tenant_plan_keeps_existing_env_and_never_removes_data() {
        let home = PathBuf::from("/Users/tenant-owner");
        let plan = macos_tenant::plan(&home, "alpha", true);
        let uninstall = macos_tenant::uninstall_plan(&home, "alpha");

        assert!(!plan.writes.contains(&plan.env_file));
        assert!(plan.plist_body.contains("com.nolanmak.augmentagent.tenant-alpha"));
        assert!(plan.plist_body.contains("<key>WorkingDirectory</key>"));
        assert!(plan.plist_body.contains("augmentagent-tenant-alpha/data.db"));
        assert!(plan.plist_body.contains("<key>RunAtLoad</key>\n    <true/>"));
        assert_eq!(uninstall.removes, vec![plan.plist.clone()]);
        assert!(!uninstall.removes.contains(&plan.data_dir));
        assert!(!uninstall.removes.contains(&plan.wiki_dir));
        assert!(!uninstall.removes.contains(&plan.log_dir));
    }

    #[test]
    fn macos_tenant_plist_bounds_processes_and_open_files() {
        let home = PathBuf::from("/Users/tenant-owner");
        let limits = |body: &str, processes: u32, files: u32| {
            for key in ["SoftResourceLimits", "HardResourceLimits"] {
                let dict = format!(
                    "<key>{key}</key>\n    <dict>\n        <key>NumberOfProcesses</key>\n        <integer>{processes}</integer>\n        <key>NumberOfFiles</key>\n        <integer>{files}</integer>\n    </dict>"
                );
                assert!(body.contains(&dict), "{key} missing or wrong:\n{body}");
            }
        };
        // The Linux unit's defaults (scripts/install-autostart.sh).
        limits(&macos_tenant::plan(&home, "alpha", true).plist_body, 2048, 4096);
        let custom = crate::platform::ResourceLimits { processes: 24, open_files: 48 };
        limits(&macos_tenant::plan_with_limits(&home, "alpha", false, custom).plist_body, 24, 48);
    }

    #[test]
    fn macos_tenant_resource_limit_overrides_must_be_positive_integers() {
        assert_eq!(macos_tenant::parse_resource_limit("TEST_LIMIT", None, 12).unwrap(), 12);
        assert_eq!(macos_tenant::parse_resource_limit("TEST_LIMIT", Some("24"), 12).unwrap(), 24);
        for value in ["", "zero", "0", "-1"] {
            assert!(macos_tenant::parse_resource_limit("TEST_LIMIT", Some(value), 12).is_err(), "{value:?}");
        }
    }

    #[test]
    fn macos_tenant_skeleton_plan_does_not_run_at_load() {
        let plan = macos_tenant::plan(
            std::path::Path::new("/Users/tenant-owner"),
            "alpha",
            false,
        );

        assert!(plan.writes.contains(&plan.env_file));
        assert!(plan
            .env_body
            .as_deref()
            .is_some_and(|body| body.contains("AUGMENTAGENT_DB=/Users/tenant-owner/.local/share/augmentagent-tenant-alpha/data.db")));
        assert!(plan.plist_body.contains("<key>RunAtLoad</key>\n    <false/>"));
        assert!(plan.plist_body.contains("<key>KeepAlive</key>\n    <false/>"));
    }

    #[test]
    fn macos_tenant_plans_for_two_tenants_touch_disjoint_paths() {
        let home = PathBuf::from("/Users/tenant-owner");
        let alpha = macos_tenant::plan(&home, "alpha", false);
        let beta = macos_tenant::plan(&home, "beta", false);
        let alpha_paths: std::collections::HashSet<_> = alpha
            .creates
            .iter()
            .chain(&alpha.writes)
            .chain(&alpha.removes)
            .collect();
        let beta_paths: std::collections::HashSet<_> = beta
            .creates
            .iter()
            .chain(&beta.writes)
            .chain(&beta.removes)
            .collect();

        assert!(alpha_paths.is_disjoint(&beta_paths));
        for path in alpha_paths.iter().chain(beta_paths.iter()) {
            assert_ne!(**path, home.join("Library/LaunchAgents/com.nolanmak.augmentagent.plist"));
            assert_ne!(**path, home.join(".local/share/augmentagent"));
        }
    }

    #[test]
    fn tail_keeps_short_strings_intact() {
        assert_eq!(tail("hello", 10), "hello");
        assert_eq!(tail("", 10), "");
    }

    #[test]
    fn tail_truncates_long_strings_with_marker() {
        let s = "a".repeat(100);
        let t = tail(&s, 10);
        assert!(t.starts_with('…'));
        assert_eq!(t.chars().filter(|&c| c == 'a').count(), 10);
    }

    #[test]
    fn install_labels_round_trip() {
        let f = InstallFlags::default();
        assert_eq!(
            InstallComponent::Autostart { flags: f.clone() }.label(),
            "autostart"
        );
        assert_eq!(
            InstallComponent::Dashboard { flags: f.clone() }.label(),
            "dashboard"
        );
        assert_eq!(
            InstallComponent::BrowserSidecar { flags: f.clone() }.label(),
            "browser-sidecar"
        );
        assert_eq!(
            InstallComponent::Tenant {
                name: "code-coffee".into(),
                flags: f,
            }
            .label(),
            "tenant:code-coffee"
        );
    }

    /// #33 + #45 — the dashboard branch of `run_install` opens the store
    /// after the shell script returns to guarantee `$AUGMENTAGENT_DB` exists
    /// + migrated before the very next `augmentagent status --json`. Locks
    /// in three behaviours the dashboard branch relies on:
    ///
    /// 1. On a truly empty file, `Store::open` now SUCCEEDS — as of #45 the
    ///    Rust crate owns the schema and creates the 9 base tables itself
    ///    before ALTERing them, so it no longer needs the Node dashboard to
    ///    have run first. The install branch's warn-on-error guard still
    ///    wraps the call (other errors are still possible — disk full,
    ///    permission denied, etc.) but the "no such table" race window from
    ///    PR #39 is gone.
    /// 2. On a pre-seeded (legacy / Node-bootstrapped) db, `Store::open`
    ///    succeeds (its CREATE TABLE IF NOT EXISTS statements are no-ops
    ///    against the existing tables).
    /// 3. Re-opens of a migrated db remain safe (steady-state autostart).
    #[test]
    fn store_open_dashboard_bootstrap_is_safe_to_retry() {
        let tmp = std::env::temp_dir().join(format!(
            "augmentagent-issue-33-{}.db",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&tmp);

        // (1) Empty file: must now succeed (Rust owns the schema as of #45).
        augmentagent_store::Store::open(&tmp)
            .expect("Store::open on an empty db should succeed after #45");

        // (2) Pre-seed a Node-style bootstrap (actions with the real columns
        // Node creates, including `messageId` so the matching index can be
        // built), then call Store::open. Mirrors the concurrent-startup
        // scenario where the dashboard initialised the DB before the Rust
        // daemon did.
        let _ = std::fs::remove_file(&tmp);
        {
            let c = rusqlite::Connection::open(&tmp).expect("open seed conn");
            c.execute_batch(
                "CREATE TABLE IF NOT EXISTS actions (\
                     id TEXT PRIMARY KEY,\
                     messageId TEXT NOT NULL,\
                     threadId TEXT,\
                     fromEmail TEXT NOT NULL,\
                     subject TEXT NOT NULL,\
                     originalBody TEXT,\
                     draftBody TEXT,\
                     status TEXT NOT NULL DEFAULT 'pending',\
                     errorMessage TEXT,\
                     createdAt INTEGER NOT NULL,\
                     updatedAt INTEGER NOT NULL\
                 ); \
                 CREATE TABLE IF NOT EXISTS emails (\
                     messageId TEXT PRIMARY KEY,\
                     accountEntityId TEXT,\
                     firstSeenAt INTEGER NOT NULL DEFAULT 0,\
                     triageResult TEXT,\
                     platform TEXT NOT NULL DEFAULT 'gmail'\
                 ); \
                 CREATE TABLE IF NOT EXISTS gmail_accounts (\
                     id TEXT PRIMARY KEY,\
                     active INTEGER DEFAULT 1\
                 );",
            )
            .expect("seed legacy schema");
        }
        augmentagent_store::Store::open(&tmp)
            .expect("first open on seeded db should succeed");
        // (3) Re-open must remain safe.
        augmentagent_store::Store::open(&tmp)
            .expect("re-open on migrated db should be a no-op");

        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    fn uninstall_labels_round_trip() {
        let f = UninstallFlags::default();
        assert_eq!(
            UninstallComponent::Digest { flags: f.clone() }.label(),
            "digest"
        );
        assert_eq!(
            UninstallComponent::Tenant {
                name: "alpha".into(),
                flags: f,
            }
            .label(),
            "tenant:alpha"
        );
    }
}
