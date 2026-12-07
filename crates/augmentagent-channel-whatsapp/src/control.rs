//! WhatsApp agent control / approval surface (#102) — the WhatsApp analogue
//! of the Discord bot.
//!
//! Implements the **same** [`ApprovalBroker`] contract the Discord broker
//! implements, so a queued draft can be approved / revised / declined from a
//! WhatsApp control thread, plus a query/command path mirroring the Discord
//! query mode (wiki / email / web questions).
//!
//! ## Differences from the Discord broker
//!
//! WhatsApp has no buttons or modals — everything is plain text. So:
//!
//! - `post_approval` sends a formatted text card to the **control chat** and
//!   remembers `action_id` as that chat's *active* card. The card explains
//!   the text verbs.
//! - Inbound messages from the control chat are parsed by
//!   [`WhatsappControlSurface::handle_control_message`]:
//!   - `approve` / `ok` / `send`              → `ApprovalActionHandler::approve`
//!   - `revise <feedback>` / `redo <feedback>`→ `ApprovalActionHandler::revise`
//!   - `decline` / `skip` / `no`              → `ApprovalActionHandler::skip`
//!   - `schedule <ref> <when>` / `reschedule` → schedule handler verbs
//!   - `sendnow`, `requeue`, `cancel`, `status` → scheduled-action controls
//!   - registered owner commands              → `QueryHandler::owner_command`
//!   - anything else                          → `QueryHandler::answer`
//!     (wiki / email / web question, same quality as Discord query mode)
//!
//! ## Safety gates (#40 / #74 / #102)
//!
//! Reuses the #12 sidecar transport (an additional consumer of the shared
//! [`WaClient`], NOT a second client). Every outbound send is gated on:
//!
//! 1. `AUGMENTAGENT_WHATSAPP_CONTROL_ENABLED` truthy (global ban-risk
//!    kill-switch — see [`crate::channel::control_enabled`]), AND
//! 2. the control chat being in `whatsapp_outbound_allowlist`, AND
//! 3. the message originating from the *designated control chat* (the user's
//!    own self-chat / a single configured JID) — never an arbitrary contact.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use tokio::sync::Mutex;
use tracing::{info, warn};

use augmentagent_approval_discord::{
    extract_text, inbound,
    owner_commands::{find, OwnerCommand, PlainText, WhatsappMapping, OWNER_COMMANDS},
    ApprovalActionHandler, ApprovalActionOutcome, ApprovalBroker, ApprovalCardSurface,
    ApprovalError, AuditCtx, QueryHandler,
};
use augmentagent_store::{
    ApprovalCardState, Email, Store, SurfaceAccountRef, SurfaceConversationRef, SurfaceMessageRef,
    SurfacePlatform,
};

use crate::api::WaClient;
use crate::channel::control_enabled;
use crate::types::WaMessage;

/// Parsed control verb.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ControlCommand {
    Approve,
    Decline,
    Revise(String),
    Schedule { target: String, when: String, reschedule: bool },
    SendNow(String),
    Requeue(String),
    Cancel(String),
    Status(String),
    /// Free-text query routed to the wiki/email/web `QueryHandler`.
    Query(String),
}

/// Parse a control-chat message body into a [`ControlCommand`]. Case- and
/// whitespace-insensitive on the verb; the rest of the line is the argument.
pub fn parse_control_command(body: &str) -> ControlCommand {
    let trimmed = body.trim();
    let lower = trimmed.to_ascii_lowercase();
    let first = lower.split_whitespace().next().unwrap_or("");
    match first {
        "approve" | "ok" | "okay" | "send" | "yes" | "y" | "👍" => ControlCommand::Approve,
        "decline" | "skip" | "no" | "n" | "reject" | "👎" => ControlCommand::Decline,
        "revise" | "redo" | "edit" | "change" => {
            let rest = trimmed
                .split_once(char::is_whitespace)
                .map(|(_, r)| r.trim().to_string())
                .unwrap_or_default();
            ControlCommand::Revise(rest)
        }
        "schedule" | "reschedule" => {
            let rest = trimmed.split_once(char::is_whitespace).map(|(_, r)| r.trim()).unwrap_or("");
            let (target, when) = rest.split_once(char::is_whitespace)
                .map(|(target, when)| (target.trim().to_string(), when.trim().to_string()))
                .unwrap_or_else(|| (rest.to_string(), String::new()));
            ControlCommand::Schedule { target, when, reschedule: first == "reschedule" }
        }
        "sendnow" => ControlCommand::SendNow(command_target(trimmed)),
        "requeue" => ControlCommand::Requeue(command_target(trimmed)),
        "cancel" => ControlCommand::Cancel(command_target(trimmed)),
        "status" => ControlCommand::Status(command_target(trimmed)),
        _ => ControlCommand::Query(trimmed.to_string()),
    }
}

fn command_target(body: &str) -> String {
    body.split_once(char::is_whitespace)
        .map(|(_, target)| target.trim().to_string())
        .unwrap_or_default()
}

fn now_millis() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as i64
}

fn format_schedule_time(at_ms: i64, zone: &augmentagent_approval_discord::timeparse::Zone) -> String {
    let local = augmentagent_approval_discord::timeparse::at_in(at_ms, zone);
    format!("{} {}", augmentagent_approval_discord::timeparse::describe_send_time(at_ms, zone), local.format("%:z"))
}

