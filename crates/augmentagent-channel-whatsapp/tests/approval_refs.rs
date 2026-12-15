//! Approval targeting on the WhatsApp control chat: a bare verb never guesses
//! between several live cards, and a quoted card is the one acted on.
use async_trait::async_trait;
use augmentagent_approval_discord::{ApprovalActionHandler, ApprovalActionOutcome, ApprovalBroker};
use augmentagent_channel_whatsapp::{WaClient, WaMessage, WhatsappControlConfig, WhatsappControlSurface};
use augmentagent_store::approval_cards::ApprovalCardState;
use augmentagent_store::{Email, Store, SurfacePlatform};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

const CHAT: &str = "12025550111@s.whatsapp.net";
const FIRST: &str = "aaaaaa11-0000-0000-0000-000000000001";
const SECOND: &str = "bbbbbb22-0000-0000-0000-000000000002";

#[derive(Default)]
struct Actions {
    approved: Mutex<Vec<String>>,
    scheduled: Mutex<Vec<String>>,
}

#[async_trait]
impl ApprovalActionHandler for Actions {
    async fn approve(&self, id: &str) -> ApprovalActionOutcome {
        self.approved.lock().unwrap().push(id.into());
        ApprovalActionOutcome::Approved
    }
    async fn revise(&self, _: &str, _: &str) -> ApprovalActionOutcome {
        ApprovalActionOutcome::Failed { message: "unused".into() }
    }
    async fn skip(&self, _: &str) -> ApprovalActionOutcome {
        ApprovalActionOutcome::Skipped
    }
    async fn is_resolved(&self, _: &str) -> bool {
        false
    }
    async fn schedule(&self, id: &str, at_ms: i64) -> ApprovalActionOutcome {
        self.scheduled.lock().unwrap().push(id.into());
        ApprovalActionOutcome::Scheduled { at_ms, local: "tomorrow at 9am".into() }
    }
}

fn email(id: &str) -> Email {
    Email {
        attachments: vec![],
        to: String::new(),
        cc: String::new(),
        message_id: format!("wa:{CHAT}:{id}"),
        thread_id: None,
        from: "Contact <whatsapp:12025550122@s.whatsapp.net>".into(),
        subject: String::new(),
        body: "are we on for thursday?".into(),
        date: String::new(),
        account_entity_id: Some("whatsapp:device:12025550111".into()),
        platform: "whatsapp".into(),
        kind: "dm".into(),
    }
}

fn owner_says(id: &str, text: &str, quoted: &str) -> WaMessage {
    serde_json::from_value(json!({"id":id,"chat":CHAT,"sender":CHAT,"text":text,"timestamp":1,
        "from_me":false,"quoted_message_id":quoted}))
    .unwrap()
}

async fn surface() -> (tempfile::TempDir, Arc<Store>, Arc<Actions>, Arc<Mutex<Vec<String>>>, WhatsappControlSurface) {
    std::env::set_var("AUGMENTAGENT_WHATSAPP_CONTROL_ENABLED", "1");
    let dir = tempfile::tempdir().unwrap();
    let listener = tokio::net::UnixListener::bind(dir.path().join("wa.sock")).unwrap();
    let (events, _) = tokio::sync::mpsc::channel(8);
    let client = WaClient::connect(dir.path().join("wa.sock"), events).await.unwrap();
    let (peer, _) = listener.accept().await.unwrap();
    let sent = Arc::new(Mutex::new(Vec::new()));
    let out = sent.clone();
    tokio::spawn(async move {
        let (read, mut write) = peer.into_split();
        let mut lines = BufReader::new(read).lines();
        let mut next = 0;
        while let Ok(Some(line)) = lines.next_line().await {
            let request: Value = serde_json::from_str(&line).unwrap();
            next += 1;
            out.lock().unwrap().push(request["params"]["text"].as_str().unwrap_or_default().to_string());
            let reply = json!({"version":1,"request_id":request["request_id"],"ok":true,
                "result":{"message_id":format!("card-{next}")}});
            let _ = write.write_all(format!("{reply}\n").as_bytes()).await;
        }
    });
    let store = Arc::new(Store::open(dir.path().join("db")).unwrap());
    store.allow_whatsapp_outbound(CHAT).unwrap();
    let actions = Arc::new(Actions::default());
    let control = WhatsappControlSurface::new(
        client,
        store.clone(),
        WhatsappControlConfig { control_chat_jid: CHAT.into() },
        Some(actions.clone()),
        None,
    );
    control.post_approval(FIRST, &email("m1"), "Thursday works.").await.unwrap();
    control.post_approval(SECOND, &email("m2"), "Friday works.").await.unwrap();
    (dir, store, actions, sent, control)
}

#[tokio::test]
async fn bare_approve_with_two_pending_drafts_acts_on_neither() {
    let (_dir, _store, actions, sent, control) = surface().await;
    assert!(control.handle_control_message(&owner_says("a", "approve", "")).await.unwrap());
    assert!(actions.approved.lock().unwrap().is_empty());
    assert!(sent.lock().unwrap().last().unwrap().contains("More than one draft is pending"));

    // Replying to the second card targets exactly that draft.
    assert!(control.handle_control_message(&owner_says("b", "approve", "card-2")).await.unwrap());
    assert_eq!(*actions.approved.lock().unwrap(), vec![SECOND.to_string()]);
}

#[tokio::test]
async fn a_scheduled_draft_keeps_its_card_live_for_reschedule() {
    let (_dir, store, actions, _sent, control) = surface().await;
    let later = "schedule aaaaaa11 tomorrow at 9am";
    assert!(control.handle_control_message(&owner_says("c", later, "")).await.unwrap());
    assert_eq!(*actions.scheduled.lock().unwrap(), vec![FIRST.to_string()]);
    let cards = store
        .approval_cards_for_action(&SurfacePlatform::new("whatsapp").unwrap(), FIRST)
        .unwrap();
    assert!(cards.iter().any(|card| card.state == ApprovalCardState::Live), "{cards:?}");
}
