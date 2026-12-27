//! Trusted transport metadata follows the handler through spawned tasks.
use crate::{ApprovalActionHandler, ApprovalActionOutcome};
pub use augmentagent_store::approval_history::DecisionContext;
use std::{future::Future, sync::{Arc, Mutex}};
tokio::task_local! { static CURRENT: DecisionContext; static HISTORY: bool; static YOLO: bool; static FULL_MODE: bool; static VOICE: (); }
pub fn current() -> Option<DecisionContext> {
    CURRENT.try_with(Clone::clone).ok()
}
pub async fn deciding<F: Future>(ctx: DecisionContext, f: F) -> F::Output {
    CURRENT.scope(ctx, f).await
}
pub async fn owner_history<F: Future>(allowed: bool, f: F) -> F::Output {
    HISTORY.scope(allowed, f).await
}
pub fn history_allowed() -> bool {
    HISTORY.try_with(|v| *v).unwrap_or(false)
}
/// #2218 — run `f` as a yolo turn. Only the message handler, for an owner
/// message in a yolo thread, sets this; every other entry point (voice,
/// phone, iMessage owner, slash commands) leaves it false, and the isolation
/// checks then keep it out of yolo threads.
pub async fn yolo_turn<F: Future>(yolo: bool, f: F) -> F::Output {
    YOLO.scope(yolo, f).await
}
pub fn is_yolo_turn() -> bool {
    YOLO.try_with(|v| *v).unwrap_or(false)
}
/// #3406 — run `f` as a voice turn. Discord voice sets this around its
/// `answer_turn`; chat-turn timing and the chat wiki primer never start
/// inside it.
pub async fn voice_turn<F: Future>(f: F) -> F::Output {
    VOICE.scope((), f).await
}
pub fn is_voice_turn() -> bool {
    VOICE.try_with(|_| ()).is_ok()
}
type Followup = Box<dyn FnOnce() + Send>;
tokio::task_local! { static REPLY_FOLLOWUP: Arc<Mutex<Option<Followup>>>; }

/// A follow-up queued by the answering task. The Discord message handler
/// drops it on a withheld reply and runs it only after successful delivery.
#[derive(Default)]
pub struct ReplyFollowup(Arc<Mutex<Option<Followup>>>);

impl ReplyFollowup {
    pub async fn scope<F: Future>(&self, future: F) -> F::Output {
        REPLY_FOLLOWUP.scope(Arc::clone(&self.0), future).await
    }

    pub fn complete(self, delivered: bool) {
        if delivered {
            let followup = self.0.lock().unwrap_or_else(|p| p.into_inner()).take();
            if let Some(followup) = followup {
                followup();
            }
        }
    }
}

pub fn can_follow_up_after_reply() -> bool {
    REPLY_FOLLOWUP.try_with(|_| ()).is_ok()
}

pub fn after_reply(followup: impl FnOnce() + Send + 'static) {
    let _ = REPLY_FOLLOWUP.try_with(|slot| {
        *slot.lock().unwrap_or_else(|p| p.into_inner()) = Some(Box::new(followup));
    });
}

/// #3491 — facts about one Discord message that decide whether it may be a
/// full-mode turn (spec D3). The message handler fills these in.
#[derive(Debug, Clone, Copy)]
pub struct FullModeFacts {
    /// Came through a trusted webhook relay rather than from a person.
    pub relayed: bool,
    /// The author passed `is_authorized` (owner allowlist set and matched).
    pub owner_author: bool,
    /// The message is in a yolo thread.
    pub yolo_thread: bool,
    /// A DM, a query channel or extra query channel, or a thread under one.
    pub owner_conversation: bool,
}

/// Whether a Discord message may run as a full-mode turn.
pub fn full_mode_eligible(facts: FullModeFacts) -> bool {
    !facts.relayed && facts.owner_author && !facts.yolo_thread && facts.owner_conversation
}

/// The `AUGMENTAGENT_FULL_MODE` kill switch (spec D12). On unless exactly `off`.
pub fn full_mode_enabled() -> bool {
    std::env::var("AUGMENTAGENT_FULL_MODE").map_or(true, |value| value != "off")
}

/// #3491 — run `f` as a full-mode turn when `on` (spec D3). Only the Discord
/// message handler and the dashboard turn runner set this; every other entry
/// point leaves it false.
pub async fn full_mode_turn<F: Future>(on: bool, f: F) -> F::Output {
    FULL_MODE.scope(on, f).await
}

/// True inside [`full_mode_turn`]`(true, ..)` while the kill switch is on.
pub fn is_full_mode_turn() -> bool {
    FULL_MODE.try_with(|v| *v).unwrap_or(false) && full_mode_enabled()
}

