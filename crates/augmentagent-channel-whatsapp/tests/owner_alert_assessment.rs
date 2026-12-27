//! #2405 — a personal WhatsApp message asking for something urgent raises an
//! owner alert; group and broadcast traffic never does. One test, because the
//! policy is read from the environment.
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use augmentagent_approval_discord::{ApprovalBroker, ApprovalError};
use augmentagent_channel_core::{dm_alert::POLICY_ENV, Reasoner, ReasonerOpts};
use augmentagent_channel_whatsapp::{WaMessage, WhatsappChannel, WhatsappChannelConfig};
use augmentagent_store::{Email, Store, SubscriptionMode};

const CHAT: &str = "12025550111@s.whatsapp.net";
const GROUP: &str = "120363001234567890@g.us";

/// Skips every message, always claiming the same supported alert.
struct Triage(Mutex<Vec<String>>);
#[async_trait]
impl Reasoner for Triage {
    async fn call(&self, _: &ReasonerOpts, message: &str) -> anyhow::Result<String> {
        self.0.lock().unwrap().push(message.to_string());
        Ok(
            serde_json::json!({"decision":"skip","reason":"handled","alert":{
            "action":"Send the signed lease","reason":"The office is closing","urgency":"high",
            "request_evidence":"Can you send me the signed lease?",
            "consequence_evidence":"The office closes for good tonight"}})
            .to_string(),
        )
    }
}

struct NoCards;
#[async_trait]
impl ApprovalBroker for NoCards {
    async fn post_approval(&self, _: &str, _: &Email, _: &str) -> Result<(), ApprovalError> {
        Ok(())
    }
    async fn post_flag_notice(&self, _: &Email, _: &str) -> Result<(), ApprovalError> {
        Ok(())
    }
}

/// (skipped, alert IDs, assessments, triage prompts) after one message.
async fn run(policy: Option<&str>, chat: &str) -> (usize, Vec<String>, i64, Vec<String>) {
    match policy {
        Some(policy) => std::env::set_var(POLICY_ENV, policy),
        None => std::env::remove_var(POLICY_ENV),
    }
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(Store::open(dir.path().join("data.db")).unwrap());
    store.allow_whatsapp_inbound(CHAT).unwrap();
    store
        .upsert_subscription(
            "whatsapp",
            GROUP,
            "synthetic group",
            SubscriptionMode::Priority,
            None,
        )
        .unwrap();
    let reasoner = Arc::new(Triage(Mutex::default()));
    let channel = WhatsappChannel::new(
        store.clone(),
        reasoner.clone(),
        Arc::new(NoCards),
        None,
        WhatsappChannelConfig {
            dry_run: false,
            poll_interval: Duration::from_secs(1),
            wiki_root: None,
            wiki_schema_path: None,
            skill_dir: dir.path().into(),
            phone: "15559998888".into(),
        },
    );
    let message: WaMessage =
        serde_json::from_value(serde_json::json!({"id":"3EB0ABCDEF","chat":chat,
        "sender":"12025550122@s.whatsapp.net","timestamp":1_776_630_000,"from_me":false,
        "text":"Can you send me the signed lease? The office closes for good tonight."}))
        .unwrap();
    channel.inbox_handle().lock().await.push(message);
    let out = channel.poll_once().await.unwrap();
    assert_eq!(out.errors, 0, "{out:?}");
    let alerts = store
        .with_conn(|c| {
            let mut q = c.prepare("SELECT id FROM owner_alerts")?;
            let rows = q.query_map([], |r| r.get(0))?;
            rows.collect()
        })
        .unwrap();
    let assessed = store
        .with_conn(|c| {
            c.query_row("SELECT COUNT(*) FROM owner_alert_assessments", [], |r| {
                r.get(0)
            })
        })
        .unwrap();
    let prompts = reasoner.0.lock().unwrap().clone();
    (out.skipped, alerts, assessed, prompts)
}

#[tokio::test]
async fn an_urgent_personal_message_alerts_only_when_opted_in_and_never_from_a_group() {
    let on = Some("whatsapp=priority");
    let (skipped, alerts, assessed, prompts) = run(on, CHAT).await;
    assert_eq!((skipped, assessed), (1, 1), "the skip stands");
    assert_eq!(alerts, [format!("whatsapp:{CHAT}:3EB0ABCDEF")]);
    assert!(prompts[0].contains("Owner-alert context"));

    for (policy, chat) in [
        (None, CHAT),
        (Some("whatsapp=off"), CHAT),
        (Some("imessage=all"), CHAT),
        (on, GROUP),
    ] {
        let (skipped, alerts, assessed, prompts) = run(policy, chat).await;
        assert_eq!(
            (skipped, alerts.len(), assessed),
            (1, 0, 0),
            "{policy:?} {chat}"
        );
        assert!(
            !prompts[0].contains("Owner-alert context"),
            "{policy:?} {chat}"
        );
    }
    let (_, alerts, _, prompts) = run(on, "1234567890@broadcast").await;
    assert!(
        alerts.is_empty() && prompts.is_empty(),
        "broadcasts are never triaged"
    );
    std::env::remove_var(POLICY_ENV);
}
