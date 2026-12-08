#![allow(clippy::await_holding_lock)]

use async_trait::async_trait;
use augmentagent_channel_whatsapp::{
    send_contact_message, ContactClaim, WaContactSender, WaError,
};
use augmentagent_store::{ActionStatus, Email, Store};
use std::sync::{Mutex, OnceLock};

static ENV_LOCK: OnceLock<Mutex<()>> = OnceLock::new();
const CHAT: &str = "12025550112@s.whatsapp.net";
const ACCOUNT: &str = "whatsapp:device:12025550111";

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

#[derive(Default)]
struct FakeSender {
    account: Mutex<Option<String>>,
    sends: Mutex<Vec<(String, String, String, String)>>,
    timeout: Mutex<bool>,
    delivered: Mutex<Option<String>>,
}

#[async_trait]
impl WaContactSender for FakeSender {
    async fn send_text_with_key(
        &self,
        account: &str,
        chat: &str,
        key: &str,
        text: &str,
    ) -> Result<String, WaError> {
        self.sends.lock().unwrap().push((
            account.into(),
            chat.into(),
            key.into(),
            text.into(),
        ));
        if *self.timeout.lock().unwrap() {
            Err(WaError::Timeout)
        } else {
            Ok("provider-message".into())
        }
    }

    async fn lookup_delivery(
        &self,
        _: &str,
        _: &str,
        _: &str,
    ) -> Result<Option<String>, WaError> {
        Ok(self.delivered.lock().unwrap().clone())
    }

    async fn linked_account(&self) -> Result<Option<String>, WaError> {
        Ok(self.account.lock().unwrap().clone())
    }
}

fn action(store: &Store, name: &str) -> String {
    let email = Email {
        attachments: Vec::new(),
        to: String::new(),
        cc: String::new(),
        message_id: if name == "history" {
            format!("whatsapp-history:{CHAT}:batch:0")
        } else {
            format!("wa:{CHAT}:{name}")
        },
        thread_id: Some(CHAT.into()),
        from: "Fixture <whatsapp:12025550112@s.whatsapp.net>".into(),
        subject: String::new(),
        body: "inbound".into(),
        date: "2026-01-01T00:00:00Z".into(),
        account_entity_id: Some(
            if name == "history" {
                "whatsapp-history"
            } else {
                ACCOUNT
            }
            .into(),
        ),
        platform: "whatsapp".into(),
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
            Some("reply <!--aa:assumes ignored-->"),
            ActionStatus::Pending,
        )
        .unwrap()
}

fn setup(name: &str) -> (tempfile::TempDir, Store, String) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join(name)).unwrap();
    let id = action(&store, name);
    (dir, store, id)
}

#[tokio::test]
async fn approved_reply_goes_to_the_original_chat_and_account_once() {
    let _lock = ENV_LOCK.get_or_init(|| Mutex::new(())).lock().unwrap();
    let _env = Env::set("1");
    let (_dir, store, id) = setup("approved");
    store.allow_whatsapp_outbound(CHAT).unwrap();
    let sender = FakeSender {
        account: Mutex::new(Some(ACCOUNT.into())),
        ..Default::default()
    };
    let row = store.get_action_with_email(&id).unwrap().unwrap();

    send_contact_message(&store, &sender, &row, ContactClaim::Approve).await;
    assert_eq!(sender.sends.lock().unwrap().as_slice(), &[(
        ACCOUNT.into(), CHAT.into(), format!("wa-action:{id}"), "reply".into()
    )]);
    assert_eq!(store.get_action_with_email(&id).unwrap().unwrap().action.status, "sent");
}

#[tokio::test]
async fn gates_refuse_before_claim_for_wrong_account_denied_chat_and_kill_switch() {
    let _lock = ENV_LOCK.get_or_init(|| Mutex::new(())).lock().unwrap();

    for (name, enabled, allowed, account) in [
        ("wrong", "1", true, "whatsapp:device:12025550999"),
        ("denied", "1", false, ACCOUNT),
        ("disabled", "0", true, ACCOUNT),
        ("history", "1", true, ACCOUNT),
    ] {
        let _env = Env::set(enabled);
        let (_dir, store, id) = setup(name);
        if allowed {
            store.allow_whatsapp_outbound(CHAT).unwrap();
        }
        let sender = FakeSender {
            account: Mutex::new(Some(account.into())),
            ..Default::default()
        };
        let row = store.get_action_with_email(&id).unwrap().unwrap();

        let outcome = send_contact_message(&store, &sender, &row, ContactClaim::Approve).await;
        if name == "history" {
            assert!(matches!(
                outcome,
                augmentagent_approval_discord::ApprovalActionOutcome::Failed { message }
                    if message.contains("archive history")
            ));
        }
        assert!(sender.sends.lock().unwrap().is_empty());
        assert_eq!(store.get_action_with_email(&id).unwrap().unwrap().action.status, "pending");
    }
}

#[tokio::test]
async fn timeout_then_lookup_decides_sent_or_retryable_error_without_resending() {
    let _lock = ENV_LOCK.get_or_init(|| Mutex::new(())).lock().unwrap();
    let _env = Env::set("1");

    for (name, delivered, expected) in [
        ("confirmed", Some("provider-message"), "sent"),
        ("unconfirmed", None, "error"),
    ] {
        let (_dir, store, id) = setup(name);
        store.allow_whatsapp_outbound(CHAT).unwrap();
        let sender = FakeSender {
            account: Mutex::new(Some(ACCOUNT.into())),
            timeout: Mutex::new(true),
            delivered: Mutex::new(delivered.map(str::to_owned)),
            ..Default::default()
        };
        let row = store.get_action_with_email(&id).unwrap().unwrap();
        send_contact_message(&store, &sender, &row, ContactClaim::Approve).await;
        assert_eq!(store.get_action_with_email(&id).unwrap().unwrap().action.status, expected);
        assert_eq!(sender.sends.lock().unwrap().len(), 1);

        if delivered.is_none() {
            *sender.timeout.lock().unwrap() = false;
            let retry = store.get_action_with_email(&id).unwrap().unwrap();
            send_contact_message(&store, &sender, &retry, ContactClaim::Approve).await;
            let sends = sender.sends.lock().unwrap();
            assert_eq!(sends.len(), 2);
            assert_eq!(sends[0].2, sends[1].2);
        }
    }
}
