//! #2405 — a text asking for something by a time raises an owner alert beside
//! its reply card. One test, because the policy is read from the environment.
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use augmentagent_approval_discord::{ApprovalBroker, ApprovalError};
use augmentagent_channel_core::{dm_alert::POLICY_ENV, Reasoner, ReasonerOpts};
use augmentagent_channel_imessage::{
    synthetic_imessage_email, Conversation, ImessageReplier, ImessageReplyConfig, MessageEntry,
    PollDelta,
};
use augmentagent_store::{Email, Store};

const PHONE: &str = "+15555550100"; // pii-ok synthetic
const ASK: &str = "Can you send me the signed lease? The office closes for good tonight.";

struct Scripted(Mutex<VecDeque<String>>, Mutex<Vec<String>>);
#[async_trait::async_trait]
impl Reasoner for Scripted {
    async fn call(&self, opts: &ReasonerOpts, message: &str) -> anyhow::Result<String> {
        if opts
            .system_prompt
            .starts_with("You select evidence for a messaging draft")
        {
            return Ok(r#"{"action":"ready","facts":[],"gaps":[]}"#.into());
        }
        self.1.lock().unwrap().push(message.to_string());
        Ok(self
            .0
            .lock()
            .unwrap()
            .pop_front()
            .expect("unexpected model call"))
    }
}

#[derive(Default)]
struct Cards(Mutex<usize>);
#[async_trait::async_trait]
impl ApprovalBroker for Cards {
    async fn post_approval(&self, _: &str, _: &Email, _: &str) -> Result<(), ApprovalError> {
        *self.0.lock().unwrap() += 1;
        Ok(())
    }
    async fn post_flag_notice(&self, _: &Email, _: &str) -> Result<(), ApprovalError> {
        Ok(())
    }
}

struct Outcome {
    cards: usize,
    skipped: usize,
    alerts: Vec<String>,
    assessed: i64,
    failures: i64,
    triage_prompt: String,
}

async fn run(
    policy: Option<&str>,
    chat: &str,
    entries: &[(&str, &str)],
    replies: &[&str],
) -> Outcome {
    match policy {
        Some(policy) => std::env::set_var(POLICY_ENV, policy),
        None => std::env::remove_var(POLICY_ENV),
    }
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(Store::open(dir.path().join("data.db")).unwrap());
    store.allow_imessage_inbound(chat).unwrap();
    let group = chat != PHONE;
    let conversation = Conversation {
        identifier: chat.into(),
        dir: "d".into(),
        title: "Alex".into(),
        participants: if group {
            vec![PHONE.into(), "+15555550101".into()]
        } else {
            vec![PHONE.into()]
        }, // pii-ok synthetic
        service: "iMessage".into(),
        ..Default::default()
    };
    let new_entries: Vec<_> = entries
        .iter()
        .enumerate()
        .map(|(i, (sender, body))| {
            (
                i + 3,
                MessageEntry {
                    timestamp: "2026-09-29T12:00:00-04:00".into(),
                    sender: (*sender).into(),
                    body: (*body).into(),
                    attachments: vec![],
                },
            )
        })
        .collect();
    for (idx, e) in &new_entries {
        store
            .upsert_email(&synthetic_imessage_email(&conversation, *idx, e))
            .unwrap();
    }
    let reasoner = Arc::new(Scripted(
        Mutex::new(replies.iter().map(|r| r.to_string()).collect()),
        Mutex::default(),
    ));
    let cards = Arc::new(Cards::default());
    let replier = ImessageReplier {
        store: store.clone(),
        reasoner: reasoner.clone(),
        approvals: cards.clone(),
        config: ImessageReplyConfig::default(),
    };
    let stats = replier
        .handle_deltas(&[PollDelta {
            conversation,
            new_entries,
            first_run: false,
        }])
        .await;
    assert_eq!(stats.errors, 0, "{stats:?}");
    let count = |table: &str| {
        store
            .with_conn(|c| c.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0)))
            .unwrap()
    };
    let alerts = store
        .with_conn(|c| {
            let mut q = c.prepare("SELECT id FROM owner_alerts")?;
            let rows = q.query_map([], |r| r.get(0))?;
            rows.collect()
        })
        .unwrap();
    let triage_prompt = reasoner.1.lock().unwrap()[0].clone();
    let cards = *cards.0.lock().unwrap();
    Outcome {
        cards,
        skipped: stats.skipped,
        alerts,
        assessed: count("owner_alert_assessments"),
        failures: count("owner_alert_assessment_failures"),
        triage_prompt,
    }
}

