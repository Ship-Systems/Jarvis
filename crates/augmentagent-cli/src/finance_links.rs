//! The daemon's side of a bank-link request (#2416): ask for approval where it
//! is needed, make the link, send it to the owner's DM, and say how it ended.
//! The URL lives only in this process's memory and in the DM's link button.

use std::path::Path;

use anyhow::Result;
use augmentagent_approval_discord::{ApprovalActionOutcome, ApprovalBroker, ApprovalError, OwnerDm};
use augmentagent_finance::requests::LinkRequest;
use augmentagent_finance::{connect, Client, ConnectOptions, FinanceStore, KeyringVault};
use augmentagent_store::{ActionStatus, ActionWithEmail, Email, Store, TriageResult};
use tracing::{info, warn};

/// `emails.platform` of the approval card for a statements link.
pub(crate) const PLATFORM: &str = "finance-link";

/// A link ready to send, and the session that will report on it.
struct Link {
    session: String,
    url: String,
}

/// One pass. Costs one local query when nothing is open.
pub(crate) async fn tick(db: &Path, store: &Store, broker: &dyn ApprovalBroker) -> Result<()> {
    let env = crate::finance::environment()?;
    let make = |request: LinkRequest| {
        let (db, env) = (db.to_path_buf(), env.clone());
        async move {
            // The bank client and keyring stay off the async threads, as in
            // the completion worker.
            tokio::task::spawn_blocking(move || {
                tokio::runtime::Builder::new_current_thread().enable_all().build()?.block_on(create(&db, &env, &request))
            })
            .await?
        }
    };
    pass(db, &env, store, broker, chrono::Utc::now(), make).await
}

async fn create(db: &Path, env: &str, request: &LinkRequest) -> Result<Link> {
    let made = connect(
        &Client::from_env(env)?,
        &FinanceStore::open(db)?,
        &KeyringVault,
        env,
        ConnectOptions {
            alias: &request.alias,
            countries: &["US".to_string()],
            update_item: request.update_item.as_deref(),
            statements: request.statements,
        },
    )
    .await?;
    let text = |name: &str| made[name].as_str().map(str::to_string).ok_or_else(|| anyhow::anyhow!("no {name} in the new session"));
    Ok(Link { session: text("session_id")?, url: text("url")? })
}

async fn pass<F, Fut>(
    db: &Path,
    env: &str,
    store: &Store,
    broker: &dyn ApprovalBroker,
    now: chrono::DateTime<chrono::Utc>,
    make: F,
) -> Result<()>
where
    F: Fn(LinkRequest) -> Fut,
    Fut: std::future::Future<Output = Result<Link>>,
{
    // The finance connection is not `Sync`, so it is reopened around awaits.
    let open = || FinanceStore::open(db);
    if !open()?.has_link_work(env)? {
        return Ok(());
    }
    let waiting = open()?.link_requests_to_approve(env)?;
    for request in waiting {
        approval(db, env, store, broker, &request).await?;
    }
    let claimed = open()?.claim_link_request(env, now)?;
    if let Some(request) = claimed {
        let id = request.id.clone();
        let failure = match make(request).await {
            Err(error) => {
                // The bank's error names no URL or token, but keep it here.
                warn!("bank link {id} not created: {error:#}");
                Some("link_not_created")
            }
            Ok(link) => {
                open()?.set_link_session(env, &id, &link.session)?;
                match broker.post_owner_dm(OwnerDm::Link { url: link.url }).await {
                    Ok(()) => None,
                    Err(error) => {
                        warn!("bank link {id} not sent: {}", dm_error(&error));
                        Some("dm_not_delivered")
                    }
                }
            }
        };
        match failure {
            None => open()?.link_delivered(env, &id)?,
            Some(code) => open()?.link_not_delivered(env, &id, code, now)?,
        }
    }
    let finished = open()?.finished_links(env)?;
    for request in finished {
        let body = match request.state.as_str() {
            "imported" => open()?.link_summary(&request, env)?,
            "expired" => format!("The bank link for {} expired before it was used. Ask me for a new one when you are ready.", request.alias),
            _ => format!("I could not send a bank link for {}. Ask me to try again later.", request.alias),
        };
        // Recorded only once sent, so a failed DM is tried again next pass.
        match broker.post_owner_dm(OwnerDm::Text { body }).await {
            Ok(()) => {
                open()?.link_notified(env, &request.id)?;
                info!("bank link {} finished: {}", request.id, request.state);
            }
            Err(error) => warn!("bank link {} result not sent: {}", request.id, dm_error(&error)),
        }
    }
    Ok(())
}

/// Transport errors can quote the message they failed to send.
fn dm_error(error: &ApprovalError) -> &'static str {
    match error {
        ApprovalError::Unsupported(_) => "owner DMs are not supported here",
        _ => "Discord refused or did not answer",
    }
}

async fn approval(db: &Path, env: &str, store: &Store, broker: &dyn ApprovalBroker, request: &LinkRequest) -> Result<()> {
    if let Some(action) = &request.action_id {
        let status = store.get_action_with_email(action)?.map(|a| a.action.status);
        match status.as_deref() {
            Some("pending") => {}
            Some("sent") => FinanceStore::open(db)?.answer_link_approval(env, &request.id, true)?,
            _ => FinanceStore::open(db)?.answer_link_approval(env, &request.id, false)?,
        }
        return Ok(());
    }
    let body = format!(
        "Connect {} and fetch its statements. Statement refreshes can be billed. Approve to get the link in a DM.",
        request.alias
    );
    let email = Email {
        message_id: format!("{PLATFORM}:{}", request.id),
        thread_id: None,
        from: "Jarvis".into(),
        to: String::new(),
        cc: String::new(),
        attachments: vec![],
        subject: "Bank link with statements".into(),
        body: body.clone(),
        date: chrono::Utc::now().to_rfc3339(),
        account_entity_id: None,
        platform: PLATFORM.into(),
        kind: "bank_link".into(),
    };
    store.upsert_email(&email)?;
    let action = store.log_action(&email.message_id, None, &email.from, &email.subject, Some(&body), Some(&body), ActionStatus::Pending)?;
    // Recorded before posting: the approval queue re-posts a card that failed.
    FinanceStore::open(db)?.set_link_action(env, &request.id, &action)?;
    if broker.post_approval(&action, &email, &body).await.is_err() {
        warn!("bank link {} approval card left for the approval queue", request.id);
    }
    Ok(())
}

/// Approve only records the answer; the next pass makes the link.
pub(crate) fn approve(store: &Store, action_id: &str, action: &ActionWithEmail) -> ApprovalActionOutcome {
    match store.try_resolve_action(action_id, ActionStatus::Sent, "finance-link", None) {
        Ok(true) => {
            let _ = store.mark_email_processed(&action.email.message_id, TriageResult::Reply);
            ApprovalActionOutcome::Approved
        }
        Ok(false) => ApprovalActionOutcome::Failed { message: "This request was already answered.".into() },
        Err(error) => ApprovalActionOutcome::Failed { message: format!("The approval could not be recorded: {error}") },
    }
}

#[cfg(test)]
#[path = "finance_links_tests.rs"]
mod tests;
