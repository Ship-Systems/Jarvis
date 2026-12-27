//! Owner queries on the WhatsApp control surface run through the shared
//! surface turn runner, so a redelivered message replays instead of rerunning.
use async_trait::async_trait;
use augmentagent_approval_discord::{AuditCtx, QueryHandler};
use augmentagent_channel_whatsapp::{
    Jid, WaClient, WaMessage, WhatsappControlConfig, WhatsappControlSurface,
    FINISHED_BEFORE_RESTART_REPLY,
};
use augmentagent_phone::{
    tools::ToolServer, DialRequest, OwnerLink, PhoneConfig, PhoneService, ProviderError,
    SystemClock, Telephony,
};
use augmentagent_store::owner::ControlConversationKind;
use augmentagent_store::{
    Store, SurfaceAccountRef, SurfaceConversationRef, SurfaceOwnerRef, SurfacePlatform,
    SurfaceTurnRef, SurfaceTurnStatus,
};
use serde_json::json;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

#[derive(Default)]
struct CountingQuery(AtomicUsize);

#[async_trait]
impl QueryHandler for CountingQuery {
    async fn answer(&self, _: &AuditCtx, _: &str) -> anyhow::Result<String> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok("owner reply".into())
    }
}

struct NoPhone;

#[async_trait]
impl Telephony for NoPhone {
    async fn create(&self, _: DialRequest) -> Result<String, ProviderError> {
        Ok("fixture".into())
    }
    async fn hangup(&self, _: &str) -> Result<(), ProviderError> {
        Ok(())
    }
}

fn owner_message(id: &str, text: &str) -> WaMessage {
    serde_json::from_value(json!({"id":id,"chat":"12025550111@s.whatsapp.net",
        "sender":"12025550111:8@s.whatsapp.net","text":text,"timestamp":1,
        "from_me":true,"agent_outbound":false}))
    .unwrap()
}

#[tokio::test]
async fn owner_query_is_a_durable_turn_and_redelivery_replays_without_rerunning() {
    std::env::set_var("AUGMENTAGENT_WHATSAPP_CONTROL_ENABLED", "1");
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(Store::open(dir.path().join("db")).unwrap());
    let linked = Jid::new("12025550111:2@s.whatsapp.net");
    let account = SurfaceAccountRef::new(
        SurfacePlatform::new("whatsapp").unwrap(),
        "device:12025550111",
    )
    .unwrap();
    let owner = SurfaceOwnerRef::new(account.clone(), linked.bare()).unwrap();
    store.bind_surface_owner(&owner, 1).unwrap();
    let conversation = SurfaceConversationRef::new(account, linked.bare(), None).unwrap();
    store
        .set_surface_control_conversation(&conversation, ControlConversationKind::Direct, 1)
        .unwrap();
    store.allow_whatsapp_outbound(&linked.bare()).unwrap();
    let service = Arc::new(PhoneService::new(
        store.clone(),
        Arc::new(NoPhone),
        Arc::new(SystemClock),
        PhoneConfig::new(
            true,
            "https://phone.example.test",
            "fixture-secret-at-least-32-bytes",
            vec![OwnerLink { surface_owner: owner.clone(), owner_id: "fixture-owner".into() }],
        )
        .unwrap(),
    ));
    let tools = ToolServer::start(service).await.unwrap();

    let socket = dir.path().join("wa.sock");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    let (events, _rx) = tokio::sync::mpsc::channel(8);
    let client = WaClient::connect(&socket, events).await.unwrap();
    let (peer, _) = listener.accept().await.unwrap();
    let replies = Arc::new(Mutex::new(Vec::<String>::new()));
    let out = replies.clone();
    tokio::spawn(async move {
        let (read, mut write) = peer.into_split();
        let mut lines = BufReader::new(read).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let request: serde_json::Value = serde_json::from_str(&line).unwrap();
            if let Some(text) = request["params"]["text"].as_str() {
                out.lock().unwrap().push(text.to_string());
            }
            let reply = json!({"version":1,"request_id":request["request_id"],"ok":true,
                "result":{"message_id":"fixture"}});
            let _ = write.write_all(format!("{reply}\n").as_bytes()).await;
        }
    });

    let query = Arc::new(CountingQuery::default());
    let surface = WhatsappControlSurface::new(
        client,
        store.clone(),
        WhatsappControlConfig { control_chat_jid: linked.bare() },
        None,
        Some(query.clone()),
    )
    .with_phone_tools(linked, tools)
    .unwrap();

    let message = owner_message("turn-1", "what's on today?");
    assert!(surface.handle_control_message(&message).await.unwrap());
    assert_eq!(query.0.load(Ordering::SeqCst), 1);
    assert!(replies.lock().unwrap().iter().any(|text| text == "owner reply"));
    let turn = SurfaceTurnRef::new(conversation, message.stable_id()).unwrap();
    let state = store.surface_turn_state(&turn).unwrap().expect("owner query left no durable turn");
    assert_eq!(state.status, SurfaceTurnStatus::Complete);

    // The same message delivered again (sidecar replay after a restart) is
    // not run a second time. Its answer parts are already in the durable
    // answer outbox (#2728) under this message's id, so nothing new is sent:
    // neither a second answer nor a "the answer was lost" notice, which
    // would be false.
    let sent_before = replies.lock().unwrap().len();
    assert!(surface.handle_control_message(&message).await.unwrap());
    assert_eq!(query.0.load(Ordering::SeqCst), 1);
    let replies = replies.lock().unwrap();
    assert_eq!(replies.len(), sent_before, "{replies:?}");
    assert!(!replies.iter().any(|text| text == FINISHED_BEFORE_RESTART_REPLY));
}
