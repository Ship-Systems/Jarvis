//! The "Save as rule" button on a card reposted by a free-form Revise (#808).

use std::sync::Arc;

use serenity::all::{ComponentInteraction, Context, CreateInteractionResponseFollowup};
use tracing::warn;

use crate::ApprovalActionHandler;

/// Save the card's latest Revise feedback and tell the owner alone how it
/// went. The caller has already checked that the owner clicked.
pub(crate) async fn handle(
    ctx: &Context,
    component: &ComponentInteraction,
    handler: Option<Arc<dyn ApprovalActionHandler>>,
    action_id: String,
) {
    if let Err(e) = component.defer_ephemeral(&ctx.http).await {
        warn!(%action_id, "failed to defer Save as rule: {e}");
        return;
    }
    let text = reply(handler.as_deref(), &action_id).await;
    let followup = CreateInteractionResponseFollowup::new()
        .content(text)
        .ephemeral(true);
    if let Err(e) = component.create_followup(&ctx.http, followup).await {
        warn!(%action_id, "failed to answer Save as rule: {e}");
    }
}

async fn reply(handler: Option<&dyn ApprovalActionHandler>, action_id: &str) -> String {
    let saved = match handler {
        Some(handler) => handler.save_feedback_rule(action_id).await,
        None => Err("no action handler configured".into()),
    };
    saved.unwrap_or_else(|why| format!("Not saved: {why}."))
}

#[cfg(test)]
mod tests {
    use super::reply;

    #[tokio::test]
    async fn save_as_rule_says_why_nothing_was_saved() {
        assert_eq!(
            reply(None, "act-1").await,
            "Not saved: no action handler configured."
        );
    }
}
