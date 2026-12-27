//! Narrow NewsletterBuddy API bridge for the Discord query agent.
//! Credentials stay in a private host file or OS keyring; the reasoner receives only a
//! request ID and an allowlisted command shape.

use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use chrono_tz::Tz;
use clap::Subcommand;
use reqwest::{Client, Method, Url};
use serde::Serialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

const PLATFORM: &str = "newsletterbuddy";
const ACCOUNT: &str = augmentagent_auth::DEFAULT_ACCOUNT;
/// The audience-approval / release / delivery-status endpoints require a
/// distinct editorial credential; the research token cannot reach them.
const EDITORIAL_ACCOUNT: &str = "editorial";
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const TOTAL_TIMEOUT: Duration = Duration::from_secs(75);

#[derive(Debug)]
pub(crate) struct NewsletterError {
    pub(crate) code: &'static str,
    pub(crate) http_status: Option<u16>,
}

impl std::fmt::Display for NewsletterError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "NewsletterBuddy {} error", self.code)
    }
}

impl std::error::Error for NewsletterError {}

#[derive(Subcommand)]
pub enum Command {
    /// Store an API token from stdin in the OS credential store (manual setup only).
    Configure,
    /// Store the newsletter selection for the trusted owner context.
    ContextSet {
        #[arg(long)]
        newsletter_id: String,
        #[arg(long)]
        brief_revision: u32,
    },
    /// Read the newsletter selection for the trusted owner context.
    ContextGet,
    /// Create a newsletter desk.
    Create {
        #[arg(long)]
        name: String,
    },
    /// Save a versioned research brief.
    Brief {
        #[arg(long)]
        newsletter_id: String,
        #[arg(long)]
        prompt: String,
        #[arg(long)]
        topic: String,
        /// Public RSS/Atom feed URL; repeat to monitor multiple feeds.
        #[arg(long = "feed-url")]
        feed_urls: Vec<String>,
        /// Public Bluesky handle to monitor; repeat for multiple profiles.
        #[arg(long = "bluesky-profile")]
        bluesky_profiles: Vec<String>,
        /// Public HTTPS page to capture with a remote browser on every run; repeat up to ten times.
        #[arg(long = "browser-url")]
        browser_urls: Vec<String>,
        /// Queue a bounded browser capture when an HTTP result is script-only.
        #[arg(long)]
        browser_fallback: bool,
        /// Maximum age in days for dated research items (1–365).
        #[arg(long, value_parser = clap::value_parser!(u16).range(1..=365))]
        freshness_days: Option<u16>,
        /// Whether to include source items without a publication date.
        #[arg(long, value_parser = ["include", "exclude"])]
        undated_policy: Option<String>,
    },
    /// Start an idempotent research run for a brief revision.
    Research {
        #[arg(long)]
        newsletter_id: String,
        #[arg(long)]
        brief_revision: u32,
    },
    /// Read research-run status.
    Run {
        #[arg(long)]
        newsletter_id: String,
        #[arg(long)]
        run_id: String,
    },
    /// Cancel a research run.
    Cancel {
        #[arg(long)]
        newsletter_id: String,
        #[arg(long)]
        run_id: String,
    },
    /// Queue an observe-only browser capture (optionally scrolling a feed) for a research run.
    BrowserTask {
        #[arg(long)]
        newsletter_id: String,
        #[arg(long)]
        run_id: String,
        #[arg(long)]
        url: String,
        /// Scroll down this many screens (0–15), keeping every post seen, e.g. for feeds and search results.
        #[arg(long, default_value_t = 0)]
        scroll: u8,
        /// Require a worker using Google Chrome rather than bundled Chromium.
        #[arg(long)]
        require_chrome: bool,
        /// Require the selected browser's existing signed-in session.
        #[arg(long)]
        existing_session: bool,
    },
    /// List task IDs and statuses for one research run, including automatic fallbacks.
    BrowserTasks {
        #[arg(long)]
        newsletter_id: String,
        #[arg(long)]
        run_id: String,
    },
    /// Read a browser capture status and its normalized result.
    BrowserTaskGet {
        #[arg(long)]
        newsletter_id: String,
        #[arg(long)]
        task_id: String,
    },
    /// Cancel a queued or active browser capture.
    BrowserTaskCancel {
        #[arg(long)]
        newsletter_id: String,
        #[arg(long)]
        task_id: String,
    },
    /// List citable evidence for a newsletter.
    Evidence {
        #[arg(long)]
        newsletter_id: String,
    },
    /// Record editorial feedback on a research candidate.
    Feedback {
        #[arg(long)]
        newsletter_id: String,
        #[arg(long)]
        candidate_id: String,
        #[arg(long, value_parser = ["useful", "not_useful"])]
        label: String,
        #[arg(long, value_parser = ["valuable", "off_topic", "stale", "duplicate", "low_quality", "sponsored", "other"])]
        reason: String,
        #[arg(long)]
        note: Option<String>,
        #[arg(long)]
        supersedes_event_id: Option<String>,
    },
    /// List effective editorial feedback.
    FeedbackList {
        #[arg(long)]
        newsletter_id: String,
    },
    /// Read the active inspectable ranking version.
    Rank {
        #[arg(long)]
        newsletter_id: String,
    },
    /// Reset learned source preferences while retaining feedback history.
    RankReset {
        #[arg(long)]
        newsletter_id: String,
    },
    /// Create a Jarvis-owned daily research or draft schedule.
    ScheduleCreate {
        #[arg(long)]
        newsletter_id: String,
        #[arg(long)]
        brief_revision: u32,
        #[arg(long, value_parser = ["research", "draft"])]
        kind: String,
        #[arg(long)]
        local_time: String,
        #[arg(long)]
        timezone: String,
    },
    /// List active and paused schedules.
    ScheduleList {
        #[arg(long)]
        newsletter_id: String,
    },
    /// Read a schedule including its current version.
    ScheduleGet {
        #[arg(long)]
        newsletter_id: String,
        #[arg(long)]
        schedule_id: String,
    },
    /// Edit, pause, resume or soft-delete a schedule with optimistic locking.
    ScheduleEdit {
        #[arg(long)]
        newsletter_id: String,
        #[arg(long)]
        schedule_id: String,
        #[arg(long)]
        expected_version: u32,
        #[arg(long)]
        local_time: String,
        #[arg(long)]
        timezone: String,
        #[arg(long, value_parser = ["active", "paused", "deleted"])]
        status: String,
    },
    /// Fire the latest due occurrence from a trusted Discord or loop event.
    ScheduleRun {
        #[arg(long)]
        newsletter_id: String,
        #[arg(long)]
        schedule_id: String,
    },
    /// Generate a cited draft from stored evidence.
    Generate {
        #[arg(long)]
        newsletter_id: String,
        #[arg(long)]
        brief_revision: u32,
        /// Research run that supplied the draft evidence.
        #[arg(long)]
        run_id: String,
        /// Generate with failed or cancelled browser research disclosed in the draft.
        #[arg(long)]
        allow_partial: bool,
    },
    /// Save a cited proposal written by the current Jarvis reasoner.
    DraftSubmit {
        #[arg(long)]
        newsletter_id: String,
        #[arg(long)]
        brief_revision: u32,
        /// Research run that supplied the draft evidence.
        #[arg(long)]
        run_id: String,
        /// Save with failed or cancelled browser research disclosed in the draft.
        #[arg(long)]
        allow_partial: bool,
        #[arg(long)]
        proposal_json: String,
    },
    /// Read an immutable draft revision.
    Draft {
        #[arg(long)]
        newsletter_id: String,
        #[arg(long)]
        revision: u32,
    },
    /// Approve a draft revision for a channel, binding the audience snapshot and
    /// creating held (unsent) delivery rows. Owner-operated; editorial credential.
    Approve {
        #[arg(long)]
        newsletter_id: String,
        #[arg(long)]
        draft_revision: u32,
        #[arg(long, value_parser = ["email", "sms"])]
        channel: String,
    },
    /// Release an approval: move its held rows to the queue so the delivery
    /// worker sends them for real. Owner-operated; editorial credential.
    Release {
        #[arg(long)]
        newsletter_id: String,
        #[arg(long)]
        approval_id: String,
    },
    /// Read redacted per-recipient delivery statuses for an approval.
    Deliveries {
        #[arg(long)]
        newsletter_id: String,
        #[arg(long)]
        approval_id: String,
    },
}

fn request_key(event_id: &str, operation: &str) -> String {
    format!("newsletterbuddy:v1:{event_id}:{operation}")
}

fn schedule_create_operation(newsletter_id: &str, brief_revision: u32, kind: &str) -> String {
    format!("schedule-create:{newsletter_id}:{brief_revision}:{kind}")
}

fn browser_task_operation(
    newsletter_id: &str,
    run_id: &str,
    url: &str,
    scroll: u8,
    require_chrome: bool,
    existing_session: bool,
) -> String {
    let digest = Sha256::digest(
        format!("{newsletter_id}:{run_id}:{url}:{scroll}:{require_chrome}:{existing_session}").as_bytes(),
    );
    format!("browser-task:{digest:x}")
}

fn generate_operation(newsletter_id: &str, brief_revision: u32, run_id: &str) -> String {
    format!("draft:{newsletter_id}:{brief_revision}:{run_id}")
}

#[derive(Debug, PartialEq, Eq)]
enum ResearchReadiness {
    Ready,
    Pending(usize),
    Partial { failed: Vec<String>, cancelled: Vec<String> },
}

fn worker_task_readiness(response: &Value) -> Result<ResearchReadiness> {
    if let Some(status) = response.get("status").and_then(Value::as_str) {
        match status {
            "ready" => return Ok(ResearchReadiness::Ready),
            "pending" => {
                let pending = response.get("pending").and_then(Value::as_u64)
                    .context("research readiness response is missing pending task count")?;
                return Ok(ResearchReadiness::Pending(usize::try_from(pending)
                    .context("research readiness pending task count is too large")?));
            }
            "partial" => {
                let ids = |name: &str| -> Result<Vec<String>> {
                    response.get(name).and_then(Value::as_array)
                        .context("research readiness response is missing task IDs")?
                        .iter().map(|id| id.as_str().map(str::to_owned)
                            .context("research readiness response has an invalid task ID"))
                        .collect()
                };
                return Ok(ResearchReadiness::Partial { failed: ids("failed")?, cancelled: ids("cancelled")? });
            }
            _ => bail!("research readiness response has an invalid status"),
        }
    }

    let tasks = response.as_array().or_else(|| response.get("tasks").and_then(Value::as_array))
        .or_else(|| response.get("workerTasks").and_then(Value::as_array))
        .context("research readiness response is missing browser tasks")?;
    let mut pending = 0;
    let mut failed = Vec::new();
    let mut cancelled = Vec::new();
    for task in tasks {
        let id = task.get("id").and_then(Value::as_str)
            .context("research readiness response has an invalid task ID")?;
        match task.get("status").and_then(Value::as_str)
            .context("research readiness response has an invalid task status")? {
            "completed" | "succeeded" | "success" => {}
            "failed" => failed.push(id.to_owned()),
            "cancelled" => cancelled.push(id.to_owned()),
            "queued" | "running" | "pending" => pending += 1,
            _ => bail!("research readiness response has an invalid task status"),
        }
    }
    if pending > 0 { Ok(ResearchReadiness::Pending(pending)) }
    else if failed.is_empty() && cancelled.is_empty() { Ok(ResearchReadiness::Ready) }
    else { Ok(ResearchReadiness::Partial { failed, cancelled }) }
}

#[cfg(test)]
fn draft_body(
    brief_revision: u32,
    proposal: Option<Value>,
    run_id: &str,
    allow_partial: bool,
    readiness: &ResearchReadiness,
) -> Result<Value> {
    check_readiness(unchecked_draft_body(brief_revision, proposal), run_id, allow_partial, readiness)
}

fn unchecked_draft_body(brief_revision: u32, proposal: Option<Value>) -> Value {
    let mut body = json!({"briefRevision": brief_revision});
    if let Some(proposal) = proposal { body["proposal"] = proposal; }
    body
}

/// Refuse a draft over unfinished research, and disclose accepted gaps in `body`.
fn check_readiness(
    mut body: Value,
    run_id: &str,
    allow_partial: bool,
    readiness: &ResearchReadiness,
) -> Result<Value> {
    match readiness {
        ResearchReadiness::Ready => {}
        ResearchReadiness::Pending(pending) => bail!(
            "research run {run_id} is not ready: {pending} browser task(s) still pending"
        ),
        ResearchReadiness::Partial { failed, cancelled } if !allow_partial => bail!(
            "research run {run_id} has partial results: failed browser tasks: {}; cancelled browser tasks: {}",
            failed.join(", "), cancelled.join(", ")
        ),
        ResearchReadiness::Partial { failed, cancelled } => {
            body["partialResearch"] = json!({"failed": failed, "cancelled": cancelled});
        }
    }
    Ok(body)
}

