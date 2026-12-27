use crate::{whatsapp_cli::run, Cli, Cmd, WhatsappOp};
use augmentagent_store::{Store, SubscriptionMode};
use clap::Parser;

const DEVICE: &str = "15551234567:3@s.whatsapp.net";
const PERSON: &str = "15551234567@s.whatsapp.net";
const GROUP: &str = "120363001234567890@g.us";

fn op(args: &[&str]) -> WhatsappOp {
    match Cli::try_parse_from(["augmentagent", "whatsapp"].iter().chain(args))
        .unwrap()
        .cmd
    {
        Cmd::Whatsapp { op } => op,
        _ => unreachable!(),
    }
}

fn store() -> (tempfile::TempDir, Store) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("test.db")).unwrap();
    (dir, store)
}

#[test]
fn subscribe_then_list_then_unsubscribe_round_trips() {
    let (_dir, store) = store();
    let list = |json: bool| {
        run(
            &store,
            &op(&[
                "subscriptions",
                "--json",
                if json { "true" } else { "false" },
            ]),
        )
        .unwrap()
    };
    assert_eq!(list(false), "No WhatsApp subscriptions.");
    run(&store, &op(&["subscribe", GROUP, "--mode", "priority"])).unwrap();
    let printed = run(
        &store,
        &op(&["subscribe", GROUP, "--mode", "digest", "--name", "Ski trip"]),
    )
    .unwrap();
    let id = printed.split('\t').next().unwrap().to_string();
    assert!(printed.contains("digest"), "{printed}");

    let subs = store.list_active_subscriptions("whatsapp").unwrap();
    assert_eq!(subs.len(), 1, "a second subscribe changes the mode");
    assert_eq!(
        (subs[0].channel_id.as_str(), subs[0].mode),
        (GROUP, SubscriptionMode::Digest)
    );
    assert!(list(false).contains("Ski trip"));
    let rows: serde_json::Value = serde_json::from_str(&list(true)).unwrap();
    assert_eq!(rows[0]["id"], id.as_str());

    let other = store
        .upsert_subscription("slack", "C1", "general", SubscriptionMode::Digest, None)
        .unwrap()
        .id;
    assert!(
        run(&store, &op(&["unsubscribe", &other])).is_err(),
        "another platform's subscription"
    );
    assert_eq!(store.list_active_subscriptions("slack").unwrap().len(), 1);
    run(&store, &op(&["unsubscribe", &id])).unwrap();
    assert!(store
        .list_active_subscriptions("whatsapp")
        .unwrap()
        .is_empty());
    assert!(
        run(&store, &op(&["unsubscribe", &id])).is_err(),
        "already gone"
    );
}

#[test]
fn allow_and_deny_inbound_use_the_bare_jid() {
    let (_dir, store) = store();
    run(&store, &op(&["allow-inbound", DEVICE])).unwrap();
    assert_eq!(store.list_whatsapp_policy(false).unwrap().0, [PERSON]);
    assert!(store.is_whatsapp_inbound_allowed(PERSON).unwrap());
    run(&store, &op(&["deny-inbound", DEVICE])).unwrap();
    assert!(!store.is_whatsapp_inbound_allowed(PERSON).unwrap());
    run(&store, &op(&["allow-outbound", DEVICE])).unwrap();
    assert!(store.is_whatsapp_outbound_allowed(PERSON).unwrap());
    run(&store, &op(&["deny-outbound", DEVICE])).unwrap();
    assert!(!store.is_whatsapp_outbound_allowed(PERSON).unwrap());
    run(&store, &op(&["subscribe", DEVICE, "--mode", "store_only"])).unwrap();
    assert_eq!(
        store.list_active_subscriptions("whatsapp").unwrap()[0].channel_id,
        PERSON
    );
}

#[test]
fn an_invalid_jid_changes_nothing() {
    let (_dir, store) = store();
    for jid in [
        "",
        "Ski Trip",
        "15551234567",
        "status@broadcast",
        "1@newsletter",
    ] {
        for args in [
            vec!["allow-inbound", jid],
            vec!["allow-outbound", jid],
            vec!["subscribe", jid, "--mode", "digest"],
        ] {
            let error = run(&store, &op(&args)).unwrap_err().to_string();
            assert!(
                error.contains("not a WhatsApp person or group JID"),
                "{args:?}: {error}"
            );
        }
    }
    assert_eq!(store.list_whatsapp_policy(false).unwrap(), (vec![], vec![]));
    assert!(store
        .list_active_subscriptions("whatsapp")
        .unwrap()
        .is_empty());
}

#[test]
fn unsupported_subcommand_returns_an_error_not_a_panic() {
    let (_dir, store) = store();
    for args in [
        vec!["login", "--phone", "15551234567"],
        vec!["status"],
        vec!["devices"],
        vec!["unlink", "15551234567"],
        vec!["list-chats"],
        vec!["poll-once"],
    ] {
        let error = run(&store, &op(&args)).unwrap_err().to_string();
        assert!(
            error.contains(args[0]) && error.contains("sidecar"),
            "{args:?}: {error}"
        );
    }
}
