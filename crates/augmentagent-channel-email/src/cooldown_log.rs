//! One log line per rate-limit window (#416).
//!
//! While a mailbox is cooling down, every poll is refused locally with
//! [`GmailError::RateLimited`] before it reaches the network. That is the
//! cooldown working, not a poll failing, so it is worth a line when the window
//! opens and another when the mailbox is read again, not an error per tick.

use std::collections::HashMap;
use std::sync::Mutex;

use tracing::info;

use crate::gmail::GmailError;

/// What a poll result means for the mailbox's rate-limit window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Window {
    /// Not rate limited, now or before.
    Clear,
    /// This poll is the first one refused.
    Entered,
    /// Still refused.
    Waiting,
    /// Read successfully again after a window.
    Left,
}

/// The mailboxes known to be cooling down, by entity id.
#[derive(Debug, Default)]
pub struct CooldownLog(Mutex<HashMap<String, i64>>);

impl CooldownLog {
    /// Record a poll of `entity_id` and log the change, if there is one.
    pub fn observe<T>(&self, entity_id: &str, result: &Result<T, GmailError>) -> Window {
        let mut open = self.0.lock().unwrap_or_else(|p| p.into_inner());
        match result {
            Err(GmailError::RateLimited {
                retry_after_ms,
                retry_after,
                ..
            }) => {
                if open
                    .insert(entity_id.to_string(), *retry_after_ms)
                    .is_some()
                {
                    return Window::Waiting;
                }
                info!(account = %entity_id, "gmail rate limited; not polling this account before {retry_after}");
                Window::Entered
            }
            Ok(_) if open.remove(entity_id).is_some() => {
                info!(account = %entity_id, "gmail rate limit over; polling this account again");
                Window::Left
            }
            // Another failure says nothing about the window.
            _ => Window::Clear,
        }
    }
}

/// The refusal is the cooldown doing its job, not a poll error.
pub fn is_cooldown(error: &GmailError) -> bool {
    matches!(error, GmailError::RateLimited { .. })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn limited() -> Result<(), GmailError> {
        Err(GmailError::RateLimited {
            retry_after_ms: 9_000,
            retry_after: "2026-07-09T20:48:03Z".into(),
            log_id: "cached".into(),
        })
    }

    #[test]
    fn a_window_is_announced_once_per_account_on_the_way_in_and_out() {
        let log = CooldownLog::default();
        assert_eq!(log.observe("a", &limited()), Window::Entered);
        assert_eq!(log.observe("a", &limited()), Window::Waiting);
        assert_eq!(log.observe("b", &Ok(())), Window::Clear);
        // An outage inside the window does not end it.
        let outage: Result<(), _> = Err(GmailError::Composio {
            message: "synthetic".into(),
        });
        assert_eq!(log.observe("a", &outage), Window::Clear);
        assert_eq!(log.observe("a", &limited()), Window::Waiting);
        assert_eq!(log.observe("a", &Ok(())), Window::Left);
        assert_eq!(log.observe("a", &Ok(())), Window::Clear);
        assert_eq!(log.observe("a", &limited()), Window::Entered);
    }
}
