use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use async_trait::async_trait;
use augmentagent_channel_core::cooldown::CooldownEntry;
use augmentagent_channel_core::providers::chain_from_env;
use augmentagent_channel_core::CooldownLatch;
use tokio_util::sync::CancellationToken;
use tracing::warn;

const POLL_INTERVAL: Duration = Duration::from_secs(30);

#[async_trait]
pub trait NoticeSink: Send + Sync {
    async fn post(&self, text: &str) -> Result<()>;
}

pub struct LatchWatcher {
    latch: CooldownLatch,
    sink: Arc<dyn NoticeSink>,
    previous: Option<BTreeMap<String, CooldownEntry>>,
}

impl LatchWatcher {
    pub fn system(sink: Arc<dyn NoticeSink>) -> Self {
        Self::new(CooldownLatch::system(), sink)
    }

    pub fn new(latch: CooldownLatch, sink: Arc<dyn NoticeSink>) -> Self {
        Self {
            latch,
            sink,
            previous: None,
        }
    }

    pub async fn tick(&mut self) {
        let active = self.latch.active();
        let Some(previous) = self.previous.replace(active.clone()) else {
            return;
        };

        for transition in latch_transitions(&previous, &active) {
            let fallback = match transition {
                LatchTransition::Engaged(_) => fallback_provider(&active, &chain_from_env()),
                LatchTransition::Cleared(_) => None,
            };
            let notice = latch_notice(&transition, fallback);
            if let Err(error) = self.sink.post(&notice).await {
                warn!(%error, "reasoner latch notice post failed");
            }
        }
    }

    pub async fn run(mut self, shutdown: CancellationToken) -> Result<()> {
        self.tick().await;
        loop {
            tokio::select! {
                () = shutdown.cancelled() => return Ok(()),
                () = tokio::time::sleep(POLL_INTERVAL) => self.tick().await,
            }
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum LatchTransition {
    Engaged(String),
    Cleared(String),
}

fn latch_transitions(
    previous: &BTreeMap<String, CooldownEntry>,
    active: &BTreeMap<String, CooldownEntry>,
) -> Vec<LatchTransition> {
    let mut transitions = Vec::new();
    for provider in active.keys() {
        if augmentagent_channel_core::providers::ProviderKind::parse(provider).is_some()
            && !previous.contains_key(provider)
        {
            transitions.push(LatchTransition::Engaged(provider.clone()));
        }
    }
    for provider in previous.keys() {
        if augmentagent_channel_core::providers::ProviderKind::parse(provider).is_some()
            && !active.contains_key(provider)
        {
            transitions.push(LatchTransition::Cleared(provider.clone()));
        }
    }
    transitions
}

fn fallback_provider(
    active: &BTreeMap<String, CooldownEntry>,
    chain: &[augmentagent_channel_core::providers::ProviderKind],
) -> Option<&'static str> {
    chain
        .iter()
        .map(|provider| provider.name())
        .find(|provider| !active.contains_key(*provider))
}

fn latch_notice(transition: &LatchTransition, fallback: Option<&str>) -> String {
    match transition {
        LatchTransition::Engaged(provider) => match fallback {
            Some(fallback) => {
                format!("Reasoner fallback: {provider} is unavailable; using {fallback}.")
            }
            None => format!(
                "Reasoner fallback: {provider} is unavailable; no configured provider is available."
            ),
        },
        LatchTransition::Cleared(provider) => {
            format!("Reasoner recovered: {provider} is available again.")
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use anyhow::bail;
    use chrono::{Duration, Utc};

    use super::*;

    #[derive(Default)]
    struct FakeSink {
        posts: Mutex<Vec<String>>,
        fail: bool,
    }

    #[async_trait]
    impl NoticeSink for FakeSink {
        async fn post(&self, text: &str) -> Result<()> {
            self.posts.lock().unwrap().push(text.to_owned());
            if self.fail {
                bail!("synthetic post failure");
            }
            Ok(())
        }
    }

    #[tokio::test]
    async fn engage_and_clear_each_post_once() {
        let dir = tempfile::tempdir().unwrap();
        let latch = CooldownLatch::at(dir.path().join("cooldowns.json"));
        let sink = Arc::new(FakeSink::default());
        let mut watcher = LatchWatcher::new(latch.clone(), sink.clone());

        watcher.tick().await;
        latch.latch("claude", Utc::now() + Duration::minutes(1), "synthetic latch");
        watcher.tick().await;
        latch.clear("claude");
        watcher.tick().await;

        let posts = sink.posts.lock().unwrap();
        assert_eq!(posts.len(), 2);
        assert!(posts[0].contains("claude"));
        assert!(posts[1].contains("claude"));
    }

    #[tokio::test]
    async fn first_snapshot_after_restart_posts_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let latch = CooldownLatch::at(dir.path().join("cooldowns.json"));
        latch.latch("claude", Utc::now() + Duration::minutes(1), "synthetic latch");
        let sink = Arc::new(FakeSink::default());
        let mut watcher = LatchWatcher::new(latch, sink.clone());

        watcher.tick().await;

        assert!(sink.posts.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn unchanged_latch_posts_nothing_on_later_ticks() {
        let dir = tempfile::tempdir().unwrap();
        let latch = CooldownLatch::at(dir.path().join("cooldowns.json"));
        let sink = Arc::new(FakeSink::default());
        let mut watcher = LatchWatcher::new(latch.clone(), sink.clone());

        watcher.tick().await;
        latch.latch("claude", Utc::now() + Duration::minutes(1), "synthetic latch");
        watcher.tick().await;
        watcher.tick().await;

        assert_eq!(sink.posts.lock().unwrap().len(), 1);
    }

    #[test]
    fn ignores_gateway_breaker_entries() {
        let mut active = BTreeMap::new();
        active.insert(
            "gateway".into(),
            CooldownEntry {
                until: Utc::now() + Duration::minutes(1),
                reason: "synthetic breaker".into(),
                strikes: None,
                breaker: None,
            },
        );

        assert!(latch_transitions(&BTreeMap::new(), &active).is_empty());
    }

    #[tokio::test]
    async fn failed_post_advances_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let latch = CooldownLatch::at(dir.path().join("cooldowns.json"));
        let sink = Arc::new(FakeSink {
            posts: Mutex::new(Vec::new()),
            fail: true,
        });
        let mut watcher = LatchWatcher::new(latch.clone(), sink.clone());

        watcher.tick().await;
        latch.latch("claude", Utc::now() + Duration::minutes(1), "synthetic latch");
        watcher.tick().await;
        watcher.tick().await;
        assert_eq!(sink.posts.lock().unwrap().len(), 1);

        latch.clear("claude");
        watcher.tick().await;
        assert_eq!(sink.posts.lock().unwrap().len(), 2);
    }

    #[test]
    fn engaged_notice_names_first_unlatched_configured_provider() {
        use augmentagent_channel_core::providers::ProviderKind;

        let mut active = BTreeMap::new();
        active.insert(
            "claude".into(),
            CooldownEntry {
                until: Utc::now() + Duration::minutes(1),
                reason: "synthetic latch".into(),
                strikes: None,
                breaker: None,
            },
        );

        let fallback = fallback_provider(&active, &[ProviderKind::Claude, ProviderKind::Codex]);
        let notice = latch_notice(&LatchTransition::Engaged("claude".into()), fallback);

        assert!(notice.contains("codex"));
    }
}
