//! #3661 — the one last-contact calculation. Synthetic people only.

use augmentagent_store::rusqlite::params;
use augmentagent_store::{LastContact, Store};

const NOW: i64 = 1_000_000;

fn temp_store() -> (tempfile::TempDir, Store) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("data.db")).unwrap();
    (dir, store)
}

struct Row<'a> {
    platform: &'a str,
    kind: &'a str,
    conv: &'a str,
    sender: &'a str,
    counterpart: Option<&'a str>,
    from_me: bool,
    ts_ms: i64,
    fallback: bool,
}

/// An inbound row. Gmail rows never carry a counterpart, as the extractor
/// writes them.
fn from_them<'a>(
    platform: &'a str,
    kind: &'a str,
    conv: &'a str,
    sender: &'a str,
    ts_ms: i64,
) -> Row<'a> {
    Row {
        platform,
        kind,
        conv,
        sender,
        counterpart: None,
        from_me: false,
        ts_ms,
        fallback: false,
    }
}

fn add(store: &Store, r: Row<'_>) {
    store
        .with_conn(|c| {
            c.execute(
                "INSERT INTO message_index(message_id, platform, conv_kind, conversation_id, \
                 sender_handle, counterpart_handle, from_me, ts_ms, ts_fallback, has_attachment, \
                 extractor_version) \
                 SELECT 'm' || COUNT(*), ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 0, 2 FROM message_index",
                params![
                    r.platform,
                    r.kind,
                    r.conv,
                    r.sender,
                    r.counterpart,
                    r.from_me,
                    r.ts_ms,
                    r.fallback
                ],
            )
        })
        .unwrap();
}

fn person(store: &Store, handle: &str, key: &str) {
    store
        .with_conn(|c| {
            c.execute(
                "INSERT INTO message_people(handle, person_key) VALUES (?1, ?2)",
                params![handle, key],
            )
        })
        .unwrap();
}

fn get(store: &Store, key: &str) -> LastContact {
    store.last_contact(key, NOW).unwrap()
}

/// Sam, who wrote on a Gmail thread at 1000.
fn sam_wrote(store: &Store) {
    person(store, "email:sam@example.com", "sam");
    add(
        store,
        from_them("gmail", "email", "thread-1", "email:sam@example.com", 1_000),
    );
}

#[test]
fn gmail_reply_by_hand_counts_as_outbound() {
    let (_d, store) = temp_store();
    sam_wrote(&store);
    assert_eq!(get(&store, "sam").unanswered_since(), Some(1_000));
    store
        .with_conn(|c| {
            c.execute(
                "INSERT INTO outbound_thread_log(entity_id, message_id, thread_id, sent_at_ms, recorded_at_ms) \
                 VALUES ('acct', 'sent-1', 'thread-1', 2000, 2000)",
                [],
            )
        })
        .unwrap();
    assert_eq!(get(&store, "sam").outbound, Some(2_000));
}

#[test]
fn gmail_reply_by_jarvis_counts_as_outbound() {
    let (_d, store) = temp_store();
    sam_wrote(&store);
    store
        .with_conn(|c| {
            c.execute(
                "INSERT INTO self_sent_messages(message_id, thread_id, sent_at_ms) VALUES ('sent-1', 'thread-1', 2000)",
                [],
            )
        })
        .unwrap();
    assert_eq!(get(&store, "sam").outbound, Some(2_000));
}

/// `owner_sent_recipients` holds a bare address in the case it was typed;
/// `message_people` holds `email:<lowercased>`. Other platforms' rows in that
/// table are not addresses and are ignored.
#[test]
fn email_to_someone_who_never_wrote_back_counts_as_outbound() {
    let (_d, store) = temp_store();
    person(&store, "email:kit@example.com", "kit");
    store
        .record_owner_sent("gmail", "Kit@Example.com", 3_000)
        .unwrap();
    store
        .record_owner_sent("other", "kit@example.com", 9_000)
        .unwrap();
    let c = get(&store, "kit");
    assert_eq!(
        c,
        LastContact {
            inbound: None,
            outbound: Some(3_000),
            meeting: None
        }
    );
    assert_eq!(c.any_contact(), Some(3_000));
    assert_eq!(c.heard_from(), None);
    assert_eq!(c.unanswered_since(), None);
}

/// A DM the owner sent names its counterpart even when they never answered.
#[test]
fn dm_to_someone_who_never_wrote_back_counts_as_outbound() {
    let (_d, store) = temp_store();
    person(&store, "phone:+15550000001", "ari");
    add(
        &store,
        Row {
            counterpart: Some("phone:+15550000001"),
            from_me: true,
            ..from_them("imessage", "dm", "imessage:+15550000001", "me", 4_000)
        },
    );
    assert_eq!(get(&store, "ari").outbound, Some(4_000));
}

/// The ledger for SocialAPI owner sends counts once the person has written
/// in that conversation.
#[test]
fn owner_ledger_counts_in_a_conversation_the_person_wrote_in() {
    let (_d, store) = temp_store();
    person(&store, "socialapi:instagram:77", "ari");
    store
        .record_owner_message("socialapi", "conv-1", "o-1", 5_000, "poll")
        .unwrap();
    // Known gap: the ledger stores no recipient, so a first message to
    // someone who never wrote cannot be attributed to them.
    assert_eq!(get(&store, "ari"), LastContact::default());
    add(
        &store,
        from_them("socialapi", "dm", "conv-1", "socialapi:instagram:77", 1_000),
    );
    assert_eq!(get(&store, "ari").outbound, Some(5_000));
}

