//! Jarvis Dashboard turn runner (spec web-dashboard-v2 D1, §5.2.1).
//!
//! `submit` records the turn and returns at once; a background task runs it
//! through `run_surface_turn_with_fallback` with the turn ref `web:<turn_id>`,
//! this registry's cancel token and the thread's fallback history. The
//! per-conversation queue runs first, so at most one turn per thread is past
//! it; inside the answer closure a global semaphore caps concurrent web
//! turns, then `queued → running` is compared-and-swapped (a failed swap
//! means the turn was cancelled). Exactly one terminal write follows. An
//! owner command (#2874) is answered before all of this, with no model
//! call, but only after the same `queued → running` swap, so a cancelled
//! command never runs.
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use augmentagent_approval_discord::{AuditCtx, QueryHandler};
use augmentagent_channel_core::reasoner::ReasonerError;
use augmentagent_channel_core::surface_turn::{
    run_surface_turn_with_fallback, SurfaceTurnOutcome, SurfaceTurnRequest,
};
use augmentagent_store::web_chat::{
    web_conversation, web_turn_ref, WebChatResult, WebSubmitted, WebThread, WebTurnEnd,
    WebTurnErrorCode, WebTurnStatus,
};
use augmentagent_store::{Store, SurfaceTurnStatus};

use crate::web_attachments;
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

/// Concurrent web turns across all threads.
pub const WEB_TURN_PERMITS: usize = 3;
const MAX_ERROR_CHARS: usize = 500;
const WEB_PHONE_UNAVAILABLE: &str = "Phone controls are unavailable in the app.";

fn web_phone_enabled() -> bool {
    matches!(std::env::var("AUGMENTAGENT_WEB_PHONE_ENABLED").as_deref(), Ok("1"))
}

/// The audit context of a web turn (spec D1, T1): owner-authenticated, no
/// Discord guild, channel or http, so Discord-posting and channel-scoped
/// tools are not attached.
pub fn web_audit_ctx(thread_id: &str, turn_id: &str) -> AuditCtx {
    AuditCtx {
        session_id: format!("web:{thread_id}:{turn_id}"),
        owner_authorized: true,
        ..AuditCtx::empty()
    }
}

fn web_yolo_audit_ctx(thread_id: &str, turn_id: &str) -> AuditCtx {
    let mut ctx = web_audit_ctx(thread_id, turn_id);
    let id = thread_id.bytes().fold(14695981039346656037_u64, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(1099511628211)
    });
    ctx.channel_id = Some(serenity::model::id::ChannelId::new(id.max(1)));
    ctx
}

fn is_yolo_thread(store: &Store, thread_id: &str) -> bool {
    store
        .web_thread(thread_id)
        .ok()
        .is_some_and(|thread| thread.title == "Yolo")
}

tokio::task_local! {
    /// The web thread whose turn is running (#2777). Set only by the runner.
    static WEB_THREAD: String;
}

/// Run `f` as part of a turn on web thread `thread_id`, so channel-scoped
/// tools bind to the thread (#2777).
pub async fn in_web_turn<F: std::future::Future>(thread_id: &str, f: F) -> F::Output {
    WEB_THREAD.scope(thread_id.to_string(), f).await
}

/// The conversation key channel-scoped tools (computer use, browser,
/// compute, newsletter, model switch) bind to: the Discord channel, or
/// `web:<thread_id>` inside a web turn. `None` for any other turn.
pub fn tool_scope(ctx: &AuditCtx) -> Option<String> {
    match ctx.channel_id {
        Some(channel) => Some(channel.get().to_string()),
        None => web_thread_scope(),
    }
}

/// `web:<thread_id>` inside a web turn.
pub fn web_thread_scope() -> Option<String> {
    WEB_THREAD.try_with(|thread| format!("web:{thread}")).ok()
}

