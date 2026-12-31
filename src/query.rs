//! Async query API for submitting and managing long-running queries.
//!
//! This module provides the [`QueryJob`] type for managing asynchronous SQL queries
//! via the `/v1/queries` HTTP API.
//!
//! # Example
//!
//! ```no_run
//! use spiceai::{Client, ClientBuilder};
//!
//! #[tokio::main]
//! async fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
//!     let client = ClientBuilder::new()
//!         .http_url("http://localhost:8090")
//!         .build()
//!         .await?;
//!
//!     // Submit an async query
//!     let job = client.query("SELECT * FROM large_table").await?;
//!     println!("Submitted query: {}", job.id());
//!
//!     // Wait for completion
//!     let result = job.wait().await?;
//!     println!("Query completed with {} rows", result.total_rows);
//!
//!     // Get results as record batches
//!     let batches = job.results().await?;
//!     for batch in batches {
//!         println!("Got {} rows", batch.num_rows());
//!     }
//!
//!     Ok(())
//! }
//! ```

use crate::active_query::{ActiveQueryError, ActiveQueryList, CancelActiveQueryResponse};
use crate::dataset::{DatasetError, DatasetRefreshRequest, DatasetRefreshResponse};
use crate::nsql::{
    NSQL_JSON_MEDIA_TYPE, NSQL_SQL_MEDIA_TYPE, NsqlContextRequest, NsqlError, NsqlRequest,
    NsqlResponse,
};
use crate::params::{QueryParameterError, QueryParameters};
use crate::search::{SearchError, SearchRequest, SearchResponse};
use arrow::array::RecordBatch;
use arrow::datatypes::{DataType, Field, Schema, SchemaRef};
use futures::Stream;
use serde::{Deserialize, Serialize};
use snafu::Snafu;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

/// Default poll interval for checking query status.
pub const DEFAULT_POLL_INTERVAL: Duration = Duration::from_millis(500);

/// Errors that can occur during async query operations.
#[derive(Debug, Snafu)]
pub enum QueryError {
    /// Failed to submit the query.
    #[snafu(display("Failed to submit query (HTTP {status_code}): {response_body}"))]
    SubmitFailed {
        /// HTTP status code returned by the server.
        status_code: u16,
        /// Response body from the server.
        response_body: String,
    },

    /// Query was not found on the server.
    #[snafu(display("Query not found: {query_id}"))]
    NotFound { query_id: String },

    /// Query results have expired or been cleaned up.
    #[snafu(display("Query results expired: {query_id}"))]
    Expired { query_id: String },

    /// Query is not yet complete.
    #[snafu(display("Query not yet complete: {query_id}"))]
    NotReady { query_id: String },

    /// Query execution failed on the server.
    #[snafu(display("Query failed: {message}"))]
    ExecutionFailed { message: String },

    /// Query was cancelled.
    #[snafu(display("Query was cancelled: {query_id}"))]
    Cancelled { query_id: String },

    /// HTTP request failed with an error response.
    #[snafu(display("HTTP request failed (HTTP {status_code}): {response_body}"))]
    HttpRequestFailed {
        /// HTTP status code returned by the server.
        status_code: u16,
        /// Response body from the server.
        response_body: String,
    },

    /// HTTP transport error.
    #[snafu(display("HTTP request failed: {message}"))]
    HttpError { message: String },

    /// Failed to parse server response.
    #[snafu(display("Failed to parse response: {message}"))]
    ParseError { message: String },

    /// Async queries require cluster mode.
    #[snafu(display(
        "Async queries require cluster mode with scheduler.state_location configured"
    ))]
    ClusterModeRequired,

    /// Timeout waiting for query to complete.
    #[snafu(display("Timeout waiting for query {query_id} to complete"))]
    Timeout { query_id: String },

    /// Failed to deserialize Arrow data from server response.
    #[snafu(display("Failed to deserialize Arrow data: {message}"))]
    ArrowError { message: String },

    /// A bind parameter could not be encoded for the async `/v1/queries` API.
    #[snafu(display("Invalid query parameter: {source}"))]
    InvalidParameter {
        /// The underlying parameter conversion error.
        source: QueryParameterError,
    },
}

/// Options for submitting an async query via
/// [`SpiceClient::query_with_options`](crate::Client::query_with_options).
///
/// Construct with [`QuerySubmitOptions::new`] and chain the builder methods.
/// Unset fields are omitted from the request, letting the server apply its
/// defaults.
///
/// ```
/// use spiceai::{QueryParameters, QuerySubmitOptions};
///
/// let options = QuerySubmitOptions::new()
///     .bindings(QueryParameters::new().push("active"))
///     .timeout_seconds(300)
///     .maximum_size(100_000_000);
/// ```
#[derive(Debug, Clone, Default)]
pub struct QuerySubmitOptions {
    pub(crate) bindings: Option<QueryParameters>,
    pub(crate) timeout_seconds: Option<u64>,
    pub(crate) maximum_size: Option<u64>,
}

impl QuerySubmitOptions {
    /// Creates an empty set of submit options.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets positional scalar bind parameters (`$1`, `$2`, ...) for the query.
    #[must_use]
    pub fn bindings(mut self, params: impl Into<QueryParameters>) -> Self {
        self.bindings = Some(params.into());
        self
    }

    /// Sets the maximum execution time, in seconds, before the server aborts
    /// the query.
    #[must_use]
    pub fn timeout_seconds(mut self, seconds: u64) -> Self {
        self.timeout_seconds = Some(seconds);
        self
    }

    /// Sets the maximum materialized result size, in bytes.
    #[must_use]
    pub fn maximum_size(mut self, bytes: u64) -> Self {
        self.maximum_size = Some(bytes);
        self
    }
}

/// The current status of an async query.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum QueryStatus {
    /// Query is queued but not yet running.
    Pending,
    /// Query is actively executing.
    Running,
    /// Query completed successfully, results available.
    Succeeded,
    /// Query execution failed.
    Failed,
    /// Query was cancelled by user.
    Cancelled,
    /// Query results have been cleaned up / expired.
    Closed,
}

impl QueryStatus {
    /// Returns `true` if the query has completed successfully.
    #[must_use]
    pub fn is_success(&self) -> bool {
        matches!(self, Self::Succeeded)
    }

    /// Returns `true` if the query has failed.
    #[must_use]
    pub fn is_failed(&self) -> bool {
        matches!(self, Self::Failed)
    }

    /// Returns `true` if the query was cancelled.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        matches!(self, Self::Cancelled)
    }

    /// Returns `true` if the query is still running or pending.
    #[must_use]
    pub fn is_running(&self) -> bool {
        matches!(self, Self::Pending | Self::Running)
    }

    /// Returns `true` if the query has reached a terminal state.
    #[must_use]
    pub fn is_terminal(&self) -> bool {
        matches!(
            self,
            Self::Succeeded | Self::Failed | Self::Cancelled | Self::Closed
        )
    }
}

impl std::fmt::Display for QueryStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Pending => write!(f, "PENDING"),
            Self::Running => write!(f, "RUNNING"),
            Self::Succeeded => write!(f, "SUCCEEDED"),
            Self::Failed => write!(f, "FAILED"),
            Self::Cancelled => write!(f, "CANCELLED"),
            Self::Closed => write!(f, "CLOSED"),
        }
    }
}

/// Information about a completed query result.
#[derive(Debug, Clone)]
pub struct QueryResult {
    /// Total number of rows in the result.
    pub total_rows: u64,
    /// Total number of chunks/partitions.
    pub total_chunks: u64,
}

/// Detailed status information for a query.
#[derive(Debug, Clone)]
pub struct QueryInfo {
    /// The query ID.
    pub query_id: String,
    /// Current status.
    pub status: QueryStatus,
    /// Error details if the query failed.
    pub error: Option<QueryErrorInfo>,
    /// Result metadata if completed.
    pub result: Option<QueryResult>,
}

/// Error information for a failed query.
#[derive(Debug, Clone)]
pub struct QueryErrorInfo {
    /// Error code.
    pub error_code: String,
    /// Error message.
    pub message: String,
}

/// Summary of a query for listing.
#[derive(Debug, Clone)]
pub struct QuerySummary {
    /// The query ID.
    pub query_id: String,
    /// Current status of the query.
    pub status: QueryStatus,
    /// When the query was created.
    pub created_at: String,
    /// Preview of the SQL query (may be truncated).
    pub sql_preview: String,
}

/// Response from listing queries.
#[derive(Debug, Clone)]
pub struct QueryListResponse {
    /// List of queries.
    pub queries: Vec<QuerySummary>,
    /// Total count of queries matching the filter.
    pub total_count: Option<usize>,
}

/// Represents the current state of the `QueryResultStream` state machine.
enum ResultStreamState {
    /// Ready to fetch the next chunk. Contains the chunk index to fetch after this one completes.
    FetchingChunk {
        future:
            Pin<Box<dyn std::future::Future<Output = Result<Vec<RecordBatch>, QueryError>> + Send>>,
        next_chunk_after: u64,
    },
    /// Yielding batches from the current chunk.
    YieldingBatches {
        batches: std::vec::IntoIter<RecordBatch>,
        next_chunk: u64,
    },
    /// Stream has completed.
    Completed,
}

/// A stream of `RecordBatch` results from an async query.
///
/// This stream fetches result chunks lazily, yielding record batches as they are
/// retrieved from the server. This avoids loading all results into memory at once.
///
/// # Example
///
/// ```no_run
/// use futures::StreamExt;
/// use spiceai::ClientBuilder;
///
/// # #[tokio::main]
/// # async fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
/// let client = ClientBuilder::new()
///     .http_url("http://localhost:8090")
///     .build()
///     .await?;
///
/// let job = client.query("SELECT * FROM large_table").await?;
/// job.wait().await?;
///
/// // Stream results without loading all into memory
/// let mut stream = job.results_stream().await?;
/// while let Some(result) = stream.next().await {
///     let batch = result?;
///     println!("Got batch with {} rows", batch.num_rows());
/// }
/// # Ok(())
/// # }
/// ```
pub struct QueryResultStream {
    client: Arc<QueryHttpClient>,
    query_id: String,
    total_chunks: u64,
    schema: SchemaRef,
    state: ResultStreamState,
}

impl QueryResultStream {
    fn new(
        client: Arc<QueryHttpClient>,
        query_id: String,
        total_chunks: u64,
        schema: SchemaRef,
    ) -> Self {
        // Start by yielding from an empty iterator, which will trigger fetching chunk 0
        Self {
            client,
            query_id,
            total_chunks,
            schema,
            state: ResultStreamState::YieldingBatches {
                batches: Vec::new().into_iter(),
                next_chunk: 0,
            },
        }
    }

    /// Creates a stream that yields a single empty batch and then completes.
    ///
    /// Used when the query returned 0 rows: the chunk API will 404, so we
    /// construct an empty `RecordBatch` with the correct schema from the
    /// manifest and return it immediately.
    fn empty_with_schema(
        client: Arc<QueryHttpClient>,
        query_id: String,
        schema: SchemaRef,
    ) -> Self {
        let empty_batch = RecordBatch::new_empty(Arc::clone(&schema));
        Self {
            client,
            query_id,
            total_chunks: 0,
            schema,
            state: ResultStreamState::YieldingBatches {
                batches: vec![empty_batch].into_iter(),
                next_chunk: 0,
            },
        }
    }
}

impl Stream for QueryResultStream {
    type Item = Result<RecordBatch, QueryError>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        loop {
            match &mut self.state {
                ResultStreamState::FetchingChunk {
                    future,
                    next_chunk_after,
                } => match future.as_mut().poll(cx) {
                    Poll::Ready(Ok(batches)) => {
                        let next_chunk = *next_chunk_after;
                        self.state = ResultStreamState::YieldingBatches {
                            batches: batches.into_iter(),
                            next_chunk,
                        };
                    }
                    Poll::Ready(Err(e)) => {
                        self.state = ResultStreamState::Completed;
                        return Poll::Ready(Some(Err(e)));
                    }
                    Poll::Pending => return Poll::Pending,
                },
                ResultStreamState::YieldingBatches {
                    batches,
                    next_chunk,
                } => {
                    if let Some(batch) = batches.next() {
                        return Poll::Ready(Some(Ok(batch)));
                    }
                    // Current chunk exhausted, fetch next if available
                    let chunk_to_fetch = *next_chunk;
                    if chunk_to_fetch >= self.total_chunks {
                        self.state = ResultStreamState::Completed;
                        return Poll::Ready(None);
                    }
                    let client = Arc::clone(&self.client);
                    let query_id = self.query_id.clone();
                    let schema = Arc::clone(&self.schema);
                    #[expect(
                        clippy::cast_possible_truncation,
                        reason = "a chunk index is far below usize::MAX on every supported target"
                    )]
                    let fut = Box::pin(async move {
                        client
                            .get_results_arrow(&query_id, chunk_to_fetch as usize, &schema)
                            .await
                    });
                    self.state = ResultStreamState::FetchingChunk {
                        future: fut,
                        next_chunk_after: chunk_to_fetch + 1,
                    };
                }
                ResultStreamState::Completed => return Poll::Ready(None),
            }
        }
    }
}

const MAX_CAUSE_CHARS: usize = 500;

/// `reqwest::Error` leaves its cause out of `Display`, so the message is joined with its sources.
pub(crate) fn describe(error: &reqwest::Error) -> String {
    let mut message = error.to_string();
    let mut source = std::error::Error::source(error);
    while let Some(cause) = source {
        let cause_message = cause.to_string();
        if !message.contains(&cause_message) {
            message.push_str(": ");
            if cause_message.chars().count() > MAX_CAUSE_CHARS {
                message.extend(cause_message.chars().take(MAX_CAUSE_CHARS));
                message.push_str("...");
            } else {
                message.push_str(&cause_message);
            }
        }
        source = cause.source();
    }
    message
}

