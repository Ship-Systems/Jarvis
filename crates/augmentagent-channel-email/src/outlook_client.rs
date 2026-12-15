//! Microsoft Graph client using persisted OAuth refresh-token grants.

use std::sync::Arc;

use augmentagent_auth::CredentialStore;
use serde::{Deserialize, Serialize};

const AUTH_PLATFORM: &str = "outlook";
const GRAPH_BASE: &str = "https://graph.microsoft.com/v1.0";
const TOKEN_BASE: &str = "https://login.microsoftonline.com";
const TOKEN_SKEW_MS: i64 = 60_000;

pub type Clock = Arc<dyn Fn() -> i64 + Send + Sync>;

/// One Outlook account's refresh grant, persisted as JSON.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OutlookGrant {
    pub account: String,
    pub refresh_token: String,
    #[serde(default)]
    pub access_token: Option<String>,
    #[serde(default)]
    pub expires_at_ms: Option<i64>,
    #[serde(default)]
    pub scopes: Vec<String>,
    #[serde(default)]
    pub revoked_at_ms: Option<i64>,
}

#[derive(Debug, thiserror::Error)]
pub enum OutlookError {
    #[error("Outlook account {account} is not connected; run augmentagent outlook connect")]
    NotConnected { account: String },
    #[error("Outlook account {account} has been revoked; run augmentagent outlook connect")]
    Revoked { account: String },
    #[error("Outlook credential error: {0}")]
    Credential(String),
    #[error("Outlook credential JSON: {0}")]
    Decode(String),
    #[error("Outlook HTTP error: {0}")]
    Http(#[from] reqwest::Error),
    #[error("Outlook token refresh failed: {0}")]
    Token(String),
}

/// Refreshes persisted Microsoft identity grants and makes Graph requests.
pub struct OutlookClient {
    http: reqwest::Client,
    store: Arc<dyn CredentialStore>,
    client_id: String,
    tenant: String,
    graph_base: String,
    token_base: String,
    clock: Clock,
}

impl OutlookClient {
    pub fn new(store: Arc<dyn CredentialStore>, client_id: impl Into<String>, tenant: impl Into<String>) -> Self {
        Self {
            http: reqwest::Client::new(), store, client_id: client_id.into(), tenant: tenant.into(),
            graph_base: GRAPH_BASE.into(), token_base: TOKEN_BASE.into(),
            clock: Arc::new(|| chrono::Utc::now().timestamp_millis()),
        }
    }

    /// Test hook for local Graph and identity-platform servers.
    pub fn with_base_urls(mut self, graph: impl Into<String>, token: impl Into<String>) -> Self {
        self.graph_base = graph.into().trim_end_matches('/').to_string();
        self.token_base = token.into().trim_end_matches('/').to_string();
        self
    }

    /// Test hook for deterministic expiry and revocation timestamps.
    pub fn with_clock(mut self, clock: Clock) -> Self {
        self.clock = clock;
        self
    }

    fn key(account: &str) -> String { account.trim().to_ascii_lowercase() }

    fn grant(&self, account: &str) -> Result<OutlookGrant, OutlookError> {
        let key = Self::key(account);
        let bytes = self.store.get(AUTH_PLATFORM, &key).map_err(|_| OutlookError::NotConnected { account: account.to_string() })?;
        serde_json::from_slice(&bytes).map_err(|e| OutlookError::Decode(e.to_string()))
    }

    fn save(&self, grant: &OutlookGrant) -> Result<(), OutlookError> {
        let bytes = serde_json::to_vec(grant).map_err(|e| OutlookError::Decode(e.to_string()))?;
        self.store.put(AUTH_PLATFORM, &Self::key(&grant.account), &bytes)
            .map_err(|e| OutlookError::Credential(e.to_string()))
    }

    /// Returns an access token, refreshing a token with at most 60 seconds left.
    pub async fn access_token(&self, account: &str) -> Result<String, OutlookError> {
        let grant = self.grant(account)?;
        if grant.revoked_at_ms.is_some() {
            return Err(OutlookError::Revoked { account: account.to_string() });
        }
        if let (Some(token), Some(expiry)) = (&grant.access_token, grant.expires_at_ms) {
            if expiry - (self.clock)() > TOKEN_SKEW_MS {
                return Ok(token.clone());
            }
        }
        self.refresh(grant, account).await
    }

    async fn refresh(&self, mut grant: OutlookGrant, requested_account: &str) -> Result<String, OutlookError> {
        let url = format!("{}/{}/oauth2/v2.0/token", self.token_base, self.tenant);
        let response = self.http.post(url).form(&[
            ("client_id", self.client_id.as_str()),
            ("grant_type", "refresh_token"),
            ("refresh_token", grant.refresh_token.as_str()),
        ]).send().await?;
        let status = response.status();
        let body = response.text().await?;
        if !status.is_success() {
            if token_error(&body).as_deref() == Some("invalid_grant") {
                grant.revoked_at_ms = Some((self.clock)());
                self.save(&grant)?;
                return Err(OutlookError::Revoked { account: requested_account.to_string() });
            }
            return Err(OutlookError::Token(format!("{status}: {body}")));
        }
        let refreshed: TokenResponse = serde_json::from_str(&body).map_err(|e| OutlookError::Decode(e.to_string()))?;
        grant.access_token = Some(refreshed.access_token.clone());
        grant.expires_at_ms = Some((self.clock)() + refreshed.expires_in.max(1) * 1_000);
        if let Some(refresh_token) = refreshed.refresh_token.filter(|v| !v.is_empty()) { grant.refresh_token = refresh_token; }
        if let Some(scope) = refreshed.scope { grant.scopes = scope.split_whitespace().map(str::to_owned).collect(); }
        self.save(&grant)?;
        Ok(refreshed.access_token)
    }