async fn draft_research_readiness(api: &Api, newsletter_id: &str, run_id: &str) -> Result<ResearchReadiness> {
    let response = api.call(
        Method::GET,
        &format!("v1/newsletters/{newsletter_id}/research-runs/{run_id}/worker-tasks"),
        None,
        None,
    ).await?;
    worker_task_readiness(&response)
}

/// Subcommands the reasoner may run. `approve` and `release` are owner-only.
pub const AGENT_COMMANDS: &[&str] = &[
    "create", "brief", "research", "run", "cancel", "browser-task", "browser-tasks",
    "browser-task-get", "browser-task-cancel", "evidence", "feedback", "feedback-list",
    "rank", "rank-reset", "schedule-create", "schedule-list", "schedule-get", "schedule-edit",
    "schedule-run", "generate", "draft-submit", "draft", "deliveries",
];

/// Approval, release and delivery status need the editorial credential; the
/// research token cannot reach those endpoints.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Credential {
    Research,
    Editorial,
}

/// The primary service request of one command.
#[derive(Debug)]
pub struct ApiRequest {
    pub method: Method,
    pub path: String,
    pub body: Option<Value>,
    pub idempotency_key: Option<String>,
    pub credential: Credential,
}

fn read(method: Method, path: String) -> ApiRequest {
    ApiRequest { method, path, body: None, idempotency_key: None, credential: Credential::Research }
}

/// A change needs a trusted event ID; the same event and `operation` always
/// give the same key, so a repeated command cannot act twice.
fn write(
    method: Method,
    path: String,
    body: Value,
    event_id: Option<&str>,
    operation: &str,
) -> Result<ApiRequest> {
    let event_id = event_id.context("NewsletterBuddy requires a trusted Discord request ID")?;
    if !trusted_request_id(event_id) {
        bail!("NewsletterBuddy request ID is invalid");
    }
    Ok(ApiRequest {
        method,
        path,
        body: Some(body),
        idempotency_key: Some(request_key(event_id, operation)),
        credential: Credential::Research,
    })
}

/// The request `command` makes, without making it. Pure, so the checked-in
/// contract (`tests/fixtures/newsletter_contract_v1.json`) can be tested.
pub fn request_for(command: &Command, event_id: Option<&str>) -> Result<ApiRequest> {
    let desk = |id: &str| -> Result<String> { Ok(format!("v1/newsletters/{}", uuid(id)?)) };
    let mut request = match command {
        Command::Configure | Command::ContextSet { .. } | Command::ContextGet => {
            bail!("this command makes no NewsletterBuddy request")
        }
        Command::Create { name } => {
            write(Method::POST, "v1/newsletters".into(), json!({"name": name}), event_id, "create")?
        }
        Command::Brief {
            newsletter_id, prompt, topic, feed_urls, bluesky_profiles, browser_urls,
            browser_fallback, freshness_days, undated_policy,
        } => write(
            Method::POST,
            format!("{}/briefs", desk(newsletter_id)?),
            brief_body(
                prompt, topic, feed_urls, bluesky_profiles, browser_urls,
                *browser_fallback, *freshness_days, undated_policy.as_deref(),
            ),
            event_id,
            &format!("brief:{newsletter_id}"),
        )?,
        Command::Research { newsletter_id, brief_revision } => write(
            Method::POST,
            format!("{}/research-runs", desk(newsletter_id)?),
            json!({"briefRevision": brief_revision}),
            event_id,
            &format!("research:{newsletter_id}:{brief_revision}"),
        )?,
        Command::Run { newsletter_id, run_id } => {
            read(Method::GET, format!("{}/research-runs/{}", desk(newsletter_id)?, uuid(run_id)?))
        }
        Command::Cancel { newsletter_id, run_id } => {
            read(Method::DELETE, format!("{}/research-runs/{}", desk(newsletter_id)?, uuid(run_id)?))
        }
        Command::BrowserTask { newsletter_id, run_id, url, scroll, require_chrome, existing_session } => {
            let path = format!("{}/research-runs/{}/worker-tasks", desk(newsletter_id)?, uuid(run_id)?);
            let body = browser_task_body(url, *scroll, *require_chrome, *existing_session)?;
            // The normalized URL, so two spellings of one page share a key.
            let operation = browser_task_operation(
                newsletter_id,
                run_id,
                body["task"]["startUrl"].as_str().context("invalid browser task URL")?,
                *scroll,
                *require_chrome,
                *existing_session,
            );
            write(Method::POST, path, body, event_id, &operation)?
        }
        Command::BrowserTasks { newsletter_id, run_id } => read(
            Method::GET,
            format!("{}/research-runs/{}/worker-tasks", desk(newsletter_id)?, uuid(run_id)?),
        ),
        Command::BrowserTaskGet { newsletter_id, task_id } => {
            read(Method::GET, format!("{}/worker-tasks/{}", desk(newsletter_id)?, uuid(task_id)?))
        }
        Command::BrowserTaskCancel { newsletter_id, task_id } => {
            read(Method::DELETE, format!("{}/worker-tasks/{}", desk(newsletter_id)?, uuid(task_id)?))
        }
        Command::Evidence { newsletter_id } => {
            read(Method::GET, format!("{}/evidence", desk(newsletter_id)?))
        }
        Command::Feedback { newsletter_id, candidate_id, label, reason, note, supersedes_event_id } => {
            let candidate = uuid(candidate_id)?;
            let supersedes = supersedes_event_id.as_deref().map(uuid).transpose()?;
            write(
                Method::POST,
                format!("{}/feedback", desk(newsletter_id)?),
                feedback_body(candidate, label, reason, note.as_deref(), supersedes),
                event_id,
                &format!("feedback:{newsletter_id}:{candidate}"),
            )?
        }
        Command::FeedbackList { newsletter_id } => {
            read(Method::GET, format!("{}/feedback", desk(newsletter_id)?))
        }
        Command::Rank { newsletter_id } => {
            read(Method::GET, format!("{}/rank", desk(newsletter_id)?))
        }
        Command::RankReset { newsletter_id } => write(
            Method::POST,
            format!("{}/rank/reset", desk(newsletter_id)?),
            json!({}),
            event_id,
            &format!("rank-reset:{newsletter_id}"),
        )?,
        Command::ScheduleCreate { newsletter_id, brief_revision, kind, local_time, timezone } => {
            let (local_time, timezone) = schedule_time(local_time, timezone)?;
            write(
                Method::POST,
                format!("{}/schedules", desk(newsletter_id)?),
                json!({ "briefRevision": brief_revision, "kind": kind, "schedulerOwner": "jarvis",
                    "localTime": local_time, "timezone": timezone }),
                event_id,
                &schedule_create_operation(newsletter_id, *brief_revision, kind),
            )?
        }
        Command::ScheduleList { newsletter_id } => {
            read(Method::GET, format!("{}/schedules", desk(newsletter_id)?))
        }
        Command::ScheduleGet { newsletter_id, schedule_id } => {
            read(Method::GET, format!("{}/schedules/{}", desk(newsletter_id)?, uuid(schedule_id)?))
        }
        Command::ScheduleEdit { newsletter_id, schedule_id, expected_version, local_time, timezone, status } => {
            let (local_time, timezone) = schedule_time(local_time, timezone)?;
            write(
                Method::PUT,
                format!("{}/schedules/{}", desk(newsletter_id)?, uuid(schedule_id)?),
                json!({ "expectedVersion": expected_version, "localTime": local_time,
                    "timezone": timezone, "status": status }),
                event_id,
                &format!("schedule-edit:{schedule_id}"),
            )?
        }
        Command::ScheduleRun { newsletter_id, schedule_id } => write(
            Method::POST,
            format!("{}/schedules/{}/occurrences", desk(newsletter_id)?, uuid(schedule_id)?),
            json!({}),
            event_id,
            &format!("occurrence:{schedule_id}"),
        )?,
        // `run` checks the research behind both draft commands before sending.
        Command::Generate { newsletter_id, brief_revision, run_id, .. } => write(
            Method::POST,
            format!("{}/drafts/generate", desk(newsletter_id)?),
            unchecked_draft_body(*brief_revision, None),
            event_id,
            &generate_operation(newsletter_id, *brief_revision, uuid(run_id)?),
        )?,
        Command::DraftSubmit { newsletter_id, brief_revision, run_id, proposal_json, .. } => write(
            Method::POST,
            format!("{}/drafts", desk(newsletter_id)?),
            unchecked_draft_body(*brief_revision, Some(validated_proposal(proposal_json)?)),
            event_id,
            &format!("draft-submit:{newsletter_id}:{brief_revision}:{}", uuid(run_id)?),
        )?,
        Command::Draft { newsletter_id, revision } => {
            read(Method::GET, format!("{}/drafts/{revision}", desk(newsletter_id)?))
        }
        Command::Approve { newsletter_id, draft_revision, channel } => write(
            Method::POST,
            format!("{}/approvals", desk(newsletter_id)?),
            json!({"draftRevision": draft_revision, "channel": channel}),
            event_id,
            &format!("approve:{newsletter_id}:{draft_revision}:{channel}"),
        )?,
        Command::Release { newsletter_id, approval_id } => write(
            Method::POST,
            format!("{}/approvals/{}/release", desk(newsletter_id)?, uuid(approval_id)?),
            json!({}),
            event_id,
            &format!("release:{newsletter_id}:{approval_id}"),
        )?,
        Command::Deliveries { newsletter_id, approval_id } => read(
            Method::GET,
            format!("{}/approvals/{}/deliveries", desk(newsletter_id)?, uuid(approval_id)?),
        ),
    };
    if matches!(
        command,
        Command::Approve { .. } | Command::Release { .. } | Command::Deliveries { .. }
    ) {
        request.credential = Credential::Editorial;
    }
    Ok(request)
}

pub fn trusted_request_id(value: &str) -> bool {
    if value.is_empty() || value.len() > 100 {
        return false;
    }
    if let Some((channel, message)) = value.split_once(':') {
        if !channel.is_empty()
            && channel.chars().all(|c| c.is_ascii_digit())
            && !message.is_empty()
            && message.chars().all(|c| c.is_ascii_digit())
        {
            return true;
        }
    }
    // #2777 — a Jarvis Dashboard turn: `web:<thread_id>:<turn_id>`.
    if let Some(rest) = value.strip_prefix("web:") {
        let mut parts = rest.split(':');
        let valid = |part: Option<&str>| {
            part.is_some_and(|p| {
                !p.is_empty() && p.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
            })
        };
        return valid(parts.next()) && valid(parts.next()) && parts.next().is_none();
    }
    // #1288 — a Slack owner turn: `slack:<team>:<channel>:<ts>` (Slack IDs
    // are alphanumeric, a ts is digits and one dot).
    if let Some(rest) = value.strip_prefix("slack:") {
        return !rest.is_empty()
            && !rest.contains("..")
            && rest
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, ':' | '.' | '-' | '_'));
    }
    value.starts_with("loop:")
        && value.len() > 5
        && value[5..]
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == ':' || c == '-')
}

pub fn context_key(request_id: &str) -> Option<String> {
    if !trusted_request_id(request_id) {
        return None;
    }
    if let Some((channel, _)) = request_id.split_once(':') {
        if channel.chars().all(|c| c.is_ascii_digit()) {
            return Some(format!("discord:{channel}"));
        }
    }
    if let Some(rest) = request_id.strip_prefix("slack:") {
        let mut parts = rest.split(':');
        let (Some(team), Some(channel), Some(_timestamp)) =
            (parts.next(), parts.next(), parts.next())
        else {
            return None;
        };
        if parts.next().is_none() && !team.is_empty() && !channel.is_empty() {
            return Some(format!("slack:{team}:{channel}"));
        }
    }
    if let Some(rest) = request_id.strip_prefix("loop:") {
        let mut parts = rest.split(':');
        let id = parts.next()?;
        if !id.is_empty() && parts.next().is_some_and(|part| !part.is_empty()) {
            return Some(format!("loop:{id}"));
        }
    }
    None
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct ContextSelection {
    #[serde(rename = "newsletterId")]
    newsletter_id: String,
    #[serde(rename = "briefRevision")]
    brief_revision: u32,
    #[serde(rename = "updatedAtMs")]
    updated_at_ms: u128,
}

fn context_state_path() -> Result<PathBuf> {
    let base = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/state")))
        .context("NewsletterBuddy context state directory is unavailable")?;
    Ok(base.join("augmentagent/newsletter-context.json"))
}

fn load_contexts(path: &Path) -> Result<BTreeMap<String, ContextSelection>> {
    if !path.exists() {
        return Ok(BTreeMap::new());
    }
    let contents = std::fs::read(path).context("read NewsletterBuddy context state")?;
    serde_json::from_slice(&contents).context("parse NewsletterBuddy context state")
}

fn load_selection(path: &Path, key: &str) -> Result<Option<ContextSelection>> {
    Ok(load_contexts(path)?.remove(key))
}

fn save_selection(path: &Path, key: &str, selection: &ContextSelection) -> Result<()> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

    let mut contexts = load_contexts(path)?;
    contexts.insert(key.to_owned(), selection.clone());
    let parent = path.parent().context("NewsletterBuddy context state path has no parent")?;
    std::fs::create_dir_all(parent).context("create NewsletterBuddy context state directory")?;
    std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))
        .context("secure NewsletterBuddy context state directory")?;
    let nonce = SystemTime::now().duration_since(UNIX_EPOCH)
        .context("read system time")?.as_nanos();
    let temporary = parent.join(format!(".newsletter-context-{}-{nonce}.tmp", std::process::id()));
    let mut file = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600)
        .open(&temporary).context("create NewsletterBuddy context state")?;
    serde_json::to_writer(&mut file, &contexts).context("write NewsletterBuddy context state")?;
    file.flush().context("flush NewsletterBuddy context state")?;
    file.sync_all().context("sync NewsletterBuddy context state")?;
    std::fs::rename(&temporary, path).context("replace NewsletterBuddy context state")?;
    Ok(())
}

