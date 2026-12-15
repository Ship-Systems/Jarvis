use augmentagent_channel_whatsapp::{
    admit, admit_and_record, Admission, Jid, RejectReason, WaMessage,
};
use augmentagent_channel_whatsapp::types::WaMessageMetadata;
use augmentagent_store::owner::{
    ControlConversation, ControlConversationKind, SurfaceOwnerBinding,
};
use augmentagent_store::{
    Store, SurfaceAccountRef, SurfaceConversationRef, SurfaceOwnerRef, SurfacePlatform,
};

fn binding() -> (SurfaceAccountRef, SurfaceOwnerBinding) {
    let account = SurfaceAccountRef::new(SurfacePlatform::new("whatsapp").unwrap(), "device").unwrap();
    let owner = SurfaceOwnerRef::new(account.clone(), "15550000001@s.whatsapp.net").unwrap();
    let direct = SurfaceConversationRef::new(account.clone(), "15550000001@s.whatsapp.net", None).unwrap();
    let group = SurfaceConversationRef::new(account.clone(), "120363000000000001@g.us", None).unwrap();
    (account, SurfaceOwnerBinding {
        owner,
        confirmed_at_ms: 0,
        revision: 1,
        control: vec![
            ControlConversation { conversation: direct, kind: ControlConversationKind::Direct, added_at_ms: 0 },
            ControlConversation { conversation: group, kind: ControlConversationKind::Channel, added_at_ms: 0 },
        ],
    })
}

fn message(chat: &str, sender: &str, from_me: bool, agent_outbound: Option<bool>) -> WaMessage {
    WaMessage {
        id: "synthetic-message".into(),
        chat: Jid::new(chat),
        sender: Jid::new(sender),
        push_name: "forged owner name".into(),
        text: "forwarded content".into(),
        timestamp: 1,
        from_me,
        metadata: WaMessageMetadata { agent_outbound, ..Default::default() },
    }
}

#[test]
fn admission_table_covers_both_topologies_echoes_groups_and_aliases() {
    let (_, binding) = binding();
    let owner = "15550000001@s.whatsapp.net";
    let linked = Jid::new(owner);
    let cases = vec![
        (message(owner, "15550000001:9@s.whatsapp.net", true, Some(false)), true),
        (message(owner, owner, true, Some(true)), false),
        (message(owner, owner, true, None), false),
        (message(owner, owner, false, None), true),
        (message(owner, "15550000002@s.whatsapp.net", false, None), false),
        (message("120363000000000001@g.us", "15550000002@s.whatsapp.net", false, None), false),
        (message("120363000000000001@g.us", owner, false, None), true),
        (message(owner, "15550000002@s.whatsapp.net", false, None), false),
        (message(owner, owner, false, None), true),
        (message(owner, owner, false, None), true),
        (message(owner, owner, false, None), true),
        (message(owner, "15550000001:77@s.whatsapp.net", true, Some(false)), true),
    ];
    for (msg, expected_owner) in cases {
        assert_eq!(matches!(admit(&binding, &linked, &msg), Admission::Owner { .. }), expected_owner);
    }

    assert_eq!(
        admit(&binding, &linked, &message(owner, owner, true, Some(true))),
        Admission::Echo
    );
    assert_eq!(
        admit(&binding, &linked, &message(owner, owner, true, None)),
        Admission::Echo
    );

    let mut lid = message(owner, "12345@lid", false, None);
    lid.metadata.sender_alt = owner.into();
    assert!(matches!(admit(&binding, &linked, &lid), Admission::Owner { .. }));
    lid.metadata.sender_alt.clear();
    assert_eq!(admit(&binding, &linked, &lid), Admission::Rejected(RejectReason::UnknownLid));
}

#[test]
fn rejections_are_audited_and_unbound_accounts_admit_nobody() {
    let (account, binding) = binding();
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("store.sqlite")).unwrap();
    let msg = message("15550000001@s.whatsapp.net", "15550000002@s.whatsapp.net", false, None);
    let linked = Jid::new("15550000001@s.whatsapp.net");
    assert!(matches!(admit_and_record(&store, &account, None, &linked, &msg).unwrap(), Admission::Rejected(RejectReason::UnboundAccount)));
    assert_eq!(store.surface_auth_rejection_count(&account).unwrap(), 1);
    assert!(matches!(admit_and_record(&store, &account, Some(&binding), &linked, &msg).unwrap(), Admission::Rejected(_)));
    assert_eq!(store.surface_auth_rejection_count(&account).unwrap(), 2);
}

#[test]
fn sender_alt_round_trips_and_defaults_empty_for_old_sidecars() {
    let old: WaMessage = serde_json::from_str(r#"{"id":"synthetic","chat":"15550000001@s.whatsapp.net","sender":"12345@lid","timestamp":1}"#).unwrap();
    assert!(old.metadata.sender_alt.is_empty());
    let mut current = old;
    current.metadata.sender_alt = "15550000001@s.whatsapp.net".into();
    let round_trip: WaMessage = serde_json::from_str(&serde_json::to_string(&current).unwrap()).unwrap();
    assert_eq!(round_trip.metadata.sender_alt, "15550000001@s.whatsapp.net");
}
