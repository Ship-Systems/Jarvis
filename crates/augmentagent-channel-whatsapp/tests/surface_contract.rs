use augmentagent_channel_whatsapp::{
    surface::{
        whatsapp_capabilities, whatsapp_conversation, whatsapp_message, WhatsappAccount,
        WHATSAPP_CAPABILITIES,
    },
    Jid, WaMessage, WaMessageMetadata,
};
use augmentagent_store::{
    SurfaceAccountRef, SurfaceCapability, SurfaceConversationRef, SurfacePlatform, SurfaceRefError,
};

#[test]
fn whatsapp_and_discord_like_ids_never_share_a_storage_key() {
    let first = WhatsappAccount::from_linked_device(&Jid::new("15550000001:1@s.whatsapp.net"))
        .unwrap();
    let second = WhatsappAccount::from_linked_device(&Jid::new("15550000002:1@s.whatsapp.net"))
        .unwrap();
    let chat = Jid::new("123@s.whatsapp.net");
    let conversation = whatsapp_conversation(&first, &chat, None).unwrap();
    let other_device = whatsapp_conversation(&second, &chat, None).unwrap();
    let discord_like = SurfaceConversationRef::new(
        SurfaceAccountRef::new(SurfacePlatform::new("discord").unwrap(), "device:15550000001")
            .unwrap(),
        "123",
        None,
    )
    .unwrap();

    assert_ne!(conversation.storage_key(), discord_like.storage_key());
    assert_ne!(conversation.storage_key(), other_device.storage_key());
}

#[test]
fn lid_and_device_suffixed_jids_stay_opaque_and_broadcasts_are_refused() {
    let account = WhatsappAccount::from_linked_device(&Jid::new("15550000001:1@s.whatsapp.net"))
        .unwrap();
    let conversation =
        whatsapp_conversation(&account, &Jid::new("9876:4@lid"), Some("thread-1")).unwrap();
    assert_eq!(conversation.conversation_id(), "9876@lid");
    assert_eq!(conversation.thread_id(), Some("thread-1"));
    assert_eq!(
        whatsapp_conversation(&account, &Jid::new("12036:3@g.us"), None)
            .unwrap()
            .conversation_id(),
        "12036@g.us"
    );
    assert_eq!(
        whatsapp_message(&conversation, "opaque:message-ID").unwrap().message_id(),
        "opaque:message-ID"
    );
    assert!(matches!(
        whatsapp_conversation(&account, &Jid::new(""), None),
        Err(SurfaceRefError::Invalid(_))
    ));
    assert!(matches!(
        whatsapp_conversation(&account, &Jid::new("status@broadcast"), None),
        Err(SurfaceRefError::Invalid(_))
    ));
    assert!(matches!(
        whatsapp_conversation(&account, &Jid::new("x@newsletter"), None),
        Err(SurfaceRefError::Invalid(_))
    ));
}

#[test]
fn capability_column_covers_every_capability_once_and_missing_ones_error() {
    for capability in SurfaceCapability::ALL {
        let rows = WHATSAPP_CAPABILITIES
            .iter()
            .filter(|row| row.key == capability)
            .collect::<Vec<_>>();
        assert_eq!(rows.len(), 1);
        assert!(!rows[0].basis.is_empty());
        assert!((1230..=1242).contains(&rows[0].tracking_issue));
    }
    let capabilities = whatsapp_capabilities();
    for row in WHATSAPP_CAPABILITIES
        .iter()
        .filter(|row| row.status != augmentagent_channel_whatsapp::surface::SupportStatus::Supported)
    {
        assert_eq!(
            capabilities.require(row.key),
            Err(SurfaceRefError::UnsupportedCapability(row.key.as_str()))
        );
    }
}

#[test]
fn account_round_trip_and_turn_ref_keep_account_chat_and_message_id() {
    let account = WhatsappAccount::from_linked_device(&Jid::new("15550000001:2@s.whatsapp.net"))
        .unwrap();
    assert_eq!(
        WhatsappAccount::from_account(&account.account()).unwrap().device_digits(),
        "15550000001"
    );
    let message = WaMessage {
        id: "opaque:message-ID".into(),
        chat: Jid::new("9876:4@lid"),
        sender: Jid::new("9876:4@lid"),
        push_name: String::new(),
        text: String::new(),
        timestamp: 0,
        from_me: false,
        metadata: WaMessageMetadata::default(),
    };

    let turn = message.turn_ref(&account).unwrap();
    assert_eq!(
        turn.turn_id(),
        "wa:device:15550000001:9876@lid:opaque:message-ID"
    );
    assert_eq!(message.stable_id(), "wa:9876@lid:opaque:message-ID");
}
