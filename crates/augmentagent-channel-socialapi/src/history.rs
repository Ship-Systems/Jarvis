//! #3273 — both sides of a DM thread, stored.
//!
//! The DM poll only ever stored the inbound message it drafted a reply to.
//! The owner's own messages were kept as reply evidence (an id and a time),
//! and an inbound message the owner had already answered was never stored at
//! all, so the agent could not read what had been said in a thread.
//!
//! [`store_thread`] stores every message of a fetched thread that is not
//! already stored: the owner's as a row sent by `me`, the other party's in
//! the shape the DM handler writes. These are history rows. They are never
//! emitted as work, and they are marked digest-only so no sweep prompts the
//! owner about them. The one exception is the fresh unanswered tail, which
//! belongs to the live poll: it is left for the handler to store and draft.
//!
//! [`backfill_dms`] walks every conversation and every page of its messages
//! through the same function. It saves the conversation-list cursor after
//! each page, so an interrupted run continues where it stopped.

use std::time::Duration;

use augmentagent_store::conversation_context::parse_source_timestamp_ms;
use augmentagent_store::{Email, Store, TriageResult};

use crate::client::SocialApiClient;
use crate::inbound::{body_with_media, platform_label, unanswered_incoming_tail, within_horizon, SocialApiDmPayload};
use crate::types::{Conversation, DmMessage};
use crate::PLATFORM;

/// How many rows one call stored, by direction.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Stored {
    pub owner: usize,
    pub inbound: usize,
}

/// The owner's own message as a stored row: sent by `me`, in the same
/// conversation and account as the other party's rows. The subject names
/// the other party and, when known, their handle, which is where the
/// message index reads the counterpart of an owner row from.
pub fn owner_email(conv: &Conversation, msg: &DmMessage) -> Email {
    let label = platform_label(&conv.platform);
    let network = label.as_deref().map(|l| format!("{l} ")).unwrap_or_default();
    let id = conv.participant_id.trim();
    let name = match conv.participant_name.trim() {
        "" => id,
        name => name,
    };
    let subject = if conv.is_group == Some(true) {
        format!("[{network}group DM sent]")
    } else if name.is_empty() {
        format!("[{network}DM sent]")
    } else if id.is_empty() {
        format!("[{network}DM to {name}]")
    } else if conv.platform.trim().is_empty() {
        format!("[{network}DM to {name} <socialapi:{id}>]")
    } else {
        format!("[{network}DM to {name} <socialapi:{}:{id}>]", conv.platform.trim())
    };
    Email {
        attachments: Vec::new(),
        to: String::new(),
        cc: String::new(),
        message_id: msg.id.clone(),
        thread_id: Some(conv.id.clone()),
        from: "me".to_string(),
        subject,
        body: body_with_media(msg.text.clone(), msg.attachment_url.as_deref()),
        date: msg.created_at.clone(),
        account_entity_id: Some(conv.account_id.clone()),
        platform: PLATFORM.to_string(),
        kind: augmentagent_channel_core::trigger::kind::DM.to_string(),
    }
}

/// Store the messages of `conv` (newest first, as the provider lists them)
/// that are not stored yet.
///
/// Skipped: a message with no id, a message whose direction the provider
/// did not state, a message already stored (the handler's row keeps its
/// triage result), and the fresh unanswered tail, which the live poll
/// stores and drafts.
pub fn store_thread(
    store: &Store,
    conv: &Conversation,
    msgs: &[DmMessage],
    now: chrono::DateTime<chrono::Utc>,
) -> anyhow::Result<Stored> {
    store_page(store, conv, msgs, now, true)
}

/// [`store_thread`] for one page of a thread. Only the newest page has the
/// thread's tail; the leading inbound messages of an older page are history.
fn store_page(
    store: &Store,
    conv: &Conversation,
    msgs: &[DmMessage],
    now: chrono::DateTime<chrono::Utc>,
    newest_page: bool,
) -> anyhow::Result<Stored> {
    let tail = if newest_page { unanswered_incoming_tail(msgs).len() } else { 0 };
    let mut stored = Stored::default();
    for (position, msg) in msgs.iter().enumerate() {
        if msg.id.is_empty() || conv.id.is_empty() {
            continue;
        }
        let email = if msg.is_outgoing() {
            owner_email(conv, msg)
        } else if msg.is_incoming() {
            // The live poll stores and drafts the fresh unanswered tail.
            if position < tail && within_horizon(&msg.created_at, now) {
                continue;
            }
            SocialApiDmPayload::new(conv, msg).into_email()
        } else {
            continue;
        };
        if store.email_exists(&msg.id)? {
            continue;
        }
        let at_ms = parse_source_timestamp_ms(&msg.created_at).unwrap_or_else(|| now.timestamp_millis());
        store.upsert_email_backfill(&email, at_ms)?;
        // History: listed in the digest roll-up, never a prompt to the owner.
        store.mark_email_processed(&msg.id, TriageResult::DigestOnly)?;
        if msg.is_outgoing() {
            stored.owner += 1;
        } else {
            stored.inbound += 1;
        }
    }
    Ok(stored)
}

