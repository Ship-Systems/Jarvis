use augmentagent_store::{DeclaredLoop, Store, UpsertOutcome};

fn declared_loop() -> DeclaredLoop {
    DeclaredLoop {
        key: "morning-brief".into(),
        prompt: "Prepare briefing".into(),
        interval_secs: 300,
        cron_expr: None,
        tz: None,
        model_profile: Some("codex".into()),
        channel: "discord".into(),
        channel_ref: "channel-1".into(),
        enabled: true,
        nag_until_ack: false,
    }
}

#[test]
fn upsert_creates_then_is_idempotent() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("test.db")).unwrap();
    let declaration = declared_loop();

    let id = match store
        .upsert_declared_user_loop("owner-1", &declaration, 100)
        .unwrap()
    {
        UpsertOutcome::Created(id) => id,
        other => panic!("expected creation, got {other:?}"),
    };
    let created = store.list_declared_user_loops("owner-1").unwrap();
    assert_eq!(created.len(), 1);
    assert_eq!(created[0].id, id);
    assert_eq!(created[0].updated_at_ms, 100);

    assert_eq!(
        store
            .upsert_declared_user_loop("owner-1", &declaration, 200)
            .unwrap(),
        UpsertOutcome::Unchanged(id)
    );
    assert_eq!(
        store.list_declared_user_loops("owner-1").unwrap()[0].updated_at_ms,
        100
    );
}

#[test]
fn upsert_updates_changed_fields_only() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("test.db")).unwrap();
    let mut declaration = declared_loop();
    let id = match store
        .upsert_declared_user_loop("owner-1", &declaration, 100)
        .unwrap()
    {
        UpsertOutcome::Created(id) => id,
        other => panic!("expected creation, got {other:?}"),
    };

    declaration.prompt = "Updated briefing".into();
    declaration.enabled = false;
    declaration.nag_until_ack = true;
    assert_eq!(
        store
            .upsert_declared_user_loop("owner-1", &declaration, 200)
            .unwrap(),
        UpsertOutcome::Updated {
            id: id.clone(),
            fields: vec!["prompt", "status", "nag_until_ack"],
        }
    );
    let row = store.list_declared_user_loops("owner-1").unwrap().remove(0);
    assert_eq!(row.prompt, "Updated briefing");
    assert_eq!(row.status, "stopped");
    assert!(row.nag_until_ack);
    assert_eq!(row.updated_at_ms, 200);
}

#[test]
fn chat_created_loops_are_never_touched_by_upsert() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("test.db")).unwrap();
    let chat_id = store
        .create_user_loop("owner-1", "discord", "chat-1", 60, "Chat loop", None, None, None)
        .unwrap();

    let declared_id = match store
        .upsert_declared_user_loop("owner-1", &declared_loop(), 100)
        .unwrap()
    {
        UpsertOutcome::Created(id) => id,
        other => panic!("expected creation, got {other:?}"),
    };
    let declared = store.list_declared_user_loops("owner-1").unwrap();
    assert_eq!(declared.len(), 1);
    assert_eq!(declared[0].id, declared_id);
    assert_ne!(declared[0].id, chat_id);

    let loops = store.list_user_loops("owner-1").unwrap();
    assert!(loops.iter().any(|loop_| loop_.id == chat_id && loop_.declared_key.is_none()));
}
