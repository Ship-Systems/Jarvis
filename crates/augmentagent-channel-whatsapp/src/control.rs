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
//!   records its returned WhatsApp message ID as a durable approval-card
//!   pointer. The card explains the text verbs and its short reference.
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
use tokio::sync::{Mutex, OwnedMutexGuard};
use tracing::{info, warn};

use augmentagent_approval_discord::{
    extract_text, inbound,
    owner_commands::{find, OwnerCommand, PlainText, WhatsappMapping, OWNER_COMMANDS},
    sync::ApprovalCardSurface,
    ApprovalActionHandler, ApprovalActionOutcome, ApprovalBroker, ApprovalError, AuditCtx,
    QueryHandler,
};
use augmentagent_store::{
    Email, Store, SurfaceAccountRef, SurfaceConversationRef, SurfaceMessageRef, SurfacePlatform,
};
use augmentagent_store::approval_cards::{
    ActionRefMatch, ApprovalCardPointer, ApprovalCardState, MIN_ACTION_REF_LEN,
};
use augmentagent_store::schedule_notices::{ScheduleNotice, ScheduleNoticeState};
use sha2::{Digest, Sha256};
use augmentagent_phone::Clock;

use crate::api::WaClient;
use crate::channel::control_enabled;
use crate::types::WaMessage;

