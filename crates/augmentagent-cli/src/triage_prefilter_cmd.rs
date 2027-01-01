//! `augmentagent triage-prefilter …` and the adapter that plugs the
//! embeddings-backed pre-filter (#1127) into the email channel.

use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use async_trait::async_trait;
use augmentagent_channel_core::decision::DecisionKind;
use augmentagent_channel_email::prefilter::{PrefilterDecision, PrefilterVerdict, TriagePrefilter};
use augmentagent_embeddings::triage_prefilter::{self as tp, Prefilter, Thresholds};
use augmentagent_embeddings::triage_router as router;
use augmentagent_embeddings::{active_model_id, build_embedder, prepare, Embedder};
use augmentagent_store::{Email, Store};
use serde_json::json;
use tracing::{info, warn};

#[derive(clap::Subcommand)]
pub enum Op {
    /// Offline calibration on the reasoner's own past decisions: time-ordered
    /// split, agreement and coverage per threshold, recommended operating
    /// point. Uses stored vectors only (run `embeddings backfill` first).
    Calibrate {
        #[arg(long, default_value_t = 8)]
        k: usize,
        /// Share of the (oldest) labelled rows used as neighbours.
        #[arg(long, default_value_t = 0.8)]
        train_share: f32,
        /// Highest tolerated disagreement with the reasoner at the recommended point.
        #[arg(long, default_value_t = 0.01)]
        max_disagreement: f32,
    },
    /// Replay stored labels chronologically, without changing the serving router.
    RouterEvaluate,
    /// Shadow agreement, projected call cost, and critical-category misses.
    RouterStats,
    /// Decisions made, spot-check agreement, auto-disable state.
    Stats,
    /// Clear the auto-disable latch (after fixing thresholds).
    Reset,
}

pub async fn run(store: Arc<Store>, op: Op) -> Result<()> {
    match op {
        Op::Calibrate {
            k,
            train_share,
            max_disagreement,
        } => {
            let id = active_model_id()?;
            let store_c = Arc::clone(&store);
            let cal = tokio::task::spawn_blocking(move || -> Result<tp::Calibration> {
                let set = store_c.with_conn(|c| Ok(tp::LabelledSet::load(c, &id)))??;
                anyhow::ensure!(
                    !set.is_empty(),
                    "no eligible labelled rows with vectors — run `embeddings backfill`"
                );
                Ok(tp::calibrate(&set, k, train_share, max_disagreement))
            })
            .await??;
            println!("{}", serde_json::to_string_pretty(&cal)?);
            Ok(())
        }
        Op::RouterStats => {
            let cfg = router::Config::from_env()?;
            let report = store.with_conn(|c| Ok(router::report(c, &cfg)))??;
            println!("{}", serde_json::to_string_pretty(&report)?);
            Ok(())
        }
        Op::RouterEvaluate => {
            anyhow::ensure!(
                augmentagent_embeddings::Provider::from_env()? == augmentagent_embeddings::Provider::Local,
                "triage router requires local embeddings"
            );
            let id = active_model_id()?;
            let cfg = router::Config::from_env()?;
            let t = Thresholds::from_env();
            let report = tokio::task::spawn_blocking(move || -> Result<router::Report> {
                let set = store.with_conn(|c| Ok(tp::LabelledSet::load(c, &id)))??;
                anyhow::ensure!(!set.is_empty(), "no eligible labelled rows with local vectors");
                let mut contexts = Vec::with_capacity(set.len());
                for item in &set.items {
                    let (from, platform, existing): (String, String, bool) = store.with_conn(|c| {
                        c.query_row(
                            "SELECT e.fromEmail, e.platform, EXISTS(
                                 SELECT 1 FROM emails p WHERE p.threadId = e.threadId
                                 AND p.messageId <> e.messageId AND p.firstSeenAt < e.firstSeenAt
                                 AND p.agentProcessedAt IS NOT NULL)
                             FROM emails e WHERE e.messageId = ?1",
                            [&item.message_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                        )
                    })?;
                    let priority = store.owner_alert_priority(
                        &augmentagent_channel_email::gmail::extract_bare_email(&from),
                    )?.is_some();
                    contexts.push(router_context(priority, existing, &platform, &id));
                }
                tp::evaluate_router(&set, &contexts, &t, &cfg)
            }).await??;
            println!("{}", serde_json::to_string_pretty(&report)?);
            Ok(())
        }
        Op::Stats => {
            let t = Thresholds::from_env();
            let st = store.with_conn(|c| Ok(tp::stats(c, &t)))??;
            let enabled_env = tp::enabled_from(std::env::var(tp::ENV_ENABLED).ok().as_deref());
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({
                    "enabled_env": enabled_env, "effective": enabled_env && st.auto_disabled.is_none(),
                    "stats": st,
                }))?
            );
            Ok(())
        }
        Op::Reset => {
            let n = store.with_conn(tp::clear_auto_disable)?;
            println!("{}", json!({ "cleared": n > 0 }));
            Ok(())
        }
    }
}

