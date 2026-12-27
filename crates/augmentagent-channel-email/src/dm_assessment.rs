//! #2405 — evidence-based owner-alert assessment for 1:1 chat channels.
//!
//! The chat's triage call already returns the `alert` field; these two calls
//! give the model the owner's context for it and store what it supports. Off
//! unless `AUGMENTAGENT_ALERT_DM_POLICY` names the platform, and never allowed
//! to change or fail the triage it rides on.

use std::path::Path;

use augmentagent_channel_core::dm_alert::{dashboard_history_url, DmAlertMode, DmAlertPolicy};
use augmentagent_store::{Email, Store};
use sha2::{Digest, Sha256};
use tracing::warn;

use crate::owner_alerts::{persist_assessment_for_source, prompt_context_with_wiki, AlertSource};

const MAX_ALERT_ID: usize = 80;

fn enabled(platform: &str) -> bool {
    DmAlertPolicy::from_env().mode(platform) != DmAlertMode::Off
}

/// Owner-alert context to append to a 1:1 message's triage prompt; empty when
/// the platform is not opted in.
pub fn prompt_context(store: &Store, email: &Email, wiki: Option<&Path>) -> String {
    if !enabled(&email.platform) {
        return String::new();
    }
    let now = chrono::Utc::now().timestamp_millis();
    prompt_context_with_wiki(store, email, wiki, now).unwrap_or_else(|error| {
        warn!(message_id = %email.message_id, "owner-alert context unavailable: {error:#}");
        String::new()
    })
}

/// Store the alert `raw`, the triage response, supports. `email.body` must
/// hold only what the contact wrote: quoted evidence is checked against it.
pub fn assess(store: &Store, email: &Email, raw: &str, wiki: Option<&Path>) {
    if !enabled(&email.platform) {
        return;
    }
    let now = chrono::Utc::now().timestamp_millis();
    let id = source_id(email);
    let url = dashboard_history_url();
    let source = Some(AlertSource { id: &id, url: &url });
    if let Err(error) = persist_assessment_for_source(store, email, raw, source, wiki, now) {
        warn!(message_id = %email.message_id, "owner-alert assessment failed: {error:#}");
        if let Err(error) = store.record_owner_alert_assessment_failure(&email.message_id, now) {
            warn!(message_id = %email.message_id, "assessment failure not recorded: {error}");
        }
    }
}

/// `<platform>:<conversation>:<message>`, or a digest of it when a long handle
/// would not fit an alert ID.
fn source_id(email: &Email) -> String {
    let platform = &email.platform;
    let message = email.message_id.as_str();
    let rest = [format!("{platform}:"), "wa:".to_string()]
        .iter()
        .find_map(|prefix| message.strip_prefix(prefix.as_str()))
        .unwrap_or(message);
    let id = format!("{platform}:{rest}");
    if id.len() <= MAX_ALERT_ID {
        return id;
    }
    let digest = format!("{:x}", Sha256::digest(id.as_bytes()));
    format!("{platform}:{}", &digest[..40])
}
