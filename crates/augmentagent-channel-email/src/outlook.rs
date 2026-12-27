//! Microsoft Graph delta-query adapter for Outlook inboxes.
//!
//! The delta link is only advanced after every page of a query succeeds, so a
//! failed page is retried without losing messages. Graph's deleted entries are
//! intentionally ignored: they are changes to previously observed mail, not
//! new inbound work.

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::Value;
use thiserror::Error;
use tokio::sync::Mutex;

use augmentagent_channel_core::{InboundSource, WorkItem};
use augmentagent_store::Email;

/// Platform discriminator for Microsoft Outlook inbox work.
pub const PLATFORM: &str = "outlook";

#[derive(Debug, Error)]
pub enum OutlookError {
    #[error("http: {0}")]
    Http(#[from] reqwest::Error),
    #[error("Microsoft Graph: {0}")]
    Graph(String),
    #[error("decode: {0}")]
    Decode(String),
}

/// The portion of a Graph message required by the email pipeline.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GraphMessage {
    pub id: String,
    pub conversation_id: Option<String>,
    pub from: Option<String>,
    pub to: String,
    pub cc: String,
    pub subject: Option<String>,
    pub body: Option<String>,
    pub received_at: Option<String>,
    pub removed: bool,
}

/// One response page from a Microsoft Graph delta query.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeltaPage {
    pub messages: Vec<GraphMessage>,
    pub next_link: Option<String>,
    pub delta_link: Option<String>,
}

/// Abstraction over Graph so the stateful delta poller can be tested without
/// making network requests.
#[async_trait]
pub trait GraphMailApi: Send + Sync {
    /// Fetch the initial inbox delta page when link is None, or the supplied
    /// @odata.nextLink / @odata.deltaLink otherwise.
    async fn delta(&self, link: Option<&str>) -> Result<DeltaPage, OutlookError>;
}

/// HTTP Microsoft Graph implementation of GraphMailApi.
pub struct OutlookGraphClient {
    http: reqwest::Client,
    base_url: String,
    access_token: String,
}

impl OutlookGraphClient {
    pub fn new(access_token: String) -> Self {
        Self {
            http: reqwest::Client::new(),
            base_url: "https://graph.microsoft.com/v1.0".into(),
            access_token,
        }
    }

    /// Override Graph's base URL, primarily for a local test server.
    pub fn with_base_url(mut self, base_url: String) -> Self {
        self.base_url = base_url.trim_end_matches('/').to_string();
        self
    }
}

#[async_trait]
impl GraphMailApi for OutlookGraphClient {
    async fn delta(&self, link: Option<&str>) -> Result<DeltaPage, OutlookError> {
        let url = match link {
            Some(link) => link.to_string(),
            None => format!(
                "{}/me/mailFolders/inbox/messages/delta?$select=id,conversationId,from,toRecipients,ccRecipients,subject,body,receivedDateTime",
                self.base_url
            ),
        };
        let response = self
            .http
            .get(url)
            .bearer_auth(&self.access_token)
            // Plain text, not the HTML most mail carries.
            .header("Prefer", "outlook.body-content-type=\"text\"")
            .send()
            .await?;
        let status = response.status();
        let value: Value = response.json().await?;
        if !status.is_success() {
            return Err(OutlookError::Graph(format!("{status}: {value}")));
        }

        let messages = value["value"]
            .as_array()
            .ok_or_else(|| OutlookError::Decode("Graph delta response has no value array".into()))?
            .iter()
            .map(graph_message)
            .collect::<Result<Vec<_>, _>>()?;
        Ok(DeltaPage {
            messages,
            next_link: value["@odata.nextLink"].as_str().map(str::to_string),
            delta_link: value["@odata.deltaLink"].as_str().map(str::to_string),
        })
    }
}

fn graph_message(value: &Value) -> Result<GraphMessage, OutlookError> {
    let id = value["id"]
        .as_str()
        .filter(|id| !id.is_empty())
        .ok_or_else(|| OutlookError::Decode("Graph message has no id".into()))?;
    Ok(GraphMessage {
        id: id.to_string(),
        conversation_id: value["conversationId"].as_str().map(str::to_string),
        from: value.pointer("/from/emailAddress/address").and_then(Value::as_str).map(str::to_string),
        to: recipients(value, "toRecipients"),
        cc: recipients(value, "ccRecipients"),
        subject: value["subject"].as_str().map(str::to_string),
        body: value.pointer("/body/content").and_then(Value::as_str).map(str::to_string),
        received_at: value["receivedDateTime"].as_str().map(str::to_string),
        removed: value.get("@removed").is_some(),
    })
}

