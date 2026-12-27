//! Follow-ups: remind the owner about someone unless they replied (#3674).
//!
//! Separate from the signal rules on purpose: the owner asked for these, so
//! the nudge switch, cap, snooze, mute and phone-call proposals don't apply.
//! Delivery is at least once: a crash between posting and saving can repeat a
//! notice.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use augmentagent_approval_discord::ApprovalBroker;
use augmentagent_store::follow_ups::{FollowUp, FollowUpStatus};
use augmentagent_store::{Email, Store};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

pub const TICK: Duration = Duration::from_secs(5 * 60);
/// How long to keep trying when no email account can be checked.
pub const CHECK_RETRY_MS: i64 = 6 * 60 * 60 * 1000;

/// One message found in a mailbox.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FoundMail {
    pub subject: String,
    pub at_ms: i64,
}

/// One connected account's answer.
#[derive(Debug, Clone)]
pub struct AccountCheck {
    /// The mailbox address, as the owner knows it.
    pub account: String,
    pub found: Result<Vec<FoundMail>, String>,
}

/// Searches every active email account, read mail included.
#[async_trait]
pub trait ReplySearch: Send + Sync {
    /// Mail from any of `addresses` since `since_ms`, one entry per account.
    async fn mail_from(&self, addresses: &[String], since_ms: i64) -> Vec<AccountCheck>;
}

/// Calendar responses and automatic replies are not the person answering.
/// Known limit: one with any other subject counts as a reply.
pub fn is_automatic(subject: &str) -> bool {
    let subject = subject.trim_start().to_lowercase();
    [
        "accepted:",
        "declined:",
        "tentative:",
        "automatic reply",
        "auto-reply",
        "out of office",
    ]
    .iter()
    .any(|prefix| subject.starts_with(prefix))
}

/// What one pass did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FollowUpReport {
    pub replied: usize,
    pub reminded: usize,
    /// Due, but left open for a later pass.
    pub waiting: usize,
}

pub struct FollowUpRunner {
    store: Arc<Store>,
    broker: Arc<dyn ApprovalBroker>,
    mail: Arc<dyn ReplySearch>,
    dry_run: bool,
}

impl FollowUpRunner {
    pub fn new(
        store: Arc<Store>,
        broker: Arc<dyn ApprovalBroker>,
        mail: Arc<dyn ReplySearch>,
        dry_run: bool,
    ) -> Self {
        Self {
            store,
            broker,
            mail,
            dry_run,
        }
    }

