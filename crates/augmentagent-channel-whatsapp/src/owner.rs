//! Owner admission for WhatsApp control input.
//!
//! Admission is based exclusively on durable owner and conversation bindings.

use augmentagent_store::owner::{
    NewAuthRejection, SurfaceOwnerBinding, AUDIT_FIELD_MAX,
};
use augmentagent_store::{
    Store, StoreResult, SurfaceAccountRef, SurfaceConversationRef, SurfaceOwnerRef,
};

use crate::types::{Jid, WaMessage};

/// Result of evaluating a WhatsApp message at the owner boundary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Admission {
    Owner {
        owner: SurfaceOwnerRef,
        conversation: SurfaceConversationRef,
    },
    Echo,
    Rejected(RejectReason),
}

/// Stable reason codes for refused WhatsApp input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RejectReason {
    UnboundAccount,
    NotOwner,
    NotControlConversation,
    UnknownLid,
}

impl RejectReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::UnboundAccount => "unbound_account",
            Self::NotOwner => "not_owner",
            Self::NotControlConversation => "not_control_conversation",
            Self::UnknownLid => "unknown_lid",
        }
    }
}

/// Admit only a bound owner in a configured direct conversation or channel.
///
/// This function is deliberately pure: push names and message content are not
/// inspected, and callers can audit rejections separately.
pub fn admit(
    binding: &SurfaceOwnerBinding,
    linked_device: &Jid,
    msg: &WaMessage,
) -> Admission {
    if msg.from_me && msg.metadata.agent_outbound != Some(false) {
        return Admission::Echo;
    }

    let owner = binding.owner.sender_id();
    let sender_matches = match msg.sender.server() {
        "lid" => {
            if msg.metadata.sender_alt.trim().is_empty() {
                return Admission::Rejected(RejectReason::UnknownLid);
            }
            Jid::new(&msg.metadata.sender_alt).bare() == Jid::new(owner).bare()
        }
        _ => msg.sender.bare() == Jid::new(owner).bare(),
    };
    if !sender_matches {
        return Admission::Rejected(RejectReason::NotOwner);
    }

    let direct = binding.direct_conversation().filter(|conversation| {
        Jid::new(conversation.conversation_id()).bare() == msg.chat.bare()
    });
    let channel = binding.control_channel().filter(|conversation| {
        Jid::new(conversation.conversation_id()).bare() == msg.chat.bare()
    });

    if msg.from_me {
        if linked_device.bare() != Jid::new(owner).bare() {
            return Admission::Rejected(RejectReason::NotOwner);
        }
        return direct
            .cloned()
            .map(|conversation| Admission::Owner {
                owner: binding.owner.clone(),
                conversation,
            })
            .unwrap_or(Admission::Rejected(RejectReason::NotControlConversation));
    }

    direct
        .or(channel)
        .cloned()
        .map(|conversation| Admission::Owner {
            owner: binding.owner.clone(),
            conversation,
        })
        .unwrap_or(Admission::Rejected(RejectReason::NotControlConversation))
}

/// Evaluate a message and append exactly one audit row for a rejection.
///
/// An absent binding denies input by default. Echoes are intentionally not
/// audit events.
pub fn admit_and_record(
    store: &Store,
    account: &SurfaceAccountRef,
    binding: Option<&SurfaceOwnerBinding>,
    linked_device: &Jid,
    msg: &WaMessage,
) -> StoreResult<Admission> {
    let admission = binding
        .map(|binding| admit(binding, linked_device, msg))
        .unwrap_or(Admission::Rejected(RejectReason::UnboundAccount));

    if let Admission::Rejected(reason) = &admission {
        store.record_surface_auth_rejection(&NewAuthRejection {
            account: account.clone(),
            conversation_id: non_empty(&msg.chat),
            actor_id: non_empty(&msg.sender),
            event_kind: "received-message".to_string(),
            event_id: (!msg.id.is_empty()).then(|| clip(&msg.id)),
            reason: reason.as_str().to_string(),
            occurred_at_ms: msg.timestamp,
        })?;
    }
    Ok(admission)
}

fn non_empty(jid: &Jid) -> Option<String> {
    (!jid.0.is_empty()).then(|| clip(&jid.0))
}

fn clip(value: &str) -> String {
    if value.len() <= AUDIT_FIELD_MAX {
        return value.to_string();
    }
    let mut end = AUDIT_FIELD_MAX;
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    value[..end].to_string()
}
