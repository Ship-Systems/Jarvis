use async_trait::async_trait;
use augmentagent_approval_discord::{ApprovalActionHandler, ApprovalActionOutcome, AuditCtx, QueryHandler};
use augmentagent_channel_whatsapp::{Jid, WaClient, WaMessage, WhatsappControlConfig, WhatsappControlSurface};
use augmentagent_phone::{tools::ToolServer, DialRequest, OwnerLink, PhoneConfig, PhoneService, ProviderError, SystemClock, Telephony};
use augmentagent_store::owner::ControlConversationKind;
use augmentagent_store::{Store, SurfaceAccountRef, SurfaceConversationRef, SurfaceOwnerRef, SurfacePlatform};
use serde_json::json;
use std::sync::{Arc, Mutex, atomic::{AtomicUsize, Ordering}};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::Notify;

#[derive(Default)]
struct Queries { calls: AtomicUsize, ctx: Mutex<Option<AuditCtx>>, gate: Mutex<Option<(Arc<Notify>, Arc<Notify>)>> }
#[async_trait]
impl QueryHandler for Queries {
    async fn answer(&self, ctx: &AuditCtx, _: &str) -> anyhow::Result<String> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        *self.ctx.lock().unwrap() = Some(ctx.clone());
        let gate = self.gate.lock().unwrap().clone();
        if let Some((started, release)) = gate {
            started.notify_one();
            release.notified().await;
        }
        Ok("reply".into())
    }
    async fn answer_turn(&self, ctx: &AuditCtx, _: &str, _: &str) -> anyhow::Result<String> {
        self.answer(ctx, "").await
    }
}
#[derive(Default)]
struct Actions(AtomicUsize);
#[async_trait]
impl ApprovalActionHandler for Actions {
    async fn approve(&self, _: &str) -> ApprovalActionOutcome { self.0.fetch_add(1, Ordering::SeqCst); ApprovalActionOutcome::Approved }
    async fn revise(&self, _: &str, _: &str) -> ApprovalActionOutcome { self.0.fetch_add(1, Ordering::SeqCst); ApprovalActionOutcome::Approved }
    async fn skip(&self, _: &str) -> ApprovalActionOutcome { self.0.fetch_add(1, Ordering::SeqCst); ApprovalActionOutcome::Approved }
    async fn is_resolved(&self, _: &str) -> bool { false }
}
struct NoPhone;
#[async_trait]
impl Telephony for NoPhone {
    async fn create(&self, _: DialRequest) -> Result<String, ProviderError> { Ok("fixture".into()) }
    async fn hangup(&self, _: &str) -> Result<(), ProviderError> { Ok(()) }
}
fn message(id: &str, sender: &str, text: &str, agent_outbound: bool) -> WaMessage {
    serde_json::from_value(json!({"id":id,"chat":"12025550111@s.whatsapp.net","sender":sender,
        "text":text,"timestamp":1,"from_me":true,"agent_outbound":agent_outbound})).unwrap()
}
async fn fixture() -> (Arc<Store>, SurfaceOwnerRef, WhatsappControlSurface, Arc<Queries>, Arc<Actions>, Arc<Mutex<Vec<String>>>) {
    std::env::set_var("AUGMENTAGENT_WHATSAPP_CONTROL_ENABLED", "1");
    let dir = tempfile::tempdir().unwrap().keep();
    let store = Arc::new(Store::open(dir.join("db")).unwrap());
    let linked = Jid::new("12025550111:2@s.whatsapp.net");
    let account = SurfaceAccountRef::new(SurfacePlatform::new("whatsapp").unwrap(), "device:12025550111").unwrap();
    let owner = SurfaceOwnerRef::new(account, linked.bare()).unwrap();
    store.bind_surface_owner(&owner, 1).unwrap();
    let conversation = SurfaceConversationRef::new(owner.account().clone(), linked.bare(), None).unwrap();
    store.set_surface_control_conversation(&conversation, ControlConversationKind::Direct, 1).unwrap();
    store.allow_whatsapp_outbound(&linked.bare()).unwrap();
    let service = Arc::new(PhoneService::new(store.clone(), Arc::new(NoPhone), Arc::new(SystemClock),
        PhoneConfig::new(true, "https://phone.example.test", "fixture-secret-at-least-32-bytes",
            vec![OwnerLink { surface_owner: owner.clone(), owner_id: "fixture-owner".into() }]).unwrap()));
    let tools = ToolServer::start(service).await.unwrap();
    let socket = dir.join("wa.sock");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    let (events, _) = tokio::sync::mpsc::channel(4);
    let client = WaClient::connect(&socket, events).await.unwrap();
    let (peer, _) = listener.accept().await.unwrap();
    let replies = Arc::new(Mutex::new(Vec::new()));
    let out = replies.clone();
    tokio::spawn(async move {
        let (read, mut write) = peer.into_split();
        let mut lines = BufReader::new(read).lines();
        while let Some(line) = lines.next_line().await.unwrap() {
            let request: serde_json::Value = serde_json::from_str(&line).unwrap();
            out.lock().unwrap().push(request["params"]["text"].as_str().unwrap().to_string());
            write.write_all(format!("{}\n", json!({"version":1,"request_id":request["request_id"],"ok":true,"result":{"message_id":"fixture"}})).as_bytes()).await.unwrap();
        }
    });
    let queries = Arc::new(Queries::default());
    let actions = Arc::new(Actions::default());
    let surface = WhatsappControlSurface::new(client, store.clone(), WhatsappControlConfig { control_chat_jid: linked.bare() },
        Some(actions.clone()), Some(queries.clone())).with_phone_tools(linked, tools).unwrap();
    (store, owner, surface, queries, actions, replies)
}

