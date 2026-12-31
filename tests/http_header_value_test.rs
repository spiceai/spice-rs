//! A request that cannot be sent because of a configured header value names the setting
//! to fix, without showing its value.

use spiceai::{ClientBuilder, NsqlContextRequest, NsqlRequest, SearchRequest};

/// The Flight channel connects lazily and these tests only use HTTP, so nothing dials it.
const UNUSED_FLIGHT_URL: &str = "http://127.0.0.1:1";

/// Nothing listens here: a request that is sent is refused.
const UNUSED_HTTP_URL: &str = "http://127.0.0.1:1";

const QUERY_ID: &str = "0193e5b4-7c1a-7d2e-9f3a-1b2c3d4e5f60";

fn error_of<T, E: std::fmt::Display>(result: Result<T, E>) -> String {
    result
        .err()
        .map(|error| error.to_string())
        .expect("the request cannot succeed")
}

/// The error of every HTTP-backed method of a client built from `builder`.
async fn http_errors(builder: ClientBuilder) -> Vec<(&'static str, String)> {
    let client = builder
        .flight_url(UNUSED_FLIGHT_URL)
        .http_url(UNUSED_HTTP_URL)
        .build()
        .await
        .expect("client should build");
    let job = client.get_query(QUERY_ID).expect("job handle");
    let nsql = || NsqlRequest::new("top customers");
    vec![
        ("is_ready", error_of(client.is_ready().await)),
        ("runtime_status", error_of(client.runtime_status().await)),
        ("query", error_of(client.query("SELECT 1").await)),
        ("queries", error_of(client.queries(None, None).await)),
        ("job.status", error_of(job.status().await)),
        ("job.info", error_of(job.info().await)),
        ("job.results", error_of(job.results().await)),
        ("job.cancel", error_of(job.cancel().await)),
        ("active_queries", error_of(client.active_queries().await)),
        (
            "cancel_active_query",
            error_of(client.cancel_active_query(QUERY_ID).await),
        ),
        (
            "refresh_dataset",
            error_of(client.refresh_dataset("orders").await),
        ),
        (
            "search",
            error_of(client.search(SearchRequest::new("tokyo")).await),
        ),
        ("nsql", error_of(client.nsql(nsql()).await)),
        (
            "nsql_generate_sql",
            error_of(client.nsql_generate_sql(nsql()).await),
        ),
        (
            "nsql_context",
            error_of(client.nsql_context(NsqlContextRequest::new()).await),
        ),
    ]
}

#[tokio::test]
async fn test_an_api_key_a_header_cannot_carry_is_named() {
    for api_key in [
        "secret-key\n",
        "secret-key\r\n",
        "secret\n-key",
        "secret-key\0",
        "secret-k\u{e9}y",
        "\u{feff}secret-key",
    ] {
        for (method, error) in http_errors(ClientBuilder::new().api_key(api_key)).await {
            assert!(
                error.contains("the API key cannot be sent in an HTTP header"),
                "{method} with {api_key:?}: {error}"
            );
            assert!(
                !error.contains("builder error"),
                "{method} with {api_key:?}: {error}"
            );
            assert!(
                !error.contains("secret"),
                "{method} with {api_key:?} shows the key: {error}"
            );
        }
    }
}

#[tokio::test]
async fn test_a_cache_control_a_header_cannot_carry_is_named() {
    for cache_control in ["no-cache\n", "no-c\u{e4}che"] {
        let builder = ClientBuilder::new()
            .api_key("secret-key")
            .cache_control(cache_control);
        for (method, error) in http_errors(builder).await {
            assert!(
                error.contains("the cache_control value cannot be sent in an HTTP header"),
                "{method} with {cache_control:?}: {error}"
            );
            assert!(
                !error.contains("builder error"),
                "{method} with {cache_control:?}: {error}"
            );
        }
    }
}

#[tokio::test]
async fn test_a_request_that_was_sent_still_reports_its_own_failure() {
    let builder = ClientBuilder::new()
        .api_key(" secret key ")
        .cache_control("no-cache");
    for (method, error) in http_errors(builder).await {
        assert!(
            !error.contains("cannot be sent in an HTTP header"),
            "{method}: {error}"
        );
    }
}
