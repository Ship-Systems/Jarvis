//! #3277 — tell the owner when a provider's login is lost, and pick the
//! login back up as soon as it is restored.
//!
//! A revoked or expired CLI login fails every call. The fallback chain
//! latches the provider and serves from the next one, so the daemon keeps
//! working and nothing visible happens: the outage was only ever noticed
//! when a turn with no fallback failed. This loop watches the cooldown
//! latch instead. A provider latched on an auth refusal for
//! [`ALERT_AFTER`] consecutive checks produces one owner notice naming the
//! command that fixes it. When the provider's credentials file changes the
//! latch is cleared, so the next call tries the new login without waiting
//! out the auth cooldown, and a provider that stays unlatched for
//! [`RECOVER_AFTER`] checks produces one recovery notice.

use std::path::PathBuf;
use std::time::Duration;

use augmentagent_channel_core::fallback::is_auth_latch;
use augmentagent_channel_core::CooldownLatch;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

/// Time between checks.
const CHECK_EVERY: Duration = Duration::from_secs(60);
/// Consecutive auth-latched checks before the owner is told.
const ALERT_AFTER: u32 = 3;
/// Consecutive unlatched checks, after an alert, before recovery is
/// reported. A latch that lapses and is retaken by the next failing call
/// must not read as a recovery.
const RECOVER_AFTER: u32 = 3;

/// A provider whose login the daemon depends on.
struct Watched {
    provider: &'static str,
    /// The CLI's credentials file, relative to `$HOME`.
    credentials: &'static str,
    /// The command that restores the login.
    fix: &'static str,
}

const WATCHED: [Watched; 2] = [
    Watched { provider: "claude", credentials: ".claude/.credentials.json", fix: "claude auth login" },
    Watched { provider: "codex", credentials: ".codex/auth.json", fix: "codex login" },
];

/// What one check saw for one provider.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Observation {
    /// The latch reason, when the provider is latched on an auth refusal.
    pub auth_latched: Option<String>,
    /// Modification time of the credentials file, when it exists.
    pub credentials_mtime_ms: Option<i64>,
    pub now_ms: i64,
}

/// Per-provider memory between checks.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WatchState {
    /// When the current refusal was first seen, or last retried.
    since_ms: Option<i64>,
    latched_checks: u32,
    clear_checks: u32,
    alerted: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// Tell the owner the login is lost; carries the latch reason.
    Alert(String),
    /// The credentials changed since the refusal: let the next call retry.
    ClearLatch,
    /// Tell the owner the provider is serving again.
    Recovered,
}

/// Advance one provider's state by one check.
pub fn step(state: &mut WatchState, seen: &Observation) -> Vec<Action> {
    let mut actions = Vec::new();
    match &seen.auth_latched {
        Some(reason) => {
            state.clear_checks = 0;
            state.latched_checks += 1;
            let since = *state.since_ms.get_or_insert(seen.now_ms);
            if seen.credentials_mtime_ms.is_some_and(|mtime| mtime > since) {
                // Retried once per credentials change, not on every check.
                state.since_ms = Some(seen.now_ms);
                actions.push(Action::ClearLatch);
            } else if !state.alerted && state.latched_checks >= ALERT_AFTER {
                state.alerted = true;
                actions.push(Action::Alert(reason.clone()));
            }
        }
        None => {
            state.clear_checks += 1;
            if state.clear_checks >= RECOVER_AFTER {
                if state.alerted {
                    actions.push(Action::Recovered);
                }
                *state = WatchState::default();
            }
        }
    }
    actions
}

fn observe(latch: &CooldownLatch, watched: &Watched, home: Option<&PathBuf>) -> Observation {
    let auth_latched = latch
        .latched_entry(watched.provider)
        .map(|(_, reason)| reason)
        .filter(|reason| is_auth_latch(reason));
    let credentials_mtime_ms = home
        .and_then(|home| std::fs::metadata(home.join(watched.credentials)).ok())
        .and_then(|meta| meta.modified().ok())
        .and_then(|at| at.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|since| since.as_millis() as i64);
    Observation {
        auth_latched,
        credentials_mtime_ms,
        now_ms: chrono::Utc::now().timestamp_millis(),
    }
}

async fn tell_owner(body: String) {
    for (surface, error) in crate::notify::notify_owner(crate::notify::Notice::new("provider_auth", body)).await.failures() {
        warn!(?surface, "provider login notice was not delivered: {error}");
    }
}

