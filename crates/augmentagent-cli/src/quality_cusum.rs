//! Offline, aggregate-only predictive Bernoulli CUSUM.
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use anyhow::{ensure, Context, Result};
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
const MAX_BYTES: u64 = 16 * 1024 * 1024;
const MAX_RECORDS: usize = 100_000;
const STREAMS: [Stream; 6] = [Stream::DraftApproved, Stream::DraftRevised,
    Stream::DraftSkipped, Stream::TriageFlag, Stream::Fallback, Stream::ChannelCompletion];
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, clap::Args)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[arg(long, default_value_t = 168)]
    pub baseline_hours: usize,
    #[arg(long, default_value_t = 24)]
    pub predictor_hours: usize,
    #[arg(long, default_value_t = 10.0)]
    pub threshold: f64,
    #[arg(long, default_value_t = 2160)]
    pub retention_hours: usize,
    #[arg(long, default_value_t = 100)]
    pub min_exposure: u64,
    #[arg(long, default_value_t = 30)]
    pub target_days: u32,
}
impl Config {
    fn validate(&self) -> Result<()> {
        ensure!(self.baseline_hours > 0 && self.baseline_hours <= 8760, "invalid baseline window");
        ensure!(self.predictor_hours > 0 && self.predictor_hours <= 8760, "invalid predictor window");
        ensure!(self.retention_hours >= self.baseline_hours + self.predictor_hours
            && self.retention_hours <= 8760, "invalid retention window");
        ensure!(self.threshold.is_finite() && self.threshold > 0.0, "invalid threshold");
        ensure!(self.min_exposure > 0 && self.min_exposure <= 1_000_000_000, "invalid minimum exposure");
        ensure!(self.target_days > 0 && self.target_days <= 36500, "invalid target interval");
        Ok(())
    }
}
#[derive(Debug, clap::Subcommand)]
pub enum Op {
    /// Replay validated local aggregate JSONL; no collection or delivery.
    Replay {
        #[arg(long)]
        input: PathBuf,
        #[arg(long)]
        state: PathBuf,
        /// Explicit replay cutoff; only fully closed UTC hours are accepted.
        #[arg(long)]
        cutoff: DateTime<Utc>,
        #[arg(long)]
        deployments: Option<PathBuf>,
        #[arg(long)]
        incidents: Option<PathBuf>,
        /// Clear local alarm latches without changing the baseline or replay cursor.
        #[arg(long)]
        reset_alarms: bool,
        #[command(flatten)]
        config: Config,
    },
}
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Stream {
    DraftApproved, DraftRevised, DraftSkipped, TriageFlag, Fallback, ChannelCompletion,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Coverage { Complete, Missing, Stale, Malformed, Incomplete }
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Bucket {
    pub stream: Stream,
    pub hour: DateTime<Utc>,
    pub successes: u64,
    pub trials: u64,
    pub coverage: Coverage,
}
impl Bucket {
    fn validate(&self, cutoff: DateTime<Utc>) -> Result<()> {
        ensure!((0..=253402300799).contains(&self.hour.timestamp()), "invalid bucket date");
        ensure!(self.hour.timestamp().rem_euclid(3600) == 0
            && self.hour.timestamp_subsec_nanos() == 0, "bucket is not a UTC hour");
        ensure!(self.hour.checked_add_signed(Duration::hours(1)).is_some_and(|end| end <= cutoff), "future or open bucket");
        ensure!(self.successes <= self.trials && self.trials <= 1_000_000_000, "invalid aggregate counts");
        Ok(())
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Deploy {
    pub hour: DateTime<Utc>,
    pub sha: String,
    pub verified: bool,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IncidentKind { ReasonerGateFreeze, DeployPinnedPeriod, RunResourcesLatch }
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Incident {
    pub kind: IncidentKind,
    pub start: DateTime<Utc>,
    pub end: DateTime<Utc>,
    pub noticed: Option<DateTime<Utc>>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Estimate {
    successes: u64,
    trials: u64,
    probability: f64,
}
fn estimate(buckets: &[Bucket], hours: usize, minimum: u64) -> Option<Estimate> {
    if buckets.len() < hours { return None; }
    let window = &buckets[buckets.len() - hours..];
    if window.iter().any(|b| b.coverage != Coverage::Complete || b.trials == 0)
        || window.windows(2).any(|w| w[1].hour - w[0].hour != Duration::hours(1)) {
        return None;
    }
    let successes = window.iter().map(|b| b.successes).sum::<u64>();
    let trials = window.iter().map(|b| b.trials).sum::<u64>();
    if trials < minimum { return None; }
    Some(Estimate { successes, trials,
        probability: ((successes as f64 + 0.5) / (trials as f64 + 1.0)).clamp(1e-9, 1.0 - 1e-9) })
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Alarm {
    pub id: String,
    pub hour: DateTime<Utc>,
    pub direction: String,
    pub deploy_sha: Option<String>,
    pub delivery: String,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StreamState {
    pub history: Vec<Bucket>,
    pub baseline: Option<Estimate>,
    pub predictor: Option<Estimate>,
    pub up: f64,
    pub down: f64,
    pub cursor: Option<DateTime<Utc>>,
    recovery_hour: Option<DateTime<Utc>>,
    pub coverage: Coverage,
    pub status: String,
    pub alarm: Option<Alarm>,
    pub episodes: u64,
}
impl StreamState {
    fn new() -> Self {
        Self { history: Vec::new(), baseline: None, predictor: None, up: 0.0, down: 0.0,
            cursor: None, recovery_hour: None, coverage: Coverage::Missing, status: "warm_up".into(),
            alarm: None, episodes: 0 }
    }
    fn suspend(&mut self) {
        self.up = 0.0;
        self.down = 0.0;
        self.predictor = None;
        self.status = "suspended".into();
    }
    fn score(&mut self, b: &Bucket, config: &Config, deploys: &[Deploy]) {
        let contiguous = self.cursor.is_none_or(|last| b.hour - last == Duration::hours(1));
        if !contiguous {
            self.suspend();
            self.recovery_hour = Some(self.recovery_hour.map_or(b.hour, |old| old.max(b.hour)));
        }
        self.coverage = b.coverage;
        if b.stream == Stream::ChannelCompletion {
            self.status = "unsupported".into();
        } else if b.coverage != Coverage::Complete || b.trials == 0 {
            self.suspend();
            self.recovery_hour = Some(self.recovery_hour.map_or(b.hour + Duration::hours(1),
                |old| old.max(b.hour + Duration::hours(1))));
        } else {
            let eligible: Vec<_> = self.history.iter().filter(|h| self.recovery_hour.is_none_or(|floor| h.hour >= floor)).cloned().collect();
            let preceding = self.cursor.is_some_and(|last| b.hour - last == Duration::hours(1));
            if self.baseline.is_none() && preceding {
                self.baseline = estimate(&eligible, config.baseline_hours, config.min_exposure);
            }
            self.predictor = if preceding {
                estimate(&eligible, config.predictor_hours, config.min_exposure)
            } else { None };
            if let (Some(base), Some(pred)) = (&self.baseline, &self.predictor) {
                let p = base.probability;
                let q = pred.probability;
                let likelihood = |alternative: f64| {
                    b.successes as f64 * (alternative / p).ln()
                        + (b.trials - b.successes) as f64 * ((1.0 - alternative) / (1.0 - p)).ln()
                };
                self.up = (self.up + likelihood(q.max(p))).max(0.0);
                self.down = (self.down + likelihood(q.min(p))).max(0.0);
                self.status = "monitoring".into();
                if self.alarm.is_none() && self.up.max(self.down) >= config.threshold {
                    self.episodes += 1;
                    self.alarm = Some(Alarm {
                        id: format!("{:?}-{}", b.stream, self.episodes),
                        hour: b.hour,
                        direction: if self.up >= self.down { "up" } else { "down" }.into(),
                        deploy_sha: deploys.iter().filter(|d| d.verified && d.hour <= b.hour)
                            .max_by_key(|d| d.hour).map(|d| d.sha.clone()),
                        delivery: "disabled".into(),
                    });
                }
            } else {
                self.status = "warm_up".into();
            }
        }
        self.cursor = Some(b.hour);
        self.history.push(b.clone());
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct State {
    version: u32,
    pub config: Config,
    pub streams: BTreeMap<Stream, StreamState>,
    cutoff: Option<DateTime<Utc>>,
    deployments: Vec<Deploy>,
    incidents: Vec<Incident>,
}
impl State {
    pub fn new(config: Config) -> Result<Self> {
        config.validate()?;
        Ok(Self { version: 1, config, streams: STREAMS.into_iter()
            .map(|s| (s, StreamState::new())).collect(), cutoff: None,
            deployments: Vec::new(), incidents: Vec::new() })
    }
    pub fn replay(&mut self, buckets: &[Bucket], cutoff: DateTime<Utc>, deploys: &[Deploy], incidents: &[Incident]) -> Result<()> {
        ensure!((0..=253402300799).contains(&cutoff.timestamp()), "invalid replay cutoff");
        ensure!(buckets.len() <= MAX_RECORDS, "too many aggregate records");
        ensure!(self.cutoff.is_none_or(|old| cutoff >= old), "replay cutoff moved backwards");
        let mut seen = BTreeSet::new();
        let mut last = None;
        for b in buckets {
            b.validate(cutoff)?;
            ensure!(last.is_none_or(|h| b.hour >= h), "records must be chronological");
            ensure!(seen.insert((b.hour, b.stream)), "duplicate stream hour");
            last = Some(b.hour);
            if let Some(previous) = self.streams[&b.stream].history.iter().find(|h| h.hour == b.hour) {
                ensure!(previous == b, "conflicting replay record");
            }
        }
        validate_metadata(deploys, incidents)?;
        let mut next = self.clone();
        for d in deploys {
            if let Some(old) = next.deployments.iter().find(|old| old.hour == d.hour) {
                ensure!(old.sha == d.sha && old.verified == d.verified, "conflicting deployment");
            } else { next.deployments.push(d.clone()); }
        }
        if !incidents.is_empty() { next.incidents = incidents.to_vec(); }
        ensure!(next.deployments.len() <= 10000, "too many deployments");
        for b in buckets {
            let stream = next.streams.get_mut(&b.stream).expect("fixed stream set");
            if stream.cursor.is_some_and(|cursor| b.hour <= cursor) { continue; }
            stream.score(b, &next.config, &next.deployments);
            let oldest = b.hour - Duration::hours(next.config.retention_hours as i64 - 1);
            stream.history.retain(|h| h.hour >= oldest);
        }
        let oldest = cutoff - Duration::hours(next.config.retention_hours as i64);
        for (kind, stream) in &mut next.streams {
            stream.history.retain(|h| h.hour >= oldest);
            if stream.cursor.is_none_or(|hour| cutoff - hour >= Duration::hours(2)) {
                stream.coverage = Coverage::Missing;
                stream.suspend();
                stream.recovery_hour = Some(cutoff);
            }
            if *kind == Stream::ChannelCompletion {
                stream.status = "unsupported".into();
            }
        }
        next.cutoff = Some(cutoff);
        *self = next;
        Ok(())
    }
    pub fn load(path: &Path, config: &Config) -> Result<Self> {
        let state: Self = serde_json::from_str(&read_bounded(path)?)
            .map_err(|_| anyhow::anyhow!("corrupt state: status unknown; deliberate recovery required"))?;
        ensure!(state.version == 1 && &state.config == config, "incompatible state: status unknown; use original configuration or a new state file");
        config.validate()?;
        ensure!(state.streams.len() == STREAMS.len() && STREAMS.iter().all(|s| state.streams.contains_key(s)),
            "invalid state stream set; status unknown");
        validate_metadata(&state.deployments, &state.incidents)?;
        for (kind, stream) in &state.streams {
            ensure!(stream.up.is_finite() && stream.down.is_finite() && stream.up >= 0.0
                && stream.down >= 0.0 && stream.history.len() <= config.retention_hours, "invalid scoring state");
            ensure!(["warm_up", "monitoring", "suspended", "unsupported"].contains(&stream.status.as_str()),
                "invalid status; state unknown");
            for estimate in [&stream.baseline, &stream.predictor].into_iter().flatten() {
                ensure!(estimate.trials > 0 && estimate.successes <= estimate.trials
                    && estimate.probability.is_finite() && estimate.probability > 0.0
                    && estimate.probability < 1.0, "invalid probability state");
            }
            ensure!(stream.history.windows(2).all(|w| w[0].hour < w[1].hour), "invalid history order");
            for b in &stream.history {
                ensure!(b.stream == *kind, "invalid history stream");
                b.validate(state.cutoff.context("missing state cutoff")?)?;
                ensure!(stream.cursor.is_some_and(|cursor| b.hour <= cursor), "invalid cursor");
            }
            if let Some(alarm) = &stream.alarm {
                ensure!(alarm.id == format!("{:?}-{}", kind, stream.episodes)
                    && ["up", "down"].contains(&alarm.direction.as_str())
                    && alarm.deploy_sha.as_ref().is_none_or(|sha| (sha.len() == 40 || sha.len() == 64)
                        && sha.bytes().all(|b| b.is_ascii_hexdigit())), "invalid alarm annotation");
                ensure!(alarm.delivery == "disabled" && stream.episodes > 0
                    && stream.cursor.is_some_and(|cursor| alarm.hour <= cursor), "invalid alarm state");
            }
        }
        Ok(state)
    }
    pub fn save(&self, path: &Path) -> Result<()> { let _lock = Lock::acquire(path)?; self.save_locked(path) }
    fn save_locked(&self, path: &Path) -> Result<()> {
        let temp = path.with_extension("tmp");
        let mut file = OpenOptions::new().write(true).create_new(true).open(&temp)
            .context("create atomic state temporary file; deliberate recovery required if stale")?;
        let result = (|| -> Result<()> {
            serde_json::to_writer(&mut file, self)?;
            file.write_all(b"\n")?;
            file.sync_all()?;
            fs::rename(&temp, path)?;
            Ok(())
        })();
        if result.is_err() { let _ = fs::remove_file(&temp); }
        result
    }
    pub fn report(&self, incidents: &[Incident]) -> serde_json::Value {
        let incidents = if incidents.is_empty() { &self.incidents } else { incidents };
        let alarms: Vec<_> = self.streams.values().filter_map(|s| s.alarm.as_ref()).collect();
        let backtests: Vec<_> = [IncidentKind::ReasonerGateFreeze, IncidentKind::DeployPinnedPeriod,
            IncidentKind::RunResourcesLatch].into_iter().map(|kind| {
            let windows: Vec<_> = incidents.iter().filter(|i| i.kind == kind).map(|i| {
                let detected = alarms.iter().filter(|a| a.hour >= i.start && a.hour <= i.end)
                    .map(|a| a.hour).min();
                let available = self.streams.iter().filter(|(k, _)| **k != Stream::ChannelCompletion)
                    .any(|(_, s)| s.history.iter().any(|b| b.hour >= i.start && b.hour <= i.end));
                let coverage: BTreeMap<_, _> = self.streams.iter().map(|(kind, stream)| {
                    let observed = stream.history.iter().filter(|b| b.hour >= i.start && b.hour <= i.end);
                    (*kind, serde_json::json!({
                        "complete_hours": observed.clone().filter(|b| b.coverage == Coverage::Complete).count(),
                        "observed_hours": observed.count(),
                        "expected_hours": (i.end - i.start).num_hours() + 1
                    }))
                }).collect();
                serde_json::json!({"coverage": coverage, "start": i.start, "end": i.end, "noticed": i.noticed,
                    "evidence": if available { "partial_aggregate_evidence" } else { "unavailable" },
                    "detected": detected, "delay_seconds": detected.map(|d| (d-i.start).num_seconds()),
                    "noticed_delay_seconds": i.noticed.map(|d| (d-i.start).num_seconds())})
            }).collect();
            serde_json::json!({"incident": kind, "status": if windows.is_empty() {
                "pending_evidence" } else { "supplied_windows" }, "windows": windows})
        }).collect();
        let outside: Vec<_> = alarms.iter().filter(|a| !incidents.iter()
            .any(|i| a.hour >= i.start && a.hour <= i.end)).map(|a| &a.id).collect();
        serde_json::json!({"version": self.version, "delivery": "disabled", "cutoff": self.cutoff,
            "config": self.config, "false_alarm_interval": "unqualified_target",
            "deploy_attribution": "correlation_only", "streams": self.streams,
            "incident_reports": backtests, "alarms_outside_incident_windows": outside})
    }
}
fn validate_metadata(deploys: &[Deploy], incidents: &[Incident]) -> Result<()> {
    ensure!(deploys.len() <= 10000 && incidents.len() <= 1000, "metadata limit exceeded");
    let mut seen = BTreeSet::new();
    for d in deploys {
        ensure!((d.sha.len() == 40 || d.sha.len() == 64) && d.sha.bytes().all(|b| b.is_ascii_hexdigit()),
            "deployment SHA must be hexadecimal");
        ensure!(seen.insert(d.hour), "duplicate deployment timestamp");
    }
    for i in incidents {
        ensure!(i.start <= i.end && i.noticed.is_none_or(|n| n >= i.start), "invalid incident timing");
    }
    Ok(())
}
pub fn parse_buckets(text: &str) -> Result<Vec<Bucket>> {
    ensure!(text.len() as u64 <= MAX_BYTES, "aggregate input too large");
    let mut buckets = Vec::new();
    for (index, line) in text.lines().enumerate() {
        ensure!(index < MAX_RECORDS, "too many aggregate records");
        buckets.push(serde_json::from_str(line).map_err(|_| anyhow::anyhow!("invalid aggregate record {}", index + 1))?);
    }
    Ok(buckets)
}
fn read_bounded(path: &Path) -> Result<String> {
    let mut text = String::new();
    fs::File::open(path)?.take(MAX_BYTES + 1).read_to_string(&mut text)?;
    ensure!(text.len() as u64 <= MAX_BYTES, "input size limit exceeded");
    Ok(text)
}
struct Lock(PathBuf);
impl Lock {
    fn acquire(path: &Path) -> Result<Self> {
        let lock = path.with_extension("lock");
        OpenOptions::new().write(true).create_new(true).open(&lock)
            .context("state is locked; do not remove lock while another replay is running")?;
        Ok(Self(lock))
    }
}
impl Drop for Lock {
    fn drop(&mut self) { let _ = fs::remove_file(&self.0); }
}
pub fn run(op: &Op) -> Result<()> {
    let Op::Replay { input, state, cutoff, deployments, incidents, reset_alarms, config } = op;
    config.validate()?;
    ensure!(input != state && deployments.as_ref() != Some(state) && incidents.as_ref() != Some(state),
        "state must be separate from input files");
    let buckets = parse_buckets(&read_bounded(input)?)?;
    let deploys: Vec<Deploy> = deployments.as_ref().map(|p| -> Result<_> {
        Ok(serde_json::from_str(&read_bounded(p)?).map_err(|_| anyhow::anyhow!("invalid metadata JSON"))?)
    }).transpose()?.unwrap_or_default();
    let incidents: Vec<Incident> = incidents.as_ref().map(|p| -> Result<_> {
        Ok(serde_json::from_str(&read_bounded(p)?).map_err(|_| anyhow::anyhow!("invalid metadata JSON"))?)
    }).transpose()?.unwrap_or_default();
    let _lock = Lock::acquire(state)?;
    let mut engine = match fs::metadata(state) {
        Ok(_) => State::load(state, config)?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => State::new(config.clone())?,
        Err(e) => return Err(e.into()),
    };
    if *reset_alarms {
        for stream in engine.streams.values_mut() {
            stream.alarm = None;
            stream.up = 0.0;
            stream.down = 0.0;
        }
    }
    engine.replay(&buckets, *cutoff, &deploys, &incidents)?;
    engine.save_locked(state)?;
    serde_json::to_writer(std::io::stdout().lock(), &engine.report(&[]))?;
    println!();
    Ok(())
}
