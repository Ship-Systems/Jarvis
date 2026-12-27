//! #2695 — WhatsApp scheduled-send notices: one notice per armed schedule,
//! quoting the draft's card, repaired after a failed post, updated once per
//! status change, and never re-posted by the approval-card reconcile.
use augmentagent_approval_discord::ApprovalBroker;
use augmentagent_channel_whatsapp::{WaClient, WhatsappControlConfig, WhatsappControlSurface};
use augmentagent_store::schedule_notices::ScheduleNoticeState;
use augmentagent_store::{
    ActionStatus, Email, Store, SurfaceAccountRef, SurfaceConversationRef, SurfacePlatform,
};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

const CHAT: &str = "12025550111@s.whatsapp.net";
const WHEN: &str = "Tuesday, 10:00 America/New_York (UTC-05:00)";
static ENV_LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();

#[derive(Debug, Clone)]
struct Sent {
    id: String,
    text: String,
    reply_to: Option<String>,
}

struct Fixture {
    _dir: tempfile::TempDir,
    store: Arc<Store>,
    surface: WhatsappControlSurface,
    sent: Arc<Mutex<Vec<Sent>>>,
    fail_next: Arc<AtomicUsize>,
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
        body: "see you tuesday?".into(),
        date: String::new(),
        account_entity_id: Some("whatsapp:device:12025550111".into()),
        platform: "whatsapp".into(),
        kind: "dm".into(),
    }
}

async fn fixture() -> Fixture {
    std::env::set_var("AUGMENTAGENT_WHATSAPP_CONTROL_ENABLED", "1");
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("wa.sock");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    let (events, _) = tokio::sync::mpsc::channel(8);
    let client = WaClient::connect(&socket, events).await.unwrap();
    let (peer, _) = listener.accept().await.unwrap();
    let sent = Arc::new(Mutex::new(Vec::<Sent>::new()));
    let fail_next = Arc::new(AtomicUsize::new(0));
    let (out, fail) = (sent.clone(), fail_next.clone());
    tokio::spawn(async move {
        let (read, mut write) = peer.into_split();
        let mut lines = BufReader::new(read).lines();
        let mut next = 0;
        while let Ok(Some(line)) = lines.next_line().await {
            let request: Value = serde_json::from_str(&line).unwrap();
            let response = if fail.load(Ordering::SeqCst) > 0 {
                fail.fetch_sub(1, Ordering::SeqCst);
                json!({"version":1,"request_id":request["request_id"],"ok":false,
                    "error":{"kind":"NotConnected","message":"websocket not connected"}})
            } else {
                next += 1;
                let id = format!("msg-{next}");
                out.lock().unwrap().push(Sent {
                    id: id.clone(),
                    text: request["params"]["text"].as_str().unwrap_or_default().into(),
                    reply_to: request["params"]["reply_to"].as_str().map(str::to_owned),
                });
                json!({"version":1,"request_id":request["request_id"],"ok":true,"result":{"message_id":id}})
            };
            let _ = write.write_all(format!("{response}\n").as_bytes()).await;
        }
    });
    let store = Arc::new(Store::open(dir.path().join("db")).unwrap());
    store.allow_whatsapp_outbound(CHAT).unwrap();
    let surface = WhatsappControlSurface::new(
        client,
        store.clone(),
        WhatsappControlConfig { control_chat_jid: CHAT.into() },
        None,
        None,
    );
    Fixture { _dir: dir, store, surface, sent, fail_next }
}

/// A pending draft with a posted card, then armed for a scheduled send.
async fn scheduled_draft(f: &Fixture, id: &str) -> String {
    let email = email(id);
    f.store.upsert_email(&email).unwrap();
    let action = f
        .store
        .log_action(&email.message_id, None, &email.from, "", Some(&email.body), Some("Tuesday works."), ActionStatus::Pending)
        .unwrap();
    f.surface.post_approval(&action, &email, "Tuesday works.").await.unwrap();
    assert!(f.store.schedule_action(&action, i64::MAX / 2, "test").unwrap());
    action
}

fn notices(f: &Fixture) -> Vec<Sent> {
    f.sent.lock().unwrap().iter().filter(|s| s.text.starts_with("*Scheduled send*")).cloned().collect()
}

fn control_chat() -> SurfaceConversationRef {
    let account = SurfaceAccountRef::new(SurfacePlatform::new("whatsapp").unwrap(), "control").unwrap();
    SurfaceConversationRef::new(account, CHAT, None).unwrap()
}

