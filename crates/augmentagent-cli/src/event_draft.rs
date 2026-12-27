//! #1374: write the confirming email after the event exists.
//!
//! With `AUGMENTAGENT_DRAFT_MEET_LINK=1`, `gmail compose --after-event <id>`
//! stores the email instead of posting its card. Once the owner decides the
//! event card, the daemon posts the email card: with the real Meet link when
//! the event was created with one, else with the second body, which mentions no
//! link and no invite. There is never a provisional link.
//!
//! Limits: one email per event, no attachments, no scheduled send. An owner who
//! never decides the event card gets the email when that card expires.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{ensure, Context, Result};
use augmentagent_store::Store;
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

pub const FLAG: &str = "AUGMENTAGENT_DRAFT_MEET_LINK";
pub const PLACEHOLDER: &str = "{{meet_link}}";
const POLL: Duration = Duration::from_secs(10);

pub fn enabled() -> bool {
    std::env::var(FLAG).as_deref() == Ok("1")
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Request {
    pub account: Option<String>,
    pub to: Vec<String>,
    pub cc: Vec<String>,
    pub bcc: Vec<String>,
    pub subject: String,
    pub body: String,
    pub body_without_link: String,
    pub thread_id: Option<String>,
    pub reply_to_message_id: Option<String>,
    pub reply_to_from: Option<String>,
    pub reply_to_subject: Option<String>,
    pub reply_to_body: Option<String>,
}

fn names_a_meeting_link(text: &str) -> bool {
    let text = text.to_ascii_lowercase();
    ["meet.google.com", "zoom.us/", "teams.microsoft.com"].iter().any(|host| text.contains(host))
}

impl Request {
    fn validate(&self) -> Result<()> {
        ensure!(self.body.matches(PLACEHOLDER).count() == 1, "the body must contain {PLACEHOLDER} exactly once, where the join link goes");
        ensure!(!self.body_without_link.trim().is_empty(), "--body-without-link is required: it is sent when the event is skipped or has no link");
        ensure!(!self.body_without_link.contains(PLACEHOLDER), "--body-without-link must not contain {PLACEHOLDER}");
        ensure!(!names_a_meeting_link(&self.body) && !names_a_meeting_link(&self.body_without_link), "do not write a meeting link yourself; it is taken from the created event");
        Ok(())
    }

    fn body_for(&self, link: Option<&str>) -> String {
        match link {
            Some(link) => self.body.replace(PLACEHOLDER, link),
            None => self.body_without_link.clone(),
        }
    }
}

/// The Meet link on a created event's receipt.
fn link_in(receipt: &str) -> Option<&str> {
    receipt.lines().rev().find_map(|line| line.strip_prefix("meet: ")).map(str::trim).filter(|link| link.starts_with("https://"))
}

/// Store the email until its event card is decided.
pub fn save(store: &Store, enabled: bool, event_action_id: &str, request: &Request) -> Result<()> {
    ensure!(enabled, "--after-event is off; set {FLAG}=1 for the daemon to use it");
    request.validate()?;
    let event = store.get_action_with_email(event_action_id)?.context("no such event card")?;
    ensure!(event.email.platform == "gcal" && event.email.kind == "create_event", "--after-event needs the action id of a create-event card");
    ensure!(
        store.add_event_draft(event_action_id, &serde_json::to_string(request)?, chrono::Utc::now().timestamp_millis())?,
        "an email already waits for this event"
    );
    Ok(())
}

/// Post the emails whose event was decided. `post` creates the draft and card.
pub async fn sweep<F, Fut>(store: &Store, now_ms: i64, post: F) -> Result<usize>
where
    F: Fn(Request, String) -> Fut,
    Fut: std::future::Future<Output = Result<()>>,
{
    let mut posted = 0;
    // Bounded: a failed email goes back to waiting and is due again at once.
    for _ in 0..20 {
        let Some(due) = store.claim_event_draft(now_ms)? else { break };
        let id = due.event_action_id.as_str();
        let link = due.receipt.as_deref().and_then(link_in);
        let result = match serde_json::from_str::<Request>(&due.request) {
            Ok(request) => {
                let body = request.body_for(link);
                post(request, body).await
            }
            Err(error) => Err(error.into()),
        };
        let retry = store.finish_event_draft(id, result.is_ok(), now_ms)?;
        match result {
            Ok(()) => {
                posted += 1;
                info!(event_action_id = id, has_link = link.is_some(), "posted the email that waited for an event");
            }
            Err(error) => {
                warn!(event_action_id = id, retry, "email that waited for an event was not posted: {error:#}");
                break;
            }
        }
    }
    Ok(posted)
}

/// The daemon's loop. Does nothing unless the flag is set.
pub fn spawn(store: Arc<Store>) {
    if !enabled() {
        return;
    }
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(POLL).await;
            let result = sweep(&store, chrono::Utc::now().timestamp_millis(), |r, body| {
                crate::run_gmail_compose(
                    store.clone(), r.account, r.to, r.cc, r.bcc, r.subject, Some(body), None, r.thread_id, false, true, false,
                    Vec::new(), r.reply_to_message_id, r.reply_to_from, r.reply_to_subject, r.reply_to_body, None, None,
                )
            })
            .await;
            if let Err(error) = result {
                warn!("event email sweep failed: {error:#}");
            }
        }
    });
}

/// Added to the assistant's prompt while the flag is on.
pub fn prompt_note() -> Option<&'static str> {
    enabled().then_some(NOTE)
}

