//! Outlook Graph reply-draft transport.

use std::sync::Arc;

use augmentagent_store::{ActionStatus, Store, StoreError};
use reqwest::{Client, Method, StatusCode, Url};
use serde::Deserialize;
use thiserror::Error;

use crate::scheduled::RETRY_EXEMPT_RETRY_COUNT;

#[derive(Debug, Error)]
pub enum OutlookDraftError {
    #[error("invalid Graph base URL: {0}")]
    InvalidBaseUrl(String),
    #[error("Graph request failed: {0}")]
    Request(#[from] reqwest::Error),
    #[error("Graph returned {status}: {body}")]
    Graph { status: StatusCode, body: String },
    #[error("Graph createReply response did not contain a draft id")]
    MissingDraftId,
    #[error("draft is not associated with exactly one active action")]
    UnknownDraft,
    #[error("draft has already been sent or its send was already attempted")]
    AlreadySent,
    #[error("send delivery may or may not have been delivered")]
    DeliveryUncertain,
    #[error("store error: {0}")]
    Store(#[from] StoreError),
}

#[derive(Deserialize)]
struct CreatedDraft {
    id: Option<String>,
}

/// Local Outlook draft transport. Draft creation cannot send mail.
pub struct OutlookDrafts {
    store: Arc<Store>,
    client: Client,
    graph_base: Url,
    access_token: String,
}

impl OutlookDrafts {
    pub fn new(
        store: Arc<Store>,
        graph_base: &str,
        access_token: impl Into<String>,
    ) -> Result<Self, OutlookDraftError> {
        Self::with_client(store, Client::new(), graph_base, access_token)
    }

    pub fn with_client(
        store: Arc<Store>,
        client: Client,
        graph_base: &str,
        access_token: impl Into<String>,
    ) -> Result<Self, OutlookDraftError> {
        let mut graph_base = Url::parse(graph_base)
            .map_err(|error| OutlookDraftError::InvalidBaseUrl(error.to_string()))?;
        if !graph_base.path().ends_with('/') {
            graph_base.set_path(&format!("{}/", graph_base.path()));
        }
        Ok(Self { store, client, graph_base, access_token: access_token.into() })
    }

    /// Creates and populates a reply draft. This method never sends it.
    pub async fn create_reply_draft(
        &self,
        message_id: &str,
        body: &str,
    ) -> Result<String, OutlookDraftError> {
        let response = self
            .request(Method::POST, self.message_url(message_id, Some("createReply"))?)
            .body("")
            .send()
            .await?;
        let draft: CreatedDraft = self.graph(response).await?.json().await?;
        let draft_id = draft.id.filter(|id| !id.trim().is_empty())
            .ok_or(OutlookDraftError::MissingDraftId)?;

        let response = self
            .request(Method::PATCH, self.message_url(&draft_id, None)?)
            .json(&serde_json::json!({
                "body": { "contentType": "Text", "content": body }
            }))
            .send()
            .await?;
        self.graph(response).await?;
        Ok(draft_id)
    }

    /// Sends a durable, stored draft for the Approve handler only.
    ///
    /// The durable claim is consumed before Graph is contacted, so repeated
    /// approval, including one after a timeout, cannot send twice.
    pub async fn send_draft(&self, draft_id: &str) -> Result<(), OutlookDraftError> {
        let action_id = self.claim_send(draft_id)?;
        let response = self
            .request(Method::POST, self.message_url(draft_id, Some("send"))?)
            .body("")
            .send()
            .await;
        match response {
            Ok(response) => match self.graph(response).await {
                Ok(_) => {
                    self.store.finish_send_sent(&action_id, "outlook_approve")?;
                    Ok(())
                }
                Err(error) => {
                    self.finish_error(&action_id, &error.to_string())?;
                    Err(error)
                }
            },
            Err(error) if error.is_timeout() => {
                self.finish_error(&action_id, "send delivery may or may not have been delivered")?;
                Err(OutlookDraftError::DeliveryUncertain)
            }
            Err(error) => {
                self.finish_error(&action_id, &error.to_string())?;
                Err(OutlookDraftError::Request(error))
            }
        }
    }

    /// Deletes a stored draft for Skip. A missing Graph draft is idempotent.
    pub async fn delete_draft(&self, draft_id: &str) -> Result<(), OutlookDraftError> {
        self.owned_action(draft_id)?;
        let response = self
            .request(Method::DELETE, self.message_url(draft_id, None)?)
            .send()
            .await?;
        if response.status() == StatusCode::NOT_FOUND {
            return Ok(());
        }
        self.graph(response).await?;
        Ok(())
    }

    fn finish_error(&self, action_id: &str, message: &str) -> Result<(), OutlookDraftError> {
        self.store.finish_send_error(
            action_id, message, Some(RETRY_EXEMPT_RETRY_COUNT), "outlook_approve",
        )?;
        Ok(())
    }

    fn owned_action(&self, draft_id: &str) -> Result<String, OutlookDraftError> {
        let action_ids = self.store.find_active_action_ids_by_draft_id(draft_id)?;
        if action_ids.len() != 1 {
            return Err(OutlookDraftError::UnknownDraft);
        }
        Ok(action_ids.into_iter().next().expect("one action id"))
    }

    fn claim_send(&self, draft_id: &str) -> Result<String, OutlookDraftError> {
        let action_ids = self.store.find_active_action_ids_by_draft_id(draft_id)?;
        if action_ids.len() > 1 {
            return Err(OutlookDraftError::UnknownDraft);
        }
        let Some(action_id) = action_ids.into_iter().next() else {
            return if self.has_action(draft_id)? {
                Err(OutlookDraftError::AlreadySent)
            } else {
                Err(OutlookDraftError::UnknownDraft)
            };
        };
        if !self.store.claim_action_for_send(&action_id, ActionStatus::Pending, "outlook_approve")? {
            return Err(OutlookDraftError::AlreadySent);
        }
        Ok(action_id)
    }

    fn has_action(&self, draft_id: &str) -> Result<bool, OutlookDraftError> {
        let count: i64 = self.store.with_conn(|conn| conn.query_row(
            "SELECT COUNT(*) FROM actions WHERE draftId = ?1", [draft_id], |row| row.get(0),
        ))?;
        Ok(count > 0)
    }

    fn request(&self, method: Method, url: Url) -> reqwest::RequestBuilder {
        self.client.request(method, url).bearer_auth(&self.access_token)
    }

    fn message_url(&self, id: &str, suffix: Option<&str>) -> Result<Url, OutlookDraftError> {
        let mut url = self.graph_base.join("me/messages/")
            .map_err(|error| OutlookDraftError::InvalidBaseUrl(error.to_string()))?;
        let mut segments = url.path_segments_mut().map_err(|_| OutlookDraftError::MissingDraftId)?;
        segments.pop_if_empty();
        segments.push(id);
        if let Some(suffix) = suffix {
            segments.push(suffix);
        }
        drop(segments);
        Ok(url)
    }

    async fn graph(&self, response: reqwest::Response) -> Result<reqwest::Response, OutlookDraftError> {
        if response.status().is_success() {
            Ok(response)
        } else {
            let status = response.status();
            let body = response.text().await.unwrap_or_default();
            Err(OutlookDraftError::Graph { status, body })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use augmentagent_store::ActionStatus;
    use std::sync::Mutex;
    use tempfile::TempDir;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    async fn recording_server(responses: Vec<&'static str>) -> (String, Arc<Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/", listener.local_addr().unwrap());
        let paths = Arc::new(Mutex::new(Vec::new()));
        let recorded = paths.clone();
        tokio::spawn(async move {
            for response in responses {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut request = vec![0; 4096];
                let count = stream.read(&mut request).await.unwrap();
                let line = std::str::from_utf8(&request[..count]).unwrap().lines().next().unwrap().to_owned();
                recorded.lock().unwrap().push(line);
                if response == "DELAY" {
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                } else {
                    stream.write_all(response.as_bytes()).await.unwrap();
                }
            }
        });
        (base, paths)
    }

    fn stored_draft() -> (TempDir, Arc<Store>) {
        let dir = TempDir::new().unwrap();
        let store = Arc::new(Store::open(dir.path().join("store.db")).unwrap());
        let action = store.log_action(
            "message-1", None, "sender@example.test", "subject", None,
            Some("draft"), ActionStatus::Pending,
        ).unwrap();
        store.set_action_draft_id(&action, "draft-1").unwrap();
        (dir, store)
    }

    #[tokio::test]
    async fn draft_reply_goes_through_approval_not_autosend() {
        let (base, paths) = recording_server(vec![
            "HTTP/1.1 201 Created\r\nContent-Length: 16\r\n\r\n{\"id\":\"draft-1\"}",
            "HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n",
        ]).await;
        let (_, store) = stored_draft();
        let drafts = OutlookDrafts::new(store, &base, "token").unwrap();

        assert_eq!(drafts.create_reply_draft("message-1", "reply").await.unwrap(), "draft-1");
        let paths = paths.lock().unwrap();
        assert!(paths.iter().any(|path| path.contains("POST /me/messages/message-1/createReply")));
        assert!(paths.iter().any(|path| path.contains("PATCH /me/messages/draft-1")));
        assert!(!paths.iter().any(|path| path.contains("/send")));
    }

    #[tokio::test]
    async fn approve_sends_stored_draft_exactly_once() {
        let (base, paths) = recording_server(vec![
            "HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\n\r\n",
        ]).await;
        let (_, store) = stored_draft();
        let drafts = OutlookDrafts::new(store, &base, "token").unwrap();

        assert!(matches!(drafts.send_draft("not-stored").await, Err(OutlookDraftError::UnknownDraft)));
        assert!(paths.lock().unwrap().is_empty());
        drafts.send_draft("draft-1").await.unwrap();
        assert!(matches!(drafts.send_draft("draft-1").await, Err(OutlookDraftError::AlreadySent)));
        assert_eq!(paths.lock().unwrap().iter().filter(|path| path.contains("/send")).count(), 1);
    }

    #[tokio::test]
    async fn send_timeout_is_not_retried() {
        let (base, paths) = recording_server(vec!["DELAY"]).await;
        let (_, store) = stored_draft();
        let client = Client::builder().timeout(std::time::Duration::from_millis(5)).build().unwrap();
        let drafts = OutlookDrafts::with_client(store, client, &base, "token").unwrap();

        let result = drafts.send_draft("draft-1").await;
        assert!(matches!(result, Err(OutlookDraftError::DeliveryUncertain)));
        let _ = drafts.send_draft("draft-1").await;
        assert!(paths.lock().unwrap().len() <= 1);
    }

    #[tokio::test]
    async fn skip_deletes_stored_draft() {
        let (base, paths) = recording_server(vec![
            "HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n\r\n",
        ]).await;
        let (_, store) = stored_draft();
        let drafts = OutlookDrafts::new(store, &base, "token").unwrap();

        drafts.delete_draft("draft-1").await.unwrap();
        assert!(paths.lock().unwrap().iter().any(|path| path.contains("DELETE /me/messages/draft-1")));
    }
}