/// #3491 (spec D11) — the status line a long full-mode turn keeps edited in
/// its channel, from five minutes in. `None` before then.
pub fn full_mode_progress(elapsed: std::time::Duration) -> Option<String> {
    let minutes = elapsed.as_secs() / 60;
    (minutes >= 5).then(|| format!("Still working · {minutes}m elapsed · /stop to cancel"))
}

#[cfg(test)]
mod full_mode_tests {
    use super::*;
    static ENV: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn with_switch<T>(value: Option<&str>, f: impl FnOnce() -> T) -> T {
        let _guard = ENV.lock().unwrap_or_else(|e| e.into_inner());
        match value {
            Some(v) => std::env::set_var("AUGMENTAGENT_FULL_MODE", v),
            None => std::env::remove_var("AUGMENTAGENT_FULL_MODE"),
        }
        let out = f();
        std::env::remove_var("AUGMENTAGENT_FULL_MODE");
        out
    }

    fn owner_message() -> FullModeFacts {
        FullModeFacts { relayed: false, owner_author: true, yolo_thread: false, owner_conversation: true }
    }

    #[test]
    fn progress_starts_at_five_minutes_and_counts_whole_minutes() {
        use std::time::Duration;
        assert_eq!(full_mode_progress(Duration::from_secs(299)), None);
        assert_eq!(full_mode_progress(Duration::from_secs(300)).as_deref(),
            Some("Still working · 5m elapsed · /stop to cancel"));
        assert_eq!(full_mode_progress(Duration::from_secs(3725)).as_deref(),
            Some("Still working · 62m elapsed · /stop to cancel"));
    }

    #[test]
    fn only_an_owner_message_in_an_owner_conversation_is_eligible() {
        assert!(full_mode_eligible(owner_message()));
        assert!(!full_mode_eligible(FullModeFacts { relayed: true, ..owner_message() }), "relay");
        assert!(!full_mode_eligible(FullModeFacts { owner_author: false, ..owner_message() }), "non-owner or allowlist unset");
        assert!(!full_mode_eligible(FullModeFacts { yolo_thread: true, ..owner_message() }), "yolo thread");
        assert!(!full_mode_eligible(FullModeFacts { owner_conversation: false, ..owner_message() }), "other channel");
    }

    #[test]
    fn the_kill_switch_is_on_unless_exactly_off() {
        // Stage 3 of #3491 turns full mode on by default; `off` is the
        // one-line response to anything unexpected (spec D12, R1).
        assert!(with_switch(None, full_mode_enabled));
        assert!(with_switch(Some("on"), full_mode_enabled));
        assert!(!with_switch(Some("off"), full_mode_enabled));
        assert!(with_switch(Some("1"), full_mode_enabled), "anything but off");
    }

    #[tokio::test]
    async fn the_marker_is_false_outside_its_scope_and_follows_the_switch() {
        let _guard = ENV.lock().unwrap_or_else(|e| e.into_inner());
        std::env::set_var("AUGMENTAGENT_FULL_MODE", "on");
        assert!(!is_full_mode_turn(), "default is false");
        assert!(full_mode_turn(true, async { is_full_mode_turn() }).await);
        assert!(!full_mode_turn(false, async { is_full_mode_turn() }).await);
        std::env::set_var("AUGMENTAGENT_FULL_MODE", "off");
        assert!(!full_mode_turn(true, async { is_full_mode_turn() }).await, "switch off wins");
        std::env::remove_var("AUGMENTAGENT_FULL_MODE");
        assert!(full_mode_turn(true, async { is_full_mode_turn() }).await, "default is on");
    }
}

