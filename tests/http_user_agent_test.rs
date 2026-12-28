//! HTTP-backed methods identify the SDK to the runtime, as Flight requests do.

use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// The Flight channel connects lazily and these tests only use HTTP, so nothing dials it.
const UNUSED_FLIGHT_URL: &str = "http://127.0.0.1:1";

async fn user_agent_received(builder: spiceai::ClientBuilder) -> Option<String> {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/ready"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&server)
        .await;

    let client = builder
        .flight_url(UNUSED_FLIGHT_URL)
        .http_url(&server.uri())
        .build()
        .await
        .expect("client should build");
    assert!(
        client
            .is_ready()
            .await
            .expect("readiness request should succeed")
    );

    let requests = server
        .received_requests()
        .await
        .expect("the mock server records requests");
    let request = requests.first().expect("one request should arrive");
    request
        .headers
        .get("user-agent")
        .map(|value| String::from_utf8_lossy(value.as_bytes()).into_owned())
}

#[tokio::test]
async fn test_http_requests_carry_the_sdk_user_agent() {
    let user_agent = user_agent_received(spiceai::ClientBuilder::new())
        .await
        .expect("the request should carry a User-Agent header");

    let expected = format!("spice-rs/{} (", env!("CARGO_PKG_VERSION"));
    assert!(
        user_agent.starts_with(&expected),
        "got {user_agent:?}, want it to start with {expected:?}"
    );
}

#[tokio::test]
async fn test_http_requests_carry_the_custom_user_agent() {
    let user_agent = user_agent_received(spiceai::ClientBuilder::new().user_agent("my-app/1.0"))
        .await
        .expect("the request should carry a User-Agent header");

    let expected = format!("my-app/1.0 spice-rs/{} (", env!("CARGO_PKG_VERSION"));
    assert!(
        user_agent.starts_with(&expected),
        "got {user_agent:?}, want it to start with {expected:?}"
    );
}

#[tokio::test]
async fn test_http_requests_survive_a_user_agent_a_header_cannot_carry() {
    let user_agent =
        user_agent_received(spiceai::ClientBuilder::new().user_agent("my-app/1.0\nx: y"))
            .await
            .expect("the request should carry a User-Agent header");

    let expected = format!("spice-rs/{} (", env!("CARGO_PKG_VERSION"));
    assert!(
        user_agent.starts_with(&expected),
        "got {user_agent:?}, want it to start with {expected:?}"
    );
}