/// A command typed in a web thread that is answered without the model, as
/// Discord answers `loop …` (#2817). The runner asks each in order; the first
/// reply ends the turn.
#[async_trait::async_trait]
pub trait WebCommand: Send + Sync {
    /// The reply to `text` in thread `thread_id`, or `None` for the model.
    async fn reply(&self, thread_id: &str, text: &str) -> Option<String>;
    /// `reply` for a turn whose login is (`verified_owner`) or is not the
    /// verified owner — a Cloudflare Access login (#3491). Commands that do
    /// not depend on identity keep the default.
    async fn reply_as(&self, thread_id: &str, text: &str, _verified_owner: bool) -> Option<String> {
        self.reply(thread_id, text).await
    }
}

/// End the turn's TabAgent session once the turn is over, so its browser
/// recording closes and uploads even when the tabagent-tool child was killed
/// before it could end the session itself (#2845).
async fn end_browser_session(thread_id: &str, turn_id: &str) {
    crate::tabagent_tool::end_turn_session(&web_audit_ctx(thread_id, turn_id)).await;
}

pub struct WebTurnRunner {
    store: Arc<Store>,
    handler: Arc<dyn QueryHandler>,
    cwd: String,
    commands: Vec<Arc<dyn WebCommand>>,
    permits: Semaphore,
    cancels: Mutex<HashMap<String, CancellationToken>>,
    /// Where the dashboard stages composer uploads; `None` refuses them.
    uploads: Option<PathBuf>,
    /// Where attached documents are kept for signing; `None` keeps none.
    signing: Option<web_attachments::Signing>,
    /// A deploy waits for the turns counted here.
    pub(crate) work: augmentagent_approval_discord::owner_work::OwnerWork,
}

impl WebTurnRunner {
    /// A runner with no pre-model commands and no uploads (tests).
    #[cfg(test)]
    pub fn new(store: Arc<Store>, handler: Arc<dyn QueryHandler>, cwd: String) -> Arc<Self> {
        Self::with_commands_and_uploads(store, handler, cwd, Vec::new(), None, None)
    }

    /// A runner that answers `commands` before the model (tests).
    #[cfg(test)]
    pub fn with_commands(
        store: Arc<Store>,
        handler: Arc<dyn QueryHandler>,
        cwd: String,
        commands: Vec<Arc<dyn WebCommand>>,
    ) -> Arc<Self> {
        Self::with_commands_and_uploads(store, handler, cwd, commands, None, None)
    }

    /// A runner that accepts composer attachments staged in `uploads` (tests).
    #[cfg(test)]
    pub fn with_uploads(
        store: Arc<Store>,
        handler: Arc<dyn QueryHandler>,
        cwd: String,
        uploads: Option<PathBuf>,
    ) -> Arc<Self> {
        Self::with_commands_and_uploads(store, handler, cwd, Vec::new(), uploads, None)
    }

    /// A runner that answers `commands` before the model and accepts composer
    /// attachments staged in `uploads`.
    pub fn with_commands_and_uploads(
        store: Arc<Store>,
        handler: Arc<dyn QueryHandler>,
        cwd: String,
        commands: Vec<Arc<dyn WebCommand>>,
        uploads: Option<PathBuf>,
        signing: Option<web_attachments::Signing>,
    ) -> Arc<Self> {
        Arc::new(Self {
            store,
            handler,
            cwd,
            commands,
            permits: Semaphore::new(WEB_TURN_PERMITS),
            cancels: Mutex::default(),
            uploads,
            signing,
            work: augmentagent_approval_discord::owner_work::owner_work().clone(),
        })
    }

    /// `turn.submit`: record the turn and, when it is new, run it in the
    /// background. A replay returns the stored status and runs nothing.
    pub fn submit(
        self: &Arc<Self>,
        thread_id: &str,
        turn_id: &str,
        text: &str,
    ) -> WebChatResult<WebSubmitted> {
        self.submit_with(thread_id, turn_id, text, &[])
    }