    pub async fn get_json(&self, account: &str, path: &str) -> Result<serde_json::Value, OutlookError> {
        self.request_json(account, reqwest::Method::GET, path, None).await
    }

    pub async fn post_json(&self, account: &str, path: &str, body: &serde_json::Value) -> Result<serde_json::Value, OutlookError> {
        self.request_json(account, reqwest::Method::POST, path, Some(body)).await
    }

    async fn request_json(&self, account: &str, method: reqwest::Method, path: &str, body: Option<&serde_json::Value>) -> Result<serde_json::Value, OutlookError> {
        let url = format!("{}/{}", self.graph_base, path.trim_start_matches('/'));
        let mut request = self.http.request(method, url).bearer_auth(self.access_token(account).await?);
        if let Some(body) = body { request = request.json(body); }
        Ok(request.send().await?.error_for_status()?.json().await?)
    }
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    #[serde(default = "default_expiry")]
    expires_in: i64,
    refresh_token: Option<String>,
    scope: Option<String>,
}
fn default_expiry() -> i64 { 3600 }

fn token_error(body: &str) -> Option<String> {
    serde_json::from_str::<serde_json::Value>(body).ok()?.get("error")?.as_str().map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;
    use augmentagent_auth::MemoryCredentialStore;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    const ACCOUNT: &str = "operator@example.com";

    async fn fake(status: u16, body: &'static str) -> (String, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&hits);
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut input = [0; 4096];
            let _ = socket.read(&mut input).await;
            count.fetch_add(1, Ordering::SeqCst);
            let response = format!("HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
            socket.write_all(response.as_bytes()).await.unwrap();
        });
        (format!("http://{address}"), hits)
    }

    fn grant() -> OutlookGrant {
        OutlookGrant { account: ACCOUNT.into(), refresh_token: "old-refresh".into(), access_token: Some("old-access".into()), expires_at_ms: Some(11_000), scopes: vec![], revoked_at_ms: None }
    }

    #[tokio::test]
    async fn token_refresh_on_expiry() {
        let (base, hits) = fake(200, r#"{"access_token":"new-access","expires_in":3600,"refresh_token":"new-refresh"}"#).await;
        let store = Arc::new(MemoryCredentialStore::default());
        store.put(AUTH_PLATFORM, ACCOUNT, &serde_json::to_vec(&grant()).unwrap()).unwrap();
        let client = OutlookClient::new(store.clone(), "client", "tenant").with_base_urls(&base, &base).with_clock(Arc::new(|| 1_000));
        assert_eq!(client.access_token("OPERATOR@example.com").await.unwrap(), "new-access");
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        let saved: OutlookGrant = serde_json::from_slice(&store.get(AUTH_PLATFORM, ACCOUNT).unwrap()).unwrap();
        assert_eq!(saved.access_token.as_deref(), Some("new-access"));
        assert_eq!(saved.expires_at_ms, Some(3_601_000));
    }

    #[tokio::test]
    async fn auth_missing_is_clear_config_error() {
        let client = OutlookClient::new(Arc::new(MemoryCredentialStore::default()), "client", "tenant");
        let err = client.access_token(ACCOUNT).await.unwrap_err();
        assert!(matches!(err, OutlookError::NotConnected { .. }));
        assert_eq!(err.to_string(), "Outlook account operator@example.com is not connected; run augmentagent outlook connect");
    }

    #[test]
    fn parses_invalid_grant_error() {
        assert_eq!(token_error(r#"{"error":"invalid_grant"}"#).as_deref(), Some("invalid_grant"));
    }

    #[tokio::test]
    async fn invalid_grant_marks_grant_revoked() {
        let (base, _) = fake(400, r#"{"error":"invalid_grant"}"#).await;
        let store = Arc::new(MemoryCredentialStore::default());
        store.put(AUTH_PLATFORM, ACCOUNT, &serde_json::to_vec(&grant()).unwrap()).unwrap();
        let client = OutlookClient::new(store.clone(), "client", "tenant").with_base_urls(&base, &base).with_clock(Arc::new(|| 1_000));
        assert!(matches!(client.access_token(ACCOUNT).await, Err(OutlookError::Revoked { .. })));
        let saved: OutlookGrant = serde_json::from_slice(&store.get(AUTH_PLATFORM, ACCOUNT).unwrap()).unwrap();
        assert_eq!(saved.revoked_at_ms, Some(1_000));
    }
}