fn current_context_key() -> Result<String> {
    let request_id = std::env::var("NEWSLETTERBUDDY_REQUEST_ID")
        .context("NewsletterBuddy requires a trusted request ID")?;
    context_key(&request_id).context("NewsletterBuddy request ID is invalid or unsupported")
}

fn validated_url(raw: &str) -> Result<Url> {
    let mut url = Url::parse(raw).context("invalid NEWSLETTERBUDDY_URL")?;
    let loopback = matches!(
        url.host_str(),
        Some("localhost" | "127.0.0.1" | "[::1]" | "::1")
    );
    if url.scheme() != "https" && !(url.scheme() == "http" && loopback) {
        bail!("NEWSLETTERBUDDY_URL must be HTTPS or loopback HTTP");
    }
    if !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        bail!("NEWSLETTERBUDDY_URL cannot contain credentials, query, or fragment");
    }
    url.set_path("/");
    Ok(url)
}

pub fn validated_url_for_agent(raw: &str) -> Result<()> {
    validated_url(raw).map(|_| ())
}

fn uuid(raw: &str) -> Result<&str> {
    uuid::Uuid::parse_str(raw).context("expected UUID")?;
    Ok(raw)
}

fn validated_proposal(raw: &str) -> Result<Value> {
    if raw.len() > 65_536 {
        bail!("NewsletterBuddy proposal is too large");
    }
    let proposal: Value =
        serde_json::from_str(raw).context("NewsletterBuddy proposal must be valid JSON")?;
    let object = proposal
        .as_object()
        .ok_or_else(|| anyhow::anyhow!("proposal must be an object"))?;

    if object
        .get("subject")
        .and_then(Value::as_str)
        .is_none_or(str::is_empty)
    {
        bail!("proposal has no subject");
    }
    if object.get("intro").and_then(Value::as_str).is_none() {
        bail!("proposal has no intro");
    }
    let items = object
        .get("items")
        .and_then(Value::as_array)
        .filter(|items| !items.is_empty())
        .ok_or_else(|| anyhow::anyhow!("proposal has no items"))?;

    for (index, item) in items.iter().enumerate() {
        let item = item
            .as_object()
            .ok_or_else(|| anyhow::anyhow!("proposal item {index} has invalid item"))?;
        for field in ["headline", "summary"] {
            if item
                .get(field)
                .and_then(Value::as_str)
                .is_none_or(str::is_empty)
            {
                bail!("proposal item {index} has no {field}");
            }
        }
        let evidence_ids = item
            .get("evidenceIds")
            .and_then(Value::as_array)
            .filter(|evidence_ids| !evidence_ids.is_empty())
            .ok_or_else(|| anyhow::anyhow!("proposal item {index} has no evidenceIds"))?;
        for evidence_id in evidence_ids {
            let evidence_id = evidence_id
                .as_str()
                .ok_or_else(|| anyhow::anyhow!("proposal item {index} has invalid evidenceIds"))?;
            if uuid::Uuid::parse_str(evidence_id).is_err() {
                bail!("proposal item {index} has invalid evidenceIds");
            }
        }
    }

    Ok(proposal)
}

fn schedule_time(local_time: &str, timezone: &str) -> Result<(String, String)> {
    let raw_timezone = timezone;
    let timezone = timezone.trim();
    if timezone != "UTC" && !timezone.contains('/') {
        bail!("unknown IANA timezone: {}", raw_timezone);
    }
    let timezone = timezone
        .parse::<Tz>()
        .map_err(|_| anyhow::anyhow!("unknown IANA timezone: {}", raw_timezone))?;

    let local_time = local_time.trim();
    let Some((hour, minute)) = local_time.split_once(':') else {
        bail!("local time must be HH:MM (24-hour)");
    };
    if !(1..=2).contains(&hour.len())
        || minute.len() != 2
        || !hour.bytes().all(|byte| byte.is_ascii_digit())
        || !minute.bytes().all(|byte| byte.is_ascii_digit())
    {
        bail!("local time must be HH:MM (24-hour)");
    }
    let hour: u8 = hour
        .parse()
        .map_err(|_| anyhow::anyhow!("local time must be HH:MM (24-hour)"))?;
    let minute: u8 = minute
        .parse()
        .map_err(|_| anyhow::anyhow!("local time must be HH:MM (24-hour)"))?;
    if hour > 23 || minute > 59 {
        bail!("local time must be HH:MM (24-hour)");
    }

    Ok((format!("{hour:02}:{minute:02}"), timezone.name().to_owned()))
}

fn feedback_body(
    candidate_id: &str,
    label: &str,
    reason: &str,
    note: Option<&str>,
    supersedes_event_id: Option<&str>,
) -> Value {
    let mut body = json!({ "candidateId": candidate_id, "label": label, "reason": reason });
    if let Some(note) = note {
        body["note"] = json!(note);
    }
    if let Some(id) = supersedes_event_id {
        body["supersedesEventId"] = json!(id);
    }
    body
}

fn brief_body(
    prompt: &str,
    topic: &str,
    feed_urls: &[String],
    bluesky_profiles: &[String],
    browser_urls: &[String],
    browser_fallback: bool,
    freshness_days: Option<u16>,
    undated_policy: Option<&str>,
) -> Value {
    let mut body = json!({"prompt": prompt, "topic": topic,
        "feedUrls": feed_urls, "socialProfiles": bluesky_profiles,
        "browserUrls": browser_urls, "browserFallback": browser_fallback});
    if let Some(days) = freshness_days {
        body["freshnessDays"] = json!(days);
    }
    if let Some(policy) = undated_policy {
        body["undatedPolicy"] = json!(policy);
    }
    body
}

/// NewsletterBuddy allows 18 steps per browser task; scrolls stay well under it.
const MAX_BROWSER_SCROLLS: u8 = 15;

/// Query keys that look like credentials. Matched as whole `_`/`-`-separated
/// words so search parameters such as `keywords` still pass.
fn credential_query_key(key: &str) -> bool {
    const WORDS: [&str; 12] = [
        "token", "secret", "auth", "key", "apikey", "session", "sessionid", "cookie", "signature",
        "sig", "code", "password",
    ];
    key.to_ascii_lowercase()
        .split(|c: char| c == '_' || c == '-')
        .any(|word| WORDS.contains(&word))
}

fn browser_task_body(
    raw: &str,
    scroll: u8,
    require_chrome: bool,
    existing_session: bool,
) -> Result<Value> {
    if scroll > MAX_BROWSER_SCROLLS {
        bail!("browser task scroll must be between 0 and {MAX_BROWSER_SCROLLS}");
    }
    let url = Url::parse(raw).context("expected a public HTTPS page URL")?;
    let host = url.host_str().context("browser URL needs a host")?;
    if url.scheme() != "https"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.port().is_some()
        || url.fragment().is_some()
        || !host.contains('.')
        || host.parse::<std::net::IpAddr>().is_ok()
        || url.query_pairs().any(|(key, _)| credential_query_key(&key))
    {
        bail!("browser task requires a public HTTPS URL without credentials");
    }
    let steps: Vec<Value> = (0..scroll)
        .map(|_| json!({ "kind": "scroll", "deltaY": 2000 }))
        .collect();
    let mut body = json!({ "capability": "research.browser", "task": {
        "startUrl": url.as_str(), "allowedHosts": [host], "steps": steps
    } });
    if require_chrome || existing_session {
        let mut requirements = serde_json::Map::new();
        if require_chrome {
            requirements.insert("browser".to_owned(), json!("google-chrome"));
        }
        if existing_session {
            requirements.insert("session".to_owned(), json!("existing"));
        }
        body["requirements"] = Value::Object(requirements);
    }
    Ok(body)
}

fn task_host(task: &Value) -> Option<String> {
    ["/task/startUrl", "/startUrl", "/url"].into_iter().find_map(|path| {
        let url = Url::parse(task.pointer(path)?.as_str()?).ok()?;
        let host = url.host_str()?;
        (url.scheme() == "https"
            && url.username().is_empty()
            && url.password().is_none()
            && url.port().is_none()
            && host.contains('.')
            && host.parse::<std::net::IpAddr>().is_err())
        .then(|| host.to_owned())
    })
}

fn task_outcome_summary(task: &Value) -> String {
    let Some(status) = task.get("status").and_then(Value::as_str) else {
        return String::new();
    };
    match status {
        "unavailable" => "unavailable: no matching worker is available; try again when one is available".to_owned(),
        "needs_action" => {
            let reason = task.get("reason").and_then(Value::as_str).unwrap_or("unknown");
            match reason {
                "login" => match task_host(task) {
                    Some(host) => format!("needs_action(login): sign in to {host} in the selected Chrome profile, then resume"),
                    None => "needs_action(login): sign in to the task site in the selected Chrome profile, then resume".to_owned(),
                },
                "captcha" => "needs_action(captcha): complete the CAPTCHA in the selected browser, then resume".to_owned(),
                "permission" => "needs_action(permission): grant the required permission, then resume".to_owned(),
                "debugging_required" => "needs_action(debugging_required): enable Chrome remote debugging, then resume".to_owned(),
                "approval_required" => "needs_action(approval_required): approve the task, then resume".to_owned(),
                _ => format!("needs_action({reason})"),
            }
        }
        "session_unavailable" => "session_unavailable: open the selected Chrome profile with the required signed-in session, then resume".to_owned(),
        "busy" => "busy: wait for the worker to become available, then resume".to_owned(),
        "cleanup_required" => "cleanup_required: complete the required cleanup, then resume".to_owned(),
        _ => String::new(),
    }
}

fn task_outcome_summaries(value: &Value) -> Vec<String> {
    let tasks = value
        .as_array()
        .or_else(|| value.get("tasks").and_then(Value::as_array))
        .or_else(|| value.get("workerTasks").and_then(Value::as_array));
    match tasks {
        Some(tasks) => tasks
            .iter()
            .map(task_outcome_summary)
            .filter(|summary| !summary.is_empty())
            .collect(),
        None => {
            let task = value.get("task").unwrap_or(value);
            let summary = task_outcome_summary(task);
            (!summary.is_empty()).then_some(summary).into_iter().collect()
        }
    }
}

#[derive(Debug, PartialEq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum Readiness {
    Pending { waiting: Vec<Value> },
    Partial {
        failed: Vec<Value>,
        cancelled: Vec<Value>,
    },
    Ready,
}

fn readiness_tasks(value: &Value) -> Option<&Vec<Value>> {
    value
        .as_array()
        .or_else(|| value.get("tasks").and_then(Value::as_array))
        .or_else(|| value.get("workerTasks").and_then(Value::as_array))
}

fn readiness_task(task: &Value) -> Value {
    json!({
        "id": task.get("id").cloned().unwrap_or(Value::Null),
        "status": task.get("status").cloned().unwrap_or(Value::Null),
    })
}

fn run_readiness(run: &Value, tasks: &Value) -> Readiness {
    let evidence_ingested = run
        .get("evidenceIngested")
        .and_then(Value::as_bool)
        == Some(true);
    let Some(tasks) = readiness_tasks(tasks) else {
        return Readiness::Pending {
            waiting: vec![readiness_task(tasks)],
        };
    };

    let mut waiting = Vec::new();
    let mut failed = Vec::new();
    let mut cancelled = Vec::new();
    for task in tasks {
        match task.get("status").and_then(Value::as_str) {
            Some("completed") => {}
            Some("failed") => failed.push(readiness_task(task)),
            Some("cancelled") => cancelled.push(readiness_task(task)),
            _ => waiting.push(readiness_task(task)),
        }
    }

    if !waiting.is_empty() || !evidence_ingested {
        Readiness::Pending { waiting }
    } else if !failed.is_empty() || !cancelled.is_empty() {
        Readiness::Partial { failed, cancelled }
    } else {
        Readiness::Ready
    }
}

fn token_file(path: &std::path::Path) -> Result<String> {
    private_token_file(path, "NewsletterBuddy")
}

