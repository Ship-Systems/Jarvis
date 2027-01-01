//! Filling `heartbeat_promises` (#3676): commitments with a due date the owner
//! made in a direct message, read from the message index on the heartbeat's own
//! loop. The daily sweep ([`crate::sweep::promises`]) surfaces the overdue ones.
//!
//! Nothing is posted here, so quiet hours, the checklist and the sweep's lease
//! don't apply. Each message is read once: handled ids are recorded, because
//! rows can sync or be indexed late and no position in the index is stable.

use augmentagent_channel_core::prompt::sanitize_untrusted;
use augmentagent_store::{rusqlite, Store, StoreResult};
use chrono::{DateTime, TimeZone};
use rusqlite::params;
use serde::Deserialize;

const DAY_MS: i64 = 24 * 60 * 60 * 1000;
/// How far back an owner message is still worth reading.
const LOOKBACK_MS: i64 = 14 * DAY_MS;
/// Read marks outlive the lookback with room to spare.
const READ_RETENTION_MS: i64 = 30 * DAY_MS;
const MAX_DUE_AHEAD_MS: i64 = 366 * DAY_MS;
/// Per tick: messages looked at, and model calls made.
pub const SCAN_LIMIT: usize = 200;
pub const CALL_LIMIT: usize = 5;
/// After a provider failure, wait this long before asking again.
pub const FAILURE_PAUSE_MS: i64 = 10 * 60 * 1000;

pub const SYSTEM_PROMPT: &str =
    include_str!("../../augmentagent-channel-core/prompts/promise-extract.md");

/// An owner direct message nobody has read for promises yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sent {
    pub message_id: String,
    pub sent_ms: i64,
    pub body: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Promise {
    pub text: String,
    pub due_at_ms: i64,
}

/// Words that can carry a date or time. A promise needs an explicit due date,
/// so a message with none of these (and no digit) costs no model call.
/// English only.
const DATE_WORDS: &[&str] = &[
    "monday",
    "tuesday",
    "wednesday",
    "thursday",
    "friday",
    "saturday",
    "sunday",
    "mon",
    "tue",
    "tues",
    "wed",
    "thu",
    "thur",
    "thurs",
    "fri",
    "sat",
    "sun",
    "january",
    "february",
    "march",
    "april",
    "may",
    "june",
    "july",
    "august",
    "september",
    "october",
    "november",
    "december",
    "jan",
    "feb",
    "mar",
    "apr",
    "jun",
    "jul",
    "aug",
    "sep",
    "sept",
    "oct",
    "nov",
    "dec",
    "today",
    "tonight",
    "tomorrow",
    "morning",
    "afternoon",
    "evening",
    "noon",
    "week",
    "weekend",
    "month",
    "eod",
    "eow",
];

pub fn mentions_a_date(body: &str) -> bool {
    if body.bytes().any(|b| b.is_ascii_digit()) {
        return true;
    }
    let lower = body.to_lowercase();
    let words: Vec<&str> = lower
        .split(|c: char| !c.is_alphabetic())
        .filter(|w| !w.is_empty())
        .collect();
    words.iter().any(|w| DATE_WORDS.contains(w))
        || words.windows(3).any(|w| w == ["end", "of", "day"])
}

pub fn user_message<Z: TimeZone>(sent: &Sent, at: DateTime<Z>, zone: &str) -> String
where
    Z::Offset: std::fmt::Display,
{
    format!(
        "Sent at: {} ({zone}), epoch milliseconds {}\n\n<message>\n{}\n</message>\n",
        at.format("%A %Y-%m-%d %H:%M %:z"),
        sent.sent_ms,
        sanitize_untrusted(&sent.body)
    )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Reply {
    promise: Option<ReplyPromise>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReplyPromise {
    text: String,
    due_at_ms: i64,
}

/// The promise in a model reply, only when it is exactly the documented JSON
/// and due after the message and within a year.
pub fn parse_reply(raw: &str, sent_ms: i64) -> Option<Promise> {
    let promise = serde_json::from_str::<Reply>(raw.trim()).ok()?.promise?;
    let text = promise.text.trim();
    let ahead = promise.due_at_ms.checked_sub(sent_ms)?;
    (!text.is_empty() && (1..=MAX_DUE_AHEAD_MS).contains(&ahead)).then(|| Promise {
        text: text.to_string(),
        due_at_ms: promise.due_at_ms,
    })
}

pub trait PromiseStore {
    /// Unread owner direct messages of the last 14 days, oldest first.
    fn unread_owner_messages(&self, now_ms: i64, limit: usize) -> StoreResult<Vec<Sent>>;
    /// Mark a message read and store its promise, if any, together. A message
    /// that already has a promise keeps it, resolved or not.
    fn finish_promise_read(
        &self,
        sent: &Sent,
        promise: Option<&Promise>,
        now_ms: i64,
    ) -> StoreResult<bool>;
    fn prune_promise_reads(&self, now_ms: i64) -> StoreResult<usize>;
}

impl PromiseStore for Store {
    fn unread_owner_messages(&self, now_ms: i64, limit: usize) -> StoreResult<Vec<Sent>> {
        self.with_conn(|c| {
            c.prepare(
                "SELECT m.message_id, m.ts_ms, COALESCE(e.body, '')
                   FROM message_index m JOIN emails e ON e.messageId = m.message_id
                  WHERE m.from_me = 1 AND m.conv_kind = 'dm' AND m.ts_fallback = 0
                    AND m.ts_ms BETWEEN ?1 AND ?2
                    AND NOT EXISTS (SELECT 1 FROM heartbeat_promise_reads r
                                     WHERE r.message_id = m.message_id)
                  ORDER BY m.ts_ms, m.message_id LIMIT ?3",
            )?
            .query_map(params![now_ms - LOOKBACK_MS, now_ms, limit as i64], |r| {
                Ok(Sent {
                    message_id: r.get(0)?,
                    sent_ms: r.get(1)?,
                    body: r.get(2)?,
                })
            })?
            .collect()
        })
    }

    fn finish_promise_read(
        &self,
        sent: &Sent,
        promise: Option<&Promise>,
        now_ms: i64,
    ) -> StoreResult<bool> {
        self.with_conn(|c| {
            let tx = c.unchecked_transaction()?;
            let mut added = 0;
            if let Some(p) = promise {
                added = tx.execute(
                    "INSERT OR IGNORE INTO heartbeat_promises
                        (message_id, message_at_ms, promise_text, due_at_ms, resolved_at_ms)
                     VALUES (?1, ?2, ?3, ?4, NULL)",
                    params![sent.message_id, sent.sent_ms, p.text, p.due_at_ms],
                )?;
            }
            tx.execute(
                "INSERT OR REPLACE INTO heartbeat_promise_reads(message_id, read_at_ms) VALUES (?1, ?2)",
                params![sent.message_id, now_ms],
            )?;
            tx.commit()?;
            Ok(added > 0)
        })
    }

    fn prune_promise_reads(&self, now_ms: i64) -> StoreResult<usize> {
        self.with_conn(|c| {
            c.execute(
                "DELETE FROM heartbeat_promise_reads WHERE read_at_ms < ?1",
                [now_ms - READ_RETENTION_MS],
            )
        })
    }
}
