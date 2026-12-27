//! Hardened downloads for untrusted image URLs.

use std::io::Write;
use std::net::SocketAddr;
use std::time::Duration;

use crate::images::IMAGE_EXT_ALLOWLIST;

/// A downloaded image that removes its temporary file when dropped.
pub type TempImage = tempfile::NamedTempFile;

/// Why a safe image fetch was not retained.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FetchMiss {
    Refused,
    Redirect,
    Status(u16),
    NotImage,
    TooLarge,
    Timeout,
    Io,
}

/// A fenced image downloader for untrusted URLs.
#[derive(Debug, Default)]
pub struct SafeFetch {
    allow_loopback_http: bool,
}

impl SafeFetch {
    /// Builds a fetcher for loopback HTTP test servers only.
    ///
    /// Do not use this outside tests: it weakens the production SSRF fence.
    pub fn for_tests() -> Self {
        Self {
            allow_loopback_http: true,
        }
    }

    /// Fetches an image to a unique temporary file.
    pub async fn image(&self, url: &str) -> Result<TempImage, FetchMiss> {
        let parsed = reqwest::Url::parse(url).map_err(|_| FetchMiss::Refused)?;
        let addrs = crate::public_net::public_addrs(&parsed, self.allow_loopback_http)
            .await
            .map_err(|_| FetchMiss::Refused)?;
        if parsed.scheme() == "http" && !addrs.iter().all(|addr| addr.ip().is_loopback()) {
            return Err(FetchMiss::Refused);
        }
        let host = parsed.host_str().ok_or(FetchMiss::Refused)?;
        let client = fetch_client(host, &addrs)?;
        let response = client.get(parsed).send().await.map_err(fetch_error)?;
        if response.status().is_redirection() {
            return Err(FetchMiss::Redirect);
        }
        if !response.status().is_success() {
            return Err(FetchMiss::Status(response.status().as_u16()));
        }
        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok());
        let ext = image_ext(content_type, url).ok_or(FetchMiss::NotImage)?;
        if response.content_length().is_some_and(|len| len > MAX_IMAGE_BYTES) {
            return Err(FetchMiss::TooLarge);
        }

        let mut response = response;
        let mut body = Vec::new();
        loop {
            match response.chunk().await {
                Ok(Some(chunk)) => {
                    if body.len() as u64 + chunk.len() as u64 > MAX_IMAGE_BYTES {
                        return Err(FetchMiss::TooLarge);
                    }
                    body.extend_from_slice(&chunk);
                }
                Ok(None) => break,
                Err(error) => return Err(fetch_error(error)),
            }
        }
        let mut image = tempfile::Builder::new()
            .prefix("aa-img-")
            .suffix(&format!(".{ext}"))
            .tempfile_in(IMAGE_DIR)
            .map_err(|_| FetchMiss::Io)?;
        image.write_all(&body).map_err(|_| FetchMiss::Io)?;
        Ok(image)
    }
}

/// Fetches an image with the production SSRF fence.
pub async fn safe_image_fetch(url: &str) -> Result<TempImage, FetchMiss> {
    SafeFetch::default().image(url).await
}

/// Images land in `/tmp`, like every other drafter attachment
/// (`aa-img-*`): the reasoner sandbox reads them from there, and `$TMPDIR`
/// on macOS is a per-user folder outside it.
const IMAGE_DIR: &str = "/tmp";

const MAX_IMAGE_BYTES: u64 = 5 * 1024 * 1024;

fn fetch_client(host: &str, addrs: &[SocketAddr]) -> Result<reqwest::Client, FetchMiss> {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .resolve_to_addrs(host, addrs)
        .build()
        .map_err(|_| FetchMiss::Io)
}

fn fetch_error(error: reqwest::Error) -> FetchMiss {
    if error.is_timeout() {
        FetchMiss::Timeout
    } else {
        FetchMiss::Io
    }
}

fn image_ext(content_type: Option<&str>, url: &str) -> Option<&'static str> {
    let mime = content_type
        .map(|content_type| {
            content_type
                .split(';')
                .next()
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase()
        })
        .filter(|mime| !mime.is_empty());
    match mime.as_deref() {
        Some("image/png") => return Some("png"),
        Some("image/jpeg") | Some("image/jpg") => return Some("jpg"),
        Some("image/gif") => return Some("gif"),
        Some("image/webp") => return Some("webp"),
        None | Some("application/octet-stream") | Some("binary/octet-stream") => {}
        Some(_) => return None,
    }
    let parsed = reqwest::Url::parse(url).ok()?;
    let extension = std::path::Path::new(parsed.path())
        .extension()?
        .to_str()?
        .to_ascii_lowercase();
    IMAGE_EXT_ALLOWLIST
        .iter()
        .copied()
        .find(|allowed| *allowed == extension)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    async fn serve(response: String) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0; 1024];
            let _ = socket.read(&mut request).await;
            let _ = socket.write_all(response.as_bytes()).await;
            let _ = socket.shutdown().await;
        });
        base
    }

    #[tokio::test]
    async fn refuses_redirects_with_typed_miss() {
        let base = serve(
            "HTTP/1.1 302 Found\r\nlocation: http://example.test/image.png\r\ncontent-length: 0\r\n\r\n"
                .into(),
        )
        .await;
        assert!(matches!(
            SafeFetch::for_tests().image(&format!("{base}/image.png")).await,
            Err(FetchMiss::Redirect)
        ));
    }

    #[tokio::test]
    async fn production_fence_refuses_http_and_private_hosts() {
        let fetch = SafeFetch::default();
        assert!(matches!(
            fetch.image("http://example.test/image.png").await,
            Err(FetchMiss::Refused)
        ));
        assert!(matches!(
            fetch.image("https://127.0.0.1/image.png").await,
            Err(FetchMiss::Refused)
        ));
    }

    fn temporary_images() -> std::collections::BTreeSet<std::path::PathBuf> {
        std::fs::read_dir(IMAGE_DIR)
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| {
                path.file_name()
                    .is_some_and(|name| name.to_string_lossy().starts_with("aa-img-"))
            })
            .collect()
    }

    #[test]
    fn client_never_uses_a_proxy() {
        let addrs = ["1.2.3.4:443".parse().unwrap()];
        let client = fetch_client("cdn.example", &addrs).unwrap();
        assert!(!format!("{client:?}").contains("proxies"));
    }

    #[tokio::test]
    async fn oversize_and_non_image_are_typed_misses() {
        let images_before = temporary_images();
        let oversized = "x".repeat((MAX_IMAGE_BYTES + 1) as usize);
        let base = serve(format!(
            "HTTP/1.1 200 OK\r\ncontent-type: image/png\r\ncontent-length: {}\r\n\r\n{oversized}",
            oversized.len()
        ))
        .await;
        assert!(matches!(
            SafeFetch::for_tests().image(&format!("{base}/image.png")).await,
            Err(FetchMiss::TooLarge)
        ));
        assert_eq!(temporary_images(), images_before);

        let base = serve(
            "HTTP/1.1 200 OK\r\ncontent-type: text/html\r\ncontent-length: 4\r\n\r\nhtml".into(),
        )
        .await;
        assert!(matches!(
            SafeFetch::for_tests().image(&format!("{base}/image.png")).await,
            Err(FetchMiss::NotImage)
        ));
        assert_eq!(temporary_images(), images_before);
    }

    #[tokio::test]
    async fn status_is_a_typed_miss() {
        let base = serve("HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\n\r\n".into()).await;
        assert!(matches!(
            SafeFetch::for_tests().image(&format!("{base}/image.png")).await,
            Err(FetchMiss::Status(404))
        ));
    }
}
