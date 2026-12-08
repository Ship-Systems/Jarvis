//! WhatsApp mappings onto the transport-neutral surface references.

use augmentagent_store::{
    SurfaceAccountRef, SurfaceCapabilities, SurfaceCapability, SurfaceConversationRef,
    SurfaceMessageRef, SurfaceOwnerRef, SurfacePlatform, SurfaceRefError, SurfaceReplyTarget,
};

use crate::Jid;

pub const WHATSAPP_SURFACE_PLATFORM: &str = "whatsapp";
const DEVICE_PREFIX: &str = "device:";

fn platform() -> SurfacePlatform {
    SurfacePlatform::new(WHATSAPP_SURFACE_PLATFORM).expect("static platform name is valid")
}

fn linked_device_digits(jid: &Jid) -> Result<&str, SurfaceRefError> {
    if jid.server() != "s.whatsapp.net"
        || jid.user().is_empty()
        || !jid.user().bytes().all(|byte| byte.is_ascii_digit())
    {
        return Err(SurfaceRefError::Invalid("WhatsApp linked device JID"));
    }
    Ok(jid.user())
}

fn chat_jid(jid: &Jid) -> Result<String, SurfaceRefError> {
    let Some((user, server)) = jid.0.split_once('@') else {
        return Err(SurfaceRefError::Invalid("WhatsApp chat JID"));
    };
    if user.is_empty()
        || server.is_empty()
        || !matches!(server, "s.whatsapp.net" | "lid" | "g.us")
        || jid.user().is_empty()
    {
        return Err(SurfaceRefError::Invalid("WhatsApp chat JID"));
    }
    Ok(jid.bare())
}

fn thread(thread: Option<&str>) -> Result<Option<String>, SurfaceRefError> {
    match thread {
        Some(value)
            if value.len() <= 32
                && !value.is_empty()
                && value
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-') =>
        {
            Ok(Some(value.to_string()))
        }
        Some(_) => Err(SurfaceRefError::Invalid("WhatsApp thread token")),
        None => Ok(None),
    }
}

/// The account represented by a linked WhatsApp device.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct WhatsappAccount {
    device_digits: String,
}

impl WhatsappAccount {
    pub fn from_linked_device(jid: &Jid) -> Result<Self, SurfaceRefError> {
        Ok(Self {
            device_digits: linked_device_digits(jid)?.to_string(),
        })
    }

    pub fn account(&self) -> SurfaceAccountRef {
        SurfaceAccountRef::new(platform(), format!("{DEVICE_PREFIX}{}", self.device_digits))
            .expect("validated WhatsApp account")
    }

    /// Inverse of the account mapping; refuses foreign or malformed accounts.
    pub fn from_account(account: &SurfaceAccountRef) -> Result<Self, SurfaceRefError> {
        if account.platform().as_str() != WHATSAPP_SURFACE_PLATFORM {
            return Err(SurfaceRefError::Invalid("WhatsApp surface platform"));
        }
        let digits = account
            .account_id()
            .strip_prefix(DEVICE_PREFIX)
            .ok_or(SurfaceRefError::Invalid("WhatsApp account ID"))?;
        if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(SurfaceRefError::Invalid("WhatsApp account ID"));
        }
        Ok(Self {
            device_digits: digits.to_string(),
        })
    }

    pub fn device_digits(&self) -> &str {
        &self.device_digits
    }
}

/// A WhatsApp owner identity, scoped to a linked device account.
pub fn whatsapp_owner(
    account: &WhatsappAccount,
    owner: &Jid,
) -> Result<SurfaceOwnerRef, SurfaceRefError> {
    if !matches!(owner.server(), "s.whatsapp.net" | "lid") {
        return Err(SurfaceRefError::Invalid("WhatsApp owner JID"));
    }
    let owner = chat_jid(owner)?;
    SurfaceOwnerRef::new(account.account(), owner)
}

/// A chat or group, optionally with a logical sub-conversation token.
pub fn whatsapp_conversation(
    account: &WhatsappAccount,
    chat: &Jid,
    thread_id: Option<&str>,
) -> Result<SurfaceConversationRef, SurfaceRefError> {
    SurfaceConversationRef::new(account.account(), chat_jid(chat)?, thread(thread_id)?)
}

