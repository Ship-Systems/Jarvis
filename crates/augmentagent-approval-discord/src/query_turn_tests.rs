//! #390 — messages sent in quick succession get one reply that covers them all.
use super::*;
use mockito::Matcher;
use serde_json::{json, Value};
use std::sync::Mutex;

const OWNER: u64 = 111;
const BOT: u64 = 99;
const CHAT: u64 = 222;

/// Records each turn; the first can be held open.
#[derive(Default)]
struct Recorder {
    turns: Mutex<Vec<(String, String, String)>>,
    hold_first: Option<Arc<tokio::sync::Notify>>,
}

#[async_trait::async_trait]
impl crate::QueryHandler for Recorder {
    async fn answer(&self, _: &crate::AuditCtx, _: &str) -> anyhow::Result<String> {
        unreachable!("turns go through answer_turn")
    }
    async fn answer_turn(&self, audit: &crate::AuditCtx, history: &str, current: &str) -> anyhow::Result<String> {
        let count = {
            let mut turns = self.turns.lock().unwrap();
            turns.push((audit.session_id.clone(), history.into(), current.into()));
            turns.len()
        };
        if let (1, Some(hold)) = (count, &self.hold_first) {
            hold.notified().await;
        }
        assert!(!current.contains("panic"), "a turn that dies");
        Ok(format!("reply {count}"))
    }
}

fn raw(id: u64, author: u64, text: &str) -> Value {
    json!({"id": id.to_string(), "channel_id": CHAT.to_string(), "content": text,
        "author": {"id": author.to_string(), "username": "someone", "discriminator": "0001", "avatar": null, "bot": author != OWNER},
        "timestamp": chrono::Utc::now().to_rfc3339(), "edited_timestamp": null, "tts": false,
        "mention_everyone": false, "mentions": [], "mention_roles": [], "attachments": [], "embeds": [],
        "pinned": false, "type": 0})
}

fn query(id: u64, text: &str, released: bool) -> QueryMessage {
    QueryMessage {
        message: serde_json::from_value(raw(id, OWNER, text)).unwrap(),
        user_text: text.into(),
        images: vec![], text_files: vec![], docs: vec![], compute_files: vec![], rejected: vec![],
        relay: None, yolo_thread: false, full_mode: false, released,
    }
}

fn state(handler: Arc<Recorder>, store: Option<Arc<augmentagent_store::Store>>) -> Arc<BrokerState> {
    let state = BrokerState::new(ChannelId::new(1), Some(ChannelId::new(CHAT)), Some(UserId::new(OWNER)),
        Some(handler), None, None, store, None, None, None, None, false);
    state.bot_user_id.set(UserId::new(BOT)).unwrap();
    Arc::new(state)
}

/// A Discord that serves `history` (newest first) and expects one reply to
/// each of `answered`.
async fn discord(history: Value, answered: &[u64]) -> (mockito::ServerGuard, Vec<mockito::Mock>, Arc<Http>) {
    let mut server = mockito::Server::new_async().await;
    let path = Matcher::Regex(format!("/channels/{CHAT}/messages"));
    server.mock("GET", path.clone()).with_header("content-type", "application/json")
        .with_body(history.to_string()).create_async().await;
    server.mock("POST", Matcher::Regex(format!("/channels/{CHAT}/typing$"))).with_status(204).create_async().await;
    let mut replies = Vec::new();
    for id in answered {
        replies.push(server.mock("POST", path.clone())
            .match_body(Matcher::PartialJson(json!({"message_reference": {"message_id": id.to_string()}})))
            .with_header("content-type", "application/json")
            .with_body(raw(9_000 + id, BOT, "reply").to_string())
            .expect(1).create_async().await);
    }
    let http = serenity::http::HttpBuilder::new("test-token").proxy(server.url()).ratelimiter_disabled(true).build();
    (server, replies, Arc::new(http))
}