/// Reads the body of a response whose status the caller has already classified
/// as an error.
///
/// Every caller knows the status code by the time it gets here, so a body that
/// cannot be read reports why instead of collapsing to an empty string. Reading
/// a body is itself I/O — a connection dropped mid-response, or a truncated
/// one, fails here — and discarding that error leaves the caller an error whose
/// body is empty, indistinguishable from a runtime that returned the status and
/// no explanation. The transport failure is the more useful of the two.
///
/// Centralised so a call site added later cannot quietly reintroduce the
/// discard, in the same way [`crate::redirect::credentialed_client_builder`]
/// centralises the redirect policy.
pub(crate) async fn error_body(response: reqwest::Response) -> String {
    match response.text().await {
        Ok(body) => body.trim().to_string(),
        Err(e) => format!("<error body could not be read: {}>", describe(&e)),
    }
}

/// The runtime also answers `503` while the queries API initializes and while it shuts down.
fn names_cluster_mode(response_body: &str) -> bool {
    let body = response_body.to_ascii_lowercase();
    body.contains("scheduler") || body.contains("cluster mode")
}

/// HTTP client configuration for async queries.
#[derive(Clone)]
pub(crate) struct QueryHttpClient {
    client: reqwest::Client,
    base_url: String,
    api_key: Option<String>,
    cache_control: Option<String>,
}

impl QueryHttpClient {
    /// Builds a client carrying the same-origin redirect policy (#12502), for tests that need
    /// one pointed at a mock server.
    ///
    /// Test-only: in production the sole construction path is [`Self::with_client`], fed by
    /// `SpiceClientBuilder::build`. Keeping it that way is what makes the policy impossible to
    /// miss, so this is gated rather than left as an unused second door into the type.
    ///
    /// # Errors
    ///
    /// Returns an error if the TLS backend cannot be initialised. The policy is the reason
    /// this is fallible where `reqwest::Client::new` — the call it replaces — panicked: a
    /// client built by defaulting past the failure would silently not carry it.
    #[cfg(test)]
    pub fn new(base_url: &str, api_key: Option<String>) -> Result<Self, reqwest::Error> {
        let client = crate::redirect::credentialed_client_builder().build()?;

        Ok(Self::with_client(client, base_url, api_key))
    }

    pub fn with_client(client: reqwest::Client, base_url: &str, api_key: Option<String>) -> Self {
        Self {
            client,
            base_url: base_url.trim().trim_end_matches('/').to_string(),
            api_key,
            cache_control: None,
        }
    }

    /// Sends `cache_control` as the `Cache-Control` header on every request, matching the
    /// Flight client: the runtime reads it from HTTP requests too.
    #[must_use]
    pub fn with_cache_control(mut self, cache_control: Option<String>) -> Self {
        self.cache_control = cache_control;
        self
    }

    /// The underlying reqwest client, for request builders constructed in sibling modules.
    pub(crate) fn client(&self) -> &reqwest::Client {
        &self.client
    }

    /// The runtime's HTTP base URL, with any trailing slash already trimmed.
    pub(crate) fn base_url(&self) -> &str {
        &self.base_url
    }

    /// Applies the client-wide headers — the API key and cache policy, each if set — to a
    /// request.
    pub(crate) fn with_client_headers(
        &self,
        req: reqwest::RequestBuilder,
    ) -> reqwest::RequestBuilder {
        let req = match &self.api_key {
            Some(key) => req.header("X-API-Key", key),
            None => req,
        };
        match &self.cache_control {
            Some(cache_control) => req.header(reqwest::header::CACHE_CONTROL, cache_control),
            None => req,
        }
    }

    /// Why a request could not be sent. `reqwest` reports a header value HTTP cannot
    /// carry only as a builder error, so the setting at fault is named, without its value.
    pub(crate) fn send_error(&self, error: &reqwest::Error) -> String {
        let unsendable = |value: &Option<String>| {
            value
                .as_ref()
                .is_some_and(|value| reqwest::header::HeaderValue::try_from(value).is_err())
        };
        let setting = if !error.is_builder() {
            None
        } else if unsendable(&self.api_key) {
            Some("the API key")
        } else if unsendable(&self.cache_control) {
            Some("the cache_control value")
        } else {
            None
        };
        match setting {
            Some(setting) => format!(
                "{setting} cannot be sent in an HTTP header: it holds a line break, another \
                 control character or a character outside ASCII. Check for white space around \
                 it, such as a trailing line break"
            ),
            None => describe(error),
        }
    }

    /// Build a runtime URL whose path is `segments`, with every segment encoded.
    ///
    /// Formatting a caller-supplied id into a path string lets that id choose the
    /// route. `..` is resolved away by the URL parser, and a `#` truncates the
    /// path at the fragment, so an id of
    /// `../datasets/orders/acceleration/refresh#` turns
    /// `/v1/queries/{id}/cancel` into a POST at
    /// `/v1/datasets/orders/acceleration/refresh` — with this client's API key
    /// attached. Pushing segments encodes `/`, `?` and `#`; the explicit `.`
    /// and `..` rejection covers the two the encoder leaves alone because they
    /// are unreserved.
    fn build_url<'a>(
        &self,
        segments: impl IntoIterator<Item = &'a str>,
    ) -> Result<reqwest::Url, QueryError> {
        let mut url = reqwest::Url::parse(&self.base_url).map_err(|e| QueryError::HttpError {
            message: e.to_string(),
        })?;
        {
            let mut path = url
                .path_segments_mut()
                .map_err(|()| QueryError::HttpError {
                    message: format!("Base URL {} cannot carry a path", self.base_url),
                })?;
            for segment in segments {
                if segment == "." || segment == ".." {
                    return Err(QueryError::HttpError {
                        message: format!("Invalid path segment {segment:?} in request URL"),
                    });
                }
                path.push(segment);
            }
        }
        Ok(url)
    }

    pub async fn submit(
        &self,
        sql: &str,
        parameters: Option<serde_json::Value>,
        timeout_seconds: Option<u64>,
        maximum_size: Option<u64>,
    ) -> Result<SubmitResponse, QueryError> {
        let url = format!("{}/v1/queries", self.base_url);
        let body = SubmitRequest {
            sql: sql.to_string(),
            parameters,
            timeout_seconds,
            maximum_size,
        };

        let response = self
            .with_client_headers(self.client.post(url))
            .json(&body)
            .send()
            .await
            .map_err(|e| QueryError::HttpError {
                message: self.send_error(&e),
            })?;

        match response.status().as_u16() {
            202 => response.json().await.map_err(|e| QueryError::ParseError {
                message: describe(&e),
            }),
            status_code => {
                let response_body = error_body(response).await;
                if status_code == 503 && names_cluster_mode(&response_body) {
                    return Err(QueryError::ClusterModeRequired);
                }
                Err(QueryError::SubmitFailed {
                    status_code,
                    response_body,
                })
            }
        }
    }

    pub async fn get_status(&self, query_id: &str) -> Result<StatusResponse, QueryError> {
        let url = self.build_url(["v1", "queries", query_id, "status"])?;

        let response = self
            .with_client_headers(self.client.get(url))
            .send()
            .await
            .map_err(|e| QueryError::HttpError {
                message: self.send_error(&e),
            })?;

        match response.status().as_u16() {
            200 => response.json().await.map_err(|e| QueryError::ParseError {
                message: describe(&e),
            }),
            404 => Err(QueryError::NotFound {
                query_id: query_id.to_string(),
            }),
            status_code => {
                let response_body = error_body(response).await;
                Err(QueryError::HttpRequestFailed {
                    status_code,
                    response_body,
                })
            }
        }
    }

    pub async fn get_query(&self, query_id: &str) -> Result<QueryInfoResponse, QueryError> {
        let url = self.build_url(["v1", "queries", query_id])?;

        let response = self
            .with_client_headers(self.client.get(url))
            .send()
            .await
            .map_err(|e| QueryError::HttpError {
                message: self.send_error(&e),
            })?;

        match response.status().as_u16() {
            200 => response.json().await.map_err(|e| QueryError::ParseError {
                message: describe(&e),
            }),
            404 => Err(QueryError::NotFound {
                query_id: query_id.to_string(),
            }),
            410 => Err(QueryError::Expired {
                query_id: query_id.to_string(),
            }),
            status_code => {
                let response_body = error_body(response).await;
                Err(QueryError::HttpRequestFailed {
                    status_code,
                    response_body,
                })
            }
        }
    }

    #[expect(
        dead_code,
        reason = "JSON chunk fetch; result streams use get_results_arrow"
    )]
    pub async fn get_results(
        &self,
        query_id: &str,
        chunk_index: usize,
    ) -> Result<ResultChunkResponse, QueryError> {
        let url = self.build_url([
            "v1",
            "queries",
            query_id,
            "results",
            "chunks",
            &chunk_index.to_string(),
        ])?;

        let response = self
            .with_client_headers(self.client.get(url))
            .send()
            .await
            .map_err(|e| QueryError::HttpError {
                message: self.send_error(&e),
            })?;

        match response.status().as_u16() {
            200 => response.json().await.map_err(|e| QueryError::ParseError {
                message: describe(&e),
            }),
            404 => Err(QueryError::NotFound {
                query_id: query_id.to_string(),
            }),
            410 => Err(QueryError::Expired {
                query_id: query_id.to_string(),
            }),
            409 | 425 => Err(QueryError::NotReady {
                query_id: query_id.to_string(),
            }),
            status_code => {
                let response_body = error_body(response).await;
                Err(QueryError::HttpRequestFailed {
                    status_code,
                    response_body,
                })
            }
        }
    }

    pub async fn get_results_arrow(
        &self,
        query_id: &str,
        chunk_index: usize,
        schema: &SchemaRef,
    ) -> Result<Vec<RecordBatch>, QueryError> {
        let url = self.build_url([
            "v1",
            "queries",
            query_id,
            "results",
            "chunks",
            &chunk_index.to_string(),
        ])?;

        let response = self
            .with_client_headers(self.client.get(url))
            .send()
            .await
            .map_err(|e| QueryError::HttpError {
                message: self.send_error(&e),
            })?;

        match response.status().as_u16() {
            200 => {
                let chunk: ResultChunkResponse =
                    response.json().await.map_err(|e| QueryError::ParseError {
                        message: describe(&e),
                    })?;
                json_data_array_to_batches(chunk.data_array.as_deref(), schema)
            }
            404 => Err(QueryError::NotFound {
                query_id: query_id.to_string(),
            }),
            410 => Err(QueryError::Expired {
                query_id: query_id.to_string(),
            }),
            409 | 425 => Err(QueryError::NotReady {
                query_id: query_id.to_string(),
            }),
            status_code => {
                let response_body = error_body(response).await;
                Err(QueryError::HttpRequestFailed {
                    status_code,
                    response_body,
                })
            }
        }
    }

    pub async fn cancel(&self, query_id: &str) -> Result<QueryInfoResponse, QueryError> {
        let url = self.build_url(["v1", "queries", query_id, "cancel"])?;

        let response = self
            .with_client_headers(self.client.post(url))
            .send()
            .await
            .map_err(|e| QueryError::HttpError {
                message: self.send_error(&e),
            })?;

        match response.status().as_u16() {
            200 => response.json().await.map_err(|e| QueryError::ParseError {
                message: describe(&e),
            }),
            404 => Err(QueryError::NotFound {
                query_id: query_id.to_string(),
            }),
            409 => Err(QueryError::HttpRequestFailed {
                status_code: 409,
                response_body: format!("Query {query_id} has already completed"),
            }),
            status_code => {
                let response_body = error_body(response).await;
                Err(QueryError::HttpRequestFailed {
                    status_code,
                    response_body,
                })
            }
        }
    }

    /// List the synchronous queries the caller currently has running.
    pub async fn list_active_queries(&self) -> Result<ActiveQueryList, ActiveQueryError> {
        let url = format!("{}/v1/sql/active", self.base_url);

        let response = self
            .with_client_headers(self.client.get(&url))
            .send()
            .await
            .map_err(|e| ActiveQueryError::HttpError {
                message: self.send_error(&e),
            })?;

        match response.status().as_u16() {
            200 => response
                .json()
                .await
                .map_err(|e| ActiveQueryError::ParseError {
                    message: describe(&e),
                }),
            403 => Err(ActiveQueryError::WriteAccessRequired),
            status_code => {
                let response_body = error_body(response).await;
                Err(ActiveQueryError::RequestFailed {
                    status_code,
                    response_body,
                })
            }
        }
    }

    /// Cancel a running synchronous query by id.
    pub async fn cancel_active_query(
        &self,
        query_id: &str,
    ) -> Result<CancelActiveQueryResponse, ActiveQueryError> {
        // `query_id` is caller input, and it reaches the runtime as a path
        // segment. Reject anything that is not a UUID here rather than building
        // a URL from it: a `.` or `..` survives percent-encoding and is then
        // resolved away by the URL parser, which would send this POST to a
        // route the caller never named.
        if !crate::active_query::is_uuid(query_id) {
            return Err(ActiveQueryError::InvalidQueryId {
                query_id: query_id.to_string(),
            });
        }

        let mut url =
            reqwest::Url::parse(&self.base_url).map_err(|e| ActiveQueryError::HttpError {
                message: e.to_string(),
            })?;
        {
            let mut path_segments =
                url.path_segments_mut()
                    .map_err(|()| ActiveQueryError::HttpError {
                        message: "Base URL cannot be used to cancel a query".to_string(),
                    })?;
            path_segments.push("v1");
            path_segments.push("sql");
            path_segments.push(query_id);
            path_segments.push("cancel");
        }

        let response = self
            .with_client_headers(self.client.post(url))
            .send()
            .await
            .map_err(|e| ActiveQueryError::HttpError {
                message: self.send_error(&e),
            })?;

        match response.status().as_u16() {
            200 => response
                .json()
                .await
                .map_err(|e| ActiveQueryError::ParseError {
                    message: describe(&e),
                }),
            400 => Err(ActiveQueryError::InvalidQueryId {
                query_id: query_id.to_string(),
            }),
            403 => Err(ActiveQueryError::WriteAccessRequired),
            404 => Err(ActiveQueryError::NotFound {
                query_id: query_id.to_string(),
            }),
            status_code => {
                let response_body = error_body(response).await;
                Err(ActiveQueryError::RequestFailed {
                    status_code,
                    response_body,
                })
            }
        }
    }

    pub async fn refresh_dataset(
        &self,
        dataset_name: &str,
        request: &DatasetRefreshRequest,
    ) -> Result<DatasetRefreshResponse, DatasetError> {
        let mut url = reqwest::Url::parse(&self.base_url).map_err(|e| DatasetError::HttpError {
            dataset_name: dataset_name.to_string(),
            message: e.to_string(),
        })?;
        {
            let mut path_segments =
                url.path_segments_mut()
                    .map_err(|()| DatasetError::HttpError {
                        dataset_name: dataset_name.to_string(),
                        message: "Base URL cannot be used for dataset refresh".to_string(),
                    })?;
            path_segments.push("v1");
            path_segments.push("datasets");
            path_segments.push(dataset_name);
            path_segments.push("acceleration");
            path_segments.push("refresh");
        }

        // Always send a JSON body, `{}` when there are no overrides. Runtimes before
        // v2.4.3 answer a body-less POST that carries `Content-Type: application/json`
        // (as some proxies add) with 400 "EOF while parsing", even for a missing dataset.
        let response = self
            .with_client_headers(self.client.post(url))
            .json(request)
            .send()
            .await
            .map_err(|e| DatasetError::HttpError {
                dataset_name: dataset_name.to_string(),
                message: self.send_error(&e),
            })?;

        match response.status().as_u16() {
            200 | 201 => response.json().await.map_err(|e| DatasetError::ParseError {
                dataset_name: dataset_name.to_string(),
                message: describe(&e),
            }),
            400 => {
                let response_body = error_body(response).await;
                if response_body.contains("does not have acceleration enabled") {
                    Err(DatasetError::AccelerationNotEnabled {
                        dataset_name: dataset_name.to_string(),
                    })
                } else {
                    Err(DatasetError::RefreshFailed {
                        dataset_name: dataset_name.to_string(),
                        status_code: 400,
                        response_body,
                    })
                }
            }
            404 => Err(DatasetError::NotFound {
                dataset_name: dataset_name.to_string(),
            }),
            status_code => {
                let response_body = error_body(response).await;
                Err(DatasetError::RefreshFailed {
                    dataset_name: dataset_name.to_string(),
                    status_code,
                    response_body,
                })
            }
        }
    }

    pub async fn search(&self, request: &SearchRequest) -> Result<SearchResponse, SearchError> {
        request.validate()?;

        let url = format!("{}/v1/search", self.base_url);

        let response = self
            .with_client_headers(self.client.post(&url))
            .json(request)
            .send()
            .await
            .map_err(|e| SearchError::HttpError {
                message: self.send_error(&e),
            })?;

        let status_code = response.status().as_u16();
        if status_code != 200 {
            // The runtime explains search failures in a plain-text body ("No
            // data sources provided"). Surface it, not just the status code.
            let response_body = error_body(response).await;
            return Err(SearchError::SearchFailed {
                status_code,
                response_body,
            });
        }

        // Decode with serde_json rather than `Response::json`, whose error reads
        // only "error decoding response body" and drops the serde detail that
        // names the missing or mistyped field. Decode the raw bytes, not
        // `Response::text`, which replaces invalid UTF-8 with U+FFFD and would
        // let a malformed body through as a result.
        let body = response
            .bytes()
            .await
            .map_err(|e| SearchError::ParseError {
                message: format!("the response body could not be read: {}", describe(&e)),
            })?;
        serde_json::from_slice(&body).map_err(|e| SearchError::ParseError {
            message: e.to_string(),
        })
    }

    /// Posts `request` to `/v1/nsql` asking for `accept`, returning the body
    /// when the runtime answered 200.
    async fn nsql_body(&self, request: &NsqlRequest, accept: &str) -> Result<String, NsqlError> {
        request.validate()?;

        let url = format!("{}/v1/nsql", self.base_url);

        let response = self
            .with_client_headers(self.client.post(&url))
            .header(reqwest::header::ACCEPT, accept)
            .json(request)
            .send()
            .await
            .map_err(|e| NsqlError::HttpError {
                message: self.send_error(&e),
            })?;

        let status_code = response.status().as_u16();
        let body = match response.text().await {
            Ok(body) => body,
            Err(e) => {
                // On a 200 an unreadable body is a parse failure; on an error
                // status the code is already known, so report why the
                // explanation is missing rather than collapsing to an empty
                // string.
                if status_code == 200 {
                    return Err(NsqlError::ParseError {
                        message: describe(&e),
                    });
                }
                format!("<error body could not be read: {}>", describe(&e))
            }
        };

        if status_code != 200 {
            // The runtime explains NSQL failures in a plain-text body — a
            // missing or ambiguous model, or SQL that would not run. Surface
            // it, not just the status code.
            return Err(NsqlError::NsqlFailed {
                status_code,
                response_body: body.trim().to_string(),
            });
        }

        Ok(body)
    }

    pub async fn nsql(&self, request: &NsqlRequest) -> Result<NsqlResponse, NsqlError> {
        let body = self.nsql_body(request, NSQL_JSON_MEDIA_TYPE).await?;

        serde_json::from_str(&body).map_err(|e| NsqlError::ParseError {
            message: e.to_string(),
        })
    }

    pub async fn nsql_generate_sql(&self, request: &NsqlRequest) -> Result<String, NsqlError> {
        let body = self.nsql_body(request, NSQL_SQL_MEDIA_TYPE).await?;

        Ok(body.trim().to_string())
    }

    /// Fetches the NSQL context block from `GET /v1/nsql/context`.
    pub async fn nsql_context(&self, request: &NsqlContextRequest) -> Result<String, NsqlError> {
        request.validate()?;

        let url = format!("{}/v1/nsql/context", self.base_url);

        let response = self
            .with_client_headers(self.client.get(&url))
            .query(&request.query_pairs())
            .header(reqwest::header::ACCEPT, "text/markdown")
            .send()
            .await
            .map_err(|e| NsqlError::HttpError {
                message: self.send_error(&e),
            })?;

        let status_code = response.status().as_u16();
        let body = match response.text().await {
            Ok(body) => body,
            Err(e) => {
                if status_code == 200 {
                    return Err(NsqlError::ParseError {
                        message: describe(&e),
                    });
                }
                format!("<error body could not be read: {}>", describe(&e))
            }
        };

        if status_code != 200 {
            // The runtime explains context failures in a plain-text body — an
            // unknown dataset, or a missing or ambiguous model. Surface it, not
            // just the status code.
            return Err(NsqlError::NsqlFailed {
                status_code,
                response_body: body.trim().to_string(),
            });
        }

        Ok(body)
    }

    /// List queries with optional status filter and limit.
    pub async fn list_queries(
        &self,
        status_filter: Option<&str>,
        limit: Option<usize>,
    ) -> Result<QueryListResponse, QueryError> {
        let mut url = format!("{}/v1/queries", self.base_url);

        let mut params = Vec::new();
        if let Some(status) = status_filter {
            params.push(format!("status={status}"));
        }
        if let Some(limit) = limit {
            params.push(format!("limit={limit}"));
        }
        if !params.is_empty() {
            url = format!("{url}?{}", params.join("&"));
        }

        let response = self
            .with_client_headers(self.client.get(&url))
            .send()
            .await
            .map_err(|e| QueryError::HttpError {
                message: self.send_error(&e),
            })?;

        match response.status().as_u16() {
            200 => {
                let list_response: ListQueriesApiResponse =
                    response.json().await.map_err(|e| QueryError::ParseError {
                        message: describe(&e),
                    })?;

                Ok(QueryListResponse {
                    queries: list_response
                        .queries
                        .into_iter()
                        .map(|q| QuerySummary {
                            query_id: q.query_id,
                            status: q.status,
                            created_at: q.created_at,
                            sql_preview: q.sql_preview,
                        })
                        .collect(),
                    total_count: list_response.total_count,
                })
            }
            status_code => {
                let response_body = error_body(response).await;
                if status_code == 503 && names_cluster_mode(&response_body) {
                    return Err(QueryError::ClusterModeRequired);
                }
                Err(QueryError::HttpRequestFailed {
                    status_code,
                    response_body,
                })
            }
        }
    }
}

