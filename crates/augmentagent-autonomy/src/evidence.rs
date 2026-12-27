//! D7 — autonomy needs complete, enabled evidence: the action's newest
//! draft-context receipt exists (so retrieval was enabled and attached
//! before the card), its review finished, it recorded no gaps, and the
//! draft carries no `<!--aa:assumes` block and no needs-input marker.

use std::sync::LazyLock;

use augmentagent_store::rusqlite::{params, OptionalExtension};
use augmentagent_store::Store;
use regex::Regex;

/// `Ok(())` when the evidence is complete; `Err(why)` otherwise.
pub fn check(store: &Store, action_id: &str, draft: &str) -> Result<(), String> {
    let receipts = store
        .draft_context_receipts(action_id)
        .map_err(|e| format!("store: {e}"))?;
    let Some(raw) = receipts.last() else {
        return Err(
            "no evidence receipt attached (retrieval disabled or not attached before the card)"
                .into(),
        );
    };
    let receipt: serde_json::Value =
        serde_json::from_str(raw).map_err(|e| format!("unreadable receipt: {e}"))?;
    if receipt.get("review_finished").and_then(|v| v.as_bool()) != Some(true) {
        return Err("the context review did not finish".into());
    }
    match receipt.get("gaps").and_then(|v| v.as_array()) {
        Some(g) if g.is_empty() => {}
        Some(g) => return Err(format!("{} context gap(s)", g.len())),
        None => return Err("receipt has no gaps list".into()),
    }
    if draft.contains("<!--aa:assumes") {
        return Err("the draft assumes facts".into());
    }
    if !augmentagent_approval_discord::split_needs_input(draft)
        .1
        .is_empty()
    {
        return Err("the draft is missing information".into());
    }
    Ok(())
}

/// #3278 — autonomy once asked a teammate, as the owner, a question the owner
/// had already settled by email, and claimed "I have conflicting invites",
/// which was true only of a third party's note. A complete receipt does not
/// catch that: the review finished without ever opening the owner's side.
///
/// So a reply that asks something, or says what the owner has, needs or is
/// doing, runs unattended only when the facts it was written from cite
/// something the owner sent or an event on their calendar. Everything else
/// goes to a card. `Err` names what was found, never the text.
///
/// This checks that the owner's side was consulted, not that it answers the
/// question; that judgement stays with the evidence review.
pub fn check_grounded(store: &Store, action_id: &str, text: &str) -> Result<(), String> {
    let Some(what) = needs_owner_grounding(text) else {
        return Ok(());
    };
    let receipts = store
        .draft_context_receipts(action_id)
        .map_err(|e| format!("store: {e}"))?;
    let receipt: serde_json::Value = receipts
        .last()
        .and_then(|raw| serde_json::from_str(raw).ok())
        .unwrap_or_default();
    let sources = receipt["fact_sources"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|ids| ids.as_array())
        .flatten()
        .filter_map(|id| id.as_str());
    for id in sources {
        if id.starts_with("calendar:") || owner_sent(store, id)? {
            return Ok(());
        }
    }
    Err(format!(
        "the reply {what}, and nothing you sent or have on your calendar backs it"
    ))
}

fn needs_owner_grounding(text: &str) -> Option<&'static str> {
    static ASKS: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)\?|\b(?:can|could|would|will) you\b|\bplease confirm\b|\blet me know (?:if|whether|which|what|when|where|who|how)\b")
            .expect("static regex")
    });
    static OWNER_STATE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"(?ix)\bi(?:['\u{2019}]ve|\ have|\ had|\ need|\ want|\ prefer|\ own|\ booked|\ already
                |\ (?:don|didn)['\u{2019}]?t|\ (?:do|did)\ not|\ can['\u{2019}]?t|\ cannot)\b
              |\b(?:i['\u{2019}]m|i\ am|i\ was)\ (?:not\ )?(?:free|busy|available|booked|out|away|travell?ing|in|at)\b
              |\bmy\ (?:calendar|schedule|invites?|bookings?|flight|meetings?)\b",
        )
        .expect("static regex")
    });
    if ASKS.is_match(text) {
        Some("asks a question")
    } else if OWNER_STATE.is_match(text) {
        Some("says something about you")
    } else {
        None
    }
}

/// Did the owner write this stored message, by hand or through Jarvis?
fn owner_sent(store: &Store, message_id: &str) -> Result<bool, String> {
    store
        .with_conn(|c| {
            c.query_row(
                "SELECT 1 WHERE EXISTS (SELECT 1 FROM message_index WHERE message_id = ?1 AND from_me = 1) \
                   OR EXISTS (SELECT 1 FROM self_sent_messages WHERE message_id = ?1)",
                params![message_id],
                |_| Ok(()),
            )
            .optional()
        })
        .map(|hit| hit.is_some())
        .map_err(|e| format!("store: {e}"))
}

#[cfg(test)]
mod tests {
    use super::needs_owner_grounding;

    #[test]
    fn questions_and_owner_states_need_grounding() {
        for text in [
            "Can you confirm which booking is live?",
            "Please confirm the slot",
            "Let me know which one works",
            "I have conflicting invites.",
            "I\u{2019}ve got two holds that day",
            "I need the deck first",
            "I'm travelling until Friday",
            "I am not free then",
            "I don't see it",
            "It is on my calendar",
        ] {
            assert!(needs_owner_grounding(text).is_some(), "{text}");
        }
    }

    #[test]
    fn plain_answers_do_not() {
        for text in [
            "Sounds good, see you at 3.",
            "Let me check on it.",
            "Thanks, will do!",
            "I'll send it over.",
        ] {
            assert_eq!(needs_owner_grounding(text), None, "{text}");
        }
    }
}