fn whatsapp_command(text: &str) -> Option<&'static OwnerCommand> {
    let text = text.trim();
    let (sigil, text) = match text.strip_prefix('!') {
        Some(text) => (true, text),
        None => (false, text),
    };
    let word = text.split_whitespace().next()?;
    let command = find(word)?;
    let has_arguments = text.split_once(char::is_whitespace).is_some();
    match command.plain {
        PlainText::Prefix if !sigil => Some(command),
        PlainText::Sigil if sigil => Some(command),
        PlainText::Exact if sigil || !has_arguments || command.name == "help" => Some(command),
        _ => None,
    }
}

fn whatsapp_help(command: Option<&OwnerCommand>) -> String {
    match command {
        Some(command) => format!(
            "{}\nWhatsApp: {}",
            command.usage,
            match command.whatsapp {
                WhatsappMapping::Command => "available",
                WhatsappMapping::Blocked { reason, .. } => reason,
                WhatsappMapping::Missing => "not mapped",
            }
        ),
        None => format!(
            "Owner commands:\n{}",
            OWNER_COMMANDS.iter().map(|command| format!(
                "{} — WhatsApp: {}",
                command.usage,
                match command.whatsapp {
                    WhatsappMapping::Command => "available",
                    WhatsappMapping::Blocked { reason, .. } => reason,
                    WhatsappMapping::Missing => "not mapped",
                }
            )).collect::<Vec<_>>().join("\n")
        ),
    }
}

#[derive(Clone)]
pub struct WhatsappControlConfig {
    /// The single designated control chat JID (bare). Inbound from any other
    /// chat is NOT treated as a control command. Typically the user's own
    /// self-chat or a dedicated thread with the agent.
    pub control_chat_jid: String,
}

struct PreparedMediaQuery {
    prompt: String,
    rejected: Vec<inbound::Rejected>,
    paths: Vec<PathBuf>,
}

impl PreparedMediaQuery {
    async fn cleanup(&self) {
        for path in &self.paths {
            let _ = tokio::fs::remove_file(path).await;
        }
    }
}

impl Drop for PreparedMediaQuery {
    fn drop(&mut self) {
        for path in &self.paths {
            let _ = std::fs::remove_file(path);
        }
    }
}

async fn prepare_media_query(client: &WaClient, msg: &WaMessage, caption: &str) -> PreparedMediaQuery {
    let Some(media) = &msg.metadata.media else {
        return PreparedMediaQuery { prompt: caption.to_string(), rejected: Vec::new(), paths: Vec::new() };
    };
    let filename = if media.file_name.trim().is_empty() { "attachment" } else { &media.file_name };
    let content_type = (!media.mime_type.trim().is_empty()).then_some(media.mime_type.as_str());
    let mut rejected = Vec::new();
    let mut paths = Vec::new();
    let mut images = Vec::new();
    let mut text_files = Vec::new();
    let kind = match inbound::classify(filename, content_type, media.size) {
        Ok(kind) => kind,
        Err(reason) => {
            rejected.push(inbound::Rejected { filename: filename.into(), reason });
            return PreparedMediaQuery { prompt: caption.to_string(), rejected, paths };
        }
    };
    let key = format!("{}|{}", msg.chat.bare(), msg.id);
    let downloaded = match client.download_media(&key, kind.download_cap()).await {
        Ok(file) => file.path,
        Err(_) => {
            rejected.push(inbound::Rejected { filename: filename.into(), reason: inbound::RejectReason::Unavailable("unavailable".into()) });
            return PreparedMediaQuery { prompt: caption.to_string(), rejected, paths };
        }
    };
    paths.push(downloaded.clone());
    match kind {
        inbound::InboundKind::Image => images.push(downloaded),
        inbound::InboundKind::Text => match tokio::fs::read(&downloaded).await {
            Ok(bytes) => {
                let (text, truncated) = inbound::truncate_text_bytes(&bytes);
                let text_path = downloaded.with_file_name(format!("{}.txt", downloaded.file_name().and_then(|n| n.to_str()).unwrap_or("attachment")));
                match inbound::write_private_attachment(&text_path, text).await {
                    Ok(()) => {
                        paths.push(text_path.clone());
                        text_files.push(inbound::TextAttachment { path: text_path, truncated, original_size: bytes.len() as u64, note: None });
                    }
                    Err(_) => rejected.push(inbound::Rejected { filename: filename.into(), reason: inbound::RejectReason::Unavailable("unavailable".into()) }),
                }
            }
            Err(_) => rejected.push(inbound::Rejected { filename: filename.into(), reason: inbound::RejectReason::Unavailable("unavailable".into()) }),
        },
        inbound::InboundKind::Doc(doc_kind) => match extract_text(doc_kind, &downloaded, None).await {
            Ok(extracted) => {
                let bytes = extracted.text.as_bytes();
                let (text, truncated) = inbound::truncate_text_bytes(bytes);
                let text_path = downloaded.with_file_name(format!("{}.txt", downloaded.file_name().and_then(|n| n.to_str()).unwrap_or("attachment")));
                match inbound::write_private_attachment(&text_path, text).await {
                    Ok(()) => {
                        paths.push(text_path.clone());
                        text_files.push(inbound::TextAttachment { path: text_path, truncated, original_size: bytes.len() as u64, note: None });
                    }
                    Err(_) => rejected.push(inbound::Rejected { filename: filename.into(), reason: inbound::RejectReason::Unavailable("unavailable".into()) }),
                }
            }
            Err(_) => rejected.push(inbound::Rejected { filename: filename.into(), reason: inbound::RejectReason::Unavailable("unavailable".into()) }),
        },
    }
    PreparedMediaQuery { prompt: inbound::build_prompt(caption, &images, &text_files), rejected, paths }
}

