use augmentagent_store::{Email, Store};
fn mail(id: &str) -> Email {
    Email {
        message_id: format!("imessage-compose:{id}"),
        thread_id: Some("imessage:+15555550100".into()),
        from: "Synthetic Jane <+15555550100>".into(),
        to: "+15555550100".into(),
        cc: String::new(),
        attachments: vec![],
        subject: "hello".into(),
        body: "hello".into(),
        date: "2026-10-30T12:00:00Z".into(),
        account_entity_id: Some("imessage".into()),
        platform: "imessage".into(),
        kind: "compose".into(),
    }
}
#[test]
fn concurrent_composes_leave_exactly_one_pending_and_no_outbox() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("test.db");
    let stores: Vec<_> = (0..4).map(|_| Store::open(&path).unwrap()).collect();
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(4));
    let jobs: Vec<_> = stores
        .into_iter()
        .enumerate()
        .map(|(n, store)| {
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                barrier.wait();
                store
                    .create_imessage_compose(&mail(&n.to_string()), "hello")
                    .unwrap()
            })
        })
        .collect();
    for job in jobs {
        job.join().unwrap();
    }
    let store = Store::open(&path).unwrap();
    assert_eq!(store.pending_actions().unwrap().len(), 1);
    assert!(store.list_imessage_outbox(10).unwrap().is_empty());
    assert!(
        store.pending_actions_for_reconcile().unwrap().is_empty(),
        "owner composes are not inbound replies for stale reconciliation"
    );
}
/// #3485 — a revised compose replaces every pending card on the conversation,
/// so each receipt the owner linked to them follows, in append order, and
/// re-linking one to the replacement stays a successful no-op.
#[test]
fn compose_replacement_carries_receipts_from_every_superseded_card() {
    use augmentagent_store::ActionStatus;
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("test.db")).unwrap();
    store.with_conn(|c| c.execute("INSERT INTO emails(messageId,threadId,fromEmail,subject,body,firstSeenAt,platform,accountEntityId,kind) VALUES ('imessage:+15555550100:7','imessage:+15555550100','Synthetic Jane','iMessage: Jane','inbound',1,'imessage','imessage','dm')",[])).unwrap();
    let (original, _) = store
        .create_imessage_compose(&mail("old"), "original")
        .unwrap();
    let reply = store
        .log_action("imessage:+15555550100:7", Some("imessage:+15555550100"), "Synthetic Jane", "iMessage: Jane", None, Some("auto draft"), ActionStatus::Pending)
        .unwrap();
    let bodies = [
        serde_json::json!({"version": 1, "note": "first"}),
        serde_json::json!({"version": 1, "note": "second"}),
        serde_json::json!({"version": 1, "note": "inbound"}),
    ];
    let receipts = [
        store
            .save_draft_context_receipt("imessage-compose:old", &bodies[0])
            .unwrap(),
        store
            .save_draft_context_receipt("imessage-compose:old", &bodies[1])
            .unwrap(),
        store
            .save_draft_context_receipt("imessage:+15555550100:7", &bodies[2])
            .unwrap(),
    ];
    for (receipt, action) in receipts.iter().zip([&original, &original, &reply]) {
        assert!(store.attach_draft_context_receipt(receipt, action).unwrap());
    }

    let (replacement, superseded) = store
        .create_imessage_compose(&mail("new"), "replacement")
        .unwrap();

    assert_eq!(superseded.len(), 2);
    assert!(superseded.contains(&original) && superseded.contains(&reply));
    assert!(store.draft_context_receipts(&original).unwrap().is_empty());
    assert!(store.draft_context_receipts(&reply).unwrap().is_empty());
    assert_eq!(
        store.draft_context_receipts(&replacement).unwrap(),
        bodies.iter().map(|b| b.to_string()).collect::<Vec<_>>()
    );
    for receipt in &receipts {
        assert!(store
            .attach_draft_context_receipt(receipt, &replacement)
            .unwrap());
    }
    assert_eq!(store.draft_context_receipts(&replacement).unwrap().len(), 3);
}

