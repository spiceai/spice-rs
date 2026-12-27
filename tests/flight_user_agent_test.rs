//! Flight requests identify the SDK to the runtime, as HTTP requests do.

use std::pin::Pin;
use std::sync::{Arc, Mutex};

use arrow::array::{ArrayRef, Int32Array};
use arrow::datatypes::{DataType, Field, Schema};
use arrow::record_batch::RecordBatch;
use arrow_flight::encode::FlightDataEncoderBuilder;
use arrow_flight::flight_service_server::{FlightService, FlightServiceServer};
use arrow_flight::{
    Action, ActionType, Criteria, Empty, FlightData, FlightDescriptor, FlightEndpoint, FlightInfo,
    HandshakeRequest, HandshakeResponse, PollInfo, PutResult, SchemaResult, Ticket,
};
use futures::{Stream, StreamExt, TryStreamExt, stream};
use tonic::transport::server::TcpIncoming;
use tonic::{Request, Response, Status, Streaming};

type Boxed<T> = Pin<Box<dyn Stream<Item = Result<T, Status>> + Send + 'static>>;

/// Answers every query with one row and records the `User-Agent` of each request.
struct RecordingServer {
    user_agents: Arc<Mutex<Vec<Option<String>>>>,
}

impl RecordingServer {
    fn record<T>(&self, request: &Request<T>) {
        let user_agent = request
            .metadata()
            .get("user-agent")
            .map(|value| String::from_utf8_lossy(value.as_bytes()).into_owned());
        self.user_agents
            .lock()
            .expect("user agents")
            .push(user_agent);
    }
}

#[tonic::async_trait]
impl FlightService for RecordingServer {
    type HandshakeStream = Boxed<HandshakeResponse>;
    type ListFlightsStream = Boxed<FlightInfo>;
    type DoGetStream = Boxed<FlightData>;
    type DoPutStream = Boxed<PutResult>;
    type DoActionStream = Boxed<arrow_flight::Result>;
    type ListActionsStream = Boxed<ActionType>;
    type DoExchangeStream = Boxed<FlightData>;

    async fn get_flight_info(
        &self,
        request: Request<FlightDescriptor>,
    ) -> Result<Response<FlightInfo>, Status> {
        self.record(&request);
        let info = FlightInfo::new()
            .with_endpoint(FlightEndpoint::new().with_ticket(Ticket::new("results")));
        Ok(Response::new(info))
    }

    async fn do_get(
        &self,
        request: Request<Ticket>,
    ) -> Result<Response<Self::DoGetStream>, Status> {
        self.record(&request);
        let schema = Arc::new(Schema::new(vec![Field::new(
            "value",
            DataType::Int32,
            false,
        )]));
        let column: ArrayRef = Arc::new(Int32Array::from(vec![1]));
        let batch = RecordBatch::try_new(schema, vec![column]).expect("batch");
        let data = FlightDataEncoderBuilder::new()
            .build(stream::iter([Ok(batch)]))
            .map_err(|error| Status::internal(error.to_string()));
        Ok(Response::new(Box::pin(data)))
    }

    async fn handshake(
        &self,
        _request: Request<Streaming<HandshakeRequest>>,
    ) -> Result<Response<Self::HandshakeStream>, Status> {
        Err(Status::unimplemented("handshake"))
    }

    async fn do_put(
        &self,
        _request: Request<Streaming<FlightData>>,
    ) -> Result<Response<Self::DoPutStream>, Status> {
        Err(Status::unimplemented("do_put"))
    }

    async fn do_action(
        &self,
        _request: Request<Action>,
    ) -> Result<Response<Self::DoActionStream>, Status> {
        Err(Status::unimplemented("do_action"))
    }

    async fn list_flights(
        &self,
        _request: Request<Criteria>,
    ) -> Result<Response<Self::ListFlightsStream>, Status> {
        Err(Status::unimplemented("list_flights"))
    }

    async fn poll_flight_info(
        &self,
        _request: Request<FlightDescriptor>,
    ) -> Result<Response<PollInfo>, Status> {
        Err(Status::unimplemented("poll_flight_info"))
    }

    async fn get_schema(
        &self,
        _request: Request<FlightDescriptor>,
    ) -> Result<Response<SchemaResult>, Status> {
        Err(Status::unimplemented("get_schema"))
    }

    async fn list_actions(
        &self,
        _request: Request<Empty>,
    ) -> Result<Response<Self::ListActionsStream>, Status> {
        Err(Status::unimplemented("list_actions"))
    }

    async fn do_exchange(
        &self,
        _request: Request<Streaming<FlightData>>,
    ) -> Result<Response<Self::DoExchangeStream>, Status> {
        Err(Status::unimplemented("do_exchange"))
    }
}

/// Runs one query and returns the `User-Agent` of each Flight request it made.
async fn user_agents_received(builder: spiceai::ClientBuilder) -> Vec<Option<String>> {
    let user_agents = Arc::new(Mutex::new(Vec::new()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(
        tonic::transport::Server::builder()
            .add_service(FlightServiceServer::new(RecordingServer {
                user_agents: Arc::clone(&user_agents),
            }))
            .serve_with_incoming(TcpIncoming::from(listener)),
    );

    let client = builder
        .flight_url(&format!("http://{addr}"))
        .build()
        .await
        .expect("client should build");
    let mut stream = client.sql("SELECT 1").await.expect("query should succeed");
    let mut rows = 0;
    while let Some(batch) = stream.next().await {
        rows += batch.expect("batch").num_rows();
    }
    assert_eq!(rows, 1);

    user_agents.lock().expect("user agents").clone()
}

fn assert_all_start_with(user_agents: &[Option<String>], expected: &str) {
    assert_eq!(user_agents.len(), 2, "get_flight_info and do_get");
    for user_agent in user_agents {
        let user_agent = user_agent
            .as_deref()
            .expect("the request should carry a User-Agent header");
        assert!(
            user_agent.starts_with(expected),
            "got {user_agent:?}, want it to start with {expected:?}"
        );
    }
}

#[tokio::test]
async fn test_flight_requests_carry_the_custom_user_agent() {
    let user_agents =
        user_agents_received(spiceai::ClientBuilder::new().user_agent("my-app/1.0")).await;

    assert_all_start_with(
        &user_agents,
        &format!("my-app/1.0 spice-rs/{} (", env!("CARGO_PKG_VERSION")),
    );
}

#[tokio::test]
async fn test_flight_requests_survive_a_user_agent_a_header_cannot_carry() {
    let user_agents =
        user_agents_received(spiceai::ClientBuilder::new().user_agent("my-app/1.0\nx: y")).await;

    assert_all_start_with(
        &user_agents,
        &format!("spice-rs/{} (", env!("CARGO_PKG_VERSION")),
    );
}