/// WhatsApp control/approval broker. Cheap to `clone()` — all state is `Arc`.
#[derive(Clone)]
pub struct WhatsappControlSurface {
    client: WaClient,
    store: Arc<Store>,
    config: WhatsappControlConfig,
    action_handler: Option<Arc<dyn ApprovalActionHandler>>,
    query_handler: Option<Arc<dyn QueryHandler>>,
    /// Most-recently-posted card per control chat. WhatsApp has no per-message
    /// buttons, so a bare `approve` applies to the chat's active card.
    active_card: Arc<Mutex<HashMap<String, String>>>,
    phone: Option<Arc<crate::phone::PhoneControl>>,
}

impl WhatsappControlSurface {
    pub fn new(
        client: WaClient,
        store: Arc<Store>,
        config: WhatsappControlConfig,
        action_handler: Option<Arc<dyn ApprovalActionHandler>>,
        query_handler: Option<Arc<dyn QueryHandler>>,
    ) -> Self {
        Self {
            client,
            store,
            config,
            action_handler,
            query_handler,
            active_card: Arc::new(Mutex::new(HashMap::new())),
            phone: None,
        }
    }

    /// Install phone commands using the authenticated linked-device identity.
    /// Explicit phone links are required. First-time number setup initializes
    /// the private binding; previously revoked bindings are never restored.
    pub fn with_phone_tools(mut self, linked_owner: crate::Jid, tools: Arc<augmentagent_phone::tools::ToolServer>) -> anyhow::Result<Self> {
        self.phone = Some(Arc::new(crate::phone::PhoneControl::new(self.store.clone(), tools, linked_owner, &self.config.control_chat_jid)?));
        Ok(self)
    }

    /// True iff `chat_jid` is the designated control chat.
    pub fn is_control_chat(&self, chat_jid: &str) -> bool {
        chat_jid == self.config.control_chat_jid
    }

    /// All three outbound gates in one place, with a human reason on refusal.
    fn check_send_gate(&self, chat_jid: &str) -> Result<(), String> {
        if !control_enabled() {
            return Err(
                "AUGMENTAGENT_WHATSAPP_CONTROL_ENABLED is not set — \
                 WhatsApp control surface is disabled (ban-risk gate)"
                    .into(),
            );
        }
        if !self.is_control_chat(chat_jid) {
            return Err(format!(
                "{chat_jid} is not the designated control chat; refusing to send"
            ));
        }
        match self.store.is_whatsapp_outbound_allowed(chat_jid) {
            Ok(true) => Ok(()),
            Ok(false) => Err(format!(
                "{chat_jid} not in whatsapp_outbound_allowlist; \
                 run `augmentagent whatsapp allow-outbound {chat_jid}`"
            )),
            Err(e) => Err(format!(
                "outbound allowlist check failed: {e}"
            )),
        }
    }

    /// Send text to the control chat, enforcing all gates.
    async fn send_to_control(&self, text: &str) -> Result<(), ApprovalError> {
        self.send_to_control_with_id(text).await.map(|_| ())
    }

    /// Send text and retain the provider's durable message pointer.
    async fn send_to_control_with_id(&self, text: &str) -> Result<String, ApprovalError> {
        let jid = self.config.control_chat_jid.clone();
        self.check_send_gate(&jid)
            .map_err(ApprovalError::Discord)?;
        self.client
            .send_text(&jid, text)
            .await
            .map_err(|e| ApprovalError::Discord(format!("wa send_text: {e}")))
    }

    fn notice_message(&self, message_id: &str) -> Option<SurfaceMessageRef> {
        let device = self.config.control_chat_jid.split('@').next()?;
        let account = SurfaceAccountRef::new(
            SurfacePlatform::new("whatsapp").expect("static platform"),
            format!("device:{device}"),
        ).ok()?;
        let conversation = SurfaceConversationRef::new(
            account,
            self.config.control_chat_jid.clone(),
            None,
        ).ok()?;
        SurfaceMessageRef::new(conversation, message_id.to_string()).ok()
    }

