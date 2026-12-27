//! `augmentagent outlook connect|status`, and the Outlook inbox in `serve`
//! (#2640). Off unless `AUGMENTAGENT_OUTLOOK_ACCOUNT` names an account that has
//! been connected. New mail gets the shared triage, draft and approval card;
//! nothing is written to the mailbox until the owner approves.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, ensure, Context, Result};
use async_trait::async_trait;
use augmentagent_approval_discord::{strip_assumes_for_send, ApprovalActionOutcome, ApprovalBroker};
use augmentagent_auth::CredentialStore;
use augmentagent_channel_core::{InboundMessageTrigger, InboundSource, Reasoner, WorkItem, WorkItemHandler};
use augmentagent_channel_email::outlook::{OutlookGraphClient, OutlookInbound, PLATFORM};
use augmentagent_channel_email::outlook_client::{OutlookClient, OutlookGrant};
use augmentagent_channel_email::outlook_outbound::OutlookDrafts;
use augmentagent_channel_imessage::{CardDrafter, ImessageReplyConfig};
use augmentagent_store::{ActionWithEmail, Email, Store};
use serde_json::Value;
use tracing::{info, warn};

pub(crate) const ACCOUNT_ENV: &str = "AUGMENTAGENT_OUTLOOK_ACCOUNT";
const CLIENT_ID_ENV: &str = "AUGMENTAGENT_OUTLOOK_CLIENT_ID";
const TENANT_ENV: &str = "AUGMENTAGENT_OUTLOOK_TENANT";
const SCOPES: &str = "offline_access User.Read Mail.ReadWrite Mail.Send";
const POLL_INTERVAL: Duration = Duration::from_secs(120);

#[derive(Debug, clap::Subcommand)]
pub(crate) enum Op {
    /// Sign in with a Microsoft device code and save the account's grant.
    Connect {
        /// The mailbox address. Signing in as anyone else is refused.
        #[arg(long)]
        account: String,
    },
    /// Whether the configured account is connected, revoked or missing.
    Status {
        /// Defaults to AUGMENTAGENT_OUTLOOK_ACCOUNT.
        #[arg(long)]
        account: Option<String>,
    },
}

/// The app registration and endpoints. Tests point both at a local server.
#[derive(Clone)]
pub(crate) struct Endpoint {
    client_id: String,
    tenant: String,
    graph: String,
    login: String,
}

impl Endpoint {
    fn new(client_id: Option<String>, tenant: Option<String>) -> Result<Self> {
        let set = |value: Option<String>, name: &str| {
            value.map(|v| v.trim().to_string()).filter(|v| !v.is_empty()).with_context(|| format!("{name} unset"))
        };
        Ok(Self {
            client_id: set(client_id, CLIENT_ID_ENV)?,
            tenant: set(tenant, TENANT_ENV)?,
            graph: "https://graph.microsoft.com/v1.0".into(),
            login: "https://login.microsoftonline.com".into(),
        })
    }

    fn from_env() -> Result<Self> {
        Self::new(std::env::var(CLIENT_ID_ENV).ok(), std::env::var(TENANT_ENV).ok())
    }

    fn client(&self, credentials: Arc<dyn CredentialStore>) -> OutlookClient {
        OutlookClient::new(credentials, &self.client_id, &self.tenant).with_base_urls(&self.graph, &self.login)
    }
}

fn credential_key(account: &str) -> String {
    account.trim().to_ascii_lowercase()
}

fn load_grant(credentials: &dyn CredentialStore, account: &str) -> Option<OutlookGrant> {
    serde_json::from_slice(&credentials.get(PLATFORM, &credential_key(account)).ok()?).ok()
}

pub(crate) async fn run(op: &Op) -> Result<()> {
    let credentials = augmentagent_auth::default_store();
    match op {
        Op::Connect { account } => {
            connect(&Endpoint::from_env()?, credentials.as_ref(), account, |prompt| println!("{prompt}")).await?;
            println!("Connected {}. Set {ACCOUNT_ENV} and restart the daemon to read it.", account.trim());
        }
        Op::Status { account } => {
            let account = account
                .clone()
                .or_else(|| std::env::var(ACCOUNT_ENV).ok())
                .filter(|a| !a.trim().is_empty())
                .with_context(|| format!("pass --account or set {ACCOUNT_ENV}"))?;
            println!("{}: {}", account.trim(), status(credentials.as_ref(), &account));
        }
    }
    Ok(())
}

fn status(credentials: &dyn CredentialStore, account: &str) -> &'static str {
    match load_grant(credentials, account) {
        None => "not connected",
        Some(grant) if grant.revoked_at_ms.is_some() => "revoked; run `augmentagent outlook connect` again",
        Some(_) => "connected",
    }
}