    /// #3491 — [`Self::submit_with`] for a turn Node marked as an owner
    /// full-mode turn (an Access login, spec D3).
    pub fn submit_full(
        self: &Arc<Self>,
        thread_id: &str,
        turn_id: &str,
        text: &str,
        attachment_ids: &[String],
        full_mode: bool,
    ) -> WebChatResult<WebSubmitted> {
        let Some(work) = self.work.admit() else {
            return Err(augmentagent_store::web_chat::WebChatError::Restarting);
        };
        if !attachment_ids.is_empty() {
            if let Ok(turn) = self.store.web_turn(turn_id) {
                if turn.thread_id != thread_id {
                    return Err(augmentagent_store::web_chat::WebChatError::TurnConflict);
                }
                return Ok(WebSubmitted { status: turn.status, fresh: false });
            }
        }
        let attachments = web_attachments::load(self.uploads.as_deref(), attachment_ids)?;
        let stored = web_attachments::owner_text(text, &attachments);
        let submitted = self.store.web_submit_turn(thread_id, turn_id, &stored)?;
        if submitted.fresh {
            let token = CancellationToken::new();
            self.registry().insert(turn_id.to_string(), token.clone());
            let runner = Arc::clone(self);
            let (thread_id, turn_id, text) =
                (thread_id.to_string(), turn_id.to_string(), text.to_string());
            tokio::spawn(async move {
                let _work = work;
                runner
                    .run(&thread_id, &turn_id, &text, attachments, token, full_mode)
                    .await
            });
        }
        Ok(submitted)
    }

    /// [`Self::submit`] with staged composer uploads. The owner message
    /// records the attached and skipped files; the files reach the model
    /// only when the turn runs. A replay of a turn with attachments returns
    /// the stored status, since its uploads were consumed by the first run.
    pub fn submit_with(
        self: &Arc<Self>,
        thread_id: &str,
        turn_id: &str,
        text: &str,
        attachment_ids: &[String],
    ) -> WebChatResult<WebSubmitted> {
        self.submit_full(thread_id, turn_id, text, attachment_ids, false)
    }

    /// `turn.cancel`: fire the token if one is registered, and cancel a
    /// queued turn outright. A running turn is cancelled by its runner.
    pub fn cancel(&self, turn_id: &str) -> WebChatResult<WebTurnStatus> {
        if let Some(token) = self.registry().get(turn_id) {
            token.cancel();
        }
        self.store.web_cancel_queued_turn(turn_id)
    }

    /// `thread.reset_session`, refused while the thread is busy.
    pub fn reset_session(&self, thread_id: &str) -> WebChatResult<WebThread> {
        self.store.web_reset_session(thread_id)
    }

