use augmentagent_store::alert_stats::{AssessmentOutcome, DeclineReason};
use augmentagent_store::owner_alerts::{NewOwnerAlert, Urgency};
use augmentagent_store::Store;

const DAY: i64 = 86_400_000;

fn stats(dir: &std::path::Path, args: &[&str]) -> std::process::Output {
    std::process::Command::new(env!("CARGO_BIN_EXE_augmentagent"))
        .current_dir(dir)
        .env("AUGMENTAGENT_ALERT_TIMEZONE", "UTC")
        .args(["--db", "test.db", "imessage", "alerts", "stats"])
        .args(args)
        .output()
        .unwrap()
}

#[test]
fn table_and_json_report_the_same_counts_and_nothing_private() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("test.db")).unwrap();
    let now = chrono::Utc::now().timestamp_millis();
    for (id, source, outcome, at) in [
        (
            "secret-message-1",
            "gmail",
            AssessmentOutcome::Declined(DeclineReason::NoRequest),
            now,
        ),
        ("secret-message-2", "gmail", AssessmentOutcome::Alerted, now),
        (
            "secret-message-3",
            "discord",
            AssessmentOutcome::Declined(DeclineReason::NotUrgent),
            now - 2 * DAY,
        ),
    ] {
        store
            .record_owner_alert_assessment(id, source, outcome, at)
            .unwrap();
    }
    store
        .insert_owner_alert(
            &NewOwnerAlert {
                id: "gmail:secret-message-2",
                source_url: "https://example.test/secret",
                sender: "Secret <secret@example.test>",
                action: "secret action",
                reason: "secret reason",
                urgency: Urgency::High,
                due_at_ms: None,
                timezone: "UTC",
                meeting_id: None,
                expires_at_ms: now + DAY,
                text_after_ms: now + DAY,
            },
            now,
        )
        .unwrap();
    drop(store);

    let out = stats(dir.path(), &["--days", "4", "--json"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let json = String::from_utf8(out.stdout).unwrap();
    let report: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert_eq!(
        (report["version"].as_i64(), report["timezone"].as_str()),
        (Some(1), Some("UTC"))
    );
    let days = report["days"].as_array().unwrap();
    assert_eq!(days.len(), 4);
    // Midnight may pass between seeding and reading; count across days.
    let rows: Vec<_> = days
        .iter()
        .flat_map(|d| d["sources"].as_array().unwrap())
        .collect();
    let total = |key: &str| rows.iter().map(|r| r[key].as_u64().unwrap()).sum::<u64>();
    assert_eq!(
        (
            rows.len(),
            total("assessed"),
            total("declined"),
            total("alerts_high")
        ),
        (2, 3, 2, 1)
    );

    let out = stats(dir.path(), &["--days", "4"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let table = String::from_utf8(out.stdout).unwrap();
    assert!(
        table.contains("1 (no_request 1)") && table.contains("1 (not_urgent 1)"),
        "{table}"
    );
    assert_eq!(table.matches("no activity").count(), 2, "{table}");
    assert_eq!(
        table.lines().count(),
        2 + 4,
        "one row per day and source: {table}"
    );
    for text in [&json, &table] {
        assert!(
            !text.to_lowercase().contains("secret") && !text.contains("example.test"),
            "{text}"
        );
    }
    assert!(!stats(dir.path(), &["--days", "0"]).status.success());
    assert!(!stats(dir.path(), &["--days", "91"]).status.success());
}