/// One token from an owner-owned, mode 0600, regular file opened without
/// following symlinks. `label` names the integration in errors, which never
/// quote the file's contents.
pub(crate) fn private_token_file(path: &std::path::Path, label: &str) -> Result<String> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let mut file = std::fs::OpenOptions::new().read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(path)
        .with_context(|| format!("{label} credential file cannot be opened"))?;
    let metadata = file.metadata().with_context(|| format!("{label} credential file metadata unavailable"))?;
    if !metadata.is_file() || metadata.uid() != unsafe { libc::geteuid() }
        || metadata.mode() & 0o777 != 0o600 || metadata.len() > 4096 {
        bail!("{label} credential file must be owner-owned, regular, mode 0600 and at most 4096 bytes");
    }
    let mut bytes = Vec::new();
    (&mut file).take(4097).read_to_end(&mut bytes)
        .with_context(|| format!("{label} credential file cannot be read"))?;
    if bytes.len() > 4096 { bail!("{label} credential file exceeds 4096 bytes"); }
    if bytes.last() == Some(&b'\n') { bytes.pop(); }
    if bytes.is_empty() || bytes.iter().any(|b| !b.is_ascii_graphic()) {
        bail!("{label} credential file must contain one nonempty token");
    }
    String::from_utf8(bytes).with_context(|| format!("{label} credential file must be ASCII"))
}

struct Api {
    base: Url,
    token: String,
    client: Client,
    #[cfg(test)]
    timeouts: (Duration, Duration),
}

/// Load a NewsletterBuddy bearer token: an explicit private file
/// (`token_file_env`), else `~/.config/augmentagent/<default_file>`, else the OS
/// credential store under `keyring_account`.
fn load_token(token_file_env: &str, default_file: &str, keyring_account: &str) -> Result<String> {
    let configured = std::env::var_os(token_file_env);
    let default = std::env::var_os("XDG_CONFIG_HOME").map(std::path::PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|p| std::path::PathBuf::from(p).join(".config")))
        .map(|p| p.join("augmentagent").join(default_file));
    let selected = configured.map(std::path::PathBuf::from)
        .or_else(|| default.filter(|p| std::fs::symlink_metadata(p).is_ok()));
    let token = if let Some(path) = selected {
        token_file(&path)?
    } else {
        String::from_utf8(augmentagent_auth::Auth::get(PLATFORM, keyring_account)
            .context("NewsletterBuddy token missing; configure a private token file or the OS credential store")?)
            .context("NewsletterBuddy token is not UTF-8")?
    };
    if token.is_empty() || token.bytes().any(|b| !b.is_ascii_graphic()) {
        bail!("NewsletterBuddy token is invalid");
    }
    Ok(token)
}

impl Api {
    fn from_local_config() -> Result<Self> {
        Self::build(load_token("NEWSLETTERBUDDY_TOKEN_FILE", "newsletterbuddy.token", ACCOUNT)?)
    }

    /// Editorial credential for audience approval, release and delivery status.
    fn from_editorial_config() -> Result<Self> {
        Self::build(load_token(
            "NEWSLETTERBUDDY_EDITORIAL_TOKEN_FILE",
            "newsletterbuddy-editorial.token",
            EDITORIAL_ACCOUNT,
        )?)
    }

    fn build(token: String) -> Result<Self> {
        let base = validated_url(
            &std::env::var("NEWSLETTERBUDDY_URL")
                .context("NEWSLETTERBUDDY_URL is not configured")?,
        )?;
        Self::with_production_timeouts(base, token)
    }

    fn with_production_timeouts(base: Url, token: String) -> Result<Self> {
        Self::with_timeouts(base, token, CONNECT_TIMEOUT, TOTAL_TIMEOUT)
    }

    fn with_timeouts(
        base: Url,
        token: String,
        connect_timeout: Duration,
        total_timeout: Duration,
    ) -> Result<Self> {
        Ok(Self {
            base,
            token,
            client: Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .connect_timeout(connect_timeout)
                .timeout(total_timeout)
                .build()?,
            #[cfg(test)]
            timeouts: (connect_timeout, total_timeout),
        })
    }

    #[cfg(test)]
    fn for_test(
        base: Url,
        token: String,
        connect_timeout: Duration,
        total_timeout: Duration,
    ) -> Result<Self> {
        Self::with_timeouts(base, token, connect_timeout, total_timeout)
    }

