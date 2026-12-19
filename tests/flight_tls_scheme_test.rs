//! The Flight URL scheme decides whether the connection is encrypted.
//!
//! Before this was enforced, only a URL that began with the exact string `https://` got TLS.
//! `grpc+tls://` and `grpcs://`, the Arrow Flight spellings of TLS, and `HTTPS://` were dialed
//! in cleartext, and the handshake sent `authorization: Basic <api key>` over the wire
//! unencrypted. These tests stand up a local listener and look at the first bytes the
//! client writes, so the transport is checked on the wire rather than inferred from config.

use std::io::Read;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine as _;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

const DUMMY_KEY: &str = "spice-rs-dummy-key-0000";
const H2_PREFACE: &[u8] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";

/// How long a test listener waits for the client to connect before the test fails.
const CONNECT_DEADLINE: Duration = Duration::from_secs(10);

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

fn read_certs(name: &str) -> Vec<CertificateDer<'static>> {
    CertificateDer::pem_file_iter(fixture(name))
        .expect("open cert")
        .collect::<Result<_, _>>()
        .expect("parse cert")
}

/// Builds a client for `url` with a dummy API key on top of `builder`, and runs
/// `SELECT 1` in the background. The task's output is the query's error, if it failed.
async fn start_query(builder: spiceai::ClientBuilder, url: &str) -> JoinHandle<Option<String>> {
    let client = builder
        .flight_url(url)
        .api_key(DUMMY_KEY)
        .max_retries(0)
        .build()
        .await
        .unwrap_or_else(|e| panic!("{url}: build failed: {e}"));
    tokio::spawn(async move { client.sql("SELECT 1").await.err().map(|e| e.to_string()) })
}

/// Reads what the client writes until it goes quiet: its opening flight (a `ClientHello`,
/// or the HTTP/2 preface, SETTINGS and the Handshake HEADERS), after which it waits for
/// the server.
async fn read_until_quiet(socket: &mut (impl AsyncRead + Unpin), url: &str) -> Vec<u8> {
    let mut captured = Vec::new();
    let mut buf = [0u8; 4096];
    while let Ok(Ok(n)) =
        tokio::time::timeout(Duration::from_millis(500), socket.read(&mut buf)).await
    {
        if n == 0 {
            break;
        }
        captured.extend_from_slice(&buf[..n]);
    }
    assert!(!captured.is_empty(), "{url}: the client wrote nothing");
    captured
}

/// Starts a query against a local TCP listener at `scheme://127.0.0.1:<port>` and returns
/// the first bytes the client writes.
async fn first_bytes_written(scheme: &str) -> Vec<u8> {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let url = format!("{scheme}://127.0.0.1:{port}");

    let query = start_query(spiceai::ClientBuilder::new(), &url).await;
    let (mut socket, _) = tokio::time::timeout(CONNECT_DEADLINE, listener.accept())
        .await
        .unwrap_or_else(|_| panic!("{url}: the client never connected"))
        .expect("accept");
    let captured = read_until_quiet(&mut socket, &url).await;
    query.abort();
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
    for scheme in ["http", "grpc", "grpc+tcp", "HTTP", "GRPC", "GRPC+TCP"] {
        let bytes = first_bytes_written(scheme).await;
        assert!(
            bytes.starts_with(H2_PREFACE),
            "{scheme}: expected the cleartext HTTP/2 preface, got {:?}",
            &bytes[..bytes.len().min(32)]
        );
    }
}

