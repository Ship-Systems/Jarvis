use std::{
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, OnceLock,
    },
    time::Duration,
};

use async_trait::async_trait;
use augmentagent_approval_discord::{LoopPoster, LoopRunner};
use augmentagent_channel_whatsapp::{
    chunk_for_whatsapp,
    loop_delivery::{
        parse_whatsapp_loop_ref, whatsapp_loop_ref, WhatsappAwareLoopPoster, WhatsappAwareRunner,
        WhatsappLoopPoster,
    },
    WaClient,
};
use augmentagent_store::{Store, SurfaceAccountRef, SurfaceConversationRef, SurfacePlatform};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

struct RecordingPoster(AtomicUsize);

#[async_trait]
impl LoopPoster for RecordingPoster {
    async fn post_to(&self, _: &str, _: &str) -> anyhow::Result<()> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    async fn post_reminder(&self, _: &str, _: &str, _: &str, _: i64) -> anyhow::Result<()> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

struct RecordingRunner;

#[async_trait]
impl LoopRunner for RecordingRunner {
    async fn run_prompt(
        &self,
        _: &str,
        _: &str,
        _: &str,
        _: Option<&str>,
    ) -> anyhow::Result<String> {
        Ok("inner".into())
    }
}

struct FailingRunner;

#[async_trait]
impl LoopRunner for FailingRunner {
    async fn run_prompt(
        &self,
        _: &str,
        _: &str,
        _: &str,
        _: Option<&str>,
    ) -> anyhow::Result<String> {
        anyhow::bail!("fallback used")
    }
}

/// Serializes the tests that read or write AUGMENTAGENT_WHATSAPP_CONTROL_ENABLED;
/// they run in parallel threads of one process and share its environment.
static ENV_LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();

/// Restores AUGMENTAGENT_WHATSAPP_CONTROL_ENABLED on drop, also after a panic.
struct Env(Option<String>);

impl Env {
    fn preserve() -> Self {
        Self(std::env::var("AUGMENTAGENT_WHATSAPP_CONTROL_ENABLED").ok())
    }

    fn control_enabled() -> Self {
        let env = Self::preserve();
        std::env::set_var("AUGMENTAGENT_WHATSAPP_CONTROL_ENABLED", "1");
        env
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        match &self.0 {
            Some(value) => std::env::set_var("AUGMENTAGENT_WHATSAPP_CONTROL_ENABLED", value),
            None => std::env::remove_var("AUGMENTAGENT_WHATSAPP_CONTROL_ENABLED"),
        }
    }
}

fn conversation() -> SurfaceConversationRef {
    let account = SurfaceAccountRef::new(SurfacePlatform::new("whatsapp").unwrap(), "device:12025550123").unwrap();
    SurfaceConversationRef::new(account, "12025550123@s.whatsapp.net", None).unwrap()
}

#[tokio::test]
async fn whatsapp_ref_round_trips_and_poster_sends_to_that_chat() {
    let _lock = ENV_LOCK.get_or_init(Default::default).lock().await;
    let _env = Env::control_enabled();
    let conversation = conversation();
    let reference = whatsapp_loop_ref(&conversation);
    assert_eq!(parse_whatsapp_loop_ref(&reference), Some(conversation.clone()));

    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(Store::open(dir.path().join("db")).unwrap());
    store
        .allow_whatsapp_outbound(conversation.conversation_id())
        .unwrap();

    let listener = tokio::net::UnixListener::bind(dir.path().join("wa.sock")).unwrap();
    let (events, _events_rx) = tokio::sync::mpsc::channel(1);
    let client = WaClient::connect(dir.path().join("wa.sock"), events).await.unwrap();
    let body = format!("{}\n{}", "a".repeat(4_100), "b".repeat(4_100));
    let expected = chunk_for_whatsapp(&body);
    let peer = listener.accept().await.unwrap().0;
    let server = tokio::spawn(async move {
        let (read, mut write) = peer.into_split();
        let mut lines = BufReader::new(read).lines();
        for expected_chunk in expected {
            let request: serde_json::Value =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert_eq!(request["op"], "send_text");
            assert_eq!(request["params"]["chat_jid"], "12025550123@s.whatsapp.net");
            assert_eq!(request["params"]["text"], expected_chunk);
            let response = serde_json::json!({
                "version": 1,
                "request_id": request["request_id"],
                "ok": true,
                "result": {"message_id": "fixture-message"}
            });
            write.write_all(format!("{response}\n").as_bytes()).await.unwrap();
        }
    });

    WhatsappLoopPoster::new(client, store)
        .post_to(&reference, &body)
        .await
        .unwrap();
    server.await.unwrap();
}

#[tokio::test]
async fn whatsapp_poster_rejects_disabled_or_unallowlisted_destinations() {
    let _lock = ENV_LOCK.get_or_init(Default::default).lock().await;
    let _env = Env::preserve();
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(Store::open(dir.path().join("db")).unwrap());
    let conversation = conversation();
    store
        .allow_whatsapp_outbound(conversation.conversation_id())
        .unwrap();
    let listener = tokio::net::UnixListener::bind(dir.path().join("wa.sock")).unwrap();
    let (events, _events_rx) = tokio::sync::mpsc::channel(1);
    let client = WaClient::connect(dir.path().join("wa.sock"), events).await.unwrap();
    let peer = listener.accept().await.unwrap().0;
    let (read, _) = peer.into_split();
    let mut lines = BufReader::new(read).lines();
    let poster = WhatsappLoopPoster::new(client, store);

    std::env::set_var("AUGMENTAGENT_WHATSAPP_CONTROL_ENABLED", "0");
    let err = poster
        .post_to(&whatsapp_loop_ref(&conversation), "result")
        .await
        .unwrap_err();
    assert!(err.to_string().contains("control gate"));

    std::env::set_var("AUGMENTAGENT_WHATSAPP_CONTROL_ENABLED", "1");
    let unallowed = SurfaceConversationRef::new(
        SurfaceAccountRef::new(SurfacePlatform::new("whatsapp").unwrap(), "device:12025550123").unwrap(),
        "12025550124@s.whatsapp.net",
        None,
    )
    .unwrap();
    let err = poster
        .post_to(&whatsapp_loop_ref(&unallowed), "result")
        .await
        .unwrap_err();
    assert!(err.to_string().contains("outbound allowlist gate"));
    assert!(tokio::time::timeout(Duration::from_millis(50), lines.next_line())
        .await
        .is_err());
    drop(listener);
}

#[tokio::test]
async fn whatsapp_refs_never_fall_through_to_discord() {
    let other = Arc::new(RecordingPoster(AtomicUsize::new(0)));
    let poster = WhatsappAwareLoopPoster {
        whatsapp: None,
        other: other.clone(),
    };
    let err = poster
        .post_to(&whatsapp_loop_ref(&conversation()), "result")
        .await
        .unwrap_err();
    assert!(err.to_string().contains("WhatsApp is not configured"));
    assert_eq!(other.0.load(Ordering::SeqCst), 0);

    poster.post_to("123", "result").await.unwrap();
    assert_eq!(other.0.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn whatsapp_owned_loop_runs_without_discord() {
    let runner = WhatsappAwareRunner {
        whatsapp: true,
        inner: Arc::new(RecordingRunner),
        other: Arc::new(FailingRunner),
    };
    assert_eq!(
        runner
            .run_prompt("request", "whatsapp|owner", "prompt", None)
            .await
            .unwrap(),
        "inner"
    );
}
