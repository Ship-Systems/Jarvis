//! #3643 — the owner's card for wiki claims whose source was deleted: keep,
//! edit or remove each one. A sender the owner marked as junk gets the same card.
//!
//! The card never shows a claim, because a claim may quote what was deleted,
//! and a card is stored by Discord and copied to other surfaces. It shows
//! where the claim is and how much else supports it. "View or edit" opens the
//! claim in a modal that only the owner sees and that is not mirrored.
//!
//! The buttons use their own `wr:` custom-id namespace.

use std::path::Path;

use augmentagent_store::source_deletions::{ClaimKind, ClaimReview, ClaimReviewStatus, ReviewReason};
use augmentagent_store::Store;
use augmentagent_wiki::source_review::{claim_text, decide, Decision, Outcome};
use serenity::all::{
    ButtonStyle, CreateActionRow, CreateButton, CreateInputText, CreateMessage, CreateModal,
    InputTextStyle,
};

pub const CUSTOM_ID_PREFIX: &str = "wr:";
/// Claims per card: Discord allows five button rows.
pub const MAX_CLAIMS: usize = 5;
/// Why the claim is missing from the card, and what the owner can do.
pub const EXPLANATION: &str = "The claims are not shown here because they may quote it. Nothing \
     changes until you decide. To read, keep, edit or remove one from a terminal: `augmentagent wiki \
     reviews`.";
/// Discord's limit for a modal text field.
const MODAL_CHARS: usize = 4000;

/// Pending reviews of one deleted source, or of one junk sender's messages.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SourceReviewNotice {
    pub reviews: Vec<ClaimReview>,
}

impl SourceReviewNotice {
    fn reason(&self) -> ReviewReason {
        self.reviews.first().map_or(ReviewReason::Deleted, |r| r.reason)
    }

    pub fn title(&self) -> &'static str {
        match self.reason() {
            ReviewReason::Deleted => "Wiki claims to review: a source was deleted",
            ReviewReason::Junk => "Wiki claims to review: you marked a sender as junk",
        }
    }

    pub fn text(&self) -> String {
        let junk = self.reason() == ReviewReason::Junk;
        let what = match self.reviews.first().map(|r| r.platform.as_str()) {
            _ if junk => "You marked a sender as junk",
            Some("slack") => "A Slack message was deleted",
            Some("apple_notes") => "An Apple Note was deleted (or locked)",
            _ => "A source was deleted",
        };
        let on = self
            .reviews
            .first()
            .and_then(|r| chrono::DateTime::from_timestamp_millis(r.deleted_at_ms))
            .map(|t| format!(" on {}", t.format("%Y-%m-%d")))
            .unwrap_or_default();
        let cited = if junk { "messages from them" } else { "it" };
        let mut out = format!("{what}{on}, and the wiki cites {cited}. {EXPLANATION}");
        for (n, review) in self.reviews.iter().enumerate() {
            out.push_str(&format!("\n{}. {}", n + 1, describe(review)));
        }
        out
    }
}

/// One claim, by place only.
pub fn describe(review: &ClaimReview) -> String {
    let at = &review.at;
    let others = match at.other_sources {
        0 => "no other source".to_string(),
        1 => "1 other source".to_string(),
        n => format!("{n} other sources"),
    };
    let page = at.page.replace('`', "'");
    match at.kind {
        ClaimKind::Page => format!(
            "`{page}` lists it as a source, but no single claim cites it ({others} on the page)"
        ),
        _ => {
            let place = match (&at.section, at.kind) {
                (Some(section), _) => format!(" in {section}"),
                (None, ClaimKind::Field) => " in the page's frontmatter".to_string(),
                (None, _) => String::new(),
            };
            let by_hand = if at.removable {
                ""
            } else {
                "; it can only be removed by hand"
            };
            format!("`{page}`, line {}{place}: {others}{by_hand}", at.line)
        }
    }
}

/// How much of a claim's hash a save control carries.
const SHOWN_CHARS: usize = 16;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Control {
    Keep(i64),
    Edit(i64),
    Remove(i64),
    /// The submitted modal; `shown` starts the hash of the claim it opened
    /// with, so an edit never replaces a claim the owner did not see.
    Save {
        id: i64,
        shown: String,
    },
}