    fn registry(&self) -> std::sync::MutexGuard<'_, HashMap<String, CancellationToken>> {
        self.cancels.lock().expect("web cancel registry poisoned")
    }

    async fn command_reply(&self, thread_id: &str, text: &str, verified_owner: bool) -> Option<String> {
        for command in &self.commands {
            if let Some(reply) = command.reply_as(thread_id, text, verified_owner).await {
                return Some(reply);
            }
        }
        None
    }

    /// Commands do not consume attachments as model input. Consume staged
    /// uploads anyway, so a command turn cannot leave them behind.
    async fn discard_command_attachments(&self, attachments: &[web_attachments::WebAttachment]) {
        if let (Some(dir), false) = (&self.uploads, attachments.is_empty()) {
            for attachment in attachments {
                let _ = tokio::fs::remove_file(dir.join(&attachment.id)).await;
                let _ = tokio::fs::remove_file(dir.join(format!("{}.json", attachment.id))).await;
            }
        }
    }

    async fn run(
        &self,
        thread_id: &str,
        turn_id: &str,
        text: &str,
        attachments: Vec<web_attachments::WebAttachment>,
        token: CancellationToken,
        full_mode: bool,
    ) {
        // App phone controls are opt-in until the external phone backend is
        // qualified for this surface. Recognized commands must never reach a
        // model while controls are disabled.
        if attachments.is_empty()
            && !web_phone_enabled()
            && augmentagent_phone::commands::recognizes(text)
        {
            return self.answer_command(turn_id, WEB_PHONE_UNAVAILABLE);
        }
        // #2874 — an owner command is answered without a model call, after
        // the same claim, so a cancelled turn runs no command.
        if let Some(reply) = self.command_reply(thread_id, text, full_mode).await {
            self.discard_command_attachments(&attachments).await;
            return self.answer_command(turn_id, &reply);
        }
        if self.handler.is_web_owner_command(text) {
            self.discard_command_attachments(&attachments).await;
            return self.run_command(thread_id, turn_id, text).await;
        }
        // The turn's attachment files, deleted once the model call returns.
        let prepared = match (&self.uploads, attachments.is_empty()) {
            (Some(dir), false) => Some(
                web_attachments::prepare(
                    dir,
                    Path::new("/tmp"),
                    // A yolo thread stays apart from the owner's own files.
                    self.signing.as_ref().filter(|_| !is_yolo_thread(&self.store, thread_id)),
                    thread_id,
                    web_attachments::turn_seq(turn_id),
                    text,
                    &attachments,
                )
                .await,
            ),
            _ => None,
        };
        let current = prepared.as_ref().map_or(text, |p| p.prompt.as_str());
        let turn = web_turn_ref(thread_id, turn_id);
        let request = SurfaceTurnRequest {
            turn: &turn,
            history: "",
            current,
            cwd: &self.cwd,
        };
        let store = &self.store;
        // #3406 — a web turn runs as a chat turn so its calls are timed.
        let chat_turn = augmentagent_channel_core::chat_turn::begin_text_turn(
            current,
            Some(Arc::clone(&self.store)),
        );
        let failed_flag = AtomicBool::new(false);
        let answer_failed = &failed_flag;
        let started_flag = AtomicBool::new(false);
        let started = &started_flag;
        let result = augmentagent_channel_core::chat_turn::within(chat_turn, run_surface_turn_with_fallback(
            store,
            request,
            || {
                augmentagent_channel_core::model_selection::SelectionStore::new(
                    augmentagent_channel_core::model_selection::config_path(),
                )
                .selected(Some(&format!("web:{thread_id}")))
            },
            // #2812 — a latched native provider falls back like Discord.
            |provider| self.handler.native_provider_ready(provider.name()),
            Some(&token),
            |prompt: String| async move {
                let _permit = self.permits.acquire().await?;
                // #3276 — a turn that falls back after its provider failed
                // answers twice; it starts once.
                if !started.swap(true, Ordering::SeqCst) && !store.web_start_turn(turn_id)? {
                    anyhow::bail!("web turn was cancelled before it started");
                }
                let yolo = is_yolo_thread(store, thread_id);
                let ctx = if yolo {
                    web_yolo_audit_ctx(thread_id, turn_id)
                } else {
                    web_audit_ctx(thread_id, turn_id)
                };
                let answer = in_web_turn(thread_id, async {
                    if yolo {
                        // A yolo thread stays isolated: never owner history,
                        // never owner full mode.
                        augmentagent_approval_discord::interaction::yolo_turn(
                            true,
                            self.handler.answer(&ctx, &prompt),
                        )
                        .await
                    } else {
                        // #3491 — an Access login's turn runs in owner full mode.
                        augmentagent_approval_discord::interaction::full_mode_turn(
                            full_mode,
                            augmentagent_approval_discord::interaction::owner_history(
                                true,
                                self.handler.answer(&ctx, &prompt),
                            ),
                        )
                        .await
                    }
                })
                .await;
                answer_failed.store(answer.is_err(), Ordering::SeqCst);
                answer
            },
            || async { Ok(store.web_fallback_history(thread_id, turn_id)?) },
        ))
        .await;
        // The model is done with the turn's attachment files; delete them
        // before the terminal write, so a finished turn leaves none behind.
        drop(prepared);
        let end = match &result {
            Ok(SurfaceTurnOutcome::Answered(reply)) => WebTurnEnd::Done(reply),
            Ok(SurfaceTurnOutcome::Cancelled) => WebTurnEnd::Cancelled,
            Err(error) => {
                let code = self.classify(&turn, error, answer_failed.load(Ordering::SeqCst));
                tracing::warn!(turn_id, code = code.as_str(), error = %format!("{error:#}"),
                    "web turn failed");
                let text: String = format!("{error:#}").chars().take(MAX_ERROR_CHARS).collect();
                self.end(turn_id, WebTurnEnd::Failed(code, &text));
                return end_browser_session(thread_id, turn_id).await;
            }
        };
        self.end(turn_id, end);
        end_browser_session(thread_id, turn_id).await;
    }

    /// Claim the turn, then run the owner command and record its reply as
    /// the turn's answer. A turn cancelled while queued stays cancelled and
    /// the command never runs, so a cancelled turn changes no state and
    /// kills no process.
    async fn run_command(&self, thread_id: &str, turn_id: &str, text: &str) {
        match self.store.web_start_turn(turn_id) {
            Ok(true) => {}
            Ok(false) => {
                self.registry().remove(turn_id);
                return;
            }
            Err(error) => {
                let text: String = error.to_string().chars().take(MAX_ERROR_CHARS).collect();
                return self.end(turn_id, WebTurnEnd::Failed(WebTurnErrorCode::Internal, &text));
            }
        }
        match self.handler.web_owner_command(thread_id, turn_id, text).await {
            Some(reply) => self.end(turn_id, WebTurnEnd::Done(&reply)),
            // `is_web_owner_command` accepted the text, so this cannot
            // happen; the claimed turn still needs its one terminal write.
            None => {
                tracing::error!(turn_id, "web owner command gave no reply");
                self.end(
                    turn_id,
                    WebTurnEnd::Failed(WebTurnErrorCode::Internal, "owner command gave no reply"),
                );
            }
        }
    }

    /// Record a command reply as the turn's answer. A turn cancelled while
    /// queued stays cancelled and gets no reply.
    fn answer_command(&self, turn_id: &str, reply: &str) {
        match self.store.web_start_turn(turn_id) {
            Ok(true) => self.end(turn_id, WebTurnEnd::Done(reply)),
            Ok(false) => {
                self.registry().remove(turn_id);
            }
            Err(error) => {
                let text: String = error.to_string().chars().take(MAX_ERROR_CHARS).collect();
                self.end(turn_id, WebTurnEnd::Failed(WebTurnErrorCode::Internal, &text));
            }
        }
    }

    fn end(&self, turn_id: &str, end: WebTurnEnd<'_>) {
        // A false result means the row already left the states `end` applies
        // to (cancelled while queued); the row is then already terminal.
        if let Err(error) = self.store.web_end_turn(turn_id, end) {
            tracing::error!(turn_id, error = %error, "web turn terminal write failed");
        }
        self.registry().remove(turn_id);
    }

    /// Turn error code (§5.2.1). `uncertain_session` comes from a store
    /// probe, never from the error text.
    fn classify(
        &self,
        turn: &augmentagent_store::SurfaceTurnRef,
        error: &anyhow::Error,
        answer_failed: bool,
    ) -> WebTurnErrorCode {
        if matches!(
            ReasonerError::find_in(error),
            Some(ReasonerError::Interrupted { .. })
        ) {
            return WebTurnErrorCode::Interrupted;
        }
        let conversation_uncertain = self
            .store
            .surface_conversation(&web_conversation(turn.conversation().conversation_id()))
            .ok()
            .flatten()
            .is_some_and(|binding| binding.uncertain);
        let claim_unresolved = self
            .store
            .surface_turn_state(turn)
            .ok()
            .flatten()
            .is_some_and(|state| {
                state.status != SurfaceTurnStatus::Complete && state.resolution.is_none()
            });
        if conversation_uncertain || claim_unresolved {
            WebTurnErrorCode::UncertainSession
        } else if answer_failed {
            WebTurnErrorCode::ProviderError
        } else {
            WebTurnErrorCode::Internal
        }
    }
}