/// Convert the `data_array` JSON values from a chunk response into `RecordBatch`es.
///
/// The server returns each row as a JSON object. We serialize them into
/// newline-delimited JSON and use `arrow_json::ReaderBuilder` (with the
/// known schema) to reconstruct typed Arrow arrays.
fn json_data_array_to_batches(
    data_array: Option<&[serde_json::Value]>,
    schema: &SchemaRef,
) -> Result<Vec<RecordBatch>, QueryError> {
    let rows = match data_array {
        Some(rows) if !rows.is_empty() => rows,
        _ => return Ok(vec![RecordBatch::new_empty(Arc::clone(schema))]),
    };

    // Build newline-delimited JSON from all row values.
    let ndjson: String = rows
        .iter()
        .map(serde_json::Value::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    check_fixed_bytes(schema, rows.len(), ndjson.len())?;

    let arrow_error = |e: arrow::error::ArrowError| QueryError::ArrowError {
        message: e.to_string(),
    };
    let wire_fields: Vec<Field> = schema
        .fields()
        .iter()
        .map(|field| {
            let wire = wire_type(field.data_type().clone());
            field.as_ref().clone().with_data_type(wire)
        })
        .collect();
    let wire_schema = Arc::new(Schema::new(wire_fields));

    let reader = arrow_json::ReaderBuilder::new(Arc::clone(&wire_schema))
        .build(std::io::Cursor::new(ndjson.as_bytes()))
        .map_err(arrow_error)?;

    let mut batches = Vec::new();
    for batch_result in reader {
        let batch = batch_result.map_err(arrow_error)?;
        if wire_schema.fields() == schema.fields() {
            batches.push(batch);
            continue;
        }
        let columns = batch
            .columns()
            .iter()
            .zip(schema.fields())
            .map(|(column, field)| arrow::compute::cast(column, field.data_type()))
            .collect::<Result<Vec<_>, _>>()
            .map_err(arrow_error)?;
        batches.push(RecordBatch::try_new(Arc::clone(schema), columns).map_err(arrow_error)?);
    }
    Ok(batches)
}

/// The deepest nesting of a type name that is read. Arrow's parser and the functions
/// below recurse once per level, and the name comes from the response.
const MAX_TYPE_NESTING: usize = 32;

/// The most opening parentheses a type name may hold, quoted or not, so that the depth
/// stays bounded even if a quoted name is read differently here than by Arrow.
const MAX_TYPE_PARENTHESES: usize = 256;

/// The most bytes one value of a fixed-size type may take. Arrow allocates a fixed-size
/// column by its declared size, even for a null, and the size comes from the response.
const MAX_FIXED_VALUE_BYTES: u64 = 1 << 20;

/// What a chunk's fixed-size columns may allocate beyond what its body accounts for.
const FIXED_BYTES_ALLOWANCE: u64 = 256 << 20;

/// Whether `type_name` nests no deeper than [`MAX_TYPE_NESTING`]. A parenthesis inside
/// a quoted field name or time zone is not nesting.
fn is_nesting_bounded(type_name: &str) -> bool {
    let mut depth = 0_usize;
    let mut opened = 0_usize;
    let mut quote = None;
    let mut chars = type_name.chars();
    while let Some(c) = chars.next() {
        if c == '(' {
            opened += 1;
            if opened > MAX_TYPE_PARENTHESES {
                return false;
            }
        }
        match quote {
            Some(_) if c == '\\' => {
                chars.next();
            }
            Some(open) if c == open => quote = None,
            Some(_) => {}
            None => match c {
                '"' | '\'' => quote = Some(c),
                '(' => {
                    depth += 1;
                    if depth > MAX_TYPE_NESTING {
                        return false;
                    }
                }
                ')' => depth = depth.saturating_sub(1),
                _ => {}
            },
        }
    }
    true
}

/// The least one value is counted as, whatever its type. Reading a value takes working
/// memory besides the value itself, and an empty struct or a zero-width binary still
/// takes it.
const MIN_VALUE_BYTES: u64 = 16;

/// An upper estimate of the bytes Arrow allocates to read one value of `data_type`,
/// null or not.
fn value_bytes(data_type: &DataType) -> u64 {
    let size = |size: i32| u64::try_from(size).unwrap_or(u64::MAX);
    let bytes = match data_type {
        DataType::FixedSizeBinary(width) => size(*width),
        DataType::FixedSizeList(item, len) => {
            size(*len).saturating_mul(value_bytes(item.data_type()))
        }
        DataType::Struct(fields) => fields
            .iter()
            .map(|field| value_bytes(field.data_type()))
            .fold(MIN_VALUE_BYTES, u64::saturating_add),
        DataType::Dictionary(_, values) => value_bytes(values),
        DataType::RunEndEncoded(_, values) => value_bytes(values.data_type()),
        other => other.primitive_width().map_or(0, |width| width as u64),
    };
    bytes.max(MIN_VALUE_BYTES)
}

/// The bytes the fixed-size lists and binaries of `data_type` allocate for one row, or,
/// with `in_lists`, for one row or one element of a list or map.
fn fixed_bytes(data_type: &DataType, in_lists: bool) -> u64 {
    match data_type {
        // With `in_lists`, also what the lists and maps inside each of its values hold.
        DataType::FixedSizeList(item, len) if in_lists => {
            let len = u64::try_from(*len).unwrap_or(u64::MAX);
            value_bytes(data_type)
                .saturating_add(len.saturating_mul(fixed_bytes(item.data_type(), true)))
        }
        DataType::FixedSizeBinary(_) | DataType::FixedSizeList(_, _) => value_bytes(data_type),
        DataType::Struct(fields) => fields
            .iter()
            .map(|field| fixed_bytes(field.data_type(), in_lists))
            .fold(0, u64::saturating_add),
        DataType::List(item)
        | DataType::LargeList(item)
        | DataType::ListView(item)
        | DataType::LargeListView(item)
        | DataType::Map(item, _)
            if in_lists =>
        {
            fixed_bytes(item.data_type(), true)
        }
        DataType::Dictionary(_, values) => fixed_bytes(values, in_lists),
        DataType::RunEndEncoded(_, values) => fixed_bytes(values.data_type(), in_lists),
        _ => 0,
    }
}

/// Refuses a chunk whose fixed-size columns would allocate far more than its body
/// accounts for: a null or missing value takes a few bytes of the body and the declared
/// size in memory.
fn check_fixed_bytes(schema: &Schema, rows: usize, body_len: usize) -> Result<(), QueryError> {
    let per = |in_lists: bool| {
        schema
            .fields()
            .iter()
            .map(|field| fixed_bytes(field.data_type(), in_lists))
            .fold(0, u64::saturating_add)
    };
    let (per_row, per_value) = (per(false), per(true));
    let body_len = body_len as u64;
    // A list element takes at least four bytes of the body (`null`).
    let needed = (rows as u64)
        .saturating_mul(per_row)
        .saturating_add((body_len / 4).saturating_mul(per_value.saturating_sub(per_row)));
    if needed > FIXED_BYTES_ALLOWANCE.saturating_add(body_len.saturating_mul(16)) {
        return Err(QueryError::ArrowError {
            message: format!(
                "the result's fixed-size columns need about {needed} bytes for {rows} rows, \
                 far more than the {body_len} bytes received"
            ),
        });
    }
    Ok(())
}

/// Parse a type name string (from the manifest) into an Arrow `DataType`.
///
/// The server serializes types via `DataType::to_string()`, so we match
/// on the resulting strings. Unknown types fall back to `Utf8`.
fn parse_type_name(type_name: &str) -> DataType {
    if !is_nesting_bounded(type_name) {
        tracing::warn!("Arrow type name is nested too deeply to read, defaulting to Utf8");
        return DataType::Utf8;
    }
    if let Ok(data_type) = type_name.parse::<DataType>() {
        return data_type;
    }
    match type_name {
        "Null" => DataType::Null,
        "Boolean" => DataType::Boolean,
        "Int8" => DataType::Int8,
        "Int16" => DataType::Int16,
        "Int32" => DataType::Int32,
        "Int64" => DataType::Int64,
        "UInt8" => DataType::UInt8,
        "UInt16" => DataType::UInt16,
        "UInt32" => DataType::UInt32,
        "UInt64" => DataType::UInt64,
        "Float16" => DataType::Float16,
        "Float32" => DataType::Float32,
        "Float64" => DataType::Float64,
        "Utf8" => DataType::Utf8,
        "LargeUtf8" => DataType::LargeUtf8,
        "Utf8View" => DataType::Utf8View,
        "Binary" => DataType::Binary,
        "LargeBinary" => DataType::LargeBinary,
        "BinaryView" => DataType::BinaryView,
        "Date32" => DataType::Date32,
        "Date64" => DataType::Date64,
        s if s.starts_with("Decimal128") => parse_decimal128(s).unwrap_or(DataType::Utf8),
        s if s.starts_with("Decimal256") => parse_decimal256(s).unwrap_or(DataType::Utf8),
        s if s.starts_with("Timestamp") => parse_timestamp(s).unwrap_or(DataType::Utf8),
        s if s.starts_with("Duration") => parse_duration(s).unwrap_or(DataType::Utf8),
        s if s.starts_with("Time32") => parse_time32(s).unwrap_or(DataType::Utf8),
        s if s.starts_with("Time64") => parse_time64(s).unwrap_or(DataType::Utf8),
        s if s.starts_with("Interval") => parse_interval(s).unwrap_or(DataType::Utf8),
        s if s.starts_with("FixedSizeBinary") => {
            parse_fixed_size_binary(s).unwrap_or(DataType::Utf8)
        }
        _ => {
            tracing::warn!("Unrecognized Arrow type name '{type_name}', defaulting to Utf8");
            DataType::Utf8
        }
    }
}

/// Parse `Decimal128(precision, scale)` from a type name string.
fn parse_decimal128(s: &str) -> Option<DataType> {
    let inner = s.strip_prefix("Decimal128(")?.strip_suffix(')')?;
    let (p, sc) = inner.split_once(", ")?;
    Some(DataType::Decimal128(p.parse().ok()?, sc.parse().ok()?))
}

/// Parse `Decimal256(precision, scale)` from a type name string.
fn parse_decimal256(s: &str) -> Option<DataType> {
    let inner = s.strip_prefix("Decimal256(")?.strip_suffix(')')?;
    let (p, sc) = inner.split_once(", ")?;
    Some(DataType::Decimal256(p.parse().ok()?, sc.parse().ok()?))
}

/// Parse a `TimeUnit` from its Display string.
fn parse_time_unit(s: &str) -> Option<arrow::datatypes::TimeUnit> {
    match s {
        "Second" => Some(arrow::datatypes::TimeUnit::Second),
        "Millisecond" => Some(arrow::datatypes::TimeUnit::Millisecond),
        "Microsecond" => Some(arrow::datatypes::TimeUnit::Microsecond),
        "Nanosecond" => Some(arrow::datatypes::TimeUnit::Nanosecond),
        _ => None,
    }
}

/// Parse `Timestamp(unit, tz)` from a type name string.
fn parse_timestamp(s: &str) -> Option<DataType> {
    let inner = s.strip_prefix("Timestamp(")?.strip_suffix(')')?;
    let (unit_str, tz_str) = inner.split_once(", ")?;
    let unit = parse_time_unit(unit_str)?;
    let tz = if tz_str == "None" {
        None
    } else {
        Some(tz_str.trim_matches('"').into())
    };
    Some(DataType::Timestamp(unit, tz))
}

/// Parse `Duration(unit)` from a type name string.
fn parse_duration(s: &str) -> Option<DataType> {
    let inner = s.strip_prefix("Duration(")?.strip_suffix(')')?;
    Some(DataType::Duration(parse_time_unit(inner)?))
}

/// Parse `Time32(unit)` from a type name string.
fn parse_time32(s: &str) -> Option<DataType> {
    let inner = s.strip_prefix("Time32(")?.strip_suffix(')')?;
    Some(DataType::Time32(parse_time_unit(inner)?))
}

/// Parse `Time64(unit)` from a type name string.
fn parse_time64(s: &str) -> Option<DataType> {
    let inner = s.strip_prefix("Time64(")?.strip_suffix(')')?;
    Some(DataType::Time64(parse_time_unit(inner)?))
}

/// Parse `Interval(unit)` from a type name string.
fn parse_interval(s: &str) -> Option<DataType> {
    let inner = s.strip_prefix("Interval(")?.strip_suffix(')')?;
    let unit = match inner {
        "YearMonth" => arrow::datatypes::IntervalUnit::YearMonth,
        "DayTime" => arrow::datatypes::IntervalUnit::DayTime,
        "MonthDayNano" => arrow::datatypes::IntervalUnit::MonthDayNano,
        _ => return None,
    };
    Some(DataType::Interval(unit))
}

/// Parse `FixedSizeBinary(n)` from a type name string.
fn parse_fixed_size_binary(s: &str) -> Option<DataType> {
    let inner = s.strip_prefix("FixedSizeBinary(")?.strip_suffix(')')?;
    Some(DataType::FixedSizeBinary(inner.parse().ok()?))
}

/// The type a result column is returned as: `data_type`, except that a value the
/// runtime's arrow-json writer sends as text that arrow-json cannot read back (a
/// duration, an interval) is `Utf8`, and a dictionary is its value type. A list, struct
/// or map keeps its shape around such a value. A type arrow-json cannot read at all is
/// `Utf8`.
fn json_decodable(data_type: DataType) -> DataType {
    if fixed_bytes(&data_type, true) > MAX_FIXED_VALUE_BYTES {
        tracing::warn!("Arrow type {data_type} is too large to read, defaulting to Utf8");
        return DataType::Utf8;
    }
    let decodable = map_data_type(data_type, &|data_type| match data_type {
        DataType::Duration(_) | DataType::Interval(_) => DataType::Utf8,
        DataType::Dictionary(_, values) => json_decodable(*values),
        DataType::RunEndEncoded(_, values) => json_decodable(values.data_type().clone()),
        other => other,
    });
    let probe = Schema::new(vec![Field::new("c", wire_type(decodable.clone()), true)]);
    match arrow_json::ReaderBuilder::new(Arc::new(probe)).build_decoder() {
        Ok(_) => decodable,
        Err(_) => DataType::Utf8,
    }
}

/// The type a column is read from JSON as. Without `chrono-tz` arrow-json rejects a
/// named time zone such as `UTC`, so those timestamps are read at `+00:00`: the text
/// carries its own offset, and the instant is the same in either zone.
fn wire_type(data_type: DataType) -> DataType {
    map_data_type(data_type, &|data_type| match data_type {
        DataType::Timestamp(unit, Some(zone))
            if zone.parse::<arrow::array::timezone::Tz>().is_err() =>
        {
            DataType::Timestamp(unit, Some("+00:00".into()))
        }
        other => other,
    })
}

/// Applies `leaf` to `data_type`, and to the types nested in a list, struct or map.
fn map_data_type(data_type: DataType, leaf: &dyn Fn(DataType) -> DataType) -> DataType {
    let field = |field: &Arc<Field>| {
        let inner = map_data_type(field.data_type().clone(), leaf);
        Arc::new(field.as_ref().clone().with_data_type(inner))
    };
    match data_type {
        DataType::List(item) => DataType::List(field(&item)),
        DataType::LargeList(item) => DataType::LargeList(field(&item)),
        DataType::ListView(item) => DataType::ListView(field(&item)),
        DataType::LargeListView(item) => DataType::LargeListView(field(&item)),
        DataType::FixedSizeList(item, size) => DataType::FixedSizeList(field(&item), size),
        DataType::Struct(fields) => DataType::Struct(fields.iter().map(field).collect()),
        DataType::Map(entries, sorted) => DataType::Map(field(&entries), sorted),
        other => leaf(other),
    }
}

/// Build an Arrow [`Schema`] from a [`ManifestSchema`].
fn schema_from_manifest(manifest_schema: &ManifestSchema) -> SchemaRef {
    let fields: Vec<Field> = manifest_schema
        .columns
        .iter()
        .map(|col| {
            let data_type = json_decodable(parse_type_name(&col.type_name));
            Field::new(&col.name, data_type, col.nullable)
        })
        .collect();
    Arc::new(Schema::new(fields))
}

// API request/response types

#[derive(Debug, Serialize)]
struct SubmitRequest {
    sql: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    parameters: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    timeout_seconds: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    maximum_size: Option<u64>,
}

/// Maps to `SubmitQueryResponse` from the API.
#[derive(Debug, Deserialize)]
pub struct SubmitResponse {
    pub query_id: String,
    pub status: QueryStatus,
    #[serde(default)]
    pub error: Option<ErrorResponse>,
    pub status_url: String,
    pub results_url: String,
}

/// Maps to `StatusResponse` from the API (`GET /v1/queries/{id}/status`).
#[derive(Debug, Clone, Deserialize)]
pub struct StatusResponse {
    pub status: QueryStatus,
    #[serde(default)]
    pub error: Option<ErrorResponse>,
}

/// Maps to `ErrorResponse` from the API.
#[derive(Debug, Clone, Deserialize)]
pub struct ErrorResponse {
    #[serde(default)]
    pub error_code: String,
    pub message: String,
    #[serde(default)]
    pub sql_state: Option<String>,
}

/// Maps to `QueryResponse` from the API (`GET /v1/queries/{id}`).
#[derive(Debug, Deserialize)]
pub struct QueryInfoResponse {
    pub query_id: String,
    pub status: QueryStatus,
    #[serde(default)]
    pub error: Option<ErrorResponse>,
    #[serde(default)]
    pub manifest: Option<ManifestMetadata>,
    #[serde(default)]
    pub result: Option<serde_json::Value>,
    #[serde(default)]
    pub created_at: Option<String>,
    #[serde(default)]
    pub started_at: Option<String>,
    #[serde(default)]
    pub completed_at: Option<String>,
    #[serde(default)]
    pub expires_at: Option<String>,
}

/// Maps to `ManifestResponse` from the API.
#[derive(Debug, Clone, Deserialize)]
pub struct ManifestMetadata {
    #[serde(default)]
    pub format: Option<String>,
    #[serde(default)]
    pub schema: Option<ManifestSchema>,
    pub total_row_count: u64,
    pub total_chunk_count: u64,
}

/// Schema information from the manifest response.
#[derive(Debug, Clone, Deserialize)]
pub struct ManifestSchema {
    /// Number of columns.
    pub column_count: usize,
    /// Column definitions.
    pub columns: Vec<ManifestSchemaColumn>,
}

/// Schema information for a single column from the manifest response.
#[derive(Debug, Clone, Deserialize)]
pub struct ManifestSchemaColumn {
    /// Column name.
    pub name: String,
    /// Arrow data type name (e.g. "Int32", "Utf8", "Boolean").
    pub type_name: String,
    /// Whether the column can contain nulls.
    pub nullable: bool,
    /// Column position (0-indexed).
    pub position: usize,
}

/// Maps to `ChunkResponse` from the API.
#[derive(Debug, Deserialize)]
pub struct ResultChunkResponse {
    pub chunk_index: usize,
    pub row_offset: usize,
    pub row_count: usize,
    #[serde(default)]
    pub next_chunk_index: Option<usize>,
    #[serde(default)]
    pub next_chunk_url: Option<String>,
    #[serde(default)]
    pub data_array: Option<Vec<serde_json::Value>>,
}

/// Maps to `ListQueriesResponse` from the API.
#[derive(Debug, Deserialize)]
pub struct ListQueriesApiResponse {
    pub queries: Vec<QuerySummaryApiResponse>,
    #[serde(default)]
    pub total_count: Option<usize>,
}

/// Maps to `QuerySummary` from the API.
#[derive(Debug, Deserialize)]
pub struct QuerySummaryApiResponse {
    pub query_id: String,
    pub status: QueryStatus,
    pub created_at: String,
    pub sql_preview: String,
}

/// A handle to an async query job.
///
/// `QueryJob` provides methods to check the status of a query, wait for completion,
/// retrieve results, and cancel the query.
///
/// # Example
///
/// ```no_run
/// # use spiceai::{Client, ClientBuilder};
/// # #[tokio::main]
/// # async fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
/// let client = ClientBuilder::new()
///     .http_url("http://localhost:8090")
///     .build()
///     .await?;
///
/// let job = client.query("SELECT * FROM users").await?;
///
/// // Check status
/// let status = job.status().await?;
/// println!("Status: {}", status);
///
/// // Wait for completion with timeout
/// let result = job.wait_timeout(std::time::Duration::from_secs(60)).await?;
///
/// // Get results as Arrow record batches
/// let batches = job.results().await?;
/// # Ok(())
/// # }
/// ```
#[derive(Clone)]
pub struct QueryJob {
    query_id: String,
    client: Arc<QueryHttpClient>,
    poll_interval: Duration,
}

impl QueryJob {
    pub(crate) fn new(query_id: String, client: Arc<QueryHttpClient>) -> Self {
        Self {
            query_id,
            client,
            poll_interval: DEFAULT_POLL_INTERVAL,
        }
    }

    /// Returns the query ID.
    #[must_use]
    pub fn id(&self) -> &str {
        &self.query_id
    }

    /// Sets the poll interval for waiting operations.
    #[must_use]
    pub fn with_poll_interval(mut self, interval: Duration) -> Self {
        self.poll_interval = interval;
        self
    }

    /// Gets the current status of the query.
    ///
    /// # Errors
    ///
    /// Returns an error if the query is not found or the HTTP request fails.
    pub async fn status(&self) -> Result<QueryStatus, QueryError> {
        let response = self.client.get_status(&self.query_id).await?;
        Ok(response.status)
    }

    /// Gets detailed information about the query.
    ///
    /// # Errors
    ///
    /// Returns an error if the query is not found or the HTTP request fails.
    pub async fn info(&self) -> Result<QueryInfo, QueryError> {
        let response = self.client.get_query(&self.query_id).await?;
        Ok(QueryInfo {
            query_id: response.query_id,
            status: response.status,
            error: response.error.map(|e| QueryErrorInfo {
                error_code: e.error_code,
                message: e.message,
            }),
            result: response.manifest.map(|r| QueryResult {
                total_rows: r.total_row_count,
                total_chunks: r.total_chunk_count,
            }),
        })
    }

    /// Waits for the query to complete (success, failure, or cancellation).
    ///
    /// This method polls the query status until it reaches a terminal state.
    ///
    /// # Errors
    ///
    /// Returns an error if the query fails or is cancelled.
    pub async fn wait(&self) -> Result<QueryResult, QueryError> {
        loop {
            let info = self.info().await?;

            match info.status {
                QueryStatus::Succeeded => {
                    return info.result.ok_or_else(|| QueryError::ParseError {
                        message: "Query succeeded but no result metadata".to_string(),
                    });
                }
                QueryStatus::Failed => {
                    let message = info
                        .error
                        .map_or_else(|| "Unknown error".to_string(), |e| e.message);
                    return Err(QueryError::ExecutionFailed { message });
                }
                QueryStatus::Cancelled => {
                    return Err(QueryError::Cancelled {
                        query_id: self.query_id.clone(),
                    });
                }
                QueryStatus::Closed => {
                    return Err(QueryError::Expired {
                        query_id: self.query_id.clone(),
                    });
                }
                QueryStatus::Pending | QueryStatus::Running => {
                    tokio::time::sleep(self.poll_interval).await;
                }
            }
        }
    }

    /// Waits for the query to complete, for at most `timeout`.
    ///
    /// The timeout covers the whole wait, including a status request that is
    /// still pending and the pause between polls.
    ///
    /// # Errors
    ///
    /// Returns an error if the query fails, is cancelled, or the timeout is reached.
    pub async fn wait_timeout(&self, timeout: Duration) -> Result<QueryResult, QueryError> {
        match tokio::time::timeout(timeout, self.wait()).await {
            Ok(result) => result,
            Err(_) => Err(QueryError::Timeout {
                query_id: self.query_id.clone(),
            }),
        }
    }

    /// Retrieves the results of a completed query as Arrow record batches.
    ///
    /// This method fetches all result chunks and returns them as a vector of `RecordBatch`.
    ///
    /// # Column types
    ///
    /// A column has the Arrow type the runtime reports for it, so a timestamp, time,
    /// list, struct or map column is one here too. A duration or an interval is the
    /// text the runtime sends for it (`PT1800S`, `1 days`) in a `Utf8` column, and a
    /// dictionary column is its value type.
    ///
    /// # Errors
    ///
    /// Returns [`QueryError::NotReady`] while the query is pending or running, so a
    /// caller can retry. A query that will never have results returns the error
    /// [`QueryJob::wait`] returns for it: [`QueryError::ExecutionFailed`] with the
    /// runtime's message, [`QueryError::Cancelled`], or [`QueryError::Expired`].
    /// Also returns an error if the query is not found.
    pub async fn results(&self) -> Result<Vec<RecordBatch>, QueryError> {
        use futures::TryStreamExt;
        let stream = self.results_stream().await?;
        stream.try_collect().await
    }

    /// Returns a stream of `RecordBatch` results from a completed query.
    ///
    /// This method returns a stream that fetches result chunks lazily, yielding
    /// record batches as they are retrieved from the server. This avoids loading
    /// all results into memory at once, making it suitable for large result sets.
    ///
    /// # Example
    ///
    /// ```no_run
    /// use futures::StreamExt;
    /// use spiceai::ClientBuilder;
    ///
    /// # #[tokio::main]
    /// # async fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    /// let client = ClientBuilder::new()
    ///     .http_url("http://localhost:8090")
    ///     .build()
    ///     .await?;
    ///
    /// let job = client.query("SELECT * FROM large_table").await?;
    /// job.wait().await?;
    ///
    /// // Stream results without loading all into memory
    /// let mut stream = job.results_stream().await?;
    /// while let Some(result) = stream.next().await {
    ///     let batch = result?;
    ///     println!("Got batch with {} rows", batch.num_rows());
    /// }
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    ///
    /// Returns [`QueryError::NotReady`] while the query is pending or running, so a
    /// caller can retry. A query that will never have results returns the error
    /// [`QueryJob::wait`] returns for it: [`QueryError::ExecutionFailed`] with the
    /// runtime's message, [`QueryError::Cancelled`], or [`QueryError::Expired`].
    /// Also returns an error if the query is not found.
    pub async fn results_stream(&self) -> Result<QueryResultStream, QueryError> {
        let response = self.client.get_query(&self.query_id).await?;

        match response.status {
            QueryStatus::Succeeded => {}
            QueryStatus::Failed => {
                let message = response
                    .error
                    .map_or_else(|| "Unknown error".to_string(), |e| e.message);
                return Err(QueryError::ExecutionFailed { message });
            }
            QueryStatus::Cancelled => {
                return Err(QueryError::Cancelled {
                    query_id: self.query_id.clone(),
                });
            }
            QueryStatus::Closed => {
                return Err(QueryError::Expired {
                    query_id: self.query_id.clone(),
                });
            }
            QueryStatus::Pending | QueryStatus::Running => {
                return Err(QueryError::NotReady {
                    query_id: self.query_id.clone(),
                });
            }
        }

        let (total_rows, total_chunks, manifest_schema) = match &response.manifest {
            Some(manifest) => (
                manifest.total_row_count,
                manifest.total_chunk_count,
                manifest.schema.as_ref(),
            ),
            None => (0, 1, None),
        };

        // When the query returned zero rows the chunk retrieval API will
        // return a 404. Instead, build an empty RecordBatch that carries
        // the correct result schema so callers can still inspect columns.
        let schema =
            manifest_schema.map_or_else(|| Arc::new(Schema::empty()), schema_from_manifest);

        if total_rows == 0 {
            return Ok(QueryResultStream::empty_with_schema(
                Arc::clone(&self.client),
                self.query_id.clone(),
                schema,
            ));
        }

        Ok(QueryResultStream::new(
            Arc::clone(&self.client),
            self.query_id.clone(),
            total_chunks,
            schema,
        ))
    }

    /// Cancels the query.
    ///
    /// # Errors
    ///
    /// Returns an error if the query is not found or has already completed.
    pub async fn cancel(&self) -> Result<QueryInfo, QueryError> {
        let response = self.client.cancel(&self.query_id).await?;
        Ok(QueryInfo {
            query_id: response.query_id,
            status: response.status,
            error: response.error.map(|e| QueryErrorInfo {
                error_code: e.error_code,
                message: e.message,
            }),
            result: response.manifest.map(|r| QueryResult {
                total_rows: r.total_row_count,
                total_chunks: r.total_chunk_count,
            }),
        })
    }
}

impl std::fmt::Debug for QueryJob {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("QueryJob")
            .field("query_id", &self.query_id)
            .field("poll_interval", &self.poll_interval)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use arrow::array::{Array, ArrayRef};
    use arrow::datatypes::{IntervalUnit, TimeUnit};
    use futures::StreamExt;

    // -----------------------------------------------------------------------
    // Helper: build a QueryHttpClient pointed at `base_url`
    // -----------------------------------------------------------------------
    fn test_http_client(base_url: &str) -> Arc<QueryHttpClient> {
        Arc::new(QueryHttpClient::new(base_url, None).expect("build client"))
    }

    // -----------------------------------------------------------------------
    // Helper: build a ManifestSchemaColumn
    // -----------------------------------------------------------------------
    fn col(name: &str, type_name: &str, nullable: bool, position: usize) -> ManifestSchemaColumn {
        ManifestSchemaColumn {
            name: name.to_string(),
            type_name: type_name.to_string(),
            nullable,
            position,
        }
    }

    fn manifest(columns: Vec<ManifestSchemaColumn>) -> ManifestSchema {
        ManifestSchema {
            column_count: columns.len(),
            columns,
        }
    }

    // -----------------------------------------------------------------------
    // parse_type_name – primitive scalar types
    // -----------------------------------------------------------------------
    #[test]
    fn test_parse_type_name_null() {
        assert_eq!(parse_type_name("Null"), DataType::Null);
    }

    #[test]
    fn test_parse_type_name_boolean() {
        assert_eq!(parse_type_name("Boolean"), DataType::Boolean);
    }

    #[test]
    fn test_parse_type_name_integer_types() {
        assert_eq!(parse_type_name("Int8"), DataType::Int8);
        assert_eq!(parse_type_name("Int16"), DataType::Int16);
        assert_eq!(parse_type_name("Int32"), DataType::Int32);
        assert_eq!(parse_type_name("Int64"), DataType::Int64);
    }

    #[test]
    fn test_parse_type_name_unsigned_integer_types() {
        assert_eq!(parse_type_name("UInt8"), DataType::UInt8);
        assert_eq!(parse_type_name("UInt16"), DataType::UInt16);
        assert_eq!(parse_type_name("UInt32"), DataType::UInt32);
        assert_eq!(parse_type_name("UInt64"), DataType::UInt64);
    }

    #[test]
    fn test_parse_type_name_float_types() {
        assert_eq!(parse_type_name("Float16"), DataType::Float16);
        assert_eq!(parse_type_name("Float32"), DataType::Float32);
        assert_eq!(parse_type_name("Float64"), DataType::Float64);
    }

    #[test]
    fn test_parse_type_name_string_types() {
        assert_eq!(parse_type_name("Utf8"), DataType::Utf8);
        assert_eq!(parse_type_name("LargeUtf8"), DataType::LargeUtf8);
        assert_eq!(parse_type_name("Utf8View"), DataType::Utf8View);
    }

    #[test]
    fn test_parse_type_name_binary_types() {
        assert_eq!(parse_type_name("Binary"), DataType::Binary);
        assert_eq!(parse_type_name("LargeBinary"), DataType::LargeBinary);
        assert_eq!(parse_type_name("BinaryView"), DataType::BinaryView);
    }

    #[test]
    fn test_parse_type_name_date_types() {
        assert_eq!(parse_type_name("Date32"), DataType::Date32);
        assert_eq!(parse_type_name("Date64"), DataType::Date64);
    }

    // -----------------------------------------------------------------------
    // parse_type_name – parameterised types
    // -----------------------------------------------------------------------
    #[test]
    fn test_parse_type_name_decimal128() {
        assert_eq!(
            parse_type_name("Decimal128(10, 2)"),
            DataType::Decimal128(10, 2)
        );
    }

    #[test]
    fn test_parse_type_name_decimal128_large_precision() {
        assert_eq!(
            parse_type_name("Decimal128(38, 18)"),
            DataType::Decimal128(38, 18)
        );
    }

    #[test]
    fn test_parse_type_name_decimal128_zero_scale() {
        assert_eq!(
            parse_type_name("Decimal128(10, 0)"),
            DataType::Decimal128(10, 0)
        );
    }

    #[test]
    fn test_parse_type_name_decimal256() {
        assert_eq!(
            parse_type_name("Decimal256(20, 5)"),
            DataType::Decimal256(20, 5)
        );
    }

    #[test]
    fn test_parse_type_name_timestamp_nanosecond_no_tz() {
        assert_eq!(
            parse_type_name("Timestamp(Nanosecond, None)"),
            DataType::Timestamp(TimeUnit::Nanosecond, None)
        );
    }

    #[test]
    fn test_parse_type_name_timestamp_millisecond_no_tz() {
        assert_eq!(
            parse_type_name("Timestamp(Millisecond, None)"),
            DataType::Timestamp(TimeUnit::Millisecond, None)
        );
    }

    #[test]
    fn test_parse_type_name_timestamp_microsecond_no_tz() {
        assert_eq!(
            parse_type_name("Timestamp(Microsecond, None)"),
            DataType::Timestamp(TimeUnit::Microsecond, None)
        );
    }

    #[test]
    fn test_parse_type_name_timestamp_second_no_tz() {
        assert_eq!(
            parse_type_name("Timestamp(Second, None)"),
            DataType::Timestamp(TimeUnit::Second, None)
        );
    }

    #[test]
    fn test_parse_type_name_timestamp_with_timezone() {
        assert_eq!(
            parse_type_name("Timestamp(Nanosecond, \"UTC\")"),
            DataType::Timestamp(TimeUnit::Nanosecond, Some("UTC".into()))
        );
    }

    #[test]
    fn test_parse_type_name_timestamp_with_offset_timezone() {
        assert_eq!(
            parse_type_name("Timestamp(Microsecond, \"+05:30\")"),
            DataType::Timestamp(TimeUnit::Microsecond, Some("+05:30".into()))
        );
    }

    #[test]
    fn test_parse_type_name_duration_all_units() {
        assert_eq!(
            parse_type_name("Duration(Second)"),
            DataType::Duration(TimeUnit::Second)
        );
        assert_eq!(
            parse_type_name("Duration(Millisecond)"),
            DataType::Duration(TimeUnit::Millisecond)
        );
        assert_eq!(
            parse_type_name("Duration(Microsecond)"),
            DataType::Duration(TimeUnit::Microsecond)
        );
        assert_eq!(
            parse_type_name("Duration(Nanosecond)"),
            DataType::Duration(TimeUnit::Nanosecond)
        );
    }

    #[test]
    fn test_parse_type_name_time32() {
        assert_eq!(
            parse_type_name("Time32(Second)"),
            DataType::Time32(TimeUnit::Second)
        );
        assert_eq!(
            parse_type_name("Time32(Millisecond)"),
            DataType::Time32(TimeUnit::Millisecond)
        );
    }

    #[test]
    fn test_parse_type_name_time64() {
        assert_eq!(
            parse_type_name("Time64(Microsecond)"),
            DataType::Time64(TimeUnit::Microsecond)
        );
        assert_eq!(
            parse_type_name("Time64(Nanosecond)"),
            DataType::Time64(TimeUnit::Nanosecond)
        );
    }

    #[test]
    fn test_parse_type_name_interval_all_units() {
        assert_eq!(
            parse_type_name("Interval(YearMonth)"),
            DataType::Interval(IntervalUnit::YearMonth)
        );
        assert_eq!(
            parse_type_name("Interval(DayTime)"),
            DataType::Interval(IntervalUnit::DayTime)
        );
        assert_eq!(
            parse_type_name("Interval(MonthDayNano)"),
            DataType::Interval(IntervalUnit::MonthDayNano)
        );
    }

    #[test]
    fn test_parse_type_name_fixed_size_binary() {
        assert_eq!(
            parse_type_name("FixedSizeBinary(16)"),
            DataType::FixedSizeBinary(16)
        );
    }

    #[test]
    fn test_parse_type_name_fixed_size_binary_large() {
        assert_eq!(
            parse_type_name("FixedSizeBinary(256)"),
            DataType::FixedSizeBinary(256)
        );
    }

    // -----------------------------------------------------------------------
    // parse_type_name – unknown / malformed input
    // -----------------------------------------------------------------------
    #[test]
    fn test_parse_type_name_unknown_falls_back_to_utf8() {
        assert_eq!(parse_type_name("UnknownType"), DataType::Utf8);
    }

    #[test]
    fn test_parse_type_name_empty_string_falls_back_to_utf8() {
        assert_eq!(parse_type_name(""), DataType::Utf8);
    }

    #[test]
    fn test_parse_type_name_malformed_decimal_falls_back_to_utf8() {
        // Missing closing paren
        assert_eq!(parse_type_name("Decimal128(10, 2"), DataType::Utf8);
    }

    #[test]
    fn test_parse_type_name_malformed_decimal_no_scale() {
        assert_eq!(parse_type_name("Decimal128(10)"), DataType::Utf8);
    }

    #[test]
    fn test_parse_type_name_malformed_timestamp_bad_unit() {
        assert_eq!(
            parse_type_name("Timestamp(Picosecond, None)"),
            DataType::Utf8
        );
    }

    #[test]
    fn test_parse_type_name_malformed_timestamp_empty() {
        assert_eq!(parse_type_name("Timestamp()"), DataType::Utf8);
    }

    #[test]
    fn test_parse_type_name_malformed_duration_bad_unit() {
        assert_eq!(parse_type_name("Duration(Picosecond)"), DataType::Utf8);
    }

    #[test]
    fn test_parse_type_name_malformed_interval_bad_unit() {
        assert_eq!(parse_type_name("Interval(Weekly)"), DataType::Utf8);
    }

    #[test]
    fn test_parse_type_name_malformed_fixed_size_binary_no_size() {
        assert_eq!(parse_type_name("FixedSizeBinary()"), DataType::Utf8);
    }

    #[test]
    fn test_parse_type_name_malformed_fixed_size_binary_non_numeric() {
        assert_eq!(parse_type_name("FixedSizeBinary(abc)"), DataType::Utf8);
    }

    // -----------------------------------------------------------------------
    // parse_type_name – roundtrip via DataType::to_string()
    // -----------------------------------------------------------------------
    #[test]
    fn test_parse_type_name_roundtrip_scalars() {
        let types = vec![
            DataType::Null,
            DataType::Boolean,
            DataType::Int8,
            DataType::Int16,
            DataType::Int32,
            DataType::Int64,
            DataType::UInt8,
            DataType::UInt16,
            DataType::UInt32,
            DataType::UInt64,
            DataType::Float16,
            DataType::Float32,
            DataType::Float64,
            DataType::Utf8,
            DataType::LargeUtf8,
            DataType::Binary,
            DataType::LargeBinary,
            DataType::Date32,
            DataType::Date64,
        ];
        for dt in types {
            assert_eq!(
                parse_type_name(&dt.to_string()),
                dt,
                "roundtrip failed for {dt}"
            );
        }
    }

    #[test]
    fn test_parse_type_name_roundtrip_decimal128() {
        let dt = DataType::Decimal128(38, 10);
        assert_eq!(parse_type_name(&dt.to_string()), dt);
    }

    #[test]
    fn test_parse_type_name_roundtrip_decimal256() {
        let dt = DataType::Decimal256(76, 20);
        assert_eq!(parse_type_name(&dt.to_string()), dt);
    }

    #[test]
    fn test_parse_type_name_roundtrip_timestamp_no_tz() {
        // The server sends type names matching the format "Timestamp(Nanosecond, None)".
        // This is distinct from both Display (abbreviated units) and Debug (Some(...) wrapping).
        let expected = DataType::Timestamp(TimeUnit::Nanosecond, None);
        assert_eq!(parse_type_name("Timestamp(Nanosecond, None)"), expected);
    }

    #[test]
    fn test_parse_type_name_roundtrip_timestamp_with_tz() {
        let expected = DataType::Timestamp(TimeUnit::Microsecond, Some("America/New_York".into()));
        assert_eq!(
            parse_type_name("Timestamp(Microsecond, \"America/New_York\")"),
            expected
        );
    }

    #[test]
    fn test_parse_type_name_roundtrip_duration() {
        let expected = DataType::Duration(TimeUnit::Millisecond);
        assert_eq!(parse_type_name("Duration(Millisecond)"), expected);
    }

    #[test]
    fn test_parse_type_name_roundtrip_time32() {
        let expected = DataType::Time32(TimeUnit::Millisecond);
        assert_eq!(parse_type_name("Time32(Millisecond)"), expected);
    }

    #[test]
    fn test_parse_type_name_roundtrip_time64() {
        let expected = DataType::Time64(TimeUnit::Nanosecond);
        assert_eq!(parse_type_name("Time64(Nanosecond)"), expected);
    }

    #[test]
    fn test_parse_type_name_roundtrip_interval() {
        let dt = DataType::Interval(IntervalUnit::MonthDayNano);
        assert_eq!(parse_type_name(&dt.to_string()), dt);
    }

    #[test]
    fn test_parse_type_name_roundtrip_fixed_size_binary() {
        let dt = DataType::FixedSizeBinary(64);
        assert_eq!(parse_type_name(&dt.to_string()), dt);
    }

    // -----------------------------------------------------------------------
    // schema_from_manifest
    // -----------------------------------------------------------------------
    #[test]
    fn test_schema_from_manifest_empty_columns() {
        let m = manifest(vec![]);
        let schema = schema_from_manifest(&m);
        assert_eq!(schema.fields().len(), 0);
    }

    #[test]
    fn test_schema_from_manifest_single_column() {
        let m = manifest(vec![col("id", "Int64", false, 0)]);
        let schema = schema_from_manifest(&m);
        assert_eq!(schema.fields().len(), 1);
        assert_eq!(schema.field(0).name(), "id");
        assert_eq!(schema.field(0).data_type(), &DataType::Int64);
        assert!(!schema.field(0).is_nullable());
    }

    #[test]
    fn test_schema_from_manifest_multiple_columns() {
        let m = manifest(vec![
            col("id", "Int64", false, 0),
            col("name", "Utf8", true, 1),
            col("score", "Float64", true, 2),
            col("active", "Boolean", false, 3),
        ]);
        let schema = schema_from_manifest(&m);
        assert_eq!(schema.fields().len(), 4);

        assert_eq!(schema.field(0).name(), "id");
        assert_eq!(schema.field(0).data_type(), &DataType::Int64);
        assert!(!schema.field(0).is_nullable());

        assert_eq!(schema.field(1).name(), "name");
        assert_eq!(schema.field(1).data_type(), &DataType::Utf8);
        assert!(schema.field(1).is_nullable());

        assert_eq!(schema.field(2).name(), "score");
        assert_eq!(schema.field(2).data_type(), &DataType::Float64);
        assert!(schema.field(2).is_nullable());

        assert_eq!(schema.field(3).name(), "active");
        assert_eq!(schema.field(3).data_type(), &DataType::Boolean);
        assert!(!schema.field(3).is_nullable());
    }

    #[test]
    fn test_schema_from_manifest_preserves_nullable() {
        let m = manifest(vec![
            col("a", "Int32", true, 0),
            col("b", "Int32", false, 1),
        ]);
        let schema = schema_from_manifest(&m);
        assert!(schema.field(0).is_nullable());
        assert!(!schema.field(1).is_nullable());
    }

    #[test]
    fn test_schema_from_manifest_complex_types() {
        let m = manifest(vec![
            col("ts", "Timestamp(Nanosecond, None)", true, 0),
            col("price", "Decimal128(18, 4)", true, 1),
            col("data", "FixedSizeBinary(32)", false, 2),
        ]);
        let schema = schema_from_manifest(&m);
        assert_eq!(schema.fields().len(), 3);

        assert_eq!(
            schema.field(0).data_type(),
            &DataType::Timestamp(TimeUnit::Nanosecond, None)
        );
        assert_eq!(schema.field(1).data_type(), &DataType::Decimal128(18, 4));
        assert_eq!(schema.field(2).data_type(), &DataType::FixedSizeBinary(32));
    }

    #[test]
    fn test_schema_from_manifest_unknown_type_becomes_utf8() {
        let m = manifest(vec![col("mystery", "SomeNewType", true, 0)]);
        let schema = schema_from_manifest(&m);
        assert_eq!(schema.field(0).data_type(), &DataType::Utf8);
    }

    #[test]
    fn test_schema_from_manifest_timestamp_with_tz() {
        let m = manifest(vec![col(
            "event_time",
            "Timestamp(Microsecond, \"UTC\")",
            true,
            0,
        )]);
        let schema = schema_from_manifest(&m);
        assert_eq!(
            schema.field(0).data_type(),
            &DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into()))
        );
    }

    // -----------------------------------------------------------------------
    // ManifestMetadata JSON deserialization
    // -----------------------------------------------------------------------
    #[test]
    fn test_manifest_metadata_deserialize_with_schema() {
        let json = serde_json::json!({
            "format": "ARROW_IPC",
            "schema": {
                "column_count": 2,
                "columns": [
                    {"name": "id", "type_name": "Int64", "nullable": false, "position": 0},
                    {"name": "name", "type_name": "Utf8", "nullable": true, "position": 1}
                ]
            },
            "total_row_count": 0,
            "total_chunk_count": 0
        });
        let meta: ManifestMetadata =
            serde_json::from_value(json).expect("should deserialize ManifestMetadata");
        assert_eq!(meta.total_row_count, 0);
        assert_eq!(meta.total_chunk_count, 0);

        let schema_info = meta.schema.expect("schema should be present");
        assert_eq!(schema_info.column_count, 2);
        assert_eq!(schema_info.columns.len(), 2);
        assert_eq!(schema_info.columns[0].name, "id");
        assert_eq!(schema_info.columns[0].type_name, "Int64");
        assert!(!schema_info.columns[0].nullable);
        assert_eq!(schema_info.columns[1].name, "name");
        assert_eq!(schema_info.columns[1].type_name, "Utf8");
        assert!(schema_info.columns[1].nullable);
    }

    #[test]
    fn test_manifest_metadata_deserialize_without_schema() {
        let json = serde_json::json!({
            "total_row_count": 100,
            "total_chunk_count": 2
        });
        let meta: ManifestMetadata =
            serde_json::from_value(json).expect("should deserialize ManifestMetadata");
        assert_eq!(meta.total_row_count, 100);
        assert_eq!(meta.total_chunk_count, 2);
        assert!(meta.schema.is_none());
        assert!(meta.format.is_none());
    }

    #[test]
    fn test_manifest_metadata_deserialize_full_response() {
        // Simulate the full JSON payload the server returns for a 0-row query.
        let json = serde_json::json!({
            "format": "ARROW_IPC",
            "schema": {
                "column_count": 3,
                "columns": [
                    {"name": "customer_id", "type_name": "Int32", "nullable": false, "position": 0},
                    {"name": "total_sales", "type_name": "Decimal128(18, 2)", "nullable": true, "position": 1},
                    {"name": "last_order", "type_name": "Timestamp(Millisecond, None)", "nullable": true, "position": 2}
                ]
            },
            "total_row_count": 0,
            "total_chunk_count": 0
        });
        let meta: ManifestMetadata =
            serde_json::from_value(json).expect("should deserialize ManifestMetadata");
        let schema = schema_from_manifest(meta.schema.as_ref().expect("schema should be present"));

        assert_eq!(schema.fields().len(), 3);
        assert_eq!(schema.field(0).name(), "customer_id");
        assert_eq!(schema.field(0).data_type(), &DataType::Int32);
        assert!(!schema.field(0).is_nullable());

        assert_eq!(schema.field(1).name(), "total_sales");
        assert_eq!(schema.field(1).data_type(), &DataType::Decimal128(18, 2));
        assert!(schema.field(1).is_nullable());

        assert_eq!(schema.field(2).name(), "last_order");
        assert_eq!(
            schema.field(2).data_type(),
            &DataType::Timestamp(TimeUnit::Millisecond, None)
        );
        assert!(schema.field(2).is_nullable());
    }

    // -----------------------------------------------------------------------
    // QueryResultStream::empty_with_schema
    // -----------------------------------------------------------------------
    #[tokio::test]
    async fn test_empty_with_schema_yields_one_empty_batch() {
        let client = test_http_client("http://unused:9999");
        let schema = Arc::new(Schema::new(vec![
            Field::new("a", DataType::Int32, false),
            Field::new("b", DataType::Utf8, true),
        ]));
        let mut stream = QueryResultStream::empty_with_schema(
            client,
            "test-query-id".to_string(),
            Arc::clone(&schema),
        );

        // First poll: should yield an empty batch with the correct schema.
        let item = stream.next().await;
        assert!(item.is_some(), "stream should yield one item");
        let batch = item.expect("should have item").expect("should be Ok");
        assert_eq!(batch.num_rows(), 0);
        assert_eq!(batch.schema(), schema);
        assert_eq!(batch.num_columns(), 2);
        assert_eq!(batch.schema().field(0).name(), "a");
        assert_eq!(batch.schema().field(1).name(), "b");

        // Second poll: stream should be done.
        let item = stream.next().await;
        assert!(item.is_none(), "stream should be exhausted");
    }

    #[tokio::test]
    async fn test_empty_with_schema_complex_types() {
        let client = test_http_client("http://unused:9999");
        let schema = Arc::new(Schema::new(vec![
            Field::new(
                "ts",
                DataType::Timestamp(TimeUnit::Nanosecond, Some("UTC".into())),
                true,
            ),
            Field::new("amount", DataType::Decimal128(18, 4), false),
            Field::new("payload", DataType::FixedSizeBinary(64), true),
        ]));
        let mut stream = QueryResultStream::empty_with_schema(
            client,
            "q-complex".to_string(),
            Arc::clone(&schema),
        );

        let batch = stream
            .next()
            .await
            .expect("should yield one item")
            .expect("should be Ok");
        assert_eq!(batch.num_rows(), 0);
        assert_eq!(batch.schema(), schema);
        assert!(stream.next().await.is_none());
    }

    #[tokio::test]
    async fn test_empty_with_schema_no_columns() {
        let client = test_http_client("http://unused:9999");
        let schema = Arc::new(Schema::empty());
        let mut stream = QueryResultStream::empty_with_schema(
            client,
            "q-empty-schema".to_string(),
            Arc::clone(&schema),
        );

        let batch = stream
            .next()
            .await
            .expect("should yield one item")
            .expect("should be Ok");
        assert_eq!(batch.num_rows(), 0);
        assert_eq!(batch.num_columns(), 0);
        assert!(stream.next().await.is_none());
    }

    // -----------------------------------------------------------------------
    // End-to-end: manifest JSON → schema → empty RecordBatch
    // -----------------------------------------------------------------------
    #[tokio::test]
    async fn test_manifest_to_empty_batch_end_to_end() {
        // Simulates the full path taken by results_stream when total_rows == 0:
        // 1. Deserialize the manifest JSON
        // 2. Build the Arrow schema via schema_from_manifest
        // 3. Create a QueryResultStream::empty_with_schema
        // 4. Verify the yielded batch has the correct schema and 0 rows
        let json = serde_json::json!({
            "format": "ARROW_IPC",
            "schema": {
                "column_count": 4,
                "columns": [
                    {"name": "order_id", "type_name": "Int64", "nullable": false, "position": 0},
                    {"name": "customer", "type_name": "Utf8", "nullable": true, "position": 1},
                    {"name": "amount", "type_name": "Decimal128(10, 2)", "nullable": true, "position": 2},
                    {"name": "created_at", "type_name": "Timestamp(Microsecond, \"UTC\")", "nullable": false, "position": 3}
                ]
            },
            "total_row_count": 0,
            "total_chunk_count": 0
        });
        let meta: ManifestMetadata = serde_json::from_value(json).expect("should deserialize");
        let schema = schema_from_manifest(meta.schema.as_ref().expect("schema present"));

        let client = test_http_client("http://unused:9999");
        let mut stream =
            QueryResultStream::empty_with_schema(client, "e2e-query".to_string(), schema);

        let batch = stream
            .next()
            .await
            .expect("should yield one item")
            .expect("should be Ok");

        assert_eq!(batch.num_rows(), 0);
        assert_eq!(batch.num_columns(), 4);
        assert_eq!(batch.schema().field(0).name(), "order_id");
        assert_eq!(batch.schema().field(0).data_type(), &DataType::Int64);
        assert!(!batch.schema().field(0).is_nullable());

        assert_eq!(batch.schema().field(1).name(), "customer");
        assert_eq!(batch.schema().field(1).data_type(), &DataType::Utf8);
        assert!(batch.schema().field(1).is_nullable());

        assert_eq!(batch.schema().field(2).name(), "amount");
        assert_eq!(
            batch.schema().field(2).data_type(),
            &DataType::Decimal128(10, 2)
        );

        assert_eq!(batch.schema().field(3).name(), "created_at");
        assert_eq!(
            batch.schema().field(3).data_type(),
            &DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into()))
        );
        assert!(!batch.schema().field(3).is_nullable());

        // Stream exhausted
        assert!(stream.next().await.is_none());
    }

    #[tokio::test]
    async fn test_manifest_to_empty_batch_all_nullable() {
        let json = serde_json::json!({
            "format": "ARROW_IPC",
            "schema": {
                "column_count": 2,
                "columns": [
                    {"name": "x", "type_name": "Float32", "nullable": true, "position": 0},
                    {"name": "y", "type_name": "Float32", "nullable": true, "position": 1}
                ]
            },
            "total_row_count": 0,
            "total_chunk_count": 0
        });
        let meta: ManifestMetadata = serde_json::from_value(json).expect("should deserialize");
        let schema = schema_from_manifest(meta.schema.as_ref().expect("schema present"));

        let client = test_http_client("http://unused:9999");
        let mut stream =
            QueryResultStream::empty_with_schema(client, "all-nullable".to_string(), schema);

        let batch = stream
            .next()
            .await
            .expect("should yield")
            .expect("should be Ok");
        assert_eq!(batch.num_rows(), 0);
        assert!(batch.schema().field(0).is_nullable());
        assert!(batch.schema().field(1).is_nullable());
        assert!(stream.next().await.is_none());
    }

    // -----------------------------------------------------------------------
    // QueryStatus helpers
    // -----------------------------------------------------------------------
    #[test]
    fn test_query_status_is_success() {
        assert!(QueryStatus::Succeeded.is_success());
        assert!(!QueryStatus::Failed.is_success());
        assert!(!QueryStatus::Pending.is_success());
        assert!(!QueryStatus::Running.is_success());
        assert!(!QueryStatus::Cancelled.is_success());
        assert!(!QueryStatus::Closed.is_success());
    }

    #[test]
    fn test_query_status_is_terminal() {
        assert!(QueryStatus::Succeeded.is_terminal());
        assert!(QueryStatus::Failed.is_terminal());
        assert!(QueryStatus::Cancelled.is_terminal());
        assert!(QueryStatus::Closed.is_terminal());
        assert!(!QueryStatus::Pending.is_terminal());
        assert!(!QueryStatus::Running.is_terminal());
    }

    #[test]
    fn test_query_status_is_running() {
        assert!(QueryStatus::Pending.is_running());
        assert!(QueryStatus::Running.is_running());
        assert!(!QueryStatus::Succeeded.is_running());
        assert!(!QueryStatus::Failed.is_running());
    }

    #[test]
    fn test_query_status_display() {
        assert_eq!(QueryStatus::Pending.to_string(), "PENDING");
        assert_eq!(QueryStatus::Running.to_string(), "RUNNING");
        assert_eq!(QueryStatus::Succeeded.to_string(), "SUCCEEDED");
        assert_eq!(QueryStatus::Failed.to_string(), "FAILED");
        assert_eq!(QueryStatus::Cancelled.to_string(), "CANCELLED");
        assert_eq!(QueryStatus::Closed.to_string(), "CLOSED");
    }

    #[test]
    fn test_query_status_serde_roundtrip() {
        let statuses = vec![
            QueryStatus::Pending,
            QueryStatus::Running,
            QueryStatus::Succeeded,
            QueryStatus::Failed,
            QueryStatus::Cancelled,
            QueryStatus::Closed,
        ];
        for status in statuses {
            let json = serde_json::to_string(&status).expect("should serialize");
            let back: QueryStatus = serde_json::from_str(&json).expect("should deserialize");
            assert_eq!(back, status, "roundtrip failed for {status}");
        }
    }

    // -----------------------------------------------------------------------
    // results – a query that will never have results says why
    // -----------------------------------------------------------------------

    async fn results_error_for(body: serde_json::Value) -> QueryError {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/queries/query-1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(&server)
            .await;

        let job = QueryJob::new("query-1".to_string(), test_http_client(&server.uri()));
        let stream_err = job
            .results_stream()
            .await
            .err()
            .expect("results_stream should fail");
        let err = job.results().await.expect_err("results should fail");
        assert_eq!(err.to_string(), stream_err.to_string());
        err
    }

    #[tokio::test]
    async fn test_results_of_a_failed_query_report_the_failure() {
        let err = results_error_for(serde_json::json!({
            "query_id": "query-1",
            "status": "FAILED",
            "error": {"error_code": "EXECUTION_ERROR", "message": "table 'nope' not found"},
        }))
        .await;

        match err {
            QueryError::ExecutionFailed { message } => {
                assert_eq!(message, "table 'nope' not found");
            }
            other => panic!("expected ExecutionFailed, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn test_results_of_a_cancelled_or_closed_query_are_not_pending() {
        let err =
            results_error_for(serde_json::json!({"query_id": "query-1", "status": "CANCELLED"}))
                .await;
        assert!(
            matches!(&err, QueryError::Cancelled { query_id } if query_id == "query-1"),
            "expected Cancelled, got {err:?}"
        );

        let err =
            results_error_for(serde_json::json!({"query_id": "query-1", "status": "CLOSED"})).await;
        assert!(
            matches!(&err, QueryError::Expired { query_id } if query_id == "query-1"),
            "expected Expired, got {err:?}"
        );
    }

    #[tokio::test]
    async fn test_results_of_an_unfinished_query_are_not_ready() {
        for status in ["PENDING", "RUNNING"] {
            let err =
                results_error_for(serde_json::json!({"query_id": "query-1", "status": status}))
                    .await;
            assert!(
                matches!(&err, QueryError::NotReady { query_id } if query_id == "query-1"),
                "expected NotReady for {status}, got {err:?}"
            );
        }
    }

    // -----------------------------------------------------------------------
    // error_body – a body that cannot be read reports why
    // -----------------------------------------------------------------------

    /// Serves one response that declares more body than it sends and then hangs
    /// up, so the client sees the status but fails part-way through the body.
    ///
    /// A mock server cannot produce this: the failure is in the transport, not
    /// in anything the runtime could return.
    fn serve_truncated_error_body() -> String {
        use std::io::{Read, Write};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");

        std::thread::spawn(move || {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            // Drain the request first. Closing a socket that still holds unread
            // inbound data resets the connection on some platforms, which would
            // discard the response below and fail the request before the status
            // is ever seen.
            //
            // Read to the header terminator rather than once: a single read
            // returns one segment's worth, so a request split across segments
            // would leave inbound bytes behind and reintroduce the reset
            // intermittently. The request is a GET, so the terminator is the
            // end of it. A read timeout bounds the loop, so a client that never
            // finishes the request cannot hang this thread.
            let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(10)));
            let mut request = Vec::new();
            let mut buf = [0u8; 4096];
            loop {
                match stream.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        request.extend_from_slice(&buf[..n]);
                        if request.windows(4).any(|w| w == b"\r\n\r\n") {
                            break;
                        }
                    }
                }
            }
            // 64 declared, 5 sent.
            let _ = stream.write_all(
                b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 64\r\n\r\nshort",
            );
            let _ = stream.flush();
        });

        format!("http://{addr}")
    }

    #[tokio::test]
    async fn test_error_body_reports_a_body_it_could_not_read() {
        let client = test_http_client(&serve_truncated_error_body());

        let err = client
            .get_status("query-1")
            .await
            .expect_err("a 500 with a truncated body is an error");

        match err {
            QueryError::HttpRequestFailed {
                status_code,
                response_body,
            } => {
                assert_eq!(status_code, 500);
                // Before, this collapsed to "" and read as if the runtime had
                // returned no explanation at all.
                assert!(
                    response_body.contains("could not be read"),
                    "the read failure should be reported, not discarded: {response_body:?}"
                );
            }
            other => panic!("expected HttpRequestFailed, got {other:?}"),
        }
    }

    // -----------------------------------------------------------------------
    // Result types as the runtime names them
    // (https://docs.rs/arrow-schema/latest/arrow_schema/enum.DataType.html#impl-Display-for-DataType)
    // -----------------------------------------------------------------------
    fn decode(type_name: &str, value: serde_json::Value) -> Result<ArrayRef, QueryError> {
        let schema = schema_from_manifest(&manifest(vec![col("c", type_name, true, 0)]));
        let mut row = serde_json::Map::new();
        row.insert("c".to_string(), value);
        let rows = [serde_json::Value::Object(row)];
        let batches = json_data_array_to_batches(Some(&rows), &schema)?;
        assert_eq!(batches.len(), 1, "{type_name}");
        assert_eq!(batches[0].num_rows(), 1, "{type_name}");
        Ok(Arc::clone(batches[0].column(0)))
    }

    fn epoch_value(column: &ArrayRef) -> i64 {
        let values = arrow::compute::cast(column, &DataType::Int64).expect("cast to Int64");
        values
            .as_any()
            .downcast_ref::<arrow::array::Int64Array>()
            .expect("Int64Array")
            .value(0)
    }

    #[test]
    fn test_timestamp_columns_are_timestamps_not_text() {
        let utc = Some("UTC".into());
        let offset = Some("+05:30".into());
        let named = Some("America/New_York".into());
        for (type_name, text, expected_type, expected_value) in [
            (
                "Timestamp(ns)",
                "2024-01-15T06:00:00",
                DataType::Timestamp(TimeUnit::Nanosecond, None),
                1_705_298_400_000_000_000_i64,
            ),
            (
                "Timestamp(µs)",
                "2024-01-15T06:00:00",
                DataType::Timestamp(TimeUnit::Microsecond, None),
                1_705_298_400_000_000,
            ),
            (
                "Timestamp(ms)",
                "2024-01-15T06:00:00",
                DataType::Timestamp(TimeUnit::Millisecond, None),
                1_705_298_400_000,
            ),
            (
                "Timestamp(s)",
                "2024-01-15T06:00:00",
                DataType::Timestamp(TimeUnit::Second, None),
                1_705_298_400,
            ),
            (
                "Timestamp(ns, \"UTC\")",
                "2024-01-15T06:00:00Z",
                DataType::Timestamp(TimeUnit::Nanosecond, utc),
                1_705_298_400_000_000_000,
            ),
            (
                "Timestamp(ns, \"+05:30\")",
                "2024-01-15T06:00:00+05:30",
                DataType::Timestamp(TimeUnit::Nanosecond, offset),
                1_705_278_600_000_000_000,
            ),
            (
                "Timestamp(ns, \"America/New_York\")",
                "2024-01-15T06:00:00-05:00",
                DataType::Timestamp(TimeUnit::Nanosecond, named),
                1_705_316_400_000_000_000,
            ),
        ] {
            let column = decode(type_name, serde_json::json!(text))
                .unwrap_or_else(|e| panic!("{type_name} should decode: {e}"));
            assert_eq!(column.data_type(), &expected_type, "{type_name}");
            assert_eq!(epoch_value(&column), expected_value, "{type_name}");
        }
    }

    #[test]
    fn test_time_columns_are_times_not_text() {
        for (type_name, expected_type, expected_value) in [
            ("Time32(s)", DataType::Time32(TimeUnit::Second), 21_600_i64),
            (
                "Time32(ms)",
                DataType::Time32(TimeUnit::Millisecond),
                21_600_000,
            ),
            (
                "Time64(µs)",
                DataType::Time64(TimeUnit::Microsecond),
                21_600_000_000,
            ),
            (
                "Time64(ns)",
                DataType::Time64(TimeUnit::Nanosecond),
                21_600_000_000_000,
            ),
        ] {
            let column = decode(type_name, serde_json::json!("06:00:00"))
                .unwrap_or_else(|e| panic!("{type_name} should decode: {e}"));
            assert_eq!(column.data_type(), &expected_type, "{type_name}");
            assert_eq!(epoch_value(&column), expected_value, "{type_name}");
        }
    }

    #[test]
    fn test_nested_columns_decode() {
        for (type_name, value) in [
            ("List(Int64)", serde_json::json!([1, 2])),
            ("LargeList(Int64)", serde_json::json!([1, 2])),
            ("FixedSizeList(2 x Int64)", serde_json::json!([1, 2])),
            (
                "List(Timestamp(ns))",
                serde_json::json!(["2024-01-15T06:00:00"]),
            ),
            (
                "Struct(\"a\": Int64, \"t\": Timestamp(ns))",
                serde_json::json!({"a": 1, "t": "2024-01-15T06:00:00"}),
            ),
            (
                "Map(\"entries\": non-null Struct(\"key\": non-null Utf8, \"value\": Int64), unsorted)",
                serde_json::json!({"a": 1}),
            ),
            (
                "List(Timestamp(ns, \"UTC\"))",
                serde_json::json!(["2024-01-15T06:00:00Z"]),
            ),
        ] {
            let column = decode(type_name, value)
                .unwrap_or_else(|e| panic!("{type_name} should decode: {e}"));
            assert_eq!(
                column.data_type().to_string(),
                type_name,
                "the column has the type the runtime named"
            );
        }
    }

    #[test]
    fn test_list_of_timestamps_holds_the_instant() {
        let column = decode(
            "List(Timestamp(ns, \"UTC\"))",
            serde_json::json!(["2024-01-15T06:00:00Z"]),
        )
        .expect("decode");
        let list = column
            .as_any()
            .downcast_ref::<arrow::array::ListArray>()
            .expect("ListArray");
        assert_eq!(epoch_value(&list.value(0)), 1_705_298_400_000_000_000);
    }

    #[test]
    fn test_durations_and_intervals_are_the_text_the_runtime_sends() {
        for (type_name, text) in [
            ("Duration(ms)", "PT1800S"),
            ("Interval(MonthDayNano)", "1 days"),
            ("Interval(YearMonth)", "1 years 2 mons"),
            ("Interval(DayTime)", "1 days 2.000 secs"),
        ] {
            let column = decode(type_name, serde_json::json!(text))
                .unwrap_or_else(|e| panic!("{type_name} should decode: {e}"));
            assert_eq!(column.data_type(), &DataType::Utf8, "{type_name}");
            let values = column
                .as_any()
                .downcast_ref::<arrow::array::StringArray>()
                .expect("StringArray");
            assert_eq!(values.value(0), text, "{type_name}");
        }
    }

    #[test]
    fn test_a_duration_inside_a_list_or_struct_keeps_the_column_readable() {
        for (type_name, value, expected) in [
            (
                "List(Duration(ms))",
                serde_json::json!(["PT1800S"]),
                "List(Utf8)",
            ),
            (
                "Struct(\"d\": Duration(ms))",
                serde_json::json!({"d": "PT1800S"}),
                "Struct(\"d\": Utf8)",
            ),
            (
                "List(Interval(MonthDayNano))",
                serde_json::json!(["1 days"]),
                "List(Utf8)",
            ),
        ] {
            let column = decode(type_name, value)
                .unwrap_or_else(|e| panic!("{type_name} should decode: {e}"));
            assert_eq!(column.data_type().to_string(), expected, "{type_name}");
        }
    }

    #[test]
    fn test_a_dictionary_column_is_its_value_type() {
        let column = decode("Dictionary(Int32, Utf8)", serde_json::json!("a")).expect("decode");
        assert_eq!(column.data_type(), &DataType::Utf8);
    }

    #[test]
    fn test_a_type_name_nested_too_deeply_is_utf8() {
        let nested = |depth: usize| format!("{}Int64{}", "List(".repeat(depth), ")".repeat(depth));
        assert_eq!(parse_type_name(&nested(20_000)), DataType::Utf8);
        assert_eq!(
            parse_type_name(&nested(MAX_TYPE_NESTING + 1)),
            DataType::Utf8
        );
        assert_eq!(
            parse_type_name(&nested(MAX_TYPE_NESTING)).to_string(),
            nested(MAX_TYPE_NESTING)
        );
    }

    #[test]
    fn test_a_parenthesis_in_a_quoted_name_does_not_hide_nesting() {
        let nested = format!(
            "{}Int64{}",
            "Struct(\")\": ".repeat(20_000),
            ")".repeat(20_000)
        );
        assert_eq!(parse_type_name(&nested), DataType::Utf8);
        let escaped = format!(
            "{}Int64{}",
            "Struct(\"\\\")\": ".repeat(20_000),
            ")".repeat(20_000)
        );
        assert_eq!(parse_type_name(&escaped), DataType::Utf8);
        assert_eq!(
            parse_type_name("Struct(\"a)\": Int64)").to_string(),
            "Struct(\"a)\": Int64)"
        );
    }

    #[test]
    fn test_a_fixed_size_type_too_large_to_allocate_is_utf8() {
        let wide = format!(
            "FixedSizeList(1048576 x Struct({}))",
            (0..1000)
                .map(|i| format!("\"f{i}\": Int64"))
                .collect::<Vec<_>>()
                .join(", ")
        );
        let zero_width = format!(
            "FixedSizeList(1048576 x Struct({}))",
            (0..254)
                .map(|i| format!("\"f{i}\": Struct()"))
                .collect::<Vec<_>>()
                .join(", ")
        );
        for type_name in [
            "FixedSizeList(2147483647 x Int64)",
            "FixedSizeList(70000 x FixedSizeList(70000 x Null))",
            "FixedSizeList(2147483647 x FixedSizeList(2147483647 x Int8))",
            "List(FixedSizeBinary(500000000))",
            "FixedSizeBinary(2147483647)",
            "Struct(\"a\": FixedSizeBinary(1000000), \"b\": FixedSizeBinary(1000000))",
            wide.as_str(),
            "FixedSizeList(2147483647 x Struct())",
            zero_width.as_str(),
            "FixedSizeList(4096 x Struct(\"a\": Struct(), \"b\": FixedSizeBinary(0), \"c\": Struct(), \"d\": Struct(), \"e\": Struct(), \"f\": Struct(), \"g\": Struct(), \"h\": Struct(), \"i\": Struct(), \"j\": Struct(), \"k\": Struct(), \"l\": Struct(), \"m\": Struct(), \"n\": Struct(), \"o\": Struct(), \"p\": Struct()))",
            "FixedSizeList(2147483647 x FixedSizeBinary(0))",
            "FixedSizeList(2147483647 x FixedSizeList(2147483647 x Struct()))",
            "FixedSizeList(1 x List(FixedSizeBinary(2147483647)))",
            "FixedSizeList(1 x List(FixedSizeList(2147483647 x Int64)))",
            "FixedSizeList(1 x Map(\"entries\": non-null Struct(\"key\": non-null Utf8, \"value\": FixedSizeBinary(2147483647)), unsorted))",
        ] {
            let column = decode(type_name, serde_json::Value::Null)
                .unwrap_or_else(|e| panic!("{type_name} should decode: {e}"));
            assert_eq!(column.data_type(), &DataType::Utf8, "{type_name}");
        }
        let column =
            decode("FixedSizeList(1536 x Float32)", serde_json::Value::Null).expect("decode");
        assert_eq!(
            column.data_type().to_string(),
            "FixedSizeList(1536 x Float32)"
        );
    }

    fn decode_rows(type_name: &str, rows: &[serde_json::Value]) -> Result<usize, QueryError> {
        let schema = schema_from_manifest(&manifest(vec![col("c", type_name, true, 0)]));
        let batches = json_data_array_to_batches(Some(rows), &schema)?;
        Ok(batches.iter().map(RecordBatch::num_rows).sum())
    }

    #[test]
    fn test_empty_rows_of_a_fixed_size_column_cannot_allocate_without_bound() {
        let empty = vec![serde_json::json!({}); 4000];
        for type_name in ["FixedSizeList(32768 x Int64)", "FixedSizeBinary(1048576)"] {
            let err = decode_rows(type_name, &empty).expect_err("too large for its body");
            assert!(
                err.to_string().contains("fixed-size columns"),
                "{type_name}: {err}"
            );
        }
        let nulls = serde_json::json!({ "c": vec![serde_json::Value::Null; 4000] });
        let err = decode_rows("List(FixedSizeBinary(1048576))", &[nulls])
            .expect_err("too large for its body");
        assert!(err.to_string().contains("fixed-size columns"), "{err}");
    }

    #[test]
    fn test_fixed_size_columns_with_values_decode() {
        let vector = serde_json::json!({ "c": vec![0.5_f32; 1536] });
        assert_eq!(
            decode_rows("FixedSizeList(1536 x Float32)", &vec![vector; 200]).expect("decode"),
            200
        );
        let empty = vec![serde_json::json!({}); 4000];
        assert_eq!(
            decode_rows("FixedSizeList(1536 x Float32)", &empty).expect("decode"),
            4000
        );
        let ids = serde_json::json!({ "c": [[1, 2, 3], [4, 5, 6]] });
        assert_eq!(
            decode_rows("List(FixedSizeList(3 x Int64))", &vec![ids; 1000]).expect("decode"),
            1000
        );
    }

    #[test]
    fn test_a_run_end_encoded_duration_is_the_text_the_runtime_sends() {
        let column = decode(
            "RunEndEncoded(\"run_ends\": non-null Int32, \"values\": Duration(s))",
            serde_json::json!("PT1S"),
        )
        .expect("decode");
        assert_eq!(column.data_type(), &DataType::Utf8);
    }
}
