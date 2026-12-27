//! #3661 — one answer to "when were we last in contact?", from stored
//! messages.
//!
//! Only 1:1 traffic counts: `dm` and `email` rows, plus meetings already
//! held. Group chat, future meetings and rows whose time is only the import
//! time (`ts_fallback = 1`) never do. "The owner wrote in this conversation"
//! comes from [`crate::owner_reply`], so Gmail replies, which carry no
//! counterpart in the index, are seen here exactly as reply detection sees
//! them.
//!
//! Known gap: a first Slack or SocialAPI message to someone who never wrote
//! back is not counted, because those ledgers do not store the recipient.

use std::collections::BTreeMap;

use rusqlite::{params_from_iter, Connection};

use crate::{owner_reply, Store, StoreResult};

/// `message_people.person_key`: the slug of the person's page.
pub type PersonKey = String;

/// The newest contact of each kind, in milliseconds.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LastContact {
    /// Newest 1:1 message or email from the person.
    pub inbound: Option<i64>,
    /// Newest 1:1 message or email from the owner to the person.
    pub outbound: Option<i64>,
    /// Newest meeting with the person that has started.
    pub meeting: Option<i64>,
}

impl LastContact {
    /// When the owner last heard from or met them.
    pub fn heard_from(&self) -> Option<i64> {
        self.inbound.max(self.meeting)
    }

    /// The newest contact in either direction.
    pub fn any_contact(&self) -> Option<i64> {
        self.heard_from().max(self.outbound)
    }

    /// The inbound the owner has not answered; `None` when nothing is owed.
    pub fn unanswered_since(&self) -> Option<i64> {
        self.inbound.filter(|theirs| Some(*theirs) > self.outbound)
    }
}

/// Fold the evidence for everyone, or for `only` one person.
fn compute(
    conn: &Connection,
    now_ms: i64,
    only: Option<&str>,
) -> rusqlite::Result<BTreeMap<PersonKey, LastContact>> {
    // Added only when asked for, so a single lookup starts from the person's
    // handles instead of reading the whole index.
    let scope = if only.is_some() {
        "AND mp.person_key = ?1"
    } else {
        ""
    };
    let mut out: BTreeMap<PersonKey, LastContact> = BTreeMap::new();

    // What they sent, per conversation: each one may hold owner replies.
    let mut stmt = conn.prepare(&format!(
        "SELECT mp.person_key, mi.platform, mi.conversation_id, MAX(mi.ts_ms) \
           FROM message_people mp JOIN message_index mi ON mi.sender_handle = mp.handle \
          WHERE mi.conv_kind IN ('dm', 'email') AND mi.from_me = 0 AND mi.ts_fallback = 0 {scope} \
          GROUP BY mp.person_key, mi.platform, mi.conversation_id"
    ))?;
    let mut rows = stmt.query(params_from_iter(only))?;
    while let Some(r) = rows.next()? {
        let (platform, conversation_id): (String, String) = (r.get(1)?, r.get(2)?);
        let contact = out.entry(r.get(0)?).or_default();
        contact.inbound = contact.inbound.max(r.get(3)?);
        contact.outbound = contact.outbound.max(owner_reply::last_owner_message(
            conn,
            &platform,
            &conversation_id,
        )?);
    }

    // What the owner sent straight to them, answered or not. The second table
    // holds bare addresses and does not tell To from Cc.
    let mut stmt = conn.prepare(&format!(
        "SELECT person_key, MAX(at_ms) FROM ( \
           SELECT mp.person_key, mi.ts_ms AS at_ms \
             FROM message_people mp JOIN message_index mi ON mi.counterpart_handle = mp.handle \
            WHERE mi.conv_kind IN ('dm', 'email') AND mi.from_me = 1 AND mi.ts_fallback = 0 {scope} \
           UNION ALL \
           SELECT mp.person_key, sent.last_ms \
             FROM owner_sent_recipients sent \
             JOIN message_people mp ON mp.handle = 'email:' || lower(sent.handle) \
            WHERE sent.platform = 'gmail' {scope}) \
          GROUP BY person_key"
    ))?;
    let mut rows = stmt.query(params_from_iter(only))?;
    while let Some(r) = rows.next()? {
        let contact = out.entry(r.get(0)?).or_default();
        contact.outbound = contact.outbound.max(r.get(1)?);
    }

    let mut stmt = conn.prepare(&format!(
        "SELECT mp.person_key, MAX(mi.ts_ms) \
           FROM message_people mp JOIN message_index mi ON mi.sender_handle = mp.handle \
          WHERE mi.conv_kind = 'meeting' AND mi.ts_fallback = 0 AND mi.ts_ms <= {now_ms} {scope} \
          GROUP BY mp.person_key"
    ))?;
    let mut rows = stmt.query(params_from_iter(only))?;
    while let Some(r) = rows.next()? {
        out.entry(r.get(0)?).or_default().meeting = r.get(1)?;
    }
    Ok(out)
}

impl Store {
    /// Everyone with any contact on record.
    pub fn last_contacts(&self, now_ms: i64) -> StoreResult<BTreeMap<PersonKey, LastContact>> {
        Ok(self.with_conn(|c| compute(c, now_ms, None))?)
    }

    /// One person; empty when nothing is on record for them.
    pub fn last_contact(&self, person_key: &str, now_ms: i64) -> StoreResult<LastContact> {
        let mut found = self.with_conn(|c| compute(c, now_ms, Some(person_key)))?;
        Ok(found.remove(person_key).unwrap_or_default())
    }
}
