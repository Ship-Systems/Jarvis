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

/// A click exists only on the gateway connections open at that moment. The
/// relay writes it down; whichever daemon takes it first answers it.
#[test]
fn a_recorded_click_is_offered_until_a_process_takes_it() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("data.db")).unwrap();
    let t0 = 1_800_000_000_000;
    store.discord_record_click(9, "{\"a\":1}", t0).unwrap();
    store.discord_record_click(9, "{\"a\":1}", t0).unwrap();
    store.discord_record_click(10, "{\"a\":2}", t0 + 100).unwrap();
    assert_eq!(store.discord_untaken_clicks(t0).unwrap(), ["{\"a\":1}", "{\"a\":2}"]);
    assert!(store.discord_take_message(9, 7, t0).unwrap());
    assert_eq!(store.discord_untaken_clicks(t0).unwrap(), ["{\"a\":2}"]);
    // Discord gives up on a click after 3 s; older ones are not offered.
    assert!(store.discord_untaken_clicks(t0 + 101).unwrap().is_empty());
    // They hold what the owner saw and typed, so they are not kept.
    store.discord_record_click(11, "{}", t0 + 3_600_101).unwrap();
    assert!(store.discord_untaken_clicks(t0).unwrap().len() == 1);
}

#[test]
fn the_relay_and_the_daemon_see_each_other_ready() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("data.db")).unwrap();
    assert!(!store.discord_gateway_ready_since("relay", 5).unwrap());
    store.discord_gateway_ready("relay", 10).unwrap();
    assert!(store.discord_gateway_ready_since("relay", 10).unwrap());
    assert!(!store.discord_gateway_ready_since("relay", 11).unwrap());
    assert!(!store.discord_gateway_ready_since("daemon", 0).unwrap());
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

/// Discord waits 3 s for an unanswered click but 15 minutes for one the relay
/// acknowledged, so a slow start still finds it.
#[test]
fn an_acknowledged_click_is_offered_for_longer_but_still_only_once() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("data.db")).unwrap();
    let t0 = 1_800_000_000_000;
    store.discord_record_click(9, "a", t0).unwrap();
    store.discord_record_click(10, "b", t0).unwrap();
    store.discord_click_acknowledged(9).unwrap();
    assert_eq!(store.discord_untaken_clicks(t0 + 60_000).unwrap(), ["a"]);
    // Past the time Discord allows, nobody can answer it any more.
    assert!(store.discord_untaken_clicks(t0 + 15 * 60_000).unwrap().is_empty());
    assert!(store.discord_take_message(9, 0, t0).unwrap());
    assert!(store.discord_untaken_clicks(t0 + 60_000).unwrap().is_empty());
}