/// Embeddings-backed pre-filter. Embedding and store I/O run on blocking
/// threads; the labelled set refreshes every `REFRESH_EVERY`.
pub struct EmbeddingPrefilter {
    store: Arc<Store>,
    embedder: Arc<dyn Embedder>,
    inner: Arc<Prefilter>,
    last_refresh: std::sync::Mutex<Option<std::time::Instant>>,
    router_config: Option<router::Config>,
}

const REFRESH_EVERY: Duration = Duration::from_secs(10 * 60);

#[derive(serde::Serialize, serde::Deserialize)]
struct RouterAudit {
    query: Option<Vec<f32>>,
    router: router::Plan,
}
fn router_context(priority: bool, existing: bool, channel: &str, id: &augmentagent_embeddings::ModelId) -> router::Context {
    router::Context {
        sender_tier: if priority { "priority" } else { "ordinary" }.into(),
        thread_state: if existing { "existing" } else { "new" }.into(),
        channel: format!("{channel}:{id}"),
    }
}
#[cfg(test)]
mod router_tests {
    use super::*;
    use augmentagent_embeddings::{Embedding, ModelId};
    struct LocalTestEmbedder(ModelId);
    impl Embedder for LocalTestEmbedder {
        fn id(&self) -> &ModelId { &self.0 }
        fn as_any(&self) -> &dyn std::any::Any { self }
        fn embed(&self, texts: &[String]) -> Result<Vec<Embedding>> {
            Ok(texts.iter().map(|_| vec![1.0, 0.0, 0.0]).collect())
        }
    }
    #[tokio::test]
    async fn shadow_adapter_records_abstentions_and_distils_every_teacher_call() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Store::open(dir.path().join("router.db")).unwrap());
        let pf = EmbeddingPrefilter {
            store: store.clone(),
            embedder: Arc::new(LocalTestEmbedder(ModelId { provider: "local".into(), model: "synthetic".into(), dim: 3 })),
            inner: Arc::new(Prefilter::new(Thresholds { k: 1, ..Default::default() })),
            last_refresh: std::sync::Mutex::new(Some(std::time::Instant::now())),
            router_config: Some(router::Config {
                call_cost: 0.5, min_samples: 4, window: 8, ..Default::default()
            }),
        };
        let mut email = Email {
            attachments: vec![], to: String::new(), cc: String::new(),
            message_id: "cold".into(), thread_id: None,
            from: "sender@example.com".into(), subject: "Synthetic digest".into(),
            body: "Synthetic body".into(), date: "2027-01-01".into(),
            account_entity_id: None, platform: "gmail".into(), kind: "dm".into(),
        };
        assert!(pf.enabled() && pf.shadow_mode());
        for i in 0..12 {
            email.message_id = format!("teacher-{i}");
            let decision = pf.assess_with_context(&email, false, false).await
                .expect("even a cold abstention must receive teacher feedback");
            pf.record(&email.message_id, &decision, Some(DecisionKind::Skip)).await;
        }
        let query = [1.0, 0.0, 0.0];
        let a = pf.inner.assess(&query).unwrap();
        assert!(a.decided, "teacher verdicts update the local classifier immediately");
        let report = store.with_conn(|c| Ok(router::report(c, pf.router_config.as_ref().unwrap()).unwrap())).unwrap();
        assert_eq!(report.observations, 12);
        assert!(report.skip_rate > 0.0);
        let decision = pf.assess_with_context(&email, true, true).await.unwrap();
        assert_eq!(decision.audit["router"]["candidate"], false, "priority senders remain protected");
        for i in 0..12 {
            pf.record(&format!("teacher-{i}"), &decision, Some(DecisionKind::Reply)).await;
        }
        let a = pf.inner.assess(&query).unwrap();
        assert!(!a.decided);
        assert_eq!(a.neighbours[0].label, "reply");
    }
}
impl EmbeddingPrefilter {
    /// `None` when the switch is off or the embedder can't be built (no
    /// weights / no key): triage then runs exactly as before.
    pub fn build(store: Arc<Store>) -> Option<Arc<Self>> {
        let mode = std::env::var(router::ENV_MODE).ok();
        let router_config = match mode.as_deref() {
            Some("shadow") => {
                let provider = augmentagent_embeddings::Provider::from_env().ok();
                if !router::shadow_enabled(mode.as_deref(), provider.map(|p| p.name()).unwrap_or("")) {
                    warn!("triage router disabled: local embeddings required");
                    return None;
                }
                match router::Config::from_env() {
                    Ok(cfg) => Some(cfg),
                    Err(e) => { warn!("triage router disabled: {e:#}"); return None; }
                }
            }
            None | Some("off") => None,
            Some(_) => {
                warn!("triage router disabled: only off or shadow mode is supported");
                return None;
            }
        };
        if router_config.is_none() && !tp::enabled_from(std::env::var(tp::ENV_ENABLED).ok().as_deref()) {
            info!("triage pre-filter off: {} not set", tp::ENV_ENABLED);
            return None;
        }
        // Built on a plain thread: the hosted client owns a blocking HTTP
        // runtime that must not be created on an async worker.
        let embedder = match std::thread::spawn(|| build_embedder(false)).join() {
            Ok(Ok(e)) => e,
            Ok(Err(e)) => {
                warn!("triage pre-filter disabled: {e:#}");
                return None;
            }
            Err(_) => {
                warn!("triage pre-filter disabled: embedder construction panicked");
                return None;
            }
        };
        let t = Thresholds::from_env();
        info!(thresholds = %t.version(), model = %embedder.id(), "triage pre-filter armed");
        Some(Arc::new(Self {
            store,
            embedder,
            inner: Arc::new(Prefilter::new(t)),
            last_refresh: std::sync::Mutex::new(None),
            router_config,
        }))
    }

