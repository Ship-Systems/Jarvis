//! #3643 — an explicit deletion is recorded with the deletion itself, once,
//! and the claims found for it wait for one owner decision.
use augmentagent_store::slack_ingest::{SlackDeleteOutcome, SlackIngestSource, SlackMessageKey};
use augmentagent_store::source_deletions::{
    record_source_deletion, ClaimKind, ClaimLocation, ClaimReviewStatus, RESCAN_AFTER_MS,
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