    fn now_ms() -> i64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as i64
    }

    fn platform() -> SurfacePlatform {
        SurfacePlatform::new("whatsapp").expect("static platform")
    }

    /// Post a notice once and preserve its pointer for status follow-ups.
    async fn post_scheduled_notice_card(
        &self,
        action_id: &str,
        to_display: &str,
        sends_at_local: &str,
    ) -> Result<(), ApprovalError> {
        let cards = self.store.approval_cards_for_action(&Self::platform(), action_id)
            .map_err(|e| ApprovalError::Discord(format!("wa scheduled notice lookup: {e}")))?;
        let rendered = format!("scheduled:{sends_at_local}");
        if cards.iter().any(|card| card.state != ApprovalCardState::Replaced
            && card.rendered_status == rendered)
        {
            return Ok(());
        }

        if let Some(card) = cards.iter().find(|card| card.state != ApprovalCardState::Replaced) {
            self.send_to_control_with_id(&render_schedule_status("scheduled", Some(sends_at_local)))
                .await?;
            self.store.mark_approval_card(
                &card.message,
                ApprovalCardState::Live,
                sends_at_local,
                &rendered,
                Self::now_ms(),
            ).map_err(|e| ApprovalError::Discord(format!("wa scheduled notice mark: {e}")))?;
            return Ok(());
        }

        let message_id = self.send_to_control_with_id(
            &render_scheduled_notice(action_id, to_display, sends_at_local),
        ).await?;
        let Some(message) = self.notice_message(&message_id) else {
            return Err(ApprovalError::Discord(
                "wa scheduled notice returned an invalid message id".into(),
            ));
        };
        self.store.record_approval_card(
            &message, action_id, sends_at_local, &rendered, Self::now_ms(),
        ).map_err(|e| ApprovalError::Discord(format!("wa scheduled notice record: {e}")))?;
        Ok(())
    }

    /// Repair notices after restarts and report each changed action once.
    pub async fn reconcile(&self) -> usize {
        let cards = match self.store.live_approval_cards(&Self::platform()) {
            Ok(cards) => cards,
            Err(e) => {
                warn!("whatsapp scheduled notices: could not read cards: {e}");
                return 0;
            }
        };
        let mut changed = 0;
        for live in cards {
            let Some(status) = live.action_status else { continue };
            let scheduled = live.card.rendered_status.starts_with("scheduled:");
            if status == live.card.rendered_status || (scheduled && status == "scheduled") {
                continue;
            }
            let when = (status == "scheduled").then_some(live.card.draft_digest.as_str());
            match self.send_to_control_with_id(&render_schedule_status(&status, when)).await {
                Ok(_) => {
                    let state = if matches!(status.as_str(), "pending" | "sending" | "scheduled") {
                        ApprovalCardState::Live
                    } else {
                        ApprovalCardState::Settled
                    };
                    if let Err(e) = self.store.mark_approval_card(
                        &live.card.message, state, &live.card.draft_digest, &status, Self::now_ms(),
                    ) {
                        warn!(action_id = %live.card.action_id, "whatsapp scheduled notice: could not mark status: {e}");
                    } else {
                        changed += 1;
                    }
                }
                Err(e) => warn!(action_id = %live.card.action_id, "whatsapp scheduled notice update failed: {e}"),
            }
        }
        changed
    }

    /// Handle one inbound message from the control chat. No-op (returns
    /// `Ok(false)`) if the message isn't from the designated control chat.
    /// Returns `Ok(true)` when the message was consumed as a control command.
    pub async fn handle_control_message(
        &self,
        msg: &WaMessage,
    ) -> Result<bool, ApprovalError> {
        let chat_jid = msg.chat.bare();
        if !self.is_control_chat(&chat_jid) {
            return Ok(false);
        }
        // Reserve phone controls before generic queries, even while no phone
        // adapter is installed. Numbers and verification codes must never
        // become model input through a fallback path.
        if augmentagent_phone::commands::recognizes(&msg.text) {
            if let Some(phone) = &self.phone {
                if self.check_send_gate(&chat_jid).is_err() { return Ok(true); }
                if let Some(reply) = phone.execute(msg).await.map_err(|_| ApprovalError::Discord("private phone command failed; check phone status before retrying".into()))? {
                    self.send_to_control(&reply).await?;
                }
                return Ok(true);
            }
            if msg.is_outbound() { return Ok(false); }

            self.send_to_control("Phone commands are unavailable in this WhatsApp connection.")
                .await.ok();
            return Ok(true);
        }
        let owner_command = whatsapp_command(&msg.text);
        let trusted = match &self.phone {
            Some(phone) => {
                if self.check_send_gate(&chat_jid).is_err() { return Ok(true); }
                phone.authorized_origin(msg)
            }
            None => None,
        };
        if let Some(command) = owner_command {
            let Some((origin, _)) = trusted.as_ref() else {
                self.send_to_control("Only the linked owner can use owner commands.").await.ok();
                return Ok(true);
            };
            if command.name == "help" {
                let target = msg.text.trim_start_matches('!').split_whitespace().nth(1).and_then(find);
                self.send_to_control(&whatsapp_help(target)).await.ok();
                return Ok(true);
            }
            if let WhatsappMapping::Blocked { reason, .. } = command.whatsapp {
                self.send_to_control(reason).await.ok();
                return Ok(true);
            }
            let Some(qh) = self.query_handler.clone() else {
                self.send_to_control("Query mode is not enabled.").await.ok();
                return Ok(true);
            };
            let audit_ctx = AuditCtx {
                session_id: msg.stable_id(), guild_id: None, http: None, channel_id: None,
                owner_authorized: true,
            };
            let answer = augmentagent_phone::context::scope(origin.clone(), None,
                qh.owner_command(&audit_ctx, &msg.text)).await;
            self.send_to_control(&answer.unwrap_or_else(|| "That owner command is unavailable on WhatsApp.".into())).await.ok();
            return Ok(true);
        }
        if self.phone.is_some() && trusted.is_none() { return Ok(true); }
        if msg.is_outbound() && trusted.is_none() { return Ok(false); }
        let cmd = parse_control_command(&msg.text);
        match cmd {
            ControlCommand::Approve | ControlCommand::Decline | ControlCommand::Revise(_)
            | ControlCommand::Schedule { .. } | ControlCommand::SendNow(_) | ControlCommand::Requeue(_)
            | ControlCommand::Cancel(_) => {
                let Some(handler) = self.action_handler.clone() else {
                    self.send_to_control("No approval handler wired (dry-run?).")
                        .await
                        .ok();
                    return Ok(true);
                };
                let active_id = {
                    let guard = self.active_card.lock().await;
                    guard.get(&chat_jid).cloned()
                };
                let supplied_ref = match &cmd {
                    ControlCommand::Schedule { target, .. } if msg.metadata.quoted_message_id.is_empty() => target,
                    ControlCommand::Schedule { .. } => "",
                    ControlCommand::SendNow(target) | ControlCommand::Requeue(target)
                    | ControlCommand::Cancel(target) => target,
                    _ => "",
                };
                let action_id = if supplied_ref.is_empty() {
                    active_id
                } else {
                    active_id.filter(|id| id == supplied_ref || id.starts_with(supplied_ref))
                };
                let Some(action_id) = action_id else {
                    self.send_to_control(
                        "No active draft to act on. Send a question instead and I'll answer it.",
                    )
                    .await
                    .ok();
                    return Ok(true);
                };
                let scheduled_at = match &cmd {
                    ControlCommand::Schedule { target, when, .. } => {
                        let schedule_when = if msg.metadata.quoted_message_id.is_empty() {
                            when.clone()
                        } else if when.is_empty() {
                            target.clone()
                        } else {
                            format!("{target} {when}")
                        };
                        let now_ms = now_millis();
                        let zone = augmentagent_approval_discord::timeparse::owner_zone();
                        let resolved = augmentagent_approval_discord::timeparse::resolve_send_at_in(
                            &schedule_when, augmentagent_approval_discord::timeparse::at_in(now_ms, &zone),
                        );
                        match resolved {
                            Ok(resolved) if resolved.dst.is_some() => {
                                let detail = augmentagent_approval_discord::timeparse::describe_dst(&resolved, &zone)
                                    .unwrap_or_else(|| "That local time is ambiguous; use an explicit offset.".into());
                                self.send_to_control(&format!("{detail} Use an explicit offset.")).await.ok();
                                return Ok(true);
                            }
                            Ok(resolved) if resolved.at_ms <= now_ms => {
                                self.send_to_control("that time has passed").await.ok();
                                return Ok(true);
                            }
                            Ok(resolved) => {
                                if augmentagent_approval_discord::timeparse::validate_send_at(resolved.at_ms, now_ms).is_err() {
                                    self.send_to_control("that time has passed").await.ok();
                                    return Ok(true);
                                }
                                Some(resolved.at_ms)
                            }
                            Err(_) => {
                                self.send_to_control(&format!("couldn't read \"{schedule_when}\"")).await.ok();
                                return Ok(true);
                            }
                        }
                    }
                    _ => None,
                };
                let decision = augmentagent_approval_discord::interaction::DecisionContext {
                    surface:"whatsapp".into(),actor:msg.sender.bare(),conversation:chat_jid.clone(),
                    interaction_id:msg.stable_id(),revision:None,
                };
                let outcome = augmentagent_approval_discord::interaction::deciding(decision, async { match &cmd {
                    ControlCommand::Approve => handler.approve(&action_id).await,
                    ControlCommand::Decline => handler.skip(&action_id).await,
                    ControlCommand::Revise(fb) => handler.revise(&action_id, fb).await,
                    ControlCommand::Schedule { reschedule, .. } if *reschedule => {
                        handler.reschedule(&action_id, scheduled_at.expect("schedule time validated")).await
                    }
                    ControlCommand::Schedule { .. } => {
                        handler.schedule(&action_id, scheduled_at.expect("schedule time validated")).await
                    }
                    ControlCommand::SendNow(_) => handler.send_now(&action_id).await,
                    ControlCommand::Requeue(_) => handler.back_to_queue(&action_id).await,
                    ControlCommand::Cancel(_) => handler.cancel_schedule(&action_id).await,
                    ControlCommand::Query(_) | ControlCommand::Status(_) => unreachable!(),
                }}).await;
                self.ack_outcome(&chat_jid, &action_id, outcome).await;
                Ok(true)
            }
            ControlCommand::Status(target) => {
                let active_id = self.active_card.lock().await.get(&chat_jid).cloned();
                let action_id = if target.is_empty() { active_id } else {
                    active_id.filter(|id| id == &target || id.starts_with(&target))
                };
                let Some(action_id) = action_id else {
                    self.send_to_control("No active draft matches that reference.").await.ok();
                    return Ok(true);
                };
                match self.store.action_scheduled_at(&action_id) {
                    Ok(Some(at_ms)) => {
                        let zone = augmentagent_approval_discord::timeparse::owner_zone();
                        let when = format_schedule_time(at_ms, &zone);
                        self.send_to_control(&format!("Scheduled — sends {when}.")).await.ok();
                    }
                    Ok(None) => {
                        self.send_to_control("Draft is pending approval.").await.ok();
                    }
                    Err(_) => {
                        self.send_to_control("Couldn't read that draft's status.").await.ok();
                    }
                }
                Ok(true)
            }
            ControlCommand::Query(q) => {
                let Some(qh) = self.query_handler.clone() else {
                    self.send_to_control("Query mode is not enabled.").await.ok();
                    return Ok(true);
                };
                let prepared = prepare_media_query(&self.client, msg, &q).await;
                let footer = inbound::format_rejection_footer(&prepared.rejected);
                if prepared.prompt.trim().is_empty() {
                    if let Some(footer) = footer.as_deref() {
                        self.send_to_control(footer).await.ok();
                    }
                    prepared.cleanup().await;
                    return Ok(true);
                }
                let query = prepared.prompt.clone();
                // WhatsApp has no Discord http/channel for side-channel audit
                // notifications. A per-message identity correlates audit rows
                // and durable handoff without conflating separate chat turns.
                let audit_ctx = AuditCtx {
                    session_id: msg.stable_id(),
                    guild_id: None,
                    http: None,
                    channel_id: None,
                    // #1110 added this field and updated the Discord and CLI
                    // call sites but not this one, which broke the workspace
                    // build. `false` is both the correct value and the safe
                    // one: it means "Discord has an explicit owner allowlist
                    // and this author matched it", which cannot be true off
                    // Discord, and it gates the model-switch tool — so a
                    // WhatsApp sender must not inherit that authority.
                    owner_authorized: false,
                };
                let answer = async {
                    match &trusted {
                        Some((origin, _)) => augmentagent_phone::context::scope(origin.clone(), None,
                            augmentagent_approval_discord::interaction::owner_history(true, qh.answer_turn(&audit_ctx, "", &query))).await,
                        None => augmentagent_approval_discord::interaction::owner_history(!chat_jid.ends_with("@g.us"), qh.answer(&audit_ctx, &query)).await,
                    }
                };

                let answer = if let Some((_, revision)) = &trusted {
                    let cancellation = qh.turn_cancellation(&audit_ctx.session_id)
                        .unwrap_or_else(tokio_util::sync::CancellationToken::new);
                    let mut answer = Box::pin(answer);
                    let mut next_progress = Box::pin(tokio::time::sleep(Duration::from_secs(5)));
                    let mut sent_working = false;
                    let mut still_working = 0_u8;
                    loop {
                        tokio::select! {
                            result = &mut answer => break Some(result),
                            _ = cancellation.cancelled() => {
                                if self.phone.as_ref().and_then(|phone| phone.authorized_origin(msg)).is_none_or(|(_, current)| current != *revision) {
                                    break None;
                                }
                                self.send_to_control("Cancelled.").await.ok();
                                break None;
                            }
                            _ = &mut next_progress, if !sent_working || still_working < 3 => {
                                if self.phone.as_ref().and_then(|phone| phone.authorized_origin(msg)).is_none_or(|(_, current)| current != *revision) {
                                    break None;
                                }
                                if !sent_working {
                                    self.send_to_control(&format!("Working on it…\n> {}", quote_progress_query(&q))).await.ok();
                                    sent_working = true;
                                } else {
                                    still_working += 1;
                                    self.send_to_control(&format!("Still working ({still_working} min).")).await.ok();
                                }
                                next_progress.as_mut().reset(tokio::time::Instant::now() + Duration::from_secs(60));
                            }
                        }
                    }
                } else {
                    Some(answer.await)
                };
                // A queued or long-running native turn may outlive its binding.
                if let Some((_, revision)) = &trusted {
                    if self.phone.as_ref().and_then(|phone| phone.authorized_origin(msg)).is_none_or(|(_, current)| current != *revision) {
                        prepared.cleanup().await;
                        return Ok(true);
                    }
                }
                let Some(answer) = answer else {
                    prepared.cleanup().await;
                    return Ok(true);
                };
                match answer {
                    Ok(mut answer) => {
                        if let Some(footer) = &footer {
                            if !answer.is_empty() { answer.push_str("\n\n"); }
                            answer.push_str(footer);
                        }
                        for chunk in chunk_for_whatsapp(&answer) {
                            if let Some((_, revision)) = &trusted {
                                if self.phone.as_ref().and_then(|phone| phone.authorized_origin(msg)).is_none_or(|(_, current)| current != *revision) { break; }
                            }
                            if let Err(e) = self.send_to_control(&chunk).await {
                                warn!("control: query answer send failed: {e}");
                                break;
                            }
                        }
                    }
                    Err(e) => {
                        let mut reply = format!("Request failed: {e}. Send it again to retry.");
                        if let Some(footer) = &footer { reply.push_str("\n\n"); reply.push_str(footer); }
                        self.send_to_control(&reply).await.ok();
                    }
                }
                prepared.cleanup().await;
                Ok(true)
            }
        }
    }

    /// Send a human ack for an action outcome and clear/refresh the active
    /// card pointer. `Revised` re-posts a fresh card (same `action_id`).
    async fn ack_outcome(
        &self,
        chat_jid: &str,
        action_id: &str,
        outcome: ApprovalActionOutcome,
    ) {
        match outcome {
            ApprovalActionOutcome::Approved => {
                self.active_card.lock().await.remove(chat_jid);
                self.send_to_control("Sent.").await.ok();
            }
            receipt @ (ApprovalActionOutcome::CalendarCreated { .. }
            | ApprovalActionOutcome::CalendarResponded { .. }
            | ApprovalActionOutcome::CalendarRescheduled { .. }
            | ApprovalActionOutcome::DocumentSigned { .. }
            | ApprovalActionOutcome::ManualSendReady { .. }) => {
                self.active_card.lock().await.remove(chat_jid);
                self.send_to_control(&augmentagent_approval_discord::outcome::describe(&receipt))
                    .await
                    .ok();
            }
            ApprovalActionOutcome::Skipped => {
                self.active_card.lock().await.remove(chat_jid);
                self.send_to_control("Declined — draft discarded.").await.ok();
            }
            ApprovalActionOutcome::Revised { email, draft } => {
                // Re-post the refreshed card; pointer stays on action_id.
                let _ = self.post_card(action_id, &email, &draft).await;
            }
            ApprovalActionOutcome::AlreadyResolved { status, .. } => {
                // #1199 note: the WhatsApp control surface keeps its terse
                // rendering; only the Discord path surfaces `detail`. Enriching
                // this is out of scope for #1199.
                self.active_card.lock().await.remove(chat_jid);
                self.send_to_control(&format!("Already {status} — nothing to do."))
                    .await
                    .ok();
            }
            ApprovalActionOutcome::NotFound => {
                self.active_card.lock().await.remove(chat_jid);
                self.send_to_control("That draft no longer exists.").await.ok();
            }
            ApprovalActionOutcome::Failed { message } => {
                self.send_to_control(&format!("Action failed: {message}"))
                    .await
                    .ok();
            }
            // Scheduled actions remain addressable through their card pointer.
            // Unscheduled has no email/draft payload to re-post a card from,
            // so the nudge queue re-surfaces the pending draft on its own.
            ApprovalActionOutcome::Scheduled { at_ms, .. } => {
                let zone = augmentagent_approval_discord::timeparse::owner_zone();
                self.send_to_control(&format!("Scheduled — sends {}.", format_schedule_time(at_ms, &zone)))
                    .await
                    .ok();
            }
            ApprovalActionOutcome::Unscheduled => {
                self.active_card.lock().await.remove(chat_jid);
                self.send_to_control("Back in the queue — draft pending again.")
                    .await
                    .ok();
            }
            ApprovalActionOutcome::CancelledSchedule => {
                self.active_card.lock().await.remove(chat_jid);
                self.send_to_control("Scheduled send cancelled — draft discarded.")
                    .await
                    .ok();
            }
            // #1203 — Recompose is a Discord-only recovery affordance today;
            // the WhatsApp control surface can't raise it (no recompose verb
            // here), but the shared handler could return it, so ack with the
            // same wording as the Discord surface. Parity note mirrors the
            // #1199 out-of-scope decision above.
            ApprovalActionOutcome::Recomposed => {
                self.send_to_control("Recomposed — draft pending again.")
                    .await
                    .ok();
            }
        }
    }

    /// Format + send an approval card to the control chat and record it as
    /// the chat's active card.
    async fn post_card(
        &self,
        action_id: &str,
        email: &Email,
        draft: &str,
    ) -> Result<(), ApprovalError> {
        let card = render_card(email, draft);
        self.send_to_control(&card).await?;
        self.active_card
            .lock()
            .await
            .insert(self.config.control_chat_jid.clone(), action_id.to_string());
        info!(action_id, "whatsapp control card posted");
        Ok(())
    }
}

