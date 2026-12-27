//! Which Discord messages the daemon has taken, so a message sent while no
//! process was connected is found and answered exactly once.
use augmentagent_store::Store;

const HOUR: i64 = 3_600_000;

#[test]
fn a_message_is_taken_once_even_by_another_process() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("data.db");
    let old = Store::open(&path).unwrap();
    assert!(old.discord_take_message(42, 7, 1_000).unwrap());
    assert!(!old.discord_take_message(42, 7, 1_001).unwrap());
    let next = Store::open(&path).unwrap();
    assert!(!next.discord_take_message(42, 7, 2_000).unwrap());
    assert!(next.discord_message_taken(42).unwrap());
    assert!(!next.discord_message_taken(43).unwrap());
}

/// The first start with this feature has no receipts for messages the
/// previous build already answered, so it must not look behind itself.
#[test]
fn the_first_start_replays_nothing_and_later_ones_look_back_a_bounded_time() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("data.db")).unwrap();
    let t0 = 1_800_000_000_000;
    assert_eq!(store.discord_catch_up_since(t0, HOUR).unwrap(), t0);
    assert_eq!(store.discord_catch_up_since(t0 + 60_000, HOUR).unwrap(), t0);
    assert_eq!(store.discord_catch_up_since(t0 + 5 * HOUR, HOUR).unwrap(), t0 + 4 * HOUR);
}

#[test]
fn receipts_outlive_the_look_back_but_not_forever() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("data.db")).unwrap();
    let t0 = 1_800_000_000_000;
    store.discord_take_message(1, 7, t0).unwrap();
    store.discord_take_message(2, 7, t0 + 48 * HOUR).unwrap();
    assert!(store.discord_message_taken(1).unwrap());
    store.discord_take_message(3, 7, t0 + 24 * 8 * HOUR).unwrap();
    assert!(!store.discord_message_taken(1).unwrap());
    assert!(store.discord_message_taken(2).unwrap());
}

/// #390 — a message waiting behind a running turn is given back, so a process
/// that dies before answering it leaves it for the next one.
#[test]
fn a_released_message_can_be_taken_again_exactly_once() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("t.db")).unwrap();
    assert!(store.discord_take_message(42, 7, 1_000).unwrap());
    store.discord_release_message(42).unwrap();
    assert!(!store.discord_message_taken(42).unwrap());
    assert!(store.discord_take_message(42, 7, 2_000).unwrap());
    assert!(!store.discord_take_message(42, 7, 2_001).unwrap());
    store.discord_release_message(99).unwrap();
}