/// The device-code flow. Nothing is saved unless Microsoft confirms the
/// sign-in and it is for `account`.
async fn connect(
    endpoint: &Endpoint,
    credentials: &dyn CredentialStore,
    account: &str,
    show: impl Fn(&str),
) -> Result<()> {
    let account = account.trim();
    ensure!(account.contains('@'), "--account must be a mailbox address");
    let http = reqwest::Client::builder().timeout(Duration::from_secs(30)).build()?;
    let base = format!("{}/{}/oauth2/v2.0", endpoint.login, endpoint.tenant);
    let post = |path: &'static str, form: Vec<(&'static str, String)>| {
        let request = http.post(format!("{base}/{path}")).form(&form);
        async move {
            let response = request.send().await.map_err(reqwest::Error::without_url)?;
            let ok = response.status().is_success();
            anyhow::Ok((ok, response.json::<Value>().await.map_err(reqwest::Error::without_url)?))
        }
    };
    let id = || ("client_id", endpoint.client_id.clone());

    let (ok, code) = post("devicecode", vec![id(), ("scope", SCOPES.into())]).await?;
    ensure!(ok, "Microsoft refused the sign-in request: {}", error_code(&code));
    let field = |name: &str| code[name].as_str().map(str::to_string).with_context(|| format!("no {name} in the sign-in response"));
    let device_code = field("device_code")?;
    show(&format!("Open {} and enter {}", field("verification_uri")?, field("user_code")?));

    let mut interval = code["interval"].as_u64().unwrap_or(5);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(code["expires_in"].as_u64().unwrap_or(900));
    let token = loop {
        tokio::time::sleep(Duration::from_secs(interval)).await;
        ensure!(tokio::time::Instant::now() < deadline, "the code expired before sign-in; run connect again");
        let grant_type = "urn:ietf:params:oauth:grant-type:device_code";
        let (ok, reply) = post("token", vec![id(), ("grant_type", grant_type.into()), ("device_code", device_code.clone())]).await?;
        if ok {
            break reply;
        }
        match error_code(&reply) {
            "authorization_pending" => {}
            "slow_down" => interval += 5,
            "expired_token" => bail!("the code expired before sign-in; run connect again"),
            "authorization_declined" => bail!("the sign-in was declined"),
            other => bail!("Microsoft refused the sign-in: {other}"),
        }
    };
    let text = |name: &str| token[name].as_str().map(str::to_string).with_context(|| format!("no {name} in the token response"));
    let access_token = text("access_token")?;

    let me: Value = http
        .get(format!("{}/me?$select=mail,userPrincipalName", endpoint.graph))
        .bearer_auth(&access_token)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let signed_in: Vec<&str> = ["mail", "userPrincipalName"].iter().filter_map(|name| me[*name].as_str()).collect();
    ensure!(
        signed_in.iter().any(|address| address.eq_ignore_ascii_case(account)),
        "signed in as {}, not {account}; nothing saved",
        signed_in.first().unwrap_or(&"an unknown account")
    );

    let grant = OutlookGrant {
        account: account.to_string(),
        refresh_token: text("refresh_token")?,
        access_token: Some(access_token),
        expires_at_ms: Some(chrono::Utc::now().timestamp_millis() + token["expires_in"].as_i64().unwrap_or(3600) * 1000),
        scopes: token["scope"].as_str().unwrap_or(SCOPES).split_whitespace().map(str::to_string).collect(),
        revoked_at_ms: None,
    };
    credentials.put(PLATFORM, &credential_key(account), &serde_json::to_vec(&grant)?)?;
    Ok(())
}

fn error_code(reply: &Value) -> &str {
    reply["error"].as_str().unwrap_or("unknown error")
}

/// What `serve` should do about Outlook.
pub(crate) enum Wiring {
    Disabled(String),
    Ready(Box<OutlookInbox>),
}

fn wire(
    account: Option<String>,
    endpoint: Result<Endpoint>,
    credentials: Arc<dyn CredentialStore>,
    store: Arc<Store>,
) -> Wiring {
    let Some(account) = account.map(|a| credential_key(&a)).filter(|a| !a.is_empty()) else {
        return Wiring::Disabled(format!("{ACCOUNT_ENV} unset"));
    };
    let endpoint = match endpoint {
        Ok(endpoint) => endpoint,
        Err(error) => return Wiring::Disabled(error.to_string()),
    };
    match status(credentials.as_ref(), &account) {
        "connected" => Wiring::Ready(Box::new(OutlookInbox { client: endpoint.client(credentials), endpoint, store, account })),
        state => Wiring::Disabled(state.into()),
    }
}

/// The account's inbox. The place reached is kept in the store, so a restart
/// continues there. Connecting starts from now: older mail is never triaged.
pub(crate) struct OutlookInbox {
    client: OutlookClient,
    endpoint: Endpoint,
    store: Arc<Store>,
    account: String,
}

impl OutlookInbox {
    fn cursor_key(&self) -> String {
        format!("outlook.delta_link.{}", self.account)
    }
}