#[async_trait]
impl ApprovalBroker for WhatsappControlSurface {
    async fn post_approval(
        &self,
        action_id: &str,
        email: &Email,
        draft: &str,
    ) -> Result<(), ApprovalError> {
        self.post_card(action_id, email, draft).await
    }

    async fn post_scheduled_notice(
        &self,
        action_id: &str,
        _email: &Email,
        sends_at_local: &str,
        _sends_at_ms: i64,
        to_display: &str,
    ) -> Result<Option<(u64, u64)>, ApprovalError> {
        self.post_scheduled_notice_card(action_id, to_display, sends_at_local).await?;
        Ok(None)
    }

    async fn post_scheduled_notice_pointer(
        &self,
        action_id: &str,
        email: &Email,
        sends_at_local: &str,
        sends_at_ms: i64,
        to_display: &str,
    ) -> Result<Option<(String, String)>, ApprovalError> {
        self.post_scheduled_notice(action_id, email, sends_at_local, sends_at_ms, to_display)
            .await?;
        Ok(None)
    }

    async fn delete_notice_pointer(
        &self,
        channel_id: &str,
        _message_id: &str,
    ) -> Result<(), ApprovalError> {
        if !self.is_control_chat(channel_id) {
            return Err(ApprovalError::Unsupported("notice belongs to another WhatsApp chat".into()));
        }
        Ok(())
    }

