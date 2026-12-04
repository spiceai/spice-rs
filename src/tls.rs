use crate::config::GenericError;
use base64::{Engine as _, engine::general_purpose};
use std::io::Write;
use std::path::PathBuf;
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
    /// The URL scheme decides the transport and is matched case-insensitively:
    ///
    /// - `https://`, `grpc+tls://` and `grpcs://` connect over TLS, honoring the CA
    ///   certificate and the mTLS client certificate configured on this builder.
    /// - `http://` and `grpc://` connect without encryption.
    ///
    /// Any other scheme, or a URL without one, is rejected here, before anything is
    /// dialed or any credential is sent.
    ///
    /// # Errors
    ///
    /// Returns an error if the endpoint URL is invalid or has a missing or unsupported
    /// scheme, the TLS configuration is invalid, or the certificate files cannot be read.
    pub async fn build(self) -> Result<Channel, GenericError> {
        let (transport, normalized) = normalize_flight_url(&self.url)?;
        let mut endpoint = Endpoint::from_shared(normalized)
            .map_err(|e| format!("Invalid Flight URL `{}`: {e}", redact_userinfo(&self.url)))?;

        // tonic sends no HTTP/2 PINGs by default, so a Flight connection is silent
        // between queries and an idle network flow in front of it can be reaped.
        // `keep_alive_while_idle` is the part that matters: without it tonic only pings
        // while an RPC is in flight, which is exactly when the flow is not idle.
        endpoint = endpoint
            .http2_keep_alive_interval(KEEP_ALIVE_INTERVAL)
            .keep_alive_timeout(KEEP_ALIVE_TIMEOUT)
            .keep_alive_while_idle(true);

        match transport {
            FlightTransport::Tls => {
                let cert = if let Some(ca_path) = &self.ca_cert_path {
                    let ca_pem = tokio::fs::read(ca_path).await?;
                    tonic::transport::Certificate::from_pem(ca_pem)
                } else {
                    system_tls_certificate()?
                };
                let mut tls_config = ClientTlsConfig::new().ca_certificate(cert);
                // SNI and certificate verification use the host alone: no port, no
                // path, no userinfo, and an IPv6 literal without its brackets.
                if let Some(host) = endpoint.uri().host() {
                    let host = host.trim_start_matches('[').trim_end_matches(']');
                    tls_config = tls_config.domain_name(host);
                }

                if let (Some(cert_path), Some(key_path)) =
                    (&self.client_cert_path, &self.client_key_path)
                {
                    let cert_pem = tokio::fs::read(cert_path).await?;
                    let key_pem = tokio::fs::read(key_path).await?;
                    tls_config = tls_config.identity(Identity::from_pem(cert_pem, key_pem));
                }

                endpoint = endpoint.tls_config(tls_config)?;
            }
            FlightTransport::Cleartext => {
                if self.ca_cert_path.is_some() || self.client_cert_path.is_some() {
                    tracing::warn!(
                        "A TLS CA or client certificate is configured, but the Flight URL `{}` \
                         uses an unencrypted scheme, so the Flight connection will not use TLS. \
                         Use https:// or grpc+tls:// to connect over TLS.",
                        redact_userinfo(&self.url)
                    );
                }
            }
        }

        // tonic wraps a connection in TLS exactly when the endpoint's scheme is `https`,
        // whatever TLS configuration it carries. Check that invariant on the endpoint
        // that will actually be dialed, so a URL that asked for TLS can never produce a
        // channel that sends the handshake's `authorization` header in cleartext.
        let dials_tls = endpoint.uri().scheme_str() == Some("https");
        if dials_tls != (transport == FlightTransport::Tls) {
            return Err(format!(
                "Refusing to build a Flight channel for `{}`: the requested transport ({transport:?}) \
                 does not match the endpoint that would be dialed",
                redact_userinfo(&self.url)
            )
            .into());
        }

        Ok(endpoint.connect_lazy())
    }
}

/// How a Flight channel reaches the server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FlightTransport {
    /// TLS, from an `https`, `grpc+tls` or `grpcs` URL.
    Tls,
    /// No encryption, from an `http` or `grpc` URL.
    Cleartext,
}

/// Schemes that select TLS. `grpc+tls` and `grpcs` are the Arrow Flight spellings.
const TLS_SCHEMES: [&str; 3] = ["https", "grpc+tls", "grpcs"];

