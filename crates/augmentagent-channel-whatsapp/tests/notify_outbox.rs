use augmentagent_channel_whatsapp::notify_outbox::{
    deliver_next, Enqueued, Outcome, SendError, Transport, WhatsappNotifier,
};
use augmentagent_store::{
    delivery::SendStatus, Store, SurfaceAccountRef, SurfaceConversationRef, SurfacePlatform,
};
use std::sync::{Mutex, OnceLock};

static ENV_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

struct Env(Option<String>);

impl Env {
    fn set(value: &str) -> Self {
        let previous = std::env::var("AUGMENTAGENT_WHATSAPP_CONTROL_ENABLED").ok();
        std::env::set_var("AUGMENTAGENT_WHATSAPP_CONTROL_ENABLED", value);
        Self(previous)
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        match &self.0 {
            Some(value) => std::env::set_var("AUGMENTAGENT_WHATSAPP_CONTROL_ENABLED", value),
            None => std::env::remove_var("AUGMENTAGENT_WHATSAPP_CONTROL_ENABLED"),
        }
    }
}

fn destination() -> (tempfile::TempDir, Store, SurfaceAccountRef, SurfaceConversationRef) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("db")).unwrap();
    let account = SurfaceAccountRef::new(
        SurfacePlatform::new("whatsapp").unwrap(),
        "device:12025550111",
    )
    .unwrap();
    let conversation =
        SurfaceConversationRef::new(account.clone(), "12025550112@s.whatsapp.net", None).unwrap();
    store
        .allow_whatsapp_outbound(conversation.conversation_id())
        .unwrap();
    (dir, store, account, conversation)
}

#[derive(Default)]
struct Fake {
    calls: Mutex<Vec<(String, String)>>,
    failures: Mutex<Vec<SendError>>,
}

#[async_trait::async_trait]
impl Transport for Fake {
    async fn send_text_with_key(
        &self,
        _: &SurfaceAccountRef,
        _: &str,
        key: &str,
        body: &str,
    ) -> Result<String, SendError> {
        self.calls.lock().unwrap().push((key.into(), body.into()));
        match self.failures.lock().unwrap().pop() {
            Some(error) => Err(error),
            None => Ok("provider-message".into()),
        }
    }
}

