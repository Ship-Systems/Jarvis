use augmentagent_store::{ProposeOutcome, Store, StoreError};

#[test]
fn rejected_pair_is_never_reproposed() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("data.db")).unwrap();

    assert_eq!(
        store.propose_merge_suggestion("stub", "candidate", "phone", "matching phone", 10).unwrap(),
        ProposeOutcome::Inserted
    );
    assert!(store.set_merge_suggestion_status("stub", "candidate", "rejected", 20).unwrap());
    assert_eq!(
        store.propose_merge_suggestion("stub", "candidate", "email", "different evidence", 30).unwrap(),
        ProposeOutcome::PreviouslyRejected
    );

    let row = store.merge_suggestion("stub", "candidate").unwrap().unwrap();
    assert_eq!(row.status, "rejected");
    assert_eq!(row.created_at_ms, 10);
    assert_eq!(row.updated_at_ms, 20);
}

#[test]
fn pending_pair_is_not_reinserted() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("data.db")).unwrap();

    assert_eq!(store.propose_merge_suggestion("stub", "candidate", "phone", "first", 10).unwrap(), ProposeOutcome::Inserted);
    assert_eq!(store.propose_merge_suggestion("stub", "candidate", "email", "second", 20).unwrap(), ProposeOutcome::AlreadyPending);

    let rows = store.list_merge_suggestions(Some("proposed")).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].signal, "phone");
    assert_eq!(rows[0].evidence, "first");
    assert_eq!(rows[0].created_at_ms, 10);
    assert_eq!(rows[0].updated_at_ms, 10);
}

#[test]
fn status_change_bumps_updated_at_and_unknown_pair_returns_false() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("data.db")).unwrap();

    assert_eq!(store.propose_merge_suggestion("stub", "candidate", "phone", "evidence", 10).unwrap(), ProposeOutcome::Inserted);
    assert!(store.set_merge_suggestion_status("stub", "candidate", "proposed", 11).unwrap());
    assert_eq!(store.merge_suggestion("stub", "candidate").unwrap().unwrap().updated_at_ms, 11);
    assert!(store.set_merge_suggestion_status("stub", "candidate", "approved", 20).unwrap());
    let row = store.merge_suggestion("stub", "candidate").unwrap().unwrap();
    assert_eq!(row.status, "approved");
    assert_eq!(row.updated_at_ms, 20);
    assert_eq!(
        store.propose_merge_suggestion("stub", "candidate", "email", "different evidence", 30).unwrap(),
        ProposeOutcome::AlreadyApproved
    );
    assert!(store.set_merge_suggestion_status("stub", "candidate", "rejected", 25).unwrap());
    assert_eq!(store.merge_suggestion("stub", "candidate").unwrap().unwrap().updated_at_ms, 25);
    assert!(!store.set_merge_suggestion_status("missing", "candidate", "rejected", 30).unwrap());
    assert!(matches!(
        store.set_merge_suggestion_status("stub", "candidate", "invalid", 40),
        Err(StoreError::InvalidInput(_))
    ));
    assert!(matches!(
        store.list_merge_suggestions(Some("invalid")),
        Err(StoreError::InvalidInput(_))
    ));
    assert!(store.with_conn(|conn| conn.execute(
        "INSERT INTO merge_suggestions (stub_slug, candidate_slug, signal, evidence, status, created_at_ms, updated_at_ms) VALUES ('other', 'candidate', 'phone', 'evidence', 'invalid', 1, 1)",
        [],
    )).is_err());
}

#[test]
fn existing_database_gains_suggestions_table_without_data_loss() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("data.db");
    let conn = augmentagent_store::rusqlite::Connection::open(&path).unwrap();
    conn.execute_batch("CREATE TABLE legacy_data (value TEXT NOT NULL); INSERT INTO legacy_data VALUES ('kept')").unwrap();
    drop(conn);

    let store = Store::open(&path).unwrap();
    assert_eq!(store.propose_merge_suggestion("stub", "candidate", "phone", "evidence", 10).unwrap(), ProposeOutcome::Inserted);
    assert_eq!(
        store.with_conn(|conn| conn.query_row("SELECT value FROM legacy_data", [], |row| row.get::<_, String>(0))).unwrap(),
        "kept"
    );
}
