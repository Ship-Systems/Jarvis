//! #1702 — `augmentagent team-coverage report|review|gate` against an
//! isolated store. Synthetic data only.
use std::process::Command;

use augmentagent_store::team_coverage::TeamCoverageDecision;
use augmentagent_store::{ActionStatus, Email, Store};

fn cli(home: &std::path::Path) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_augmentagent"));
    c.env_clear().env("HOME", home).env("PATH", "/usr/bin:/bin").current_dir(home);
    c
}

#[test]
fn report_review_and_gate_round_trip() {
    let home = tempfile::tempdir().unwrap();
    {
        let store = Store::open(home.path().join("data.db")).unwrap();
        let now = chrono::Utc::now().timestamp_millis();
        store
            .record_team_coverage_decision(&TeamCoverageDecision {
                action_id: "act-1".into(),
                mode: "shadow".into(),
                teammate: "Ana".into(),
                covering_message_id: "m-1".into(),
                thread_id: "T1".into(),
                covered_at_ms: now - 1_000,
                decided_at_ms: now,
            })
            .unwrap();
    }
    let out = cli(home.path()).args(["team-coverage", "report", "--json"]).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["rows"][0]["action_id"], "act-1");
    assert_eq!(v["rows"][0]["teammate"], "Ana");
    assert_eq!(v["rows"][0]["review"], serde_json::Value::Null);
    assert_eq!(v["summary"]["decisions"], 1);
    assert!(v.get("gate").is_none());

    // Unknown decision / verdict fail loudly.
    assert!(!cli(home.path()).args(["team-coverage", "review", "nope", "correct"]).output().unwrap().status.success());
    assert!(!cli(home.path()).args(["team-coverage", "review", "act-1", "maybe"]).output().unwrap().status.success());

    let ok = cli(home.path()).args(["team-coverage", "review", "act-1", "correct"]).output().unwrap();
    assert!(ok.status.success());
    let text = cli(home.path()).args(["team-coverage", "report"]).output().unwrap();
    let text = String::from_utf8_lossy(&text.stdout);
    assert!(text.contains("act-1"), "{text}");
    assert!(text.contains("team-coverage: 1 decision(s), 1 reviewed, 0 wrong, 0 replied-anyway"), "{text}");

    // The rollout gate is gone: the rule is on by default.
    assert!(!cli(home.path()).args(["team-coverage", "gate"]).output().unwrap().status.success());
}

/// #2326: a WhatsApp decision can be told apart in the report without reading
/// any message, and a shadow decision leaves its card for the owner.
#[test]
fn whatsapp_shadow_decisions_are_reported_and_leave_the_card_pending() {
    let home = tempfile::tempdir().unwrap();
    let store = Store::open(home.path().join("data.db")).unwrap();
    let now = chrono::Utc::now().timestamp_millis();
    let decide = |id: &str, platform: &str, mode: &str, covering: &str| {
        let email = Email {
            message_id: format!("{platform}-message"),
            thread_id: Some(format!("{platform}-thread")),
            from: "Sam <12025550122@s.whatsapp.net>".into(),
            to: String::new(),
            cc: String::new(),
            attachments: vec![],
            subject: String::new(),
            body: "PRIVATE_BODY_CANARY".into(),
            date: "2026-11-01T12:00:00Z".into(),
            account_entity_id: None,
            platform: platform.into(),
            kind: "dm".into(),
        };
        store.upsert_email(&email).unwrap();
        let action = store
            .log_action(&email.message_id, email.thread_id.as_deref(), &email.from, "", Some(&email.body), Some("PRIVATE_DRAFT_CANARY"), ActionStatus::Pending)
            .unwrap();
        store
            .record_team_coverage_decision(&TeamCoverageDecision {
                action_id: action.clone(),
                mode: mode.into(),
                teammate: id.into(),
                covering_message_id: covering.into(),
                thread_id: format!("{platform}-thread"),
                covered_at_ms: now - 1_000,
                decided_at_ms: now,
            })
            .unwrap();
        action
    };
    let whatsapp = decide("Ana", "whatsapp", "shadow", "whatsapp-history:120363000000000001@g.us:7");
    let slack = decide("Ben", "slack", "live", "C1:2");

    let out = cli(home.path()).args(["team-coverage", "report", "--json"]).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(!text.contains("CANARY"), "{text}");
    let report: serde_json::Value = serde_json::from_str(&text).unwrap();
    let row = |action: &str| {
        report["rows"].as_array().unwrap().iter().find(|row| row["action_id"] == action).unwrap().clone()
    };
    let shown = row(&whatsapp);
    assert_eq!(
        (shown["platform"].as_str(), shown["mode"].as_str(), shown["teammate"].as_str(), shown["covering_message_id"].as_str()),
        (Some("whatsapp"), Some("shadow"), Some("Ana"), Some("whatsapp-history:120363000000000001@g.us:7"))
    );
    assert_eq!((row(&slack)["platform"].as_str(), row(&slack)["mode"].as_str()), (Some("slack"), Some("live")));
    let card = store.get_action_with_email(&whatsapp).unwrap().unwrap();
    assert_eq!(card.action.status, "pending");
}
