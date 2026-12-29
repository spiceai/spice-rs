//! White space around an address, such as the line break that ends a value read from a
//! file, is not part of the address.

use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// The Flight channel connects lazily and the HTTP tests never use it.
const UNUSED_FLIGHT_URL: &str = "http://127.0.0.1:1";

async fn is_ready_with_http_url(padded: impl Fn(&str) -> String) -> Result<bool, String> {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/ready"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&server)
        .await;

    let client = spiceai::ClientBuilder::new()
        .flight_url(UNUSED_FLIGHT_URL)
        .http_url(&padded(&server.uri()))
        .build()
        .await
        .map_err(|e| format!("build: {e}"))?;
    client
        .is_ready()
        .await
        .map_err(|e| format!("is_ready: {e}"))
}

#[tokio::test]
async fn test_http_url_ignores_a_trailing_line_break() {
    let ready = is_ready_with_http_url(|url| format!("{url}\n")).await;
    assert_eq!(ready, Ok(true));
}

#[tokio::test]
async fn test_http_url_ignores_a_trailing_space() {
    let ready = is_ready_with_http_url(|url| format!("{url} ")).await;
    assert_eq!(ready, Ok(true));
}

#[tokio::test]
async fn test_http_url_ignores_leading_white_space() {
    let ready = is_ready_with_http_url(|url| format!(" \t{url}")).await;
    assert_eq!(ready, Ok(true));
}

#[tokio::test]
async fn test_http_url_ignores_white_space_after_a_trailing_slash() {
    let ready = is_ready_with_http_url(|url| format!("{url}/\r\n")).await;
    assert_eq!(ready, Ok(true));
}

async fn build_with_flight_url(flight_url: &str) -> Result<(), String> {
    spiceai::ClientBuilder::new()
        .flight_url(flight_url)
        .build()
        .await
        .map(|_| ())
        .map_err(|e| e.to_string())
}

#[tokio::test]
async fn test_flight_url_ignores_a_trailing_line_break() {
    assert_eq!(build_with_flight_url("http://127.0.0.1:1\n").await, Ok(()));
    assert_eq!(
        build_with_flight_url("grpc+tls://127.0.0.1:1\r\n").await,
        Ok(())
    );
}

#[tokio::test]
async fn test_flight_url_ignores_leading_and_trailing_spaces() {
    assert_eq!(build_with_flight_url(" http://127.0.0.1:1 ").await, Ok(()));
    assert_eq!(build_with_flight_url("\tgrpc://127.0.0.1:1").await, Ok(()));
}

#[tokio::test]
async fn test_white_space_inside_an_address_is_still_rejected() {
    assert!(build_with_flight_url("http://127.0.0.1 :1").await.is_err());
    let ready = is_ready_with_http_url(|url| url.replace("127.0.0.1", "127.0 .0.1")).await;
    assert!(ready.is_err(), "got {ready:?}");
}