const NOTE: &str = "\n\n## Confirming a meeting by email\n\nWhen the owner asks you to confirm a specific time with a named person and wants the invite to come from them, post the event card first (`augmentagent calendar create-event ... --meet true --post true`), then run `augmentagent gmail compose ... --after-event <action_id from that card>` with `{{meet_link}}` in `--body` where the join link goes and a `--body-without-link` that mentions no link and no invite. The email card appears after the owner decides the event. Never write a join link yourself. If the other side is sending the invite, compose the reply as usual.\n";

#[cfg(test)]
mod tests {
    use super::*;
    use augmentagent_store::ActionStatus;
    use std::sync::Mutex;

    fn request() -> Request {
        Request {
            account: None,
            to: vec!["pat@example.com".into()],
            cc: vec![],
            bcc: vec![],
            subject: "Tuesday".into(),
            body: "Tuesday 10 works.\nJoin: {{meet_link}}\n".into(),
            body_without_link: "Tuesday 10 works.\n".into(),
            thread_id: None,
            reply_to_message_id: None,
            reply_to_from: None,
            reply_to_subject: None,
            reply_to_body: None,
        }
    }

    async fn bodies_after(status: ActionStatus, receipt: &str) -> Vec<String> {
        let store = Store::open(":memory:").unwrap();
        let id = crate::calendar_approval_tests::proposal(&store);
        save(&store, true, &id, &request()).unwrap();
        let posted = Mutex::new(Vec::new());
        let post = |_: Request, body: String| {
            posted.lock().unwrap().push(body);
            async { Ok(()) }
        };
        assert_eq!(sweep(&store, 1, post).await.unwrap(), 0, "nothing before the owner decides");
        store.update_action_status(&id, status, Some(receipt), None).unwrap();
        assert_eq!(sweep(&store, 2, post).await.unwrap(), 1);
        assert_eq!(sweep(&store, 3, post).await.unwrap(), 0, "one card");
        posted.into_inner().unwrap()
    }

    #[tokio::test]
    async fn the_email_carries_the_created_events_link() {
        let receipt = "Intro\ncreated: https://calendar.example.test/e\nevent ID: 1\nmeet: https://meet.google.com/abc-defg-hij";
        assert_eq!(bodies_after(ActionStatus::Sent, receipt).await, ["Tuesday 10 works.\nJoin: https://meet.google.com/abc-defg-hij\n"]);
    }

    #[tokio::test]
    async fn skipped_failed_or_linkless_events_leave_no_link_and_no_placeholder() {
        let link = "meet: https://meet.google.com/abc-defg-hij";
        for (status, receipt) in [
            (ActionStatus::Rejected, link),
            (ActionStatus::Error, link),
            (ActionStatus::TimedOut, link),
            (ActionStatus::Sent, "created: https://calendar.example.test/e\nevent ID: 1"),
            (ActionStatus::Sent, "meet: not-a-link"),
        ] {
            assert_eq!(bodies_after(status, receipt).await, ["Tuesday 10 works.\n"], "{status:?} {receipt}");
        }
    }

    #[tokio::test]
    async fn a_failed_post_is_retried_and_then_given_up() {
        let store = Store::open(":memory:").unwrap();
        let id = crate::calendar_approval_tests::proposal(&store);
        save(&store, true, &id, &request()).unwrap();
        store.update_action_status(&id, ActionStatus::Rejected, None, None).unwrap();
        let tries = Mutex::new(0);
        for now in 1..=6 {
            let post = |_: Request, _: String| {
                *tries.lock().unwrap() += 1;
                async { anyhow::bail!("offline") }
            };
            assert_eq!(sweep(&store, now, post).await.unwrap(), 0);
        }
        assert_eq!(*tries.lock().unwrap(), 3);
    }

    #[test]
    fn it_is_off_by_default_and_refuses_a_body_that_could_mislead() {
        let store = Store::open(":memory:").unwrap();
        let id = crate::calendar_approval_tests::proposal(&store);
        assert!(save(&store, false, &id, &request()).unwrap_err().to_string().contains(FLAG));
        let bad = |change: fn(&mut Request)| {
            let mut r = request();
            change(&mut r);
            save(&store, true, &id, &r).is_err()
        };
        assert!(bad(|r| r.body = "no placeholder".into()));
        assert!(bad(|r| r.body.push_str(PLACEHOLDER)));
        assert!(bad(|r| r.body_without_link.clear()));
        assert!(bad(|r| r.body_without_link.push_str(PLACEHOLDER)));
        assert!(bad(|r| r.body.push_str("https://meet.google.com/made-up")));
        assert!(save(&store, true, "missing", &request()).is_err());
        save(&store, true, &id, &request()).unwrap();
        assert!(save(&store, true, &id, &request()).is_err(), "one email per event");
    }

    #[test]
    fn the_cli_needs_both_bodies_and_refuses_what_cannot_wait() {
        use clap::Parser as _;
        let base = ["augmentagent", "gmail", "compose", "--to", "a@example.com", "--subject", "s", "--body", "b"];
        let parse = |extra: &[&str]| crate::Cli::try_parse_from(base.iter().chain(extra)).is_ok();
        assert!(parse(&["--after-event", "x", "--body-without-link", "c"]));
        assert!(!parse(&["--after-event", "x"]));
        assert!(!parse(&["--body-without-link", "c"]));
        assert!(!parse(&["--after-event", "x", "--body-without-link", "c", "--attach", "f"]));
        assert!(!parse(&["--after-event", "x", "--body-without-link", "c", "--send-at", "tomorrow 9am"]));
    }
}