/// Parsed control verb.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ControlCommand {
    Approve(Option<String>),
    Decline(Option<String>),
    Revise { reference: Option<String>, feedback: String },
    QuickRefine(String),
    Recompose(String),
    Presets,
    Pending(usize),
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
    let words = trimmed.split_whitespace().collect::<Vec<_>>();
    let reference = |word: &str| {
        let value = word.strip_prefix('#').unwrap_or(word);
        (value.len() >= MIN_ACTION_REF_LEN
            && value.chars().all(|c| c.is_ascii_hexdigit() || c == '-'))
            .then(|| value.to_string())
    };
    match first {
        "approve" | "ok" | "okay" | "send" | "yes" | "y" | "👍" if words.len() == 1 => ControlCommand::Approve(None),
        "approve" | "ok" | "okay" | "send" | "yes" | "y" | "👍" if words.len() == 2 => match reference(words[1]) {
            Some(reference) => ControlCommand::Approve(Some(reference)),
            None => ControlCommand::Query(trimmed.to_string()),
        },
        "decline" | "skip" | "no" | "n" | "reject" | "👎" if words.len() == 1 => ControlCommand::Decline(None),
        "decline" | "skip" | "no" | "n" | "reject" | "👎" if words.len() == 2 => match reference(words[1]) {
            Some(reference) => ControlCommand::Decline(Some(reference)),
            None => ControlCommand::Query(trimmed.to_string()),
        },
        "revise" | "redo" | "edit" if !words.is_empty() => match words.get(1).and_then(|word| reference(word)) {
            Some(reference) => ControlCommand::Revise { reference: Some(reference), feedback: words[2..].join(" ") },
            None => ControlCommand::Revise {
                reference: None,
                feedback: words[1..].join(" "),
            },
        },
        "change" if words.len() == 1 => ControlCommand::Revise { reference: None, feedback: String::new() },
        "change" if words.len() >= 2 => match reference(words[1]) {
            Some(reference) => ControlCommand::Revise { reference: Some(reference), feedback: words[2..].join(" ") },
            None => ControlCommand::Query(trimmed.to_string()),
        },
        "refine" => ControlCommand::QuickRefine(command_target(trimmed)),
        "recompose" => ControlCommand::Recompose(command_target(trimmed)),
        "presets" if words.len() == 1 => ControlCommand::Presets,
        "pending" => words
            .get(1)
            .and_then(|n| n.parse().ok())
            .map(ControlCommand::Pending)
            .unwrap_or(ControlCommand::Pending(0)),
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
        PlainText::Exact
            if sigil
                || !has_arguments
                || command.name == "help"
                || (command.name == "cancel" && text.eq_ignore_ascii_case("cancel all")) =>
        {
            Some(command)
        }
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

#[derive(Clone, Default)]
struct TurnScheduler {
    chats: Arc<Mutex<HashMap<String, Arc<Mutex<()>>>>>,
}

impl TurnScheduler {
    async fn lock(&self, chat_jid: &str) -> OwnedMutexGuard<()> {
        let lock = {
            let mut chats = self.chats.lock().await;
            chats
                .entry(chat_jid.to_string())
                .or_insert_with(|| Arc::new(Mutex::new(())))
                .clone()
        };
        lock.lock_owned().await
    }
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
    let downloaded = match client.download_media(&msg.chat.bare(), &msg.id, kind.download_cap()).await {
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
    /// Wiki root for `ATTACH:` files in answers; none means text only.
    answer_wiki_root: Option<std::path::PathBuf>,
    turns: TurnScheduler,
    phone: Option<Arc<crate::phone::PhoneControl>>,
    linked_owner: Option<crate::Jid>,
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
            turns: TurnScheduler::default(),
            phone: None,
            answer_wiki_root: None,
            linked_owner: None,
        }
    }

    /// Let answers attach files from `wiki_root` (`ATTACH:` markers), sent
    /// as uploads after the text.
    pub fn with_answer_files(mut self, wiki_root: std::path::PathBuf) -> Self {
        self.answer_wiki_root = Some(wiki_root);
        self
    }

    /// Install phone commands using the authenticated linked-device identity.
    /// The stored owner binding remains the authority for every command.
    pub fn with_phone_tools(mut self, linked_owner: crate::Jid, tools: Arc<augmentagent_phone::tools::ToolServer>) -> anyhow::Result<Self> {
        self.phone = Some(Arc::new(crate::phone::PhoneControl::new(self.store.clone(), tools, linked_owner.clone(), &self.config.control_chat_jid)?));
        self.linked_owner = Some(linked_owner);
        Ok(self)
    }

    fn admitted_revision(&self, msg: &WaMessage) -> Option<i64> {
        let linked_owner = self.linked_owner.as_ref()?;
        if !msg.is_verified_self_command(linked_owner) {
            return None;
        }
        let account = SurfaceAccountRef::new(
            Self::platform(),
            format!("device:{}", linked_owner.user()),
        ).ok()?;
        let binding = self.store.surface_owner_binding(&account).ok()??;
        (binding.owner.sender_id() == linked_owner.bare()
            && binding.is_control_conversation(&msg.chat.bare()))
            .then_some(binding.revision)
    }

    fn binding_is_current(&self, revision: i64) -> bool {
        let Some(linked_owner) = &self.linked_owner else { return false; };
        let Ok(account) = SurfaceAccountRef::new(
            Self::platform(),
            format!("device:{}", linked_owner.user()),
        ) else { return false; };
        self.store.surface_owner_binding(&account).ok().flatten().is_some_and(|binding| {
            binding.owner.sender_id() == linked_owner.bare()
                && binding.revision == revision
                && binding.is_control_conversation(&self.config.control_chat_jid)
        })
    }

    /// Run the unbound owner's `phone number set`, then reply only if the
    /// command produced a binding for this control chat. A message that is not
    /// a verified linked-device command is consumed silently.
    async fn initialize_owner_binding(&self, msg: &WaMessage) -> Result<(), ApprovalError> {
        let (Some(phone), Some(linked_owner)) = (&self.phone, &self.linked_owner) else {
            return Ok(());
        };
        if !msg.is_verified_self_command(linked_owner)
            || !augmentagent_phone::commands::sets_number(&msg.text)
            || self.check_send_gate(&msg.chat.bare()).is_err()
        {
            return Ok(());
        }
        let reply = phone.execute(msg).await.map_err(|_| {
            ApprovalError::Discord("private phone command failed; check phone status before retrying".into())
        })?;
        if let (Some(reply), Some(revision)) = (reply, self.admitted_revision(msg)) {
            self.send_admitted_to_control(revision, &reply).await?;
        }
        Ok(())
    }

    async fn send_admitted_to_control(&self, revision: i64, text: &str) -> Result<(), ApprovalError> {
        if !self.binding_is_current(revision) {
            return Ok(());
        }
        self.send_to_control(text).await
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
        let jid = self.config.control_chat_jid.clone();
        self.check_send_gate(&jid)
            .map_err(ApprovalError::Discord)?;
        self.client
            .send_text(&jid, text)
            .await
            .map_err(|e| ApprovalError::Discord(format!("wa send_text: {e}")))?;
        Ok(())
    }

    fn platform() -> SurfacePlatform {
        SurfacePlatform::new("whatsapp").expect("static platform")
    }


    fn draft_digest(draft: &str) -> String {
        format!("{:x}", Sha256::digest(draft.as_bytes()))
    }

    async fn redraw_own(&self, action_id: &str, origin: &str) {
        if origin == "whatsapp" {
            return;
        }
        let cards = match self.store.approval_cards_for_action(&Self::platform(), action_id) {
            Ok(cards) => cards,
            Err(e) => {
                warn!(action_id, "whatsapp approvals: could not read card pointers: {e}");
                return;
            }
        };
        let (status, digest, message) = match self.store.get_action_with_email(action_id) {
            Ok(Some(action)) => {
                let status = action.action.status;
                let digest = Self::draft_digest(action.action.draft_body.as_deref().unwrap_or_default());
                let message = augmentagent_approval_discord::outcome::resolved_message(
                    &status, action.action.error_message.as_deref(),
                );
                (status, digest, message)
            }
            Ok(None) => (
                "gone".to_string(),
                String::new(),
                augmentagent_approval_discord::outcome::describe(&ApprovalActionOutcome::NotFound),
            ),
            Err(e) => {
                warn!(action_id, "whatsapp approvals: could not load action: {e}");
                return;
            }
        };
        for card in cards.into_iter().filter(|card| {
            card.state == ApprovalCardState::Live && card.rendered_status != status
        }) {
            let reference = &card.action_id[..card.action_id.len().min(6)];
            let notice = format!("> #{reference}\n{message}");
            if self.send_to_control(&notice).await.is_ok() {
                if let Err(e) = self.store.mark_approval_card(
                    &card.message,
                    ApprovalCardState::Settled,
                    &digest,
                    &status,
                    now_millis(),
                ) {
                    warn!(action_id, "whatsapp approvals: could not mark card current: {e}");
                }
            }
        }
    }

    /// Redraw cards changed while this surface was offline. Returns the
    /// number of actions requiring reconciliation.
    pub async fn reconcile(&self) -> usize {
        let live = match self.store.live_approval_cards(&Self::platform()) {
            Ok(cards) => cards,
            Err(e) => {
                warn!("whatsapp approvals: reconcile could not read cards: {e}");
                return 0;
            }
        };
        let mut action_ids = Vec::new();
        for card in live {
            let stale = match card.action_status {
                Some(status) => status != card.card.rendered_status
                    || Self::draft_digest(card.draft_body.as_deref().unwrap_or_default()) != card.card.draft_digest,
                None => true,
            };
            if stale && !action_ids.contains(&card.card.action_id) {
                action_ids.push(card.card.action_id);
            }
        }
        for action_id in &action_ids {
            self.redraw_own(action_id, "reconcile").await;
        }
        action_ids.len() + self.reconcile_schedule_notices().await
    }

    /// The control chat as a notice conversation (same identity the card
    /// pointers use).
    fn notice_conversation(&self) -> Option<SurfaceConversationRef> {
        let account = SurfaceAccountRef::new(Self::platform(), "control").ok()?;
        SurfaceConversationRef::new(account, self.config.control_chat_jid.clone(), None).ok()
    }

    /// The newest card shown for `action_id` in the control chat, which the
    /// notice quotes so the owner sees which draft is scheduled.
    fn draft_card_message(&self, action_id: &str) -> Option<String> {
        self.store
            .approval_cards_for_action(&Self::platform(), action_id)
            .ok()?
            .into_iter()
            .filter(|card| {
                card.state != ApprovalCardState::Replaced
                    && card.message.conversation().conversation_id() == self.config.control_chat_jid
            })
            .max_by_key(|card| card.posted_at_ms)
            .map(|card| card.message.message_id().to_string())
    }

    /// One keyed send to the control chat. The delivery key makes a retried
    /// post idempotent at the sidecar; `reply_to` quotes an earlier message.
    async fn send_keyed(&self, key: &str, text: &str, reply_to: Option<&str>) -> Result<String, ApprovalError> {
        let jid = self.config.control_chat_jid.clone();
        self.check_send_gate(&jid).map_err(ApprovalError::Discord)?;
        let sent = match reply_to {
            Some(quoted) => self.client.send_text_reply(&jid, &jid, key, text, quoted).await,
            None => self.client.send_text_with_key(&jid, &jid, key, text).await,
        };
        let id = sent.map_err(|e| ApprovalError::Discord(format!("wa send_text: {e}")))?;
        if id.trim().is_empty() {
            return Err(ApprovalError::Discord("wa send_text returned an empty message ID".into()));
        }
        Ok(id)
    }

    /// Post the notice `notice` owes and record its pointer. A failure leaves
    /// it owed for the next sweep.
    async fn post_owed_notice(&self, notice: &ScheduleNotice) -> Result<(), ApprovalError> {
        let text = render_scheduled_notice(&notice.action_id, &notice.to_display, &notice.sends_at_local);
        let key = format!(
            "notice:{}:{}",
            notice.action_id,
            &Self::draft_digest(&notice.sends_at_local)[..16]
        );
        let quoted = self.draft_card_message(&notice.action_id);
        let message_id = self.send_keyed(&key, &text, quoted.as_deref()).await?;
        self.store
            .mark_schedule_notice_posted(&notice.conversation, &notice.action_id, &message_id)
            .map_err(|e| ApprovalError::Discord(format!("wa scheduled notice record: {e}")))
    }

    /// Post owed notices and tell the owner, once, when a scheduled action
    /// left `scheduled`. Returns how many notices changed.
    pub async fn reconcile_schedule_notices(&self) -> usize {
        let open = match self.store.open_schedule_notices(&Self::platform()) {
            Ok(open) => open,
            Err(e) => {
                warn!("whatsapp scheduled notices: could not read notices: {e}");
                return 0;
            }
        };
        let mut changed = 0;
        for open in open {
            let notice = open.notice;
            if notice.conversation.conversation_id() != self.config.control_chat_jid {
                continue;
            }
            let status = open.action_status.unwrap_or_else(|| "gone".into());
            match (notice.state, status.as_str()) {
                (ScheduleNoticeState::Pending, "scheduled") => match self.post_owed_notice(&notice).await {
                    Ok(()) => changed += 1,
                    Err(e) => warn!(action_id = %notice.action_id, "whatsapp scheduled notice still owed: {e}"),
                },
                // Never posted and no longer scheduled: there is nothing to
                // correct in the chat.
                (ScheduleNoticeState::Pending, _) => {
                    if let Err(e) = self.store.mark_schedule_notice_shown(
                        &notice.conversation, &notice.action_id, &status, ScheduleNoticeState::Settled,
                    ) {
                        warn!(action_id = %notice.action_id, "whatsapp scheduled notice: could not settle: {e}");
                    }
                }
                // `sending` is in flight: wait for where it lands.
                (_, "sending") | (ScheduleNoticeState::Live, "scheduled") | (ScheduleNoticeState::Settled, _) => {}
                (ScheduleNoticeState::Live, _) => {
                    let key = format!("notice-status:{}:{status}", notice.action_id);
                    let text = render_schedule_status(&notice.action_id, &status);
                    match self.send_keyed(&key, &text, notice.message_id.as_deref()).await {
                        Ok(_) => {
                            changed += 1;
                            if let Err(e) = self.store.mark_schedule_notice_shown(
                                &notice.conversation, &notice.action_id, &status, ScheduleNoticeState::Settled,
                            ) {
                                warn!(action_id = %notice.action_id, "whatsapp scheduled notice: could not mark status: {e}");
                            }
                        }
                        Err(e) => warn!(action_id = %notice.action_id, "whatsapp scheduled notice update failed: {e}"),
                    }
                }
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
        // Admission is the authority boundary. A designated chat is only a
        // routing hint; the linked-device identity and stored owner binding
        // must both match before any command or query can run.
        let Some(binding_revision) = self.admitted_revision(msg) else {
            // First-time setup: `phone number set` from the verified linked
            // device is the command that creates the owner binding, so it
            // cannot require one. Everything else waits for the binding.
            self.initialize_owner_binding(msg).await?;
            return Ok(true);
        };
        // Reserve phone controls before generic queries, even while no phone
        // adapter is installed. Numbers and verification codes must never
        // become model input through a fallback path.
        if augmentagent_phone::commands::recognizes(&msg.text) {
            if let Some(phone) = &self.phone {
                if self.check_send_gate(&chat_jid).is_err() { return Ok(true); }
                if let Some(reply) = phone.execute(msg).await.map_err(|_| ApprovalError::Discord("private phone command failed; check phone status before retrying".into()))? {
                    self.send_admitted_to_control(binding_revision, &reply).await?;
                }
                return Ok(true);
            }

            self.send_admitted_to_control(binding_revision, "Phone commands are unavailable in this WhatsApp connection.")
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
                self.send_admitted_to_control(binding_revision, "Only the linked owner can use owner commands.").await.ok();
                return Ok(true);
            };
            if command.name == "help" {
                let target = msg.text.trim_start_matches('!').split_whitespace().nth(1).and_then(find);
                self.send_admitted_to_control(binding_revision, &whatsapp_help(target)).await.ok();
                return Ok(true);
            }
            if let WhatsappMapping::Blocked { reason, .. } = command.whatsapp {
                self.send_admitted_to_control(binding_revision, reason).await.ok();
                return Ok(true);
            }
            let Some(qh) = self.query_handler.clone() else {
                self.send_admitted_to_control(binding_revision, "Query mode is not enabled.").await.ok();
                return Ok(true);
            };
            let audit_ctx = AuditCtx {
                session_id: msg.stable_id(), guild_id: None, http: None, channel_id: None,
                owner_authorized: true,
            };
            let answer = augmentagent_phone::context::scope(origin.clone(), None,
                qh.owner_command(&audit_ctx, &msg.text)).await;
            self.send_admitted_to_control(binding_revision, &answer.unwrap_or_else(|| "That owner command is unavailable on WhatsApp.".into())).await.ok();
            return Ok(true);
        }
        if self.phone.is_some() && trusted.is_none() { return Ok(true); }
        if msg.is_outbound() && trusted.is_none() { return Ok(false); }
        let cmd = parse_control_command(&msg.text);
        match cmd {
            ControlCommand::Approve(_) | ControlCommand::Decline(_) | ControlCommand::Revise { .. }
            | ControlCommand::QuickRefine(_) | ControlCommand::Recompose(_)
            | ControlCommand::Schedule { .. } | ControlCommand::SendNow(_) | ControlCommand::Requeue(_)
            | ControlCommand::Cancel(_) => {
                let Some(handler) = self.action_handler.clone() else {
                    self.send_admitted_to_control(binding_revision, "No approval handler wired (dry-run?).")
                        .await
                        .ok();
                    return Ok(true);
                };
                let explicit_ref = match &cmd {
                    ControlCommand::Approve(reference) | ControlCommand::Decline(reference) => reference.as_deref(),
                    ControlCommand::Revise { reference, .. } => reference.as_deref(),
                    ControlCommand::Schedule { target, .. } if msg.metadata.quoted_message_id.is_empty() => Some(target.as_str()),
                    ControlCommand::SendNow(target) | ControlCommand::Requeue(target)
                    | ControlCommand::Cancel(target) | ControlCommand::Recompose(target) => Some(target.as_str()),
                    _ => None,
                };
                let Some(card) = self.resolve_card(&chat_jid, &msg.metadata.quoted_message_id, explicit_ref, binding_revision).await else {
                    return Ok(true);
                };
                let action_id = card.action_id.clone();
                match self.store.get_action_with_email(&action_id) {
                    Ok(Some(current)) if current.action.status != "pending" => {
                        let outcome = ApprovalActionOutcome::AlreadyResolved {
                            status: current.action.status,
                            detail: current.action.error_message,
                        };
                        self.send_admitted_to_control(binding_revision, &augmentagent_approval_discord::outcome::describe(&outcome)).await.ok();
                        return Ok(true);
                    }
                    Ok(Some(current)) => {
                        let digest = Self::draft_digest(current.action.draft_body.as_deref().unwrap_or_default());
                        if card.draft_digest != digest {
                            self.send_admitted_to_control(binding_revision, "that card is out of date; send \"show <ref>\"").await.ok();
                            return Ok(true);
                        }
                    }
                    Ok(None) => {
                        self.send_admitted_to_control(binding_revision, &augmentagent_approval_discord::outcome::describe(&ApprovalActionOutcome::NotFound)).await.ok();
                        return Ok(true);
                    }
                    Err(e) => {
                        warn!(action_id, "whatsapp approvals: could not validate card: {e}");
                        return Ok(true);
                    }
                }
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
                                self.send_admitted_to_control(binding_revision, &format!("{detail} Use an explicit offset.")).await.ok();
                                return Ok(true);
                            }
                            Ok(resolved) if resolved.at_ms <= now_ms => {
                                self.send_admitted_to_control(binding_revision, "that time has passed").await.ok();
                                return Ok(true);
                            }
                            Ok(resolved) => {
                                if augmentagent_approval_discord::timeparse::validate_send_at(resolved.at_ms, now_ms).is_err() {
                                    self.send_admitted_to_control(binding_revision, "that time has passed").await.ok();
                                    return Ok(true);
                                }
                                Some(resolved.at_ms)
                            }
                            Err(_) => {
                                self.send_admitted_to_control(binding_revision, &format!("couldn't read \"{schedule_when}\"")).await.ok();
                                return Ok(true);
                            }
                        }
                    }
                    _ => None,
                };
                if !self.binding_is_current(binding_revision) {
                    return Ok(true);
                }
                let decision = augmentagent_approval_discord::interaction::DecisionContext {
                    surface:"whatsapp".into(),actor:msg.sender.bare(),conversation:chat_jid.clone(),
                    interaction_id:msg.stable_id(),revision:None,
                };
                let outcome = augmentagent_approval_discord::interaction::deciding(decision, async { match &cmd {
                    ControlCommand::Approve(_) => handler.approve(&action_id).await,
                    ControlCommand::Decline(_) => handler.skip(&action_id).await,
                    ControlCommand::Revise { feedback, .. } => handler.revise(&action_id, feedback).await,
                    ControlCommand::QuickRefine(preset) => match augmentagent_approval_discord::quick_refine(
                        &self.store, handler.as_ref(), &action_id, preset,
                    ).await {
                        augmentagent_approval_discord::Refine::Ran(outcome) => outcome,
                        augmentagent_approval_discord::Refine::UnknownPreset => ApprovalActionOutcome::Failed {
                            message: "Unknown preset. Send presets to list available refinements.".into(),
                        },
                        augmentagent_approval_discord::Refine::LimitReached => ApprovalActionOutcome::Failed {
                            message: "The refinement limit has been reached; revise with feedback instead.".into(),
                        },
                    },
                    ControlCommand::Recompose(_) => handler.recompose(&action_id).await,
                    ControlCommand::Schedule { reschedule, .. } if *reschedule => {
                        handler.reschedule(&action_id, scheduled_at.expect("schedule time validated")).await
                    }
                    ControlCommand::Schedule { .. } => {
                        handler.schedule(&action_id, scheduled_at.expect("schedule time validated")).await
                    }
                    ControlCommand::SendNow(_) => handler.send_now(&action_id).await,
                    ControlCommand::Requeue(_) => handler.back_to_queue(&action_id).await,
                    ControlCommand::Cancel(_) => handler.cancel_schedule(&action_id).await,
                    ControlCommand::Query(_) | ControlCommand::Status(_) | ControlCommand::Presets
                    | ControlCommand::Pending(_) => unreachable!(),
                }}).await;
                // Only a terminal outcome retires the card. A scheduled,
                // requeued, recomposed or failed draft is still addressable
                // (reschedule, sendnow, cancel, retry) through this card.
                let settles = matches!(
                    &outcome,
                    ApprovalActionOutcome::Approved
                        | ApprovalActionOutcome::CalendarCreated { .. }
                        | ApprovalActionOutcome::CalendarResponded { .. }
                        | ApprovalActionOutcome::CalendarRescheduled { .. }
                        | ApprovalActionOutcome::DocumentSigned { .. }
                        | ApprovalActionOutcome::ManualSendReady { .. }
                        | ApprovalActionOutcome::Skipped
                        | ApprovalActionOutcome::AlreadyResolved { .. }
                        | ApprovalActionOutcome::NotFound
                        | ApprovalActionOutcome::CancelledSchedule
                );
                if !self.binding_is_current(binding_revision) {
                    return Ok(true);
                }
                self.ack_outcome(&chat_jid, &action_id, binding_revision, outcome).await;
                if settles {
                    if let Err(error) = self.store.mark_approval_card(
                        &card.message, ApprovalCardState::Settled, &card.draft_digest,
                        "settled", now_millis(),
                    ) {
                        warn!(%error, "control: could not settle approval card");
                    }
                }
                Ok(true)
            }
            ControlCommand::Status(target) => {
                let Some(card) = self.resolve_card(&chat_jid, &msg.metadata.quoted_message_id,
                    (!target.is_empty()).then_some(target.as_str()), binding_revision).await else {
                    return Ok(true);
                };
                let action_id = card.action_id;
                match self.store.action_scheduled_at(&action_id) {
                    Ok(Some(at_ms)) => {
                        let zone = augmentagent_approval_discord::timeparse::owner_zone();
                        let when = format_schedule_time(at_ms, &zone);
                        self.send_admitted_to_control(binding_revision, &format!("Scheduled — sends {when}.")).await.ok();
                    }
                    Ok(None) => {
                        self.send_admitted_to_control(binding_revision, "Draft is pending approval.").await.ok();
                    }
                    Err(_) => {
                        self.send_admitted_to_control(binding_revision, "Couldn't read that draft's status.").await.ok();
                    }
                }
                Ok(true)
            }
            ControlCommand::Presets => {
                let presets = augmentagent_approval_discord::PRESETS
                    .iter()
                    .map(|preset| format!("{}: {}", preset.id, preset.label))
                    .collect::<Vec<_>>()
                    .join("\n");
                self.send_admitted_to_control(binding_revision, &presets).await.ok();
                Ok(true)
            }
            ControlCommand::Pending(offset) => {
                let rows = self.store.pending_actions_for_reconcile().unwrap_or_default();
                let mut shown = 0;
                for row in rows.iter().skip(offset).take(5) {
                    if let Ok(Some(presentation)) = self.store.get_action_with_email(&row.id) {
                        if let Some(draft) = presentation.action.draft_body.as_deref() {
                            if self.post_card(Some(binding_revision), &row.id, &presentation.email, draft).await.is_ok() {
                                shown += 1;
                            }
                        }
                    }
                }
                let next = offset.saturating_add(shown);
                let more = if next < rows.len() {
                    format!(" Send pending {next} for more.")
                } else {
                    String::new()
                };
                self.send_admitted_to_control(binding_revision, &format!(
                    "{} pending drafts. Showing {}–{}.{}",
                    rows.len(),
                    offset.saturating_add(1).min(rows.len()),
                    next.min(rows.len()),
                    more,
                )).await.ok();
                Ok(true)
            }
            ControlCommand::Query(q) => {
                // Keep a chat's native session single-writer while allowing
                // unrelated control chats to make progress independently.
                let _turn = self.turns.lock(&chat_jid).await;
                let Some(qh) = self.query_handler.clone() else {
                    self.send_admitted_to_control(binding_revision, "Query mode is not enabled.").await.ok();
                    return Ok(true);
                };
                let prepared = prepare_media_query(&self.client, msg, &q).await;
                let footer = inbound::format_rejection_footer(&prepared.rejected);
                if prepared.prompt.trim().is_empty() {
                    if let Some(footer) = footer.as_deref() {
                        self.send_admitted_to_control(binding_revision, footer).await.ok();
                    }
                    prepared.cleanup().await;
                    return Ok(true);
                }
                let query = prepared.prompt.clone();
                // A message identity correlates audit rows and durable handoff
                // without conflating separate control turns.
                let audit_ctx = AuditCtx {
                    session_id: msg.stable_id(),
                    guild_id: None,
                    http: None,
                    channel_id: None,
                    owner_authorized: true,
                };
                let answer = async {
                    match &trusted {
                        // Owner turns run through the shared surface turn
                        // runner: durable claim, native-session continuation,
                        // and an honest reply when a redelivered turn was
                        // interrupted by a restart.
                        Some((origin, _)) => augmentagent_phone::context::scope(origin.clone(), None,
                            augmentagent_approval_discord::interaction::owner_history(true, async {
                                let turn = crate::harness::WhatsappTurn::new(origin.conversation.clone(), msg, query.clone())?;
                                crate::harness::WhatsappConversationHarness::new(self.store.clone(), qh.clone())
                                    .with_owner_authorized(audit_ctx.owner_authorized)
                                    .run(turn)
                                    .await
                            })).await,
                        None => augmentagent_approval_discord::interaction::owner_history(!chat_jid.ends_with("@g.us"), qh.answer_turn(&audit_ctx, "", &query)).await,
                    }
                };

                let answer = {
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
                                if !self.binding_is_current(binding_revision) {
                                    break None;
                                }
                                self.send_admitted_to_control(binding_revision, "Cancelled.").await.ok();
                                break None;
                            }
                            _ = &mut next_progress, if !sent_working || still_working < 3 => {
                                if !self.binding_is_current(binding_revision) {
                                    break None;
                                }
                                if !sent_working {
                                    self.send_admitted_to_control(binding_revision, &format!("Working on it…\n> {}", quote_progress_query(&q))).await.ok();
                                    sent_working = true;
                                } else {
                                    still_working += 1;
                                    self.send_admitted_to_control(binding_revision, &format!("Still working ({still_working} min).")).await.ok();
                                }
                                next_progress.as_mut().reset(tokio::time::Instant::now() + Duration::from_secs(60));
                            }
                        }
                    }
                };
                // A queued or long-running native turn may outlive its binding.
                if !self.binding_is_current(binding_revision) {
                    prepared.cleanup().await;
                    return Ok(true);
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
                        // Every part is queued before the first send, so a
                        // restart resumes the rest without a new model turn.
                        if !self.binding_is_current(binding_revision) {
                            prepared.cleanup().await;
                            return Ok(true);
                        }
                        let (text, files) = augmentagent_approval_discord::prepare_answer_files(
                            &answer, self.answer_wiki_root.as_deref(),
                        ).await;
                        let parts = chunk_for_whatsapp(&text)
                            .into_iter()
                            .map(crate::answer_outbox::AnswerPart::Text)
                            .chain(files.into_iter().map(|file| crate::answer_outbox::AnswerPart::File {
                                mime_type: mime_for(&file.name).into(),
                                name: file.name,
                                bytes: file.bytes,
                            }));
                        if let Err(e) = self.enqueue_answer(msg, parts) {
                            warn!("control: query answer queue failed: {e}");
                        } else if let Err(e) = self.drain_answers(msg).await {
                            warn!("control: query answer delivery remains pending: {e}");
                        }
                    }
                    Err(e) => {
                        let mut reply = format!("Request failed: {e}. Send it again to retry.");
                        if let Some(footer) = &footer { reply.push_str("\n\n"); reply.push_str(footer); }
                        self.send_admitted_to_control(binding_revision, &reply).await.ok();
                    }
                }
                prepared.cleanup().await;
                Ok(true)
            }
        }
    }

    fn answer_conversation(&self, msg: &WaMessage) -> anyhow::Result<SurfaceConversationRef> {
        let number = msg.chat.user();
        anyhow::ensure!(!number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit()), "invalid WhatsApp control chat");
        let account = SurfaceAccountRef::new(SurfacePlatform::new("whatsapp")?, format!("device:{number}"))?;
        Ok(SurfaceConversationRef::new(account, msg.chat.bare(), None)?)
    }

    fn enqueue_answer(
        &self,
        msg: &WaMessage,
        parts: impl IntoIterator<Item = crate::answer_outbox::AnswerPart>,
    ) -> anyhow::Result<()> {
        self.check_send_gate(&msg.chat.bare()).map_err(anyhow::Error::msg)?;
        crate::answer_outbox::enqueue_answer(
            &self.store,
            &self.answer_conversation(msg)?,
            &msg.stable_id(),
            parts,
            Some(msg.id.as_str()).filter(|id| !id.is_empty()),
            augmentagent_phone::SystemClock.now_ms(),
        )
    }

    async fn drain_answers(&self, msg: &WaMessage) -> anyhow::Result<()> {
        let conversation = self.answer_conversation(msg)?;
        let transport = crate::answer_outbox::WhatsappTransport::new(self.client.clone(), self.store.clone());
        while crate::answer_outbox::deliver_next(
            &self.store, conversation.account(), &transport, augmentagent_phone::SystemClock.now_ms(),
        ).await? {}
        Ok(())
    }

    async fn resolve_card(
        &self,
        chat_jid: &str,
        quoted_message_id: &str,
        explicit_ref: Option<&str>,
        binding_revision: i64,
    ) -> Option<ApprovalCardPointer> {
        let platform = SurfacePlatform::new("whatsapp").expect("constant platform");
        let cards = match self.store.live_approval_cards(&platform) {
            Ok(cards) => cards.into_iter().filter(|card| {
                card.card.message.conversation().conversation_id() == chat_jid
            }).map(|card| card.card).collect::<Vec<_>>(),
            Err(error) => {
                warn!(%error, "control: could not read approval cards");
                self.send_admitted_to_control(binding_revision, "Couldn't read pending drafts. Please try again.").await.ok();
                return None;
            }
        };
        if !quoted_message_id.is_empty() {
            let card = cards.into_iter().find(|card| card.message.message_id() == quoted_message_id);
            if card.is_none() { self.send_admitted_to_control(binding_revision, "That quoted message is not a live draft.").await.ok(); }
            return card;
        }
        if let Some(reference) = explicit_ref {
            let action_id = match self.store.resolve_action_ref(reference) {
                Ok(ActionRefMatch::One(action_id)) => action_id,
                Ok(ActionRefMatch::Ambiguous(ids)) => {
                    self.send_admitted_to_control(binding_revision, &format!("That reference is ambiguous: {}", format_refs(&ids))).await.ok();
                    return None;
                }
                Ok(ActionRefMatch::None) => {
                    self.send_admitted_to_control(binding_revision, "That draft reference is invalid or no longer available.").await.ok();
                    return None;
                }
                Err(error) => {
                    warn!(%error, "control: could not resolve action reference");
                    self.send_admitted_to_control(binding_revision, "Couldn't resolve that draft reference.").await.ok();
                    return None;
                }
            };
            let card = cards.into_iter().find(|card| card.action_id == action_id);
            if card.is_none() { self.send_admitted_to_control(binding_revision, "That draft is not live in this chat.").await.ok(); }
            return card;
        }
        match cards.len() {
            1 => cards.into_iter().next(),
            0 => { self.send_admitted_to_control(binding_revision, "No live draft to act on.").await.ok(); None }
            _ => { self.send_admitted_to_control(binding_revision, &format!("More than one draft is pending. Reply to a card or use a reference: {}", format_refs(&cards.iter().map(|card| card.action_id.clone()).collect::<Vec<_>>()))).await.ok(); None }
        }
    }

    /// Send a human acknowledgement for an action outcome. `Revised` re-posts
    /// a fresh card for the same action.
    async fn ack_outcome(
        &self,
        _chat_jid: &str,
        action_id: &str,
        binding_revision: i64,
        outcome: ApprovalActionOutcome,
    ) {
        match outcome {
            ApprovalActionOutcome::Approved => {
                self.send_admitted_to_control(binding_revision, "Sent.").await.ok();
            }
            receipt @ (ApprovalActionOutcome::CalendarCreated { .. }
            | ApprovalActionOutcome::CalendarResponded { .. }
            | ApprovalActionOutcome::CalendarRescheduled { .. }
            | ApprovalActionOutcome::DocumentSigned { .. }
            | ApprovalActionOutcome::ManualSendReady { .. }) => {
                self.send_admitted_to_control(binding_revision, &augmentagent_approval_discord::outcome::describe(&receipt))
                    .await
                    .ok();
            }
            ApprovalActionOutcome::Skipped => {
                self.send_admitted_to_control(binding_revision, "Declined — draft discarded.").await.ok();
            }
            ApprovalActionOutcome::Revised { email, draft } => {
                // Re-post the refreshed card; pointer stays on action_id.
                let _ = self.post_card(Some(binding_revision), action_id, &email, &draft).await;
            }
            ApprovalActionOutcome::AlreadyResolved { status, .. } => {
                // #1199 note: the WhatsApp control surface keeps its terse
                // rendering; only the Discord path surfaces `detail`. Enriching
                // this is out of scope for #1199.
                self.send_admitted_to_control(binding_revision, &format!("Already {status} — nothing to do."))
                    .await
                    .ok();
            }
            ApprovalActionOutcome::NotFound => {
                self.send_admitted_to_control(binding_revision, "That draft no longer exists.").await.ok();
            }
            ApprovalActionOutcome::Failed { message } => {
                self.send_admitted_to_control(binding_revision, &format!("Action failed: {message}"))
                    .await
                    .ok();
            }
            // Scheduled actions remain addressable through their card pointer.
            // Unscheduled has no email/draft payload to re-post a card from,
            // so the nudge queue re-surfaces the pending draft on its own.
            ApprovalActionOutcome::Scheduled { at_ms, .. } => {
                let zone = augmentagent_approval_discord::timeparse::owner_zone();
                self.send_admitted_to_control(binding_revision, &format!("Scheduled — sends {}.", format_schedule_time(at_ms, &zone)))
                    .await
                    .ok();
            }
            ApprovalActionOutcome::Unscheduled => {
                self.send_admitted_to_control(binding_revision, "Back in the queue — draft pending again.")
                    .await
                    .ok();
            }
            ApprovalActionOutcome::CancelledSchedule => {
                self.send_admitted_to_control(binding_revision, "Scheduled send cancelled — draft discarded.")
                    .await
                    .ok();
            }
            ApprovalActionOutcome::Recomposed => {
                self.send_admitted_to_control(binding_revision, "Recomposed — draft pending again.")
                    .await
                    .ok();
            }
        }
    }

    /// Format + send an approval card to the control chat and record it as
    /// the chat's active card.
    async fn post_card(
        &self,
        binding_revision: Option<i64>,
        action_id: &str,
        email: &Email,
        draft: &str,
    ) -> Result<(), ApprovalError> {
        let card = render_card(email, draft, action_id);
        let previous = self
            .store
            .approval_cards_for_action(&Self::platform(), action_id)
            .unwrap_or_default();
        let jid = self.config.control_chat_jid.clone();
        self.check_send_gate(&jid).map_err(ApprovalError::Discord)?;
        if binding_revision.is_some_and(|revision| !self.binding_is_current(revision)) {
            return Ok(());
        }
        let message_id = self.client.send_text(&jid, &card).await
            .map_err(|error| ApprovalError::Discord(format!("wa send_text: {error}")))?;
        if message_id.trim().is_empty() {
            return Err(ApprovalError::Discord("wa send_text returned an empty message ID".into()));
        }
        let account_id = email.account_entity_id.as_deref().ok_or_else(||
            ApprovalError::Discord("approval card has no WhatsApp account reference".into()))?;
        let account = SurfaceAccountRef::new(Self::platform(), account_id)
            .map_err(|error| ApprovalError::Discord(error.to_string()))?;
        let conversation = SurfaceConversationRef::new(account, jid, None)
            .map_err(|error| ApprovalError::Discord(error.to_string()))?;
        let message = SurfaceMessageRef::new(conversation, message_id)
            .map_err(|error| ApprovalError::Discord(error.to_string()))?;
        self.store.record_approval_card(
            &message,
            action_id,
            &Self::draft_digest(draft),
            "pending",
            now_millis(),
        ).map_err(|error| ApprovalError::Discord(format!("record approval card: {error}")))?;
        for old in previous
            .into_iter()
            .filter(|card| card.state == ApprovalCardState::Live)
        {
            if let Err(error) = self.store.mark_approval_card(
                &old.message,
                ApprovalCardState::Replaced,
                &old.draft_digest,
                &old.rendered_status,
                now_millis(),
            ) {
                warn!(action_id, "whatsapp approvals: could not replace old card: {error}");
            }
        }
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
        self.post_card(None, action_id, email, draft).await
    }

    /// Records the notice before sending, so a failed post is repaired by
    /// the next reconcile. The pointer lives in the notice table, not in the
    /// action's Discord notice columns, so `None` is returned.
    async fn post_scheduled_notice(
        &self,
        action_id: &str,
        _email: &Email,
        sends_at_local: &str,
        _sends_at_ms: i64,
        to_display: &str,
    ) -> Result<Option<(u64, u64)>, ApprovalError> {
        let conversation = self.notice_conversation()
            .ok_or_else(|| ApprovalError::Discord("wa scheduled notice: invalid control chat".into()))?;
        let notice = self.store
            .arm_schedule_notice(&conversation, action_id, sends_at_local, to_display)
            .map_err(|e| ApprovalError::Discord(format!("wa scheduled notice record: {e}")))?;
        if notice.state == ScheduleNoticeState::Pending {
            self.post_owed_notice(&notice).await?;
        }
        Ok(None)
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

    async fn redraw_cards(&self, action_id: &str, origin: &str) {
        self.redraw_own(action_id, origin).await;
        self.reconcile_schedule_notices().await;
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
    let reference: String = action_id.chars().take(6).collect();
    format!(
        "*Scheduled send* — to {}\nSends {}.\n\
         sendnow {reference} · requeue {reference} · cancel {reference} · reschedule {reference} <when>",
        truncate(to_display, 120),
        truncate(sends_at_local, 120),
    )
}

fn render_schedule_status(action_id: &str, status: &str) -> String {
    let reference: String = action_id.chars().take(6).collect();
    let outcome = match status {
        "sent" => "sent",
        "pending" => "back in the queue, not scheduled",
        "rejected" => "cancelled, nothing was sent",
        "error" => "failed to send",
        "gone" => "no longer exists",
        other => other,
    };
    format!("> *Scheduled send status* — #{reference}: {outcome}.")
}

fn format_refs(action_ids: &[String]) -> String {
    action_ids.iter().map(|id| format!("#{}", id.chars().take(6).collect::<String>()))
        .collect::<Vec<_>>().join(", ")
}

fn render_card(email: &Email, draft: &str, action_id: &str) -> String {
    let from = truncate(&email.from, 120);
    format!(
        "*Draft reply* — to {from}\n\n\
         *Their message:*\n{}\n\n\
         *Proposed reply:*\n{draft}\n\n\
         Ref: *#{}*\nReply *approve #ref* to send, *revise #ref <what to change>*, *refine <preset>*, *decline #ref*, or *schedule <ref> <when>*. Send *presets* to list refinements, *pending* to show queued drafts, or *recompose <ref>* to restore a superseded draft.",
        email.body,
        action_id.chars().take(6).collect::<String>()
    )
}

/// The MIME type a file part is sent as: images as images, PDFs and text
/// by type, anything else as a generic document.
fn mime_for(name: &str) -> &'static str {
    match name.rsplit('.').next().map(str::to_ascii_lowercase).as_deref() {
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("pdf") => "application/pdf",
        Some("md" | "txt") => "text/plain",
        Some("csv") => "text/csv",
        _ => "application/octet-stream",
    }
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

    #[tokio::test]
    async fn turn_scheduler_serializes_each_chat_without_blocking_other_chats() {
        let scheduler = TurnScheduler::default();
        let first = scheduler.lock("one@s.whatsapp.net").await;
        let second_scheduler = scheduler.clone();
        let mut second = tokio::spawn(async move {
            let _guard = second_scheduler.lock("one@s.whatsapp.net").await;
            "second"
        });
        let other_scheduler = scheduler.clone();
        let other = tokio::time::timeout(std::time::Duration::from_millis(50), async move {
            let _guard = other_scheduler.lock("two@s.whatsapp.net").await;
            "other"
        })
        .await;
        assert_eq!(other.unwrap(), "other");
        assert!(tokio::time::timeout(std::time::Duration::from_millis(50), &mut second).await.is_err());
        drop(first);
        assert_eq!(second.await.unwrap(), "second");
    }

    #[test]
    fn parses_approve_synonyms() {
        for v in ["approve", "OK", " send ", "yes", "Y"] {
            assert_eq!(parse_control_command(v), ControlCommand::Approve(None));
        }
    }

    #[test]
    fn parses_decline_synonyms() {
        for v in ["decline", "skip", "no", "REJECT"] {
            assert_eq!(parse_control_command(v), ControlCommand::Decline(None));
        }
    }

    #[test]
    fn parses_revise_with_feedback() {
        assert_eq!(
            parse_control_command("revise make it shorter and warmer"),
            ControlCommand::Revise { reference: None, feedback: "make it shorter and warmer".into() }
        );
        assert_eq!(
            parse_control_command("redo  less formal"),
            ControlCommand::Revise { reference: None, feedback: "less formal".into() }
        );
    }

    #[test]
    fn parses_revise_with_reference_and_feedback() {
        assert_eq!(
            parse_control_command("revise #a1b2c3 make it shorter and warmer"),
            ControlCommand::Revise { reference: Some("a1b2c3".into()), feedback: "make it shorter and warmer".into() }
        );
    }

    #[test]
    fn revise_without_feedback_is_empty_string() {
        assert_eq!(
            parse_control_command("revise"),
            ControlCommand::Revise { reference: None, feedback: String::new() }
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
    fn natural_language_starting_with_verbs_is_a_query() {
        for query in ["send me a summary", "change of plans", "ok so what's next"] {
            assert_eq!(parse_control_command(query), ControlCommand::Query(query.into()));
        }
    }

    #[test]
    fn whatsapp_registry_recognizes_supported_command_forms() {
        assert_eq!(whatsapp_command("model set codex").unwrap().name, "model");
        assert_eq!(whatsapp_command("!loops").unwrap().name, "processes");
        for command in ["status", "cancel", "cancel all", "reset", "new"] {
            assert!(whatsapp_command(command).is_some(), "{command}");
        }
        assert!(matches!(whatsapp_command("cancel").unwrap().whatsapp, WhatsappMapping::Command));
        assert!(matches!(whatsapp_command("reset").unwrap().whatsapp, WhatsappMapping::Command));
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
    fn chunk_for_whatsapp_rebalances_code_fences_across_chunks() {
        let answer = format!("```text\n{}\n```", "x".repeat(WA_CHUNK * 2));
        let chunks = chunk_for_whatsapp(&answer);
        assert!(chunks.len() > 1);
        assert!(chunks.iter().all(|chunk| chunk.len() <= WA_CHUNK));
        assert!(chunks.iter().all(|chunk| chunk.matches("```").count().is_multiple_of(2)));
    }

    #[test]
    fn parses_recompose_presets_and_pending_controls() {
        assert_eq!(parse_control_command("recompose a1"), ControlCommand::Recompose("a1".into()));
        assert_eq!(parse_control_command("presets"), ControlCommand::Presets);
        assert_eq!(parse_control_command("pending 5"), ControlCommand::Pending(5));
    }

    #[test]
    fn render_card_contains_verbs_and_draft() {
        let original = format!("free thursday? {}", "x".repeat(800));
        let draft = format!("Thursday 3pm works. {}", "y".repeat(2_000));
        let email = Email {
            attachments: Vec::new(),
            to: String::new(),
            cc: String::new(),
            message_id: "wa:x:1".into(),
            thread_id: Some("x".into()),
            from: "Tony <whatsapp:1@s.whatsapp.net>".into(),
            subject: String::new(),
            body: original.clone(),
            date: "d".into(),
            account_entity_id: Some("whatsapp:device:1".into()),
            platform: "whatsapp".into(),
            kind: "dm".into(),
        };
        let card = render_card(&email, &draft, "a1b2c3d4");
        assert!(card.contains(&original));
        assert!(card.contains(&draft));
        assert!(card.contains("#a1b2c3"));
        assert!(card.contains("approve"));
        assert!(card.contains("refine"));
        assert!(card.contains("presets"));
        assert!(card.contains("pending"));
        assert!(card.contains("recompose"));
    }
}
