//! Semantic layer (#1126): text embeddings behind a provider trait.
//!
//! Default provider is a small local ONNX model: no key, no network at
//! runtime, message text never leaves the host. Weights are fetched only by
//! the explicit `augmentagent embeddings fetch-model` command, verified
//! against a pinned SHA-256; nothing downloads implicitly.
//!
//! Nothing here calls a reasoner. Embedding text never executes it.

pub mod chunk;
pub mod correction_prototypes;
pub mod embedder;
pub mod fetch;
pub mod hosted;
pub mod local;
pub mod model;
pub mod prepare;
pub mod provider;
pub mod triage_prefilter;
pub mod triage_router;
pub mod vectors;

#[cfg(test)]
mod triage_router_tests {
    use super::triage_prefilter::Assessment;
    use super::triage_router::{self as router, Config, Context};
    use augmentagent_store::rusqlite::Connection;
    fn fixture() -> (Connection, Config, Context, Assessment) {
        (Connection::open_in_memory().unwrap(),
         Config { call_cost: 0.5, exploration_pct: 10, min_samples: 4, window: 8, target_skip_rate: 0.2 },
         Context { sender_tier: "ordinary".into(), thread_state: "new".into(), channel: "gmail".into() },
         Assessment { top_sim: 0.99, margin: 0.5, unanimous_skip: true, decided: true, neighbours: vec![] })
    }
    #[test]
    fn router_learns_context_persists_and_recovers_from_drift() {
        let (c, cfg, ctx, a) = fixture();
        assert!(!router::decide(&c, &ctx, &a, "cold", &cfg).unwrap().would_skip);
        for i in 0..8 {
            let id = format!("train-{i}");
            let plan = router::decide(&c, &ctx, &a, &id, &cfg).unwrap();
            router::observe(&c, &id, &plan, "skip", &cfg).unwrap();
            router::observe(&c, &id, &plan, "skip", &cfg).unwrap();
        }
        let plan = router::decide(&c, &ctx, &a, "ready", &cfg).unwrap();
        assert_eq!(plan.samples, 8, "retries must not train twice");
        assert!(plan.accept_cheap);
        assert!(!router::report(&c, &cfg).unwrap().qualified, "critical categories need evidence");
        for other in [
            Context { sender_tier: "priority".into(), ..ctx.clone() },
            Context { thread_state: "existing".into(), ..ctx.clone() },
            Context { channel: "chat".into(), ..ctx.clone() },
        ] {
            assert!(!router::decide(&c, &other, &a, "other", &cfg).unwrap().accept_cheap);
        }
        let mut far = a.clone();
        far.top_sim = 0.8;
        assert!(!router::decide(&c, &ctx, &far, "far", &cfg).unwrap().accept_cheap);
        router::observe(&c, "drift", &plan, "reply", &cfg).unwrap();
        assert!(!router::decide(&c, &ctx, &a, "after", &cfg).unwrap().accept_cheap);
        for i in 0..8 {
            let id = format!("recover-{i}");
            let p = router::decide(&c, &ctx, &a, &id, &cfg).unwrap();
            router::observe(&c, &id, &p, "skip", &cfg).unwrap();
        }
        assert!(router::decide(&c, &ctx, &a, "recovered", &cfg).unwrap().accept_cheap);
    }
    #[test]
    fn router_is_local_shadow_only_and_exploration_is_never_skipped() {
        assert!(!router::shadow_enabled(None, "local"));
        assert!(!router::shadow_enabled(Some("skip"), "local"));
        assert!(!router::shadow_enabled(Some("shadow"), "hosted"));
        assert!(router::shadow_enabled(Some("shadow"), "local"));
        let (c, mut cfg, ctx, a) = fixture();
        cfg.exploration_pct = 100;
        for i in 0..20 {
            let id = format!("explore-{i}");
            let p = router::decide(&c, &ctx, &a, &id, &cfg).unwrap();
            assert!(p.explore);
            assert!(!p.would_skip);
            router::observe(&c, &id, &p, "skip", &cfg).unwrap();
        }
        assert!(router::decide(&c, &ctx, &a, "trained", &cfg).unwrap().accept_cheap);
        cfg.call_cost = f64::NAN;
        assert!(router::decide(&c, &ctx, &a, "invalid", &cfg).is_err());
    }
}

pub use embedder::{Embedder, Embedding, ModelId};
pub use hosted::HostedEmbedder;
pub use local::LocalEmbedder;
pub use model::{ModelSpec, DEFAULT_MODEL};
pub use provider::{active_model_id, build_embedder, Provider, ENV_PROVIDER};

#[cfg(any(test, feature = "stub"))]
pub use embedder::StubEmbedder;