#[tokio::test]
async fn same_dedupe_key_is_queued_and_sent_once() {
    let _lock = ENV_LOCK.get_or_init(|| Mutex::new(())).lock().unwrap();
    let _env = Env::set("1");
    let (_dir, store, account, conversation) = destination();
    let notifier = WhatsappNotifier::new(&store, conversation);
    assert_eq!(
        notifier.enqueue("reminder", "case-1", "A notification", 0).unwrap(),
        Enqueued::Queued
    );
    assert_eq!(
        notifier.enqueue("reminder", "case-1", "A notification", 100).unwrap(),
        Enqueued::Duplicate
    );
    let rows = store
        .outbound_sends_with_key_prefix(&account, "wa-notify:", &[])
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].next_attempt_at_ms, 0);
    let transport = Fake::default();
    assert!(matches!(
        deliver_next(&store, &account, &transport, 0, 60_000)
            .await
            .unwrap(),
        Some(Outcome::Sent { .. })
    ));
    assert_eq!(transport.calls.lock().unwrap().len(), 1);
    assert!(deliver_next(&store, &account, &transport, 1, 60_000)
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn dedupe_key_parts_with_colons_remain_distinct() {
    let _lock = ENV_LOCK.get_or_init(|| Mutex::new(())).lock().unwrap();
    let (_dir, store, account, conversation) = destination();
    let notifier = WhatsappNotifier::new(&store, conversation);

    assert_eq!(
        notifier.enqueue("alert:daily", "morning", "First notification", 0).unwrap(),
        Enqueued::Queued
    );
    assert_eq!(
        notifier.enqueue("alert", "daily:morning", "Second notification", 0).unwrap(),
        Enqueued::Queued
    );
    assert_eq!(
        store
            .outbound_sends_with_key_prefix(&account, "wa-notify:", &[])
            .unwrap()
            .len(),
        2
    );
}

#[tokio::test]
async fn notice_due_while_asleep_is_delivered_late_with_marker() {
    let _lock = ENV_LOCK.get_or_init(|| Mutex::new(())).lock().unwrap();
    let _env = Env::set("1");
    let (_dir, store, account, conversation) = destination();
    WhatsappNotifier::new(&store, conversation)
        .enqueue("alert", "late-1", "Wake up", 0)
        .unwrap();
    let transport = Fake::default();
    deliver_next(&store, &account, &transport, 7_200_000, 60_000)
        .await
        .unwrap();
    assert_eq!(
        transport.calls.lock().unwrap()[0].1,
        "(late, due 00:00 UTC)\nWake up"
    );
}

#[tokio::test]
async fn uncertain_provider_result_is_deferred_for_reconciliation() {
    let _lock = ENV_LOCK.get_or_init(|| Mutex::new(())).lock().unwrap();
    let _env = Env::set("1");
    let (_dir, store, account, conversation) = destination();
    WhatsappNotifier::new(&store, conversation)
        .enqueue("alert", "uncertain-1", "Wake up", 0)
        .unwrap();
    let transport = Fake {
        failures: Mutex::new(vec![SendError::Uncertain]),
        ..Default::default()
    };

    assert!(matches!(
        deliver_next(&store, &account, &transport, 0, 60_000)
            .await
            .unwrap(),
        Some(Outcome::Deferred { .. })
    ));
    let row = store
        .outbound_sends_with_key_prefix(&account, "wa-notify:", &[])
        .unwrap()
        .remove(0);
    assert_eq!(row.status, SendStatus::Reconcile);
    assert!(matches!(
        deliver_next(&store, &account, &transport, 0, 60_000)
            .await
            .unwrap(),
        Some(Outcome::Deferred { .. })
    ));
    assert_eq!(transport.calls.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn disabled_gate_reschedules_and_exhausted_retries_are_reported() {
    let _lock = ENV_LOCK.get_or_init(|| Mutex::new(())).lock().unwrap();
    let _env = Env::set("0");
    let (_dir, store, account, conversation) = destination();
    WhatsappNotifier::new(&store, conversation.clone())
        .enqueue("alert", "retry-1", "Wake up", 0)
        .unwrap();
    let transport = Fake::default();
    assert!(matches!(
        deliver_next(&store, &account, &transport, 0, 60_000)
            .await
            .unwrap(),
        Some(Outcome::Deferred { .. })
    ));
    let row = store
        .outbound_sends_with_key_prefix(&account, "wa-notify:", &[])
        .unwrap()
        .remove(0);
    assert_eq!(row.status, SendStatus::Queued);
    assert_eq!(row.attempts, 0);
    assert_eq!(row.next_attempt_at_ms, 60_000);

    std::env::set_var("AUGMENTAGENT_WHATSAPP_CONTROL_ENABLED", "1");
    store
        .deny_whatsapp_outbound(conversation.conversation_id())
        .unwrap();
    assert!(matches!(
        deliver_next(&store, &account, &transport, 60_000, 60_000)
            .await
            .unwrap(),
        Some(Outcome::Deferred { .. })
    ));
    let row = store
        .outbound_sends_with_key_prefix(&account, "wa-notify:", &[])
        .unwrap()
        .remove(0);
    assert_eq!(row.next_attempt_at_ms, 120_000);
    store
        .allow_whatsapp_outbound(conversation.conversation_id())
        .unwrap();
    *transport.failures.lock().unwrap() = vec![
        SendError::Retryable,
        SendError::Retryable,
        SendError::Retryable,
    ];
    assert!(matches!(
        deliver_next(&store, &account, &transport, 120_000, 60_000)
            .await
            .unwrap(),
        Some(Outcome::Deferred { .. })
    ));
    assert!(matches!(
        deliver_next(&store, &account, &transport, 121_000, 60_000)
            .await
            .unwrap(),
        Some(Outcome::Deferred { .. })
    ));
    assert!(matches!(
        deliver_next(&store, &account, &transport, 123_000, 60_000)
            .await
            .unwrap(),
        Some(Outcome::Abandoned { ref key, .. }) if key == "wa-notify:alert:retry-1"
    ));
}
