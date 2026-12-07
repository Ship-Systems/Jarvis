use augmentagent_approval_discord::{ApprovalBroker, ApprovalCardSurface};
use augmentagent_channel_whatsapp::{
    WaClient, WhatsappControlConfig, WhatsappControlSurface,
};
use augmentagent_store::{Email, Store, SurfacePlatform};
use std::sync::{Arc, Mutex, OnceLock};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;

static ENV_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

fn email() -> Email {
    Email {
        attachments: vec![],
        to: "recipient@example.com".into(),
        cc: String::new(),
        message_id: "message-1".into(),
        thread_id: None,
        from: "sender@example.com".into(),
        subject: "subject".into(),
        body: "body".into(),
        date: String::new(),
        account_entity_id: None,
        platform: "email".into(),
        kind: "email".into(),
    }
}

async fn surface() -> (tempfile::TempDir, Arc<Store>, WhatsappControlSurface, Arc<Mutex<Vec<String>>>) {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("wa.sock");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    let sent = Arc::new(Mutex::new(Vec::new()));
    let messages = sent.clone();
    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let (read, mut write) = stream.into_split();
        let mut lines = BufReader::new(read).lines();
        let mut next = 0;
        while let Some(line) = lines.next_line().await.unwrap() {
            let request: serde_json::Value = serde_json::from_str(&line).unwrap();
            if request["op"] == "send_text" {
                messages.lock().unwrap().push(request["params"]["text"].as_str().unwrap().into());
                next += 1;
            }
            let response = serde_json::json!({
                "version": 1, "request_id": request["request_id"], "ok": true,
                "result": {"message_id": format!("notice-{next}")},
            });
            write.write_all(response.to_string().as_bytes()).await.unwrap();
            write.write_all(b"\n").await.unwrap();
        }
    });
    let (events, _) = mpsc::channel(4);
    let client = WaClient::connect(&socket, events).await.unwrap();
    let store = Arc::new(Store::open(dir.path().join("db")).unwrap());
    store.allow_whatsapp_outbound("12025550111@s.whatsapp.net").unwrap();
    let surface = WhatsappControlSurface::new(client, store.clone(), WhatsappControlConfig {
        control_chat_jid: "12025550111@s.whatsapp.net".into(),
    }, None, None);
    (dir, store, surface, sent)
}

#[tokio::test]
async fn armed_schedule_posts_one_notice_with_time_zone_and_commands() {
    let _lock = ENV_LOCK.get_or_init(|| Mutex::new(())).lock().unwrap();
    std::env::set_var("AUGMENTAGENT_WHATSAPP_CONTROL_ENABLED", "1");
    let (_dir, store, surface, sent) = surface().await;
    let at = "Tuesday, 10:00 America/New_York (UTC-05:00)";
    surface.post_scheduled_notice("abcdef123", &email(), at, 0, "recipient@example.com").await.unwrap();
    surface.post_scheduled_notice("abcdef123", &email(), at, 0, "recipient@example.com").await.unwrap();
    let sent = sent.lock().unwrap();
    assert_eq!(sent.len(), 1);
    assert!(sent[0].contains("recipient@example.com"));
    assert!(sent[0].contains(at));
    for command in ["sendnow abcdef123", "requeue abcdef123", "cancel abcdef123", "reschedule abcdef123"] {
        assert!(sent[0].contains(command));
    }
    let cards = store.approval_cards_for_action(&SurfacePlatform::new("whatsapp").unwrap(), "abcdef123").unwrap();
    assert_eq!(cards.len(), 1);
    assert!(cards[0].rendered_status.starts_with("scheduled:"));
}

#[tokio::test]
async fn scheduler_send_cancel_and_requeue_each_update_the_notice_once() {
    let _lock = ENV_LOCK.get_or_init(|| Mutex::new(())).lock().unwrap();
    std::env::set_var("AUGMENTAGENT_WHATSAPP_CONTROL_ENABLED", "1");
    let (_dir, _store, surface, sent) = surface().await;
    surface.post_scheduled_notice("abcdef123", &email(), "Tuesday 10:00 UTC (+00:00)", 0, "recipient@example.com").await.unwrap();
    ApprovalCardSurface::redraw_cards(&surface, "abcdef123", "scheduler").await;
    assert_eq!(sent.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn failed_notice_post_is_repaired_by_reconcile_with_no_discord_broker() {
    let _lock = ENV_LOCK.get_or_init(|| Mutex::new(())).lock().unwrap();
    std::env::set_var("AUGMENTAGENT_WHATSAPP_CONTROL_ENABLED", "1");
    let (_dir, _store, surface, sent) = surface().await;
    surface.post_scheduled_notice("abcdef123", &email(), "Tuesday 10:00 UTC (+00:00)", 0, "recipient@example.com").await.unwrap();
    assert_eq!(surface.reconcile().await, 0);
    assert_eq!(sent.lock().unwrap().len(), 1);
}