#[tokio::test]
async fn three_rapid_messages_get_one_reply_that_covers_all_three() {
    let handler = Arc::new(Recorder::default());
    let state = state(Arc::clone(&handler), None);
    let history = json!([raw(3, OWNER, "three"), raw(2, OWNER, "two"), raw(1, OWNER, "one"), raw(0x10, BOT, "before")]);
    let (_server, replies, http) = discord(history, &[3]).await;
    assert_eq!(state.turn_queue.push(CHAT, 1, query(1, "one", false)), Push::Start);
    assert_eq!(state.turn_queue.push(CHAT, 2, query(2, "two", false)), Push::Queued);
    assert_eq!(state.turn_queue.push(CHAT, 3, query(3, "three", false)), Push::Queued);
    answer_conversation(Arc::clone(&state), http, ChannelId::new(CHAT)).await;
    let turns = handler.turns.lock().unwrap().clone();
    assert_eq!(turns.len(), 1, "{turns:?}");
    assert_eq!(turns[0].0, format!("{CHAT}:3"), "the turn and its reply belong to the last message");
    assert_eq!(turns[0].2, "one\ntwo\nthree");
    assert!(turns[0].1.contains("before") && !turns[0].1.contains("two"), "asked once, not also as history: {}", turns[0].1);
    for reply in replies { reply.assert_async().await; }
}

#[tokio::test]
async fn messages_sent_during_a_turn_share_one_follow_up_and_a_dead_turn_does_not_block_it() {
    let hold = Arc::new(tokio::sync::Notify::new());
    let handler = Arc::new(Recorder { hold_first: Some(Arc::clone(&hold)), ..Default::default() });
    let state = state(Arc::clone(&handler), None);
    let (_server, replies, http) = discord(json!([]), &[3]).await;
    state.turn_queue.push(CHAT, 1, query(1, "panic", false));
    let worker = tokio::spawn(answer_conversation(Arc::clone(&state), http, ChannelId::new(CHAT)));
    while handler.turns.lock().unwrap().is_empty() {
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert_eq!(state.turn_queue.push(CHAT, 2, query(2, "two", false)), Push::Queued);
    assert_eq!(state.turn_queue.push(CHAT, 3, query(3, "three", false)), Push::Queued);
    tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
    assert_eq!(handler.turns.lock().unwrap().len(), 1, "one turn at a time");
    hold.notify_one();
    worker.await.unwrap();
    let turns = handler.turns.lock().unwrap().clone();
    assert_eq!(turns.iter().map(|t| t.2.as_str()).collect::<Vec<_>>(), ["panic", "two\nthree"]);
    for reply in replies { reply.assert_async().await; }
}

#[test]
fn a_waiting_message_is_answered_by_exactly_one_process() {
    let dir = tempfile::tempdir().unwrap();
    let store = augmentagent_store::Store::open(dir.path().join("t.db")).unwrap();
    // Stopping: left untaken, so the next process finds it.
    assert!(!answers_waiting_message(Some(&store), 5, CHAT, true, false));
    assert!(!store.discord_message_taken(5).unwrap());
    // Running: taken when its turn starts, and by nobody after that.
    assert!(answers_waiting_message(Some(&store), 5, CHAT, true, true));
    assert!(store.discord_message_taken(5).unwrap());
    assert!(!answers_waiting_message(Some(&store), 5, CHAT, true, true));
    // Its receipt could not be given back: nobody else will find it.
    assert!(answers_waiting_message(Some(&store), 6, CHAT, false, false));
    assert!(answers_waiting_message(None, 7, CHAT, true, false));
}

#[test]
fn a_reply_posted_after_the_batch_was_sent_is_context_but_later_questions_are_not() {
    let batch = [20, 30];
    assert!(is_earlier_context("user", 10, &batch));
    assert!(is_earlier_context("assistant", 40, &batch));
    assert!(!is_earlier_context("user", 20, &batch));
    assert!(!is_earlier_context("user", 40, &batch));
}
