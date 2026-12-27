//! `gmail list-drafts`, and the draft ids the other draft commands accept
//! (#403, #394).

use std::sync::Arc;

use anyhow::{Context, Result};
use augmentagent_channel_email::draft_list::DraftSummary;
use augmentagent_channel_email::gmail::{ComposioClient, UpdatedDraft};
use augmentagent_store::Store;

pub(crate) async fn run_list_drafts(
    store: Arc<Store>,
    account: Option<&str>,
    limit: usize,
    json: bool,
) -> Result<()> {
    let mut accounts = store.get_active_gmail_accounts()?;
    if let Some(filter) = account {
        accounts.retain(|a| super::account_matches(a, filter));
    }
    anyhow::ensure!(!accounts.is_empty(), "no active gmail account matches");
    let api_key = std::env::var("COMPOSIO_API_KEY").context("COMPOSIO_API_KEY env var required")?;
    let gmail = ComposioClient::new(api_key)
        .with_rate_limit_store(Arc::clone(&store))
        .with_call_origin("interactive");
    let mut report = Vec::new();
    for account in &accounts {
        // One throttled account must not hide the others' drafts (#482).
        let drafts = gmail
            .list_drafts(&account.entity_id, limit)
            .await
            .map_err(|e| e.to_string());
        if !json {
            print!("{}", render(&account.email, &drafts));
        }
        report.push(match drafts {
            Ok(drafts) => serde_json::json!({"account": account.email, "drafts": drafts}),
            Err(e) => serde_json::json!({"account": account.email, "error": e}),
        });
    }
    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    }
    Ok(())
}

fn render(account: &str, drafts: &Result<Vec<DraftSummary>, String>) -> String {
    let drafts = match drafts {
        Ok(drafts) => drafts,
        Err(e) => return format!("## {account} — SKIPPED: {e}\n"),
    };
    let mut out = format!("## {account} — {} draft(s)\n", drafts.len());
    for d in drafts {
        let or_dash = |v: &Option<String>| v.clone().unwrap_or_else(|| "-".into());
        out.push_str(&format!(
            "draftId={} messageId={} threadId={} subject={}\n",
            d.draft_id,
            or_dash(&d.message_id),
            or_dash(&d.thread_id),
            or_dash(&d.subject)
        ));
    }
    out
}

/// `--draft-id` as a draft id, when it was given as the id of the message
/// inside the draft. A failed lookup keeps the id as given: Gmail then says
/// what is wrong with it.
pub(crate) async fn real_draft_id(
    gmail: &ComposioClient,
    entity_id: &str,
    given: String,
) -> String {
    match gmail.resolve_draft_id(entity_id, &given).await {
        Ok(id) => {
            if id != given {
                eprintln!("note: {given} is a message id; its draft is {id}");
            }
            id
        }
        Err(e) => {
            eprintln!("warning: could not look up draft {given}: {e}");
            given
        }
    }
}

/// What `update-draft` did, without claiming a replacement that did not happen.
pub(crate) fn update_summary(updated: &UpdatedDraft, old_id: &str, account: &str) -> String {
    let new_id = &updated.id;
    match &updated.not_deleted {
        None => format!("draft updated: new id={new_id} (replaces {old_id}) account={account}"),
        Some(why) => format!(
            "draft created: new id={new_id} account={account}\n\
             old draft {old_id} NOT deleted, it is still in the mailbox: {why}\n\
             remove it with `augmentagent gmail delete-draft --draft-id <draftId>`; \
             `augmentagent gmail list-drafts` shows the draftId"
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[test]
    fn list_drafts_parses() {
        let cli = crate::Cli::try_parse_from([
            "augmentagent",
            "gmail",
            "list-drafts",
            "--account",
            "foo",
            "--json",
        ])
        .unwrap();
        let crate::Cmd::Gmail {
            op:
                crate::GmailOp::ListDrafts {
                    account,
                    limit,
                    json,
                },
        } = cli.cmd
        else {
            panic!("not list-drafts");
        };
        assert_eq!((account.as_deref(), limit, json), (Some("foo"), 20, true));
    }

    #[test]
    fn list_drafts_prints_every_id_and_a_dash_for_a_standalone_draft() {
        let drafts = vec![DraftSummary {
            draft_id: "r-1".into(),
            message_id: Some("m-1".into()),
            thread_id: None,
            subject: Some("Venue".into()),
        }];
        assert_eq!(
            render("me@example.com", &Ok(drafts)),
            "## me@example.com — 1 draft(s)\ndraftId=r-1 messageId=m-1 threadId=- subject=Venue\n"
        );
        assert!(
            render("me@example.com", &Err("rate limited".into())).contains("SKIPPED: rate limited")
        );
    }

    #[test]
    fn update_draft_never_claims_a_replacement_that_left_the_old_draft() {
        let mut updated = UpdatedDraft {
            id: "new".into(),
            not_deleted: None,
        };
        assert!(update_summary(&updated, "old", "a").contains("(replaces old)"));
        updated.not_deleted = Some("not found".into());
        let text = update_summary(&updated, "old", "a");
        assert!(
            !text.contains("replaces")
                && text.contains("NOT deleted")
                && text.contains("not found"),
            "{text}"
        );
    }
}
