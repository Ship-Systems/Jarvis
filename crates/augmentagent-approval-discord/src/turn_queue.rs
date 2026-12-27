//! One query turn at a time per conversation (#390).
//!
//! Messages sent in quick succession are one thought. The first one starts a
//! worker, which waits a moment for the rest and answers them together. What
//! arrives while a turn runs waits here and becomes one follow-up turn; a
//! running turn is never cancelled, because it may be half-way through a
//! change.
//!
//! The queue is memory only. The message handler gives a waiting message's
//! receipt back (`Store::discord_release_message`) and takes it again when its
//! turn starts, so a process that dies first leaves it for the next one, which
//! finds it (see `catch_up`).
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

use tokio::time::Instant;

/// A turn starts once nothing new has arrived for this long.
pub const QUIET: Duration = Duration::from_millis(1200);
/// It starts after this long even if messages keep arriving.
pub const MAX_WAIT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Push {
    /// Nothing was running: the caller starts a worker that calls
    /// [`TurnQueue::next`] until it returns `None`.
    Start,
    /// The running worker will answer it.
    Queued,
    /// It is already waiting.
    Duplicate,
}

struct Conversation<T> {
    waiting: Vec<(u64, T)>,
    first: Instant,
    last: Instant,
}

/// Waiting messages per conversation. An entry exists while a worker runs.
pub struct TurnQueue<T> {
    conversations: Mutex<HashMap<u64, Conversation<T>>>,
}

impl<T> Default for TurnQueue<T> {
    fn default() -> Self {
        Self { conversations: Mutex::new(HashMap::new()) }
    }
}

impl<T> TurnQueue<T> {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<u64, Conversation<T>>> {
        self.conversations.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub fn push(&self, conversation: u64, id: u64, item: T) -> Push {
        let now = Instant::now();
        let mut all = self.lock();
        let Some(entry) = all.get_mut(&conversation) else {
            all.insert(conversation, Conversation { waiting: vec![(id, item)], first: now, last: now });
            return Push::Start;
        };
        if entry.waiting.iter().any(|(waiting, _)| *waiting == id) {
            return Push::Duplicate;
        }
        if entry.waiting.is_empty() {
            entry.first = now;
        }
        entry.last = now;
        entry.waiting.push((id, item));
        Push::Queued
    }

    pub fn is_waiting(&self, conversation: u64, id: u64) -> bool {
        self.lock()
            .get(&conversation)
            .is_some_and(|entry| entry.waiting.iter().any(|(waiting, _)| *waiting == id))
    }

    /// Everything waiting, oldest first, once the sender has paused. `None`
    /// when nothing waits: the worker must end, and the next message starts a
    /// new one.
    pub async fn next(&self, conversation: u64) -> Option<Vec<T>> {
        loop {
            let ready_at = {
                let mut all = self.lock();
                let entry = all.get_mut(&conversation)?;
                if entry.waiting.is_empty() {
                    all.remove(&conversation);
                    return None;
                }
                let ready_at = (entry.last + QUIET).min(entry.first + MAX_WAIT);
                if ready_at <= Instant::now() {
                    let mut batch = std::mem::take(&mut entry.waiting);
                    batch.sort_by_key(|(id, _)| *id);
                    return Some(batch.into_iter().map(|(_, item)| item).collect());
                }
                ready_at
            };
            tokio::time::sleep_until(ready_at).await;
        }
    }
}