    fn refresh_if_due(&self) -> Result<()> {
        let due = {
            let g = self
                .last_refresh
                .lock()
                .map_err(|_| anyhow::anyhow!("lock"))?;
            g.is_none_or(|t| t.elapsed() >= REFRESH_EVERY)
        };
        if due {
            let n = self
                .store
                .with_conn(|c| Ok(self.inner.refresh(c, self.embedder.id())))??;
            info!(labelled = n, "triage pre-filter neighbour set refreshed");
            *self
                .last_refresh
                .lock()
                .map_err(|_| anyhow::anyhow!("lock"))? = Some(std::time::Instant::now());
        }
        Ok(())
    }
}

#[async_trait]
impl TriagePrefilter for EmbeddingPrefilter {
    fn shadow_mode(&self) -> bool {
        self.router_config.is_some()
    }

    fn enabled(&self) -> bool {
        if self.shadow_mode() {
            return true;
        }
        self.store
            .with_conn(|c| Ok(self.inner.enabled(c)))
            .unwrap_or(false)
    }

    async fn assess(&self, email: &Email) -> Option<PrefilterDecision> {
        self.assess_with_context(email, false, false).await
    }

    async fn assess_with_context(&self, email: &Email, priority_sender: bool, existing_thread: bool) -> Option<PrefilterDecision> {
        let text = prepare::message_text(&email.platform, None, None, &email.subject, &email.body);
        let (embedder, inner) = (self.embedder.clone(), self.inner.clone());
        let refresh_due = self.refresh_if_due();
        if let Err(e) = refresh_due {
            warn!("triage pre-filter refresh failed: {e:#}");
        }
        let result = tokio::task::spawn_blocking(move || -> Result<(Vec<f32>, Option<tp::Assessment>)> {
            let q = embedder.embed(&[text])?.remove(0);
            let a = inner.assess(&q);
            Ok((q, a))
        })
        .await;
        if let Some(cfg) = &self.router_config {
            let (query, assessment) = match result {
                Ok(Ok((q, a))) => (Some(q), a),
                Ok(Err(e)) => { warn!("triage router embedding failed: {e:#}"); (None, None) }
                Err(e) => { warn!("triage router task failed: {e}"); (None, None) }
            };
            let assessment = assessment.unwrap_or(tp::Assessment {
                top_sim: -1.0, margin: -2.0, neighbours: vec![], unanimous_skip: false, decided: false,
            });
            let context = router_context(priority_sender, existing_thread, &email.platform, self.embedder.id());
            let plan = match self.store.with_conn(|c| {
                Ok(router::decide(c, &context, &assessment, &email.message_id, cfg))
            }) {
                Ok(Ok(plan)) => plan,
                _ => { warn!("triage router assessment failed; using reasoner"); return None; }
            };
            return Some(PrefilterDecision {
                verdict: PrefilterVerdict::Skip,
                reason: "shadow router; reasoner required".into(),
                audit: serde_json::to_value(RouterAudit { query, router: plan }).ok()?,
            });
        }
        match result {
            Ok(Ok((_, Some(a)))) if a.decided => Some(PrefilterDecision {
                verdict: PrefilterVerdict::Skip,
                reason: format!(
                    "k={} unanimous skip, top_sim={:.3}, margin={:.3}, {}",
                    a.neighbours.len(),
                    a.top_sim,
                    a.margin,
                    self.inner.thresholds().version()
                ),
                audit: serde_json::to_value(&a).unwrap_or_default(),
            }),
            Ok(Ok(_)) => None,
            Ok(Err(e)) => {
                warn!("triage pre-filter assess failed: {e:#}");
                None
            }
            Err(e) => {
                warn!("triage pre-filter task failed: {e}");
                None
            }
        }
    }

