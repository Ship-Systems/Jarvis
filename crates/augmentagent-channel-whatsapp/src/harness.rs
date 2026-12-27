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

use crate::owner::Admission;
use crate::types::WaMessage;

pub const INTERRUPTED_REPLY: &str = "Jarvis restarted while working on this, so it stopped part-way and was not run again. Reply here to carry on in the same conversation.";
pub const FINISHED_BEFORE_RESTART_REPLY: &str = "This request finished just before Jarvis restarted, but its answer was lost. Ask again if you still need it.";
pub const SESSION_UNCERTAIN_REPLY: &str = "This request stopped part-way inside the agent and was not run again (it may already have done some of the work). Send your next message to carry on: it starts a fresh session here.";

pub type TurnReply = anyhow::Result<String>;

#[derive(Debug, Clone)]
pub struct WhatsappTurn {
    pub conversation: SurfaceConversationRef,
    pub turn: SurfaceTurnRef,
    pub prompt: String,
}

impl WhatsappTurn {
    /// A turn for an already-admitted conversation, keyed by the inbound
    /// message's stable id so a redelivered message replays instead of rerunning.
    pub fn new(
        conversation: SurfaceConversationRef,
        message: &WaMessage,
        prompt: String,
    ) -> anyhow::Result<Self> {
        let turn = SurfaceTurnRef::new(conversation.clone(), message.stable_id())?;
        Ok(Self { conversation, turn, prompt })
    }

    /// Only an admitted owner gets a turn; echoes and rejected senders do not.
    pub fn from_admission(admission: &Admission, message: &WaMessage) -> anyhow::Result<Option<Self>> {
        let Admission::Owner { conversation, .. } = admission else {
            return Ok(None);
        };
        Self::new(conversation.clone(), message, Self::prompt(message)).map(Some)
    }

    pub fn owner(
        account_id: impl Into<String>,
        message: &WaMessage,
        thread: Option<String>,
    ) -> anyhow::Result<Self> {
        let platform = SurfacePlatform::new("whatsapp")?;
        let account = SurfaceAccountRef::new(platform, account_id)?;
        let conversation = SurfaceConversationRef::new(account, message.chat.bare(), thread)?;
        Self::new(conversation, message, Self::prompt(message))
    }

    fn prompt(message: &WaMessage) -> String {
        let quoted = message.metadata.quoted_message_id.trim();
        if quoted.is_empty() {
            message.body_with_media()
        } else {
            format!("[replying to message {quoted}]\n{}", message.body_with_media())
        }
    }
}

pub type ProviderSelection =
    Arc<dyn Fn(&SurfaceConversationRef) -> anyhow::Result<Option<ProviderKind>> + Send + Sync>;

/// The conversation's stored selection (`model set` from WhatsApp writes it
/// under the conversation's storage key), falling back to the daemon default.
pub fn default_selection() -> ProviderSelection {
    Arc::new(|conversation| {
        augmentagent_channel_core::model_selection::SelectionStore::new(
            augmentagent_channel_core::model_selection::config_path(),
        )
        .selected(Some(&conversation.storage_key()))
    })
}

pub struct WhatsappConversationHarness {
    store: Arc<Store>,
    query: Arc<dyn QueryHandler>,
    selection: ProviderSelection,
    owner_authorized: bool,
}

impl WhatsappConversationHarness {
    pub fn new(store: Arc<Store>, query: Arc<dyn QueryHandler>) -> Self {
        Self {
            store,
            query,
            selection: default_selection(),
            owner_authorized: true,
        }
    }

    /// The caller's admission decides whether the turn carries owner
    /// authority (`AuditCtx::owner_authorized`); the harness does not widen it.
    pub fn with_owner_authorized(mut self, owner_authorized: bool) -> Self {
        self.owner_authorized = owner_authorized;
        self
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
            owner_authorized: self.owner_authorized,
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