fn recipients(value: &Value, field: &str) -> String {
    value[field]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|recipient| {
            let address = recipient.pointer("/emailAddress/address").and_then(Value::as_str)?;
            let name = recipient.pointer("/emailAddress/name").and_then(Value::as_str);
            Some(match name.filter(|name| !name.is_empty()) {
                Some(name) => format!("{name} <{address}>"),
                None => address.to_string(),
            })
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// Stateful InboundSource over an Outlook inbox delta stream.
///
/// Supply a previously stored delta link through with_delta_link on restart.
/// The caller can read the latest link with delta_link once a successful fetch
/// completes.
pub struct OutlookInbound<G: GraphMailApi> {
    graph: Arc<G>,
    delta_link: Mutex<Option<String>>,
}

impl<G: GraphMailApi> OutlookInbound<G> {
    pub fn new(graph: Arc<G>) -> Self {
        Self {
            graph,
            delta_link: Mutex::new(None),
        }
    }

    pub fn with_delta_link(graph: Arc<G>, delta_link: String) -> Self {
        Self {
            graph,
            delta_link: Mutex::new(Some(delta_link)),
        }
    }

    pub async fn delta_link(&self) -> Option<String> {
        self.delta_link.lock().await.clone()
    }
}

#[async_trait]
impl<G: GraphMailApi + 'static> InboundSource for OutlookInbound<G> {
    async fn fetch_new(&self) -> anyhow::Result<Vec<WorkItem>> {
        let mut cursor = self.delta_link.lock().await;
        let mut link = cursor.clone();
        let mut items = Vec::new();

        loop {
            let page = self.graph.delta(link.as_deref()).await?;
            items.extend(
                page.messages
                    .into_iter()
                    .filter(|message| !message.removed)
                    .map(message_to_work_item),
            );
            if let Some(next_link) = page.next_link {
                link = Some(next_link);
                continue;
            }
            let delta_link = page.delta_link.ok_or_else(|| {
                OutlookError::Decode("final Graph delta page has no @odata.deltaLink".into())
            })?;
            *cursor = Some(delta_link);
            return Ok(items);
        }
    }
}

fn message_to_work_item(message: GraphMessage) -> WorkItem {
    let email = Email {
        attachments: Vec::new(),
        to: message.to,
        cc: message.cc,
        message_id: message.id.clone(),
        thread_id: message.conversation_id,
        from: message.from.unwrap_or_default(),
        subject: message.subject.unwrap_or_default(),
        body: message.body.unwrap_or_default(),
        date: message.received_at.unwrap_or_default(),
        account_entity_id: None,
        platform: PLATFORM.to_string(),
        kind: "dm".to_string(),
    };
    WorkItem {
        platform: PLATFORM.to_string(),
        kind: "dm".to_string(),
        external_id: message.id,
        payload: serde_json::to_value(email).unwrap_or(Value::Null),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use augmentagent_channel_core::InboundSource;
    use async_trait::async_trait;
    use std::sync::{Arc, Mutex};

    struct FakeGraph {
        pages: Mutex<Vec<DeltaPage>>,
        links: Mutex<Vec<Option<String>>>,
    }

    #[async_trait]
    impl GraphMailApi for FakeGraph {
        async fn delta(&self, link: Option<&str>) -> Result<DeltaPage, OutlookError> {
            self.links.lock().unwrap().push(link.map(str::to_string));
            Ok(self.pages.lock().unwrap().remove(0))
        }
    }

    #[tokio::test]
    async fn follows_delta_pages_skips_removed_messages_and_uses_delta_link_next_time() {
        let graph = Arc::new(FakeGraph {
            pages: Mutex::new(vec![
                DeltaPage {
                    messages: vec![GraphMessage {
                        id: "first".into(),
                        conversation_id: Some("thread".into()),
                        from: Some("sender@example.com".into()),
                        to: String::new(),
                        cc: String::new(),
                        subject: Some("One".into()),
                        body: Some("body".into()),
                        received_at: Some("2026-01-01T00:00:00Z".into()),
                        removed: false,
                    }],
                    next_link: Some("page-two".into()),
                    delta_link: None,
                },
                DeltaPage {
                    messages: vec![GraphMessage {
                        id: "deleted".into(),
                        conversation_id: None,
                        from: None,
                        to: String::new(),
                        cc: String::new(),
                        subject: None,
                        body: None,
                        received_at: None,
                        removed: true,
                    }],
                    next_link: None,
                    delta_link: Some("cursor-one".into()),
                },
                DeltaPage {
                    messages: vec![],
                    next_link: None,
                    delta_link: Some("cursor-two".into()),
                },
            ]),
            links: Mutex::new(Vec::new()),
        });
        let inbound = OutlookInbound::new(Arc::clone(&graph));

        let items = inbound.fetch_new().await.unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].platform, "outlook");
        assert_eq!(items[0].external_id, "first");
        assert_eq!(inbound.delta_link().await.as_deref(), Some("cursor-one"));

        inbound.fetch_new().await.unwrap();
        assert_eq!(inbound.delta_link().await.as_deref(), Some("cursor-two"));
        assert_eq!(
            *graph.links.lock().unwrap(),
            vec![None, Some("page-two".into()), Some("cursor-one".into())]
        );
    }

    #[test]
    fn maps_graph_recipients_to_email_envelope() {
        let message = graph_message(&serde_json::json!({
            "id": "message-id",
            "conversationId": "conversation-id",
            "from": { "emailAddress": { "address": "sender@example.com" } },
            "toRecipients": [
                { "emailAddress": { "name": "Taylor", "address": "taylor@example.com" } },
                { "emailAddress": { "address": "team@example.org" } }
            ],
            "ccRecipients": [
                { "emailAddress": { "name": "Casey", "address": "casey@example.net" } }
            ],
            "subject": "Subject",
            "body": { "content": "Body" },
            "receivedDateTime": "2026-01-01T00:00:00Z"
        }))
        .unwrap();

        let item = message_to_work_item(message);
        let email: Email = serde_json::from_value(item.payload).unwrap();
        assert_eq!(email.to, "Taylor <taylor@example.com>, team@example.org");
        assert_eq!(email.cc, "Casey <casey@example.net>");
    }
}
