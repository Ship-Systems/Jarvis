//! #3643 — an explicit deletion is recorded with the deletion itself, once,
//! and the claims found for it wait for one owner decision.
use augmentagent_store::slack_ingest::{SlackDeleteOutcome, SlackIngestSource, SlackMessageKey};
use augmentagent_store::source_deletions::{
    record_source_deletion, ClaimKind, ClaimLocation, ClaimReviewStatus, ReviewReason, RESCAN_AFTER_MS,
};
use augmentagent_store::{Email, Store};

const ID: &str = "C1:1700000000.000100";

fn store() -> (tempfile::TempDir, Store) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("data.db")).unwrap();
    (dir, store)
}

fn key() -> SlackMessageKey {
    SlackMessageKey::new("T1", "C1", "1700000000.000100").unwrap()
}

fn email() -> Email {
    Email {
        attachments: Vec::new(),
        to: String::new(),
        cc: String::new(),
        message_id: ID.into(),
        thread_id: Some("C1".into()),
        from: "U1".into(),
        subject: "#general".into(),
        body: "synthetic body".into(),
        date: "2026-11-01T10:00:00Z".into(),
        account_entity_id: None,
        platform: "slack".into(),
        kind: "channel".into(),
    }
}

fn found(page: &str, hash: &str) -> ClaimLocation {
    ClaimLocation {
        page: page.into(),
        kind: ClaimKind::Text,
        claim_hash: hash.into(),
        page_hash: "p1".into(),
        section: Some("Commitments".into()),
        line: 12,
        other_sources: 0,
        removable: true,
    }
}

#[test]
fn a_slack_delete_records_one_event_however_often_it_arrives() {
    let (_dir, store) = store();
    store
        .record_slack_message(&key(), None, &email(), SlackIngestSource::Live, 10)
        .unwrap();
    assert!(store.due_source_deletions(1_000, 10).unwrap().is_empty());
    assert_eq!(
        store.apply_slack_delete(&key(), 20).unwrap(),
        SlackDeleteOutcome::Applied
    );
    assert_eq!(
        store.apply_slack_delete(&key(), 30).unwrap(),
        SlackDeleteOutcome::AlreadyDeleted
    );
    let due = store.due_source_deletions(1_000, 10).unwrap();
    assert_eq!(due.len(), 1);
    assert_eq!(
        (
            due[0].source_id.as_str(),
            due[0].platform.as_str(),
            due[0].deleted_at_ms
        ),
        (ID, "slack", 20)
    );
}

/// The stored copy may have been purged by retention before the delete
/// arrives; the wiki can still cite it.
#[test]
fn deleting_a_message_that_is_no_longer_stored_still_records_the_event() {
    let (_dir, store) = store();
    assert_eq!(
        store.apply_slack_delete(&key(), 20).unwrap(),
        SlackDeleteOutcome::Tombstoned
    );
    assert_eq!(store.due_source_deletions(1_000, 10).unwrap().len(), 1);
}

/// Only a deletion event counts: a row that merely disappears (the
/// dashboard's retention purge) records nothing.
#[test]
fn a_retention_purge_is_not_a_deletion() {
    let (_dir, store) = store();
    store
        .record_slack_message(&key(), None, &email(), SlackIngestSource::Live, 10)
        .unwrap();
    store
        .with_conn(|c| c.execute("DELETE FROM emails WHERE firstSeenAt < 100", []))
        .unwrap();
    assert!(store.due_source_deletions(i64::MAX, 10).unwrap().is_empty());
}

/// The event and the removal commit together: when the event cannot be
/// written, the message is still there.
#[test]
fn the_event_and_the_removal_are_one_transaction() {
    let (_dir, store) = store();
    store
        .record_slack_message(&key(), None, &email(), SlackIngestSource::Live, 10)
        .unwrap();
    store
        .with_conn(|c| {
            c.execute_batch(
                "CREATE TRIGGER no_events BEFORE INSERT ON source_deletions
                 BEGIN SELECT RAISE(ABORT, 'synthetic failure'); END;",
            )
        })
        .unwrap();
    assert!(store.apply_slack_delete(&key(), 20).is_err());
    let left: i64 = store
        .with_conn(|c| {
            c.query_row("SELECT COUNT(*) FROM emails WHERE body != ''", [], |r| {
                r.get(0)
            })
        })
        .unwrap();
    assert_eq!(left, 1);
    assert!(!store.slack_ledger_row(ID).unwrap().unwrap().deleted);
}

