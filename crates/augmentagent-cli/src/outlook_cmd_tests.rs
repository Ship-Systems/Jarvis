//! Fake Microsoft endpoints only; no real tenant is ever contacted.
use super::*;
use augmentagent_approval_discord::ApprovalError;
use augmentagent_auth::MemoryCredentialStore;
use augmentagent_channel_core::{ChannelRunner, ReasonerOpts};
use serde_json::json;
use std::sync::Mutex;
use wiremock::matchers::{body_string_contains, method, path, path_regex};
use wiremock::{Mock, MockServer, ResponseTemplate};

const ACCOUNT: &str = "owner@example.test";

fn endpoint(server: &MockServer) -> Endpoint {
    Endpoint { client_id: "app".into(), tenant: "common".into(), graph: format!("{}/graph", server.uri()), login: server.uri() }
}

fn credentials(grant: Option<Option<i64>>) -> Arc<dyn CredentialStore> {
    let credentials = Arc::new(MemoryCredentialStore::default());
    if let Some(revoked_at_ms) = grant {
        let grant = OutlookGrant {
            account: ACCOUNT.into(), refresh_token: "refresh".into(), access_token: Some("access".into()),
            expires_at_ms: Some(i64::MAX), scopes: vec![], revoked_at_ms,
        };
        credentials.put(PLATFORM, ACCOUNT, &serde_json::to_vec(&grant).unwrap()).unwrap();
    }
    credentials
}

fn store() -> (tempfile::TempDir, Arc<Store>) {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(Store::open(dir.path().join("test.db")).unwrap());
    (dir, store)
}

async fn reply(server: &MockServer, verb: &str, at: &str, times: u64, response: ResponseTemplate) {
    Mock::given(method(verb)).and(path(at)).respond_with(response).up_to_n_times(times).mount(server).await;
}

async fn sign_in(server: &MockServer, token_replies: Vec<ResponseTemplate>, signed_in_as: &str) {
    reply(server, "POST", "/common/oauth2/v2.0/devicecode", 1, ResponseTemplate::new(200).set_body_json(json!({
        "device_code":"device","user_code":"ABCD-1234","verification_uri":"https://login.example.test/device","interval":0,"expires_in":900}))).await;
    for response in token_replies {
        reply(server, "POST", "/common/oauth2/v2.0/token", 1, response).await;
    }
    reply(server, "GET", "/graph/me", 1, ResponseTemplate::new(200).set_body_json(json!({"mail":signed_in_as}))).await;
}

fn refused(error: &str) -> ResponseTemplate {
    ResponseTemplate::new(400).set_body_json(json!({"error":error}))
}

fn granted() -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(json!({"access_token":"access","refresh_token":"refresh","expires_in":3600,"scope":"Mail.Send"}))
}

#[tokio::test]
async fn device_code_flow_saves_grant_after_approval() {
    let server = MockServer::start().await;
    let pending = || refused("authorization_pending");
    sign_in(&server, vec![pending(), pending(), granted()], "Owner@Example.test").await;
    let (saved, shown) = (credentials(None), Mutex::new(String::new()));
    assert_eq!(status(saved.as_ref(), ACCOUNT), "not connected");
    connect(&endpoint(&server), saved.as_ref(), ACCOUNT, |prompt| *shown.lock().unwrap() = prompt.into()).await.unwrap();
    assert_eq!(*shown.lock().unwrap(), "Open https://login.example.test/device and enter ABCD-1234");
    assert_eq!(status(saved.as_ref(), " OWNER@example.test "), "connected");
    assert_eq!(load_grant(saved.as_ref(), ACCOUNT).unwrap().refresh_token, "refresh");
    let polls = server.received_requests().await.unwrap().iter().filter(|r| r.url.path().ends_with("/token")).count();
    assert_eq!(polls, 3);
}

#[tokio::test]
async fn a_failed_or_different_sign_in_saves_nothing() {
    for (replies, signed_in_as, message) in [
        (vec![refused("expired_token")], ACCOUNT, "expired"),
        (vec![refused("authorization_declined")], ACCOUNT, "declined"),
        (vec![refused("invalid_client")], ACCOUNT, "invalid_client"),
        (vec![granted()], "someone@example.test", "signed in as someone@example.test"),
    ] {
        let server = MockServer::start().await;
        sign_in(&server, replies, signed_in_as).await;
        let saved = credentials(None);
        let error = connect(&endpoint(&server), saved.as_ref(), ACCOUNT, |_| {}).await.unwrap_err().to_string();
        assert!(error.contains(message), "{error}");
        assert_eq!(status(saved.as_ref(), ACCOUNT), "not connected");
    }
}

#[test]
fn serve_skips_outlook_when_unconfigured() {
    let (_dir, store) = store();
    let app = || Endpoint::new(Some("app".into()), Some("common".into()));
    for (account, endpoint, grant, reason) in [
        (None, app(), Some(None), "AUGMENTAGENT_OUTLOOK_ACCOUNT unset"),
        (Some(" "), app(), Some(None), "AUGMENTAGENT_OUTLOOK_ACCOUNT unset"),
        (Some(ACCOUNT), Endpoint::new(None, Some("common".into())), Some(None), "AUGMENTAGENT_OUTLOOK_CLIENT_ID unset"),
        (Some(ACCOUNT), app(), None, "not connected"),
        (Some(ACCOUNT), app(), Some(Some(1)), "revoked; run `augmentagent outlook connect` again"),
    ] {
        match wire(account.map(str::to_string), endpoint, credentials(grant), store.clone()) {
            Wiring::Disabled(got) => assert_eq!(got, reason),
            Wiring::Ready(_) => panic!("expected: {reason}"),
        }
    }
}