#[derive(Debug, Clone, Default)]
pub struct BackfillOptions {
    /// Limit the run to one SocialAPI.ai account; `None` reads the whole inbox.
    pub account_id: Option<String>,
    /// Stop after this many conversation pages (the run can be continued).
    pub max_pages: Option<usize>,
    /// Pause between provider requests, to stay under its rate limit.
    pub pause: Duration,
    /// Ignore a saved position and start from the newest conversation.
    pub restart: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BackfillReport {
    pub conversations: usize,
    pub stored: Stored,
    /// False when the run stopped at `max_pages` with conversations left.
    pub complete: bool,
}

fn cursor_key(account_id: Option<&str>) -> String {
    format!("socialapi_dm_backfill_cursor:{}", account_id.unwrap_or("all"))
}

/// Store both sides of every DM conversation. Resumable: see the module docs.
///
/// A conversation whose messages cannot be read is logged and skipped. A
/// failed conversation-list page ends the run with its position saved.
pub async fn backfill_dms(
    client: &SocialApiClient,
    store: &Store,
    opts: &BackfillOptions,
) -> anyhow::Result<BackfillReport> {
    let key = cursor_key(opts.account_id.as_deref());
    let mut cursor = if opts.restart {
        None
    } else {
        store.get_config(&key)?.filter(|c| !c.trim().is_empty())
    };
    let mut report = BackfillReport::default();
    let mut pages = 0;
    loop {
        if opts.max_pages.is_some_and(|max| pages >= max) {
            return Ok(report);
        }
        let page = client
            .list_conversations_page(opts.account_id.as_deref(), cursor.as_deref())
            .await?;
        tokio::time::sleep(opts.pause).await;
        for conv in page.items.iter().filter(|c| !c.id.is_empty()) {
            match backfill_conversation(client, store, conv, opts.pause).await {
                Ok(stored) => {
                    report.conversations += 1;
                    report.stored.owner += stored.owner;
                    report.stored.inbound += stored.inbound;
                }
                Err(e) => tracing::warn!(conversation = %conv.id, "socialapi dm backfill: skipping conversation: {e}"),
            }
        }
        pages += 1;
        cursor = page.next_cursor;
        store.set_config(&key, cursor.as_deref().unwrap_or(""))?;
        if cursor.is_none() {
            report.complete = true;
            return Ok(report);
        }
    }
}

async fn backfill_conversation(
    client: &SocialApiClient,
    store: &Store,
    conv: &Conversation,
    pause: Duration,
) -> anyhow::Result<Stored> {
    let mut stored = Stored::default();
    let mut cursor: Option<String> = None;
    let mut newest_page = true;
    loop {
        let page = client.list_messages_page(&conv.id, cursor.as_deref()).await?;
        tokio::time::sleep(pause).await;
        let added = store_page(store, conv, &page.items, chrono::Utc::now(), newest_page)?;
        stored.owner += added.owner;
        stored.inbound += added.inbound;
        newest_page = false;
        cursor = page.next_cursor;
        if cursor.is_none() {
            return Ok(stored);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::SocialApiAuth;
    use wiremock::matchers::{method, path, query_param, query_param_is_missing};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn tmp_store() -> (Store, tempfile::NamedTempFile) {
        let file = tempfile::NamedTempFile::new().unwrap();
        (Store::open(file.path()).unwrap(), file)
    }

    fn ago(hours: i64) -> String {
        (chrono::Utc::now() - chrono::Duration::hours(hours)).to_rfc3339()
    }

    fn conv(id: &str) -> Conversation {
        serde_json::from_value(serde_json::json!({
            "id": id, "account_id": "acc_1", "platform": "instagram",
            "participant_id": "900", "participant_name": "jane_ig"
        }))
        .unwrap()
    }

    fn msg(id: &str, direction: &str, hours_ago: i64) -> DmMessage {
        let sender = if direction == "incoming" { "900" } else { "1" };
        serde_json::from_value(serde_json::json!({
            "id": id, "direction": direction, "sender_id": sender, "sender_name": "",
            "text": format!("text of {id}"), "created_at": ago(hours_ago)
        }))
        .unwrap()
    }

    /// (fromEmail, subject, threadId, accountEntityId, triageResult, body)
    type Row = (String, String, Option<String>, Option<String>, Option<String>, String);

    fn row(store: &Store, id: &str) -> Option<Row> {
        use augmentagent_store::rusqlite::OptionalExtension;
        store
            .with_conn(|c| {
                c.query_row(
                    "SELECT fromEmail, subject, threadId, accountEntityId, triageResult, body FROM emails WHERE messageId = ?1",
                    [id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)),
                )
                .optional()
            })
            .unwrap()
    }

    #[test]
    fn a_thread_is_stored_in_both_directions_and_the_fresh_tail_is_left_to_the_poll() {
        let (store, _f) = tmp_store();
        let now = chrono::Utc::now();
        let thread = [msg("m4", "incoming", 1), msg("m3", "outgoing", 2), msg("m2", "incoming", 3), msg("m1", "outgoing", 4)];
        let stored = store_thread(&store, &conv("conv_1"), &thread, now).unwrap();
        assert_eq!(stored, Stored { owner: 2, inbound: 1 });

        let (from, subject, thread_id, account, triage, body) = row(&store, "m3").expect("owner row");
        assert_eq!(from, "me");
        assert_eq!(subject, "[Instagram DM to jane_ig <socialapi:instagram:900>]");
        assert_eq!(thread_id.as_deref(), Some("conv_1"));
        assert_eq!(account.as_deref(), Some("acc_1"));
        assert_eq!(triage.as_deref(), Some("digest_only"));
        assert_eq!(body, "text of m3");

        let (from, subject, _, account, triage, _) = row(&store, "m2").expect("answered inbound row");
        assert_eq!(from, "jane_ig <socialapi:instagram:900>");
        assert_eq!(subject, "[Instagram DM from jane_ig]");
        assert_eq!(account.as_deref(), Some("acc_1"));
        assert_eq!(triage.as_deref(), Some("digest_only"));

        // The newest message is unanswered and fresh: the poll drafts it.
        assert!(row(&store, "m4").is_none());
        // Nothing is stored twice.
        assert_eq!(store_thread(&store, &conv("conv_1"), &thread, now).unwrap(), Stored::default());
    }

    #[test]
    fn an_old_unanswered_message_is_history_and_unusable_messages_are_skipped() {
        let (store, _f) = tmp_store();
        let mut unstated = msg("m2", "", 24 * 40);
        unstated.direction = String::new();
        let thread = [msg("m3", "incoming", 24 * 30), unstated, msg("", "outgoing", 24 * 50)];
        let stored = store_thread(&store, &conv("conv_1"), &thread, chrono::Utc::now()).unwrap();
        assert_eq!(stored, Stored { owner: 0, inbound: 1 });
        assert!(row(&store, "m3").is_some());
        assert!(row(&store, "m2").is_none(), "a message with no stated direction is not attributed");
    }

    #[test]
    fn a_row_the_handler_already_wrote_is_left_as_it_is() {
        let (store, _f) = tmp_store();
        let handled = SocialApiDmPayload::new(&conv("conv_1"), &msg("m2", "incoming", 3)).into_email();
        store.upsert_email(&handled).unwrap();
        store.mark_email_processed("m2", TriageResult::Reply).unwrap();
        let thread = [msg("m3", "outgoing", 2), msg("m2", "incoming", 3)];
        let stored = store_thread(&store, &conv("conv_1"), &thread, chrono::Utc::now()).unwrap();
        assert_eq!(stored, Stored { owner: 1, inbound: 0 });
        assert_eq!(row(&store, "m2").unwrap().4.as_deref(), Some("reply"));
    }

    #[test]
    fn an_owner_row_names_what_it_can_about_the_other_party() {
        let mut c = conv("conv_1");
        let m = msg("m1", "outgoing", 2);
        c.participant_name = String::new();
        assert_eq!(owner_email(&c, &m).subject, "[Instagram DM to 900 <socialapi:instagram:900>]");
        c.participant_id = String::new();
        assert_eq!(owner_email(&c, &m).subject, "[Instagram DM sent]");
        c.participant_name = "jane_ig".into();
        assert_eq!(owner_email(&c, &m).subject, "[Instagram DM to jane_ig]");
        // A group thread has no single counterpart.
        let mut group = conv("conv_2");
        group.is_group = Some(true);
        assert_eq!(owner_email(&group, &m).subject, "[Instagram group DM sent]");
    }

    async fn mount(server: &MockServer, route: &str, cursor: Option<&str>, body: serde_json::Value, times: u64) {
        let mock = Mock::given(method("GET")).and(path(route));
        let mock = match cursor {
            Some(cursor) => mock.and(query_param("cursor", cursor)),
            None => mock.and(query_param_is_missing("cursor")),
        };
        mock.respond_with(ResponseTemplate::new(200).set_body_json(body)).expect(times).mount(server).await;
    }

    fn wire(id: &str, direction: &str, hours_ago: i64) -> serde_json::Value {
        serde_json::to_value(msg(id, direction, hours_ago)).unwrap()
    }

    fn wire_conv(id: &str) -> serde_json::Value {
        serde_json::json!({"id": id, "account_id": "acc_1", "platform": "instagram",
            "participant_id": "900", "participant_name": "jane_ig"})
    }

    /// Every conversation page and every message page is read, and a run
    /// stopped part-way continues from the page it had not finished.
    #[tokio::test]
    async fn a_backfill_reads_every_page_and_continues_where_it_stopped() {
        let (store, _f) = tmp_store();
        let server = MockServer::start().await;
        let more = |cursor: &str| serde_json::json!({"has_more": true, "next_cursor": cursor});
        // Conversation page 1 is read once across both runs.
        mount(&server, "/inbox/conversations", None,
            serde_json::json!({"data": [wire_conv("c1")], "pagination": more("p2")}), 1).await;
        mount(&server, "/inbox/conversations", Some("p2"),
            serde_json::json!({"data": [wire_conv("c2")]}), 1).await;
        mount(&server, "/inbox/conversations/c1/messages", None,
            serde_json::json!({"data": [wire("a3", "outgoing", 100)], "pagination": more("older")}), 1).await;
        mount(&server, "/inbox/conversations/c1/messages", Some("older"),
            serde_json::json!({"data": [wire("a2", "incoming", 200), wire("a1", "outgoing", 300)]}), 1).await;
        mount(&server, "/inbox/conversations/c2/messages", None,
            serde_json::json!({"data": [wire("b1", "outgoing", 400)]}), 1).await;
        let client = SocialApiClient::with_base_url(SocialApiAuth::new("sk_test"), server.uri());

        let first = backfill_dms(&client, &store, &BackfillOptions { max_pages: Some(1), ..Default::default() }).await.unwrap();
        assert_eq!(first, BackfillReport { conversations: 1, stored: Stored { owner: 2, inbound: 1 }, complete: false });
        assert!(row(&store, "a1").is_some() && row(&store, "a2").is_some() && row(&store, "a3").is_some());
        assert!(row(&store, "b1").is_none());

        let second = backfill_dms(&client, &store, &BackfillOptions::default()).await.unwrap();
        assert_eq!(second, BackfillReport { conversations: 1, stored: Stored { owner: 1, inbound: 0 }, complete: true });
        assert_eq!(row(&store, "b1").unwrap().0, "me");
    }

    /// A conversation whose messages cannot be read is skipped, not fatal.
    #[tokio::test]
    async fn a_backfill_skips_a_conversation_it_cannot_read() {
        let (store, _f) = tmp_store();
        let server = MockServer::start().await;
        mount(&server, "/inbox/conversations", None,
            serde_json::json!({"data": [wire_conv("bad"), wire_conv("c2")]}), 1).await;
        Mock::given(method("GET")).and(path("/inbox/conversations/bad/messages"))
            .respond_with(ResponseTemplate::new(500)).mount(&server).await;
        mount(&server, "/inbox/conversations/c2/messages", None,
            serde_json::json!({"data": [wire("b1", "outgoing", 400)]}), 1).await;
        let client = SocialApiClient::with_base_url(SocialApiAuth::new("sk_test"), server.uri());
        let report = backfill_dms(&client, &store, &BackfillOptions::default()).await.unwrap();
        assert_eq!(report, BackfillReport { conversations: 1, stored: Stored { owner: 1, inbound: 0 }, complete: true });
    }
}
