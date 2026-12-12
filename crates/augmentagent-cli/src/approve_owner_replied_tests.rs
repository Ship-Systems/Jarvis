use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};

use augmentagent_channel_email::gmail::GmailError;
use augmentagent_store::Email;

struct FakeGmail {
    thread: Vec<Email>,
    sends: AtomicUsize,
}

#[async_trait]
impl GmailApi for FakeGmail {
    async fn fetch_unread(&self, _: &str, _: u32) -> std::result::Result<Vec<Email>, GmailError> {
        Ok(Vec::new())
    }

    async fn fetch_with_query(&self, _: &str, _: &str, _: u32) -> std::result::Result<Vec<Email>, GmailError> {
        Ok(Vec::new())
    }

    async fn fetch_thread_messages(
        &self,
        _: &str,
        _: &str,
        _: u32,
    ) -> std::result::Result<Vec<Email>, GmailError> {
        Ok(self.thread.clone())
    }

    async fn create_draft(
        &self,
        _: &str,
        _: &str,
        _: &str,
        _: &str,
        _: Option<&str>,
    ) -> std::result::Result<String, GmailError> {
        Ok("draft".into())
    }

    async fn send_draft(&self, _: &str, _: &str) -> std::result::Result<Option<String>, GmailError> {
        self.sends.fetch_add(1, Ordering::SeqCst);
        Ok(Some("sent".into()))
    }

    async fn delete_draft(&self, _: &str, _: &str) -> std::result::Result<(), GmailError> {
        Ok(())
    }
}

#[tokio::test]
async fn approve_retires_card_when_thread_shows_owner_reply() {
    let temp = tempfile::tempdir().unwrap();
    let store = Arc::new(Store::open(temp.path().join("data.db")).unwrap());
    store.with_conn(|conn| {
        conn.execute(
            "INSERT INTO gmail_accounts (id, connectionId, email, entityId, active, createdAt) VALUES ('account', 'connection', 'owner@example.com', 'entity', 1, 0)",
            [],
        )?;
        Ok(())
    }).unwrap();
    let inbound = Email {
        attachments: Vec::new(),
        to: String::new(),
        cc: String::new(),
        message_id: "inbound".into(),
        thread_id: Some("thread".into()),
        from: "sender@example.com".into(),
        subject: "Subject".into(),
        body: "Body".into(),
        date: "1714000000000".into(),
        account_entity_id: Some("entity".into()),
        platform: "gmail".into(),
        kind: "dm".into(),
    };
    store.upsert_email(&inbound).unwrap();
    let action_id = store.log_action(
        &inbound.message_id,
        inbound.thread_id.as_deref(),
        &inbound.from,
        &inbound.subject,
        Some(&inbound.body),
        Some("Draft"),
        ActionStatus::Pending,
    ).unwrap();
    store.set_action_draft_id(&action_id, "draft").unwrap();

    let owner_reply = Email { from: "Owner <owner@example.com>".into(), date: "1714000000100".into(), ..inbound.clone() };
    let gmail = Arc::new(FakeGmail { thread: vec![inbound.clone(), owner_reply], sends: AtomicUsize::new(0) });
    let approver = ReplyApprover {
        store: Arc::clone(&store),
        gmail: Arc::clone(&gmail) as Arc<dyn GmailApi>,
        calendar: Arc::new(augmentagent_channel_calendar::ComposioCalendarClient::new("test-key".into())),
        linkedin: None,
        discord: None,
        slack: Default::default(),
        telegram: Default::default(),
        github: None,
        socialapi: None,
        reasoner: Arc::new(FallbackReasoner::claude_only()),
        draft_skill: String::new(),
        wiki_root: None,
        nudge: std::sync::OnceLock::new(),
        broker: std::sync::OnceLock::new(),
        imessage: Default::default(),
    };

    match approver.run_approve(&action_id).await {
        ApprovalActionOutcome::Failed { message } => assert_eq!(
            message,
            "Owner already replied on this thread at 1714000000100; draft retired, not sent"
        ),
        outcome => panic!("expected retired draft, got {outcome:?}"),
    }
    assert_eq!(gmail.sends.load(Ordering::SeqCst), 0);
    let saved = store.get_action_with_email(&action_id).unwrap();
    assert_eq!(saved.action.status, "superseded");
    assert_eq!(saved.action.error_message.as_deref(), Some("Owner already replied on this thread at 1714000000100; draft retired, not sent"));
}