fn triage(decision: &str, evidence: &str) -> String {
    serde_json::json!({"decision":decision,"reason":"asked","alert":{
        "action":"Send the signed lease","reason":"The office is closing","urgency":"high",
        "request_evidence":evidence,"consequence_evidence":"The office closes for good tonight"}})
    .to_string()
}

#[tokio::test]
async fn an_urgent_text_alerts_alongside_its_card_and_only_when_opted_in() {
    let ask = triage("reply", "Can you send me the signed lease?");
    let on = Some("imessage=priority");

    let out = run(on, PHONE, &[(PHONE, ASK)], &[&ask, "On it."]).await;
    assert_eq!(
        (out.cards, out.alerts.as_slice()),
        (1, &[format!("imessage:{PHONE}:3")][..])
    );
    assert!(
        out.triage_prompt.contains("Owner-alert context"),
        "{}",
        out.triage_prompt
    );

    // The alert does not depend on the card, nor the card on the alert.
    let out = run(
        on,
        PHONE,
        &[(PHONE, ASK)],
        &[&triage("skip", "Can you send me the signed lease?")],
    )
    .await;
    assert_eq!((out.cards, out.skipped, out.alerts.len()), (0, 1, 1));
    let out = run(
        on,
        PHONE,
        &[(PHONE, ASK)],
        &[r#"{"decision":"reply","alert":null}"#, "On it."],
    )
    .await;
    assert_eq!((out.cards, out.alerts.len(), out.assessed), (1, 0, 1));
    let out = run(
        on,
        PHONE,
        &[(PHONE, ASK)],
        &[r#"{"decision":"reply","alert":"yes"}"#, "On it."],
    )
    .await;
    assert_eq!(
        (out.cards, out.alerts.len(), out.failures),
        (1, 0, 1),
        "an unusable alert never costs the card"
    );

    // The owner's own words in the same thread are not the contact's request.
    let own = triage("reply", "please chase the landlord today");
    let out = run(
        on,
        PHONE,
        &[
            ("me", "please chase the landlord today"),
            (PHONE, "ok. The office closes for good tonight"),
        ],
        &[&own, "Thanks."],
    )
    .await;
    assert_eq!((out.cards, out.alerts.len(), out.assessed), (1, 0, 1));

    // Off, unset, another platform, or a group: exactly the old triage.
    for (policy, chat) in [
        (None, PHONE),
        (Some("imessage=off"), PHONE),
        (Some("whatsapp=all"), PHONE),
        (Some("imessage=all"), "chat123"),
    ] {
        let out = run(policy, chat, &[(PHONE, ASK)], &[&ask, "On it."]).await;
        assert_eq!(
            (out.cards, out.alerts.len(), out.assessed),
            (1, 0, 0),
            "{policy:?} {chat}"
        );
        assert!(
            !out.triage_prompt.contains("Owner-alert context"),
            "{policy:?} {chat}"
        );
    }

    // A handle too long for an alert ID still alerts.
    let long = format!("{}@example.test", "a".repeat(90));
    std::env::set_var(POLICY_ENV, "imessage=all");
    let store = Store::open(":memory:").unwrap();
    let email = Email {
        message_id: format!("imessage:{long}:3"),
        from: long,
        body: ASK.into(),
        platform: "imessage".into(),
        ..blank()
    };
    augmentagent_channel_email::dm_assessment::assess(&store, &email, &ask, None);
    let id: String = store
        .with_conn(|c| c.query_row("SELECT id FROM owner_alerts", [], |r| r.get(0)))
        .unwrap();
    assert!(id.starts_with("imessage:") && id.len() <= 80, "{id}");
    std::env::remove_var(POLICY_ENV);
}

fn blank() -> Email {
    Email {
        message_id: String::new(),
        thread_id: None,
        from: String::new(),
        to: String::new(),
        cc: String::new(),
        attachments: vec![],
        subject: String::new(),
        body: String::new(),
        date: String::new(),
        account_entity_id: None,
        platform: String::new(),
        kind: "dm".into(),
    }
}
