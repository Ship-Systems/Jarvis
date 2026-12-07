use async_trait::async_trait;
use augmentagent_channel_whatsapp::answer_outbox::{
    self, Payload, SendError, Transport,
};
use augmentagent_store::{
    Store, SurfaceAccountRef, SurfaceConversationRef, SurfacePlatform,
};
use std::sync::{Arc, Mutex};

fn setup() -> (Store, SurfaceAccountRef, SurfaceConversationRef, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path()).unwrap();
    let account = SurfaceAccountRef::new(SurfacePlatform::new("whatsapp").unwrap(), "device:5550000000").unwrap();
    let conversation = SurfaceConversationRef::new(account.clone(), "chat.example", None).unwrap();
    (store, account, conversation, dir)
}

struct Fake {
    sent: Arc<Mutex<Vec<String>>>,
    retry_first: bool,
    lookup: Option<String>,
}
#[async_trait]
impl Transport for Fake {
    async fn send(&self, _: &SurfaceConversationRef, payload: &Payload) -> Result<String, SendError> {
        let mut sent = self.sent.lock().unwrap();
        if self.retry_first && sent.is_empty() {
            sent.push(payload.text.clone());
            return Err(SendError::Retryable);
        }
        sent.push(payload.text.clone());
        Ok(format!("message-{}", sent.len()))
    }
    async fn lookup(&self, _: &SurfaceConversationRef, _: &Payload) -> Option<String> {
        self.lookup.clone()
    }
}

#[tokio::test]
async fn restart_resumes_remaining_parts_without_resending() {
    let (store, account, conversation, _dir) = setup();
    answer_outbox::enqueue_answer(&store, &conversation, "inbound-1", vec!["one".into(), "two".into(), "three".into()], 0).unwrap();
    let first = Fake { sent: Arc::new(Mutex::new(Vec::new())), retry_first: false, lookup: None };
    assert!(answer_outbox::deliver_next(&store, &account, &first, 0).await.unwrap());
    let retry = Fake { sent: Arc::new(Mutex::new(Vec::new())), retry_first: true, lookup: None };
    assert!(answer_outbox::deliver_next(&store, &account, &retry, 0).await.unwrap());
    let resumed = Fake { sent: Arc::new(Mutex::new(Vec::new())), retry_first: false, lookup: None };
    assert!(answer_outbox::deliver_next(&store, &account, &resumed, 1_000).await.unwrap());
    assert!(answer_outbox::deliver_next(&store, &account, &resumed, 1_000).await.unwrap());
    assert_eq!(*first.sent.lock().unwrap(), ["one"]);
    assert_eq!(*resumed.sent.lock().unwrap(), ["two", "three"]);
}

#[tokio::test]
async fn uncertain_part_is_looked_up_before_any_resend() {
    let (store, account, conversation, _dir) = setup();
    answer_outbox::enqueue_answer(&store, &conversation, "inbound-2", vec!["one".into()], 0).unwrap();
    let send = store.claim_next_outbound_send_for_prefix(&account, "wa-answer:", 0).unwrap().unwrap();
    store.mark_outbound_uncertain(send.id, "connection lost", 0).unwrap();
    let transport = Fake { sent: Arc::new(Mutex::new(Vec::new())), retry_first: false, lookup: Some("provider-1".into()) };
    assert!(answer_outbox::reconcile_next(&store, &account, &transport, 0).await.unwrap());
    assert!(!answer_outbox::deliver_next(&store, &account, &transport, 1).await.unwrap());
    assert!(transport.sent.lock().unwrap().is_empty());
}

#[tokio::test]
async fn enqueueing_the_same_answer_twice_queues_it_once() {
    let (store, account, conversation, _dir) = setup();
    let parts = vec!["one".to_string(), "two".to_string()];
    answer_outbox::enqueue_answer(&store, &conversation, "inbound-3", parts.clone(), 0).unwrap();
    answer_outbox::enqueue_answer(&store, &conversation, "inbound-3", parts, 1).unwrap();
    let transport = Fake { sent: Arc::new(Mutex::new(Vec::new())), retry_first: false, lookup: None };
    while answer_outbox::deliver_next(&store, &account, &transport, 1).await.unwrap() {}
    assert_eq!(*transport.sent.lock().unwrap(), ["one", "two"]);
}
