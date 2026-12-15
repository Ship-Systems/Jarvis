//! SocialAPI coverage for the shared safe image fetcher.

use augmentagent_channel_core::{SafeFetch, TempImage};

/// Fetch a shared image through the channel-core SSRF fence; `None` on any
/// miss. Handler tests run the "CDN" as a wiremock on plain-http loopback; a
/// release build never relaxes the fence.
pub(crate) async fn fetch_image(url: &str) -> Option<TempImage> {
    let fetch = if cfg!(test) {
        SafeFetch::for_tests()
    } else {
        SafeFetch::default()
    };
    fetch.image(url).await.ok()
}

#[cfg(test)]
mod tests {
    use augmentagent_channel_core::{FetchMiss, SafeFetch};
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    async fn mount(server: &MockServer, at: &str, response: ResponseTemplate) {
        Mock::given(method("GET"))
            .and(path(at))
            .respond_with(response)
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn caps_body_and_removes_file_on_drop() {
        let server = MockServer::start().await;
        mount(
            &server,
            "/big.png",
            ResponseTemplate::new(200)
                .insert_header("content-type", "image/png")
                .set_body_bytes(vec![0; 6 * 1024 * 1024]),
        )
        .await;
        mount(
            &server,
            "/ok.png",
            ResponseTemplate::new(200)
                .insert_header("content-type", "image/png")
                .set_body_bytes(b"png".to_vec()),
        )
        .await;

        let fetch = SafeFetch::for_tests();
        assert!(matches!(
            fetch.image(&format!("{}/big.png", server.uri())).await,
            Err(FetchMiss::TooLarge)
        ));
        let image = fetch.image(&format!("{}/ok.png", server.uri())).await.unwrap();
        let path = image.path().to_path_buf();
        assert_eq!(std::fs::read(&path).unwrap(), b"png");
        drop(image);
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn concurrent_fetches_of_one_event_never_share_a_file() {
        let server = MockServer::start().await;
        mount(
            &server,
            "/same.png",
            ResponseTemplate::new(200)
                .insert_header("content-type", "image/png")
                .set_body_bytes(b"png".to_vec()),
        )
        .await;
        let fetch = SafeFetch::for_tests();
        let url = format!("{}/same.png", server.uri());
        let (first, second) = tokio::join!(fetch.image(&url), fetch.image(&url));
        let (first, second) = (first.unwrap(), second.unwrap());
        assert_ne!(first.path(), second.path());
        let path = second.path().to_path_buf();
        drop(first);
        assert_eq!(std::fs::read(path).unwrap(), b"png");
    }

    #[tokio::test]
    async fn refuses_non_public_origins_and_redirects() {
        let fetch = SafeFetch::for_tests();
        for url in [
            "https://169.254.169.254/image.png",
            "https://[::ffff:127.0.0.1]/image.png",
            "file:///image.png",
        ] {
            assert!(matches!(fetch.image(url).await, Err(FetchMiss::Refused)));
        }

        let server = MockServer::start().await;
        mount(
            &server,
            "/redirect.png",
            ResponseTemplate::new(302).insert_header("location", "https://example.test/image.png"),
        )
        .await;
        assert!(matches!(
            fetch.image(&format!("{}/redirect.png", server.uri())).await,
            Err(FetchMiss::Redirect)
        ));
    }
}
