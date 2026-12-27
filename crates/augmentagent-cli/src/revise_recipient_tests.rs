//! #2859: a Revise note that names another recipient re-addresses the draft.
//! Real approver and SQLite, local Composio HTTP, synthetic addresses.
use super::*;

struct Redraft(&'static str);

/// Who the card says the mail goes to.
struct Card {
    to: Option<String>,
    cc: Option<String>,
    bcc: Option<String>,
}

#[async_trait]
impl Reasoner for Redraft {
    async fn call(&self, _: &augmentagent_channel_core::reasoner::ReasonerOpts, _: &str) -> anyhow::Result<String> {
        Ok(self.0.to_string())
    }
}

/// Revise a card addressed to `a@x.example`, cc `c@x.example`; returns the
/// arguments Gmail got and the envelope the card then has.
async fn revise(note: &str, redraft: &'static str) -> (serde_json::Value, Card) {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(Store::open(dir.path().join("qa.db")).unwrap());
    let email = augmentagent_store::Email {
        message_id: "compose:test-2859".into(),
        thread_id: None,
        from: "owner@example.test".into(),
        to: "a@x.example".into(),
        cc: String::new(),
        attachments: Vec::new(),
        subject: "Lunch".into(),
        body: String::new(),
        date: String::new(),
        account_entity_id: Some("mailbox".into()),
        platform: "gmail".into(),
        kind: "compose".into(),
    };
    store.upsert_email(&email).unwrap();
    let id = store
        .log_action(&email.message_id, None, &email.from, "Lunch", None, Some("Lunch on Friday?"), ActionStatus::Pending)
        .unwrap();
    store.set_action_envelope(&id, Some("a@x.example"), Some("c@x.example"), None).unwrap();
    store.set_action_draft_id(&id, "draft-old").unwrap();

    let sent = Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = sent.clone();
    let mut server = mockito::Server::new_async().await;
    let _create = server
        .mock("POST", "/api/v3/tools/execute/GMAIL_CREATE_EMAIL_DRAFT")
        .with_status(200)
        .with_body_from_request(move |req| {
            let body: serde_json::Value = serde_json::from_slice(req.body().unwrap()).unwrap();
            seen.lock().unwrap().push(body["arguments"].clone());
            br#"{"successful":true,"data":{"response_data":{"id":"draft-new"}}}"#.to_vec()
        })
        .create_async()
        .await;
    let _delete = server
        .mock("POST", mockito::Matcher::Regex("GMAIL_DELETE_DRAFT".into()))
        .with_status(200)
        .with_body(r#"{"successful":true,"data":{}}"#)
        .create_async()
        .await;
    let mut approver = test_support::approver_with_store(store.clone());
    approver.gmail = Arc::new(ComposioClient::new("test".into()).with_base_url(server.url()));
    approver.reasoner = Arc::new(FallbackReasoner::for_tests(
        vec![(
            augmentagent_channel_core::providers::ProviderKind::Claude,
            Arc::new(Redraft(redraft)),
        )],
        augmentagent_channel_core::cooldown::CooldownLatch::at(dir.path().join("cooldowns.json")),
    ));
    let out = approver.revise(&id, note).await;
    let ApprovalActionOutcome::Revised { draft, .. } = &out else { panic!("{out:?}") };
    let (body, warnings) = augmentagent_approval_discord::split_needs_input(draft);
    assert_eq!(body.trim(), "Lunch on Friday?", "no header line in the body");
    // An address the owner typed is not "unverified"; an invented one is.
    let invented = redraft.contains("invented@");
    assert_eq!(!warnings.is_empty(), invented, "{draft}");
    let args = sent.lock().unwrap().pop().expect("a draft was created");
    let card = store.get_action_envelope(&id).unwrap().unwrap();
    (args, Card { to: card.to, cc: card.cc, bcc: card.bcc })
}

#[tokio::test]
async fn a_new_recipient_reaches_the_draft_and_the_card() {
    let (args, card) = revise("send to b@x.example instead", "To: b@x.example\n\nLunch on Friday?").await;
    assert_eq!(args["recipient_email"], "b@x.example");
    assert_eq!(args["cc"], serde_json::json!(["c@x.example"]));
    assert_eq!(card.to.as_deref(), Some("b@x.example"));
    assert_eq!(card.cc.as_deref(), Some("c@x.example"));
}

#[tokio::test]
async fn a_copied_address_is_added_and_never_repeated() {
    let (args, card) = revise(
        "send it to c@x.example and bcc d@x.example",
        "To: c@x.example\nBcc: d@x.example\n\nLunch on Friday?",
    )
    .await;
    assert_eq!(args["recipient_email"], "c@x.example");
    assert!(args.get("cc").is_none(), "already in To: {args}");
    assert_eq!(args["bcc"], serde_json::json!(["d@x.example"]));
    assert_eq!((card.to.as_deref(), card.cc, card.bcc.as_deref()), (Some("c@x.example"), None, Some("d@x.example")));
}

#[tokio::test]
async fn a_recipient_the_owner_did_not_name_is_ignored() {
    for redraft in [
        "To: invented@y.example\n\nLunch on Friday?",
        "Lunch on Friday?",
    ] {
        let (args, card) = revise("make it shorter", redraft).await;
        assert_eq!(args["recipient_email"], "a@x.example");
        assert_eq!(card.to.as_deref(), Some("a@x.example"));
        assert_eq!(card.cc.as_deref(), Some("c@x.example"));
    }
}

/// #2825: the app has its own approvals list.
#[test]
fn only_app_turns_are_told_where_the_app_shows_cards() {
    let note = surface_note("web:thread:turn");
    assert!(note.contains("Approvals") && note.contains("Jarvis app"), "{note}");
    for other in ["discord:1:2", "slack:C1:3", "heartbeat", ""] {
        assert_eq!(surface_note(other), "", "{other}");
    }
}
