//! Loop result delivery for WhatsApp conversations.

use std::sync::Arc;

use async_trait::async_trait;
use augmentagent_approval_discord::{LoopPoster, LoopRunner};
use augmentagent_store::{Store, SurfaceConversationRef};

use crate::{channel::control_enabled, chunk_for_whatsapp, Jid, WaClient};

pub const WHATSAPP_LOOP_OWNER_PREFIX: &str = "whatsapp|";
pub const WHATSAPP_LOOP_REF_PREFIX: &str = "whatsapp:";

pub fn whatsapp_loop_ref(conversation: &SurfaceConversationRef) -> String {
    format!("{WHATSAPP_LOOP_REF_PREFIX}{}", serde_json::to_string(conversation).expect("a conversation ref serializes"))
}

pub fn parse_whatsapp_loop_ref(channel_ref: &str) -> Option<SurfaceConversationRef> {
    let json = channel_ref.strip_prefix(WHATSAPP_LOOP_REF_PREFIX)?;
    let conversation: SurfaceConversationRef = serde_json::from_str(json).ok()?;
    let account = conversation.account();
    let device = account.account_id().strip_prefix("device:")?;
    if account.platform().as_str() != "whatsapp" || device.is_empty() || !device.bytes().all(|c| c.is_ascii_digit()) || conversation.thread_id().is_some() { return None; }
    let chat = Jid::new(conversation.conversation_id());
    (chat.is_personal() && !chat.user().is_empty() && chat.user().bytes().all(|c| c.is_ascii_digit())).then_some(conversation)
}

pub struct WhatsappLoopPoster { client: WaClient, store: Arc<Store> }

impl WhatsappLoopPoster {
    pub fn new(client: WaClient, store: Arc<Store>) -> Self { Self { client, store } }
    fn destination(&self, channel_ref: &str) -> anyhow::Result<SurfaceConversationRef> {
        let conversation = parse_whatsapp_loop_ref(channel_ref).ok_or_else(|| anyhow::anyhow!("not a WhatsApp loop destination: {channel_ref}"))?;
        if !control_enabled() { anyhow::bail!("AUGMENTAGENT_WHATSAPP_CONTROL_ENABLED is not set (control gate)"); }
        let chat = conversation.conversation_id();
        if !self.store.is_whatsapp_outbound_allowed(chat)? { anyhow::bail!("{chat} not in whatsapp_outbound_allowlist (outbound allowlist gate)"); }
        Ok(conversation)
    }
    async fn send(&self, channel_ref: &str, body: &str) -> anyhow::Result<()> {
        let conversation = self.destination(channel_ref)?;
        for chunk in chunk_for_whatsapp(body) { self.client.send_text(conversation.conversation_id(), &chunk).await?; }
        Ok(())
    }
}

#[async_trait]
impl LoopPoster for WhatsappLoopPoster {
    async fn post_to(&self, channel_ref: &str, body: &str) -> anyhow::Result<()> { self.send(channel_ref, body).await }
    async fn post_reminder(&self, channel_ref: &str, body: &str, loop_id: &str, _cycle_ms: i64) -> anyhow::Result<()> {
        self.send(channel_ref, &format!("{body}\n\nReply \"loop ack {loop_id}\" or \"loop dismiss {loop_id}\".")).await
    }
}

pub struct WhatsappAwareLoopPoster { pub whatsapp: Option<Arc<dyn LoopPoster>>, pub other: Arc<dyn LoopPoster> }

#[async_trait]
impl LoopPoster for WhatsappAwareLoopPoster {
    async fn post_to(&self, channel_ref: &str, body: &str) -> anyhow::Result<()> {
        if channel_ref.starts_with(WHATSAPP_LOOP_REF_PREFIX) {
            self.whatsapp.as_ref().ok_or_else(|| anyhow::anyhow!("WhatsApp is not configured in this daemon"))?.post_to(channel_ref, body).await
        } else { self.other.post_to(channel_ref, body).await }
    }
    async fn post_reminder(&self, channel_ref: &str, body: &str, loop_id: &str, cycle_ms: i64) -> anyhow::Result<()> {
        if channel_ref.starts_with(WHATSAPP_LOOP_REF_PREFIX) {
            self.whatsapp.as_ref().ok_or_else(|| anyhow::anyhow!("WhatsApp is not configured in this daemon"))?.post_reminder(channel_ref, body, loop_id, cycle_ms).await
        } else { self.other.post_reminder(channel_ref, body, loop_id, cycle_ms).await }
    }
}

pub struct WhatsappAwareRunner { pub whatsapp: bool, pub inner: Arc<dyn LoopRunner>, pub other: Arc<dyn LoopRunner> }

#[async_trait]
impl LoopRunner for WhatsappAwareRunner {
    async fn run_prompt(&self, request_id: &str, owner: &str, prompt: &str, model_profile: Option<&str>) -> anyhow::Result<String> {
        if owner.starts_with(WHATSAPP_LOOP_OWNER_PREFIX) {
            if !self.whatsapp { anyhow::bail!("WhatsApp is not configured in this daemon; the loop was not run"); }
            self.inner.run_prompt(request_id, owner, prompt, model_profile).await
        } else { self.other.run_prompt(request_id, owner, prompt, model_profile).await }
    }
}