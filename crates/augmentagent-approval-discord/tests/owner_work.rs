//! A deploy must not cut off, refuse or lose an owner request: the daemon
//! waits for the work in flight, and only then stops taking more.
use augmentagent_approval_discord::owner_work::{Closed, OwnerWork};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

const SOFT: Duration = Duration::from_secs(1200);
const HARD: Duration = Duration::from_secs(600);

#[tokio::test(start_paused = true)]
async fn an_idle_daemon_closes_at_once_and_then_admits_nothing() {
    let work = OwnerWork::new();
    let start = tokio::time::Instant::now();
    assert_eq!(work.close_when_idle(|| false, SOFT, HARD).await, Closed::Idle);
    assert!(start.elapsed() < Duration::from_secs(1));
    assert!(work.admit().is_none(), "left for the next process, not half-started");
}

#[tokio::test(start_paused = true)]
async fn a_request_in_flight_finishes_and_new_ones_are_still_taken_meanwhile() {
    let work = Arc::new(OwnerWork::new());
    let first = work.admit().unwrap();
    let closing = tokio::spawn({ let work = work.clone(); async move { work.close_when_idle(|| false, SOFT, HARD).await } });
    tokio::time::sleep(Duration::from_secs(300)).await;
    assert!(!closing.is_finished(), "it waits for the running request");
    let second = work.admit().expect("still serving while it waits");
    drop(first);
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert!(!closing.is_finished(), "the second request is waited for too");
    drop(second);
    assert_eq!(closing.await.unwrap(), Closed::Idle);
    assert!(work.admit().is_none());
}

#[tokio::test(start_paused = true)]
async fn work_tracked_elsewhere_is_waited_for() {
    let work = Arc::new(OwnerWork::new());
    let call = Arc::new(AtomicBool::new(true));
    let closing = tokio::spawn({
        let (work, call) = (work.clone(), call.clone());
        async move { work.close_when_idle(move || call.load(Ordering::SeqCst), SOFT, HARD).await }
    });
    tokio::time::sleep(Duration::from_secs(60)).await;
    assert!(!closing.is_finished(), "a phone call is in progress");
    call.store(false, Ordering::SeqCst);
    assert_eq!(closing.await.unwrap(), Closed::Idle);
}

/// The documented limit: a request that never ends cannot block deploys for
/// good. New work stops first, and what is running gets a further grace.
#[tokio::test(start_paused = true)]
async fn a_request_that_never_ends_only_holds_the_stop_to_the_budget() {
    let work = Arc::new(OwnerWork::new());
    let _stuck = work.admit().unwrap();
    let start = tokio::time::Instant::now();
    let closing = tokio::spawn({ let work = work.clone(); async move { work.close_when_idle(|| false, SOFT, HARD).await } });
    tokio::time::sleep(SOFT + Duration::from_secs(5)).await;
    assert!(work.admit().is_none(), "past the soft budget new work is left for the next process");
    assert!(!closing.is_finished());
    assert_eq!(closing.await.unwrap(), Closed::StillRunning(1));
    assert!(start.elapsed() >= SOFT + HARD && start.elapsed() < SOFT + HARD + Duration::from_secs(5));
}

#[tokio::test(start_paused = true)]
async fn a_button_click_after_closing_still_counts_and_the_exit_waits_for_it() {
    let work = Arc::new(OwnerWork::new());
    work.close_when_idle(|| false, SOFT, HARD).await;
    let click = work.track();
    let idle = tokio::spawn({ let work = work.clone(); async move { work.wait_idle(Duration::from_secs(30)).await } });
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert!(!idle.is_finished());
    drop(click);
    assert!(idle.await.unwrap());
}

#[tokio::test(start_paused = true)]
async fn a_panicking_request_does_not_hold_the_stop_open() {
    let work = Arc::new(OwnerWork::new());
    let guard = work.admit().unwrap();
    let _ = tokio::spawn(async move { let _guard = guard; panic!("synthetic") }).await;
    assert_eq!(work.close_when_idle(|| false, SOFT, HARD).await, Closed::Idle);
}

#[tokio::test(start_paused = true)]
async fn waiting_for_quiet_does_not_close_the_door() {
    let work = Arc::new(OwnerWork::new());
    let running = work.admit().unwrap();
    assert!(!work.wait_quiet(|| false, Duration::from_secs(10)).await);
    drop(running);
    assert!(work.wait_quiet(|| false, Duration::from_secs(10)).await);
    assert!(work.admit().is_some());
}