#[tokio::test]
async fn armed_schedule_posts_one_notice_quoting_the_draft_card() {
    let _lock = ENV_LOCK.get_or_init(Default::default).lock().await;
    let f = fixture().await;
    let action = scheduled_draft(&f, "m1").await;
    let card = f.sent.lock().unwrap()[0].id.clone();
    for _ in 0..2 {
        f.surface.post_scheduled_notice(&action, &email("m1"), WHEN, 0, "contact@example.com").await.unwrap();
    }
    let notices = notices(&f);
    assert_eq!(notices.len(), 1, "{notices:?}");
    assert_eq!(notices[0].reply_to.as_deref(), Some(card.as_str()), "the notice quotes the draft's card");
    assert!(notices[0].text.contains("contact@example.com") && notices[0].text.contains(WHEN));
    let reference = &action[..6];
    for command in ["sendnow", "requeue", "cancel", "reschedule"] {
        assert!(notices[0].text.contains(&format!("{command} {reference}")), "{command}: {}", notices[0].text);
    }
}

#[tokio::test]
async fn a_failed_first_notice_post_is_repaired_by_reconcile() {
    let _lock = ENV_LOCK.get_or_init(Default::default).lock().await;
    let f = fixture().await;
    let action = scheduled_draft(&f, "m1").await;
    f.fail_next.store(1, Ordering::SeqCst);
    assert!(f.surface.post_scheduled_notice(&action, &email("m1"), WHEN, 0, "contact@example.com").await.is_err());
    assert!(notices(&f).is_empty());
    let owed = f.store.schedule_notice(&control_chat(), &action).unwrap().unwrap();
    assert_eq!(owed.state, ScheduleNoticeState::Pending);

    f.surface.reconcile().await;
    let posted = notices(&f);
    assert_eq!(posted.len(), 1);
    assert!(posted[0].text.contains("contact@example.com"), "{}", posted[0].text);
    let notice = f.store.schedule_notice(&control_chat(), &action).unwrap().unwrap();
    assert_eq!(notice.state, ScheduleNoticeState::Live);
    assert_eq!(notice.message_id.as_deref(), Some(posted[0].id.as_str()));
    f.surface.reconcile().await;
    assert_eq!(notices(&f).len(), 1, "a repaired notice is posted once");
}

/// Regression for the first version of this change, which kept notices in
/// `surface_approval_cards`: the approval-card reconcile then saw every
/// notice as a stale card and re-posted it on each sweep.
#[tokio::test]
async fn approval_card_reconcile_never_reposts_a_notice() {
    let _lock = ENV_LOCK.get_or_init(Default::default).lock().await;
    let f = fixture().await;
    let action = scheduled_draft(&f, "m1").await;
    f.surface.post_scheduled_notice(&action, &email("m1"), WHEN, 0, "contact@example.com").await.unwrap();
    let platform = SurfacePlatform::new("whatsapp").unwrap();
    let cards = f.store.approval_cards_for_action(&platform, &action).unwrap();
    assert!(cards.iter().all(|card| !notices(&f).iter().any(|n| n.id == card.message.message_id())));
    for _ in 0..3 {
        f.surface.reconcile().await;
    }
    assert_eq!(notices(&f).len(), 1);
}

#[tokio::test]
async fn send_cancel_and_requeue_each_update_the_notice_once() {
    let _lock = ENV_LOCK.get_or_init(Default::default).lock().await;
    let f = fixture().await;
    let sent = scheduled_draft(&f, "m1").await;
    let cancelled = scheduled_draft(&f, "m2").await;
    let requeued = scheduled_draft(&f, "m3").await;
    for action in [&sent, &cancelled, &requeued] {
        f.surface.post_scheduled_notice(action, &email("x"), WHEN, 0, "contact@example.com").await.unwrap();
    }
    let posted: Vec<Sent> = notices(&f);
    assert_eq!(posted.len(), 3);

    assert!(f.store.claim_action_for_send(&sent, ActionStatus::Scheduled, "test").unwrap());
    assert!(f.store.finish_send_sent(&sent, "test").unwrap());
    assert!(f.store.cancel_scheduled_action(&cancelled, "owner cancelled", "test").unwrap());
    assert!(f.store.unschedule_action(&requeued, "test").unwrap());

    f.surface.reconcile().await;
    f.surface.reconcile().await;
    let updates: Vec<Sent> = f.sent.lock().unwrap().iter().filter(|s| s.text.contains("Scheduled send status")).cloned().collect();
    assert_eq!(updates.len(), 3, "{updates:?}");
    for (action, notice) in [&sent, &cancelled, &requeued].into_iter().zip(&posted) {
        let update = updates.iter().find(|u| u.reply_to.as_deref() == Some(notice.id.as_str()))
            .unwrap_or_else(|| panic!("no update quoting the notice for {action}: {updates:?}"));
        assert!(update.text.contains(&action[..6]), "{}", update.text);
        let stored = f.store.schedule_notice(&control_chat(), action).unwrap().unwrap();
        assert_eq!(stored.state, ScheduleNoticeState::Settled);
    }
}
