use augmentagent_store::Store;

fn store() -> (tempfile::TempDir, Store) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("data.db")).unwrap();
    (dir, store)
}

#[test]
fn failure_streak_counts_and_resets_on_ok() {
    let (_dir, store) = store();

    assert_eq!(store.outbound_observer_health("first@example.com").unwrap(), None);
    assert_eq!(
        store
            .record_outbound_poll_failure("first@example.com", "first failure", 10)
            .unwrap(),
        1
    );
    assert_eq!(
        store
            .record_outbound_poll_failure("first@example.com", "second failure", 20)
            .unwrap(),
        2
    );
    store.record_outbound_poll_ok("second@example.com", 25).unwrap();
    store.record_outbound_poll_ok("first@example.com", 30).unwrap();

    let first = store.outbound_observer_health("first@example.com").unwrap().unwrap();
    assert_eq!(first.consecutive_failures, 0);
    assert_eq!(first.last_ok_ms, Some(30));
    assert_eq!(first.last_failure_ms, Some(20));
    assert_eq!(first.last_error.as_deref(), Some("second failure"));

    let second = store.outbound_observer_health("second@example.com").unwrap().unwrap();
    assert_eq!(second.consecutive_failures, 0);
    assert_eq!(second.last_ok_ms, Some(25));
}

#[test]
fn errors_are_masked_and_capped() {
    let (_dir, store) = store();
    let error = format!("Authorization: Bearer sk-abcdefghijklmnop {}", "x".repeat(250));
    store.record_outbound_poll_failure("first@example.com", &error, 10).unwrap();

    let health = store.outbound_observer_health("first@example.com").unwrap().unwrap();
    let stored = health.last_error.unwrap();
    assert!(stored.contains("[REDACTED]"));
    assert!(!stored.contains("sk-abcdefghijklmnop"));
    assert!(stored.chars().count() <= 200);
}
