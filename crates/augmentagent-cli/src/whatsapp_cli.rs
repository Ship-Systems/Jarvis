//! `augmentagent whatsapp` subcommands that only need the store (#2745):
//! subscriptions and the two allowlists. Everything keyed by a chat is stored
//! under its bare JID, the form the inbound channel and the senders look up.
use anyhow::{bail, ensure, Context, Result};
use augmentagent_channel_whatsapp::{Jid, PLATFORM};
use augmentagent_store::{Store, SubscriptionMode};

use crate::WhatsappOp;

/// `15551234567:3@s.whatsapp.net` names one device; the chat is the bare JID.
fn chat(raw: &str) -> Result<String> {
    let bare = Jid::new(raw.trim()).bare();
    ensure!(
        augmentagent_store::whatsapp_default_coverable(&bare),
        "{raw:?} is not a WhatsApp person or group JID (<digits>@s.whatsapp.net, <digits>@lid, <id>@g.us)"
    );
    Ok(bare)
}

/// Runs the store-only subcommands and returns what to print. The rest talk to
/// a linked device, which this command cannot reach yet.
pub(crate) fn run(store: &Store, op: &WhatsappOp) -> Result<String> {
    let missing = match op {
        WhatsappOp::Subscribe {
            chat_jid,
            mode,
            name,
        } => {
            let chat = chat(chat_jid)?;
            let mode =
                SubscriptionMode::parse(mode).with_context(|| format!("unknown mode {mode:?}"))?;
            let sub = store.upsert_subscription(
                PLATFORM,
                &chat,
                name.as_deref().unwrap_or(&chat),
                mode,
                None,
            )?;
            return Ok(format!(
                "{}\t{}\t{}",
                sub.id,
                sub.mode.as_str(),
                sub.channel_id
            ));
        }
        WhatsappOp::Subscriptions { json } => {
            let subs = store.list_active_subscriptions(PLATFORM)?;
            if *json {
                let rows: Vec<_> = subs
                    .iter()
                    .map(|s| serde_json::json!({"id":s.id,"chat_jid":s.channel_id,"name":s.display_name,"mode":s.mode.as_str()}))
                    .collect();
                return Ok(serde_json::to_string_pretty(&rows)?);
            }
            if subs.is_empty() {
                return Ok("No WhatsApp subscriptions.".into());
            }
            let rows: Vec<_> = subs
                .iter()
                .map(|s| {
                    format!(
                        "{}\t{}\t{}\t{}",
                        s.id,
                        s.mode.as_str(),
                        s.channel_id,
                        s.display_name
                    )
                })
                .collect();
            return Ok(rows.join("\n"));
        }
        WhatsappOp::Unsubscribe { id } => {
            // The id is shared by every platform; only end a WhatsApp one.
            ensure!(
                store
                    .list_active_subscriptions(PLATFORM)?
                    .iter()
                    .any(|s| s.id == *id),
                "no active WhatsApp subscription {id:?}; run `augmentagent whatsapp subscriptions`"
            );
            store.delete_subscription(id)?;
            return Ok(format!(
                "Unsubscribed {id}. Stored messages stay searchable."
            ));
        }
        WhatsappOp::AllowInbound { chat_jid } => {
            let chat = chat(chat_jid)?;
            store.allow_whatsapp_inbound(&chat)?;
            return Ok(format!("Messages from {chat} are triaged."));
        }
        WhatsappOp::DenyInbound { chat_jid } => {
            let chat = chat(chat_jid)?;
            store.deny_whatsapp_inbound(&chat)?;
            return Ok(format!("Messages from {chat} are ignored."));
        }
        WhatsappOp::AllowOutbound { chat_jid } => {
            let chat = chat(chat_jid)?;
            store.allow_whatsapp_outbound(&chat)?;
            return Ok(format!("Approved messages to {chat} may be sent."));
        }
        WhatsappOp::DenyOutbound { chat_jid } => {
            let chat = chat(chat_jid)?;
            store.deny_whatsapp_outbound(&chat)?;
            return Ok(format!("Nothing is sent to {chat}."));
        }
        WhatsappOp::Login { .. } => "login",
        WhatsappOp::Status { .. } => "status",
        WhatsappOp::Devices { .. } => "devices",
        WhatsappOp::Unlink { .. } => "unlink",
        WhatsappOp::ListChats { .. } => "list-chats",
        WhatsappOp::PollOnce { .. } => "poll-once",
        WhatsappOp::Compose(_) | WhatsappOp::Outbox { .. } => bail!("handled by its own command"),
    };
    bail!(
        "`augmentagent whatsapp {missing}` is not available: it needs the linked-device sidecar, \
         and pairing a device is not built yet (#1228)"
    )
}
