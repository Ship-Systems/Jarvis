//! New mail on a conversation since a given moment (#503).

use rusqlite::params;

use crate::{Store, StoreResult};

impl Store {
    /// Has anyone but the owner written on `thread_id` since `after_ms`?
    /// Strictly greater than on `firstSeenAt`, so mail seen at the bound
    /// itself does not count. `exclude_message_id` is the message the caller
    /// already knows about.
    ///
    /// Rows the owner wrote (a compose card, a message Jarvis sent, the
    /// owner's own texts) are not inbound: a scheduled reply is cancelled by
    /// those through [`Store::thread_has_user_reply_after`], not held.
    ///
    /// A store without the tables reads as `false`, like that method.
    pub fn thread_has_inbound_after(
        &self,
        thread_id: &str,
        after_ms: i64,
        exclude_message_id: &str,
    ) -> StoreResult<bool> {
        let found = self.with_conn(|conn| {
            conn.query_row(
                "SELECT EXISTS( \
                   SELECT 1 FROM emails e \
                    WHERE e.firstSeenAt > ?2 AND e.threadId = ?1 AND e.messageId != ?3 \
                      AND e.kind != 'compose' AND LOWER(e.fromEmail) != 'me' \
                      AND NOT EXISTS (SELECT 1 FROM self_sent_messages s WHERE s.message_id = e.messageId) \
                      AND NOT EXISTS (SELECT 1 FROM message_index m \
                                       WHERE m.message_id = e.messageId AND m.from_me = 1))",
                params![thread_id, after_ms, exclude_message_id],
                |r| r.get(0),
            )
        });
        match found {
            Ok(found) => Ok(found),
            Err(e) if e.to_string().contains("no such table") => Ok(false),
            Err(e) => Err(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Email;

    fn seen(store: &Store, id: &str, thread: &str, from: &str, kind: &str, at_ms: i64) {
        store
            .upsert_email(&Email {
                message_id: id.into(),
                thread_id: Some(thread.into()),
                from: from.into(),
                to: String::new(),
                cc: String::new(),
                attachments: Vec::new(),
                subject: "s".into(),
                body: "b".into(),
                date: String::new(),
                account_entity_id: Some("ent-1".into()),
                platform: "gmail".into(),
                kind: kind.into(),
            })
            .unwrap();
        store
            .with_conn(|c| {
                c.execute(
                    "UPDATE emails SET firstSeenAt = ?2 WHERE messageId = ?1",
                    params![id, at_ms],
                )
            })
            .unwrap();
    }

    fn store() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("state.db")).unwrap();
        (dir, store)
    }

    #[test]
    fn thread_has_inbound_after_strict_and_excludes_own_message() {
        let (_dir, s) = store();
        assert!(!s.thread_has_inbound_after("T1", 0, "").unwrap());
        seen(&s, "a", "T1", "peer@example.test", "dm", 1_000);
        seen(&s, "b", "T1", "peer@example.test", "dm", 2_000);
        assert!(s.thread_has_inbound_after("T1", 1_999, "a").unwrap());
        assert!(!s.thread_has_inbound_after("T1", 2_000, "a").unwrap());
        assert!(!s.thread_has_inbound_after("T1", 1_999, "b").unwrap());
        assert!(!s.thread_has_inbound_after("T2", 0, "").unwrap());
    }

    #[test]
    fn what_the_owner_wrote_on_the_thread_is_not_inbound() {
        let (_dir, s) = store();
        seen(&s, "compose", "T1", "owner@example.test", "compose", 5_000);
        seen(&s, "text", "T1", "me", "dm", 5_000);
        seen(&s, "sent", "T1", "owner@example.test", "dm", 5_000);
        s.record_self_sent_message("sent", Some("T1"), Some("ent-1"), None)
            .unwrap();
        assert!(!s.thread_has_inbound_after("T1", 0, "").unwrap());
    }
}
