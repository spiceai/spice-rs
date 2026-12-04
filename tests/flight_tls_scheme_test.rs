//! The Flight URL scheme decides whether the connection is encrypted.
//!
//! Before this was enforced, only a URL that began with the exact string `https://` got TLS.
//! `grpc+tls://` and `grpcs://`, the Arrow Flight spellings of TLS, and `HTTPS://` were dialed
//! in cleartext, and the handshake sent `authorization: Basic <api key>` over the wire
//! unencrypted. These tests stand up a local TCP listener and look at the first bytes the
//! client writes, so the transport is checked on the wire rather than inferred from config.

use std::io::{BufReader, Read};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use tokio::io::AsyncReadExt;
use tokio::net::TcpListener;

const DUMMY_KEY: &str = "spice-rs-dummy-key-0000";
const H2_PREFACE: &[u8] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";

fn fixture(name: &str) -> String {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/tls")
        .join(name)
        .to_string_lossy()
        .into_owned()
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

/// Builds a client for `url` with a dummy API key, starts a query in the background, and
/// returns the first bytes the client writes to the listener.
async fn first_bytes_written(scheme: &str) -> Vec<u8> {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let url = format!("{scheme}://127.0.0.1:{port}");

    let client = spiceai::ClientBuilder::new()
        .flight_url(&url)
        .api_key(DUMMY_KEY)
        .max_retries(0)
        .build()
        .await
        .unwrap_or_else(|e| panic!("{url}: build failed: {e}"));
    let query = tokio::spawn(async move {
        let _ = client.sql("SELECT 1").await;
    });

    let (mut socket, _) = tokio::time::timeout(Duration::from_secs(10), listener.accept())
        .await
        .unwrap_or_else(|_| panic!("{url}: the client never connected"))
        .expect("accept");

    let mut captured = Vec::new();
    let mut buf = [0u8; 4096];
    // The client writes its opening flight (a ClientHello, or the HTTP/2 preface,
    // SETTINGS and the Handshake HEADERS) and then waits for the server.
    while let Ok(Ok(n)) =
        tokio::time::timeout(Duration::from_millis(500), socket.read(&mut buf)).await
    {
        if n == 0 {
            break;
        }
        captured.extend_from_slice(&buf[..n]);
    }
    query.abort();
    assert!(!captured.is_empty(), "{url}: the client wrote nothing");
    captured
}

fn assert_tls_client_hello(scheme: &str, bytes: &[u8]) {
    // A TLS record: content type 22 (handshake), then handshake type 1 (ClientHello).
    assert_eq!(bytes[0], 0x16, "{scheme}: expected a TLS handshake record");
    assert_eq!(bytes[5], 0x01, "{scheme}: expected a TLS ClientHello");
    assert!(
        !contains(bytes, H2_PREFACE),
        "{scheme}: cleartext HTTP/2 preface on a TLS scheme"
    );
    let basic = base64::engine::general_purpose::STANDARD.encode(format!(":{DUMMY_KEY}"));
    assert!(
        !contains(bytes, DUMMY_KEY.as_bytes()) && !contains(bytes, basic.as_bytes()),
        "{scheme}: the API key reached the wire in cleartext"
    );
    assert!(
        !contains(bytes, b"authorization"),
        "{scheme}: a cleartext authorization header reached the wire"
    );
}

#[tokio::test]
async fn tls_schemes_open_with_a_tls_client_hello() {
    for scheme in [
        "https", "grpc+tls", "grpcs", "HTTPS", "GRPC+TLS", "GRPCS", "Grpc+Tls",
    ] {
        let bytes = first_bytes_written(scheme).await;
        assert_tls_client_hello(scheme, &bytes);
    }
}

#[tokio::test]
async fn explicit_cleartext_schemes_still_speak_cleartext_http2() {
    for scheme in ["http", "grpc", "HTTP", "GRPC"] {
        let bytes = first_bytes_written(scheme).await;
        assert!(
            bytes.starts_with(H2_PREFACE),
            "{scheme}: expected the cleartext HTTP/2 preface, got {:?}",
            &bytes[..bytes.len().min(32)]
        );
    }
}

/// A URL whose scheme is missing or unknown fails at `build()`, and nothing is dialed.
#[tokio::test]
async fn unknown_and_missing_schemes_fail_at_build_without_dialing() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("addr").port();
    for url in [
        format!("127.0.0.1:{port}"),
        format!("localhost:{port}"),
        format!("grpc+tcp://127.0.0.1:{port}"),
        format!("tls://127.0.0.1:{port}"),
        format!("ftp://127.0.0.1:{port}"),
        format!("://127.0.0.1:{port}"),
    ] {
        let result = spiceai::ClientBuilder::new()
            .flight_url(&url)
            .api_key(DUMMY_KEY)
            .build()
            .await;
        let Err(err) = result else {
            panic!("{url}: expected build() to fail");
        };
        let message = err.to_string();
        assert!(
            message.contains("has no scheme")
                || message.contains("unsupported scheme")
                || message.contains("invalid scheme"),
            "{url}: {message}"
        );
        assert!(!message.contains(DUMMY_KEY), "{url}: {message}");
    }
    let accepted = tokio::time::timeout(Duration::from_millis(500), listener.accept()).await;
    assert!(accepted.is_err(), "a rejected URL must never be dialed");
}

