//! A daily ceiling on calls to a provider that bills per call (#668).
//!
//! When the primary is down, every triage and draft moves to a fallback, and
//! nothing bounded what a long outage could cost there. With a budget set, a
//! provider that has used it up is latched until midnight UTC, like one that
//! refused for quota: the chain skips it, and `status` and the latch notice say
//! why.
//!
//! The count sits in the cooldown file, so it survives a restart. That file has
//! no lock, so two processes calling at the same moment can lose a count: the
//! ceiling is a brake, not an accounting record. Calls through the model
//! gateway are its own to meter and are not counted.

use chrono::{DateTime, Days, NaiveTime, Utc};

use crate::cooldown::{CooldownEntry, CooldownLatch, Strikes};
use crate::providers::ProviderKind;

/// `gemini=200,cerebras=500`. Unset means no ceiling for anyone.
pub const DAILY_CALLS_ENV: &str = "AUGMENTAGENT_PROVIDER_DAILY_CALLS";

/// Count one call to `kind`. `Some(reset)` when today's budget is already
/// spent: the call must not be made, and the provider is now latched.
pub(crate) fn charge(
    latch: &CooldownLatch,
    kind: ProviderKind,
    now: DateTime<Utc>,
) -> Option<DateTime<Utc>> {
    let limit = limit_for(&std::env::var(DAILY_CALLS_ENV).unwrap_or_default(), kind)?;
    charge_against(latch, kind, limit, now)
}

fn charge_against(
    latch: &CooldownLatch,
    kind: ProviderKind,
    limit: u32,
    now: DateTime<Utc>,
) -> Option<DateTime<Utc>> {
    let mut spent = false;
    latch.update_entry(&format!("budget:{}", kind.name()), |entry| {
        let used = entry
            .as_ref()
            .and_then(|e| e.strikes)
            .filter(|run| run.last.date_naive() == now.date_naive())
            .map_or(0, |run| run.count);
        spent = used >= limit;
        if spent {
            return entry;
        }
        // Never in the future: this is a tally, not a latch.
        Some(CooldownEntry {
            until: DateTime::UNIX_EPOCH,
            reason: format!("calls made today (budget {limit})"),
            strikes: Some(Strikes {
                count: used + 1,
                last: now,
            }),
            breaker: None,
        })
    });
    spent.then(|| {
        let midnight = (now.date_naive() + Days::new(1))
            .and_time(NaiveTime::MIN)
            .and_utc();
        latch.latch(
            kind.name(),
            midnight,
            &format!("daily budget of {limit} calls used"),
        );
        midnight
    })
}

/// A malformed or unknown entry is ignored rather than read as zero, which
/// would take a provider out of the chain over a typo.
fn limit_for(config: &str, kind: ProviderKind) -> Option<u32> {
    config.split(',').find_map(|entry| {
        let (name, limit) = entry.split_once('=')?;
        (ProviderKind::parse(name.trim()) == Some(kind)).then(|| limit.trim().parse().ok())?
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(s: &str) -> DateTime<Utc> {
        s.parse().unwrap()
    }

    #[test]
    fn the_budget_is_read_per_provider_and_unset_means_no_limit() {
        let config = "gemini=200, cerebras = 5,codex=lots,nope=1";
        assert_eq!(limit_for(config, ProviderKind::Gemini), Some(200));
        assert_eq!(limit_for(config, ProviderKind::Cerebras), Some(5));
        for kind in [ProviderKind::Codex, ProviderKind::Claude] {
            assert_eq!(limit_for(config, kind), None);
        }
        assert_eq!(limit_for("", ProviderKind::Gemini), None);
    }

    #[test]
    fn the_call_past_the_budget_is_refused_until_midnight_and_the_next_day_starts_over() {
        let dir = tempfile::tempdir().unwrap();
        let latch = CooldownLatch::at(dir.path().join("cooldowns.json"));
        // Tomorrow, so the latch is active for the assertions below.
        let day = Utc::now().date_naive() + Days::new(1);
        let noon = day.and_hms_opt(12, 0, 0).unwrap().and_utc();
        let midnight = (day + Days::new(1)).and_time(NaiveTime::MIN).and_utc();
        for _ in 0..2 {
            assert_eq!(charge_against(&latch, ProviderKind::Gemini, 2, noon), None);
        }
        assert!(latch.active().is_empty(), "a tally is not shown as a latch");
        assert_eq!(
            charge_against(&latch, ProviderKind::Gemini, 2, noon),
            Some(midnight)
        );
        assert_eq!(latch.latched_until("gemini"), Some(midnight));
        assert!(latch.active()["gemini"]
            .reason
            .contains("daily budget of 2 calls"));
        assert_eq!(
            charge_against(&latch, ProviderKind::Cerebras, 2, noon),
            None,
            "budgets are separate"
        );
        assert_eq!(
            charge_against(&latch, ProviderKind::Gemini, 2, midnight),
            None,
            "a new day"
        );
    }

    #[test]
    fn the_reset_is_the_next_utc_midnight() {
        let dir = tempfile::tempdir().unwrap();
        let latch = CooldownLatch::at(dir.path().join("cooldowns.json"));
        let reset = charge_against(&latch, ProviderKind::Gemini, 0, at("2026-12-31T23:59:59Z"));
        assert_eq!(reset, Some(at("2027-01-01T00:00:00Z")));
    }
}
