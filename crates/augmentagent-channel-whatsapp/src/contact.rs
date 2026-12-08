use async_trait::async_trait;
use augmentagent_approval_discord::{strip_assumes_for_send, ApprovalActionOutcome};
use augmentagent_store::{ActionStatus, ActionWithEmail, Store};

use crate::{control_enabled, Jid, WaClient, WaError, ACCOUNT_ENTITY_ID_PREFIX, PLATFORM};

const UNCONFIRMED_DELIVERY: &str = "delivery unconfirmed; approve again to retry";

#[async_trait]
pub trait WaContactSender: Send + Sync {
    async fn send_text_with_key(
        &self,
        account: &str,
        chat: &str,
        key: &str,
        text: &str,
    ) -> Result<String, WaError>;

    async fn lookup_delivery(
        &self,
        account: &str,
        chat: &str,
        key: &str,
    ) -> Result<Option<String>, WaError>;

    /// The linked sidecar device in stored `whatsapp:device:<phone>` form.
    async fn linked_account(&self) -> Result<Option<String>, WaError>;
}

#[async_trait]
impl WaContactSender for WaClient {
    async fn send_text_with_key(
        &self,
        account: &str,
        chat: &str,
        key: &str,
        text: &str,
    ) -> Result<String, WaError> {
        self.send_text_with_key(account, chat, key, text).await
    }

    async fn lookup_delivery(
        &self,
        account: &str,
        chat: &str,
        key: &str,
    ) -> Result<Option<String>, WaError> {
        self.lookup_delivery(account, chat, key).await
    }

    async fn linked_account(&self) -> Result<Option<String>, WaError> {
        let status = self.status().await?;
        Ok(status
            .get("device_jid")
            .and_then(serde_json::Value::as_str)
            .map(Jid::new)
            .map(|jid| jid.user().to_owned())
            .filter(|phone| !phone.is_empty())
            .map(|phone| format!("{ACCOUNT_ENTITY_ID_PREFIX}:device:{phone}")))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContactClaim {
    Approve,
    SendNow,
    Due { now_ms: i64 },
}

fn failed(message: impl Into<String>) -> ApprovalActionOutcome {
    ApprovalActionOutcome::Failed {
        message: message.into(),
    }
}

fn resolved(store: &Store, action_id: &str) -> ApprovalActionOutcome {
    match store.get_action_with_email(action_id).ok().flatten() {
        Some(action) => ApprovalActionOutcome::AlreadyResolved {
            status: action.action.status,
            detail: action.action.error_message,
        },
        None => ApprovalActionOutcome::AlreadyResolved {
            status: "resolved".into(),
            detail: None,
        },
    }
}

fn action_from_claim(action: &ActionWithEmail, claim: ContactClaim) -> Option<ActionStatus> {
    match (action.action.status.as_str(), claim) {
        ("pending", ContactClaim::Approve) => Some(ActionStatus::Pending),
        ("error", ContactClaim::Approve) => Some(ActionStatus::Error),
        ("scheduled", ContactClaim::SendNow | ContactClaim::Due { .. }) => {
            Some(ActionStatus::Scheduled)
        }
        _ => None,
    }
}

/// Sends the durable WhatsApp action draft after all routing and policy gates
/// pass. The action row, not current configuration, supplies the account,
/// destination and body.
pub async fn send_contact_message(
    store: &Store,
    sender: &dyn WaContactSender,
    action: &ActionWithEmail,
    claim: ContactClaim,
) -> ApprovalActionOutcome {
    let action_id = action.action.id.as_str();
    let Some(from) = action_from_claim(action, claim) else {
        return resolved(store, action_id);
    };
    let email = &action.email;
    if email.platform != PLATFORM {
        return failed("action is not a WhatsApp contact message");
    }
    let Some(chat) = email.thread_id.as_deref().filter(|chat| !chat.trim().is_empty()) else {
        return failed("no WhatsApp chat recorded for this draft");
    };
    if email.account_entity_id.as_deref() == Some("whatsapp-history")
        || chat.starts_with("whatsapp-history:")
        || email.message_id.starts_with("whatsapp-history:")
    {
        return failed("WhatsApp archive history cards cannot be sent through the sidecar");
    }
    let Some(account) = email
        .account_entity_id
        .as_deref()
        .filter(|account| account.starts_with("whatsapp:device:"))
        .filter(|account| account.len() > "whatsapp:device:".len())
    else {
        return failed("no linked WhatsApp account recorded for this draft");
    };
    let linked = match sender.linked_account().await {
        Ok(Some(account)) if !account.trim().is_empty() => account,
        Ok(_) => return failed("no linked WhatsApp account is available to send this draft"),
        Err(error) => return failed(format!("checking linked WhatsApp account: {error}")),
    };
    if account != linked {
        return failed("the recorded WhatsApp account does not match the linked sidecar account");
    }
    if !control_enabled() {
        return failed("WhatsApp control surface is disabled");
    }
    match store.is_whatsapp_outbound_allowed(chat) {
        Ok(true) => {}
        Ok(false) => return failed("the recorded WhatsApp chat is not allowed for outbound sends"),
        Err(error) => return failed(format!("checking WhatsApp outbound policy: {error}")),
    }
    let text = strip_assumes_for_send(action.action.draft_body.as_deref().unwrap_or_default())
        .trim()
        .to_owned();
    if text.is_empty() {
        return failed("no draft to send");
    }

    let claimed = match claim {
        ContactClaim::Due { now_ms } => store.claim_due_action_for_send(action_id, now_ms, "whatsapp"),
        _ => store.claim_action_for_send(action_id, from, "whatsapp"),
    };
    match claimed {
        Ok(true) => {}
        Ok(false) => return resolved(store, action_id),
        Err(error) => return failed(format!("claim for send failed: {error}")),
    }

    let key = format!("wa-action:{action_id}");
    match sender.send_text_with_key(account, chat, &key, &text).await {
        Ok(message_id) if !message_id.trim().is_empty() => {
            let _ = store.finish_send_sent(action_id, "whatsapp");
            ApprovalActionOutcome::Approved
        }
        Ok(_) | Err(_) => match sender.lookup_delivery(account, chat, &key).await {
            Ok(Some(message_id)) if !message_id.trim().is_empty() => {
                let _ = store.finish_send_sent(action_id, "whatsapp");
                ApprovalActionOutcome::Approved
            }
            _ => {
                let _ = store.finish_send_error(action_id, UNCONFIRMED_DELIVERY, None, "whatsapp");
                failed(UNCONFIRMED_DELIVERY)
            }
        },
    }
}
