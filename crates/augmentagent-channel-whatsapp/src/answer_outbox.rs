//! Durable WhatsApp query-answer delivery.
use augmentagent_store::{
    delivery::{NewOutboundSend, OutboundOperation, ReconcileOutcome, RetryPolicy},
    Store, SurfaceAccountRef, SurfaceConversationRef,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use augmentagent_phone::Clock;
use std::{path::{Path, PathBuf}, sync::Arc, time::Duration};

const PREFIX: &str = "wa-answer:";

/// One queued part of an answer. `text` is the message, or the caption of a
/// file part. A file part's bytes were copied to `file.path` at enqueue.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Payload {
    pub text: String,
    pub delivery_key: String,
    /// Quoted message (the question), on the first part only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<StagedFile>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StagedFile {
    pub file_name: String,
    pub mime_type: String,
    pub path: PathBuf,
}

/// A part to deliver, before it is queued.
#[derive(Clone, Debug)]
pub enum AnswerPart {
    Text(String),
    File { name: String, mime_type: String, bytes: Vec<u8> },
}

/// Private directory holding staged answer files until they are sent.
pub fn default_staging_dir() -> PathBuf {
    crate::api::default_outgoing_dir().join("answers")
}

/// Copy `bytes` into a 0600 file named by `key` under the private `dir`.
/// Re-staging the same key (a repeated enqueue) keeps the first copy.
fn stage(dir: &Path, key: &str, bytes: &[u8]) -> std::io::Result<PathBuf> {
    std::fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    let path = dir.join(format!("{key}.part"));
    if path.exists() {
        return Ok(path);
    }
    let temp = dir.join(format!("{key}.{}.tmp", std::process::id()));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&temp)?;
    std::io::Write::write_all(&mut file, bytes)?;
    file.sync_all()?;
    std::fs::rename(&temp, &path)?;
    Ok(path)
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

/// Queue every part of one answer under `wa-answer:<inbound id>:<i>` before
/// any send, staging file bytes in the default private directory.
pub fn enqueue_answer(
    store: &Store,
    conversation: &SurfaceConversationRef,
    inbound_id: &str,
    parts: impl IntoIterator<Item = AnswerPart>,
    reply_to: Option<&str>,
    now_ms: i64,
) -> anyhow::Result<()> {
    enqueue_answer_in(store, conversation, inbound_id, parts, reply_to, &default_staging_dir(), now_ms)
}

pub fn enqueue_answer_in(
    store: &Store,
    conversation: &SurfaceConversationRef,
    inbound_id: &str,
    parts: impl IntoIterator<Item = AnswerPart>,
    reply_to: Option<&str>,
    staging: &Path,
    now_ms: i64,
) -> anyhow::Result<()> {
    anyhow::ensure!(!inbound_id.is_empty(), "missing inbound WhatsApp message id");
    let sends = parts.into_iter().enumerate().map(|(index, part)| {
        let idempotency_key = format!("{PREFIX}{inbound_id}:{index}");
        let key_source = serde_json::to_vec(&(conversation.storage_key(), &idempotency_key))?;
        let delivery_key = format!("{:x}", Sha256::digest(key_source))[..24].to_owned();
        let reply_to = (index == 0).then(|| reply_to.map(str::to_owned)).flatten();
        let (operation, payload) = match part {
            AnswerPart::Text(text) => {
                anyhow::ensure!(!text.trim().is_empty(), "empty WhatsApp answer part");
                (OutboundOperation::Post, Payload { text, delivery_key, reply_to, file: None })
            }
            AnswerPart::File { name, mime_type, bytes } => {
                anyhow::ensure!(!name.trim().is_empty() && !mime_type.trim().is_empty(), "WhatsApp file part needs a name and type");
                let path = stage(staging, &delivery_key, &bytes)?;
                let file = Some(StagedFile { file_name: name, mime_type, path });
                (OutboundOperation::Upload, Payload { text: String::new(), delivery_key, reply_to, file })
            }
        };
        Ok(NewOutboundSend {
            conversation: conversation.clone(),
            idempotency_key,
            operation,
            target_message_id: None,
            payload: serde_json::to_string(&payload)?,
            max_attempts: 3,
            interaction_expires_at_ms: None,
        })
    }).collect::<anyhow::Result<Vec<_>>>()?;
    store.enqueue_outbound_batch(&sends, now_ms)?;
    Ok(())
}

/// The staged copy is no longer needed once a part is sent or abandoned.
fn discard_staged(payload: &Payload) {
    if let Some(file) = &payload.file {
        let _ = std::fs::remove_file(&file.path);
    }
}

fn payload(operation: OutboundOperation, raw: &str) -> Option<Payload> {
    let payload: Payload = serde_json::from_str(raw).ok()?;
    let valid = !payload.delivery_key.is_empty()
        && match (&payload.file, operation) {
            (None, OutboundOperation::Post) => !payload.text.trim().is_empty(),
            (Some(file), OutboundOperation::Upload) => !file.file_name.is_empty() && !file.mime_type.is_empty(),
            _ => false,
        };
    valid.then_some(payload)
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
        Ok(id) if !id.is_empty() => {
            store.mark_outbound_sent(send.id, &id, now_ms)?;
            discard_staged(&payload);
        }
        Err(SendError::Retryable) => {
            store.mark_outbound_failed(send.id, "WhatsApp answer temporarily rejected", true, &policy(), now_ms)?;
        }
        Err(SendError::Rejected) => {
            store.mark_outbound_failed(send.id, "WhatsApp answer rejected", false, &policy(), now_ms)?;
            discard_staged(&payload);
        }
        _ => {
            store.mark_outbound_uncertain(send.id, "WhatsApp answer outcome unknown", now_ms)?;
        }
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
        Some(id) if !id.is_empty() => {
            store.resolve_outbound_reconcile(send.id, &ReconcileOutcome::Delivered { provider_message_id: id }, now_ms)?;
            discard_staged(&payload);
        }
        _ => {
            store.defer_outbound_reconcile(send.id, "WhatsApp answer outcome remains unknown", now_ms.saturating_add(30_000), false, 1, now_ms)?;
        }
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
        let chat = conversation.conversation_id();
        let sent = match (&payload.file, &payload.reply_to) {
            (Some(file), reply_to) => {
                // A staged copy that is gone can never be sent; that is final.
                let Ok(bytes) = std::fs::read(&file.path) else { return Err(SendError::Rejected) };
                self.client.send_file(crate::api::SendFile {
                    account: Some(chat.to_string()),
                    chat_jid: chat.to_string(),
                    delivery_key: Some(payload.delivery_key.clone()),
                    file_name: file.file_name.clone(),
                    mime_type: file.mime_type.clone(),
                    caption: payload.text.clone(),
                    bytes,
                    reply_to: reply_to.clone(),
                }).await
            }
            (None, Some(quoted)) => self.client.send_text_reply(chat, chat, &payload.delivery_key, &payload.text, quoted).await,
            (None, None) => self.client.send_text_with_key(chat, chat, &payload.delivery_key, &payload.text).await,
        };
        match sent {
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