impl Control {
    pub fn custom_id(&self) -> String {
        match self {
            Control::Keep(id) => format!("{CUSTOM_ID_PREFIX}keep:{id}"),
            Control::Edit(id) => format!("{CUSTOM_ID_PREFIX}edit:{id}"),
            Control::Remove(id) => format!("{CUSTOM_ID_PREFIX}remove:{id}"),
            Control::Save { id, shown } => format!("{CUSTOM_ID_PREFIX}save:{id}:{shown}"),
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        let (verb, arg) = raw.strip_prefix(CUSTOM_ID_PREFIX)?.split_once(':')?;
        Some(match verb {
            "keep" => Control::Keep(arg.parse().ok()?),
            "edit" => Control::Edit(arg.parse().ok()?),
            "remove" => Control::Remove(arg.parse().ok()?),
            "save" => {
                let (id, shown) = arg.split_once(':')?;
                if shown.len() != SHOWN_CHARS || !shown.bytes().all(|b| b.is_ascii_hexdigit()) {
                    return None;
                }
                Control::Save {
                    id: id.parse().ok()?,
                    shown: shown.to_string(),
                }
            }
            _ => return None,
        })
    }

    /// The save control for a claim shown as it is recorded in `review`.
    pub fn save(review: &ClaimReview) -> Self {
        let shown = review.at.claim_hash.chars().take(SHOWN_CHARS).collect();
        Control::Save {
            id: review.id,
            shown,
        }
    }
}

/// The decisions a claim offers. A claim that cannot be changed safely from
/// here offers only Keep.
pub fn controls(review: &ClaimReview) -> Vec<(Control, &'static str)> {
    let mut out = vec![(Control::Keep(review.id), "Keep")];
    if review.at.kind == ClaimKind::Text {
        out.push((Control::Edit(review.id), "View or edit"));
    }
    if review.at.removable {
        out.push((Control::Remove(review.id), "Remove"));
    }
    out
}

pub fn notice_message(notice: &SourceReviewNotice) -> CreateMessage {
    let rows = notice
        .reviews
        .iter()
        .take(MAX_CLAIMS)
        .enumerate()
        .map(|(n, review)| {
            let buttons = controls(review).into_iter().map(|(control, label)| {
                let style = match control {
                    Control::Remove(_) => ButtonStyle::Danger,
                    _ => ButtonStyle::Secondary,
                };
                CreateButton::new(control.custom_id())
                    .label(format!("{label} {}", n + 1))
                    .style(style)
            });
            CreateActionRow::Buttons(buttons.collect())
        })
        .collect();
    let content: String = notice.text().chars().take(2000).collect();
    CreateMessage::new().content(content).components(rows)
}

/// The private editor for one claim, or why it cannot open.
pub fn edit_modal(store: &Store, root: Option<&Path>, id: i64) -> Result<CreateModal, String> {
    let root = root.ok_or(NO_WIKI)?;
    let failed = |e: String| format!("The claim could not be opened: {e}");
    let review = match store.claim_review(id).map_err(|e| failed(e.to_string()))? {
        Some(review) if review.status == ClaimReviewStatus::Pending => review,
        Some(review) => return Err(settled(review.status)),
        None => return Err(NO_REVIEW.into()),
    };
    let text = claim_text(root, &review)
        .map_err(|e| failed(format!("{e:#}")))?
        .ok_or_else(|| gone(&review.at.page))?;
    if text.chars().count() > MODAL_CHARS {
        return Err(format!(
            "The claim is too long to open here. Run `augmentagent wiki reviews show {id}`, or edit `{}`.",
            review.at.page
        ));
    }
    let input = CreateInputText::new(
        InputTextStyle::Paragraph,
        "Claim (nobody else sees this)",
        "claim",
    )
    .required(true)
    .max_length(MODAL_CHARS as u16)
    .value(text);
    Ok(
        CreateModal::new(Control::save(&review).custom_id(), "Edit the wiki claim")
            .components(vec![CreateActionRow::InputText(input)]),
    )
}

/// Apply a keep, remove or save control. `text` is the modal's content.
/// Callers check that it is the owner. The reply never quotes the claim.
pub async fn handle_control(
    store: &Store,
    root: Option<&Path>,
    control: &Control,
    text: Option<String>,
) -> String {
    let (id, decision) = match (control, text) {
        (Control::Keep(id), _) => (*id, Decision::Keep),
        (Control::Remove(id), _) => (*id, Decision::Remove),
        (Control::Save { id, shown }, Some(text)) => (
            *id,
            Decision::Edit {
                shown: shown.clone(),
                text,
            },
        ),
        (Control::Save { .. } | Control::Edit(_), _) => {
            return "Nothing was changed: the edited text is missing.".into();
        }
    };
    let Some(root) = root else {
        return NO_WIKI.into();
    };
    match decide(store, root, id, decision, chrono::Utc::now().timestamp_millis()).await {
        Ok(Outcome::Done { page, status }) => match status {
            ClaimReviewStatus::Kept => format!("Kept the claim in `{page}` as it is."),
            ClaimReviewStatus::Edited => format!("Saved your edit to `{page}`. {HISTORY}"),
            _ => format!("Removed the claim from `{page}`. {HISTORY}"),
        },
        Ok(Outcome::NoSuchReview) => NO_REVIEW.into(),
        Ok(Outcome::AlreadySettled(status)) => settled(status),
        Ok(Outcome::PageChanged { page }) => format!(
            "`{page}` changed since this card was posted, so nothing was changed. Check it, then press again."
        ),
        Ok(Outcome::Gone { page }) => gone(&page),
        Ok(Outcome::ByHand { page }) => format!(
            "This one cannot be changed safely from here. Edit `{page}` by hand, then press Keep."
        ),
        Ok(Outcome::Empty) => "Nothing was changed: the text was empty. Use Remove to take the claim out.".into(),
        Err(e) => format!("The decision may not have been applied: {e:#}. Check the page before repeating."),
    }
}

const NO_WIKI: &str = "Wiki reviews need a wiki directory (--wiki-dir).";
const NO_REVIEW: &str = "There is no such wiki review.";
const HISTORY: &str = "If the wiki is kept in git, its history still has the old text.";

fn settled(status: ClaimReviewStatus) -> String {
    match status {
        ClaimReviewStatus::Gone => "This claim left its page, or its sender is no longer junk; nothing to review.".into(),
        status => format!("This claim was already {}.", status.as_str()),
    }
}

fn gone(page: &str) -> String {
    format!("The claim is no longer in `{page}`, so nothing was changed.")
}

#[cfg(test)]
#[path = "source_review_tests.rs"]
mod tests;
