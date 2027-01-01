//! Local, shadow-only contextual bandit. Teacher verdicts are the labels;
//! qualification reports agreement, not independently established correctness.
use augmentagent_store::rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use crate::triage_prefilter::{is_spot_check, Assessment};
pub const ENV_MODE: &str = "AUGMENTAGENT_TRIAGE_ROUTER";
pub fn shadow_enabled(mode: Option<&str>, provider: &str) -> bool {
    mode == Some("shadow") && provider == "local"
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    pub call_cost: f64,
    pub exploration_pct: u8,
    pub min_samples: usize,
    pub window: usize,
    pub target_skip_rate: f64,
}
impl Default for Config {
    fn default() -> Self {
        Self { call_cost: 0.1, exploration_pct: 10, min_samples: 100, window: 2000, target_skip_rate: 0.2 }
    }
}
impl Config {
    pub fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.call_cost.is_finite() && self.call_cost > 0.0 && self.call_cost < 1.0
                && self.target_skip_rate.is_finite()
                && (0.0..=1.0).contains(&self.target_skip_rate)
                && (1..=100).contains(&self.exploration_pct)
                && self.min_samples > 0 && self.window >= self.min_samples,
            "invalid triage router configuration"
        );
        Ok(())
    }
    pub fn from_env() -> anyhow::Result<Self> {
        let mut cfg = Self::default();
        if let Ok(raw) = std::env::var("AUGMENTAGENT_TRIAGE_ROUTER_COST") { cfg.call_cost = raw.parse()?; }
        if let Ok(raw) = std::env::var("AUGMENTAGENT_TRIAGE_ROUTER_EXPLORE_PCT") { cfg.exploration_pct = raw.parse()?; }
        if let Ok(raw) = std::env::var("AUGMENTAGENT_TRIAGE_ROUTER_MIN_SAMPLES") { cfg.min_samples = raw.parse()?; }
        if let Ok(raw) = std::env::var("AUGMENTAGENT_TRIAGE_ROUTER_WINDOW") { cfg.window = raw.parse()?; }
        if let Ok(raw) = std::env::var("AUGMENTAGENT_TRIAGE_ROUTER_TARGET_SKIP_RATE") { cfg.target_skip_rate = raw.parse()?; }
        cfg.validate()?;
        Ok(cfg)
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Context {
    pub sender_tier: String,
    pub thread_state: String,
    pub channel: String,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Plan {
    pub context_key: String,
    pub candidate: bool,
    pub samples: usize,
    pub lower_agreement: f64,
    pub accept_cheap: bool,
    pub explore: bool,
    pub would_skip: bool,
}
fn ensure_tables(c: &Connection) -> anyhow::Result<()> {
    c.execute_batch(
        "CREATE TABLE IF NOT EXISTS triage_router_observations (
             message_id TEXT PRIMARY KEY, context_key TEXT NOT NULL, candidate INTEGER NOT NULL,
             samples INTEGER NOT NULL, lower_agreement REAL NOT NULL, explored INTEGER NOT NULL,
             would_skip INTEGER NOT NULL, teacher_label TEXT NOT NULL, call_cost REAL NOT NULL
         );
         CREATE INDEX IF NOT EXISTS idx_triage_router_context
             ON triage_router_observations(context_key);",
    )?;
    Ok(())
}
/// The cheap arm's reward is agreement (0 or 1); the teacher arm's reward
/// is 1 - call_cost. A conservative estimate and a bounded recent window
/// make cold contexts abstain and let contexts recover after drift.
pub fn decide(c: &Connection, context: &Context, a: &Assessment, message_id: &str, cfg: &Config) -> anyhow::Result<Plan> {
    cfg.validate()?;
    ensure_tables(c)?;
    let context_key = serde_json::to_string(&(
        context, a.unanimous_skip, (a.top_sim * 20.0).round() as i32, (a.margin * 10.0).round() as i32,
    ))?;
    let mut stmt = c.prepare(
        "SELECT teacher_label FROM triage_router_observations
         WHERE context_key = ?1 AND candidate = 1 ORDER BY rowid DESC LIMIT ?2",
    )?;
    let labels = stmt
        .query_map(params![context_key, cfg.window as i64], |r| r.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    let samples = labels.len();
    let agreed = labels.iter().filter(|s| s.as_str() == "skip").count();
    let lower_agreement = if agreed != samples {
        0.0
    } else {
        ((agreed + 1) as f64 / (samples + 2) as f64 - 1.0 / ((samples + 2) as f64).sqrt()).max(0.0)
    };
    let candidate = a.decided && a.top_sim.is_finite() && a.margin.is_finite()
        && context.sender_tier != "priority";
    // Only skip is available locally, so every non-skip teacher label is
    // protected, including future decision categories.
    let accept_cheap = candidate
        && samples >= cfg.min_samples
        && agreed == samples
        && lower_agreement > 1.0 - cfg.call_cost;
    let explore = is_spot_check(message_id, cfg.exploration_pct);
    Ok(Plan {
        context_key, candidate, samples, lower_agreement, accept_cheap, explore,
        would_skip: accept_cheap && !explore,
    })
}
/// Idempotent across retries. No logits, message text or sender identifiers
/// are needed to update the router.
pub fn observe(c: &Connection, message_id: &str, plan: &Plan, teacher_label: &str, cfg: &Config) -> anyhow::Result<()> {
    cfg.validate()?;
    ensure_tables(c)?;
    c.execute(
        "INSERT OR IGNORE INTO triage_router_observations
         (message_id, context_key, candidate, samples, lower_agreement, explored,
          would_skip, teacher_label, call_cost)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![
            message_id, plan.context_key, plan.candidate, plan.samples as i64,
            plan.lower_agreement, plan.explore, plan.would_skip, teacher_label, cfg.call_cost,
        ],
    )?;
    Ok(())
}
#[derive(Debug, Clone, Serialize)]
pub struct CurvePoint {
    pub call_cost: f64,
    pub skip_rate: f64,
    pub agreement: f64,
    pub projected_cost: f64,
    pub flag_misses: usize,
    pub reply_misses: usize,
}
#[derive(Debug, Clone, Serialize)]
pub struct Report {
    pub observations: usize,
    pub skip_rate: f64,
    pub agreement: f64,
    pub observed_cost: f64,
    pub projected_cost: f64,
    pub flag_misses: usize,
    pub reply_misses: usize,
    pub flag_examples: usize,
    pub reply_examples: usize,
    pub qualified: bool,
    pub curve: Vec<CurvePoint>,
}
/// Prequential shadow evaluation: each stored decision predates its teacher
/// label. This never authorizes serving skips, even when the target is met.
pub fn report(c: &Connection, cfg: &Config) -> anyhow::Result<Report> {
    cfg.validate()?;
    ensure_tables(c)?;
    let mut stmt = c.prepare(
        "SELECT candidate, samples, lower_agreement, explored, would_skip, teacher_label, call_cost
         FROM triage_router_observations ORDER BY rowid",
    )?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, bool>(0)?, r.get::<_, usize>(1)?, r.get::<_, f64>(2)?,
                r.get::<_, bool>(3)?, r.get::<_, bool>(4)?, r.get::<_, String>(5)?, r.get::<_, f64>(6)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let observations = rows.len();
    let summarize = |cost: f64, actual: bool| {
        let skipped = rows.iter().filter(|r| {
            if actual { r.4 } else { r.0 && r.1 >= cfg.min_samples && !r.3 && r.2 > 1.0 - cost }
        }).collect::<Vec<_>>();
        let misses = skipped.iter().filter(|r| r.5 != "skip").count();
        CurvePoint {
            call_cost: cost,
            skip_rate: skipped.len() as f64 / observations.max(1) as f64,
            agreement: 1.0 - misses as f64 / skipped.len().max(1) as f64,
            projected_cost: if actual {
                rows.iter().filter(|r| !r.4).map(|r| r.6).sum()
            } else {
                (observations - skipped.len()) as f64 * cost
            },
            flag_misses: skipped.iter().filter(|r| r.5 == "flag").count(),
            reply_misses: skipped.iter().filter(|r| r.5 == "reply").count(),
        }
    };
    let point = summarize(cfg.call_cost, true);
    let flag_examples = rows.iter().filter(|r| r.5 == "flag").count();
    let reply_examples = rows.iter().filter(|r| r.5 == "reply").count();
    Ok(Report {
        observations, skip_rate: point.skip_rate, agreement: point.agreement,
        observed_cost: rows.iter().map(|r| r.6).sum(),
        projected_cost: point.projected_cost,
        flag_misses: point.flag_misses,
        reply_misses: point.reply_misses,
        flag_examples, reply_examples,
        qualified: observations >= cfg.min_samples
            && flag_examples > 0 && reply_examples > 0 && point.skip_rate > 0.0
            && point.skip_rate >= cfg.target_skip_rate && point.agreement == 1.0,
        curve: [0.02, 0.05, 0.1, cfg.call_cost].into_iter()
            .map(|cost| summarize(cost, false)).collect(),
    })
}