/// Schemes that explicitly select an unencrypted connection.
const CLEARTEXT_SCHEMES: [&str; 2] = ["http", "grpc"];

/// Classifies a Flight URL by its scheme and rewrites it to the `https://` or `http://`
/// form tonic dials.
///
/// tonic only encrypts a connection whose URI scheme is literally `https`; any other
/// scheme it accepts, such as `grpc+tls`, is dialed in cleartext. Every URL therefore
/// goes through here, so the scheme a caller wrote is what decides the transport.
/// Schemes match case-insensitively. A missing or unknown scheme is an error.
pub(crate) fn normalize_flight_url(url: &str) -> Result<(FlightTransport, String), GenericError> {
    let supported = "use https://, grpc+tls:// or grpcs:// for TLS, or http:// or grpc:// \
                     for an unencrypted connection";
    let Some((scheme, rest)) = url.split_once("://") else {
        return Err(format!(
            "Flight URL `{}` has no scheme; {supported}",
            redact_userinfo(url)
        )
        .into());
    };
    if !is_valid_scheme(scheme) {
        // Not printed: text before `://` that is not a scheme may be a credential.
        return Err(format!(
            "Flight URL `{}` has an invalid scheme; {supported}",
            redact_userinfo(url)
        )
        .into());
    }
    let scheme = scheme.to_ascii_lowercase();
    let transport = if TLS_SCHEMES.contains(&scheme.as_str()) {
        FlightTransport::Tls
    } else if CLEARTEXT_SCHEMES.contains(&scheme.as_str()) {
        FlightTransport::Cleartext
    } else {
        return Err(format!(
            "Flight URL `{}` has unsupported scheme `{scheme}`; {supported}",
            redact_userinfo(url)
        )
        .into());
    };
    if rest.is_empty() || rest.starts_with('/') {
        return Err(format!("Flight URL `{}` has no host", redact_userinfo(url)).into());
    }
    let normalized_scheme = match transport {
        FlightTransport::Tls => "https",
        FlightTransport::Cleartext => "http",
    };
    Ok((transport, format!("{normalized_scheme}://{rest}")))
}

/// Whether `scheme` has RFC 3986 scheme syntax: `ALPHA *( ALPHA / DIGIT / "+" / "-" / "." )`.
fn is_valid_scheme(scheme: &str) -> bool {
    let mut chars = scheme.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphabetic())
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
}

