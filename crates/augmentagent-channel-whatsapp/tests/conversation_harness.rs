use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use augmentagent_approval_discord::{AuditCtx, QueryHandler};
use augmentagent_channel_core::providers::ProviderKind;
use augmentagent_channel_core::surface_conformance::{
    native_session_conformance, ConformanceAdapter, RecordingNativeProvider,
};
use augmentagent_channel_core::surface_turn::turn_env;
use augmentagent_channel_whatsapp::types::WaMessageMetadata;
use augmentagent_channel_whatsapp::{
    Jid, WaMessage, WhatsappConversationHarness, WhatsappTurn,
};
use augmentagent_store::Store;

fn message(chat: &str, id: &str, text: &str) -> WaMessage {
    WaMessage {
        id: id.into(),
        chat: Jid::new(chat),
        sender: Jid::new(chat),
        push_name: String::new(),
        text: text.into(),
        timestamp: 0,
        from_me: false,
        metadata: WaMessageMetadata::default(),
    }
}

struct FakeQuery {
    provider: Arc<RecordingNativeProvider>,
}

#[async_trait]
impl QueryHandler for FakeQuery {
    async fn answer(&self, ctx: &AuditCtx, question: &str) -> anyhow::Result<String> {
        assert!(ctx.owner_authorized);
        assert!(ctx.guild_id.is_none() && ctx.channel_id.is_none() && ctx.http.is_none());
        let mut opts = augmentagent_channel_core::reasoner::triage_opts(None);
        opts.session_id = Some(ctx.session_id.clone());
        self.provider.answer(&opts, question, turn_env()).await
    }
}

struct Adapter {
    path: PathBuf,
    provider: Arc<RecordingNativeProvider>,
    harness: Mutex<Arc<WhatsappConversationHarness>>,
}

impl Adapter {
    fn new_harness(&self) -> Arc<WhatsappConversationHarness> {
        Arc::new(
            WhatsappConversationHarness::new(
                Arc::new(Store::open(&self.path).unwrap()),
                Arc::new(FakeQuery { provider: Arc::clone(&self.provider) }),
            )
            .with_selection(Arc::new(|_| Ok(Some(ProviderKind::Claude)))),
        )
    }
}

#[async_trait]
impl ConformanceAdapter for Adapter {
    fn name(&self) -> &str {
        "whatsapp"
    }

    async fn turn(&self, conversation: &str, turn: &str, text: &str) -> anyhow::Result<String> {
        let inbound = message(&format!("{conversation}@s.whatsapp.net"), turn, text);
        let turn = WhatsappTurn::owner("device", &inbound, None)?;
        let harness = self.harness.lock().unwrap().clone();
        harness.run(turn).await
    }

    async fn restart(&self) {
        *self.harness.lock().unwrap() = self.new_harness();
    }
}

#[tokio::test]
async fn whatsapp_passes_the_shared_native_session_conformance() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.db");
    let provider = Arc::new(RecordingNativeProvider::new(ProviderKind::Claude));
    let adapter = Adapter {
        path: path.clone(),
        provider: Arc::clone(&provider),
        harness: Mutex::new(Arc::new(WhatsappConversationHarness::new(
            Arc::new(Store::open(&path).unwrap()),
            Arc::new(FakeQuery { provider: Arc::clone(&provider) }),
        ))),
    };
    adapter.restart().await;
    native_session_conformance(&adapter, &provider).await;
}

#[tokio::test]
async fn redelivered_turn_is_not_resubmitted_and_restart_resumes_the_session() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.db");
    let provider = Arc::new(RecordingNativeProvider::new(ProviderKind::Claude));
    let adapter = Adapter {
        path,
        provider: Arc::clone(&provider),
        harness: Mutex::new(Arc::new(
            WhatsappConversationHarness::new(
                Arc::new(Store::open(dir.path().join("state.db")).unwrap()),
                Arc::new(FakeQuery {
                    provider: Arc::clone(&provider),
                }),
            )
            .with_selection(Arc::new(|_| Ok(Some(ProviderKind::Claude)))),
        )),
    };
    adapter.turn("A", "1", "one").await.unwrap();
    adapter.turn("A", "1", "one").await.unwrap();
    assert_eq!(provider.calls().len(), 1);
    adapter.restart().await;
    adapter.turn("A", "2", "two").await.unwrap();
    assert_eq!(provider.calls().len(), 2);
    assert!(provider.calls()[1].resumed);
}

#[tokio::test]
async fn two_chats_and_two_threads_keep_separate_sessions() {
    let dir = tempfile::tempdir().unwrap();
    let provider = Arc::new(RecordingNativeProvider::new(ProviderKind::Claude));
    let harness = WhatsappConversationHarness::new(
        Arc::new(Store::open(dir.path().join("state.db")).unwrap()),
        Arc::new(FakeQuery {
            provider: Arc::clone(&provider),
        }),
    )
    .with_selection(Arc::new(|_| Ok(Some(ProviderKind::Claude))));
    for (chat, thread) in [
        ("100@s.whatsapp.net", None),
        ("101@s.whatsapp.net", None),
        ("100@s.whatsapp.net", Some("thread-a")),
        ("100@s.whatsapp.net", Some("thread-b")),
    ] {
        harness
            .run(
                WhatsappTurn::owner(
                    "device",
                    &message(chat, thread.unwrap_or(chat), "hello"),
                    thread.map(str::to_string),
                )
                .unwrap(),
            )
            .await
            .unwrap();
    }
    let calls = provider.calls();
    assert_eq!(calls.len(), 4);
    assert!(calls.iter().all(|call| !call.resumed));
}

#[test]
fn quoted_messages_add_only_reply_reference_metadata() {
    let mut inbound = message("100@s.whatsapp.net", "one", "hello");
    inbound.metadata.quoted_message_id = "quoted-message".into();
    let turn = WhatsappTurn::owner("device", &inbound, None).unwrap();
    assert_eq!(turn.prompt, "[replying to message quoted-message]\nhello");
}
