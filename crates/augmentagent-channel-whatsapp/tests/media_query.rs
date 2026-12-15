use async_trait::async_trait;
use augmentagent_approval_discord::{AuditCtx, QueryHandler};
use augmentagent_channel_whatsapp::{WaClient, WaMessage, WhatsappControlConfig, WhatsappControlSurface};
use augmentagent_phone::{tools::ToolServer, DialRequest, OwnerLink, PhoneConfig, PhoneService, ProviderError, SystemClock, Telephony};
use augmentagent_store::owner::ControlConversationKind;
use augmentagent_store::{Store, SurfaceAccountRef, SurfaceConversationRef, SurfaceOwnerRef, SurfacePlatform};

struct NoPhone;
#[async_trait]
impl Telephony for NoPhone {
    async fn create(&self, _: DialRequest) -> Result<String, ProviderError> { Ok("fixture".into()) }
    async fn hangup(&self, _: &str) -> Result<(), ProviderError> { Ok(()) }
}
use serde_json::{json, Value};
use std::sync::{Arc, Mutex, atomic::{AtomicUsize, Ordering}};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

struct Recording { current: Mutex<String>, calls: AtomicUsize, turns: AtomicUsize, fail: bool }
#[async_trait]
impl QueryHandler for Recording {
    async fn answer(&self, _: &AuditCtx, current: &str) -> anyhow::Result<String> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        *self.current.lock().unwrap() = current.into();
        if self.fail { anyhow::bail!("fixture failure") }
        Ok("answer".into())
    }

    async fn answer_turn(&self, ctx: &AuditCtx, history: &str, current: &str) -> anyhow::Result<String> {
        assert!(history.is_empty());
        assert!(!ctx.session_id.is_empty());
        self.turns.fetch_add(1, Ordering::SeqCst);
        self.answer(ctx, current).await
    }
}

fn message(name: &str, mime: &str, text: &str) -> WaMessage {
    // Sent by the admitted owner from another of their devices: control
    // input is only run for the linked owner with a stored binding.
    serde_json::from_value(json!({"id":"media","chat":"12025550111@s.whatsapp.net",
        "sender":"12025550111:8@s.whatsapp.net","text":text,"timestamp":1,"from_me":true,
        "agent_outbound":false,
        "media":{"kind":"document","file_name":name,"mime_type":mime,"size":4}})).unwrap()
}

async fn fixture(fail: bool, name: &str, mime: &str, text: &str) -> (Arc<Recording>, Arc<Mutex<Vec<String>>>, tempfile::TempDir, WhatsappControlSurface) {
    std::env::set_var("AUGMENTAGENT_WHATSAPP_CONTROL_ENABLED", "1");
    let dir = tempfile::tempdir().unwrap();
    let listener = tokio::net::UnixListener::bind(dir.path().join("wa.sock")).unwrap();
    let (events, _) = tokio::sync::mpsc::channel(8);
    let client = WaClient::connect(dir.path().join("wa.sock"), events).await.unwrap();
    let (peer, _) = listener.accept().await.unwrap();
    let file = dir.path().join(name);
    tokio::fs::write(&file, b"test").await.unwrap();
    let replies = Arc::new(Mutex::new(Vec::new()));
    let sent = replies.clone();
    tokio::spawn(async move {
        let (read, mut write) = peer.into_split();
        let mut lines = BufReader::new(read).lines();
        while let Some(line) = lines.next_line().await.unwrap() {
            let request: Value = serde_json::from_str(&line).unwrap();
            let result = if request["op"] == "download_media" {
                // The sidecar addresses retained media by chat and message id.
                assert_eq!(request["params"]["chat_jid"], "12025550111@s.whatsapp.net");
                assert_eq!(request["params"]["message_id"], "media");
                assert!(request["params"]["max_bytes"].as_u64().is_some_and(|cap| cap > 0));
                assert!(request["params"].get("key").is_none());
                json!({"path":file,"size":4,"sha256":"fixture","mime_type":"application/octet-stream","file_name":"fixture"})
            } else {
                sent.lock().unwrap().push(request["params"]["text"].as_str().unwrap().to_string());
                json!({"message_id":"reply"})
            };
            write.write_all(format!("{}\n", json!({"version":1,"request_id":request["request_id"],"ok":true,"result":result})).as_bytes()).await.unwrap();
        }
    });
    let store = Arc::new(Store::open(dir.path().join("db")).unwrap());
    store.allow_whatsapp_outbound("12025550111@s.whatsapp.net").unwrap();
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
    let handler = Arc::new(Recording { current: Mutex::new(String::new()), calls: AtomicUsize::new(0), turns: AtomicUsize::new(0), fail });
    let control = WhatsappControlSurface::new(client, store, WhatsappControlConfig { control_chat_jid:"12025550111@s.whatsapp.net".into() }, None, Some(handler.clone()))
        .with_phone_tools(linked, tools).unwrap();
    // Keep the descriptor arguments exercised at each call site.
    let _ = (mime, text);
    (handler, replies, dir, control)
}

#[tokio::test]
async fn caption_and_image_reach_the_query_as_a_built_prompt() {
    let (handler, _, dir, control) = fixture(false, "photo.png", "image/png", "describe this").await;
    control.handle_control_message(&message("photo.png", "image/png", "describe this")).await.unwrap();
    let current = handler.current.lock().unwrap().clone();
    assert_eq!(handler.turns.load(Ordering::SeqCst), 1);
    assert!(current.contains("describe this") && current.contains("IMAGE:"));
    assert!(!dir.path().join("photo.png").exists());
}

#[tokio::test]
async fn attachment_only_denylisted_file_replies_with_reason_and_no_model_call() {
    let (handler, replies, _, control) = fixture(false, "secret.pem", "text/plain", "").await;
    control.handle_control_message(&message("secret.pem", "text/plain", "")).await.unwrap();
    assert_eq!(handler.calls.load(Ordering::SeqCst), 0);
    assert!(replies.lock().unwrap().iter().any(|reply| reply.contains("secret.pem (security)")));
}

#[tokio::test]
async fn downloaded_files_are_removed_after_the_turn() {
    for fail in [false, true] {
        let (handler, _, dir, control) = fixture(fail, "notes.txt", "text/plain", "read").await;
        control.handle_control_message(&message("notes.txt", "text/plain", "read")).await.unwrap();
        assert_eq!(handler.calls.load(Ordering::SeqCst), 1);
        assert!(!dir.path().join("notes.txt").exists());
    }
}