    pub async fn run(&self, shutdown: CancellationToken) -> anyhow::Result<()> {
        let mut ticker = tokio::time::interval(TICK);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = shutdown.cancelled() => return Ok(()),
                _ = ticker.tick() => {}
            }
            match self.check(crate::store_ext::now_ms()).await {
                Ok(report) if report == FollowUpReport::default() => {}
                Ok(report) => info!(?report, dry_run = self.dry_run, "follow-ups checked"),
                Err(e) => warn!("follow-up check failed: {e:#}"),
            }
        }
    }

    /// Settle every due follow-up as of `now_ms`.
    pub async fn check(&self, now_ms: i64) -> anyhow::Result<FollowUpReport> {
        let mut report = FollowUpReport::default();
        for due in self.store.open_follow_ups(Some(now_ms))? {
            // One bad row must not hold up the others.
            match self.settle(&due, now_ms).await {
                Ok(Settled::Replied) => report.replied += 1,
                Ok(Settled::Reminded) => report.reminded += 1,
                Ok(Settled::Waiting) => report.waiting += 1,
                Err(e) => {
                    report.waiting += 1;
                    warn!(id = %due.id, "follow-up not settled, will retry: {e:#}");
                }
            }
        }
        Ok(report)
    }

    async fn settle(&self, f: &FollowUp, now_ms: i64) -> anyhow::Result<Settled> {
        let people = self.store.people_for_handles(&f.handles)?;
        for person in &people {
            if self.replied_since(person, f.created_at_ms, now_ms)? {
                return self.close(f, Settled::Replied, now_ms);
            }
        }
        // Checked before searching mail: nothing could be posted anyway.
        if !self.broker.is_available() || !self.broker.can_post_notices() {
            return Ok(Settled::Waiting);
        }

        let addresses: Vec<String> = f
            .handles
            .iter()
            .filter_map(|h| h.strip_prefix("email:").map(str::to_string))
            .collect();
        let checks = if addresses.is_empty() {
            Vec::new()
        } else {
            self.mail.mail_from(&addresses, f.created_at_ms).await
        };
        let answered = checks.iter().filter_map(|c| c.found.as_ref().ok()).flatten();
        if answered
            .into_iter()
            .any(|m| m.at_ms > f.created_at_ms && !is_automatic(&m.subject))
        {
            return self.close(f, Settled::Replied, now_ms);
        }
        let failed: Vec<&str> = checks
            .iter()
            .filter(|c| c.found.is_err())
            .map(|c| c.account.as_str())
            .collect();
        for c in &checks {
            if let Err(e) = &c.found {
                warn!(id = %f.id, "follow-up: a mailbox could not be searched: {e}");
            }
        }

        let nothing_checked = !checks.is_empty() && failed.len() == checks.len();
        if nothing_checked {
            let since = if self.dry_run {
                f.first_check_failed_at_ms.unwrap_or(now_ms)
            } else {
                self.store.follow_up_check_failed(&f.id, now_ms)?
            };
            if now_ms - since < CHECK_RETRY_MS {
                return Ok(Settled::Waiting);
            }
        }

        // Never claim silence that was not checked.
        let name = &f.person_name;
        let mut text = if people.is_empty() {
            format!("Follow up with {name}. I couldn't check for a reply.")
        } else if nothing_checked {
            format!("Follow up with {name}. I couldn't check your email for a reply.")
        } else if failed.is_empty() {
            format!("No reply from {name}.")
        } else {
            format!(
                "No reply from {name} that I can see. I couldn't check {}.",
                failed.join(", ")
            )
        };
        text.push_str(" Ask Jarvis to draft a message.");
        if !f.note.is_empty() {
            text.push('\n');
            text.push_str(&f.note);
        }
        if self.dry_run {
            info!(id = %f.id, "follow-up dry run: would remind the owner");
            return Ok(Settled::Waiting);
        }
        let notice = Email {
            attachments: Vec::new(),
            to: String::new(),
            cc: String::new(),
            message_id: format!("follow_up:{}", f.id),
            thread_id: None,
            from: name.clone(),
            subject: format!("Follow up: {name}"),
            body: text.clone(),
            date: String::new(),
            account_entity_id: None,
            platform: "proactive".into(),
            kind: "follow_up".into(),
        };
        self.broker
            .post_notice_once(&format!("follow_up:{}", f.id), &notice, &text)
            .await
            .map_err(|e| anyhow::anyhow!("notice: {e}"))?;
        self.close(f, Settled::Reminded, now_ms)
    }

    /// Whether `person` wrote after `since_ms` on any channel. The newest
    /// message decides cheaply; only then are automatic replies ruled out.
    fn replied_since(&self, person: &str, since_ms: i64, now_ms: i64) -> anyhow::Result<bool> {
        let newest = self.store.last_contact(person, now_ms)?.inbound;
        Ok(newest.is_some_and(|at| at > since_ms)
            && self
                .store
                .inbound_subjects_since(person, since_ms)?
                .iter()
                .any(|subject| !is_automatic(subject)))
    }

    fn close(&self, f: &FollowUp, as_: Settled, now_ms: i64) -> anyhow::Result<Settled> {
        let status = match as_ {
            Settled::Replied => FollowUpStatus::Replied,
            Settled::Reminded => FollowUpStatus::Reminded,
            Settled::Waiting => return Ok(as_),
        };
        if self.dry_run {
            return Ok(Settled::Waiting);
        }
        self.store.close_follow_up(&f.id, status, now_ms)?;
        Ok(as_)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Settled {
    Replied,
    Reminded,
    Waiting,
}
