//! Durable wiki-ingest jobs: claim, lease, retry, failure and purge rules.
use augmentagent_store::ingest_jobs::{IngestJobState, NewIngestJob, FAILED_RETENTION_MS};
use augmentagent_store::Store;

const LEASE: i64 = 120_000;
const MAX: i64 = 3;

fn store() -> (tempfile::TempDir, Store) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("d.db")).unwrap();
    (dir, store)
}

fn job<'a>(id: &'a str, trigger: &'a str, payload: &'a str) -> NewIngestJob<'a> {
    NewIngestJob {
        message_id: id,
        platform: "gmail",
        trigger,
        payload,
        schema_id: "wiki",
        wiki_root: "/wiki",
    }
}

#[test]
fn a_job_survives_reopen_and_leaves_only_on_success() {
    let (dir, store) = store();
    let id = store
        .enqueue_ingest_job(&job("m1", "sent", "{}"), 10)
        .unwrap();
    drop(store);
    let store = Store::open(dir.path().join("d.db")).unwrap();
    assert_eq!(
        store.due_ingest_jobs(10, 9).unwrap(),
        [(id.clone(), "m1".to_string())]
    );
    let claimed = store
        .claim_ingest_job(&id, "a", 10, LEASE, MAX)
        .unwrap()
        .unwrap();
    assert_eq!(
        (
            claimed.attempts,
            claimed.payload.as_str(),
            claimed.created_at_ms
        ),
        (1, "{}", 10)
    );
    assert!(store.finish_ingest_job(&id, "a").unwrap());
    assert!(store.ingest_jobs(9).unwrap().is_empty());
}

#[test]
fn identical_jobs_collapse_and_a_new_trigger_is_its_own_job() {
    let (_dir, store) = store();
    let a = store
        .enqueue_ingest_job(&job("m1", "drafted", "{}"), 1)
        .unwrap();
    assert_eq!(
        store
            .enqueue_ingest_job(&job("m1", "drafted", "{}"), 2)
            .unwrap(),
        a
    );
    let b = store
        .enqueue_ingest_job(&job("m1", "sent", "{}"), 3)
        .unwrap();
    assert_ne!(a, b);
    assert_eq!(store.ingest_jobs(9).unwrap().len(), 2);
    // Two jobs for one message never run at once: they edit the same pages.
    assert!(store
        .claim_ingest_job(&a, "x", 5, LEASE, MAX)
        .unwrap()
        .is_some());
    assert!(store
        .claim_ingest_job(&b, "y", 5, LEASE, MAX)
        .unwrap()
        .is_none());
    assert!(store.finish_ingest_job(&a, "x").unwrap());
    assert!(store
        .claim_ingest_job(&b, "y", 5, LEASE, MAX)
        .unwrap()
        .is_some());
}

#[test]
fn a_lease_is_exclusive_until_it_expires_and_a_late_owner_changes_nothing() {
    let (_dir, store) = store();
    let id = store
        .enqueue_ingest_job(&job("m1", "sent", "{}"), 0)
        .unwrap();
    store
        .claim_ingest_job(&id, "a", 0, LEASE, MAX)
        .unwrap()
        .unwrap();
    assert!(store
        .claim_ingest_job(&id, "b", LEASE - 1, LEASE, MAX)
        .unwrap()
        .is_none());
    assert!(store.renew_ingest_lease(&id, "a", LEASE).unwrap());
    assert!(
        store.due_ingest_jobs(LEASE, 9).unwrap().is_empty(),
        "a renewed lease holds"
    );
    let again = store
        .claim_ingest_job(&id, "b", LEASE + 1, LEASE, MAX)
        .unwrap()
        .unwrap();
    assert_eq!(again.attempts, 2, "an interrupted run counts as an attempt");
    assert!(!store.renew_ingest_lease(&id, "a", 9 * LEASE).unwrap());
    assert!(!store.finish_ingest_job(&id, "a").unwrap());
    assert_eq!(store.ingest_jobs(9).unwrap().len(), 1);
}

