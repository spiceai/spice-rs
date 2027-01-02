# Rust Spice SDK

Rust SDK for Spice.ai.

## Installation

Add the SDK:

```bash
cargo add spiceai
```

The SDK requires Rust 1.100.1 or later.

## Usage

### Query a local Spice runtime

Follow the [quickstart guide](https://github.com/spiceai/spiceai?tab=readme-ov-file#%EF%B8%8F-quickstart-local-machine) to install and run Spice locally.

```rust,no_run
use spiceai::{ClientBuilder, StreamExt};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
  let client = ClientBuilder::new().build().await?;

  let mut stream = client
    .sql(
      "SELECT trip_distance, total_amount FROM taxi_trips ORDER BY trip_distance DESC LIMIT 10;",
    )
    .await?;

  while let Some(batch) = stream.next().await {
    println!("rows: {}", batch?.num_rows());
  }

  Ok(())
}
```

### Use Arrow types re-exported by the SDK

The SDK re-exports `arrow` as `spiceai::arrow`, which keeps your Arrow types aligned with the SDK's public API.

```rust,no_run
use spiceai::{arrow::array::Float64Array, ClientBuilder, StreamExt};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
  let client = ClientBuilder::new().build().await?;

  let mut stream = client
    .sql("SELECT trip_distance FROM taxi_trips ORDER BY trip_distance DESC LIMIT 1;")
    .await?;

  if let Some(batch) = stream.next().await {
    let batch = batch?;
    let values = batch
      .column(0)
      .as_any()
      .downcast_ref::<Float64Array>()
      .expect("trip_distance should be Float64");

    println!("longest trip: {}", values.value(0));
  }

  Ok(())
}
```

### Parameterized queries

For common scalar bindings, use `QueryParameters`. For any Arrow data type, wrap a one-element Arrow array with `QueryParameter::array(...)`. For advanced Arrow parameter batches, use `Client::sql_with_params`.

```rust,no_run
use spiceai::{ClientBuilder, QueryParameters, StreamExt};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
  let client = ClientBuilder::new().build().await?;

  let mut stream = client
    .sql_with_bindings(
      "SELECT VendorID, fare_amount FROM taxi_trips WHERE VendorID = $1 AND fare_amount > $2 LIMIT 5;",
      QueryParameters::new().push(1_i32).push(1.0_f64),
    )
    .await?;

  while let Some(batch) = stream.next().await {
    println!("rows: {}", batch?.num_rows());
  }

  Ok(())
}
```

Timestamps, dates, times, and durations bind directly too. A `chrono::DateTime` in any time zone binds as the same UTC instant (`Timestamp(ns, "UTC")`), a `NaiveDateTime` as a timestamp with no time zone, and a `std::time::Duration` or `chrono::TimeDelta` as `Duration(ns)`. Spice compares timestamps in nanoseconds, so a timestamp outside 1677-09-21 to 2262-04-11 (or a duration over about 292 years) is an error from `QueryParameter::try_from`, not a silently wrapped value. A `NaiveTime` binds as `Time64(ns)` through `QueryParameter::try_from`. Arrow has no 61st second, so a chrono leap second (23:59:60.x) is an error from any of these conversions rather than a different time. A `NaiveDate` always fits and uses `push` directly. `spiceai::chrono` re-exports the `chrono` version these conversions are written against.

```rust,no_run
use std::time::Duration;

use spiceai::chrono::{NaiveDate, TimeZone, Utc};
use spiceai::{ClientBuilder, QueryParameter, QueryParameters, StreamExt};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
  let client = ClientBuilder::new().build().await?;

  let since = Utc
    .with_ymd_and_hms(2024, 1, 31, 0, 0, 0)
    .single()
    .expect("2024-01-31T00:00:00Z is an unambiguous UTC instant");
  let mut stream = client
    .sql_with_bindings(
      "SELECT COUNT(*) FROM taxi_trips \
       WHERE tpep_pickup_datetime >= $1 \
       AND tpep_dropoff_datetime - tpep_pickup_datetime > $2 \
       AND CAST(tpep_pickup_datetime AS DATE) <> $3;",
      QueryParameters::new()
        .push(QueryParameter::try_from(since)?)
        .push(QueryParameter::try_from(Duration::from_secs(30 * 60))?)
        .push(NaiveDate::from_ymd_opt(2024, 2, 14).expect("2024-02-14 is a valid date")),
    )
    .await?;

  while let Some(batch) = stream.next().await {
    println!("rows: {}", batch?.num_rows());
  }

  Ok(())
}
```

`query_with_bindings` sends its bindings to `/v1/queries` as JSON scalars, which have no encoding for these types, so it rejects them with an error naming the type; bind them through `sql_with_bindings`. It also rejects a `u64` above `i64::MAX`, which the runtime would bind as an approximate `Float64`.

### Connect to Spice.ai Cloud

```rust,no_run
use spiceai::ClientBuilder;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
  let client = ClientBuilder::new()
    .api_key("API_KEY")
    .use_spiceai_cloud()
    .build()
    .await?;

  let _ = client;
  Ok(())
}
```

The client authenticates once. The runtime answers the first query's handshake with a session, and every later query, parameterized queries included, is sent under that session rather than paying a handshake of its own. When the runtime no longer recognises the session, after an hour of inactivity or a restart, the next query renews it and proceeds; a credential the runtime refuses outright is reported, not retried.

### Async query jobs and dataset refresh

Async query management and dataset refresh use the Spice HTTP API. The client pairs it with the Flight endpoint for the two endpoints it knows — the local runtime and Spice Cloud — so neither needs extra configuration. Any other Flight endpoint has no known HTTP counterpart, so a self-hosted runtime still needs `http_url()`, which also overrides the paired default.

```rust,no_run
use spiceai::{ClientBuilder, DatasetRefreshMode, DatasetRefreshRequest};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
  let client = ClientBuilder::new()
    .build()
    .await?;

  let job = client.query("SELECT * FROM large_table").await?;
  println!("query status: {}", job.status().await?);

  let response = client
    .refresh_dataset_with_options(
      "taxi_trips",
      DatasetRefreshRequest::new().with_refresh_mode(DatasetRefreshMode::Full),
    )
    .await?;

  println!("{}", response.message);
  Ok(())
}
```

`results()` returns each column with the Arrow type the runtime reports for it, including timestamp, time, list, struct and map columns. A duration or an interval column holds the text the runtime sends for it (`PT1800S`, `1 days`) as `Utf8`.

Async queries also accept positional bindings (`$1`, `$2`, ...) and submit options. Use `query_with_bindings` for the common parameterized case, or `query_with_options` to also set an execution `timeout_seconds` or a `maximum_size` cap on the materialized result.

```rust,no_run
use spiceai::{ClientBuilder, QueryParameters, QuerySubmitOptions};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
  let client = ClientBuilder::new()
    .build()
    .await?;

  let job = client
    .query_with_options(
      "SELECT * FROM large_table WHERE status = $1 AND created_at > $2",
      QuerySubmitOptions::new()
        .bindings(QueryParameters::new().push("active").push("2025-01-01"))
        .timeout_seconds(300)
        .maximum_size(100_000_000),
    )
    .await?;

  let result = job.wait().await?;
  println!("completed with {} rows", result.total_rows);
  Ok(())
}
```

### List and cancel running queries

`active_queries()` reports the synchronous queries currently running in the caller's scope — the ones started by `sql()`, Flight SQL, `/v1/sql`, NSQL, and search — and `cancel_active_query()` stops one by id.

The runtime does not hand a query's id back to the client that submitted it, so the two are used together: list to find the query, then cancel it.

Two boundaries apply, and a query is reachable only inside both.

**One runtime instance.** The runtime tracks active synchronous queries in memory, per instance, and these endpoints report only what the instance answering them knows. A `Client`'s HTTP endpoint is paired with its Flight endpoint but resolves separately, so behind a load balancer the query submitted over Flight may be running on a different instance than the one answering here — it will not be listed, and its id reports as not found. Point `http_url()` at the instance running the query.

**One authenticated principal**, not a `Client` instance. The principal is whatever credential the runtime authenticates — an API key or a client certificate — so every client presenting the same credential lists and cancels the same queries. Only requests for which the runtime establishes no principal at all share the `public` scope. A query outside the caller's scope is reported as if it did not exist.

> **Runtime version.** Principal scoping on these two endpoints landed in [spiceai/spiceai#12841](https://github.com/spiceai/spiceai/pull/12841) and is in no runtime release up to and including `v2.1.5`. Against an earlier runtime both calls operate on every active query the instance holds, for any caller with write access. Check your runtime version before relying on the scope described above.

```rust,no_run
use spiceai::ClientBuilder;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
  let client = ClientBuilder::new()
    .build()
    .await?;

  let active = client.active_queries().await?;
  println!("{} queries running", active.total_count);

  for query in &active.queries {
    println!("{} [{}] {}", query.query_id, query.protocol, query.sql_preview);
  }

  if let Some(query) = active.queries.first() {
    let cancelled = client.cancel_active_query(&query.query_id).await?;
    println!("{} is now {}", cancelled.query_id, cancelled.status);
  }

  Ok(())
}
```

To cancel an *async query job* instead, use `cancel_query()` — see [Async query jobs](#async-query-jobs-and-dataset-refresh) above.

### Search

`search` finds documents similar to a piece of text using the runtime's `/v1/search` endpoint. It runs against datasets that have an embedding column and a loaded embedding model — see [Search & Retrieval](https://docs.spice.ai/features/search-and-retrieval) for how to configure them. Like dataset refresh, it uses the HTTP API, which the client addresses alongside the Flight endpoint.

```rust,no_run
use spiceai::{ClientBuilder, SearchRequest};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
  let client = ClientBuilder::new()
    .build()
    .await?;

  let response = client
    .search(
      SearchRequest::new("tokyo plane tickets")
        .with_datasets(["app_messages"])
        .with_limit(3)
        .with_additional_columns(["timestamp"]),
    )
    .await?;

  println!("{} matches in {}ms", response.len(), response.duration_ms);
  for m in response {
    println!("{} {} {:?}", m.score, m.dataset, m.matches);
  }
  Ok(())
}
```

`with_keywords([...])` keeps only rows whose searched column contains every keyword (a case-insensitive `ILIKE '%keyword%'` match, so `%` and `_` in a keyword act as SQL wildcards). It filters candidates before ranking and adds no scoring signal of its own, so a row missing a keyword is dropped however similar it is. `with_where("user_id = 42")` filters candidate rows with a SQL predicate.

Each `SearchMatch` carries `dataset`, `score` (higher is more similar), `matches` (matched values keyed by source column — a list per column, since one column can contribute several chunks to a match), `primary_key`, `data`, and `metadata`.

### Text-to-SQL (NSQL)

`nsql()` answers a question in natural language: the configured LLM generates SQL, the
runtime runs it read-only, and both the rows and the generated query come back. It needs
an LLM model in the Spicepod — see [Text to SQL](https://docs.spice.ai/features/text-to-sql)
for how to configure one.

```rust,no_run
use spiceai::{ClientBuilder, NsqlRequest};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
  let client = ClientBuilder::new()
    .build()
    .await?;

  let response = client
    .nsql(NsqlRequest::new("top 5 customers by revenue").with_datasets(["sales"]))
    .await?;

  println!("generated SQL: {}", response.sql);
  for row in response {
    println!("{row:?}");
  }

  Ok(())
}
```

`NsqlRequest` takes the question plus `with_model()` (needed only when the Spicepod
configures more than one compatible model), `with_datasets()` (a hint about what to
sample for the model's context — it does not restrict which tables the generated query
may reference), `with_sample_data()` (off unless set; `false` is always sent, so
runtimes before v2.0.0, which sample when the field is absent, do not sample either),
and `with_prompt_cache_key()`.

Rows in `data` are decoded from JSON, so they carry JSON's types rather than the Arrow
types named in `schema`. When Arrow types matter, generate the query and run it yourself
— which is also how to inspect or edit a generated query before it runs:

```rust,no_run
use spiceai::{ClientBuilder, NsqlRequest, StreamExt};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
  let client = ClientBuilder::new()
    .build()
    .await?;

  let sql = client
    .nsql_generate_sql(NsqlRequest::new("top 5 customers by revenue"))
    .await?;
  println!("{sql}");

  let mut stream = client.sql(&sql).await?;
  while let Some(batch) = stream.next().await {
    println!("rows: {}", batch?.num_rows());
  }

  Ok(())
}
```

#### Inspecting the model's context

`nsql_context()` returns the markdown block `nsql()` sends the model: the in-scope
datasets and their schemas, the SQL functions available, and optionally sample rows.
Use it to see why a generated query was wrong, or to reuse the runtime's schema
context in a prompt of your own.

```rust,no_run
use spiceai::{ClientBuilder, NsqlContextRequest};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
  let client = ClientBuilder::new()
    .build()
    .await?;

  let context = client
    .nsql_context(
      NsqlContextRequest::new()
        .with_datasets(["sales.orders"])
        .with_sampling(true),
    )
    .await?;
  println!("{context}");

  Ok(())
}
```

Every option is optional — a default `NsqlContextRequest` asks for the context the
runtime would build for all datasets its NSQL model can see. `with_sampling_limit()`
and `with_examples_limit()` cap rows per dataset, up to `NSQL_CONTEXT_MAX_LIMIT`.

### Runtime health and status

`is_ready()` is a single boolean for the whole runtime. When you need to know *which*
component is not ready, `runtime_status()` reports each connection separately. Both use
the HTTP API.

```rust,no_run
use spiceai::ClientBuilder;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
  let client = ClientBuilder::new()
    .build()
    .await?;

  if !client.is_ready().await? {
    println!("runtime is not ready yet");
  }

  for component in client.runtime_status().await? {
    println!("{} ({}): {}", component.name, component.endpoint, component.status);
  }
  // http (127.0.0.1:8090): Ready
  // flight (127.0.0.1:50051): Ready
  // metrics (N/A): Disabled
  // opentelemetry (127.0.0.1:50051): Ready

  Ok(())
}
```

Each `ConnectionDetails` carries the component `name` (`http`, `flight`, `metrics` or
`opentelemetry`), its `endpoint`, and its `status` — a `ComponentStatus` of `Initializing`,
`Ready`, `Disabled`, `Error`, `Refreshing`, `ShuttingDown` or `NotLoaded`. A status a
future runtime adds deserializes into `ComponentStatus::Other` rather than failing.

### Flight message size limit

The client accepts Flight messages of up to 100 MiB (`spiceai::DEFAULT_MAX_DECODING_MESSAGE_SIZE`),
the same limit the runtime applies to messages it receives. gRPC's own default is 4 MiB,
which a result batch with many wide rows can exceed. A query whose result arrives in a
larger message fails with `decoded message length too large`. `max_decoding_message_size()`
raises or lowers the limit:

```rust,no_run
use spiceai::ClientBuilder;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
  let client = ClientBuilder::new()
    .max_decoding_message_size(256 * 1024 * 1024)
    .build()
    .await?;
  let _ = client;
  Ok(())
}
```

### Bypass the results cache

`cache_control()` sets the `Cache-Control` header the client sends on every request,
over Flight and over the HTTP API alike. `"no-cache"` makes the runtime answer fresh
instead of from its results cache — for SQL over Flight, and for `search()` over HTTP.

```rust,no_run
use spiceai::{ClientBuilder, SearchRequest, StreamExt};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
  let client = ClientBuilder::new()
    .cache_control("no-cache")
    .build()
    .await?;

  // Both requests skip the cache: the SQL over Flight, the search over HTTP.
  let mut stream = client.sql("SELECT count(*) FROM taxi_trips").await?;
  while let Some(batch) = stream.next().await {
    println!("rows: {}", batch?.num_rows());
  }

  let results = client
    .search(SearchRequest::new("airport pickups").with_datasets(["taxi_trips"]))
    .await?;
  println!("{} fresh matches", results.len());

  Ok(())
}
```

## Documentation

Check out our [Documentation](https://docs.spice.ai/sdks/rust-sdk) to learn more about how to use the Rust SDK.
