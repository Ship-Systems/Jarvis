//! #3677 — the page-based overdue-commitment rule is gone; the heartbeat
//! tracks promises. Rows it left behind still load, but leave the list.
use augmentagent_proactive::rules::default_scans;
use augmentagent_proactive::scan::SignalKind;
use augmentagent_store::Store;

#[test]
fn default_scans_do_not_include_stale_commitment() {
    let names: Vec<_> = default_scans().iter().map(|s| s.id().to_string()).collect();
    assert!(!names.iter().any(|n| n == "stale_commitment"), "{names:?}");
    assert!(names.iter().any(|n| n == "stale_contact"), "{names:?}");
}

#[test]
fn old_stale_commitment_rows_still_load() {
    let kind = SignalKind::parse("stale_commitment").expect("old rows name this kind");
    assert_eq!(kind.as_str(), "stale_commitment");
}

#[test]
fn stored_stale_commitment_signals_are_dismissed_once() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("agent.db");
    let store = Store::open(&path).unwrap();
    let add = |id: &str, kind: &str, status: &str| {
        store
            .with_conn(|c| {
                c.execute(
                    "INSERT INTO proactive_signals(id, kind, urgency, headline, detail, status, dedup_key, created_at_ms)
                     VALUES (?1, ?2, 'normal', 'h', 'd', ?3, ?1, 1)",
                    [id, kind, status],
                )
            })
            .unwrap();
    };
    for status in ["pending", "dispatched", "snoozed", "dismissed"] {
        add(&format!("old-{status}"), "stale_commitment", status);
    }
    add("other", "stale_contact", "pending");
    drop(store);

    for _ in 0..2 {
        let store = Store::open(&path).unwrap();
        let rows: Vec<(String, String)> = store
            .with_conn(|c| {
                c.prepare("SELECT id, status FROM proactive_signals ORDER BY id")?
                    .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                    .collect()
            })
            .unwrap();
        assert_eq!(rows.len(), 5, "history is kept");
        for (id, status) in rows {
            assert_eq!(status, if id == "other" { "pending" } else { "dismissed" }, "{id}");
        }
    }
}
