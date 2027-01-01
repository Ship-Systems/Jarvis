//! #390 — messages sent in quick succession are one request: one turn runs per
//! conversation, and what arrives meanwhile becomes a single follow-up turn.
use augmentagent_approval_discord::turn_queue::{Push, TurnQueue, MAX_WAIT, QUIET};
use std::time::Duration;

const CHAT: u64 = 7;

#[tokio::test(start_paused = true)]
async fn three_rapid_messages_are_one_turn_in_the_order_they_were_sent() {
    let queue = TurnQueue::default();
    // The gateway may hand messages over out of order; IDs carry the order.
    assert_eq!(queue.push(CHAT, 2, "b"), Push::Start);
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(queue.push(CHAT, 1, "a"), Push::Queued);
    assert_eq!(queue.push(CHAT, 3, "c"), Push::Queued);
    assert_eq!(queue.next(CHAT).await, Some(vec!["a", "b", "c"]));
    assert_eq!(queue.next(CHAT).await, None);
}

#[tokio::test(start_paused = true)]
async fn sequential_messages_are_two_turns() {
    let queue = TurnQueue::default();
    assert_eq!(queue.push(CHAT, 1, "a"), Push::Start);
    assert_eq!(queue.next(CHAT).await, Some(vec!["a"]));
    assert_eq!(queue.next(CHAT).await, None, "the worker ends when nothing waits");
    assert_eq!(queue.push(CHAT, 2, "b"), Push::Start, "the next message starts a new worker");
    assert_eq!(queue.next(CHAT).await, Some(vec!["b"]));
}

#[tokio::test(start_paused = true)]
async fn everything_sent_during_a_turn_is_one_follow_up_without_a_further_wait() {
    let queue = TurnQueue::default();
    queue.push(CHAT, 1, "a");
    queue.next(CHAT).await;
    assert_eq!(queue.push(CHAT, 2, "b"), Push::Queued);
    tokio::time::sleep(Duration::from_secs(20)).await;
    assert_eq!(queue.push(CHAT, 3, "c"), Push::Queued);
    tokio::time::sleep(Duration::from_secs(20)).await;
    let start = tokio::time::Instant::now();
    assert_eq!(queue.next(CHAT).await, Some(vec!["b", "c"]));
    assert_eq!(start.elapsed(), Duration::ZERO);
}

#[tokio::test(start_paused = true)]
async fn a_single_message_waits_only_the_quiet_time() {
    let queue = TurnQueue::default();
    queue.push(CHAT, 1, "a");
    let start = tokio::time::Instant::now();
    queue.next(CHAT).await;
    assert!(start.elapsed() <= QUIET + Duration::from_millis(5), "{:?}", start.elapsed());
}

#[tokio::test(start_paused = true)]
async fn steady_typing_cannot_hold_a_turn_back_for_ever() {
    let queue = std::sync::Arc::new(TurnQueue::default());
    queue.push(CHAT, 1, 1);
    let typing = tokio::spawn({
        let queue = queue.clone();
        async move {
            for id in 2..100 {
                tokio::time::sleep(QUIET / 2).await;
                queue.push(CHAT, id, id);
            }
        }
    });
    let start = tokio::time::Instant::now();
    assert!(queue.next(CHAT).await.unwrap().len() > 1);
    assert!(start.elapsed() <= MAX_WAIT + QUIET, "{:?}", start.elapsed());
    typing.abort();
}

#[tokio::test(start_paused = true)]
async fn conversations_do_not_wait_for_each_other() {
    let queue = TurnQueue::default();
    queue.push(CHAT, 1, "a");
    queue.next(CHAT).await;
    assert_eq!(queue.push(8, 2, "b"), Push::Start);
    assert_eq!(queue.next(8).await, Some(vec!["b"]));
}

#[tokio::test(start_paused = true)]
async fn a_message_read_back_while_it_waits_is_not_queued_twice() {
    let queue = TurnQueue::default();
    queue.push(CHAT, 1, "a");
    assert!(queue.is_waiting(CHAT, 1));
    assert_eq!(queue.push(CHAT, 1, "a"), Push::Duplicate);
    assert_eq!(queue.next(CHAT).await, Some(vec!["a"]));
    assert!(!queue.is_waiting(CHAT, 1));
}
