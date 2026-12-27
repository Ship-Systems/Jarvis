//! #2423 — the adapter for channels that keep DMs as stored emails. Its own
//! test binary, because the policy is read from the environment.
use augmentagent_channel_core::dm_alert::{evaluate_stored, POLICY_ENV};
use augmentagent_store::{owner_alerts::Urgency, Email, Store};

fn dm(platform: &str, from: &str, thread: &str, id: &str, date: &str) -> Email {
    Email {
        message_id: id.into(),
        thread_id: Some(thread.into()),
        from: from.into(),
        to: String::new(),
        cc: String::new(),
        attachments: vec![],
        subject: String::new(),
        body: "hi".into(),
        date: date.into(),
        account_entity_id: None,
        platform: platform.into(),
        kind: "dm".into(),
    }
}

#[test]
fn stored_dms_resolve_by_network_identity_and_history_is_what_came_before() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("people")).unwrap();
    std::fs::write(dir.path().join("people/ada.md"),
        "---\nkind: person\nkey: ada\nidentities:\n  slack: U123\n  linkedin: \"urn:li:fsd_profile:ADA\"\n  instagram: [\"777\"]\n---\n").unwrap();
    let wiki = Some(dir.path());
    let fresh = || {
        let store = Store::open(":memory:").unwrap();
        store
            .set_owner_alert_priority("person:ada", Urgency::High)
            .unwrap();
        store
    };
    let url = "https://example.test/dm";

    std::env::set_var(
        POLICY_ENV,
        "slack=priority,linkedin=priority,instagram=priority,socialapi=priority",
    );
    for (platform, identity, from, known) in [
        ("slack", "slack", "Ada <slack:U123>", true),
        (
            "linkedin",
            "linkedin",
            "Ada <linkedin:urn:li:fsd_profile:ADA>",
            true,
        ),
        ("instagram", "instagram", "Ada <instagram:777>", true),
        (
            "socialapi",
            "instagram",
            "Ada <socialapi:instagram:777>",
            true,
        ),
        ("socialapi", "instagram", "Ada <socialapi:ig:777>", true),
        // The same number on another network is somebody else.
        (
            "socialapi",
            "facebook",
            "Ada <socialapi:facebook:777>",
            false,
        ),
        // A display name is never an identity.
        ("slack", "slack", "U123 <slack:U999>", false),
        ("slack", "slack", "U999", false),
    ] {
        let store = fresh();
        let alert = evaluate_stored(
            &store,
            &dm(platform, from, "t", "m", "2026-08-04T00:00:00Z"),
            identity,
            url,
            wiki,
        );
        assert_eq!(alert.is_some(), known, "{from} as {identity}");
    }

    std::env::set_var(POLICY_ENV, "slack=first-contact");
    let new = dm("slack", "Eve <slack:U9>", "D9", "D9:2", "1700000060.000100");
    for (other, alerts) in [
        (None, true),
        (Some(new.clone()), true),
        (
            Some(Email {
                message_id: "D9:3".into(),
                date: "1700000120.000100".into(),
                ..new.clone()
            }),
            true,
        ),
        (
            Some(Email {
                message_id: "D9:1".into(),
                date: "1700000000.000100".into(),
                ..new.clone()
            }),
            false,
        ),
        (
            Some(Email {
                message_id: "D9:?".into(),
                date: String::new(),
                ..new.clone()
            }),
            false,
        ),
        (
            Some(Email {
                message_id: "D8:1".into(),
                thread_id: Some("D8".into()),
                date: "1700000000.000100".into(),
                ..new.clone()
            }),
            true,
        ),
    ] {
        let store = fresh();
        if let Some(other) = &other {
            store.upsert_email(other).unwrap();
        }
        assert_eq!(
            evaluate_stored(&store, &new, "slack", url, None).is_some(),
            alerts,
            "{other:?}"
        );
    }
    std::env::remove_var(POLICY_ENV);
    assert!(evaluate_stored(&fresh(), &new, "slack", url, None).is_none());
}
