use crate::config::GenericError;
use base64::{Engine as _, engine::general_purpose};
use std::io::Write;
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::Once;
use std::time::Duration;

use tonic::transport::channel::{ClientTlsConfig, Endpoint};
use tonic::transport::{Channel, Identity};

static INIT: Once = Once::new();

/// How often to send an HTTP/2 PING on a Flight connection.
///
/// `PrivateLink` and NLB flows are documented to drop after 350 seconds idle, and nothing
/// else on the Flight path writes to an idle connection, so the interval has to leave
/// room for several probes inside that window.
const KEEP_ALIVE_INTERVAL: Duration = Duration::from_secs(60);

/// How long a PING may go unacknowledged before the connection is treated as dead.
const KEEP_ALIVE_TIMEOUT: Duration = Duration::from_secs(20);

/// How long a TCP connection may take to open, and then how long its TLS handshake may take.
///
/// tonic sets no limit, so a connection to an address that no longer answers waits until
/// the operating system gives up, about two minutes on Linux, and every query on the
/// channel waits with it. The addresses a host name resolves to share the TCP limit, so it
/// has to leave each of them time to send a lost packet again.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

pub fn system_tls_certificate() -> Result<tonic::transport::Certificate, GenericError> {
    // Load root certificates found in the platform's native certificate store.
    // Use the same pem format as spiceai cloud connector: https://github.com/spiceai/spiceai/blob/571007c4be89a2a9892e3bd0eb43f8bd28464a69/crates/flight_client/src/tls.rs#L47
    let cert_result = rustls_native_certs::load_native_certs();

    let mut pem = Vec::new();
    for cert in cert_result.certs {
        pem.write_all(b"-----BEGIN CERTIFICATE-----\n")?;
        pem.write_all(general_purpose::STANDARD.encode(cert.as_ref()).as_bytes())?;
        pem.write_all(b"\n-----END CERTIFICATE-----\n")?;
    }

    Ok(tonic::transport::Certificate::from_pem(pem))
}

/// Builder for creating TLS-enabled Flight channels.
///
/// # Examples
///
/// ```no_run
/// # async fn example() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
/// use spiceai::tls::FlightChannelBuilder;
///
/// // Basic TLS (system roots)
/// let channel = FlightChannelBuilder::new("https://flight.spiceai.io")
///     .build()
///     .await?;
///
/// // With mTLS client certificate
/// let channel = FlightChannelBuilder::new("https://localhost:50051")
///     .with_client_certificate("client.crt", "client.key")
///     .build()
///     .await?;
/// # Ok(())
/// # }
/// ```
pub struct FlightChannelBuilder {
    url: String,
    client_cert_path: Option<PathBuf>,
    client_key_path: Option<PathBuf>,
    ca_cert_path: Option<PathBuf>,
}

impl FlightChannelBuilder {
    /// Creates a new builder for the given endpoint URL.
    #[must_use]
    pub fn new(url: &str) -> Self {
        Self {
            url: url.to_string(),
            client_cert_path: None,
            client_key_path: None,
            ca_cert_path: None,
        }
    }

    /// Sets a custom CA certificate file for server verification.
    ///
    /// When set, this CA is used instead of the system certificate store.
    #[must_use]
    pub fn with_ca_certificate(mut self, ca_path: impl Into<PathBuf>) -> Self {
        self.ca_cert_path = Some(ca_path.into());
        self
    }

    /// Sets the client certificate and key files for mutual TLS.
    ///
    /// Both files must be PEM-encoded. The certificate is presented to
    /// the server during the TLS handshake.
    #[must_use]
    pub fn with_client_certificate(
        mut self,
        cert_path: impl Into<PathBuf>,
        key_path: impl Into<PathBuf>,
    ) -> Self {
        self.client_cert_path = Some(cert_path.into());
        self.client_key_path = Some(key_path.into());
        self
    }