#[test]
fn retries_wait_then_stop_at_the_limit_with_a_visible_failed_row() {
    let (_dir, store) = store();
    let id = store
        .enqueue_ingest_job(&job("m1", "sent", "{}"), 0)
        .unwrap();
    for attempt in 1..=MAX {
        let now = attempt * 1_000;
        let claimed = store
            .claim_ingest_job(&id, "a", now, LEASE, MAX)
            .unwrap()
            .unwrap();
        assert_eq!(claimed.attempts, attempt);
        let state = store
            .retry_ingest_job(&id, "a", now, now + 500, MAX, "provider down")
            .unwrap();
        assert!(store
            .claim_ingest_job(&id, "a", now + 499, LEASE, MAX)
            .unwrap()
            .is_none());
        assert_eq!(
            state,
            if attempt < MAX {
                IngestJobState::Pending
            } else {
                IngestJobState::Failed
            }
        );
    }
    let row = store.ingest_jobs(9).unwrap().remove(0);
    assert_eq!(
        (row.state, row.attempts, row.last_error.as_str()),
        (IngestJobState::Failed, MAX, "provider down")
    );
    assert!(store
        .claim_ingest_job(&id, "a", i64::MAX / 2, LEASE, MAX)
        .unwrap()
        .is_none());
    // An explicit retry (or the same event arriving again) starts over.
    assert_eq!(store.retry_failed_ingest_jobs(50_000).unwrap(), 1);
    assert_eq!(
        store
            .claim_ingest_job(&id, "a", 50_000, LEASE, MAX)
            .unwrap()
            .unwrap()
            .attempts,
        1
    );
}

#[test]
fn a_job_that_keeps_killing_its_process_ends_failed() {
    let (_dir, store) = store();
    let id = store
        .enqueue_ingest_job(&job("m1", "sent", "{}"), 0)
        .unwrap();
    for n in 0..MAX {
        assert!(store
            .claim_ingest_job(&id, "a", n * 2 * LEASE, LEASE, MAX)
            .unwrap()
            .is_some());
    }
    assert!(store
        .claim_ingest_job(&id, "a", 9 * LEASE, LEASE, MAX)
        .unwrap()
        .is_none());
    let row = store.ingest_jobs(9).unwrap().remove(0);
    assert_eq!(row.state, IngestJobState::Failed);
    assert!(row.last_error.contains("interrupted"), "{}", row.last_error);
}

#[test]
fn withheld_jobs_lose_their_text_and_only_settled_rows_are_purged() {
    let (_dir, store) = store();
    let held = store
        .enqueue_ingest_job(&job("m1", "sent", "private text"), 0)
        .unwrap();
    let waiting = store
        .enqueue_ingest_job(&job("m2", "sent", "{}"), 0)
        .unwrap();
    store
        .claim_ingest_job(&held, "a", 0, LEASE, MAX)
        .unwrap()
        .unwrap();
    assert!(store.withhold_ingest_job(&held, "a", 5).unwrap());
    let stored: String = store
        .with_conn(|c| {
            c.query_row(
                "SELECT payload FROM ingest_jobs WHERE state='withheld'",
                [],
                |r| r.get(0),
            )
        })
        .unwrap();
    assert_eq!(stored, "");
    assert_eq!(
        store.retry_failed_ingest_jobs(6).unwrap(),
        0,
        "withheld is not retried"
    );
    assert_eq!(store.purge_ingest_jobs(4 + FAILED_RETENTION_MS).unwrap(), 0);
    assert_eq!(store.purge_ingest_jobs(6 + FAILED_RETENTION_MS).unwrap(), 1);
    let left = store.ingest_jobs(9).unwrap();
    assert_eq!(
        left.iter().map(|r| r.job_id.as_str()).collect::<Vec<_>>(),
        [waiting.as_str()]
    );
}