    async fn call(
        &self,
        method: Method,
        path: &str,
        body: Option<Value>,
        key: Option<&str>,
    ) -> Result<Value> {
        let url = self
            .base
            .join(path)
            .context("invalid NewsletterBuddy API path")?;
        let is_delete = method == Method::DELETE;
        let mut request = self.client.request(method, url).bearer_auth(&self.token);
        if let Some(key) = key {
            request = request.header("Idempotency-Key", key);
        }
        if let Some(body) = body {
            request = request.json(&body);
        }
        let response = request.send().await.map_err(|error| {
            let code = if error.is_timeout() {
                "timeout"
            } else {
                "unavailable"
            };
            NewsletterError {
                code,
                http_status: None,
            }
        })?;
        let status = response.status();
        let http_error = |code: &'static str| NewsletterError {
            code,
            http_status: Some(status.as_u16()),
        };
        if status.is_redirection() {
            return Err(http_error("redirect_refused").into());
        }
        if let Some(code) = match status.as_u16() {
            401 => Some("unauthorized"),
            403 => Some("forbidden"),
            404 => Some("not_found"),
            409 => Some("conflict"),
            429 => Some("rate_limited"),
            500..=599 => Some("server_error"),
            _ => None,
        } {
            return Err(http_error(code).into());
        }
        if status == reqwest::StatusCode::NO_CONTENT {
            return if is_delete {
                Ok(json!({"cancelled": true}))
            } else {
                Err(http_error("unexpected_empty_response").into())
            };
        }
        if !status.is_success() {
            return Err(http_error("http_error").into());
        }
        let bytes = response.bytes().await.map_err(|error| NewsletterError {
            code: if error.is_timeout() {
                "timeout"
            } else {
                "unavailable"
            },
            http_status: Some(status.as_u16()),
        })?;
        serde_json::from_slice(&bytes).map_err(|_| {
            NewsletterError {
                code: "invalid_json",
                http_status: Some(status.as_u16()),
            }
            .into()
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(tag = "class", rename_all = "snake_case")]
enum CaptureClass {
    Verified,
    Unverified { missing: Vec<String> },
    Failed,
}

fn non_empty_field(value: Option<&Value>) -> bool {
    value
        .and_then(Value::as_str)
        .is_some_and(|value| !value.is_empty())
}

fn artifact_hashes(capture: &Value) -> Vec<String> {
    let mut hashes = capture
        .get("artifacts")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|artifact| artifact.get("sha256").and_then(Value::as_str))
        .filter(|hash| !hash.is_empty())
        .map(str::to_owned)
        .collect::<Vec<_>>();
    hashes.sort();
    hashes.dedup();
    hashes
}

fn classify_capture(capture: &Value) -> CaptureClass {
    if matches!(
        capture.get("status").and_then(Value::as_str),
        Some("failed" | "failure")
    ) {
        return CaptureClass::Failed;
    }

    let mut missing = Vec::new();
    if !non_empty_field(capture.get("taskId")) {
        missing.push("taskId".to_owned());
    }
    if !non_empty_field(capture.get("sourceUrl")) {
        missing.push("sourceUrl".to_owned());
    }
    if !capture
        .get("retrievedAt")
        .and_then(Value::as_str)
        .is_some_and(|value| !value.is_empty() && chrono::DateTime::parse_from_rfc3339(value).is_ok())
    {
        missing.push("retrievedAt".to_owned());
    }
    if !non_empty_field(capture.pointer("/worker/os")) {
        missing.push("worker.os".to_owned());
    }
    if !non_empty_field(capture.pointer("/worker/backend")) {
        missing.push("worker.backend".to_owned());
    }
    if artifact_hashes(capture).is_empty() {
        missing.push("artifacts[].sha256".to_owned());
    }

    if missing.is_empty() {
        CaptureClass::Verified
    } else {
        CaptureClass::Unverified { missing }
    }
}

fn dedupe_captures(captures: &[Value]) -> Vec<Value> {
    let mut deduplicated = Vec::new();
    let mut positions: BTreeMap<_, usize> = BTreeMap::new();

    for capture in captures {
        let source_url = capture.get("sourceUrl").and_then(Value::as_str).filter(|url| !url.is_empty());
        let hashes = artifact_hashes(capture);
        let Some(source_url) = source_url.filter(|_| !hashes.is_empty()) else {
            deduplicated.push(capture.clone());
            continue;
        };
        let key = (source_url.to_owned(), hashes);
        if let Some(&position) = positions.get(&key) {
            if let Some(task_id) = capture.get("taskId").and_then(Value::as_str).filter(|id| !id.is_empty()) {
                if let Some(object) = deduplicated[position].as_object_mut() {
                    let task_ids = object
                        .entry("taskIds")
                        .or_insert_with(|| Value::Array(Vec::new()))
                        .as_array_mut()
                        .expect("deduplicated capture task IDs");
                    if !task_ids.iter().any(|id| id.as_str() == Some(task_id)) {
                        task_ids.push(json!(task_id));
                        task_ids.sort_by(|left, right| left.as_str().cmp(&right.as_str()));
                    }
                }
            }
            continue;
        }

        let mut capture = capture.clone();
        if let Some(task_id) = capture.get("taskId").and_then(Value::as_str).filter(|id| !id.is_empty()).map(str::to_owned) {
            if let Some(object) = capture.as_object_mut() {
                object.insert("taskIds".to_owned(), json!([task_id]));
            }
        }
        positions.insert(key, deduplicated.len());
        deduplicated.push(capture);
    }
    deduplicated
}

fn research_readiness(captures: &[Value]) -> Value {
    json!({
        "ingestedEvidence": captures
            .iter()
            .filter(|capture| classify_capture(capture) == CaptureClass::Verified)
            .count()
    })
}

fn annotated_captures(captures: &[Value]) -> Vec<Value> {
    dedupe_captures(captures)
        .into_iter()
        .map(|mut capture| {
            let class = serde_json::to_value(classify_capture(&capture))
                .expect("capture class serializes");
            if let Some(object) = capture.as_object_mut() {
                object.insert("captureClass".to_owned(), class);
            }
            capture
        })
        .collect()
}

fn displayed_captures(mut response: Value) -> Value {
    if let Some(captures) = response.as_array() {
        return Value::Array(annotated_captures(captures));
    }
    for field in ["captures", "tasks", "evidence", "items"] {
        let Some(captures) = response.get(field).and_then(Value::as_array) else {
            continue;
        };
        response[field] = Value::Array(annotated_captures(captures));
        return response;
    }
    response
}

fn citation_check(draft: &Value, evidence: &Value) -> Value {
    let items = draft
        .get("items")
        .and_then(Value::as_array)
        .or_else(|| draft.pointer("/proposal/items").and_then(Value::as_array));
    let Some(items) = items else {
        return json!({"ok": null, "reason": "draft_shape_unrecognised"});
    };
    if items.is_empty() {
        return json!({"ok": null, "reason": "draft_shape_unrecognised"});
    }

    let evidence_items = evidence
        .as_array()
        .or_else(|| evidence.get("evidence").and_then(Value::as_array))
        .or_else(|| evidence.get("items").and_then(Value::as_array));
    let Some(evidence_items) = evidence_items else {
        return json!({"ok": null, "reason": "evidence_shape_unrecognised"});
    };
    let evidence_ids: Vec<_> = evidence_items
        .iter()
        .filter_map(|item| item.get("id").and_then(Value::as_str))
        .collect();
    if evidence_ids.is_empty() {
        return json!({"ok": null, "reason": "evidence_shape_unrecognised"});
    }

    let mut unknown_evidence_ids = Vec::new();
    let mut uncited_items = Vec::new();
    for (index, item) in items.iter().enumerate() {
        let cited_ids: Vec<_> = item
            .get("evidenceIds")
            .and_then(Value::as_array)
            .map(|ids| ids.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        if cited_ids.is_empty() {
            uncited_items.push(index);
            continue;
        }
        unknown_evidence_ids.extend(
            cited_ids
                .into_iter()
                .filter(|id| !evidence_ids.contains(id))
                .map(str::to_owned),
        );
    }

    let mut result = json!({
        "ok": unknown_evidence_ids.is_empty() && uncited_items.is_empty(),
        "unknownEvidenceIds": unknown_evidence_ids,
        "uncitedItems": uncited_items,
    });
    if let Some(revision) = draft.get("revision") {
        result["revision"] = revision.clone();
    }
    result
}

fn redact_worker_payload(payload: &mut Value) {
    redact_worker_value(payload, false);
}

fn redact_worker_value(value: &mut Value, is_session: bool) {
    match value {
        Value::Object(object) => {
            if is_session {
                if let Some(id) = object
                    .get("id")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                {
                    object.remove("id");
                    let digest = Sha256::digest(id.as_bytes());
                    object.insert(
                        "sessionRef".to_owned(),
                        Value::String(format!("{digest:x}")[..12].to_owned()),
                    );
                }
            }

            let sensitive_keys: Vec<_> = object
                .keys()
                .filter(|key| is_sensitive_worker_key(key))
                .cloned()
                .collect();
            for key in sensitive_keys {
                object.remove(&key);
            }

            for (key, value) in object.iter_mut() {
                redact_worker_value(value, key.eq_ignore_ascii_case("session"));
            }
        }
        Value::Array(values) => {
            for value in values {
                redact_worker_value(value, false);
            }
        }
        Value::String(value) if is_sensitive_worker_url(value) => {
            *value = "[redacted]".to_owned();
        }
        _ => {}
    }
}

fn is_sensitive_worker_key(key: &str) -> bool {
    matches!(
        key.to_ascii_lowercase().as_str(),
        "cookie"
            | "cookies"
            | "set-cookie"
            | "websocketdebuggerurl"
            | "devtoolsactiveport"
            | "debuggerurl"
            | "userdatadir"
            | "profilepath"
    )
}

fn is_sensitive_worker_url(value: &str) -> bool {
    let value = value.to_ascii_lowercase();
    if value.starts_with("ws://") || value.starts_with("wss://") {
        return true;
    }

    let Some(address) = value.strip_prefix("http://127.0.0.1:") else {
        return false;
    };
    let Some((port, path)) = address.split_once('/') else {
        return false;
    };
    !port.is_empty()
        && port.chars().all(|character| character.is_ascii_digit())
        && (path == "json" || path.starts_with("json?") || path.starts_with("json#"))
}

pub async fn run(command: &Command) -> Result<()> {
    if matches!(command, Command::Configure) {
        let mut token = String::new();
        io::stdin()
            .take(4096)
            .read_to_string(&mut token)
            .context("read NewsletterBuddy token from stdin")?;
        let token = token.trim();
        if token.is_empty() {
            bail!("NewsletterBuddy token cannot be empty");
        }
        augmentagent_auth::Auth::put(PLATFORM, ACCOUNT, token.as_bytes())
            .context("store NewsletterBuddy token in OS credential store")?;
        println!("NewsletterBuddy token stored for this host");
        return Ok(());
    }
    match command {
        Command::ContextSet { newsletter_id, brief_revision } => {
            let key = current_context_key()?;
            let selection = ContextSelection {
                newsletter_id: uuid(newsletter_id)?.to_owned(),
                brief_revision: *brief_revision,
                updated_at_ms: SystemTime::now().duration_since(UNIX_EPOCH)
                    .context("read system time")?.as_millis(),
            };
            save_selection(&context_state_path()?, &key, &selection)?;
            println!("{}", serde_json::to_string(&json!({
                "context": key,
                "newsletterId": selection.newsletter_id,
                "briefRevision": selection.brief_revision,
                "updatedAtMs": selection.updated_at_ms,
            }))?);
            return Ok(());
        }
        Command::ContextGet => {
            let key = current_context_key()?;
            let selection = load_selection(&context_state_path()?, &key)?;
            let result = match selection {
                Some(selection) => json!({
                    "context": key,
                    "newsletterId": selection.newsletter_id,
                    "briefRevision": selection.brief_revision,
                    "updatedAtMs": selection.updated_at_ms,
                }),
                None => json!({"context": key, "selection": null}),
            };
            println!("{}", serde_json::to_string(&result)?);
            return Ok(());
        }
        _ => {}
    }
    let event_id = std::env::var("NEWSLETTERBUDDY_REQUEST_ID").ok();
    let mut request = request_for(command, event_id.as_deref())?;
    let api = match request.credential {
        Credential::Research => Api::from_local_config()?,
        Credential::Editorial => Api::from_editorial_config()?,
    };
    if let Command::Generate { newsletter_id, run_id, allow_partial, .. }
    | Command::DraftSubmit { newsletter_id, run_id, allow_partial, .. } = command
    {
        let readiness = draft_research_readiness(&api, newsletter_id, run_id).await?;
        let body = request.body.take().unwrap_or_default();
        request.body = Some(check_readiness(body, run_id, *allow_partial, &readiness)?);
    }
    let response = api
        .call(request.method, &request.path, request.body, request.idempotency_key.as_deref())
        .await?;
    // Commands that report on more than the primary response.
    let mut result = match command {
        Command::Run { newsletter_id, run_id } => {
            let tasks = Command::BrowserTasks {
                newsletter_id: newsletter_id.clone(),
                run_id: run_id.clone(),
            };
            let tasks = api.call(Method::GET, &request_for(&tasks, None)?.path, None, None).await?;
            json!({
                "readiness": run_readiness(&response, &tasks),
                "run": response,
                "tasks": tasks,
            })
        }
        Command::Draft { newsletter_id, .. } => {
            let evidence = Command::Evidence { newsletter_id: newsletter_id.clone() };
            let evidence = api.call(Method::GET, &request_for(&evidence, None)?.path, None, None).await?;
            let check = citation_check(&response, &evidence);
            json!({"draft": response, "citationCheck": check})
        }
        Command::BrowserTasks { .. } | Command::Evidence { .. } => displayed_captures(response),
        _ => response,
    };
    if matches!(
        command,
        Command::BrowserTask { .. } | Command::BrowserTasks { .. } | Command::BrowserTaskGet { .. }
    ) {
        redact_worker_payload(&mut result);
    }
    println!("{}", serde_json::to_string_pretty(&result)?);
    if matches!(command, Command::BrowserTasks { .. } | Command::BrowserTaskGet { .. }) {
        for summary in task_outcome_summaries(&result) {
            println!("{summary}");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn capture_missing_provenance_is_unverified_with_missing_fields() {
        let capture = json!({
            "taskId": "task-a",
            "sourceUrl": "https://news.example/article",
            "retrievedAt": "2026-01-02T03:04:05Z",
            "worker": { "os": "linux" }
        });

        assert_eq!(
            classify_capture(&capture),
            CaptureClass::Unverified {
                missing: vec!["worker.backend".into(), "artifacts[].sha256".into()]
            }
        );
    }

    #[test]
    fn capture_requires_valid_retrieval_provenance() {
        let mut capture = verified_capture("task-a", "https://news.example/article");
        capture["retrievedAt"] = json!("not-a-timestamp");

        assert_eq!(
            classify_capture(&capture),
            CaptureClass::Unverified {
                missing: vec!["retrievedAt".into()]
            }
        );
    }

    #[test]
    fn duplicate_captures_collapse_and_keep_task_ids() {
        let captures = vec![
            json!({"taskId": "task-a", "sourceUrl": "https://news.example/article", "artifacts": [{"sha256": "first"}, {"sha256": "second"}]}),
            json!({"taskId": "task-b", "sourceUrl": "https://news.example/article", "artifacts": [{"sha256": "second"}, {"sha256": "first"}, {"sha256": "first"}]}),
        ];

        let deduplicated = dedupe_captures(&captures);

        assert_eq!(deduplicated.len(), 1);
        assert_eq!(deduplicated[0]["taskIds"], json!(["task-a", "task-b"]));
    }

    #[test]
    fn duplicate_capture_task_ids_are_deterministic() {
        let captures = vec![
            json!({"taskId": "task-b", "sourceUrl": "https://news.example/article", "artifacts": [{"sha256": "artifact"}]}),
            json!({"taskId": "task-a", "sourceUrl": "https://news.example/article", "artifacts": [{"sha256": "artifact"}]}),
        ];

        let deduplicated = dedupe_captures(&captures);

        assert_eq!(deduplicated[0]["taskIds"], json!(["task-a", "task-b"]));
    }

    #[test]
    fn readiness_ignores_unverified_captures() {
        let captures = vec![
            verified_capture("task-a", "https://news.example/verified"),
            json!({"taskId": "task-b", "sourceUrl": "https://news.example/incomplete"}),
            json!({"status": "failed", "taskId": "task-c"}),
        ];

        assert_eq!(research_readiness(&captures), json!({"ingestedEvidence": 1}));
    }

    #[test]
    fn displayed_capture_arrays_are_classified_and_deduplicated() {
        let response = displayed_captures(json!({"captures": [
            verified_capture("task-a", "https://news.example/article"),
            verified_capture("task-b", "https://news.example/article"),
            json!({"status": "failed", "taskId": "task-c"})
        ]}));

        assert_eq!(response["captures"].as_array().unwrap().len(), 2);
        assert_eq!(response["captures"][0]["taskIds"], json!(["task-a", "task-b"]));
        assert_eq!(response["captures"][0]["captureClass"]["class"], "verified");
        assert_eq!(response["captures"][1]["captureClass"]["class"], "failed");
    }

    fn verified_capture(task_id: &str, source_url: &str) -> Value {
        json!({
            "taskId": task_id,
            "sourceUrl": source_url,
            "retrievedAt": "2026-01-02T03:04:05Z",
            "worker": {"os": "linux", "backend": "browser"},
            "artifacts": [{"sha256": "artifact"}]
        })
    }

    use super::*;

    async fn read_request(socket: &mut tokio::net::TcpStream) {
        use tokio::io::AsyncReadExt;
        let mut bytes = Vec::new();
        let mut buffer = [0_u8; 1024];
        loop {
            let count = socket.read(&mut buffer).await.unwrap();
            assert!(count > 0);
            bytes.extend_from_slice(&buffer[..count]);
            if bytes.windows(4).any(|part| part == b"\r\n\r\n") {
                return;
            }
        }
    }

    fn test_api(address: std::net::SocketAddr, timeout: Duration) -> Api {
        Api::for_test(
            validated_url(&format!("http://{address}")).unwrap(),
            "test-token".into(),
            timeout,
            timeout,
        )
        .unwrap()
    }

    fn newsletter_error(error: anyhow::Error) -> NewsletterError {
        error.downcast::<NewsletterError>().unwrap()
    }

    #[tokio::test]
    async fn http_failures_map_to_stable_codes_with_one_attempt() {
        use std::sync::{Arc, atomic::{AtomicUsize, Ordering}};
        use tokio::io::AsyncWriteExt;

        let cases = [
            (401, "unauthorized"),
            (403, "forbidden"),
            (404, "not_found"),
            (409, "conflict"),
            (422, "http_error"),
            (429, "rate_limited"),
            (500, "server_error"),
            (204, "unexpected_empty_response"),
        ];
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let requests = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&requests);
        let responder = tokio::spawn(async move {
            for (status, _) in cases {
                let (mut socket, _) = listener.accept().await.unwrap();
                count.fetch_add(1, Ordering::SeqCst);
                read_request(&mut socket).await;
                let body = if status == 500 { "<html>bad gateway</html>" } else { "{}" };
                let response = format!(
                    "HTTP/1.1 {status} Test\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                socket.write_all(response.as_bytes()).await.unwrap();
            }
            let (mut socket, _) = listener.accept().await.unwrap();
            count.fetch_add(1, Ordering::SeqCst);
            read_request(&mut socket).await;
            socket.write_all(b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await.unwrap();
        });
        let api = test_api(address, Duration::from_secs(1));
        for (status, code) in cases {
            let error = newsletter_error(api.call(Method::POST, "test", None, None).await.unwrap_err());
            assert_eq!(error.code, code);
            assert_eq!(error.http_status, Some(status));
        }
        assert_eq!(
            api.call(Method::DELETE, "test", None, None).await.unwrap(),
            json!({"cancelled": true})
        );
        responder.await.unwrap();
        assert_eq!(requests.load(Ordering::SeqCst), cases.len() + 1);
    }

    #[tokio::test]
    async fn transport_failures_map_to_unavailable_and_timeout() {
        use tokio::io::AsyncWriteExt;

        let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let closed_address = closed.local_addr().unwrap();
        drop(closed);
        let error = newsletter_error(test_api(closed_address, Duration::from_millis(200))
            .call(Method::GET, "test", None, None).await.unwrap_err());
        assert_eq!(error.code, "unavailable");
        assert_eq!(error.http_status, None);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let stalled = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            read_request(&mut socket).await;
            tokio::time::sleep(Duration::from_secs(1)).await;
        });
        let error = newsletter_error(test_api(address, Duration::from_millis(200))
            .call(Method::GET, "test", None, None).await.unwrap_err());
        assert_eq!(error.code, "timeout");
        stalled.await.unwrap();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let responder = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            read_request(&mut socket).await;
            socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 8\r\nConnection: close\r\n\r\nnot json").await.unwrap();
        });
        let error = newsletter_error(test_api(address, Duration::from_secs(1))
            .call(Method::GET, "test", None, None).await.unwrap_err());
        assert_eq!(error.code, "invalid_json");
        assert_eq!(error.http_status, Some(200));
        responder.await.unwrap();
    }

    #[tokio::test]
    async fn redirect_to_other_origin_is_refused_without_forwarding_bearer() {
        use tokio::io::AsyncWriteExt;
        let target = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target_address = target.local_addr().unwrap();
        let origin = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin_address = origin.local_addr().unwrap();
        let responder = tokio::spawn(async move {
            let (mut socket, _) = origin.accept().await.unwrap();
            read_request(&mut socket).await;
            socket.write_all(format!("HTTP/1.1 307 Temporary Redirect\r\nLocation: http://{target_address}/next\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").as_bytes()).await.unwrap();
        });
        let error = newsletter_error(test_api(origin_address, Duration::from_secs(1))
            .call(Method::GET, "test", None, None).await.unwrap_err());
        assert_eq!(error.code, "redirect_refused");
        assert_eq!(error.http_status, Some(307));
        responder.await.unwrap();
        assert!(tokio::time::timeout(Duration::from_millis(200), target.accept()).await.is_err());
    }

    #[test]
    fn production_timeout_configuration_uses_named_bounds() {
        let api = Api::with_production_timeouts(
            validated_url("http://127.0.0.1:1").unwrap(),
            "test-token".into(),
        )
        .unwrap();

        assert_eq!(api.timeouts, (CONNECT_TIMEOUT, TOTAL_TIMEOUT));
        assert_eq!(
            (CONNECT_TIMEOUT, TOTAL_TIMEOUT),
            (Duration::from_secs(10), Duration::from_secs(75))
        );
    }

    fn contract_command(name: &str) -> Command {
        let id = || "123e4567-e89b-12d3-a456-426614174000".to_owned();
        match name {
            "create" => Command::Create { name: "test".into() },
            "brief" => Command::Brief { newsletter_id:id(), prompt:"prompt".into(), topic:"topic".into(), feed_urls:vec![], bluesky_profiles:vec![], browser_urls:vec![], browser_fallback:false, freshness_days:None, undated_policy:None },
            "research" => Command::Research { newsletter_id:id(), brief_revision:1 },
            "run" => Command::Run { newsletter_id:id(), run_id:id() },
            "cancel" => Command::Cancel { newsletter_id:id(), run_id:id() },
            "browser-task" => Command::BrowserTask { newsletter_id:id(), run_id:id(), url:"https://news.example.com/a".into(), scroll:0, require_chrome:false, existing_session:false },
            "browser-tasks" => Command::BrowserTasks { newsletter_id:id(), run_id:id() },
            "browser-task-get" => Command::BrowserTaskGet { newsletter_id:id(), task_id:id() },
            "browser-task-cancel" => Command::BrowserTaskCancel { newsletter_id:id(), task_id:id() },
            "evidence" => Command::Evidence { newsletter_id:id() },
            "feedback" => Command::Feedback { newsletter_id:id(), candidate_id:id(), label:"useful".into(), reason:"valuable".into(), note:None, supersedes_event_id:None },
            "feedback-list" => Command::FeedbackList { newsletter_id:id() },
            "rank" => Command::Rank { newsletter_id:id() },
            "rank-reset" => Command::RankReset { newsletter_id:id() },
            "schedule-create" => Command::ScheduleCreate { newsletter_id:id(), brief_revision:1, kind:"research".into(), local_time:"07:00".into(), timezone:"UTC".into() },
            "schedule-list" => Command::ScheduleList { newsletter_id:id() },
            "schedule-get" => Command::ScheduleGet { newsletter_id:id(), schedule_id:id() },
            "schedule-edit" => Command::ScheduleEdit { newsletter_id:id(), schedule_id:id(), expected_version:1, local_time:"07:00".into(), timezone:"UTC".into(), status:"active".into() },
            "schedule-run" => Command::ScheduleRun { newsletter_id:id(), schedule_id:id() },
            "generate" => Command::Generate { newsletter_id:id(), brief_revision:1, run_id:id(), allow_partial:false },
            "draft-submit" => Command::DraftSubmit { newsletter_id:id(), brief_revision:1, run_id:id(), allow_partial:false, proposal_json:json!({"subject":"s","intro":"i","items":[{"headline":"h","summary":"s","evidenceIds":[id()]}]}).to_string() },
            "draft" => Command::Draft { newsletter_id:id(), revision:1 },
            "approve" => Command::Approve { newsletter_id:id(), draft_revision:1, channel:"email".into() },
            "release" => Command::Release { newsletter_id:id(), approval_id:id() },
            "deliveries" => Command::Deliveries { newsletter_id:id(), approval_id:id() },
            _ => panic!("unknown fixture command"),
        }
    }

    #[test]
    fn contract_fixture_matches_every_command() {
        let rows: Vec<Value> = serde_json::from_str(include_str!("../tests/fixtures/newsletter_contract_v1.json")).unwrap();
        let id = "123e4567-e89b-12d3-a456-426614174000";
        for row in &rows {
            let command = row["command"].as_str().unwrap();
            let request = request_for(&contract_command(command), Some("123:456")).unwrap();
            let expected_path = row["path"].as_str().unwrap()
                .replace("{newsletter_id}", id).replace("{run_id}", id).replace("{task_id}", id)
                .replace("{schedule_id}", id).replace("{approval_id}", id).replace("{revision}", "1");
            assert_eq!(request.method.as_str(), row["method"].as_str().unwrap());
            assert_eq!(request.path, expected_path);
            let credential = match row["credential"].as_str() {
                Some("Research") => Credential::Research,
                Some("Editorial") => Credential::Editorial,
                other => panic!("unknown contract credential: {other:?}"),
            };
            assert_eq!(request.credential, credential);
            assert_eq!(request.idempotency_key.is_some(), row["idempotency"].as_bool().unwrap());
        }
        for command in AGENT_COMMANDS.iter().copied().chain(["approve", "release", "deliveries"]) {
            assert_eq!(
                rows.iter()
                    .filter(|row| row["command"].as_str() == Some(command))
                    .count(),
                1
            );
        }
    }

    #[test]
    fn mutating_requests_need_trusted_event_and_keys_are_restart_stable() {
        assert!(request_for(&contract_command("run"), None).is_ok());
        for command in ["research", "feedback", "browser-task"] {
            let command = contract_command(command);
            assert!(request_for(&command, None).is_err());
            assert!(request_for(&command, Some("not-an-event")).is_err());
            assert_eq!(
                request_for(&command, Some("123:456")).unwrap().idempotency_key,
                request_for(&command, Some("123:456")).unwrap().idempotency_key,
            );
        }
        let research = contract_command("research");
        let other = Command::Research { newsletter_id:"123e4567-e89b-12d3-a456-426614174001".into(), brief_revision:1 };
        assert_ne!(request_for(&research, Some("123:456")).unwrap().idempotency_key, request_for(&other, Some("123:456")).unwrap().idempotency_key);
        assert_ne!(request_for(&research, Some("123:456")).unwrap().idempotency_key, request_for(&research, Some("123:457")).unwrap().idempotency_key);
        assert_ne!(request_for(&research, Some("123:456")).unwrap().idempotency_key, request_for(&contract_command("feedback"), Some("123:456")).unwrap().idempotency_key);
        let upper = Command::BrowserTask { newsletter_id:"123e4567-e89b-12d3-a456-426614174000".into(), run_id:"123e4567-e89b-12d3-a456-426614174000".into(), url:"HTTPS://News.Example.com/a".into(), scroll:0, require_chrome:false, existing_session:false };
        let lower = Command::BrowserTask { newsletter_id:"123e4567-e89b-12d3-a456-426614174000".into(), run_id:"123e4567-e89b-12d3-a456-426614174000".into(), url:"https://news.example.com/a".into(), scroll:0, require_chrome:false, existing_session:false };
        let different = Command::BrowserTask { newsletter_id:"123e4567-e89b-12d3-a456-426614174000".into(), run_id:"123e4567-e89b-12d3-a456-426614174000".into(), url:"https://news.example.com/b".into(), scroll:0, require_chrome:false, existing_session:false };
        assert_eq!(request_for(&upper, Some("123:456")).unwrap().idempotency_key, request_for(&lower, Some("123:456")).unwrap().idempotency_key);
        assert_ne!(request_for(&lower, Some("123:456")).unwrap().idempotency_key, request_for(&different, Some("123:456")).unwrap().idempotency_key);
    }

    /// Pinned on the code before the contract: a changed operation name would
    /// let a repeated command act twice across an upgrade.
    #[test]
    fn idempotency_operations_are_unchanged() {
        let id = "123e4567-e89b-12d3-a456-426614174000";
        for (command, operation) in [
            ("create", "create".to_owned()),
            ("brief", format!("brief:{id}")),
            ("research", format!("research:{id}:1")),
            ("feedback", format!("feedback:{id}:{id}")),
            ("rank-reset", format!("rank-reset:{id}")),
            ("schedule-create", schedule_create_operation(id, 1, "research")),
            ("schedule-edit", format!("schedule-edit:{id}")),
            ("schedule-run", format!("occurrence:{id}")),
            ("generate", generate_operation(id, 1, id)),
            ("draft-submit", format!("draft-submit:{id}:1:{id}")),
            ("approve", format!("approve:{id}:1:email")),
            ("release", format!("release:{id}:{id}")),
            ("browser-task", browser_task_operation(id, id, "https://news.example.com/a", 0, false, false)),
        ] {
            let request = request_for(&contract_command(command), Some("123:456")).unwrap();
            assert_eq!(request.idempotency_key, Some(request_key("123:456", &operation)), "{command}");
        }
    }

    #[test]
    fn readiness_is_pending_while_a_browser_task_is_queued() {
        let run = json!({"status": "completed", "evidenceIngested": false});
        let tasks = json!({"tasks": [{"id": "browser-1", "status": "queued"}]});

        assert_eq!(
            run_readiness(&run, &tasks),
            Readiness::Pending {
                waiting: vec![json!({"id": "browser-1", "status": "queued"})],
            }
        );
    }

    #[test]
    fn readiness_turns_ready_once_task_completes_with_evidence() {
        let run = json!({"status": "completed", "evidenceIngested": true});
        let tasks = json!({"tasks": [{"id": "browser-1", "status": "completed"}]});

        assert_eq!(run_readiness(&run, &tasks), Readiness::Ready);
        assert_eq!(
            run_readiness(&json!({"status": "completed"}), &tasks),
            Readiness::Pending { waiting: vec![] }
        );
    }

    #[test]
    fn failed_or_cancelled_task_gives_partial_and_unknown_status_stays_pending() {
        let run = json!({"evidenceIngested": true});
        let terminal = json!({"workerTasks": [
            {"id": "browser-1", "status": "failed"},
            {"id": "browser-2", "status": "cancelled"}
        ]});

        assert_eq!(
            run_readiness(&run, &terminal),
            Readiness::Partial {
                failed: vec![json!({"id": "browser-1", "status": "failed"})],
                cancelled: vec![json!({"id": "browser-2", "status": "cancelled"})],
            }
        );
        assert_eq!(
            run_readiness(&run, &json!([{"id": "browser-3", "status": "mystery"}])),
            Readiness::Pending {
                waiting: vec![json!({"id": "browser-3", "status": "mystery"})],
            }
        );
        assert_eq!(
            run_readiness(&run, &json!({"tasks": [{"id": "browser-4"}]})),
            Readiness::Pending {
                waiting: vec![json!({"id": "browser-4", "status": null})],
            }
        );
        assert_eq!(
            run_readiness(&run, &json!({"tasks": {}})),
            Readiness::Pending {
                waiting: vec![json!({"id": null, "status": null})],
            }
        );
    }

    #[test]
    fn generate_refuses_while_research_pending() {
        let run_id = "123e4567-e89b-12d3-a456-426614174001";
        let readiness = worker_task_readiness(&json!({
            "tasks": [{"id": "123e4567-e89b-12d3-a456-426614174002", "status": "running"}]
        })).unwrap();

        let error = draft_body(2, None, run_id, false, &readiness).unwrap_err();

        assert_eq!(
            error.to_string(),
            format!("research run {run_id} is not ready: 1 browser task(s) still pending")
        );
    }

    #[test]
    fn generate_partial_requires_flag_and_discloses_failures() {
        let readiness = worker_task_readiness(&json!({
            "tasks": [
                {"id": "123e4567-e89b-12d3-a456-426614174002", "status": "failed"},
                {"id": "123e4567-e89b-12d3-a456-426614174003", "status": "cancelled"}
            ]
        })).unwrap();

        let error = draft_body(2, None, "123e4567-e89b-12d3-a456-426614174001", false, &readiness)
            .unwrap_err();
        assert!(error.to_string().contains("123e4567-e89b-12d3-a456-426614174002"));
        assert!(error.to_string().contains("123e4567-e89b-12d3-a456-426614174003"));

        let body = draft_body(2, None, "123e4567-e89b-12d3-a456-426614174001", true, &readiness)
            .unwrap();
        assert_eq!(body["partialResearch"]["failed"], json!(["123e4567-e89b-12d3-a456-426614174002"]));
        assert_eq!(body["partialResearch"]["cancelled"], json!(["123e4567-e89b-12d3-a456-426614174003"]));
    }

    #[test]
    fn draft_submit_refuses_pending_and_discloses_allowed_partial_research() {
        let run_id = "123e4567-e89b-12d3-a456-426614174001";
        let pending = worker_task_readiness(&json!({
            "tasks": [{"id": "123e4567-e89b-12d3-a456-426614174002", "status": "queued"}]
        })).unwrap();
        assert!(draft_body(2, Some(json!({"subject": "Synthetic"})), run_id, false, &pending)
            .unwrap_err().to_string().contains("1 browser task(s) still pending"));

        let partial = worker_task_readiness(&json!({
            "tasks": [{"id": "123e4567-e89b-12d3-a456-426614174003", "status": "cancelled"}]
        })).unwrap();
        let body = draft_body(2, Some(json!({"subject": "Synthetic"})), run_id, true, &partial)
            .unwrap();
        assert_eq!(body["partialResearch"], json!({
            "failed": [], "cancelled": ["123e4567-e89b-12d3-a456-426614174003"]
        }));
    }

    #[test]
    fn generate_request_key_includes_run_id() {
        let newsletter_id = "123e4567-e89b-12d3-a456-426614174000";
        assert_ne!(
            request_key("123:456", &generate_operation(newsletter_id, 2, "123e4567-e89b-12d3-a456-426614174001")),
            request_key("123:456", &generate_operation(newsletter_id, 2, "123e4567-e89b-12d3-a456-426614174002")),
        );
    }

    #[test]
    fn schedule_time_rejects_unknown_timezone_and_bad_local_time() {
        for timezone in ["Mars/Olympus", "", "EST"] {
            assert_eq!(
                schedule_time("07:05", timezone).unwrap_err().to_string(),
                format!("unknown IANA timezone: {timezone}")
            );
        }
        for local_time in ["25:00", "07:60", "7pm", "0700"] {
            assert_eq!(
                schedule_time(local_time, "UTC").unwrap_err().to_string(),
                "local time must be HH:MM (24-hour)"
            );
        }
    }

    #[test]
    fn schedule_time_canonicalizes_timezone_and_zero_pads_time() {
        assert_eq!(
            schedule_time(" 7:05 ", " America/New_York ").unwrap(),
            ("07:05".to_owned(), "America/New_York".to_owned())
        );
        assert_eq!(
            schedule_time("23:59", "UTC").unwrap(),
            ("23:59".to_owned(), "UTC".to_owned())
        );
    }

    #[test]
    fn citation_check_flags_evidence_ids_not_in_this_newsletter() {
        let known = "00000000-0000-0000-0000-000000000001";
        let foreign = "00000000-0000-0000-0000-000000000002";
        let draft = json!({"items": [{"evidenceIds": [known, foreign]}]});
        let evidence = json!({"evidence": [{"id": known}]});

        let result = citation_check(&draft, &evidence);

        assert_eq!(result["ok"], false);
        assert_eq!(result["unknownEvidenceIds"], json!([foreign]));
        assert_eq!(result["uncitedItems"], json!([]));
    }

    #[test]
    fn citation_check_flags_uncited_items_and_passes_a_clean_draft() {
        let evidence_id = "00000000-0000-0000-0000-000000000001";
        let evidence = json!([{"id": evidence_id}]);
        let uncited = json!({"revision": 7, "items": [{"evidenceIds": []}]});

        let result = citation_check(&uncited, &evidence);
        assert_eq!(result["ok"], false);
        assert_eq!(result["revision"], 7);
        assert_eq!(result["uncitedItems"], json!([0]));

        let clean = json!({"revision": 8, "proposal": {"items": [{"evidenceIds": [evidence_id]}]}});
        let result = citation_check(&clean, &evidence);
        assert_eq!(result["ok"], true);
        assert_eq!(result["revision"], 8);
        assert_eq!(result["unknownEvidenceIds"], json!([]));
        assert_eq!(result["uncitedItems"], json!([]));
    }

    #[test]
    fn citation_check_never_passes_unrecognised_shapes() {
        let draft = json!({"items": [{"evidenceIds": ["00000000-0000-0000-0000-000000000001"]}]});

        let result = citation_check(&draft, &json!({"evidence": []}));

        assert_eq!(result["ok"], Value::Null);
        assert_eq!(result["reason"], "evidence_shape_unrecognised");
    }

    #[test]
    fn context_key_comes_only_from_trusted_request_id() {
        assert_eq!(context_key("123:456").as_deref(), Some("discord:123"));
        assert_eq!(
            context_key("slack:T00000001:C00000001:1700000000.000100").as_deref(),
            Some("slack:T00000001:C00000001")
        );
        assert_eq!(context_key("loop:abc-123:after:456").as_deref(), Some("loop:abc-123"));
        for invalid in ["", "abc", "loop:", "loop:abc-123"] {
            assert_eq!(context_key(invalid), None, "{invalid}");
        }
    }

    #[test]
    fn context_selection_survives_reopen_and_is_isolated_per_channel() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("newsletter-context.json");
        let first = ContextSelection {
            newsletter_id: "123e4567-e89b-12d3-a456-426614174000".into(),
            brief_revision: 2,
            updated_at_ms: 1,
        };
        save_selection(&path, "discord:1", &first).unwrap();
        assert_eq!(load_selection(&path, "discord:1").unwrap(), Some(first.clone()));
        assert_eq!(load_selection(&path, "discord:2").unwrap(), None);

        let second = ContextSelection {
            newsletter_id: "123e4567-e89b-12d3-a456-426614174001".into(),
            brief_revision: 3,
            updated_at_ms: 2,
        };
        save_selection(&path, "discord:2", &second).unwrap();
        assert_eq!(load_selection(&path, "discord:1").unwrap(), Some(first));
        assert_eq!(load_selection(&path, "discord:2").unwrap(), Some(second));
        assert_eq!(std::fs::metadata(path).unwrap().permissions().mode() & 0o777, 0o600);
    }

