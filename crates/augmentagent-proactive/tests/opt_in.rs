//! #3672 — the dashboard's settings switch writes `config.proactive_enabled`;
//! this side reads it.

use augmentagent_proactive::ProactiveGateStore;
use augmentagent_store::Store;

#[test]
fn the_value_the_dashboard_writes_turns_nudges_on() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("agent.db")).unwrap();
    assert!(!store.proactive_opted_in(), "off without a config table");
    store
        .with_conn(|c| {
            // The dashboard's table (src/db.ts).
            c.execute_batch(
                "CREATE TABLE IF NOT EXISTS config (
                   key TEXT PRIMARY KEY, value TEXT NOT NULL, updatedAt INTEGER NOT NULL);",
            )
        })
        .unwrap();
    assert!(!store.proactive_opted_in(), "off by default");
    for (value, on) in [("1", true), ("0", false)] {
        store
            .with_conn(|c| {
                c.execute(
                    "INSERT INTO config (key, value, updatedAt) VALUES ('proactive_enabled', ?1, 0)
                     ON CONFLICT(key) DO UPDATE SET value = ?1",
                    [value],
                )
            })
            .unwrap();
        assert_eq!(store.proactive_opted_in(), on, "{value}");
    }
}
