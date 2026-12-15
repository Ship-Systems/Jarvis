//! Approval targeting on the WhatsApp control chat: a bare verb never guesses
//! between several live cards, and a quoted card is the one acted on.
use async_trait::async_trait;
use augmentagent_approval_discord::{ApprovalActionHandler, ApprovalActionOutcome, ApprovalBroker};
use augmentagent_channel_whatsapp::{WaClient, WaMessage, WhatsappControlConfig, WhatsappControlSurface};
use augmentagent_store::approval_cards::ApprovalCardState;
use augmentagent_phone::{tools::ToolServer, DialRequest, OwnerLink, PhoneConfig, PhoneService, ProviderError, SystemClock, Telephony};
use augmentagent_store::owner::ControlConversationKind;
use augmentagent_store::{ActionStatus, Email, Store, SurfaceAccountRef, SurfaceConversationRef, SurfaceOwnerRef, SurfacePlatform};

struct NoPhone;
#[async_trait]
impl Telephony for NoPhone {
    async fn create(&self, _: DialRequest) -> Result<String, ProviderError> { Ok("fixture".into()) }
    async fn hangup(&self, _: &str) -> Result<(), ProviderError> { Ok(()) }
}
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

const CHAT: &str = "12025550111@s.whatsapp.net";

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
    // The admitted owner, writing from another of their devices.
    serde_json::from_value(json!({"id":id,"chat":CHAT,"sender":"12025550111:8@s.whatsapp.net",
        "text":text,"timestamp":1,"from_me":true,"agent_outbound":false,"quoted_message_id":quoted}))
    .unwrap()
}

struct Fixture {
    _dir: tempfile::TempDir,
    store: Arc<Store>,
    actions: Arc<Actions>,
    sent: Arc<Mutex<Vec<String>>>,
    control: WhatsappControlSurface,
    first: String,
    second: String,
}

/// A pending draft that exists in the store, as the approval flow requires.
fn pending_draft(store: &Store, id: &str, draft: &str) -> String {
    let email = email(id);
    store.upsert_email(&email).unwrap();
    store
        .log_action(&email.message_id, None, &email.from, "", Some(&email.body), Some(draft), ActionStatus::Pending)
        .unwrap()
}

async fn surface() -> Fixture {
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
    let linked = augmentagent_channel_whatsapp::Jid::new("12025550111:2@s.whatsapp.net");
    let account = SurfaceAccountRef::new(SurfacePlatform::new("whatsapp").unwrap(), "device:12025550111").unwrap();
    let owner = SurfaceOwnerRef::new(account.clone(), linked.bare()).unwrap();
    store.bind_surface_owner(&owner, 1).unwrap();
    let conversation = SurfaceConversationRef::new(account, linked.bare(), None).unwrap();
    store.set_surface_control_conversation(&conversation, ControlConversationKind::Direct, 1).unwrap();
    let service = Arc::new(PhoneService::new(store.clone(), Arc::new(NoPhone), Arc::new(SystemClock),
        PhoneConfig::new(true, "https://phone.example.test", "fixture-secret-at-least-32-bytes",
            vec![OwnerLink { surface_owner: owner, owner_id: "fixture-owner".into() }]).unwrap()));
    let tools = ToolServer::start(service).await.unwrap();
    let actions = Arc::new(Actions::default());
    let control = WhatsappControlSurface::new(
        client,
        store.clone(),
        WhatsappControlConfig { control_chat_jid: CHAT.into() },
        Some(actions.clone()),
        None,
    )
    .with_phone_tools(linked, tools)
    .unwrap();
    let first = pending_draft(&store, "m1", "Thursday works.");
    let second = pending_draft(&store, "m2", "Friday works.");
    control.post_approval(&first, &email("m1"), "Thursday works.").await.unwrap();
    control.post_approval(&second, &email("m2"), "Friday works.").await.unwrap();
    Fixture { _dir: dir, store, actions, sent, control, first, second }
}

#[tokio::test]
async fn bare_approve_with_two_pending_drafts_acts_on_neither() {
    let f = surface().await;
    assert!(f.control.handle_control_message(&owner_says("a", "approve", "")).await.unwrap());
    assert!(f.actions.approved.lock().unwrap().is_empty());
    assert!(f.sent.lock().unwrap().last().unwrap().contains("More than one draft is pending"));

    // Replying to the second card targets exactly that draft.
    assert!(f.control.handle_control_message(&owner_says("b", "approve", "card-2")).await.unwrap());
    assert_eq!(*f.actions.approved.lock().unwrap(), vec![f.second.clone()]);
}

#[tokio::test]
async fn a_scheduled_draft_keeps_its_card_live_for_reschedule() {
    let f = surface().await;
    let later = format!("schedule {} tomorrow 9am", &f.first[..8]);
    assert!(f.control.handle_control_message(&owner_says("c", &later, "")).await.unwrap());
    assert_eq!(*f.actions.scheduled.lock().unwrap(), vec![f.first.clone()], "{:?}", f.sent.lock().unwrap());
    let cards = f.store
        .approval_cards_for_action(&SurfacePlatform::new("whatsapp").unwrap(), &f.first)
        .unwrap();
    assert!(cards.iter().any(|card| card.state == ApprovalCardState::Live), "{cards:?}");
}