    async fn post_flag_notice(
        &self,
        email: &Email,
        reason: &str,
    ) -> Result<(), ApprovalError> {
        let from = truncate(&email.from, 120);
        let body = truncate(&email.body, 400);
        let text = format!(
            "*Heads up* — from {from}\n_reason: {reason}_\n\n{body}"
        );
        self.send_to_control(&text).await
    }
}

#[async_trait]
impl ApprovalCardSurface for WhatsappControlSurface {
    fn surface_name(&self) -> &'static str {
        "whatsapp"
    }

    async fn redraw_cards(&self, _action_id: &str, _origin: &str) {
        self.reconcile().await;
    }
}

/// WhatsApp single-message text cap is ~65k but readability + the sidecar's
/// frame budget favor smaller chunks. Mirrors `chunk_for_discord`'s intent.
const WA_CHUNK: usize = 3500;

fn quote_progress_query(query: &str) -> String {
    const LIMIT: usize = 1_000;
    let mut quoted = query.chars().take(LIMIT).collect::<String>();
    if query.chars().count() > LIMIT {
        quoted.pop();
        quoted.push('…');
    }
    quoted.replace('\n', "\n> ")
}

pub fn chunk_for_whatsapp(s: &str) -> Vec<String> {
    if s.len() <= WA_CHUNK && s.matches("```").count().is_multiple_of(2) {
        return vec![s.to_string()];
    }

    let mut out = Vec::new();
    let mut buf = String::new();
    let mut offset = 0;
    let mut fence_open = false;

    while offset < s.len() {
        if buf.is_empty() && fence_open {
            buf.push_str("```");
        }

        let (piece, is_fence) = if s[offset..].starts_with("```") {
            ("```", true)
        } else {
            let ch = s[offset..].chars().next().expect("offset is in bounds");
            (&s[offset..offset + ch.len_utf8()], false)
        };
        let open_after_piece = if is_fence { !fence_open } else { fence_open };
        let closing_len = usize::from(open_after_piece) * 3;

        if buf.len() + piece.len() + closing_len > WA_CHUNK && !buf.is_empty() {
            if fence_open {
                buf.push_str("```");
            }
            out.push(std::mem::take(&mut buf));
            continue;
        }

        buf.push_str(piece);
        offset += piece.len();
        fence_open = open_after_piece;
    }

    if !buf.is_empty() {
        if fence_open {
            buf.push_str("```");
        }
        out.push(buf);
    }
    out
}