    #[test]
    fn private_token_file_survives_reopening_and_rejects_unsafe_inputs() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("token");
        std::fs::write(&path, "synthetic-token\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(token_file(&path).unwrap(), "synthetic-token");
        assert_eq!(token_file(&path).unwrap(), "synthetic-token");
        let link = dir.path().join("link");
        symlink(&path, &link).unwrap();
        assert!(token_file(&link).is_err());
        assert!(token_file(dir.path()).is_err());
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(token_file(&path).is_err());
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        for invalid in ["", "\n", "one two", "one\ntwo", "token\n\n", " token", "token\r\n"] {
            std::fs::write(&path, invalid).unwrap();
            let error = token_file(&path).unwrap_err().to_string();
            assert!(!error.contains("one two"));
        }
        std::fs::write(&path, "x".repeat(4097)).unwrap();
        assert!(token_file(&path).is_err());
    }

    #[test]
    fn stable_request_key_is_scoped_to_command_and_discord_event() {
        assert_eq!(
            request_key("123:456", "research"),
            "newsletterbuddy:v1:123:456:research"
        );
        assert_ne!(
            request_key("123:456", "research"),
            request_key("123:456", "draft")
        );
    }

    #[test]
    fn same_discord_event_can_create_separate_research_and_draft_schedules() {
        let id = "123e4567-e89b-12d3-a456-426614174000";
        assert_ne!(
            request_key("123:456", &schedule_create_operation(id, 2, "research")),
            request_key("123:456", &schedule_create_operation(id, 2, "draft")),
        );
    }