#[test]
fn a_source_restored_and_deleted_again_is_a_new_event() {
    let (_dir, store) = store();
    let record = |event: &str| {
        store
            .with_conn(|c| record_source_deletion(c, "apple-notes:N1", "apple_notes", event, 5))
            .unwrap()
    };
    assert!(record("2026-11-01"));
    assert!(!record("2026-11-01"));
    assert!(record("2026-12-01"));
}

#[test]
fn an_event_is_scanned_twice_and_a_claim_is_queued_once() {
    let (_dir, store) = store();
    store.apply_slack_delete(&key(), 20).unwrap();
    let event = store.due_source_deletions(20, 10).unwrap().remove(0);
    let hits = [found("people/ada.md", "h1"), found("projects/x.md", "h2")];
    assert_eq!(
        store
            .finish_source_deletion_scan(&event, &hits, 100)
            .unwrap(),
        2
    );
    assert!(store
        .due_source_deletions(100 + RESCAN_AFTER_MS - 1, 10)
        .unwrap()
        .is_empty());

    let id = store.pending_claim_reviews().unwrap()[0].id;
    assert!(store
        .settle_claim_review(id, ClaimReviewStatus::Kept, None, 200)
        .unwrap());

    // The second scan adds a late claim and does not reopen the kept one.
    let later = 100 + RESCAN_AFTER_MS;
    let event = store.due_source_deletions(later, 10).unwrap().remove(0);
    let hits = [found("people/ada.md", "h1"), found("people/late.md", "h3")];
    assert_eq!(
        store
            .finish_source_deletion_scan(&event, &hits, later)
            .unwrap(),
        1
    );
    assert!(store.due_source_deletions(i64::MAX, 10).unwrap().is_empty());
    let pages: Vec<String> = store
        .pages_awaiting_source_review()
        .unwrap()
        .into_keys()
        .collect();
    assert_eq!(pages, ["people/late.md", "projects/x.md"]);
}

#[test]
fn a_review_is_settled_once_and_an_edited_claim_keeps_its_new_hash() {
    let (_dir, store) = store();
    store.apply_slack_delete(&key(), 20).unwrap();
    let event = store.due_source_deletions(20, 10).unwrap().remove(0);
    store
        .finish_source_deletion_scan(&event, &[found("people/ada.md", "old")], 100)
        .unwrap();
    let review = store.pending_claim_reviews().unwrap().remove(0);
    assert_eq!(review.at, found("people/ada.md", "old"));
    assert!(!review.notified);
    store
        .mark_claim_reviews_notified(&[review.id], 110)
        .unwrap();
    assert!(store.claim_review(review.id).unwrap().unwrap().notified);
    assert!(store
        .settle_claim_review(review.id, ClaimReviewStatus::Edited, Some("new"), 120)
        .unwrap());
    assert!(!store
        .settle_claim_review(review.id, ClaimReviewStatus::Removed, None, 130)
        .unwrap());
    assert!(store
        .settle_claim_review(review.id, ClaimReviewStatus::Pending, None, 130)
        .is_err());
    let row = store.claim_review(review.id).unwrap().unwrap();
    assert_eq!(
        (row.status, row.at.claim_hash.as_str()),
        (ClaimReviewStatus::Edited, "new")
    );
    assert_eq!(
        store
            .finish_source_deletion_scan(&event, &[found("people/ada.md", "new")], 140)
            .unwrap(),
        0
    );
}

/// An older binary, or one that ran before this table existed, leaves a
/// database that opens unchanged.
#[test]
fn migration_is_additive_and_repeatable() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("data.db");
    {
        let store = Store::open(&path).unwrap();
        store.apply_slack_delete(&key(), 20).unwrap();
        store
            .with_conn(|c| {
                c.execute_batch("DROP TABLE source_deletions; DROP TABLE wiki_claim_reviews;")
            })
            .unwrap();
    }
    for _ in 0..2 {
        let store = Store::open(&path).unwrap();
        assert!(store.slack_ledger_row(ID).unwrap().unwrap().deleted);
        // A deletion from before the upgrade is not replayed (documented limit).
        assert!(store.due_source_deletions(i64::MAX, 10).unwrap().is_empty());
    }
}