fn render_scheduled_notice(action_id: &str, to_display: &str, sends_at_local: &str) -> String {
    format!(
        "*Scheduled send* — to {}\nSends {}.\nState: scheduled\n\
         sendnow {action_id}\nrequeue {action_id}\ncancel {action_id}\n\
         reschedule {action_id} <when>",
        truncate(to_display, 120),
        truncate(sends_at_local, 120),
    )
}

fn render_schedule_status(status: &str, sends_at_local: Option<&str>) -> String {
    match sends_at_local {
        Some(when) => format!("> *Scheduled send status* — {status}\nSends {}.", truncate(when, 120)),
        None => format!("> *Scheduled send status* — {status}."),
    }
}

fn render_card(email: &Email, draft: &str) -> String {
    let from = truncate(&email.from, 120);
    let original = truncate(&email.body, 800);
    let draft = truncate(draft, 2000);
    format!(
        "*Draft reply* — to {from}\n\n\
         *Their message:*\n{original}\n\n\
         *Proposed reply:*\n{draft}\n\n\
         Reply *approve* to send, *revise <what to change>*, *decline*, or *schedule <ref> <when>*."
    )
}

fn truncate(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let mut end = max.saturating_sub(3);
    while !s.is_char_boundary(end) && end > 0 {
        end -= 1;
    }
    format!("{}...", &s[..end])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_approve_synonyms() {
        for v in ["approve", "OK", " send ", "yes", "Y"] {
            assert_eq!(parse_control_command(v), ControlCommand::Approve);
        }
    }

    #[test]
    fn parses_decline_synonyms() {
        for v in ["decline", "skip", "no", "REJECT"] {
            assert_eq!(parse_control_command(v), ControlCommand::Decline);
        }
    }

    #[test]
    fn parses_revise_with_feedback() {
        assert_eq!(
            parse_control_command("revise make it shorter and warmer"),
            ControlCommand::Revise("make it shorter and warmer".into())
        );
        assert_eq!(
            parse_control_command("redo  less formal"),
            ControlCommand::Revise("less formal".into())
        );
    }

    #[test]
    fn revise_without_feedback_is_empty_string() {
        assert_eq!(
            parse_control_command("revise"),
            ControlCommand::Revise(String::new())
        );
    }

    #[test]
    fn parses_scheduled_draft_controls() {
        assert_eq!(
            parse_control_command("schedule a1 tomorrow at 9am"),
            ControlCommand::Schedule {
                target: "a1".into(),
                when: "tomorrow at 9am".into(),
                reschedule: false,
            }
        );
        assert_eq!(
            parse_control_command("sendnow a1"),
            ControlCommand::SendNow("a1".into())
        );
        assert_eq!(
            parse_control_command("requeue a1"),
            ControlCommand::Requeue("a1".into())
        );
        assert_eq!(
            parse_control_command("cancel a1"),
            ControlCommand::Cancel("a1".into())
        );
    }

    #[test]
    fn free_text_is_a_query() {
        assert_eq!(
            parse_control_command("who is Tony Siu?"),
            ControlCommand::Query("who is Tony Siu?".into())
        );
    }

    #[test]
    fn whatsapp_registry_recognizes_supported_command_forms() {
        assert_eq!(whatsapp_command("model set codex").unwrap().name, "model");
        assert_eq!(whatsapp_command("!loops").unwrap().name, "processes");
        assert!(whatsapp_command("status please").is_none());
    }

    #[test]
    fn whatsapp_help_is_generated_from_the_registry() {
        let help = whatsapp_help(None);
        for command in OWNER_COMMANDS {
            assert!(help.contains(command.usage));
        }
    }

    #[test]
    fn progress_quote_preserves_unicode_boundaries_and_quote_lines() {
        let query = format!("first\n{}", "🦀".repeat(1_001));
        let quoted = quote_progress_query(&query);
        assert!(quoted.starts_with("first\n> "));
        assert!(quoted.ends_with('…'));
        assert!(quoted.is_char_boundary(quoted.len()));
    }

    #[test]
    fn chunk_for_whatsapp_keeps_short_intact() {
        assert_eq!(chunk_for_whatsapp("hello"), vec!["hello".to_string()]);
    }

    #[test]
    fn chunk_for_whatsapp_splits_long() {
        let big = "line\n".repeat(2000); // ~10k
        let chunks = chunk_for_whatsapp(&big);
        assert!(chunks.len() > 1);
        assert!(chunks.iter().all(|c| c.len() <= WA_CHUNK + 8));
        assert_eq!(chunks.concat(), big);
    }

    #[test]
    fn scheduled_notice_names_the_target_and_time() {
        assert_eq!(
            render_scheduled_notice("abcdef", "person@example.com", "Tuesday at 10:00"),
            "*Scheduled send* — to person@example.com\nSends Tuesday at 10:00.\nState: scheduled\nsendnow abcdef\nrequeue abcdef\ncancel abcdef\nreschedule abcdef <when>"
        );
    }

    #[test]
    fn chunk_for_whatsapp_rebalances_code_fences_across_chunks() {
        let answer = format!("```text\n{}\n```", "x".repeat(WA_CHUNK * 2));
        let chunks = chunk_for_whatsapp(&answer);
        assert!(chunks.len() > 1);
        assert!(chunks.iter().all(|chunk| chunk.len() <= WA_CHUNK));
        assert!(chunks.iter().all(|chunk| chunk.matches("```").count().is_multiple_of(2)));
    }

    #[test]
    fn render_card_contains_verbs_and_draft() {
        let email = Email {
            attachments: Vec::new(),
            to: String::new(),
            cc: String::new(),
            message_id: "wa:x:1".into(),
            thread_id: Some("x".into()),
            from: "Tony <whatsapp:1@s.whatsapp.net>".into(),
            subject: String::new(),
            body: "free thursday?".into(),
            date: "d".into(),
            account_entity_id: Some("whatsapp:device:1".into()),
            platform: "whatsapp".into(),
            kind: "dm".into(),
        };
        let card = render_card(&email, "Thursday 3pm works.");
        assert!(card.contains("free thursday?"));
        assert!(card.contains("Thursday 3pm works."));
        assert!(card.contains("approve"));
        assert!(card.contains("revise"));
        assert!(card.contains("decline"));
    }
}
