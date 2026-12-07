//! Durable WhatsApp notification delivery.
use augmentagent_store::{
    delivery::{EnqueueOutcome, NewOutboundSend, OutboundOperation, RetryPolicy, SendStatus},
    Store, SurfaceAccountRef, SurfaceConversationRef,
};

const PREFIX: &str = "wa-notify:";
const MAX_ATTEMPTS: u32 = 3;
const GATE_RETRY_MS: i64 = 60_000;

fn notification_key(class: &str, dedupe_key: &str) -> String {
    let escape = |part: &str| part.replace('%', "%25").replace(':', "%3A");
    format!("{PREFIX}{}:{}", escape(class), escape(dedupe_key))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Enqueued {
    Queued,
    Duplicate,
}

pub struct WhatsappNotifier<'a> {
    store: &'a Store,
    destination: SurfaceConversationRef,
}

impl<'a> WhatsappNotifier<'a> {
    pub fn new(store: &'a Store, destination: SurfaceConversationRef) -> Self {
        Self { store, destination }
    }

    pub fn enqueue(
        &self,
        class: &str,
        dedupe_key: &str,
        body: &str,
        due_at_ms: i64,
    ) -> anyhow::Result<Enqueued> {
        anyhow::ensure!(
            !class.trim().is_empty()
                && !dedupe_key.trim().is_empty()
                && !body.trim().is_empty()
                && body.len() <= 256_000,
            "invalid WhatsApp notification"
        );
        let key = notification_key(class, dedupe_key);
        let send = NewOutboundSend {
            conversation: self.destination.clone(),
            idempotency_key: key,
            operation: OutboundOperation::Post,
            target_message_id: None,
            payload: body.into(),
            max_attempts: MAX_ATTEMPTS,
            interaction_expires_at_ms: None,
        };
        Ok(match self.store.enqueue_outbound_send_at(&send, due_at_ms, due_at_ms)? {
            EnqueueOutcome::Queued { .. } => Enqueued::Queued,
            EnqueueOutcome::Duplicate { .. } => Enqueued::Duplicate,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SendError {
    Retryable,
    Rejected,
    Uncertain,
}

#[async_trait::async_trait]
pub trait Transport: Send + Sync {
    async fn send_text_with_key(
        &self,
        account: &SurfaceAccountRef,
        chat: &str,
        key: &str,
        body: &str,
    ) -> Result<String, SendError>;

    async fn lookup_delivery(
        &self,
        _account: &SurfaceAccountRef,
        _chat: &str,
        _key: &str,
    ) -> Option<String> {
        None
    }
}


#[async_trait::async_trait]
impl Transport for crate::WaClient {
    async fn send_text_with_key(
        &self,
        account: &SurfaceAccountRef,
        chat: &str,
        key: &str,
        body: &str,
    ) -> Result<String, SendError> {
        match self
            .send_text_with_key(account.account_id(), chat, key, body)
            .await
        {
            Ok(id) if !id.is_empty() => Ok(id),
            Ok(_) => Err(SendError::Uncertain),
            Err(crate::WaError::Sidecar { kind, .. })
                if matches!(kind.as_str(), "NotPaired" | "NotConnected") =>
            {
                Err(SendError::Retryable)
            }
            Err(crate::WaError::Sidecar { kind, .. }) if kind == "BadRequest" => {
                Err(SendError::Rejected)
            }
            Err(_) => Err(SendError::Uncertain),
        }
    }

    async fn lookup_delivery(
        &self,
        account: &SurfaceAccountRef,
        chat: &str,
        key: &str,
    ) -> Option<String> {
        self.lookup_delivery(account.account_id(), chat, key)
            .await
            .ok()
            .flatten()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Sent { key: String },
    Deferred { key: String },
    Abandoned { key: String, error: String },
}

fn notification_rows(
    store: &Store,
    account: &SurfaceAccountRef,
) -> anyhow::Result<Vec<augmentagent_store::delivery::OutboundSend>> {
    Ok(store.outbound_sends_with_key_prefix(account, PREFIX, &[])?)
}

fn gate_open(store: &Store, conversation: &SurfaceConversationRef) -> bool {
    crate::control_enabled()
        && store
            .is_whatsapp_outbound_allowed(conversation.conversation_id())
            .unwrap_or(false)
}

fn late_body(body: &str, due_at_ms: i64, now_ms: i64, late_after_ms: i64) -> String {
    if now_ms.saturating_sub(due_at_ms) > late_after_ms {
        let hour = due_at_ms.div_euclid(3_600_000).rem_euclid(24);
        let minute = due_at_ms.div_euclid(60_000).rem_euclid(60);
        format!("(late, due {hour:02}:{minute:02} UTC)\n{body}")
    } else {
        body.into()
    }
}

async fn reconcile_next(
    store: &Store,
    account: &SurfaceAccountRef,
    transport: &dyn Transport,
    now_ms: i64,
) -> anyhow::Result<Option<Outcome>> {
    let Some(send) = store
        .outbound_sends_awaiting_reconcile_for(account, now_ms)?
        .into_iter()
        .find(|send| send.idempotency_key.starts_with(PREFIX))
    else {
        return Ok(None);
    };
    let key = send.idempotency_key.clone();
    if let Some(id) = transport
        .lookup_delivery(account, send.conversation.conversation_id(), &key)
        .await
        .filter(|id| !id.is_empty())
    {
        use augmentagent_store::delivery::ReconcileOutcome;
        store.resolve_outbound_reconcile(
            send.id,
            &ReconcileOutcome::Delivered {
                provider_message_id: id,
            },
            now_ms,
        )?;
        return Ok(Some(Outcome::Sent { key }));
    }
    let status = store.defer_outbound_reconcile(
        send.id,
        "WhatsApp delivery outcome remains unknown",
        now_ms.saturating_add(GATE_RETRY_MS),
        true,
        MAX_ATTEMPTS,
        now_ms,
    )?;
    Ok(Some(if status == SendStatus::DeadLetter {
        Outcome::Abandoned {
            key,
            error: "WhatsApp delivery outcome remains unknown".into(),
        }
    } else {
        Outcome::Deferred { key }
    }))
}

/// Deliver one due notification. Gate checks happen before claiming, so a
/// disabled control surface leaves the row queued without consuming retries.
pub async fn deliver_next(
    store: &Store,
    account: &SurfaceAccountRef,
    transport: &dyn Transport,
    now_ms: i64,
    late_after_ms: i64,
) -> anyhow::Result<Option<Outcome>> {
    anyhow::ensure!(
        account.platform().as_str() == "whatsapp",
        "WhatsApp delivery account required"
    );
    if let Some(outcome) = reconcile_next(store, account, transport, now_ms).await? {
        return Ok(Some(outcome));
    }

    let rows = notification_rows(store, account)?;
    if let Some(send) = rows.iter().find(|send| {
        matches!(send.status, SendStatus::Queued | SendStatus::Failed)
            && send.next_attempt_at_ms <= now_ms
    }) {
        if !gate_open(store, &send.conversation) {
            store.reschedule_outbound_send(
                send.id,
                None,
                now_ms.saturating_add(GATE_RETRY_MS),
                now_ms,
            )?;
            return Ok(Some(Outcome::Deferred {
                key: send.idempotency_key.clone(),
            }));
        }
    } else {
        return Ok(None);
    }

    let Some(send) = store.claim_next_outbound_send_for_prefix(account, PREFIX, now_ms)? else {
        return Ok(None);
    };
    if !gate_open(store, &send.conversation) {
        // The gate was checked before the claim; a concurrent close is safely
        // treated as retryable rather than risking an unauthorized send.
        let status = store.mark_outbound_failed(
            send.id,
            "WhatsApp outbound gate closed during claim",
            true,
            &RetryPolicy {
                base_delay_ms: GATE_RETRY_MS,
                max_delay_ms: GATE_RETRY_MS,
            },
            now_ms,
        )?;
        return Ok(Some(if status == SendStatus::DeadLetter {
            Outcome::Abandoned {
                key: send.idempotency_key,
                error: "WhatsApp outbound gate closed during claim".into(),
            }
        } else {
            Outcome::Deferred {
                key: send.idempotency_key,
            }
        }));
    }

    let key = send.idempotency_key.clone();
    let body = late_body(&send.payload, send.next_attempt_at_ms, now_ms, late_after_ms);
    match transport
        .send_text_with_key(account, send.conversation.conversation_id(), &key, &body)
        .await
    {
        Ok(id) if !id.is_empty() => {
            store.mark_outbound_sent(send.id, &id, now_ms)?;
            Ok(Some(Outcome::Sent { key }))
        }
        Err(SendError::Uncertain) | Ok(_) => {
            store.mark_outbound_uncertain(send.id, "WhatsApp send outcome unknown", now_ms)?;
            Ok(Some(Outcome::Deferred { key }))
        }
        Err(SendError::Retryable) => {
            let error = "WhatsApp rejected send temporarily";
            let status = store.mark_outbound_failed(
                send.id,
                error,
                true,
                &RetryPolicy {
                    base_delay_ms: 1_000,
                    max_delay_ms: 30_000,
                },
                now_ms,
            )?;
            Ok(Some(if status == SendStatus::DeadLetter {
                Outcome::Abandoned {
                    key,
                    error: error.into(),
                }
            } else {
                Outcome::Deferred { key }
            }))
        }
        Err(SendError::Rejected) => {
            let error = "WhatsApp rejected send";
            store.mark_outbound_failed(
                send.id,
                error,
                false,
                &RetryPolicy {
                    base_delay_ms: 1_000,
                    max_delay_ms: 30_000,
                },
                now_ms,
            )?;
            Ok(Some(Outcome::Abandoned {
                key,
                error: error.into(),
            }))
        }
    }
}