struct Contextual {
    inner: Arc<dyn ApprovalActionHandler>,
    ctx: DecisionContext,
}
pub fn contextual(
    inner: Option<Arc<dyn ApprovalActionHandler>>,
    ctx: DecisionContext,
) -> Option<Arc<dyn ApprovalActionHandler>> {
    inner.map(|inner| Arc::new(Contextual { inner, ctx }) as Arc<dyn ApprovalActionHandler>)
}
#[async_trait::async_trait]
impl ApprovalActionHandler for Contextual {
    async fn approve(&self, id: &str) -> ApprovalActionOutcome {
        deciding(self.ctx.clone(), self.inner.approve(id)).await
    }
    async fn skip(&self, id: &str) -> ApprovalActionOutcome {
        deciding(self.ctx.clone(), self.inner.skip(id)).await
    }
    async fn revise(&self, id: &str, feedback: &str) -> ApprovalActionOutcome {
        deciding(self.ctx.clone(), self.inner.revise(id, feedback)).await
    }
    async fn schedule(&self, id: &str, at_ms: i64) -> ApprovalActionOutcome {
        deciding(self.ctx.clone(), self.inner.schedule(id, at_ms)).await
    }
    async fn reschedule(&self, id: &str, at_ms: i64) -> ApprovalActionOutcome {
        deciding(self.ctx.clone(), self.inner.reschedule(id, at_ms)).await
    }
    async fn send_now(&self, id: &str) -> ApprovalActionOutcome {
        deciding(self.ctx.clone(), self.inner.send_now(id)).await
    }
    async fn cancel_schedule(&self, id: &str) -> ApprovalActionOutcome {
        deciding(self.ctx.clone(), self.inner.cancel_schedule(id)).await
    }
    async fn back_to_queue(&self, id: &str) -> ApprovalActionOutcome {
        deciding(self.ctx.clone(), self.inner.back_to_queue(id)).await
    }
    // Not a decision: nothing about the action changes.
    async fn save_feedback_rule(&self, id: &str) -> Result<String, String> {
        self.inner.save_feedback_rule(id).await
    }
    async fn recompose(&self, id: &str) -> ApprovalActionOutcome {
        deciding(self.ctx.clone(), self.inner.recompose(id)).await
    }
    async fn calendar_decline(&self, id: &str) -> ApprovalActionOutcome {
        deciding(self.ctx.clone(), self.inner.calendar_decline(id)).await
    }
    async fn is_resolved(&self, id: &str) -> bool {
        self.inner.is_resolved(id).await
    }
    async fn is_schedule_live(&self, id: &str) -> bool {
        self.inner.is_schedule_live(id).await
    }
}

pub fn draft_revision(draft: &str) -> String {
    use sha2::{Digest, Sha256};
    let (human, _) = crate::split_time_warning(draft);
    let (human, needs) = crate::split_needs_input(&human);
    let (prose, _) = crate::layout::split_trailing_envelope_markers(&human);
    let canonical = serde_json::to_vec(&(
        prose.trim_end(),
        needs.iter().map(|n| (&n.kind, &n.text)).collect::<Vec<_>>(),
    ))
    .unwrap_or_default();
    format!("{:x}", Sha256::digest(canonical))[..16].to_string()
}

/// Local-only controls use the same durable decision/unknown-outcome fence.
/// The transport must authorize the actor before entering here.
pub fn local_decision<T>(
    store: &augmentagent_store::Store,
    ctx: &DecisionContext,
    id: &str,
    verb: &str,
    kind: &str,
    summary: &str,
    f: impl FnOnce() -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    let seq = store
        .begin_approval(id, ctx, verb, "local-control", kind, summary)?
        .ok_or_else(|| {
            anyhow::anyhow!("Decision already recorded or unconfirmed; no repeat operation")
        })?;
    match f() {
        Ok(value) => {
            store.finish_approval(
                seq,
                "completed",
                "Local control applied; no outbound reply sent",
            )?;
            Ok(value)
        }
        Err(error) => {
            store.finish_approval(
                seq,
                "unconfirmed",
                "Local control interrupted; check its persisted state before retrying",
            )?;
            Err(error)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn local_controls_record_once_and_do_not_send() {
        let d = tempfile::tempdir().unwrap();
        let s = augmentagent_store::Store::open(d.path().join("db")).unwrap();
        let ctx = DecisionContext {
            surface: "discord".into(),
            actor: "owner".into(),
            conversation: "private".into(),
            interaction_id: "click".into(),
            revision: None,
        };
        let result = local_decision(&s, &ctx, "alert1", "ack", "owner_alert", "Alert", || {
            Ok("applied")
        });
        assert_eq!(result.unwrap(), "applied");
        assert!(local_decision::<()>(
            &s,
            &ctx,
            "alert1",
            "ack",
            "owner_alert",
            "Alert",
            || panic!("duplicate effect")
        )
        .is_err());
        let rows = s.approval_history(None, 20, None).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].verb, "ack");
        assert_eq!(rows[0].actor, "owner");
    }
    #[test]
    fn draft_fingerprint_survives_card_decoration_and_changes_with_content() {
        let draft = "Hello,\nHere is the proposal.";
        assert_eq!(
            draft_revision(draft),
            draft_revision(&format!(
                "{draft}\n\n[to: reader@example.test]\n[attachment: proposal.pdf]"
            ))
        );
        assert_ne!(draft_revision(draft), draft_revision("Updated proposal"));
    }
    #[tokio::test]
    async fn history_permission_is_task_scoped_and_does_not_leak() {
        assert!(!history_allowed());
        owner_history(true, async {
            assert!(history_allowed());
            assert!(!tokio::spawn(async { history_allowed() }).await.unwrap());
        })
        .await;
        assert!(!history_allowed());
    }
}