/// What the TLS server saw: the client certificate it verified and the decrypted bytes.
struct ServerView {
    peer_certificate: Option<Vec<u8>>,
    plaintext: Vec<u8>,
}

fn read_pem_certs(path: &str) -> Vec<Vec<u8>> {
    let file = std::fs::File::open(path).expect("open cert");
    rustls_pemfile::certs(&mut BufReader::new(file)).expect("parse cert")
}

/// A one-shot TLS server that requires a client certificate signed by the test CA.
fn spawn_mtls_server() -> (SocketAddr, std::thread::JoinHandle<ServerView>) {
    use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};

    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let mut roots = rustls::RootCertStore::empty();
    for der in read_pem_certs(&fixture("ca.pem")) {
        roots.add(CertificateDer::from(der)).expect("add CA");
    }
    let verifier = rustls::server::WebPkiClientVerifier::builder_with_provider(
        Arc::new(roots),
        provider.clone(),
    )
    .build()
    .expect("client verifier");
    let certs = read_pem_certs(&fixture("server.pem"))
        .into_iter()
        .map(CertificateDer::from)
        .collect();
    let key_file = std::fs::File::open(fixture("server.key")).expect("open key");
    let key = rustls_pemfile::pkcs8_private_keys(&mut BufReader::new(key_file))
        .expect("parse key")
        .pop()
        .expect("a PKCS#8 key");
    let mut config = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .expect("protocol versions")
        .with_client_cert_verifier(verifier)
        .with_single_cert(certs, PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key)))
        .expect("server config");
    config.alpn_protocols = vec![b"h2".to_vec()];
    let config = Arc::new(config);

    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr");
    let handle = std::thread::spawn(move || {
        let (socket, _) = listener.accept().expect("accept");
        socket
            .set_read_timeout(Some(Duration::from_secs(2)))
            .expect("read timeout");
        let conn = rustls::ServerConnection::new(config).expect("server connection");
        let mut tls = rustls::StreamOwned::new(conn, socket);
        let mut plaintext = Vec::new();
        let mut buf = [0u8; 4096];
        while let Ok(n) = tls.read(&mut buf) {
            if n == 0 {
                break;
            }
            plaintext.extend_from_slice(&buf[..n]);
            if plaintext.len() >= H2_PREFACE.len() + 64 {
                break;
            }
        }
        let peer_certificate = tls
            .conn
            .peer_certificates()
            .and_then(|certs| certs.first())
            .map(|cert| cert.as_ref().to_vec());
        ServerView {
            peer_certificate,
            plaintext,
        }
    });
    (addr, handle)
}

/// `grpc+tls://` and `grpcs://` keep the custom CA and the mTLS client certificate: the
/// server verifies the client's certificate, and HTTP/2 only appears inside the tunnel.
#[tokio::test]
async fn tls_schemes_preserve_custom_ca_and_mtls() {
    let client_der = read_pem_certs(&fixture("client.pem"))
        .pop()
        .expect("client cert");
    for scheme in ["grpc+tls", "grpcs", "GRPC+TLS", "https"] {
        let (addr, server) = spawn_mtls_server();
        let url = format!("{scheme}://127.0.0.1:{}", addr.port());
        let client = spiceai::ClientBuilder::new()
            .flight_url(&url)
            .api_key(DUMMY_KEY)
            .max_retries(0)
            .tls_ca_certificate_file(&fixture("ca.pem"))
            .tls_client_certificate_file(&fixture("client.pem"))
            .tls_client_key_file(&fixture("client.key"))
            .build()
            .await
            .unwrap_or_else(|e| panic!("{url}: build failed: {e}"));
        let query = tokio::spawn(async move {
            let _ = client.sql("SELECT 1").await;
        });
        let view = tokio::task::spawn_blocking(move || server.join().expect("server thread"))
            .await
            .expect("join");
        query.abort();

        assert!(
            view.peer_certificate.as_deref() == Some(client_der.as_slice()),
            "{scheme}: the server did not receive the configured client certificate \
             (received one: {})",
            view.peer_certificate.is_some()
        );
        assert!(
            view.plaintext.starts_with(H2_PREFACE),
            "{scheme}: expected HTTP/2 inside the TLS tunnel"
        );
    }
}
