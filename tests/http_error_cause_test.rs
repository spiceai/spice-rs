//! A failed HTTP request says why it failed.

use spiceai::{Client, ClientBuilder, NsqlRequest, SearchRequest};
use wiremock::matchers::any;
use wiremock::{Mock, MockServer, ResponseTemplate};

/// The Flight channel connects lazily and these tests only use HTTP, so nothing dials it.
const UNUSED_FLIGHT_URL: &str = "http://127.0.0.1:1";

async fn client_for(http_url: &str) -> Client {
    ClientBuilder::new()
        .flight_url(UNUSED_FLIGHT_URL)
        .http_url(http_url)
        .build()
        .await
        .expect("client should build")
}

#[tokio::test]
async fn test_a_refused_connection_is_reported_as_refused() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind a free port");
    let address = listener.local_addr().expect("the listener has an address");
    drop(listener);
    let refused = std::net::TcpStream::connect(address)
        .expect_err("nothing listens on the port any more")
        .to_string();

    let client = client_for(&format!("http://{address}")).await;
    let errors = [
        (
            "is_ready",
            client.is_ready().await.expect_err("refused").to_string(),
        ),
        (
            "runtime_status",
            client
                .runtime_status()
                .await
                .expect_err("refused")
                .to_string(),
        ),
        (
            "search",
            client
                .search(SearchRequest::new("tokyo"))
                .await
                .expect_err("refused")
                .to_string(),
        ),
        (
            "nsql",
            client
                .nsql(NsqlRequest::new("top customers"))
                .await
                .expect_err("refused")
                .to_string(),
        ),
        (
            "refresh_dataset",
            client
                .refresh_dataset("taxi_trips")
                .await
                .expect_err("refused")
                .to_string(),
        ),
        (
            "active_queries",
            client
                .active_queries()
                .await
                .expect_err("refused")
                .to_string(),
        ),
        (
            "query",
            client
                .query("SELECT 1")
                .await
                .expect_err("refused")
                .to_string(),
        ),
    ];

    for (method, error) in errors {
        assert!(
            error.contains(&refused),
            "{method}: got {error:?}, want it to say {refused:?}"
        );
    }
}

#[tokio::test]
async fn test_a_200_that_is_not_json_reports_what_is_wrong_with_it() {
    let body = "<html>Bad Gateway</html>";
    let reason = serde_json::from_str::<serde_json::Value>(body)
        .expect_err("the body is not JSON")
        .to_string();

    let server = MockServer::start().await;
    Mock::given(any())
        .respond_with(ResponseTemplate::new(200).set_body_string(body))
        .mount(&server)
        .await;

    let client = client_for(&server.uri()).await;
    let errors = [
        (
            "runtime_status",
            client
                .runtime_status()
                .await
                .expect_err("not JSON")
                .to_string(),
        ),
        (
            "refresh_dataset",
            client
                .refresh_dataset("taxi_trips")
                .await
                .expect_err("not JSON")
                .to_string(),
        ),
        (
            "active_queries",
            client
                .active_queries()
                .await
                .expect_err("not JSON")
                .to_string(),
        ),
    ];

    for (method, error) in errors {
        assert!(
            error.contains(&reason),
            "{method}: got {error:?}, want it to say {reason:?}"
        );
    }
}

#[tokio::test]
async fn test_a_long_value_in_the_response_is_cut_in_the_error() {
    let body = format!(r#""{}""#, "x".repeat(100_000));

    let server = MockServer::start().await;
    Mock::given(any())
        .respond_with(ResponseTemplate::new(200).set_body_string(body))
        .mount(&server)
        .await;

    let client = client_for(&server.uri()).await;
    let error = client
        .active_queries()
        .await
        .expect_err("not the expected JSON")
        .to_string();

    assert!(error.len() < 1_000, "got {} bytes", error.len());
    assert!(error.contains("invalid type"), "got {error:?}");
}