/// Only the cards this compose replaced hand their evidence over: another
/// account's conversation keeps its receipt and an unlinked one stays loose.
#[test]
fn compose_replacement_leaves_other_conversations_and_unlinked_receipts_alone() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("test.db")).unwrap();
    let (original, _) = store
        .create_imessage_compose(&mail("old"), "original")
        .unwrap();
    let carried = store
        .save_draft_context_receipt("imessage-compose:old", &serde_json::json!({"version": 1}))
        .unwrap();
    assert!(store
        .attach_draft_context_receipt(&carried, &original)
        .unwrap());
    store
        .save_draft_context_receipt(
            "imessage-compose:old",
            &serde_json::json!({"version": 1, "note": "unlinked"}),
        )
        .unwrap();
    let elsewhere = Email {
        message_id: "imessage-compose:other".into(),
        thread_id: Some("imessage:+15555550199".into()),
        from: "Synthetic Sam <+15555550199>".into(),
        to: "+15555550199".into(),
        account_entity_id: Some("second-account".into()),
        ..mail("other")
    };
    let (other, _) = store.create_imessage_compose(&elsewhere, "other").unwrap();
    let other_receipt = store
        .save_draft_context_receipt(
            "imessage-compose:other",
            &serde_json::json!({"version": 1, "note": "other"}),
        )
        .unwrap();
    assert!(store
        .attach_draft_context_receipt(&other_receipt, &other)
        .unwrap());

    let (replacement, superseded) = store
        .create_imessage_compose(&mail("new"), "replacement")
        .unwrap();

    assert_eq!(superseded, vec![original.clone()]);
    assert!(store.draft_context_receipts(&original).unwrap().is_empty());
    assert_eq!(store.draft_context_receipts(&replacement).unwrap().len(), 1);
    assert_eq!(store.draft_context_receipts(&other).unwrap().len(), 1);
}

#[test]
fn failed_insert_rolls_back_email_and_supersession() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("test.db")).unwrap();
    let (original, _) = store
        .create_imessage_compose(&mail("old"), "original")
        .unwrap();
    let receipt = store
        .save_draft_context_receipt("imessage-compose:old", &serde_json::json!({"version": 1}))
        .unwrap();
    assert!(store
        .attach_draft_context_receipt(&receipt, &original)
        .unwrap());
    store.with_conn(|c|c.execute_batch("CREATE TRIGGER reject_compose BEFORE INSERT ON actions BEGIN SELECT RAISE(ABORT,'injected failure'); END;")).unwrap();
    assert!(store
        .create_imessage_compose(&mail("new"), "replacement")
        .is_err());
    assert_eq!(
        store
            .get_action_with_email(&original)
            .unwrap()
            .unwrap()
            .action
            .status,
        "pending"
    );
    assert_eq!(store.draft_context_receipts(&original).unwrap().len(), 1);
    let count: i64 = store
        .with_conn(|c| {
            c.query_row(
                "SELECT count(*) FROM emails WHERE messageId='imessage-compose:new'",
                [],
                |r| r.get(0),
            )
        })
        .unwrap();
    assert_eq!(count, 0);
}

/// The hand-over rides the same transaction: if it fails the owner keeps the
/// card they already have, receipt and all.
#[test]
fn failed_receipt_transfer_rolls_back_compose_replacement() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("test.db")).unwrap();
    let (original, _) = store
        .create_imessage_compose(&mail("old"), "original")
        .unwrap();
    let receipt = store
        .save_draft_context_receipt("imessage-compose:old", &serde_json::json!({"version": 1}))
        .unwrap();
    assert!(store
        .attach_draft_context_receipt(&receipt, &original)
        .unwrap());
    store.with_conn(|c|c.execute_batch("CREATE TRIGGER reject_transfer BEFORE UPDATE OF action_id ON draft_context_receipts BEGIN SELECT RAISE(ABORT,'injected failure'); END;")).unwrap();
    assert!(store
        .create_imessage_compose(&mail("new"), "replacement")
        .is_err());
    assert_eq!(
        store
            .get_action_with_email(&original)
            .unwrap()
            .unwrap()
            .action
            .status,
        "pending"
    );
    assert_eq!(store.draft_context_receipts(&original).unwrap().len(), 1);
    assert_eq!(store.pending_actions().unwrap().len(), 1);
}

