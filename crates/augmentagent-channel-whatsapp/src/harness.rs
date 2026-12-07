//! Durable owner conversation turns for WhatsApp.

use std::sync::Arc;

use augmentagent_approval_discord::{AuditCtx, QueryHandler};
use augmentagent_channel_core::model_selection::CONVERSATION_SELECTION;
use augmentagent_channel_core::providers::ProviderKind;
use augmentagent_channel_core::surface_turn::{
    run_surface_turn, SurfaceTurnOutcome, SurfaceTurnRequest,
};
use augmentagent_store::{
    Store, SurfaceAccountRef, SurfaceConversationRef, SurfacePlatform, SurfaceTurnRef,
    SurfaceTurnResolution, SurfaceTurnStatus,
};
use tracing::warn;

use crate::types::WaMessage;

pub const INTERRUPTED_REPLY: &str = "Jarvis restarted while working on this, so it stopped part-way and was not run again. Reply here to carry on in the same conversation.";
pub const FINISHED_BEFORE_RESTART_REPLY: &str = "This request finished just before Jarvis restarted, but its answer was lost. Ask again if you still need it.";
pub const SESSION_UNCERTAIN_REPLY: &str = "An earlier request here stopped part-way inside the agent, so I won't continue this conversation automatically. Send reset to start a new session here.";

pub type TurnReply = anyhow::Result<String>;

#[derive(Debug, Clone)]
pub enum Admission {
    Owner { account: SurfaceAccountRef },
    Rejected,
}

#[derive(Debug, Clone)]
pub struct WhatsappTurn {
    pub conversation: SurfaceConversationRef,
    pub turn: SurfaceTurnRef,
    pub prompt: String,
}

impl WhatsappTurn {
    pub fn from_admission(
        admission: Admission,
        message: &WaMessage,
        thread: Option<String>,
    ) -> anyhow::Result<Option<Self>> {
        let Admission::Owner { account } = admission else {
            return Ok(None);
        };
        let conversation = SurfaceConversationRef::new(account, message.chat.bare(), thread)?;
        let turn = SurfaceTurnRef::new(conversation.clone(), message.stable_id())?;
        let quoted = message.metadata.quoted_message_id.trim();
        let prompt = if quoted.is_empty() {
            message.body_with_media()
        } else {
            format!("[replying to message {quoted}]\n{}", message.body_with_media())
        };
        Ok(Some(Self { conversation, turn, prompt }))
    }

    pub fn owner(
        account_id: impl Into<String>,
        message: &WaMessage,
        thread: Option<String>,
    ) -> anyhow::Result<Self> {
        let platform = SurfacePlatform::new("whatsapp")?;
        let account = SurfaceAccountRef::new(platform, account_id)?;
        Self::from_admission(Admission::Owner { account }, message, thread)?
            .ok_or_else(|| anyhow::anyhow!("owner admission unexpectedly declined"))
    }
}

pub type ProviderSelection =
    Arc<dyn Fn(&SurfaceConversationRef) -> anyhow::Result<Option<ProviderKind>> + Send + Sync>;

pub fn default_selection() -> ProviderSelection {
    Arc::new(|_| {
        augmentagent_channel_core::model_selection::SelectionStore::new(
            augmentagent_channel_core::model_selection::config_path(),
        )
        .selected(None)
    })
}

pub struct WhatsappConversationHarness {
    store: Arc<Store>,
    query: Arc<dyn QueryHandler>,
    selection: ProviderSelection,
}

impl WhatsappConversationHarness {
    pub fn new(store: Arc<Store>, query: Arc<dyn QueryHandler>) -> Self {
        Self {
            store,
            query,
            selection: default_selection(),
        }
    }

    pub fn with_selection(mut self, selection: ProviderSelection) -> Self {
        self.selection = selection;
        self
    }

    fn replayed(&self, turn: &SurfaceTurnRef) -> anyhow::Result<Option<&'static str>> {
        let Some(state) = self.store.surface_turn_state(turn)? else {
            return Ok(None);
        };
        Ok(Some(match (state.status, state.resolution) {
            (_, Some(SurfaceTurnResolution::Cancelled)) => INTERRUPTED_REPLY,
            (_, Some(SurfaceTurnResolution::Interrupted)) => INTERRUPTED_REPLY,
            (SurfaceTurnStatus::Complete, None) => FINISHED_BEFORE_RESTART_REPLY,
            (SurfaceTurnStatus::Pending | SurfaceTurnStatus::Uncertain, None) => {
                self.store.resolve_surface_turn(turn, SurfaceTurnResolution::Interrupted)?;
                INTERRUPTED_REPLY
            }
        }))
    }

    pub async fn run(&self, turn: WhatsappTurn) -> TurnReply {
        if let Some(reply) = self.replayed(&turn.turn)? {
            return Ok(reply.to_string());
        }
        let ctx = AuditCtx {
            session_id: turn.turn.turn_id().to_string(),
            guild_id: None,
            http: None,
            channel_id: None,
            owner_authorized: true,
        };
        let bound = self.store.surface_conversation(&turn.conversation)?;
        let selected = match bound {
            Some(_) => None,
            None => (self.selection)(&turn.conversation)?,
        };
        let outcome = CONVERSATION_SELECTION
            .scope(
                selected,
                run_surface_turn(
                    &self.store,
                    SurfaceTurnRequest {
                        turn: &turn.turn,
                        history: "",
                        current: &turn.prompt,
                        cwd: ".",
                    },
                    || Ok(selected),
                    None,
                    |current| async move { self.query.answer_turn(&ctx, "", &current).await },
                ),
            )
            .await;
        match outcome {
            Ok(SurfaceTurnOutcome::Answered(answer)) => Ok(answer),
            Ok(SurfaceTurnOutcome::Cancelled) => Ok(INTERRUPTED_REPLY.to_string()),
            Err(error) if matches!(
                augmentagent_channel_core::reasoner::ReasonerError::find_in(&error),
                Some(augmentagent_channel_core::reasoner::ReasonerError::Interrupted { .. })
            ) => Ok(INTERRUPTED_REPLY.to_string()),
            Err(error) if error.to_string().contains("uncertain") => {
                warn!(turn = turn.turn.turn_id(), error = %error, "whatsapp harness: conversation session is uncertain");
                Ok(SESSION_UNCERTAIN_REPLY.to_string())
            }
            Err(error) => Err(error),
        }
    }
}