/// Same gap for a first Slack message sent by Jarvis.
#[test]
fn first_slack_message_to_someone_silent_is_not_counted() {
    let (_d, store) = temp_store();
    person(&store, "slack:U00000001", "ari");
    store
        .with_conn(|c| {
            c.execute(
                "INSERT INTO self_sent_messages(message_id, thread_id, sent_at_ms, platform) \
                 VALUES ('s-1', 'D00000001', 2000, 'slack')",
                [],
            )
        })
        .unwrap();
    assert_eq!(get(&store, "ari"), LastContact::default());
}

#[test]
fn group_messages_do_not_count() {
    let (_d, store) = temp_store();
    person(&store, "phone:+15550000001", "ari");
    for kind in ["group", "channel"] {
        add(
            &store,
            from_them("whatsapp", kind, "g-1", "phone:+15550000001", 5_000),
        );
        add(
            &store,
            Row {
                counterpart: Some("phone:+15550000001"),
                from_me: true,
                ..from_them("whatsapp", kind, "g-1", "me", 6_000)
            },
        );
    }
    assert_eq!(get(&store, "ari"), LastContact::default());
}

#[test]
fn future_meeting_does_not_count_and_past_meeting_does() {
    let (_d, store) = temp_store();
    person(&store, "email:sam@example.com", "sam");
    add(
        &store,
        from_them("gcal", "meeting", "ev-2", "email:sam@example.com", NOW + 1),
    );
    assert_eq!(get(&store, "sam"), LastContact::default());
    add(
        &store,
        from_them("gcal", "meeting", "ev-1", "email:sam@example.com", 7_000),
    );
    let c = get(&store, "sam");
    assert_eq!(
        c,
        LastContact {
            inbound: None,
            outbound: None,
            meeting: Some(7_000)
        }
    );
    assert_eq!(c.heard_from(), Some(7_000));
    // A meeting is contact, not a message waiting for an answer.
    assert_eq!(c.unanswered_since(), None);
}

#[test]
fn import_time_rows_do_not_count() {
    let (_d, store) = temp_store();
    person(&store, "phone:+15550000001", "ari");
    for (kind, from_me) in [("dm", false), ("dm", true), ("meeting", false)] {
        add(
            &store,
            Row {
                counterpart: Some("phone:+15550000001"),
                from_me,
                fallback: true,
                ..from_them(
                    "imessage",
                    kind,
                    "imessage:+15550000001",
                    "phone:+15550000001",
                    5_000,
                )
            },
        );
    }
    assert_eq!(get(&store, "ari"), LastContact::default());
}

/// The live sidecar stores the bare JID, the history export a prefixed one.
#[test]
fn whatsapp_live_and_history_ids_are_one_conversation() {
    let (_d, store) = temp_store();
    person(&store, "phone:+15550000001", "ari");
    let jid = "15550000001@s.whatsapp.net";
    add(
        &store,
        from_them("whatsapp", "dm", jid, "phone:+15550000001", 1_000),
    );
    let history = format!("whatsapp-history:{jid}");
    // No counterpart: only the shared conversation can attribute it.
    add(
        &store,
        Row {
            from_me: true,
            ..from_them("whatsapp", "dm", &history, "me", 2_000)
        },
    );
    assert_eq!(get(&store, "ari").outbound, Some(2_000));
}

#[test]
fn unanswered_since_clears_after_a_reply() {
    let at = |inbound, outbound| {
        LastContact {
            inbound,
            outbound,
            meeting: Some(9),
        }
        .unanswered_since()
    };
    assert_eq!(at(Some(5), None), Some(5));
    assert_eq!(at(Some(5), Some(4)), Some(5));
    assert_eq!(at(Some(5), Some(5)), None);
    assert_eq!(at(Some(5), Some(6)), None);
    assert_eq!(at(None, Some(6)), None);
}

/// Several handles and conversations of one person fold into one answer, and
/// both entry points give it.
#[test]
fn batch_and_single_lookups_agree() {
    let (_d, store) = temp_store();
    sam_wrote(&store);
    person(&store, "phone:+15550000002", "sam");
    add(
        &store,
        from_them(
            "imessage",
            "dm",
            "imessage:+15550000002",
            "phone:+15550000002",
            8_000,
        ),
    );
    add(
        &store,
        Row {
            counterpart: Some("phone:+15550000002"),
            from_me: true,
            ..from_them("imessage", "dm", "imessage:+15550000002", "me", 6_000)
        },
    );
    add(
        &store,
        from_them("gcal", "meeting", "ev-1", "email:sam@example.com", 7_000),
    );
    person(&store, "email:kit@example.com", "kit");
    store
        .record_owner_sent("gmail", "kit@example.com", 3_000)
        .unwrap();
    person(&store, "email:nobody@example.com", "nobody");

    let all = store.last_contacts(NOW).unwrap();
    assert_eq!(all.keys().collect::<Vec<_>>(), ["kit", "sam"]);
    assert_eq!(
        all["sam"],
        LastContact {
            inbound: Some(8_000),
            outbound: Some(6_000),
            meeting: Some(7_000)
        }
    );
    for (key, contact) in &all {
        assert_eq!(*contact, get(&store, key), "{key}");
    }
    assert_eq!(get(&store, "nobody"), LastContact::default());
    assert_eq!(get(&store, "not-a-page"), LastContact::default());
}
