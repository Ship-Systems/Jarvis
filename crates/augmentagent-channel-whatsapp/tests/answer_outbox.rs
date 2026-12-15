use async_trait::async_trait;
use augmentagent_channel_whatsapp::answer_outbox::{self, AnswerPart, Payload, SendError, Transport};
use augmentagent_store::{Store, SurfaceAccountRef, SurfaceConversationRef, SurfacePlatform};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

struct Setup {
    dir: tempfile::TempDir,
    store: Store,
    account: SurfaceAccountRef,
    conversation: SurfaceConversationRef,
}

fn setup() -> Setup {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("db")).unwrap();
    let account = SurfaceAccountRef::new(SurfacePlatform::new("whatsapp").unwrap(), "device:5550000000").unwrap();
    let conversation = SurfaceConversationRef::new(account.clone(), "chat.example", None).unwrap();
    Setup { dir, store, account, conversation }
}

fn staging(setup: &Setup) -> PathBuf {
    setup.dir.path().join("answers")
}

fn text(parts: &[&str]) -> Vec<AnswerPart> {
    parts.iter().map(|part| AnswerPart::Text((*part).into())).collect()
}

#[derive(Default)]
struct Fake {
    sent: Mutex<Vec<Payload>>,
    retry_next: Mutex<bool>,
    lookup: Option<String>,
}

impl Fake {
    fn texts(&self) -> Vec<String> {
        self.sent.lock().unwrap().iter().map(|p| p.text.clone()).collect()
    }
}

#[async_trait]
impl Transport for Fake {
    async fn send(&self, _: &SurfaceConversationRef, payload: &Payload) -> Result<String, SendError> {
        if std::mem::take(&mut *self.retry_next.lock().unwrap()) {
            return Err(SendError::Retryable);
        }
        let mut sent = self.sent.lock().unwrap();
        sent.push(payload.clone());
        Ok(format!("message-{}", sent.len()))
    }
    async fn lookup(&self, _: &SurfaceConversationRef, _: &Payload) -> Option<String> {
        self.lookup.clone()
    }
}

/// The daemon delivers part one, then fails part two retryably and stops.
/// After a restart (a fresh store handle and transport on the same database)
/// only parts two and three go out, once each, and part one never again.
#[tokio::test]
async fn restart_resumes_remaining_parts_without_resending() {
    let s = setup();
    answer_outbox::enqueue_answer_in(&s.store, &s.conversation, "inbound-1", text(&["one", "two", "three"]), None, &staging(&s), 0).unwrap();
    let before = Fake::default();
    assert!(answer_outbox::deliver_next(&s.store, &s.account, &before, 0).await.unwrap());
    *before.retry_next.lock().unwrap() = true;
    assert!(answer_outbox::deliver_next(&s.store, &s.account, &before, 0).await.unwrap());
    assert_eq!(before.texts(), ["one"], "part two failed retryably and was not sent");
    drop(before);

    let restarted = Store::open(s.dir.path().join("db")).unwrap();
    let after = Fake::default();
    while answer_outbox::deliver_next(&restarted, &s.account, &after, 60_000).await.unwrap() {}
    assert_eq!(after.texts(), ["two", "three"]);
}

#[tokio::test]
async fn uncertain_part_is_looked_up_before_any_resend() {
    let s = setup();
    answer_outbox::enqueue_answer_in(&s.store, &s.conversation, "inbound-2", text(&["one"]), None, &staging(&s), 0).unwrap();
    let send = s.store.claim_next_outbound_send_for_prefix(&s.account, "wa-answer:", 0).unwrap().unwrap();
    s.store.mark_outbound_uncertain(send.id, "connection lost", 0).unwrap();
    let transport = Fake { lookup: Some("provider-1".into()), ..Fake::default() };
    assert!(answer_outbox::reconcile_next(&s.store, &s.account, &transport, 0).await.unwrap());
    assert!(!answer_outbox::deliver_next(&s.store, &s.account, &transport, 1).await.unwrap());
    assert!(transport.sent.lock().unwrap().is_empty());
}

#[tokio::test]
async fn enqueueing_the_same_answer_twice_queues_it_once() {
    let s = setup();
    answer_outbox::enqueue_answer_in(&s.store, &s.conversation, "inbound-3", text(&["one", "two"]), None, &staging(&s), 0).unwrap();
    answer_outbox::enqueue_answer_in(&s.store, &s.conversation, "inbound-3", text(&["one", "two"]), None, &staging(&s), 1).unwrap();
    let transport = Fake::default();
    while answer_outbox::deliver_next(&s.store, &s.account, &transport, 1).await.unwrap() {}
    assert_eq!(transport.texts(), ["one", "two"]);
}

#[cfg(unix)]
fn mode(path: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).unwrap().permissions().mode() & 0o777
}

/// File parts are uploads whose bytes are copied into a private staging file
/// before anything is sent, so a restart can still deliver them; the copy is
/// removed once the part is sent. The first part quotes the inbound message.
#[tokio::test]
async fn file_parts_are_staged_privately_and_sent_as_uploads() {
    let s = setup();
    let parts = vec![
        AnswerPart::Text("here is the report".into()),
        AnswerPart::File { name: "report.pdf".into(), mime_type: "application/pdf".into(), bytes: b"%PDF synthetic".to_vec() },
    ];
    answer_outbox::enqueue_answer_in(&s.store, &s.conversation, "inbound-4", parts, Some("inbound-msg"), &staging(&s), 0).unwrap();

    let transport = Fake::default();
    assert!(answer_outbox::deliver_next(&s.store, &s.account, &transport, 0).await.unwrap());
    let staged = {
        let sent = transport.sent.lock().unwrap();
        assert_eq!(sent[0].reply_to.as_deref(), Some("inbound-msg"));
        assert!(sent[0].file.is_none());
        let pending: Vec<_> = std::fs::read_dir(staging(&s)).unwrap().map(|e| e.unwrap().path()).collect();
        assert_eq!(pending.len(), 1, "the file part is staged before it is sent");
        pending[0].clone()
    };
    #[cfg(unix)]
    assert_eq!(mode(&staged), 0o600);
    assert_eq!(std::fs::read(&staged).unwrap(), b"%PDF synthetic");

    assert!(answer_outbox::deliver_next(&s.store, &s.account, &transport, 0).await.unwrap());
    let sent = transport.sent.lock().unwrap();
    let file = sent[1].file.as_ref().expect("second part is an upload");
    assert_eq!(file.file_name, "report.pdf");
    assert_eq!(file.mime_type, "application/pdf");
    assert_eq!(file.path, staged);
    assert_eq!(sent[1].reply_to, None, "only the first part quotes the question");
    assert!(!staged.exists(), "the staged copy is removed once the upload is sent");
}