struct Scripted(Mutex<Vec<&'static str>>);
#[async_trait]
impl Reasoner for Scripted {
    async fn call(&self, opts: &ReasonerOpts, _: &str) -> Result<String> {
        if opts.system_prompt.starts_with("You select evidence for a messaging draft") {
            return Ok(r#"{"action":"ready","facts":[],"gaps":[]}"#.into());
        }
        Ok(self.0.lock().unwrap().remove(0).into())
    }
}

#[derive(Default)]
struct Cards(Mutex<Vec<String>>);
#[async_trait]
impl ApprovalBroker for Cards {
    async fn post_approval(&self, id: &str, _: &Email, _: &str) -> Result<(), ApprovalError> {
        self.0.lock().unwrap().push(id.into());
        Ok(())
    }
    async fn post_flag_notice(&self, _: &Email, _: &str) -> Result<(), ApprovalError> {
        Ok(())
    }
}

fn mail(id: &str, from: &str) -> Value {
    json!({"id":id,"conversationId":"thread","from":{"emailAddress":{"address":from}},"subject":"Lunch",
        "body":{"content":"Free on Friday?"},"receivedDateTime":"2026-12-01T12:00:00Z"})
}

#[tokio::test]
async fn serve_builds_trigger_when_account_and_grant_present() {
    let server = MockServer::start().await;
    let page = |messages: Vec<Value>, next: &str| {
        ResponseTemplate::new(200).set_body_json(json!({"value":messages,"@odata.deltaLink":format!("{}/{next}", server.uri())}))
    };
    let inbox = "/graph/me/mailFolders/inbox/messages/delta";
    reply(&server, "GET", inbox, 1, page(vec![mail("old", "pat@example.test")], "one")).await;
    reply(&server, "GET", "/one", 1, page(vec![mail("new", "pat@example.test"), mail("own", ACCOUNT)], "two")).await;
    // The same message again, as Microsoft reports it once it has been read.
    reply(&server, "GET", "/two", 1, page(vec![mail("new", "pat@example.test")], "three")).await;
    reply(&server, "GET", "/three", 1, ResponseTemplate::new(410).set_body_json(json!({"error":"syncStateNotFound"}))).await;
    reply(&server, "GET", inbox, 1, page(vec![mail("missed", "pat@example.test")], "four")).await;

    let (_dir, store) = store();
    let credentials = credentials(Some(None));
    let cards = Arc::new(Cards::default());
    let reasoner = Arc::new(Scripted(Mutex::new(vec![r#"{"decision":"reply","reason":"question"}"#, "Friday works."])));
    let mut handled = Vec::new();
    for _ in 0..5 {
        // Rebuilt each time, as after a restart.
        let Wiring::Ready(inbox) = wire(Some(ACCOUNT.into()), Ok(endpoint(&server)), credentials.clone(), store.clone()) else {
            panic!("Outlook should be ready")
        };
        let handler = OutlookHandler { store: store.clone(), reasoner: reasoner.clone(), approvals: cards.clone(), config: card_config(None) };
        let runner = ChannelRunner::new(Arc::new(InboundMessageTrigger::new(Arc::new(*inbox))), Arc::new(handler), POLL_INTERVAL, Duration::ZERO, PLATFORM);
        handled.push(runner.tick_once(&Default::default()).await.ok());
    }
    assert_eq!(handled, [Some(0), Some(1), Some(0), None, Some(0)], "mail from before connecting, or before a reset, is left alone");
    let card = cards.0.lock().unwrap()[0].clone();
    assert_eq!(cards.0.lock().unwrap().len(), 1);
    let action = store.get_action_with_email(&card).unwrap().unwrap();
    assert_eq!((action.email.message_id.as_str(), action.email.platform.as_str()), ("new", "outlook"));
    let wrote = server.received_requests().await.unwrap().iter().any(|r| r.method.as_str() != "GET");
    assert!(!wrote, "nothing is written to the mailbox before approval");

    // Approve writes one reply, sends it, and a second approval sends nothing.
    reply(&server, "POST", "/graph/me/messages/new/createReply", 2, ResponseTemplate::new(201).set_body_json(json!({"id":"draft"}))).await;
    Mock::given(method("PATCH")).and(path_regex("/graph/me/messages/draft$")).and(body_string_contains("Friday works."))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({}))).mount(&server).await;
    reply(&server, "POST", "/graph/me/messages/draft/send", 9, ResponseTemplate::new(202)).await;
    send(&endpoint(&server), credentials.clone(), &store, &card, &action).await.unwrap();
    assert_eq!(store.get_action_with_email(&card).unwrap().unwrap().action.status, "sent");
    assert!(send(&endpoint(&server), credentials, &store, &card, &action).await.is_err());
    let sends = server.received_requests().await.unwrap().iter().filter(|r| r.url.path().ends_with("/send")).count();
    assert_eq!(sends, 1);
}
