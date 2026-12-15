//! LinkedIn scheduled-delivery coverage using the local Voyager fixture.
use super::*;
use augmentagent_channel_email::ScheduledPlatformSender;
use std::sync::atomic::{AtomicBool, Ordering};
use wiremock::{matchers::method, Mock, MockServer, ResponseTemplate};

fn auth() -> LinkedInAuth {
    LinkedInAuth {
        member_urn: "urn:li:fsd_profile:OWNER".into(),
        cookies: std::collections::BTreeMap::from([
            ("li_at".into(), "SYNTHETIC".into()),
            ("JSESSIONID".into(), "ajax:synthetic".into()),
        ]),
        user_agent: "test".into(),
        harvested_at_ms: 0,
    }
}

async fn server() -> MockServer {
    let server = MockServer::start().await;
    let group = Arc::new(AtomicBool::new(false));
    Mock::given(method("GET"))
        .respond_with(move |_: &wiremock::Request| {
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"data":{"messengerConversationsById":{
                "entityUrn":"thread:synthetic","title":"Synthetic", "groupChat":group.load(Ordering::SeqCst),
                "lastActivityAt":1000, "conversationParticipants":[
                    {"hostIdentityUrn":"urn:li:fsd_profile:OWNER"},
                    {"hostIdentityUrn":"urn:li:fsd_profile:PEER"}]
            }}}))
        })
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"backendUrn":"sent:synthetic"})),
        )
        .mount(&server)
        .await;
    server
}

fn seed(store: &Store) -> String {
    let email = social_card_row(
        "gmail",
        "dm",
        "compose:linkedin:dm:scheduled",
        "thread:synthetic",
        Some("linkedin:synthetic"),
        "Synthetic peer",
        "Synthetic",
        "Context",
    );
    store.upsert_email(&email).unwrap();
    store
        .log_action(
            &email.message_id,
            email.thread_id.as_deref(),
            &email.from,
            &email.subject,
            Some(&email.body),
            Some("Scheduled synthetic reply"),
            ActionStatus::Pending,
        )
        .unwrap()
}

fn approver(store: Arc<Store>, server: &MockServer) -> ReplyApprover {
    let mut approver = crate::test_support::approver_with_store(store);
    approver.linkedin = Some(Arc::new(
        VoyagerClient::for_test(auth(), server.uri()).unwrap(),
    ));
    approver
}

async fn posts(server: &MockServer) -> usize {
    server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|request| request.method.as_str() == "POST")
        .count()
}

#[tokio::test]
async fn schedule_arms_linkedin_dm_with_draft() {
    let server = server().await;
    let store = Arc::new(Store::open(":memory:").unwrap());
    let id = seed(&store);
    let approver = approver(store.clone(), &server);
    let at_ms = chrono::Utc::now().timestamp_millis() + 10 * 60 * 1000;
    assert!(matches!(
        approver.run_schedule(&id, at_ms).await,
        ApprovalActionOutcome::Scheduled { .. }
    ));
    assert_eq!(
        store.get_action_with_email(&id).unwrap().unwrap().action.status,
        "scheduled"
    );
}

#[tokio::test]
async fn schedule_rejects_unconfigured_linkedin() {
    let store = Arc::new(Store::open(":memory:").unwrap());
    let id = seed(&store);
    let approver = crate::test_support::approver_with_store(store);
    let at_ms = chrono::Utc::now().timestamp_millis() + 10 * 60 * 1000;
    assert!(matches!(
        approver.run_schedule(&id, at_ms).await,
        ApprovalActionOutcome::Failed { message } if message.contains("LinkedIn is not configured")
    ));
}

#[tokio::test]
async fn schedule_rejects_empty_linkedin_draft() {
    let server = server().await;
    let store = Arc::new(Store::open(":memory:").unwrap());
    let id = seed(&store);
    store.set_action_draft_body(&id, "   ").unwrap();
    let approver = approver(store, &server);
    let at_ms = chrono::Utc::now().timestamp_millis() + 10 * 60 * 1000;
    assert!(matches!(
        approver.run_schedule(&id, at_ms).await,
        ApprovalActionOutcome::Failed { message } if message.contains("no draft to send")
    ));
}

#[tokio::test]
async fn due_linkedin_row_fires_once_through_the_engine() {
    let server = server().await;
    let store = Arc::new(Store::open(":memory:").unwrap());
    let id = seed(&store);
    let approver = Arc::new(approver(store.clone(), &server));
    let now = chrono::Utc::now().timestamp_millis();
    assert!(store.schedule_action(&id, now, "test").unwrap());
    let engine = augmentagent_channel_email::ScheduledSendEngine::new(
        store.clone(),
        Arc::new(ComposioClient::new("test-key".into())),
        Arc::new(NoopBroker),
        false,
    )
    .without_gmail()
    .with_platform_sender(approver as Arc<dyn ScheduledPlatformSender>);
    assert_eq!(engine.tick_once(now).await.unwrap().fired, 1);
    assert_eq!(engine.tick_once(now + 1).await.unwrap().fired, 0);
    assert_eq!(posts(&server).await, 1);
    assert_eq!(
        store.get_action_with_email(&id).unwrap().unwrap().action.status,
        "sent"
    );
}
