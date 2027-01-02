use crate::config::GenericError;
use base64::{Engine as _, engine::general_purpose};
use std::io::Write;
use std::path::PathBuf;
use std::sync::Once;
use std::time::Duration;

use tonic::codegen::http::uri::{Scheme, Uri};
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

/// Returns the root certificates in the platform's native store as one PEM bundle.
///
/// Certificates the store cannot load are skipped.
///
/// # Errors
///
/// Returns an error only if writing the bundle to memory fails, which does not happen in
/// practice.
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
    /// Creates a new builder for the given endpoint URL. White space around the URL is
    /// ignored.
    #[must_use]
    pub fn new(url: &str) -> Self {
        Self {
            url: url.trim().to_string(),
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
    /// The URL scheme decides the transport and is matched case-insensitively:
    ///
    /// - `https://`, `grpc+tls://` and `grpcs://` connect over TLS, honoring the CA
    ///   certificate and the mTLS client certificate configured on this builder.
    /// - `http://`, `grpc://` and `grpc+tcp://` connect without encryption.
    /// - `unix:///path/to/socket` (or `unix:/path/to/socket`) connects to a local Unix
    ///   domain socket, without TLS.
    ///
    /// Any other scheme, or a URL without one, is rejected here, before anything is
    /// dialed or any credential is sent.
    ///
    /// # Errors
    ///
    /// Returns an error if the endpoint URL is invalid or has a missing or unsupported
    /// scheme, the TLS configuration is invalid, or the certificate files cannot be read.
    pub async fn build(self) -> Result<Channel, GenericError> {
        Ok(self.build_endpoint().await?.connect_lazy())
    }

    /// Resolves the URL and applies the transport settings, short of creating the channel.
    ///
    /// The client builder reads the resolved endpoint to pair a Flight URL with its HTTP
    /// URL, so every spelling of a scheme pairs the same way.
    pub(crate) async fn build_endpoint(self) -> Result<Endpoint, GenericError> {
        // tonic sends no HTTP/2 PINGs by default, so a Flight connection is silent
        // between queries and an idle network flow in front of it can be reaped.
        // `keep_alive_while_idle` is the part that matters: without it tonic only pings
        // while an RPC is in flight, which is exactly when the flow is not idle.
        let mut endpoint = flight_endpoint(&self.url)?
            .connect_timeout(CONNECT_TIMEOUT)
            .http2_keep_alive_interval(KEEP_ALIVE_INTERVAL)
            .keep_alive_timeout(KEEP_ALIVE_TIMEOUT)
            .keep_alive_while_idle(true);

        // tonic wraps a connection in TLS exactly when the endpoint's scheme is `https`,
        // so that scheme, and nothing else, decides whether TLS is configured here.
        if endpoint.uri().scheme() == Some(&Scheme::HTTPS) {
            let roots = if let Some(ca_path) = &self.ca_cert_path {
                tonic::transport::Certificate::from_pem(tokio::fs::read(ca_path).await?)
            } else {
                // Reading the platform's certificate store blocks, so it runs off the
                // async runtime.
                tokio::task::spawn_blocking(system_tls_certificate).await??
            };
            // tonic verifies the server against the endpoint's host, which is also the
            // SNI name: no port or userinfo, and an IPv6 literal without its brackets.
            let mut tls_config = ClientTlsConfig::new()
                .ca_certificate(roots)
                .timeout(CONNECT_TIMEOUT);
            if let (Some(cert_path), Some(key_path)) =
                (&self.client_cert_path, &self.client_key_path)
            {
                let cert_pem = tokio::fs::read(cert_path).await?;
                let key_pem = tokio::fs::read(key_path).await?;
                tls_config = tls_config.identity(Identity::from_pem(cert_pem, key_pem));
            }
            endpoint = endpoint.tls_config(tls_config)?;
        } else if self.ca_cert_path.is_some() || self.client_cert_path.is_some() {
            tracing::warn!(
                "A TLS CA or client certificate is configured, but {} does not use TLS, so \
                 the Flight connection will not be encrypted. Use https:// or grpc+tls:// to \
                 connect over TLS.",
                describe_url("the Flight URL", &self.url)
            );
        }

        Ok(endpoint)
    }
}

/// The Flight URL forms an error message suggests.
const FLIGHT_URL_SCHEMES: &str = "use https://, grpc+tls:// or grpcs:// for TLS, http://, \
                                  grpc:// or grpc+tcp:// for an unencrypted connection, or \
                                  unix:// for a local Unix domain socket";

/// Resolves a Flight URL to the endpoint tonic dials.
///
/// tonic only encrypts a connection whose URI scheme is literally `https`; any other
/// scheme it accepts, such as `grpc+tls`, is dialed in cleartext. So the scheme of every
/// network URL is rewritten here to `https` or `http`, and the scheme a caller wrote is
/// what decides the transport. Schemes match case-insensitively. A `unix:` URL goes to
/// tonic's Unix domain socket connector. A missing or unknown scheme is an error.
pub(crate) fn flight_endpoint(url: &str) -> Result<Endpoint, GenericError> {
    let rejected = |problem: &str| -> GenericError {
        format!(
            "{} {problem}; {FLIGHT_URL_SCHEMES}",
            describe_url("Flight URL", url)
        )
        .into()
    };

    if let Some(rest) = url
        .get(..5)
        .filter(|prefix| prefix.eq_ignore_ascii_case("unix:"))
        .and_then(|_| url.get(5..))
    {
        let path = rest.strip_prefix("//").unwrap_or(rest);
        if path.is_empty() {
            return Err(rejected("has no socket path"));
        }
        // tonic only recognizes the lowercase prefix.
        return Endpoint::from_shared(format!("unix:{path}"))
            .map_err(|e| rejected(&format!("is not a valid URL ({e})")));
    }

    let uri: Uri = url
        .parse()
        .map_err(|e| rejected(&format!("is not a valid URL ({e})")))?;
    let scheme = match uri.scheme_str().map(str::to_ascii_lowercase).as_deref() {
        Some("https" | "grpc+tls" | "grpcs") => Scheme::HTTPS,
        Some("http" | "grpc" | "grpc+tcp") => Scheme::HTTP,
        Some(_) => return Err(rejected("has an unsupported scheme")),
        None => return Err(rejected("has no scheme")),
    };
    let mut parts = uri.into_parts();
    parts.scheme = Some(scheme);
    let uri = Uri::from_parts(parts).map_err(|e| rejected(&format!("is not a valid URL ({e})")))?;
    Ok(Endpoint::from(uri))
}

/// Names a URL in an error or log message by its scheme, host and port alone, as in
/// ``Flight URL `https://flight.spiceai.io:443` ``.
///
/// Errors are often logged, and any other part of a URL can carry a credential:
/// userinfo, a path, a query string, or text a caller meant as something else that a
/// parser reads as a scheme. A URL that does not parse, or has no host, is not shown.
pub(crate) fn describe_url(kind: &str, url: &str) -> String {
    let Ok(uri) = url.parse::<Uri>() else {
        return kind.to_string();
    };
    let Some(host) = uri.host() else {
        return kind.to_string();
    };
    let scheme = uri
        .scheme_str()
        .map_or_else(String::new, |scheme| format!("{scheme}://"));
    let port = uri
        .port_u16()
        .map_or_else(String::new, |port| format!(":{port}"));
    format!("{kind} `{scheme}{host}{port}`")
}

/// Creates a new TLS-enabled Flight channel.
///
/// Equivalent to `FlightChannelBuilder::new(url).build()`.
///
/// # Errors
///
/// See [`FlightChannelBuilder::build()`].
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
        // Without a scheme there is no way to know whether TLS was meant, so the
        // build fails rather than guessing and dialing in cleartext.
        let err = new_tls_flight_channel("example.com:443")
            .await
            .expect_err("a URL without a scheme must be rejected");
        assert!(err.to_string().contains("has no scheme"), "{err}");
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

    /// The URI tonic dials for a Flight URL: its scheme rewritten to `https` for TLS or
    /// `http` for cleartext, the rest unchanged.
    #[test]
    fn test_flight_endpoint_rewrites_the_scheme_tonic_dials() {
        for (url, dialed) in [
            ("https://flight.spiceai.io", "https://flight.spiceai.io"),
            (
                "https://flight.spiceai.io/path",
                "https://flight.spiceai.io/path",
            ),
            (
                "https://flight.spiceai.io:443",
                "https://flight.spiceai.io:443",
            ),
            (
                "grpc+tls://flight.spiceai.io:443",
                "https://flight.spiceai.io:443",
            ),
            (
                "grpcs://flight.spiceai.io:443",
                "https://flight.spiceai.io:443",
            ),
            ("HTTPS://flight.spiceai.io", "https://flight.spiceai.io"),
            (
                "GRPC+TLS://flight.spiceai.io:443",
                "https://flight.spiceai.io:443",
            ),
            (
                "GRPCS://flight.spiceai.io:443",
                "https://flight.spiceai.io:443",
            ),
            ("Grpc+Tls://[::1]:50051", "https://[::1]:50051"),
            ("http://localhost:50051", "http://localhost:50051"),
            ("grpc://localhost:50051", "http://localhost:50051"),
            ("HTTP://localhost:50051", "http://localhost:50051"),
            ("GRPC://127.0.0.1:50051", "http://127.0.0.1:50051"),
            ("grpc+tcp://localhost:50051", "http://localhost:50051"),
            ("GRPC+TCP://127.0.0.1:50051", "http://127.0.0.1:50051"),
            ("http://[::1]:50051", "http://[::1]:50051"),
        ] {
            let endpoint = flight_endpoint(url).expect(url);
            let dialed: Uri = dialed.parse().expect(dialed);
            assert_eq!(endpoint.uri(), &dialed, "{url}");
        }
    }

    /// A `unix:` URL goes to tonic's socket connector, whose placeholder URI is `http`,
    /// so a socket connection is never configured for TLS.
    #[test]
    fn test_flight_endpoint_accepts_unix_sockets() {
        for url in [
            "unix:///tmp/flight.sock",
            "unix:/tmp/flight.sock",
            "UNIX:///tmp/flight.sock",
        ] {
            let endpoint = flight_endpoint(url).expect(url);
            assert_eq!(endpoint.uri().scheme(), Some(&Scheme::HTTP), "{url}");
        }
        for url in ["unix:", "unix://"] {
            let err = flight_endpoint(url).expect_err(url).to_string();
            assert!(err.contains("has no socket path"), "{url}: {err}");
        }
    }

    #[test]
    fn test_flight_endpoint_rejects_missing_and_unknown_schemes() {
        for (url, problem) in [
            ("example.com:443", "has no scheme"),
            ("localhost:50051", "has no scheme"),
            ("tcp://localhost:50051", "has an unsupported scheme"),
            ("ftp://example.com", "has an unsupported scheme"),
            ("tls://example.com:443", "has an unsupported scheme"),
        ] {
            let err = flight_endpoint(url).expect_err(url).to_string();
            assert!(err.contains(problem), "{url}: {err}");
            assert!(err.contains("use https://"), "{url}: {err}");
        }
        for url in [
            "",
            "://example.com",
            "https://",
            "grpc+tls:///path",
            "grpc+unix:///tmp/flight.sock",
            "alice:s3cret://@example.com:443",
            "alice:s3cret@host:443/path://target",
        ] {
            assert!(flight_endpoint(url).is_err(), "{url}");
        }
    }

    /// Errors name a URL by its scheme, host and port only, so userinfo, a path, a query
    /// string or a mistyped credential never reach a log.
    #[test]
    fn test_flight_url_errors_never_echo_credentials() {
        for url in [
            "alice:s3cret://@example.com:443",
            "alice:s3cret://example.com",
            "alice:s3cret@host:443/path://target",
            "alice:s3cret@example.com:443",
            "ftp:///alice:s3cret@example.com",
            "ftp://alice:s3cret@example.com/s3cret?token=s3cret#s3cret",
            "tcp+tls://alice:s3cret@example.com:50051/s3cret?token=s3cret",
        ] {
            let err = flight_endpoint(url).expect_err(url).to_string();
            assert!(
                !err.contains("s3cret") && !err.contains("alice"),
                "{url}: {err}"
            );
        }
        let err = flight_endpoint("ftp://alice:s3cret@example.com:21/x?token=s3cret")
            .expect_err("ftp is unsupported")
            .to_string();
        assert!(err.contains("Flight URL `ftp://example.com:21`"), "{err}");
    }

    #[test]
    fn test_describe_url_shows_only_scheme_host_and_port() {
        for (url, described) in [
            (
                "https://flight.spiceai.io:443/path?q=1#f",
                "URL `https://flight.spiceai.io:443`",
            ),
            ("grpc+tls://u:p@host:443", "URL `grpc+tls://host:443`"),
            ("alice:s3cret@example.com:443", "URL `example.com:443`"),
            ("http://[::1]:50051", "URL `http://[::1]:50051`"),
            ("alice:s3cret://example.com", "URL"),
            ("unix:///tmp/flight.sock", "URL"),
            ("", "URL"),
        ] {
            assert_eq!(describe_url("URL", url), described, "{url}");
        }
    }

    #[tokio::test]
    async fn test_build_accepts_supported_schemes_and_rejects_the_rest() {
        for (url, builds) in [
            ("https://localhost:50051", true),
            ("grpc+tls://localhost:50051", true),
            ("grpcs://localhost:50051", true),
            ("HTTPS://localhost:50051", true),
            ("GRPC+TLS://localhost:50051", true),
            ("GRPCS://localhost:50051", true),
            ("http://localhost:50051", true),
            ("grpc://localhost:50051", true),
            ("GRPC://localhost:50051", true),
            ("grpc+tcp://localhost:50051", true),
            ("GRPC+TCP://localhost:50051", true),
            ("unix:///tmp/flight.sock", true),
            ("tcp://localhost:50051", false),
            ("ftp://example.com", false),
            ("localhost:50051", false),
        ] {
            assert_eq!(new_tls_flight_channel(url).await.is_ok(), builds, "{url}");
        }
    }

    /// A TLS scheme takes the TLS branch, which reads the mTLS identity. The old
    /// `starts_with("https://")` check skipped it for `grpc+tls://` and `grpcs://`, so a
    /// missing client certificate went unnoticed and the channel was built in cleartext.
    #[tokio::test]
    async fn test_tls_schemes_load_the_client_certificate() {
        for url in [
            "grpc+tls://localhost:50051",
            "grpcs://localhost:50051",
            "GRPC+TLS://localhost:50051",
            "https://localhost:50051",
        ] {
            let result = FlightChannelBuilder::new(url)
                .with_client_certificate("/nonexistent/client.crt", "/nonexistent/client.key")
                .build()
                .await;
            assert!(
                result.is_err(),
                "{url}: the client certificate must be read on the TLS path"
            );
        }
    }
}
