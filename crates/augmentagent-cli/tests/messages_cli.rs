//! #1102 — `augmentagent messages reindex|check` against a real store file.

use std::path::Path;
use std::process::{Command, Output};

use augmentagent_store::{Email, Store};

fn run(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_augmentagent"))
        .current_dir(dir)
        .env("AUGMENTAGENT_DB", dir.join("agent.db"))
        .arg("messages")
        .args(args)
        .output()
        .unwrap()
}

fn json(out: &Output) -> serde_json::Value {
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap()
}

fn seed(db: &Path, n: usize) {
    let store = Store::open(db).unwrap();
    for i in 0..n {
        let platform = ["gmail", "imessage", "discord"][i % 3];
        store
            .upsert_email(&Email {
                message_id: format!("m{i}"),
                thread_id: Some(format!("t{}", i % 7)),
                from: format!("user{i}@example.com"),
                to: String::new(),
                cc: String::new(),
                attachments: vec![],
                subject: format!("subject {i}"),
                body: "body".into(),
                date: "2026-08-26T14:32:05-04:00".into(),
                account_entity_id: None,
                platform: platform.into(),
                kind: "dm".into(),
            })
            .unwrap();
    }
    // Rows written before the index existed have no queue entries.
    store
        .with_conn(|c| c.execute("DELETE FROM message_index_queue", []))
        .unwrap();
}

#[test]
fn check_fails_until_reindex_then_passes_and_rerun_is_a_noop() {
    let tmp = tempfile::tempdir().unwrap();
    seed(&tmp.path().join("agent.db"), 25);

    let before = run(tmp.path(), &["check"]);
    assert!(
        !before.status.success(),
        "check must fail on an unindexed store"
    );

    let dry = json(&run(tmp.path(), &["reindex", "--dry-run"]));
    let missing: i64 = dry["would_index"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["missing"].as_i64().unwrap())
        .sum();
    assert_eq!(missing, 25);
    assert!(
        !run(tmp.path(), &["check"]).status.success(),
        "dry run must not write"
    );

    let only_gmail = json(&run(
        tmp.path(),
        &["reindex", "--platform", "gmail", "--batch", "2"],
    ));
    assert_eq!(only_gmail["queued"], 9);
    assert_eq!(only_gmail["health"]["missing"], 16);

    let full = json(&run(tmp.path(), &["reindex", "--batch", "4"]));
    assert_eq!(full["queued"], 16);
    assert_eq!(full["health"]["missing"], 0);
    json(&run(tmp.path(), &["check"]));

    let again = json(&run(tmp.path(), &["reindex"]));
    assert_eq!(again["queued"], 0);
    assert_eq!(again["drained"]["indexed"], 0);
}

/// #2924 — a drafted message is never indexed, so nothing reports it missing.
#[test]
fn drafts_are_not_reported_as_missing() {
    let tmp = tempfile::tempdir().unwrap();
    let db = tmp.path().join("agent.db");
    seed(&db, 1);
    Store::open(&db)
        .unwrap()
        .with_conn(|c| {
            c.execute(
                "INSERT INTO emails (messageId, fromEmail, subject, firstSeenAt, platform, kind) \
                 VALUES ('imessage-compose:1', 'x@example.com', 's', 1, 'imessage', 'compose')",
                [],
            )
        })
        .unwrap();
    let dry = json(&run(tmp.path(), &["reindex", "--dry-run"]));
    let missing: i64 = dry["would_index"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["missing"].as_i64().unwrap())
        .sum();
    assert_eq!(missing, 1);
    json(&run(tmp.path(), &["reindex"]));
    assert!(run(tmp.path(), &["check"]).status.success());
}

#[cfg(target_os = "linux")]
#[test]
fn context_stdout_is_compact_when_prepared_evidence_is_large() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempfile::tempdir().unwrap();
    let wiki = tmp.path().join("wiki");
    std::fs::create_dir_all(wiki.join("about")).unwrap();
    std::fs::create_dir_all(wiki.join("people")).unwrap();
    std::fs::write(wiki.join("about/me.md"), "# Owner").unwrap();
    std::fs::write(
        wiki.join("people/synthetic.md"),
        "---\nidentities:\n  imessage: [synthetic@example.invalid]\n---\n# Synthetic",
    )
    .unwrap();
    let store = Store::open(tmp.path().join("agent.db")).unwrap();
    store
        .upsert_email_backfill(
            &Email {
                message_id: "source".into(),
                thread_id: Some("imessage:synthetic@example.invalid".into()),
                from: "synthetic@example.invalid".into(),
                to: String::new(),
                cc: String::new(),
                attachments: vec![],
                subject: "synthetic thread".into(),
                body: "synthetic context ".repeat(4_000),
                date: "2026-01-01T00:00:00Z".into(),
                account_entity_id: Some("imessage".into()),
                platform: "imessage".into(),
                kind: "dm".into(),
            },
            1,
        )
        .unwrap();
    let provider = tmp.path().join("synthetic-provider.sh");
    augmentagent_test_support::write_executable(
        &provider,
        "#!/bin/sh\nprintf '%s\\n' '{\"type\":\"assistant\",\"message\":{\"content\":[{\"type\":\"text\",\"text\":\"{\\\"action\\\":\\\"ready\\\",\\\"facts\\\":[],\\\"gaps\\\":[\\\"Synthetic gap.\\\"]}\"}]}}'\n",
    )
    .unwrap();
    std::fs::set_permissions(&provider, std::fs::Permissions::from_mode(0o700)).unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_augmentagent"))
        .current_dir(&wiki)
        .env("AUGMENTAGENT_DB", tmp.path().join("agent.db"))
        .env("WIKI_ROOT", &wiki)
        .env("AUGMENTAGENT_REASONER_CHAIN", "claude")
        .env("CLAUDE_CLI", provider)
        .env("XDG_STATE_HOME", tmp.path().join("state"))
        .env("XDG_CONFIG_HOME", tmp.path().join("config"))
        .args(["messages", "context", "--message-id", "source", "--request", "Reply"])
        .output()
        .unwrap();
    let result = json(&output);
    let stdout = String::from_utf8(output.stdout).unwrap();

    assert!(result["receipt_id"].as_str().unwrap().len() > 0);
    assert!(result.get("approval_context_notice").is_some());
    assert!(result.get("enabled").is_some());
    assert!(result.get("context").is_none());
    assert!(result.get("evidence").is_none());
    // JSON object member order is not part of this command's interface.
    assert!(stdout.len() < 2_000, "context output must not include prepared evidence");
}

#[test]
fn interrupted_backfill_resumes_from_the_persistent_queue() {
    let tmp = tempfile::tempdir().unwrap();
    let db = tmp.path().join("agent.db");
    seed(&db, 30);
    // Queue everything, drain only part of it (simulating a killed run).
    {
        let store = Store::open(&db).unwrap();
        augmentagent_messages::enqueue_stale(&store, None, std::time::Duration::ZERO).unwrap();
        augmentagent_messages::index::drain_batch(&store, 11).unwrap();
        let h = augmentagent_messages::check(&store).unwrap();
        assert_eq!((h.indexed, h.queued), (11, 19));
    }
    let done = json(&run(tmp.path(), &["reindex"]));
    assert_eq!(done["queued"], 0, "already-queued rows are not re-queued");
    assert_eq!(done["drained"]["indexed"], 19);
    assert_eq!(done["health"]["indexed"], 30);
    json(&run(tmp.path(), &["check"]));
}