/// A `unix:` Flight URL connects to the local socket at its path, as tonic did for it
/// before scheme checking. A socket is local, so it carries cleartext HTTP/2.
#[cfg(unix)]
#[tokio::test]
async fn unix_socket_urls_connect_to_the_socket() {
    let dir = std::env::temp_dir().join(format!("spice-rs-uds-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create socket dir");
    for (i, prefix) in ["unix://", "unix:", "UNIX://"].into_iter().enumerate() {
        let path = dir.join(format!("flight-{i}.sock"));
        let _ = std::fs::remove_file(&path);
        let listener = tokio::net::UnixListener::bind(&path).expect("bind socket");
        let url = format!("{prefix}{}", path.display());

        let query = start_query(spiceai::ClientBuilder::new(), &url).await;
        let (mut socket, _) = tokio::time::timeout(CONNECT_DEADLINE, listener.accept())
            .await
            .unwrap_or_else(|_| panic!("{url}: the client never connected"))
            .expect("accept");
        let bytes = read_until_quiet(&mut socket, &url).await;
        query.abort();

        assert!(
            bytes.starts_with(H2_PREFACE),
            "{url}: expected the HTTP/2 preface on the socket, got {:?}",
            &bytes[..bytes.len().min(32)]
        );
        let _ = std::fs::remove_file(&path);
    }
    let _ = std::fs::remove_dir(&dir);
}

/// A URL whose scheme is missing or unknown fails at `build()`, and nothing is dialed.
#[tokio::test]
async fn unknown_and_missing_schemes_fail_at_build_without_dialing() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("addr").port();
    for (url, problem) in [
        (format!("127.0.0.1:{port}"), "has no scheme"),
        (format!("localhost:{port}"), "has no scheme"),
        (
            format!("tcp://127.0.0.1:{port}"),
            "has an unsupported scheme",
        ),
        (
            format!("tls://127.0.0.1:{port}"),
            "has an unsupported scheme",
        ),
        (
            format!("ftp://127.0.0.1:{port}"),
            "has an unsupported scheme",
        ),
        (format!("://127.0.0.1:{port}"), "has an unsupported scheme"),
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
        assert!(message.contains(problem), "{url}: {message}");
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

/// A TLS server configuration that requires a client certificate signed by the test CA.
fn mtls_server_config() -> Arc<rustls::ServerConfig> {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let mut roots = rustls::RootCertStore::empty();
    for cert in read_certs("ca.pem") {
        roots.add(cert).expect("add CA");
    }
    let verifier = rustls::server::WebPkiClientVerifier::builder_with_provider(
        Arc::new(roots),
        Arc::clone(&provider),
    )
    .build()
    .expect("client verifier");
    let key = PrivateKeyDer::from_pem_file(fixture("server.key")).expect("parse key");
    let mut config = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .expect("protocol versions")
        .with_client_cert_verifier(verifier)
        .with_single_cert(read_certs("server.pem"), key)
        .expect("server config");
    config.alpn_protocols = vec![b"h2".to_vec()];
    Arc::new(config)
}

/// A one-shot TLS server. Its thread yields `None` if no client connects in time, so a
/// client that never dials fails the test instead of hanging it.
fn spawn_mtls_server(
    config: Arc<rustls::ServerConfig>,
) -> (SocketAddr, std::thread::JoinHandle<Option<ServerView>>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    listener
        .set_nonblocking(true)
        .expect("nonblocking listener");
    let addr = listener.local_addr().expect("addr");
    let handle = std::thread::spawn(move || {
        let deadline = Instant::now() + CONNECT_DEADLINE;
        let socket = loop {
            match listener.accept() {
                Ok((socket, _)) => break socket,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    if Instant::now() >= deadline {
                        return None;
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(e) => panic!("accept: {e}"),
            }
        };
        socket.set_nonblocking(false).expect("blocking socket");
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
        Some(ServerView {
            peer_certificate,
            plaintext,
        })
    });
    (addr, handle)
}

/// `grpc+tls://` and `grpcs://` keep the custom CA and the mTLS client certificate: the
/// server verifies the client's certificate, and HTTP/2 only appears inside the tunnel.
#[tokio::test]
async fn tls_schemes_preserve_custom_ca_and_mtls() {
    let config = mtls_server_config();
    let client_der = read_certs("client.pem").pop().expect("client cert");
    for scheme in ["grpc+tls", "grpcs", "GRPC+TLS", "https"] {
        let (addr, server) = spawn_mtls_server(Arc::clone(&config));
        let url = format!("{scheme}://127.0.0.1:{}", addr.port());
        let builder = spiceai::ClientBuilder::new()
            .tls_ca_certificate_file(&fixture("ca.pem"))
            .tls_client_certificate_file(&fixture("client.pem"))
            .tls_client_key_file(&fixture("client.key"));
        let query = start_query(builder, &url).await;
        let view = tokio::task::spawn_blocking(move || server.join().expect("server thread"))
            .await
            .expect("join");
        let Some(view) = view else {
            let outcome = tokio::time::timeout(Duration::from_secs(5), query).await;
            panic!("{scheme}: the client never connected; query outcome: {outcome:?}");
        };
        query.abort();

        assert!(
            view.peer_certificate.as_deref() == Some(client_der.as_ref()),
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