fn validate_conversation(conversation: &SurfaceConversationRef) -> Result<(), SurfaceRefError> {
    WhatsappAccount::from_account(conversation.account())?;
    chat_jid(&Jid::new(conversation.conversation_id()))?;
    thread(conversation.thread_id())?;
    Ok(())
}

fn message_id<'a>(id: &'a str, name: &'static str) -> Result<&'a str, SurfaceRefError> {
    if id.trim().is_empty() {
        Err(SurfaceRefError::Invalid(name))
    } else {
        Ok(id)
    }
}

/// A WhatsApp message in a validated WhatsApp conversation.
pub fn whatsapp_message(
    conversation: &SurfaceConversationRef,
    id: &str,
) -> Result<SurfaceMessageRef, SurfaceRefError> {
    validate_conversation(conversation)?;
    SurfaceMessageRef::new(conversation.clone(), message_id(id, "WhatsApp message ID")?)
}

/// A WhatsApp reply destination with an optional opaque quoted message ID.
pub fn whatsapp_reply_target(
    conversation: &SurfaceConversationRef,
    quoted_message_id: Option<&str>,
) -> Result<SurfaceReplyTarget, SurfaceRefError> {
    validate_conversation(conversation)?;
    let quoted_message_id = quoted_message_id
        .map(|id| message_id(id, "WhatsApp quoted message ID").map(str::to_string))
        .transpose()?;
    SurfaceReplyTarget::new(conversation.clone(), quoted_message_id)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SupportStatus {
    Supported,
    Unsupported,
    Unproven,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapabilityRow {
    pub key: SurfaceCapability,
    pub status: SupportStatus,
    pub tracking_issue: u32,
    pub basis: &'static str,
}

const fn row(
    key: SurfaceCapability,
    status: SupportStatus,
    tracking_issue: u32,
    basis: &'static str,
) -> CapabilityRow {
    CapabilityRow { key, status, tracking_issue, basis }
}

/// The WhatsApp capability column. A capability is supported only when this
/// crate has an implemented surface path for it.
pub const WHATSAPP_CAPABILITIES: [CapabilityRow; 11] = [
    row(SurfaceCapability::Query, SupportStatus::Supported, 1230, "control-chat text messages reach the shared query path"),
    row(SurfaceCapability::Approve, SupportStatus::Supported, 1231, "control surface implements the shared approval broker"),
    row(SurfaceCapability::Send, SupportStatus::Supported, 1232, "phone delivery sends approved replies through the linked device"),
    row(SurfaceCapability::Schedule, SupportStatus::Unsupported, 1233, "no WhatsApp scheduling controls are implemented"),
    row(SurfaceCapability::ModelControl, SupportStatus::Unsupported, 1234, "no per-conversation model controls are implemented"),
    row(SurfaceCapability::ProcessControl, SupportStatus::Unsupported, 1235, "no WhatsApp process controls are implemented"),
    row(SurfaceCapability::MediaRead, SupportStatus::Unsupported, 1236, "media is described but not delivered as turn input"),
    row(SurfaceCapability::MediaWrite, SupportStatus::Unsupported, 1237, "no WhatsApp media upload surface is implemented"),
    row(SurfaceCapability::History, SupportStatus::Unsupported, 1238, "no WhatsApp history provider is implemented"),
    row(SurfaceCapability::Notifications, SupportStatus::Supported, 1239, "notification outbox routes supported notices through WhatsApp"),
    row(SurfaceCapability::Voice, SupportStatus::Unproven, 1242, "live voice calling feasibility has not been demonstrated"),
];

/// Capabilities the WhatsApp surface may claim today.
pub fn whatsapp_capabilities() -> SurfaceCapabilities {
    SurfaceCapabilities::new(
        WHATSAPP_CAPABILITIES
            .iter()
            .filter(|row| row.status == SupportStatus::Supported)
            .map(|row| row.key),
    )
}