#[async_trait]
impl InboundSource for OutlookInbox {
    async fn fetch_new(&self) -> Result<Vec<WorkItem>> {
        let token = self.client.access_token(&self.account).await?;
        let graph = Arc::new(OutlookGraphClient::new(token).with_base_url(self.endpoint.graph.clone()));
        let cursor = self.store.get_config(&self.cursor_key())?.filter(|link| !link.is_empty());
        let first = cursor.is_none();
        let inbound = match cursor {
            Some(link) => OutlookInbound::with_delta_link(graph, link),
            None => OutlookInbound::new(graph),
        };
        let items = match inbound.fetch_new().await {
            Ok(items) => items,
            Err(error) => {
                // Microsoft drops old places. Start again from now.
                if !first && format!("{error:#}").contains("410 Gone") {
                    warn!("outlook: the saved place expired; mail since the last poll is skipped");
                    self.store.set_config(&self.cursor_key(), "")?;
                }
                return Err(error);
            }
        };
        let mut new = Vec::new();
        for item in items {
            let mut email: Email = serde_json::from_value(item.payload.clone())?;
            email.account_entity_id = Some(format!("{PLATFORM}:{}", self.account));
            // The delta also repeats a message whenever it is read or moved.
            if first || email.from.eq_ignore_ascii_case(&self.account) || self.store.email_exists(&email.message_id)? {
                continue;
            }
            // Stored before the place moves on, so a failed triage loses nothing.
            self.store.upsert_email(&email)?;
            new.push(WorkItem { payload: serde_json::to_value(&email)?, ..item });
        }
        let next = inbound.delta_link().await.context("Outlook returned no place to continue from")?;
        self.store.set_config(&self.cursor_key(), &next)?;
        Ok(new)
    }
}

/// Triage, draft and card, shared with the other channels.
pub(crate) struct OutlookHandler<R: Reasoner> {
    store: Arc<Store>,
    reasoner: Arc<R>,
    approvals: Arc<dyn ApprovalBroker>,
    config: ImessageReplyConfig,
}

#[async_trait]
impl<R: Reasoner + 'static> WorkItemHandler for OutlookHandler<R> {
    async fn handle(&self, item: WorkItem) -> Result<()> {
        let email: Email = serde_json::from_value(item.payload)?;
        if self.store.is_email_complete(&email.message_id)? || self.store.is_message_processed(&email.message_id)? {
            return Ok(());
        }
        CardDrafter {
            store: &self.store,
            reasoner: self.reasoner.as_ref(),
            approvals: self.approvals.as_ref(),
            config: &self.config,
        }
        .draft(email, false, "superseded by a newer message")
        .await?;
        Ok(())
    }
}

/// The runner `serve` spawns, or `None` with the reason logged.
pub(crate) fn runner<R: Reasoner + 'static>(
    store: &Arc<Store>,
    reasoner: Arc<R>,
    approvals: Arc<dyn ApprovalBroker>,
    wiki_root: Option<std::path::PathBuf>,
) -> Option<augmentagent_channel_core::ChannelRunner<InboundMessageTrigger<OutlookInbox>, OutlookHandler<R>>> {
    let credentials = augmentagent_auth::default_store();
    match wire(std::env::var(ACCOUNT_ENV).ok(), Endpoint::from_env(), credentials, Arc::clone(store)) {
        Wiring::Disabled(reason) => {
            info!("outlook disabled: {reason}");
            None
        }
        Wiring::Ready(inbox) => Some(augmentagent_channel_core::ChannelRunner::new(
            Arc::new(InboundMessageTrigger::new(Arc::new(*inbox))),
            Arc::new(OutlookHandler { store: Arc::clone(store), reasoner, approvals, config: card_config(wiki_root) }),
            POLL_INTERVAL,
            Duration::ZERO,
            PLATFORM,
        )),
    }
}

fn card_config(wiki_root: Option<std::path::PathBuf>) -> ImessageReplyConfig {
    ImessageReplyConfig { skill_dir: "skills/email-triage".into(), wiki_root, ..Default::default() }
}

/// Approve: write the reply in the mailbox, then send it once.
pub(crate) async fn approve(store: &Arc<Store>, action_id: &str, action: &ActionWithEmail) -> ApprovalActionOutcome {
    let sent = async {
        send(&Endpoint::from_env()?, augmentagent_auth::default_store(), store, action_id, action).await
    };
    match sent.await {
        Ok(()) => ApprovalActionOutcome::Approved,
        Err(error) => ApprovalActionOutcome::Failed { message: format!("Outlook: {error:#}") },
    }
}

async fn send(
    endpoint: &Endpoint,
    credentials: Arc<dyn CredentialStore>,
    store: &Arc<Store>,
    action_id: &str,
    action: &ActionWithEmail,
) -> Result<()> {
    let entity = action.email.account_entity_id.as_deref().unwrap_or_default();
    let account = entity.strip_prefix("outlook:").context("this card names no Outlook account")?;
    let body = strip_assumes_for_send(action.action.draft_body.as_deref().unwrap_or_default());
    ensure!(!body.trim().is_empty(), "the draft is empty");
    let token = endpoint.client(credentials).access_token(account).await?;
    let drafts = OutlookDrafts::new(Arc::clone(store), &endpoint.graph, token)?;
    let draft_id = drafts.create_reply_draft(&action.email.message_id, &body).await?;
    store.set_action_draft_id(action_id, &draft_id)?;
    // Claims the action first, so a second approval cannot send again.
    drafts.send_draft(&draft_id).await?;
    Ok(())
}

#[cfg(test)]
#[path = "outlook_cmd_tests.rs"]
mod tests;