#[test]
fn restoring_an_older_compose_replaces_the_current_pending_compose() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("test.db")).unwrap();
    let (old, _) = store
        .create_imessage_compose(&mail("old"), "old owner text")
        .unwrap();
    let (new, _) = store
        .create_imessage_compose(&mail("new"), "new owner text")
        .unwrap();
    assert!(store.recompose_action(&old, "discord").unwrap());
    assert_eq!(
        store
            .pending_action_ids_for_thread_kind("imessage:+15555550100", "compose")
            .unwrap(),
        vec![old.clone()]
    );
    let restored = store.get_action_with_email(&old).unwrap().unwrap();
    assert_eq!(restored.email.kind, "compose");
    assert_eq!(
        restored.action.draft_body.as_deref(),
        Some("old owner text")
    );
    assert_eq!(
        store
            .get_action_with_email(&new)
            .unwrap()
            .unwrap()
            .action
            .status,
        "superseded"
    );
    assert!(!store.recompose_action(&old, "discord").unwrap());
    assert!(store.list_imessage_outbox(10).unwrap().is_empty());
}

/// A compose the owner starts is their reply now: it replaces the auto-drafted
/// reply card on the same conversation (duplicate Charlotte cards, 2026-11-28),
/// but never a scheduled send or another conversation's card.
#[test]
fn compose_replaces_a_pending_reply_card_on_the_same_conversation_only() {
    use augmentagent_store::ActionStatus;
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("test.db")).unwrap();
    let reply = store
        .log_action("imessage:+15555550100:7", Some("imessage:+15555550100"), "Synthetic Jane", "iMessage: Jane", None, Some("auto draft"), ActionStatus::Pending)
        .unwrap();
    let other = store
        .log_action("imessage:+15555550199:3", Some("imessage:+15555550199"), "Synthetic Sam", "iMessage: Sam", None, Some("other chat"), ActionStatus::Pending)
        .unwrap();
    let scheduled = store
        .log_action("imessage:+15555550100:8", Some("imessage:+15555550100"), "Synthetic Jane", "iMessage: Jane", None, Some("queued"), ActionStatus::Pending)
        .unwrap();
    store.with_conn(|c| c.execute("UPDATE actions SET scheduledAtMs = 1 WHERE id = ?1", [&scheduled])).unwrap();

    let (compose, superseded) = store.create_imessage_compose(&mail("owner"), "owner text").unwrap();

    assert_eq!(superseded, vec![reply.clone()]);
    let status = |id: &str| store.get_action_with_email(id).unwrap().unwrap().action.status;
    assert_eq!(status(&reply), "superseded");
    assert_eq!(status(&other), "pending");
    assert_eq!(status(&scheduled), "pending");
    assert_eq!(status(&compose), "pending");
}

/// A redraft that lands after its card was replaced must not reopen it.
#[test]
fn revise_pending_action_refuses_a_superseded_card() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("test.db")).unwrap();
    let (first, _) = store.create_imessage_compose(&mail("first"), "first").unwrap();
    store.create_imessage_compose(&mail("second"), "second").unwrap();
    assert!(!store.revise_pending_action(&first, "late redraft").unwrap());
    let row = store.get_action_with_email(&first).unwrap().unwrap().action;
    assert_eq!(row.status, "superseded");
    assert_ne!(row.draft_body.as_deref(), Some("late redraft"));
}

/// Dashboard approval links: a card created inside a web turn records the
/// turn; outside one (or with a malformed value) nothing is recorded.
#[test]
fn a_card_created_in_a_web_turn_records_its_origin() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("test.db")).unwrap();
    let origin = |id: &str| -> Option<String> {
        store
            .with_conn(|c| {
                use augmentagent_store::rusqlite::OptionalExtension;
                c.query_row("SELECT session FROM action_origins WHERE action_id = ?1", [id], |r| r.get(0)).optional()
            })
            .unwrap()
    };
    std::env::set_var("AUGMENTAGENT_ORIGIN_SESSION", "web:thread-1:turn-9");
    let (linked, _) = store.create_imessage_compose(&mail("linked"), "hi").unwrap();
    std::env::set_var("AUGMENTAGENT_ORIGIN_SESSION", "discord:123");
    let (other, _) = store.create_imessage_compose(&mail("other"), "hi").unwrap();
    std::env::remove_var("AUGMENTAGENT_ORIGIN_SESSION");
    assert_eq!(origin(&linked).as_deref(), Some("web:thread-1:turn-9"));
    assert_eq!(origin(&other), None, "only web turns are linked");
}