/// Daemon loop: one check per [`CHECK_EVERY`] until `shutdown`.
pub async fn watch_loop(shutdown: CancellationToken) {
    let latch = CooldownLatch::system();
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let mut states: Vec<WatchState> = WATCHED.iter().map(|_| WatchState::default()).collect();
    let mut tick = tokio::time::interval(CHECK_EVERY);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            _ = shutdown.cancelled() => return,
            _ = tick.tick() => {}
        }
        for (watched, state) in WATCHED.iter().zip(states.iter_mut()) {
            for action in step(state, &observe(&latch, watched, home.as_ref())) {
                match action {
                    Action::Alert(reason) => {
                        warn!(provider = watched.provider, "provider login refused; telling the owner");
                        tell_owner(format!(
                            "{} login is not working on the daemon host, so its calls are being served by \
                             fallback providers. Run `{}` there to restore it.\nReason: {reason}",
                            watched.provider, watched.fix
                        ))
                        .await;
                    }
                    Action::ClearLatch => {
                        info!(provider = watched.provider, "provider credentials changed; retrying the login");
                        latch.clear(watched.provider);
                    }
                    Action::Recovered => {
                        info!(provider = watched.provider, "provider login restored");
                        tell_owner(format!("{} login is working again.", watched.provider)).await;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn latched(now_ms: i64, mtime: Option<i64>) -> Observation {
        Observation {
            auth_latched: Some("claude unavailable: OAuth session expired".into()),
            credentials_mtime_ms: mtime,
            now_ms,
        }
    }

    fn clear(now_ms: i64) -> Observation {
        Observation { auth_latched: None, credentials_mtime_ms: Some(1), now_ms }
    }

    #[test]
    fn a_lasting_auth_refusal_alerts_the_owner_exactly_once() {
        let mut state = WatchState::default();
        let mut alerts = 0;
        for minute in 1..=30 {
            for action in step(&mut state, &latched(minute * 60_000, Some(1))) {
                assert!(matches!(action, Action::Alert(_)), "{action:?}");
                alerts += 1;
                assert_eq!(minute as u32, ALERT_AFTER, "alerted on the wrong check");
            }
        }
        assert_eq!(alerts, 1);
    }

    #[test]
    fn a_refusal_shorter_than_the_threshold_says_nothing() {
        let mut state = WatchState::default();
        assert!(step(&mut state, &latched(60_000, None)).is_empty());
        assert!(step(&mut state, &latched(120_000, None)).is_empty());
        for minute in 3..10 {
            assert!(step(&mut state, &clear(minute * 60_000)).is_empty());
        }
    }

    #[test]
    fn changed_credentials_clear_the_latch_once_per_change() {
        let mut state = WatchState::default();
        assert!(step(&mut state, &latched(60_000, Some(10))).is_empty(), "older than the refusal");
        // The owner logged in again after the refusal was first seen.
        assert_eq!(step(&mut state, &latched(120_000, Some(100_000))), [Action::ClearLatch]);
        // The retry failed and relatched: the same credentials are not retried again.
        for minute in 3..6 {
            let actions = step(&mut state, &latched(minute * 60_000, Some(100_000)));
            assert!(!actions.contains(&Action::ClearLatch), "{actions:?}");
        }
        assert_eq!(step(&mut state, &latched(400_000, Some(390_000))), [Action::ClearLatch]);
    }

    #[test]
    fn recovery_is_reported_once_and_only_after_the_latch_stays_clear() {
        let mut state = WatchState::default();
        for minute in 1..=3 {
            step(&mut state, &latched(minute * 60_000, None));
        }
        // The latch lapsed and the next failing call retook it: not a recovery.
        assert!(step(&mut state, &clear(240_000)).is_empty());
        assert!(step(&mut state, &latched(300_000, None)).is_empty(), "no second alert either");
        assert!(step(&mut state, &clear(360_000)).is_empty());
        assert!(step(&mut state, &clear(420_000)).is_empty());
        assert_eq!(step(&mut state, &clear(480_000)), [Action::Recovered]);
        assert!(step(&mut state, &clear(540_000)).is_empty());
        // A later refusal is a new incident.
        for minute in 10..12 {
            assert!(step(&mut state, &latched(minute * 60_000, None)).is_empty());
        }
        assert!(matches!(step(&mut state, &latched(720_000, None))[..], [Action::Alert(_)]));
    }
}
