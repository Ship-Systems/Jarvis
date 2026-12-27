use augmentagent_heartbeat::store_ext::{HeartbeatStore, WarmTouchContact};
use augmentagent_heartbeat::sweep::{relationship_gaps, Window};
use augmentagent_store::{rusqlite, Store};

const DAY_MS: i64 = 24 * 60 * 60 * 1000;

fn store() -> (tempfile::TempDir, Store) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("data.db")).unwrap();
    (dir, store)
}

fn seed_message(store: &Store, slug: &str, handle: &str, at_ms: i64) {
    store.with_conn(|c| {
        c.execute(
            "INSERT INTO message_people(handle, person_key) VALUES (?1, ?2)",
            [handle, slug],
        )?;
        c.execute(
            "INSERT INTO message_index              (message_id, platform, conv_kind, conversation_id, sender_handle, from_me, ts_ms, has_attachment, extractor_version)              VALUES (?3, 'imessage', 'dm', 'c1', ?1, 0, ?2, 0, 1)",
            // One message per seeded handle: message_id is unique.
            rusqlite::params![handle, at_ms, format!("m-{handle}")],
        )?;
        Ok(())
    }).unwrap();
}

#[test]
fn refreshes_an_eligible_contact_and_collects_an_overdue_gap() {
    let (_dir, store) = store();
    let now = 100 * DAY_MS;
    seed_message(
        &store,
        "example-person",
        "phone:+15550000001",
        now - 31 * DAY_MS,
    );

    store
        .refresh_warm_touch(
            &[WarmTouchContact {
                slug: "example-person".into(),
                cadence_days: 30,
                last_logged_ms: None,
            }],
            now,
        )
        .unwrap();

    let candidates = relationship_gaps(&store, Window { now_ms: now }, 5);
    assert_eq!(candidates.len(), 1);
    assert_eq!(candidates[0].key, "gap:example-person:3");
    assert_eq!(candidates[0].source.as_str(), "relationship-gap");
}

#[test]
fn excludes_snoozed_and_unmapped_contacts_and_respects_bound() {
    let (_dir, store) = store();
    let now = 100 * DAY_MS;
    for (slug, handle) in [
        ("example-one", "phone:+15550000011"),
        ("example-two", "phone:+15550000012"),
    ] {
        seed_message(&store, slug, handle, now - 31 * DAY_MS);
    }
    store
        .refresh_warm_touch(
            &[
                WarmTouchContact {
                    slug: "example-one".into(),
                    cadence_days: 30,
                    last_logged_ms: None,
                },
                WarmTouchContact {
                    slug: "example-two".into(),
                    cadence_days: 30,
                    last_logged_ms: None,
                },
                WarmTouchContact {
                    slug: "example-no-history".into(),
                    cadence_days: 30,
                    last_logged_ms: None,
                },
            ],
            now,
        )
        .unwrap();
    store
        .with_conn(|c| {
            c.execute(
                "UPDATE warm_touch_state SET snoozed_until_ms = ?1 WHERE wiki_slug = 'example-one'",
                [now + DAY_MS],
            )?;
            Ok(())
        })
        .unwrap();
    store
        .refresh_warm_touch(
            &[
                WarmTouchContact {
                    slug: "example-one".into(),
                    cadence_days: 30,
                    last_logged_ms: None,
                },
                WarmTouchContact {
                    slug: "example-two".into(),
                    cadence_days: 30,
                    last_logged_ms: None,
                },
            ],
            now,
        )
        .unwrap();

    let candidates = relationship_gaps(&store, Window { now_ms: now }, 1);
    assert_eq!(candidates.len(), 1);
    assert_eq!(candidates[0].key, "gap:example-two:3");
}

