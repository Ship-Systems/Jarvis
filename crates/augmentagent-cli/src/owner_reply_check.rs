//! #2676 — before Approve sends an email reply, look at the Gmail thread itself:
//! the outbound observer may have been down while the owner answered elsewhere.

use augmentagent_channel_email::gmail::GmailApi;
use augmentagent_channel_email::outbound::{owner_replied_on_thread, parse_rfc2822_or_ms};
use augmentagent_store::{ActionWithEmail, Store};

const NEWEST_MESSAGES: u32 = 5;

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Verdict {
    Send,
    /// The owner already answered; the card is retired, with the reason.
    Retired(String),
    /// Someone else decided the card in the meantime.
    Resolved,
}

/// Retire `action` when its thread holds a sent owner message newer than the
/// mail it answers. An email the owner asked for (`compose:`) is not an answer
/// to that mail, so it always goes out. A failed read never stops a send.
pub(crate) async fn retire_if_owner_replied(
    store: &Store,
    gmail: &dyn GmailApi,
    entity_id: &str,
    action: &ActionWithEmail,
) -> Verdict {
    let (email, action_id) = (&action.email, action.action.id.as_str());
    let inbound_ms = parse_rfc2822_or_ms(&email.date);
    let Some(thread_id) = email.thread_id.as_deref().filter(|_| inbound_ms > 0) else {
        return Verdict::Send;
    };
    if email.message_id.starts_with("compose:") {
        return Verdict::Send;
    }
    let accounts = store.get_active_gmail_accounts().unwrap_or_else(|error| {
        tracing::warn!(action_id, "approve: could not load Gmail owner addresses: {error}");
        Vec::new()
    });
    let owner: Vec<String> = accounts
        .into_iter()
        .filter(|account| account.entity_id == entity_id && !account.email.trim().is_empty())
        .map(|account| account.email)
        .collect();
    if owner.is_empty() {
        return Verdict::Send;
    }
    let messages = match gmail.fetch_sent_thread_messages(entity_id, thread_id, NEWEST_MESSAGES).await {
        Ok(messages) => messages,
        Err(error) => {
            tracing::warn!(action_id, "approve: could not read the Gmail thread before sending; proceeding: {error}");
            return Verdict::Send;
        }
    };
    let Some(reply_at) = owner_replied_on_thread(&messages, &owner, inbound_ms) else {
        return Verdict::Send;
    };
    let at = chrono::DateTime::from_timestamp_millis(reply_at)
        .map_or_else(|| reply_at.to_string(), |t| t.format("%Y-%m-%d %H:%M UTC").to_string());
    let reason = format!("You already replied on this thread at {at}; draft retired, not sent");
    match store.mark_pending_superseded_by_ids(&[action_id.to_string()], &reason) {
        Ok(1) => Verdict::Retired(reason),
        Ok(_) => Verdict::Resolved,
        Err(error) => Verdict::Retired(format!("could not retire answered draft: {error}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use augmentagent_channel_email::gmail::ComposioClient;
    use augmentagent_store::{ActionStatus, Email};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// Serves `body` for every request, so the real client does the parsing.
    async fn gmail(status: u16, body: String) -> ComposioClient {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let mut request = [0; 8192];
                let _ = socket.read(&mut request).await;
                let head = format!(
                    "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                    body.len()
                );
                let _ = socket.write_all((head + &body).as_bytes()).await;
            }
        });
        ComposioClient::new("ak_fake".into()).with_base_url(format!("http://{addr}"))
    }

    fn message(id: &str, from: &str, at: &str, labels: &str) -> String {
        format!(
            r#"{{"id":"{id}","threadId":"thread","subject":"S","from":"{from}","messageTimestamp":"{at}","labelIds":["{labels}"]}}"#
        )
    }

    async fn check(message_id: &str, thread: &[String], status: u16) -> (Verdict, String) {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::open(temp.path().join("data.db")).unwrap();
        store
            .with_conn(|c| {
                c.execute(
                    "INSERT INTO gmail_accounts (id, connectionId, email, entityId, active, createdAt) \
                     VALUES ('account', 'connection', 'owner@example.com', 'entity', 1, 0)",
                    [],
                )
            })
            .unwrap();
        let inbound = Email {
            message_id: message_id.into(),
            thread_id: Some("thread".into()),
            from: "sender@example.com".into(),
            to: String::new(),
            cc: String::new(),
            attachments: Vec::new(),
            subject: "S".into(),
            body: "Body".into(),
            date: "1714000000000".into(), // 2024-04-24T23:06:40Z
            account_entity_id: Some("entity".into()),
            platform: "gmail".into(),
            kind: "dm".into(),
        };
        store.upsert_email(&inbound).unwrap();
        let id = store
            .log_action(message_id, Some("thread"), &inbound.from, "S", Some("Body"), Some("Draft"), ActionStatus::Pending)
            .unwrap();
        let action = store.get_action_with_email(&id).unwrap().unwrap();
        let body = format!(r#"{{"successful":true,"data":{{"messages":[{}]}}}}"#, thread.join(","));
        let verdict = retire_if_owner_replied(&store, &gmail(status, body).await, "entity", &action).await;
        (verdict, store.get_action_with_email(&id).unwrap().unwrap().action.status)
    }

    const LATER: &str = "2024-04-25T10:00:00Z";

    #[tokio::test]
    async fn a_sent_owner_reply_retires_the_card() {
        let reply = message("m2", "Owner <owner@example.com>", LATER, "SENT");
        let (verdict, status) = check("inbound", &[reply], 200).await;
        assert_eq!(
            verdict,
            Verdict::Retired("You already replied on this thread at 2024-04-25 10:00 UTC; draft retired, not sent".into())
        );
        assert_eq!(status, "superseded");
    }

    /// Every reply card has a draft of its own in the thread, from the owner's
    /// address and newer than the mail. Counting it would stop every send.
    #[tokio::test]
    async fn the_cards_own_draft_is_not_an_owner_reply() {
        let draft = message("m2", "Owner <owner@example.com>", LATER, "DRAFT");
        let (verdict, status) = check("inbound", &[draft], 200).await;
        assert_eq!((verdict, status.as_str()), (Verdict::Send, "pending"));
    }

    #[tokio::test]
    async fn an_email_the_owner_asked_for_is_sent_after_their_own_reply() {
        let reply = message("m2", "owner@example.com", LATER, "SENT");
        let (verdict, status) = check("compose:d1", &[reply], 200).await;
        assert_eq!((verdict, status.as_str()), (Verdict::Send, "pending"));
    }

    #[tokio::test]
    async fn older_owner_mail_other_senders_and_a_failed_read_do_not_stop_the_send() {
        let older = message("m0", "owner@example.com", "2024-04-20T10:00:00Z", "SENT");
        let other = message("m2", "sender@example.com", LATER, "INBOX");
        assert_eq!(check("inbound", &[older, other], 200).await.0, Verdict::Send);
        let reply = message("m2", "owner@example.com", LATER, "SENT");
        assert_eq!(check("inbound", &[reply], 500).await.0, Verdict::Send);
    }
}
