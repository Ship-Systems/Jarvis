//! Durable WhatsApp query-answer delivery.
use augmentagent_store::{
    delivery::{NewOutboundSend, OutboundOperation, ReconcileOutcome, RetryPolicy},
    Store, SurfaceAccountRef, SurfaceConversationRef,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use augmentagent_phone::Clock;
use std::{sync::Arc, time::Duration};

const PREFIX: &str = "wa-answer:";

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Payload {
    pub text: String,
    pub delivery_key: String,
}

#[derive(Debug)]
pub enum SendError {
    Retryable,
    Rejected,
    Uncertain,
}

#[async_trait::async_trait]
pub trait Transport: Send + Sync {
    async fn send(&self, conversation: &SurfaceConversationRef, payload: &Payload)
        -> Result<String, SendError>;
    async fn lookup(&self, _conversation: &SurfaceConversationRef, _payload: &Payload) -> Option<String> {
        None
    }
}

pub fn enqueue_answer(
    store: &Store,
    conversation: &SurfaceConversationRef,
    inbound_id: &str,
    parts: impl IntoIterator<Item = String>,
    now_ms: i64,
) -> anyhow::Result<()> {
    anyhow::ensure!(!inbound_id.is_empty(), "missing inbound WhatsApp message id");
    let sends = parts.into_iter().enumerate().map(|(index, text)| {
        anyhow::ensure!(!text.trim().is_empty(), "empty WhatsApp answer part");
        let idempotency_key = format!("{PREFIX}{inbound_id}:{index}");
        let key_source = serde_json::to_vec(&(conversation.storage_key(), &idempotency_key))?;
        let payload = Payload {
            text,
            delivery_key: format!("{:x}", Sha256::digest(key_source))[..24].to_owned(),
        };
        Ok(NewOutboundSend {
            conversation: conversation.clone(),
            idempotency_key,
            operation: OutboundOperation::Post,
            target_message_id: None,
            payload: serde_json::to_string(&payload)?,
            max_attempts: 3,
            interaction_expires_at_ms: None,
        })
    }).collect::<anyhow::Result<Vec<_>>>()?;
    store.enqueue_outbound_batch(&sends, now_ms)?;
    Ok(())
}

fn payload(operation: OutboundOperation, raw: &str) -> Option<Payload> {
    (operation == OutboundOperation::Post)
        .then(|| serde_json::from_str(raw).ok())
        .flatten()
        .filter(|payload: &Payload| !payload.text.trim().is_empty() && !payload.delivery_key.is_empty())
}

pub async fn deliver_next(
    store: &Store,
    account: &SurfaceAccountRef,
    transport: &dyn Transport,
    now_ms: i64,
) -> anyhow::Result<bool> {
    let Some(send) = store.claim_next_outbound_send_for_prefix(account, PREFIX, now_ms)? else {
        return Ok(false);
    };
    let Some(payload) = payload(send.operation, &send.payload) else {
        store.mark_outbound_failed(send.id, "invalid WhatsApp answer payload", false, &policy(), now_ms)?;
        return Ok(true);
    };
    let result = tokio::time::timeout(Duration::from_secs(20), transport.send(&send.conversation, &payload))
        .await
        .unwrap_or(Err(SendError::Uncertain));
    match result {
        Ok(id) if !id.is_empty() => store.mark_outbound_sent(send.id, &id, now_ms)?,
        Err(SendError::Retryable) => store.mark_outbound_failed(send.id, "WhatsApp answer temporarily rejected", true, &policy(), now_ms)?,
        Err(SendError::Rejected) => store.mark_outbound_failed(send.id, "WhatsApp answer rejected", false, &policy(), now_ms)?,
        _ => store.mark_outbound_uncertain(send.id, "WhatsApp answer outcome unknown", now_ms)?,
    }
    Ok(true)
}

fn policy() -> RetryPolicy {
    RetryPolicy { base_delay_ms: 1000, max_delay_ms: 30_000 }
}

pub async fn reconcile_next(
    store: &Store,
    account: &SurfaceAccountRef,
    transport: &dyn Transport,
    now_ms: i64,
) -> anyhow::Result<bool> {
    let Some(send) = store.outbound_sends_awaiting_reconcile_for(account, now_ms)?
        .into_iter().find(|send| send.idempotency_key.starts_with(PREFIX) && send.next_attempt_at_ms <= now_ms) else {
        return Ok(false);
    };
    let Some(payload) = payload(send.operation, &send.payload) else {
        store.abandon_outbound_send(send.id, "invalid WhatsApp answer payload", now_ms)?;
        return Ok(true);
    };
    match tokio::time::timeout(Duration::from_secs(10), transport.lookup(&send.conversation, &payload)).await.ok().flatten() {
        Some(id) if !id.is_empty() => store.resolve_outbound_reconcile(send.id, &ReconcileOutcome::Delivered { provider_message_id: id }, now_ms)?,
        _ => store.defer_outbound_reconcile(send.id, "WhatsApp answer outcome remains unknown", now_ms.saturating_add(30_000), false, 1, now_ms)?,
    }
    Ok(true)
}

pub struct WhatsappTransport {
    client: crate::WaClient,
    store: Arc<Store>,
}
impl WhatsappTransport {
    pub fn new(client: crate::WaClient, store: Arc<Store>) -> Self { Self { client, store } }

    fn allowed(&self, conversation: &SurfaceConversationRef) -> bool {
        let number = conversation.account().account_id().strip_prefix("device:").unwrap_or("");
        conversation.account().platform().as_str() == "whatsapp"
            && !number.is_empty()
            && number.bytes().all(|byte| byte.is_ascii_digit())
            && conversation.conversation_id() == format!("{number}@s.whatsapp.net")
            && self.store.is_whatsapp_outbound_allowed(conversation.conversation_id()).unwrap_or(false)
    }
}
#[async_trait::async_trait]
impl Transport for WhatsappTransport {
    async fn send(&self, conversation: &SurfaceConversationRef, payload: &Payload) -> Result<String, SendError> {
        if !crate::control_enabled() {
            return Err(SendError::Retryable);
        }
        if !self.allowed(conversation) {
            return Err(SendError::Rejected);
        }
        match self.client.send_text_with_key(
            conversation.conversation_id(), conversation.conversation_id(), &payload.delivery_key, &payload.text,
        ).await {
            Ok(id) if !id.is_empty() => Ok(id),
            Err(crate::WaError::Sidecar { kind, .. }) if matches!(kind.as_str(), "NotPaired" | "NotConnected") => Err(SendError::Retryable),
            Err(crate::WaError::Sidecar { kind, .. }) if kind == "BadRequest" => Err(SendError::Rejected),
            _ => Err(SendError::Uncertain),
        }
    }
    async fn lookup(&self, conversation: &SurfaceConversationRef, payload: &Payload) -> Option<String> {
        if !crate::control_enabled() || !self.allowed(conversation) { return None; }
        self.client.lookup_delivery(conversation.conversation_id(), conversation.conversation_id(), &payload.delivery_key).await.ok().flatten()
    }
}

pub async fn run_delivery(
    store: Arc<Store>,
    account: SurfaceAccountRef,
    transport: Arc<dyn Transport>,
    wake: Arc<tokio::sync::Notify>,
    shutdown: tokio_util::sync::CancellationToken,
) -> anyhow::Result<()> {
    loop {
        let delivered = tokio::select! {
            _ = shutdown.cancelled() => return Ok(()),
            result = deliver_next(&store, &account, transport.as_ref(), augmentagent_phone::SystemClock.now_ms()) => result?,
        };
        let reconciled = reconcile_next(
            &store,
            &account,
            transport.as_ref(),
            augmentagent_phone::SystemClock.now_ms(),
        )
        .await?;
        if delivered || reconciled {
            continue;
        }
        tokio::select! {
            _ = shutdown.cancelled() => return Ok(()),
            _ = wake.notified() => {},
            _ = tokio::time::sleep(Duration::from_secs(1)) => {},
        }
    }
}
