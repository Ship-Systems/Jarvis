//! A `model set` sent from a WhatsApp conversation is what that
//! conversation's next turn runs on; other conversations keep the daemon
//! default.
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use augmentagent_approval_discord::{AuditCtx, QueryHandler};
use augmentagent_channel_core::model_selection::{conversation_selection, run_command, SelectionStore};
use augmentagent_channel_core::providers::ProviderKind;
use augmentagent_channel_whatsapp::types::WaMessageMetadata;
use augmentagent_channel_whatsapp::{Jid, WaMessage, WhatsappConversationHarness, WhatsappTurn};
use augmentagent_store::Store;

#[derive(Default)]
struct SeenSelection(Mutex<Vec<Option<Option<ProviderKind>>>>);

#[async_trait]
impl QueryHandler for SeenSelection {
    async fn answer(&self, _: &AuditCtx, _: &str) -> anyhow::Result<String> {
        self.0.lock().unwrap().push(conversation_selection());
        Ok("answer".into())
    }
}

fn message(chat: &str, id: &str) -> WaMessage {
    WaMessage {
        id: id.into(),
        chat: Jid::new(chat),
        sender: Jid::new(chat),
        push_name: String::new(),
        text: "what's next?".into(),
        timestamp: 0,
        from_me: true,
        metadata: WaMessageMetadata::default(),
    }
}

#[tokio::test]
async fn model_set_from_whatsapp_is_used_by_that_conversations_next_turn() {
    let dir = tempfile::tempdir().unwrap();
    std::env::set_var("AUGMENTAGENT_MODEL_SELECTION_CONFIG", dir.path().join("selection.json"));
    let store = Arc::new(Store::open(dir.path().join("db")).unwrap());
    let query = Arc::new(SeenSelection::default());
    let harness = WhatsappConversationHarness::new(store, query.clone());

    let chosen = WhatsappTurn::owner("device:12025550111", &message("12025550111@s.whatsapp.net", "t1"), None).unwrap();
    let other = WhatsappTurn::owner("device:12025550111", &message("12025550122@s.whatsapp.net", "t2"), None).unwrap();
    // The same key the WhatsApp `model` owner command writes (#2697).
    let selections = SelectionStore::new(dir.path().join("selection.json"));
    let reply = run_command(&selections, &chosen.conversation.storage_key(), "model set codex", |_| Ok(())).unwrap();
    assert!(reply.contains("set to codex"), "{reply}");

    harness.run(chosen).await.unwrap();
    harness.run(other).await.unwrap();
    let seen = query.0.lock().unwrap().clone();
    assert_eq!(seen, vec![Some(Some(ProviderKind::Codex)), Some(None)]);
}