    fn is_spot_check(&self, message_id: &str) -> bool {
        tp::is_spot_check(message_id, self.inner.thresholds().spot_check_pct)
    }

    async fn record(
        &self,
        message_id: &str,
        decision: &PrefilterDecision,
        reasoner: Option<DecisionKind>,
    ) {
        if let Some(cfg) = &self.router_config {
            let Some(reasoner) = reasoner else { return; };
            let audit: RouterAudit = match serde_json::from_value(decision.audit.clone()) {
                Ok(audit) => audit,
                Err(e) => { warn!("triage router audit unreadable: {e}"); return; }
            };
            let label = match reasoner {
                DecisionKind::Skip => "skip",
                DecisionKind::Reply => "reply",
                DecisionKind::Flag => "flag",
                _ => "other",
            };
            match self.store.with_conn(|c| {
                Ok(router::observe(c, message_id, &audit.router, label, cfg))
            }) {
                Ok(Ok(())) => {}
                Ok(Err(e)) => warn!("triage router update failed: {e:#}"),
                Err(e) => warn!("triage router update failed: {e}"),
            }
            if let Some(query) = audit.query {
                if let Err(e) = self.inner.learn(message_id, &query, label) {
                    warn!("triage router local classifier update failed: {e:#}");
                }
            }
            info!(would_skip = audit.router.would_skip, explored = audit.router.explore,
                teacher = label, agreement = label == "skip", "triage router shadow verdict");
            return;
        }
        let a: tp::Assessment = match serde_json::from_value(decision.audit.clone()) {
            Ok(a) => a,
            Err(e) => {
                warn!("triage pre-filter audit payload unreadable: {e}");
                return;
            }
        };
        let label = reasoner.map(|d| match d {
            DecisionKind::Skip => "skip",
            DecisionKind::Reply => "reply",
            DecisionKind::Flag => "flag",
            _ => "other",
        });
        let spot = reasoner.is_some();
        match self
            .store
            .with_conn(|c| Ok(self.inner.record(c, message_id, &a, label, spot)))
        {
            Ok(Ok(())) => {}
            Ok(Err(e)) => warn!("triage pre-filter record failed: {e:#}"),
            Err(e) => warn!("triage pre-filter record failed: {e}"),
        }
    }
}