/// The URL with any `user:password@` userinfo masked, for error messages.
///
/// Errors are often logged, and a malformed URL (an extra slash, a missing scheme) can
/// put userinfo where a strict parser would not look for it. So everything after the
/// scheme up to the last `@` anywhere in the string is masked. This can hide part of a
/// path that contains `@`, which is acceptable in an error message.
pub(crate) fn redact_userinfo(url: &str) -> String {
    // Keep a prefix only when it is a syntactically valid scheme; anything else before
    // `://` (such as `user:password`) is masked along with the rest.
    let (prefix, rest) = match url.split_once("://") {
        Some((scheme, rest)) if is_valid_scheme(scheme) => (format!("{scheme}://"), rest),
        _ => (String::new(), url),
    };
    match rest.rsplit_once('@') {
        Some((_, after)) => format!("{prefix}***@{after}"),
        None => url.to_string(),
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
    use std::str::FromStr;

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
        // Without a scheme there is no way to know whether TLS was meant, so the
        // build fails rather than guessing and dialing in cleartext.
        let err = new_tls_flight_channel("example.com:443")
            .await
            .expect_err("a URL without a scheme must be rejected");
        assert!(err.to_string().contains("has no scheme"), "{err}");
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

    #[test]
    fn test_normalize_flight_url_maps_tls_schemes_to_https() {
        for (url, expected) in [
            ("https://flight.spiceai.io", "https://flight.spiceai.io"),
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
        ] {
            let (transport, normalized) = normalize_flight_url(url).expect(url);
            assert_eq!(transport, FlightTransport::Tls, "{url}");
            assert_eq!(normalized, expected, "{url}");
        }
    }

    #[test]
    fn test_normalize_flight_url_keeps_explicit_cleartext_schemes() {
        for (url, expected) in [
            ("http://localhost:50051", "http://localhost:50051"),
            ("grpc://localhost:50051", "http://localhost:50051"),
            ("HTTP://localhost:50051", "http://localhost:50051"),
            ("GRPC://127.0.0.1:50051", "http://127.0.0.1:50051"),
        ] {
            let (transport, normalized) = normalize_flight_url(url).expect(url);
            assert_eq!(transport, FlightTransport::Cleartext, "{url}");
            assert_eq!(normalized, expected, "{url}");
        }
    }

    #[test]
    fn test_normalize_flight_url_rejects_missing_and_unknown_schemes() {
        for (url, expected) in [
            ("", "has no scheme"),
            ("example.com:443", "has no scheme"),
            ("localhost:50051", "has no scheme"),
            ("://example.com", "invalid scheme"),
            ("alice:s3cret://@example.com:443", "invalid scheme"),
            ("alice:s3cret@host:443/path://target", "invalid scheme"),
            (
                "grpc+tcp://localhost:50051",
                "unsupported scheme `grpc+tcp`",
            ),
            ("grpc+unix:///tmp/flight.sock", "unsupported scheme"),
            ("unix:///tmp/flight.sock", "unsupported scheme"),
            ("ftp://example.com", "unsupported scheme"),
            ("tls://example.com:443", "unsupported scheme"),
            ("https://", "has no host"),
            ("grpc+tls:///path", "has no host"),
        ] {
            let err = normalize_flight_url(url).expect_err(url).to_string();
            assert!(err.contains(expected), "{url}: {err}");
        }
    }

    #[test]
    fn test_invalid_scheme_errors_do_not_echo_credentials() {
        for url in [
            "alice:s3cret://@example.com:443",
            "alice:s3cret@host:443/path://target",
            "ftp:///alice:s3cret@example.com",
        ] {
            let err = normalize_flight_url(url).expect_err(url).to_string();
            assert!(!err.contains("s3cret"), "{url}: {err}");
        }
    }

    #[test]
    fn test_scheme_errors_do_not_echo_userinfo() {
        let err = normalize_flight_url("ftp://user:s3cret@example.com/x")
            .expect_err("ftp is unsupported")
            .to_string();
        assert!(!err.contains("s3cret"), "{err}");
        assert!(err.contains("ftp://***@example.com/x"), "{err}");
    }

    #[tokio::test]
    async fn test_build_rejects_unknown_schemes() {
        for url in [
            "grpc+tcp://localhost:50051",
            "unix:///tmp/flight.sock",
            "ftp://example.com",
            "localhost:50051",
        ] {
            assert!(new_tls_flight_channel(url).await.is_err(), "{url}");
        }
    }

    #[tokio::test]
    async fn test_build_accepts_every_supported_scheme() {
        for url in [
            "https://localhost:50051",
            "grpc+tls://localhost:50051",
            "grpcs://localhost:50051",
            "HTTPS://localhost:50051",
            "GRPC+TLS://localhost:50051",
            "GRPCS://localhost:50051",
            "http://localhost:50051",
            "grpc://localhost:50051",
            "GRPC://localhost:50051",
        ] {
            assert!(new_tls_flight_channel(url).await.is_ok(), "{url}");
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

    #[test]
    fn test_redact_userinfo() {
        assert_eq!(
            redact_userinfo("https://flight.spiceai.io:443/path"),
            "https://flight.spiceai.io:443/path"
        );
        assert_eq!(redact_userinfo("example.com:443"), "example.com:443");
        for (url, expected) in [
            ("grpc+tls://u:p@host:443", "grpc+tls://***@host:443"),
            ("ftp:///alice:s3cret@example.com", "ftp://***@example.com"),
            (
                "ftp://alice:s3cret@example.com/x",
                "ftp://***@example.com/x",
            ),
            ("alice:s3cret@example.com:443", "***@example.com:443"),
            ("https://host/a?u=alice:s3cret@x", "https://***@x"),
            ("alice:s3cret://@example.com:443", "***@example.com:443"),
            (
                "alice:s3cret@host:443/path://target",
                "***@host:443/path://target",
            ),
        ] {
            let redacted = redact_userinfo(url);
            assert_eq!(redacted, expected, "{url}");
            assert!(!redacted.contains("s3cret"), "{url}");
        }
    }
}