    #[test]
    fn approval_and_release_request_keys_are_scoped_and_distinct() {
        let id = "123e4567-e89b-12d3-a456-426614174000";
        // Approving the same draft for email and sms are separate operations.
        assert_ne!(
            request_key("123:456", &format!("approve:{id}:2:email")),
            request_key("123:456", &format!("approve:{id}:2:sms")),
        );
        // Releasing an approval is distinct from approving a draft revision.
        assert_ne!(
            request_key("123:456", &format!("approve:{id}:2:email")),
            request_key("123:456", &format!("release:{id}:{id}")),
        );
        // A replay of the same trusted event yields a stable release key.
        assert_eq!(
            request_key("123:456", &format!("release:{id}:{id}")),
            request_key("123:456", &format!("release:{id}:{id}")),
        );
    }

    #[test]
    fn brief_payload_can_include_multiple_explicit_feed_urls() {
        let body = brief_body(
            "Find updates",
            "robotics",
            &[
                "https://a.example/rss".into(),
                "https://b.example/atom".into(),
            ],
            &["builder.bsky.social".into()],
            &[],
            false,
            Some(14),
            Some("exclude"),
        );
        assert_eq!(
            body["feedUrls"],
            json!(["https://a.example/rss", "https://b.example/atom"])
        );
        assert_eq!(body["freshnessDays"], 14);
        assert_eq!(body["undatedPolicy"], "exclude");
        assert_eq!(body["socialProfiles"], json!(["builder.bsky.social"]));
    }

    #[test]
    fn brief_payload_can_schedule_public_browser_pages_for_daily_research() {
        let body = brief_body(
            "Find events",
            "events",
            &[],
            &[],
            &["https://events.example/schedule".into()],
            false,
            None,
            None,
        );
        assert_eq!(
            body["browserUrls"],
            json!(["https://events.example/schedule"])
        );
    }

    #[test]
    fn brief_payload_can_opt_into_dynamic_page_browser_fallback() {
        let body = brief_body("Find events", "events", &[], &[], &[], true, None, None);
        assert_eq!(body["browserFallback"], true);
    }

    #[test]
    fn brief_payload_omits_unrequested_freshness_options() {
        let body = brief_body("Find updates", "robotics", &[], &[], &[], false, None, None);
        assert!(body.get("freshnessDays").is_none());
        assert!(body.get("undatedPolicy").is_none());
    }

    #[test]
    fn browser_task_payload_is_observe_only_and_bound_to_one_public_host() {
        let body = browser_task_body("https://events.example/founders?day=friday", 0, false, false).unwrap();
        assert_eq!(body["capability"], "research.browser");
        assert_eq!(
            body["task"]["startUrl"],
            "https://events.example/founders?day=friday"
        );
        assert_eq!(body["task"]["allowedHosts"], json!(["events.example"]));
        assert_eq!(body["task"]["steps"], json!([]));
        for url in [
            "http://events.example/founders",
            "https://127.0.0.1/private",
            "https://events.example/path?access_token=secret",
            "https://user:pass@events.example/",
        ] {
            assert!(browser_task_body(url, 0, false, false).is_err(), "{url} should be refused");
        }
    }

    #[test]
    fn browser_task_scrolls_feeds_and_accepts_search_urls() {
        let body = browser_task_body("https://www.linkedin.com/feed/", 3, false, false).unwrap();
        assert_eq!(
            body["task"]["steps"],
            json!([
                { "kind": "scroll", "deltaY": 2000 },
                { "kind": "scroll", "deltaY": 2000 },
                { "kind": "scroll", "deltaY": 2000 }
            ])
        );
        assert!(browser_task_body("https://www.linkedin.com/feed/", MAX_BROWSER_SCROLLS + 1, false, false).is_err());
        for url in [
            "https://www.linkedin.com/search/results/content/?keywords=seed%20round&sortBy=%22date_posted%22",
            "https://x.com/search?q=founder%20pricing&f=live",
        ] {
            assert!(browser_task_body(url, 0, false, false).is_ok(), "{url} should be accepted");
        }
        for url in [
            "https://events.example/?api_key=abc",
            "https://events.example/?code=abc",
            "https://events.example/?sessionid=abc",
        ] {
            assert!(browser_task_body(url, 0, false, false).is_err(), "{url} should be refused");
        }
    }

    #[test]
    fn require_chrome_adds_requirements_and_changes_request_key() {
        let id = "123e4567-e89b-12d3-a456-426614174000";
        let chrome = browser_task_body("https://events.example/calendar", 0, true, false).unwrap();
        let session = browser_task_body("https://events.example/calendar", 0, false, true).unwrap();
        let default = browser_task_body("https://events.example/calendar", 0, false, false).unwrap();

        assert_eq!(chrome["requirements"]["browser"], "google-chrome");
        assert!(chrome["requirements"].get("session").is_none());
        assert_eq!(session["requirements"]["session"], "existing");
        assert!(session["requirements"].get("browser").is_none());
        assert!(default.get("requirements").is_none());
        assert_ne!(
            browser_task_operation(id, id, "https://events.example/calendar", 0, true, false),
            browser_task_operation(id, id, "https://events.example/calendar", 0, false, false)
        );
        assert_ne!(
            browser_task_operation(id, id, "https://events.example/calendar", 0, false, true),
            browser_task_operation(id, id, "https://events.example/calendar", 0, false, false)
        );
    }

    #[test]
    fn needs_action_reasons_map_to_actionable_summaries() {
        let cases = [
            (json!({"status": "unavailable"}), "unavailable: no matching worker is available; try again when one is available"),
            (json!({"status": "needs_action", "reason": "login", "task": {"startUrl": "https://events.example/calendar"}}), "needs_action(login): sign in to events.example in the selected Chrome profile, then resume"),
            (json!({"status": "needs_action", "reason": "captcha"}), "needs_action(captcha): complete the CAPTCHA in the selected browser, then resume"),
            (json!({"status": "needs_action", "reason": "permission"}), "needs_action(permission): grant the required permission, then resume"),
            (json!({"status": "needs_action", "reason": "debugging_required"}), "needs_action(debugging_required): enable Chrome remote debugging, then resume"),
            (json!({"status": "needs_action", "reason": "approval_required"}), "needs_action(approval_required): approve the task, then resume"),
            (json!({"status": "session_unavailable"}), "session_unavailable: open the selected Chrome profile with the required signed-in session, then resume"),
            (json!({"status": "busy"}), "busy: wait for the worker to become available, then resume"),
            (json!({"status": "cleanup_required"}), "cleanup_required: complete the required cleanup, then resume"),
            (json!({"status": "needs_action", "reason": "network_reset"}), "needs_action(network_reset)"),
        ];

        for (task, expected) in cases {
            assert_eq!(task_outcome_summary(&task), expected);
        }
    }