#[tokio::test]
async fn contacts_and_echoes_reach_no_handler_and_cannot_approve() {
    let (_, _, surface, queries, actions, replies) = fixture().await;
    for msg in [
        message("contact", "12025550112@s.whatsapp.net", "approve", false),
        message("echo", "12025550111@s.whatsapp.net", "question", true),
        message("forged", "12025550112@s.whatsapp.net", "question", false),
    ] {
        assert!(surface.handle_control_message(&msg).await.unwrap());
    }
    assert_eq!(queries.calls.load(Ordering::SeqCst), 0);
    assert_eq!(actions.0.load(Ordering::SeqCst), 0);
    assert!(replies.lock().unwrap().is_empty());
}

#[tokio::test]
async fn owner_query_runs_with_owner_authority_and_turn_scoped_session() {
    let (_, _, surface, queries, _, _) = fixture().await;
    surface.handle_control_message(&message("turn-id", "12025550111:8@s.whatsapp.net", "question", false)).await.unwrap();
    let ctx = queries.ctx.lock().unwrap().clone().unwrap();
    assert!(ctx.owner_authorized);
    assert_eq!(ctx.session_id, "wa:12025550111@s.whatsapp.net:turn-id");
}

#[tokio::test]
async fn unbinding_while_a_query_is_running_stops_the_reply() {
    let (store, owner, surface, queries, _, replies) = fixture().await;
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    *queries.gate.lock().unwrap() = Some((started.clone(), release.clone()));
    let task = tokio::spawn(async move {
        surface.handle_control_message(&message("turn-id", "12025550111:8@s.whatsapp.net", "question", false)).await.unwrap();
    });
    started.notified().await;
    store.unbind_surface_owner(owner.account()).unwrap();
    release.notify_one();
    task.await.unwrap();
    assert_eq!(queries.calls.load(Ordering::SeqCst), 1);
    assert!(replies.lock().unwrap().is_empty());
}

#[tokio::test]
async fn replacing_control_conversation_while_a_query_is_running_stops_the_reply() {
    let (store, owner, surface, queries, _, replies) = fixture().await;
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    *queries.gate.lock().unwrap() = Some((started.clone(), release.clone()));
    let task = tokio::spawn(async move {
        surface.handle_control_message(&message("turn-id", "12025550111:8@s.whatsapp.net", "question", false)).await.unwrap();
    });
    started.notified().await;
    let replacement = SurfaceConversationRef::new(
        owner.account().clone(),
        "12025550113@s.whatsapp.net",
        None,
    ).unwrap();
    store.set_surface_control_conversation(&replacement, ControlConversationKind::Direct, 2).unwrap();
    release.notify_one();
    task.await.unwrap();
    assert_eq!(queries.calls.load(Ordering::SeqCst), 1);
    assert!(replies.lock().unwrap().is_empty());
}
