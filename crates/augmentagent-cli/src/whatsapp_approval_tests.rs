//! Regression coverage for WhatsApp approval dispatch.

use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};

struct RecordingWhatsappSender(AtomicUsize);

#[async_trait]
impl WaContactSender for RecordingWhatsappSender {
    async fn send_contact_message(
        &self,
        _store: &Store,
        _action: &augmentagent_store::ActionWithEmail,
        _claim: ContactClaim,
    ) -> ApprovalActionOutcome {
        self.0.fetch_add(1, Ordering::SeqCst);
        ApprovalActionOutcome::Approved
    }
}

fn live_whatsapp_action(store: &Store) -> String {
    let email = augmentagent_store::Email {
        message_id: "whatsapp:message:example".into(),
        thread_id: Some("14155550123@s.whatsapp.net".into()), // pii-ok synthetic
        from: "WhatsApp <14155550123@s.whatsapp.net>".into(), // pii-ok synthetic
        to: String::new(),
        cc: String::new(),
        attachments: vec![],
        subject: "WhatsApp message".into(),
        body: "Can we meet?".into(),
        date: "2026-12-09T12:00:00Z".into(),
        account_entity_id: Some("whatsapp:device:14155550000".into()), // pii-ok synthetic
        platform: augmentagent_channel_whatsapp::PLATFORM.into(),
        kind: "dm".into(),
    };
    store.upsert_email(&email).unwrap();
    store
        .log_action(
            &email.message_id,
            email.thread_id.as_deref(),
            &email.from,
            &email.subject,
            Some(&email.body),
            Some("Yes, that works."),
            augmentagent_store::ActionStatus::Pending,
        )
        .unwrap()
}

#[tokio::test]
async fn approve_live_whatsapp_row_dispatches_without_a_gmail_draft() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(Store::open(dir.path().join("store.db")).unwrap());
    let sender = Arc::new(RecordingWhatsappSender(AtomicUsize::new(0)));
    let approver = crate::test_support::approver_with_store(Arc::clone(&store))
        .with_whatsapp_sender(sender.clone());
    let action_id = live_whatsapp_action(&store);

    // `log_action` creates the exact card shape that used to fall through to
    // Gmail: there is no Gmail draft id on a live WhatsApp action.
    assert_eq!(store.get_action_with_email(&action_id).unwrap().unwrap().draft_id, None);
    assert!(matches!(approver.run_approve(&action_id).await, ApprovalActionOutcome::Approved));
    assert_eq!(sender.0.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn disconnected_live_whatsapp_row_stays_pending_without_gmail_fallback() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(Store::open(dir.path().join("store.db")).unwrap());
    let approver = crate::test_support::approver_with_store(Arc::clone(&store));
    let action_id = live_whatsapp_action(&store);

    let ApprovalActionOutcome::Failed { message } = approver.run_approve(&action_id).await else {
        panic!("live WhatsApp approval should not reach Gmail");
    };
    assert!(message.contains("WhatsApp is not connected"));
    assert_eq!(store.get_action_with_email(&action_id).unwrap().unwrap().action.status, "pending");
}