    /// Builds the Flight channel.
    ///
    /// The channel connects lazily: no connection is opened here, only on the
    /// first RPC. This lets an HTTP-only client be built without a reachable
    /// Flight endpoint.
    ///
    /// # Errors
    ///
    /// Returns an error if the endpoint URL is invalid, the TLS configuration
    /// is invalid, or the certificate files cannot be read.
    pub async fn build(self) -> Result<Channel, GenericError> {
        let mut endpoint = Endpoint::from_str(&self.url)?;

        // tonic sends no HTTP/2 PINGs by default, so a Flight connection is silent
        // between queries and an idle network flow in front of it can be reaped.
        // `keep_alive_while_idle` is the part that matters: without it tonic only pings
        // while an RPC is in flight, which is exactly when the flow is not idle.
        endpoint = endpoint
            .connect_timeout(CONNECT_TIMEOUT)
            .http2_keep_alive_interval(KEEP_ALIVE_INTERVAL)
            .keep_alive_timeout(KEEP_ALIVE_TIMEOUT)
            .keep_alive_while_idle(true);

        if self.url.starts_with("https://") {
            let cert = if let Some(ca_path) = &self.ca_cert_path {
                let ca_pem = tokio::fs::read(ca_path).await?;
                tonic::transport::Certificate::from_pem(ca_pem)
            } else {
                system_tls_certificate()?
            };
            let domain = self.url.trim_start_matches("https://");
            let domain = domain.split(':').next().unwrap_or(domain);
            let mut tls_config = ClientTlsConfig::new()
                .ca_certificate(cert)
                .domain_name(domain)
                .timeout(CONNECT_TIMEOUT);

            if let (Some(cert_path), Some(key_path)) =
                (&self.client_cert_path, &self.client_key_path)
            {
                let cert_pem = tokio::fs::read(cert_path).await?;
                let key_pem = tokio::fs::read(key_path).await?;
                tls_config = tls_config.identity(Identity::from_pem(cert_pem, key_pem));
            }

            endpoint = endpoint.tls_config(tls_config)?;
        }

        Ok(endpoint.connect_lazy())
    }
}

/// Creates a new TLS-enabled Flight channel.
///
/// Equivalent to `FlightChannelBuilder::new(url).build()`.
pub async fn new_tls_flight_channel(url: &str) -> Result<Channel, GenericError> {
    FlightChannelBuilder::new(url).build().await
}