#[test]
fn stored_errors_are_masked_and_bounded() {
    let (_dir, store) = store();
    let token = format!("ghp_{}", "Fake0123456789Fake0123456789");
    let id = store
        .enqueue_ingest_job(&job("m1", "sent", "{}"), 0)
        .unwrap();
    store
        .claim_ingest_job(&id, "a", 0, LEASE, MAX)
        .unwrap()
        .unwrap();
    store
        .retry_ingest_job(
            &id,
            "a",
            0,
            1,
            MAX,
            &format!("{token} {}", "é".repeat(5_000)),
        )
        .unwrap();
    let error = store.ingest_jobs(9).unwrap().remove(0).last_error;
    assert!(
        !error.contains(&token) && error.chars().count() <= 500,
        "{error}"
    );
}

#[test]
fn a_claim_voids_the_log_baseline_of_other_jobs_for_the_message() {
    let (_dir, store) = store();
    let a = store
        .enqueue_ingest_job(&job("m1", "drafted", "{}"), 0)
        .unwrap();
    let b = store
        .enqueue_ingest_job(&job("m1", "sent", "{}"), 0)
        .unwrap();
    let c = store
        .enqueue_ingest_job(&job("m2", "sent", "{}"), 0)
        .unwrap();
    for id in [&a, &c] {
        store
            .claim_ingest_job(id, "t", 0, LEASE, MAX)
            .unwrap()
            .unwrap();
        store.set_ingest_log_mentions(id, "t", 4).unwrap();
        store.retry_ingest_job(id, "t", 0, 0, MAX, "x").unwrap();
    }
    store
        .claim_ingest_job(&b, "t", 0, LEASE, MAX)
        .unwrap()
        .unwrap();
    store.finish_ingest_job(&b, "t").unwrap();
    let baseline = |id: &str| {
        store
            .claim_ingest_job(id, "t", 1, LEASE, MAX)
            .unwrap()
            .unwrap()
            .log_mentions
    };
    assert_eq!((baseline(&a), baseline(&c)), (None, Some(4)));
}

#[test]
fn an_expired_holder_cannot_settle_once_another_job_for_the_message_ran() {
    let (_dir, store) = store();
    let a = store
        .enqueue_ingest_job(&job("m1", "drafted", "{}"), 0)
        .unwrap();
    let b = store
        .enqueue_ingest_job(&job("m1", "sent", "{}"), 0)
        .unwrap();
    store
        .claim_ingest_job(&a, "old", 0, LEASE, MAX)
        .unwrap()
        .unwrap();
    let late = LEASE + 1;
    store
        .claim_ingest_job(&b, "new", late, LEASE, MAX)
        .unwrap()
        .unwrap();
    assert!(!store.renew_ingest_lease(&a, "old", late + LEASE).unwrap());
    assert!(!store.finish_ingest_job(&a, "old").unwrap());
    store.finish_ingest_job(&b, "new").unwrap();
    assert!(store
        .claim_ingest_job(&a, "next", late, LEASE, MAX)
        .unwrap()
        .is_some());
}

/// The table is purely additive: an older build or the Node side, which know
/// nothing of it, see the same schema for everything else.
#[test]
fn the_table_changes_nothing_else_in_the_database() {
    let (dir, store) = store();
    let objects = |store: &Store| -> Vec<(String, String)> {
        store
            .with_conn(|c| {
                c.prepare("SELECT name, coalesce(sql, '') FROM sqlite_master ORDER BY name")?
                    .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                    .collect()
            })
            .unwrap()
    };
    let with = objects(&store);
    let ours = |name: &str| name.contains("ingest_jobs");
    assert!(!with
        .iter()
        .any(|(n, sql)| !ours(n) && sql.contains("ingest_jobs")));
    store
        .enqueue_ingest_job(&job("m1", "sent", "{}"), 0)
        .unwrap();
    store
        .with_conn(|c| c.execute_batch("DROP TABLE ingest_jobs"))
        .unwrap();
    let without = objects(&store);
    assert_eq!(
        with.iter()
            .filter(|(n, _)| !ours(n))
            .cloned()
            .collect::<Vec<_>>(),
        without
    );
    drop(store);
    // A database last opened by an older build gains the table on open.
    let store = Store::open(dir.path().join("d.db")).unwrap();
    assert_eq!(objects(&store), with);
}