    #[tokio::test]
    async fn unavailable_worker_is_reported_not_retried() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let responder = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0_u8; 1024];
            socket.read(&mut request).await.unwrap();
            socket.write_all(b"HTTP/1.1 202 Accepted\r\nContent-Type: application/json\r\nContent-Length: 24\r\nConnection: close\r\n\r\n{\"status\":\"unavailable\"}").await.unwrap();
        });
        let api = Api {
            base: validated_url(&format!("http://{address}")).unwrap(),
            token: "test-secret".into(),
            client: Client::new(),
            timeouts: (CONNECT_TIMEOUT, TOTAL_TIMEOUT),
        };

        let task = api.call(Method::GET, "v1/tasks/synthetic", None, None).await.unwrap();
        assert_eq!(
            task_outcome_summary(&task),
            "unavailable: no matching worker is available; try again when one is available"
        );
        responder.await.unwrap();
    }

    #[test]
    fn browser_task_read_summaries_preserve_json_outcomes() {
        let task = json!({"status": "busy"});
        assert_eq!(serde_json::to_string_pretty(&task).unwrap(), "{\n  \"status\": \"busy\"\n}");
        assert_eq!(
            task_outcome_summaries(&task),
            vec!["busy: wait for the worker to become available, then resume"]
        );
        let tasks = json!({"tasks": [{"status": "cleanup_required"}]});
        assert_eq!(
            task_outcome_summaries(&tasks),
            vec!["cleanup_required: complete the required cleanup, then resume"]
        );
    }

    #[test]
    fn browser_task_request_key_distinguishes_scroll_depth() {
        let id = "123e4567-e89b-12d3-a456-426614174000";
        assert_ne!(
            browser_task_operation(id, id, "https://www.linkedin.com/feed/", 0, false, false),
            browser_task_operation(id, id, "https://www.linkedin.com/feed/", 5, false, false)
        );
    }

    #[test]
    fn browser_task_request_key_is_stable_per_page_and_distinct_per_url() {
        let id = "123e4567-e89b-12d3-a456-426614174000";
        let first = browser_task_operation(id, id, "https://events.example/a", 0, false, false);
        assert_eq!(
            first,
            browser_task_operation(id, id, "https://events.example/a", 0, false, false)
        );
        assert_ne!(
            first,
            browser_task_operation(id, id, "https://events.example/b", 0, false, false)
        );
        assert!(request_key(&"1".repeat(100), &first).len() <= 200);
        assert!(!first.contains("events.example"));
    }

    #[test]
    fn trusted_request_id_accepts_discord_and_loop_occurrences_only() {
        assert!(trusted_request_id("123:456"));
        assert!(trusted_request_id("loop:abc-123:after:456"));
        assert!(!trusted_request_id("123:456; evil"));
        assert!(!trusted_request_id("loop:"));
        assert!(!trusted_request_id("person:123"));
        assert!(trusted_request_id("web:0190a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b:turn-1"));
        for bad in ["web:", "web:thread", "web:a:b:c", "web:a b:c", "web:a:"] {
            assert!(!trusted_request_id(bad), "{bad}");
        }
    }

    // #1288 — a Slack owner turn's audit ID (`slack:<team>:<event>`) is a
    // trusted request ID like a Discord `channel:message`; anything with
    // characters outside the Slack ID/ts alphabet is not.
    #[test]
    fn trusted_request_id_accepts_slack_owner_turns() {
        assert!(trusted_request_id(
            "slack:T00000001:D00000001:1700000000.000100"
        ));
        assert!(trusted_request_id(
            "slack:T00000001:mention:C00000001:1700000000.000100"
        ));
        assert!(!trusted_request_id("slack:"));
        assert!(!trusted_request_id("slack:T00000001:D0 1:1"));
        assert!(!trusted_request_id("slack:T00000001:D01:1;rm"));
        assert!(!trusted_request_id("slack:T00000001/../x"));
        assert!(!trusted_request_id(&format!("slack:{}", "A".repeat(100))));
    }

    #[test]
    fn feedback_payload_omits_absent_optional_fields() {
        let body = feedback_body(
            "123e4567-e89b-12d3-a456-426614174000",
            "not_useful",
            "off_topic",
            None,
            None,
        );
        assert_eq!(body["label"], "not_useful");
        assert!(body.get("note").is_none());
        assert!(body.get("supersedesEventId").is_none());
    }

    #[test]
    fn only_https_or_loopback_http_endpoints_are_allowed() {
        assert!(validated_url("https://newsletter.example").is_ok());
        assert!(validated_url("http://127.0.0.1:8787").is_ok());
        assert!(validated_url("http://[::1]:8787").is_ok());
        assert!(validated_url("http://newsletter.example").is_err());
        assert!(validated_url("http://10.0.0.3:8787").is_err());
    }

    #[tokio::test]
    async fn research_call_sends_bearer_token_and_idempotency_key_to_typed_path() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let responder = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut bytes = Vec::new();
            let mut buf = [0_u8; 1024];
            loop {
                let count = socket.read(&mut buf).await.unwrap();
                assert!(count > 0);
                bytes.extend_from_slice(&buf[..count]);
                if let Some(end) = bytes.windows(4).position(|part| part == b"\r\n\r\n") {
                    let headers = String::from_utf8_lossy(&bytes[..end]).to_ascii_lowercase();
                    let length: usize = headers
                        .lines()
                        .find_map(|line| line.strip_prefix("content-length: "))
                        .unwrap()
                        .parse()
                        .unwrap();
                    if bytes.len() >= end + 4 + length {
                        break;
                    }
                }
            }
            let request = String::from_utf8(bytes).unwrap().to_ascii_lowercase();
            assert!(request.starts_with(
                "post /v1/newsletters/123e4567-e89b-12d3-a456-426614174000/research-runs http/1.1"
            ));
            assert!(request.contains("authorization: bearer test-secret"));
            assert!(request.contains("idempotency-key: newsletterbuddy:v1:123:456:research"));
            assert!(request.contains("\"briefrevision\":2"));
            socket.write_all(b"HTTP/1.1 202 Accepted\r\nContent-Type: application/json\r\nContent-Length: 19\r\nConnection: close\r\n\r\n{\"status\":\"queued\"}").await.unwrap();
        });
        let api = Api {
            base: validated_url(&format!("http://{address}")).unwrap(),
            token: "test-secret".into(),
            client: Client::new(),
            timeouts: (CONNECT_TIMEOUT, TOTAL_TIMEOUT),
        };
        let value = api
            .call(
                Method::POST,
                "v1/newsletters/123e4567-e89b-12d3-a456-426614174000/research-runs",
                Some(json!({"briefRevision": 2})),
                Some(&request_key("123:456", "research")),
            )
            .await
            .unwrap();
        assert_eq!(value["status"], "queued");
        responder.await.unwrap();
    }

    #[test]
    fn draft_proposal_rejects_uncited_or_malformed_items() {
        let cases = [
            (
                r#"{"subject":"Weekly","intro":"Updates"}"#,
                "items",
            ),
            (
                r#"{"subject":"Weekly","intro":"Updates","items":[]}"#,
                "items",
            ),
            (
                r#"{"subject":"Weekly","intro":"Updates","items":[{"headline":"One","summary":"Summary"}]}"#,
                "proposal item 0 has no evidenceIds",
            ),
            (
                r#"{"subject":"Weekly","intro":"Updates","items":[{"headline":"One","summary":"Summary","evidenceIds":[]}]}"#,
                "proposal item 0 has no evidenceIds",
            ),
            (
                r#"{"subject":"Weekly","intro":"Updates","items":[{"headline":"One","summary":"Summary","evidenceIds":["123e4567-e89b-12d3-a456-426614174000"]},{"headline":"Two","summary":"Summary"}]}"#,
                "proposal item 1 has no evidenceIds",
            ),
            (
                r#"{"subject":"Weekly","intro":"Updates","items":[{"headline":"One","summary":"Summary","evidenceIds":["not-a-uuid"]}]}"#,
                "proposal item 0 has invalid evidenceIds",
            ),
            (
                r#"{"intro":"Updates","items":[{"headline":"One","summary":"Summary","evidenceIds":["123e4567-e89b-12d3-a456-426614174000"]}]}"#,
                "subject",
            ),
            (
                r#"{"subject":"Weekly","items":[{"headline":"One","summary":"Summary","evidenceIds":["123e4567-e89b-12d3-a456-426614174000"]}]}"#,
                "intro",
            ),
            (
                r#"{"subject":"Weekly","intro":"Updates","items":[{"summary":"Summary","evidenceIds":["123e4567-e89b-12d3-a456-426614174000"]}]}"#,
                "proposal item 0 has no headline",
            ),
            (
                r#"{"subject":"Weekly","intro":"Updates","items":[{"headline":"","summary":"Summary","evidenceIds":["123e4567-e89b-12d3-a456-426614174000"]}]}"#,
                "proposal item 0 has no headline",
            ),
            (
                r#"{"subject":"Weekly","intro":"Updates","items":[{"headline":"One","evidenceIds":["123e4567-e89b-12d3-a456-426614174000"]}]}"#,
                "proposal item 0 has no summary",
            ),
            (
                r#"{"subject":"Weekly","intro":"Updates","items":[{"headline":"One","summary":"","evidenceIds":["123e4567-e89b-12d3-a456-426614174000"]}]}"#,
                "proposal item 0 has no summary",
            ),
        ];

        for (raw, expected) in cases {
            assert!(
                validated_proposal(raw).unwrap_err().to_string().contains(expected),
                "{raw}"
            );
        }
        assert!(
            validated_proposal(&"x".repeat(65_537))
                .unwrap_err()
                .to_string()
                .contains("too large")
        );
    }

    #[test]
    fn draft_proposal_with_every_item_cited_passes_unchanged() {
        let raw = r#"{
            "subject":"Weekly",
            "intro":"Updates",
            "items":[
                {"headline":"One","summary":"First summary","evidenceIds":["123e4567-e89b-12d3-a456-426614174000"]},
                {"headline":"Two","summary":"Second summary","evidenceIds":["123e4567-e89b-12d3-a456-426614174001"]}
            ]
        }"#;

        assert_eq!(validated_proposal(raw).unwrap(), serde_json::from_str::<Value>(raw).unwrap());
    }

    #[test]
    fn worker_payload_cookies_and_debugger_urls_are_redacted() {
        let mut payload = json!({
            "cookie": "cookie-value",
            "nested": {
                "COOKIES": ["cookie-value"],
                "set-cookie": "cookie-value",
                "webSocketDebuggerUrl": "ws://127.0.0.1:9222/devtools/browser/x",
                "devtoolsActivePort": "9222",
                "debuggerUrl": "wss://127.0.0.1:9222/devtools/browser/x",
                "userDataDir": "profile-directory",
                "profilePath": "profile-directory",
                "urls": [
                    "ws://127.0.0.1:9222/devtools/page/x",
                    "wss://127.0.0.1:9222/devtools/page/x",
                    "http://127.0.0.1:9222/json"
                ],
                "tasks": [{"COOKIE": "cookie-value", "endpoint": "ws://127.0.0.1:9222/devtools/page/x"}]
            }
        });

        redact_worker_payload(&mut payload);

        assert!(payload.get("cookie").is_none());
        let nested = &payload["nested"];
        for key in [
            "COOKIES",
            "set-cookie",
            "webSocketDebuggerUrl",
            "devtoolsActivePort",
            "debuggerUrl",
            "userDataDir",
            "profilePath",
        ] {
            assert!(nested.get(key).is_none(), "{key} was not redacted");
        }
        assert_eq!(
            nested["urls"],
            json!(["[redacted]", "[redacted]", "[redacted]"])
        );
        assert_eq!(
            nested["tasks"],
            json!([{"endpoint": "[redacted]"}])
        );
    }

    #[test]
    fn session_identity_is_opaque_sessionref() {
        let mut payload = json!({"session": {"id": "session-value", "status": "active"}});

        redact_worker_payload(&mut payload);

        let session = &payload["session"];
        assert!(session.get("id").is_none());
        let session_ref = session["sessionRef"].as_str().unwrap();
        assert_eq!(session_ref.len(), 12);
        assert_eq!(
            session_ref,
            &format!("{:x}", Sha256::digest(b"session-value"))[..12]
        );
        assert!(session_ref.chars().all(|character| character.is_ascii_hexdigit()));
        assert_eq!(session["status"], "active");
    }

    #[test]
    fn unrelated_fields_pass_through_unchanged() {
        let mut payload = json!({
            "status": "complete",
            "url": "https://events.example/results",
            "nested": {"count": 2, "enabled": true},
            "items": ["one", {"name": "two"}]
        });
        let expected = payload.clone();

        redact_worker_payload(&mut payload);

        assert_eq!(payload, expected);
    }
}