pub(crate) fn ensure_crypto_provider() {
    // Install the default AWS LC RS crypto provider for rusttls
    // Use the same provider as spiceai: https://github.com/spiceai/spiceai/blob/571007c4be89a2a9892e3bd0eb43f8bd28464a69/bin/spiced/src/main.rs#L74
    INIT.call_once(|| {
        if rustls::crypto::CryptoProvider::get_default().is_none() {
            let _ = rustls::crypto::CryptoProvider::install_default(
                rustls::crypto::aws_lc_rs::default_provider(),
            );
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use arrow_flight::{Empty, flight_service_client::FlightServiceClient};

    /// AWS documents this idle timeout for `PrivateLink` and NLB flows. A flow that goes
    /// quiet for longer is removed, and the next packet written to it draws a reset.
    const IDLE_FLOW_TIMEOUT: Duration = Duration::from_secs(350);

    #[test]
    fn test_keep_alive_probes_well_inside_the_idle_flow_timeout() {
        assert!(
            KEEP_ALIVE_INTERVAL + KEEP_ALIVE_TIMEOUT < IDLE_FLOW_TIMEOUT,
            "a keepalive probe must resolve before an idle flow is reaped"
        );
        assert!(
            KEEP_ALIVE_INTERVAL * 3 < IDLE_FLOW_TIMEOUT,
            "several probes must fit in one idle window, so a single lost PING does not \
             leave the flow silent long enough to be reaped"
        );
        assert!(
            KEEP_ALIVE_TIMEOUT < KEEP_ALIVE_INTERVAL,
            "a PING must be declared lost before the next one is due"
        );
    }

    /// Sends one request that nothing answers, and checks that it fails at the limit.
    async fn assert_fails_at_the_connect_timeout(url: String, waiting: impl Future<Output = ()>) {
        let channel = new_tls_flight_channel(&url).await.expect("a lazy channel");
        let started = tokio::time::Instant::now();
        let request = tokio::spawn(async move {
            FlightServiceClient::new(channel)
                .list_actions(Empty {})
                .await
        });
        tokio::time::timeout(CONNECT_TIMEOUT, waiting)
            .await
            .expect("the client should get that far");

        // From here the clock jumps to the next timer whenever the test only waits.
        tokio::time::pause();
        tokio::time::timeout(CONNECT_TIMEOUT + Duration::from_secs(1), request)
            .await
            .expect("the request should fail when the connect timeout ends, not wait on")
            .expect("the request should not panic")
            .expect_err("nothing answers the request");
        let elapsed = started.elapsed();
        assert!(elapsed >= CONNECT_TIMEOUT, "failed after {elapsed:?}");
    }

    // Linux drops a new connection while the listener's queue is full, so the client sees
    // what it sees from an address that no longer answers. Other systems refuse it or take it.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn test_a_tcp_connection_nobody_answers_fails_at_the_connect_timeout() {
        let socket = tokio::net::TcpSocket::new_v4().expect("a socket");
        socket
            .bind("127.0.0.1:0".parse().expect("a local address"))
            .expect("bind a local port");
        let listener = socket.listen(0).expect("listen");
        let address = listener.local_addr().expect("the listener's address");
        let _queued = std::net::TcpStream::connect(address).expect("fill the queue");

        assert_fails_at_the_connect_timeout(format!("http://{address}"), async {}).await;
    }

    #[tokio::test]
    async fn test_a_tls_handshake_nobody_answers_fails_at_the_connect_timeout() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind a local port");
        let address = listener.local_addr().expect("the listener's address");

        let mut connection = None;
        let handshake_started = async {
            let (stream, _) = listener.accept().await.expect("accept the connection");
            stream
                .peek(&mut [0])
                .await
                .expect("the client's first byte");
            connection = Some(stream);
        };
        assert_fails_at_the_connect_timeout(format!("https://{address}"), handshake_started).await;
    }

    #[test]
    fn test_system_tls_certificate_loads() {
        let result = system_tls_certificate();
        assert!(result.is_ok(), "should load system TLS certificates");
    }

    #[test]
    fn test_ensure_crypto_provider_does_not_panic() {
        // Should be safe to call multiple times
        ensure_crypto_provider();
        ensure_crypto_provider();
        ensure_crypto_provider();
    }

    #[tokio::test]
    async fn test_new_tls_flight_channel_http() {
        // A valid HTTP endpoint builds a lazy channel without connecting.
        let result = new_tls_flight_channel("http://localhost:12345").await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_new_tls_flight_channel_https_invalid_host() {
        // A syntactically valid HTTPS endpoint builds a lazy channel; the host
        // is only resolved on the first RPC.
        let result = new_tls_flight_channel("https://invalid.nonexistent.host:443").await;
        assert!(result.is_ok());
    }

    #[test]
    fn test_endpoint_parsing_valid_https() {
        let endpoint = Endpoint::from_str("https://flight.spiceai.io");
        assert!(endpoint.is_ok());
    }

    #[test]
    fn test_endpoint_parsing_valid_http() {
        let endpoint = Endpoint::from_str("http://localhost:50051");
        assert!(endpoint.is_ok());
    }

    #[tokio::test]
    async fn test_new_tls_flight_channel_empty_url() {
        let result = new_tls_flight_channel("").await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_new_tls_flight_channel_unreachable_port() {
        // Builds a lazy channel; an unreachable port only fails on the first RPC.
        let result = new_tls_flight_channel("http://127.0.0.1:1").await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_new_tls_flight_channel_missing_scheme() {
        // The authority parses, so a lazy channel is built; any scheme/connection
        // problem surfaces on the first RPC rather than at build time.
        let result = new_tls_flight_channel("example.com:443").await;
        assert!(result.is_ok());
    }

    #[test]
    fn test_endpoint_parsing_with_path() {
        let endpoint = Endpoint::from_str("https://flight.spiceai.io/path");
        assert!(endpoint.is_ok());
    }

    #[test]
    fn test_endpoint_parsing_with_port() {
        let endpoint = Endpoint::from_str("https://flight.spiceai.io:443");
        assert!(endpoint.is_ok());
    }

    #[test]
    fn test_endpoint_parsing_localhost_ipv4() {
        let endpoint = Endpoint::from_str("http://127.0.0.1:50051");
        assert!(endpoint.is_ok());
    }

    #[test]
    fn test_endpoint_parsing_localhost_ipv6() {
        let endpoint = Endpoint::from_str("http://[::1]:50051");
        assert!(endpoint.is_ok());
    }

    #[test]
    fn test_system_tls_certificate_pem_format() {
        let result = system_tls_certificate();
        assert!(
            result.is_ok(),
            "should load system TLS certificates in PEM format"
        );
    }

    #[test]
    fn test_crypto_provider_is_installed_after_ensure() {
        ensure_crypto_provider();
        assert!(rustls::crypto::CryptoProvider::get_default().is_some());
    }

    #[test]
    fn test_flight_channel_builder_new() {
        let builder = FlightChannelBuilder::new("https://localhost:50051");
        assert_eq!(builder.url, "https://localhost:50051");
        assert!(builder.client_cert_path.is_none());
        assert!(builder.client_key_path.is_none());
    }

    #[test]
    fn test_flight_channel_builder_with_client_certificate() {
        let builder = FlightChannelBuilder::new("https://localhost:50051")
            .with_client_certificate("client.crt", "client.key");
        assert_eq!(
            builder.client_cert_path.as_deref(),
            Some(std::path::Path::new("client.crt"))
        );
        assert_eq!(
            builder.client_key_path.as_deref(),
            Some(std::path::Path::new("client.key"))
        );
    }
}