/// Two messages from one sender and one from somebody else, all classified.
fn from_senders(store: &Store) {
    for (id, sender, level) in [("m1", "email:spam@x.example", "junk"), ("m2", "email:spam@x.example", "junk"),
        ("m3", "email:spam@x.example", "known"), ("m4", "email:pal@x.example", "junk")] {
        store.upsert_message_trust("gmail", id, sender, level, &[], 1, 1).unwrap();
    }
}

fn due(store: &Store) -> Vec<(String, ReviewReason)> {
    store.due_source_deletions(i64::MAX, 10).unwrap().into_iter().map(|e| (e.source_id, e.reason)).collect()
}

/// Marking a sender as junk asks about what the wiki took from them. A message
/// the owner released on its own is not part of it.
#[test]
fn a_junk_sender_queues_their_junk_messages_once() {
    let (_dir, store) = store();
    from_senders(&store);
    assert_eq!(store.review_junk_sender("gmail", "email:spam@x.example", 50).unwrap(), 2);
    assert_eq!(store.review_junk_sender("gmail", "email:spam@x.example", 60).unwrap(), 0, "marking twice asks once");
    assert_eq!(due(&store), [("m1".into(), ReviewReason::Junk), ("m2".into(), ReviewReason::Junk)]);
}

#[test]
fn deletions_are_looked_up_before_a_junk_senders_backlog() {
    let (_dir, store) = store();
    from_senders(&store);
    store.review_junk_sender("gmail", "email:spam@x.example", 50).unwrap();
    store.apply_slack_delete(&key(), 60).unwrap();
    assert_eq!(due(&store)[0], (ID.to_string(), ReviewReason::Deleted));
}

/// Trusting the sender again takes back the open questions, not the answers,
/// and marking them as junk once more asks again.
#[test]
fn releasing_the_sender_withdraws_what_is_still_open() {
    let (_dir, store) = store();
    from_senders(&store);
    store.review_junk_sender("gmail", "email:spam@x.example", 50).unwrap();
    let event = store.due_source_deletions(100, 10).unwrap().remove(0);
    store.finish_source_deletion_scan(&event, &[found("people/a.md", "h1"), found("people/b.md", "h2")], 100).unwrap();
    let pending = store.pending_claim_reviews().unwrap();
    assert!(pending.iter().all(|r| r.reason == ReviewReason::Junk));
    store.settle_claim_review(pending[0].id, ClaimReviewStatus::Kept, None, 110).unwrap();
    store.withdraw_junk_sender("gmail", "email:spam@x.example", 120).unwrap();
    assert!(store.pending_claim_reviews().unwrap().is_empty());
    assert!(due(&store).is_empty());
    assert_eq!(store.claim_review(pending[0].id).unwrap().unwrap().status, ClaimReviewStatus::Kept);

    assert_eq!(store.review_junk_sender("gmail", "email:spam@x.example", 130).unwrap(), 2);
    let event = store.due_source_deletions(200, 10).unwrap().remove(0);
    store.finish_source_deletion_scan(&event, &[found("people/a.md", "h1"), found("people/b.md", "h2")], 200).unwrap();
    let again: Vec<_> = store.pending_claim_reviews().unwrap().into_iter().map(|r| r.at.page).collect();
    assert_eq!(again, ["people/b.md"], "the owner's decision stands");
}

/// A review of a deleted message stays open when its sender is released.
#[test]
fn releasing_a_sender_leaves_deletion_reviews_open() {
    let (_dir, store) = store();
    store.upsert_message_trust("slack", ID, "slack:U1", "junk", &[], 1, 1).unwrap();
    store.apply_slack_delete(&key(), 20).unwrap();
    let event = store.due_source_deletions(100, 10).unwrap().remove(0);
    store.finish_source_deletion_scan(&event, &[found("people/a.md", "h1")], 100).unwrap();
    store.withdraw_junk_sender("slack", "slack:U1", 120).unwrap();
    assert_eq!(store.pending_claim_reviews().unwrap().len(), 1);
}

#[test]
fn a_database_from_before_the_junk_reason_is_upgraded() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("data.db");
    let old = Store::open(&path).unwrap();
    old.apply_slack_delete(&key(), 20).unwrap();
    old.with_conn(|c| c.execute_batch(
        "ALTER TABLE source_deletions DROP COLUMN reason; ALTER TABLE wiki_claim_reviews DROP COLUMN reason;")).unwrap();
    drop(old);
    let store = Store::open(&path).unwrap();
    assert_eq!(due(&store), [(ID.to_string(), ReviewReason::Deleted)]);
}
