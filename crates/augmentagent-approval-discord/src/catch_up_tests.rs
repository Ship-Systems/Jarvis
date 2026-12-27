use super::*;
use mockito::Matcher;
use serde_json::{json, Value};
use serenity::all::{ChannelId, UserId};

const OWNER: u64 = 111;
const QUERY: u64 = 222;
const THREAD: u64 = 333;
const GUILD: u64 = 444;
const DM: u64 = 555;

fn message(id: u64, channel: u64, author: u64, text: &str) -> Value {
    json!({"id": id.to_string(), "channel_id": channel.to_string(), "content": text,
        "author": {"id": author.to_string(), "username": "someone", "discriminator": "0001", "avatar": null, "bot": author != OWNER},
        "timestamp": "2026-12-27T12:00:00.000000+00:00", "edited_timestamp": null, "tts": false,
        "mention_everyone": false, "mentions": [], "mention_roles": [], "attachments": [], "embeds": [],
        "pinned": false, "type": 0})
}

fn guild_channel(id: u64, parent: Option<u64>, kind: u8) -> Value {
    json!({"id": id.to_string(), "guild_id": GUILD.to_string(), "name": "c", "type": kind,
        "position": 0, "permission_overwrites": [], "parent_id": parent.map(|p| p.to_string())})
}

async fn get(server: &mut mockito::Server, path: &str, body: Value) -> mockito::Mock {
    server.mock("GET", Matcher::Regex(format!("{path}$")))
        .match_query(Matcher::Any)
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(body.to_string())
        .create_async().await
}

fn http(server: &mockito::Server) -> serenity::http::Http {
    serenity::http::HttpBuilder::new("test-token").proxy(server.url()).ratelimiter_disabled(true).build()
}

#[tokio::test]
async fn owner_messages_in_the_channel_its_threads_and_the_dm_are_found_oldest_first() {
    let mut server = mockito::Server::new_async().await;
    let _dm = server.mock("POST", Matcher::Regex("/users/@me/channels$".into()))
        .with_status(200).with_header("content-type", "application/json")
        .with_body(json!({"id": DM.to_string(), "type": 1, "last_message_id": null,
            "recipients": [{"id": OWNER.to_string(), "username": "someone", "discriminator": "0001", "avatar": null}]}).to_string())
        .create_async().await;
    let _channel = get(&mut server, &format!("/channels/{QUERY}"), guild_channel(QUERY, None, 0)).await;
    let _threads = get(&mut server, &format!("/guilds/{GUILD}/threads/active"), json!({
        "threads": [guild_channel(THREAD, Some(QUERY), 11), guild_channel(999, Some(888), 11)], "members": []})).await;
    let _q = get(&mut server, &format!("/channels/{QUERY}/messages"), json!([
        message(9_004, QUERY, OWNER, "newer"), message(9_002, QUERY, 77, "bot post"), message(9_001, QUERY, OWNER, "older")])).await;
    let _t = get(&mut server, &format!("/channels/{THREAD}/messages"), json!([message(9_003, THREAD, OWNER, "in a thread")])).await;
    let _d = get(&mut server, &format!("/channels/{DM}/messages"), json!([message(9_005, DM, OWNER, "in the dm")])).await;
    // Any request for the unrelated thread 999 would fail the whole lookup.

    let found = missed_messages(&http(&server), UserId::new(OWNER), &[ChannelId::new(QUERY)], 1_800_000_000_000, |_| false)
        .await.unwrap();
    let got: Vec<_> = found.iter().map(|m| (m.id.get(), m.content.as_str(), m.guild_id.map(|g| g.get()))).collect();
    // REST messages carry no guild_id; without it a channel message would be
    // handled as a DM.
    assert_eq!(got, [(9_001, "older", Some(GUILD)), (9_003, "in a thread", Some(GUILD)),
        (9_004, "newer", Some(GUILD)), (9_005, "in the dm", None)]);
}

#[tokio::test]
async fn a_message_already_taken_is_not_replayed() {
    let mut server = mockito::Server::new_async().await;
    let _dm = server.mock("POST", Matcher::Regex("/users/@me/channels$".into())).with_status(403).with_body("{}").create_async().await;
    let _channel = get(&mut server, &format!("/channels/{QUERY}"), guild_channel(QUERY, None, 0)).await;
    let _threads = get(&mut server, &format!("/guilds/{GUILD}/threads/active"), json!({"threads": [], "members": []})).await;
    let _q = get(&mut server, &format!("/channels/{QUERY}/messages"), json!([
        message(9_002, QUERY, OWNER, "missed"), message(9_001, QUERY, OWNER, "answered")])).await;
    // An owner with closed DMs still gets the channel's messages.
    let found = missed_messages(&http(&server), UserId::new(OWNER), &[ChannelId::new(QUERY)], 1_800_000_000_000, |id| id == 9_001)
        .await.unwrap();
    assert_eq!(found.iter().map(|m| m.id.get()).collect::<Vec<_>>(), [9_002]);
}

#[tokio::test]
async fn an_unreachable_channel_is_an_error_so_the_caller_retries() {
    let mut server = mockito::Server::new_async().await;
    let _all = server.mock("GET", Matcher::Any).with_status(500).with_body("{}").create_async().await;
    let _dm = server.mock("POST", Matcher::Any).with_status(500).with_body("{}").create_async().await;
    assert!(missed_messages(&http(&server), UserId::new(OWNER), &[ChannelId::new(QUERY)], 1_800_000_000_000, |_| false).await.is_err());
}

#[test]
fn the_look_back_starts_at_the_given_time() {
    // Discord's documented example: 175928847299117063 is 2016-04-30T11:18:25.796Z.
    assert_eq!(snowflake_at(1_462_015_105_796), 175_928_847_298_985_984);
}