#[test]
fn a_new_cadence_period_resurfaces_after_an_earlier_item() {
    let (_dir, store) = store();
    let now = 100 * DAY_MS;
    seed_message(
        &store,
        "example-person",
        "phone:+15550000021",
        now - 61 * DAY_MS,
    );
    store
        .refresh_warm_touch(
            &[WarmTouchContact {
                slug: "example-person".into(),
                cadence_days: 30,
                last_logged_ms: None,
            }],
            now,
        )
        .unwrap();
    store.with_conn(|c| {
        c.execute(
            "INSERT INTO heartbeat_items              (item_key, ref, source, state, first_seen_ms, updated_ms)              VALUES ('gap:example-person:3', 'abc123', 'relationship-gap', 'offered', ?1, ?1)",
            [now],
        )?;
        Ok(())
    }).unwrap();

    assert!(relationship_gaps(&store, Window { now_ms: now }, 5).is_empty());
    let next = relationship_gaps(
        &store,
        Window {
            now_ms: now + 30 * DAY_MS,
        },
        5,
    );
    assert_eq!(next[0].key, "gap:example-person:4");
}

// --- #3664: what counts as contact ---

const NOW: i64 = 100 * DAY_MS;
const ROBIN: &str = "email:robin@example.com";

/// One indexed row between the owner and Robin.
fn row(store: &Store, id: &str, kind: &str, conversation: &str, from_me: bool, at_ms: i64) {
    store
        .with_conn(|c| {
            c.execute(
                "INSERT OR IGNORE INTO message_people(handle, person_key) VALUES (?1, 'robin')",
                [ROBIN],
            )?;
            c.execute(
                "INSERT INTO message_index(message_id, platform, conv_kind, conversation_id,
                    sender_handle, counterpart_handle, from_me, ts_ms, has_attachment, extractor_version)
                 VALUES (?1, 'gmail', ?2, ?3, ?4, NULL, ?5, ?6, 0, 1)",
                rusqlite::params![id, kind, conversation, if from_me { "me" } else { ROBIN }, from_me, at_ms],
            )
        })
        .unwrap();
}

/// Whether Robin, close with a 30-day cadence, shows as a gap at `NOW`.
fn robin_is_a_gap(store: &Store, last_logged_ms: Option<i64>) -> bool {
    let contact = WarmTouchContact {
        slug: "robin".into(),
        cadence_days: 30,
        last_logged_ms,
    };
    store.refresh_warm_touch(&[contact], NOW).unwrap();
    !relationship_gaps(store, Window { now_ms: NOW }, 5).is_empty()
}

#[test]
fn group_chatter_does_not_hide_a_gap() {
    let (_dir, store) = store();
    row(&store, "dm", "dm", "c1", false, NOW - 45 * DAY_MS);
    row(&store, "group", "group", "g1", false, NOW - DAY_MS);
    assert!(robin_is_a_gap(&store, None));
}

#[test]
fn future_meeting_does_not_hide_a_gap() {
    let (_dir, store) = store();
    row(&store, "dm", "dm", "c1", false, NOW - 45 * DAY_MS);
    row(
        &store,
        "next-week",
        "meeting",
        "e1",
        false,
        NOW + 7 * DAY_MS,
    );
    assert!(robin_is_a_gap(&store, None));
    row(
        &store,
        "last-week",
        "meeting",
        "e2",
        false,
        NOW - 7 * DAY_MS,
    );
    assert!(!robin_is_a_gap(&store, None), "a held meeting is contact");
}

#[test]
fn reply_by_email_closes_a_gap() {
    let (_dir, store) = store();
    row(&store, "mail", "email", "t1", false, NOW - 45 * DAY_MS);
    assert!(robin_is_a_gap(&store, None));
    // Gmail rows name no counterpart; the send ledger stores a bare address.
    store
        .record_owner_sent("gmail", "robin@example.com", NOW - 2 * DAY_MS)
        .unwrap();
    assert!(!robin_is_a_gap(&store, None));
}

#[test]
fn logged_interaction_closes_a_gap() {
    let (_dir, store) = store();
    row(&store, "dm", "dm", "c1", false, NOW - 45 * DAY_MS);
    assert!(!robin_is_a_gap(&store, Some(NOW - 3 * DAY_MS)));
    assert!(
        robin_is_a_gap(&store, Some(NOW - 60 * DAY_MS)),
        "the newest wins"
    );
    // Someone with only a logged coffee is known too.
    let (_dir, store) = store_with_nobody();
    assert!(robin_is_a_gap(&store, Some(NOW - 40 * DAY_MS)));
    assert!(
        !robin_is_a_gap(&store, None),
        "no contact on record: left out"
    );
}

fn store_with_nobody() -> (tempfile::TempDir, Store) {
    store()
}
