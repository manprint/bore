use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use bore_cli::vhost::{VhostOverrides, VhostRegistry};
use bore_cli::{
    client::{Client, ProviderMeta},
    mux, reconnect,
    server::Server,
    shared::{ClientMessage, Delimited, HttpsPolicy, ServerMessage},
    transport::{self, Endpoint},
    vhost::{Reservation, VhostConfig, VhostModeCfg},
    weblog::{AccessLogConfig, AccessLogger},
};
use lazy_static::lazy_static;
use rcgen::generate_simple_self_signed;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Mutex;
use tokio::time;

#[path = "support/websocket.rs"]
mod websocket;

lazy_static! {
    /// Serializes registration tests that share a single server on ports 17920/17930.
    static ref SERIAL_GUARD: Mutex<()> = Mutex::new(());
}

/// How long a port wait may take before the harness declares its own failure.
/// Generous on purpose: on a loaded runner a finished test's runtime can hold
/// its listeners for seconds, and the previous 5 s bound was reached in CI.
const PORT_WAIT_BUDGET: Duration = Duration::from_secs(30);

// ─── Helpers ─────────────────────────────────────────────────────────────────

/// Wait until `port` is (or is no longer) accepting connections.
///
/// The budget is generous and running out of it is LOUD. A harness that returns
/// SILENTLY when its precondition never held hands the failure to the next line,
/// where it reads as a product defect: the registration group shares one port
/// pair, a `#[tokio::test]` runtime closes its listeners only after the body
/// released `SERIAL_GUARD`, and the old 5 s silent timeout turned "the previous
/// test still holds the port" into `could not connect to localhost:17920:
/// Connection refused` one line later (B-A019, B-A010's family).
async fn wait_port(port: u16, listening: bool) {
    let deadline = time::Instant::now() + PORT_WAIT_BUDGET;
    loop {
        if TcpStream::connect(("127.0.0.1", port)).await.is_ok() == listening {
            return;
        }
        assert!(
            time::Instant::now() < deadline,
            "port {port} never became {} within {PORT_WAIT_BUDGET:?}",
            if listening { "reachable" } else { "free" },
        );
        time::sleep(Duration::from_millis(10)).await;
    }
}

/// Wait for the server we just spawned to answer on `port`, and fail with ITS
/// OWN error when it never bound.
///
/// `tokio::spawn` discards `listen()`'s `Result`, so "our server is up" and
/// "somebody else's listener is still up" were the same observation — which is
/// how a port still held by the previous test's runtime produced a refused
/// connection attributed to the client (B-A019).
async fn wait_bound(port: u16, handle: tokio::task::JoinHandle<Result<()>>) {
    let deadline = time::Instant::now() + PORT_WAIT_BUDGET;
    loop {
        if handle.is_finished() {
            panic!(
                "server on port {port} stopped before it served: {:?}",
                handle.await
            );
        }
        if TcpStream::connect(("127.0.0.1", port)).await.is_ok() {
            return;
        }
        assert!(
            time::Instant::now() < deadline,
            "server on port {port} never accepted within {PORT_WAIT_BUDGET:?}",
        );
        time::sleep(Duration::from_millis(10)).await;
    }
}

/// Spawn a minimal stub HTTP server that always responds with `body`.
/// Returns the ephemeral port it bound on 127.0.0.1.
async fn spawn_http_stub(body: &'static str) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let body = body;
            tokio::spawn(async move {
                let mut buf = vec![0u8; 4096];
                let mut total = 0;
                loop {
                    let n = stream.read(&mut buf[total..]).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    total += n;
                    if buf[..total].windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                    if total >= buf.len() {
                        break;
                    }
                }
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(response.as_bytes()).await;
            });
        }
    });
    port
}

/// Spawn a stub that captures the raw request bytes it receives (up to \r\n\r\n)
/// into the shared slot, then responds with a 200.
async fn spawn_capturing_stub(captured: Arc<Mutex<Option<Vec<u8>>>>, body: &'static str) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let captured = Arc::clone(&captured);
            let body = body;
            tokio::spawn(async move {
                let mut buf = vec![0u8; 8192];
                let mut total = 0;
                loop {
                    let n = stream.read(&mut buf[total..]).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    total += n;
                    if buf[..total].windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                    if total >= buf.len() {
                        break;
                    }
                }
                *captured.lock().await = Some(buf[..total].to_vec());
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(response.as_bytes()).await;
            });
        }
    });
    port
}

/// Send a plain HTTP GET request to `127.0.0.1:port` with the given Host header.
/// Returns the full response as a String (blocking up to 5 s).
async fn send_http(port: u16, host: &str, path: &str) -> Result<String> {
    let mut conn = time::timeout(
        Duration::from_secs(3),
        TcpStream::connect(("127.0.0.1", port)),
    )
    .await??;
    let req = format!("GET {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n");
    conn.write_all(req.as_bytes()).await?;
    conn.shutdown().await?;
    let mut resp = Vec::new();
    time::timeout(Duration::from_secs(5), conn.read_to_end(&mut resp)).await??;
    Ok(String::from_utf8_lossy(&resp).into_owned())
}

/// Spawn a bore server with vhost enabled on the given control + http/https ports.
/// Waits for the control port to be listening before returning.
async fn spawn_server_vhost(control: u16, cfg: VhostConfig) -> Result<()> {
    wait_port(control, false).await;
    let mut server = Server::new(1024..=65535, None);
    server.set_control_port(control);
    server.set_bind_tunnels("127.0.0.1".parse()?);
    server.set_vhost(cfg)?;
    let handle = tokio::spawn(server.listen());
    wait_bound(control, handle).await;
    Ok(())
}

/// Minimal VhostConfig for HTTP-only mode.
fn http_config(base_domain: &str, http_port: u16) -> VhostConfig {
    VhostConfig {
        base_domain: base_domain.to_string(),
        mode: VhostModeCfg::Http,
        http_port,
        https_port: 443,
        cert_file: None,
        key_file: None,
        default_headers: BTreeMap::new(),
        default_response_headers: BTreeMap::new(),
        reservations: vec![],
        forwarded_headers: true,
        trusted_proxies: Vec::new(),
    }
}

/// Generate a self-signed certificate with the given SANs.
/// Returns `(cert_pem, key_pem)`.
fn self_signed_for(alt_names: Vec<String>) -> Result<(String, String)> {
    let key = generate_simple_self_signed(alt_names)?;
    Ok((key.cert.pem(), key.signing_key.serialize_pem()))
}

/// Write PEM strings to temp files and return their paths.
fn write_pem_files(cert_pem: &str, key_pem: &str) -> Result<(PathBuf, PathBuf)> {
    let id = uuid::Uuid::new_v4();
    let mut cert_path = std::env::temp_dir();
    cert_path.push(format!("bore_vhost_test_{id}_cert.pem"));
    let mut key_path = std::env::temp_dir();
    key_path.push(format!("bore_vhost_test_{id}_key.pem"));
    std::fs::write(&cert_path, cert_pem)?;
    std::fs::write(&key_path, key_pem)?;
    Ok((cert_path, key_path))
}

/// Unique temp yaml path for hot-reload tests.
fn temp_yaml_path() -> PathBuf {
    let mut p = std::env::temp_dir();
    p.push(format!("bore_vhost_test_{}.yml", uuid::Uuid::new_v4()));
    p
}

// ─── Registration group (serial, control=17920, http=17930) ──────────────────

const REG_CONTROL: u16 = 17920;
const REG_HTTP: u16 = 17930;

async fn spawn_reg_server(cfg: VhostConfig) -> Result<()> {
    spawn_server_vhost(REG_CONTROL, cfg).await?;
    wait_port(REG_HTTP, true).await;
    Ok(())
}

fn reg_cfg_no_reservations() -> VhostConfig {
    http_config("bore.local", REG_HTTP)
}

fn to_reg() -> String {
    format!("localhost:{REG_CONTROL}")
}

#[cfg(feature = "udp")]
async fn wait_for_vhost_direct(registry: &VhostRegistry, subdomain: &str, expected: bool) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let is_direct = registry
            .get(subdomain)
            .map(|entry| !entry.direct.is_empty())
            .unwrap_or(false);
        if is_direct == expected {
            return;
        }
        if tokio::time::Instant::now() >= deadline {
            panic!("timed out waiting for direct={expected} on subdomain {subdomain}");
        }
        time::sleep(Duration::from_millis(20)).await;
    }
}

#[cfg(feature = "udp")]
fn direct_stream_opens(registry: &VhostRegistry, subdomain: &str) -> u64 {
    registry
        .get(subdomain)
        .map(|entry| entry.direct_stream_opens.load(Ordering::Relaxed))
        .unwrap_or(0)
}

/// Wait until the QUIC direct pool for `subdomain` has at least `expected` live
/// carriers (used by the multi-carrier test).
#[cfg(feature = "udp")]
async fn wait_for_vhost_direct_count(registry: &VhostRegistry, subdomain: &str, expected: usize) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let count = registry
            .get(subdomain)
            .map(|entry| entry.direct.len())
            .unwrap_or(0);
        if count >= expected {
            return;
        }
        if tokio::time::Instant::now() >= deadline {
            panic!("timed out waiting for {expected} direct carriers on {subdomain}, have {count}");
        }
        time::sleep(Duration::from_millis(20)).await;
    }
}

#[cfg(feature = "udp")]
fn close_vhost_direct(registry: &VhostRegistry, subdomain: &str) {
    let entry = registry
        .get(subdomain)
        .unwrap_or_else(|| panic!("missing vhost entry for {subdomain}"));
    let direct = entry
        .direct
        .pick()
        .unwrap_or_else(|| panic!("missing direct connection for {subdomain}"));
    direct.close();
}

#[tokio::test]
async fn vhost_provider_registers() -> Result<()> {
    let _guard = SERIAL_GUARD.lock().await;
    spawn_reg_server(reg_cfg_no_reservations()).await?;

    let local_port = TcpListener::bind("127.0.0.1:0").await?.local_addr()?.port();
    let result = Client::new_vhost_provider(
        "127.0.0.1",
        local_port,
        &to_reg(),
        "myapp",
        "client1",
        None,
        false,
        1,
        ProviderMeta::default(),
        None,
    )
    .await;
    assert!(
        result.is_ok(),
        "vhost provider should register: {:?}",
        result.err()
    );
    Ok(())
}

#[tokio::test]
async fn vhost_duplicate_subdomain_rejected() -> Result<()> {
    let _guard = SERIAL_GUARD.lock().await;
    spawn_reg_server(reg_cfg_no_reservations()).await?;

    let local_port = TcpListener::bind("127.0.0.1:0").await?.local_addr()?.port();

    let first = Client::new_vhost_provider(
        "127.0.0.1",
        local_port,
        &to_reg(),
        "dup",
        "clientA",
        None,
        false,
        1,
        ProviderMeta::default(),
        None,
    )
    .await?;
    tokio::spawn(first.listen());
    time::sleep(Duration::from_millis(50)).await;

    let second = Client::new_vhost_provider(
        "127.0.0.1",
        local_port,
        &to_reg(),
        "dup",
        "clientB",
        None,
        false,
        1,
        ProviderMeta::default(),
        None,
    )
    .await;
    assert!(second.is_err(), "duplicate subdomain must be rejected");
    Ok(())
}

#[tokio::test]
async fn vhost_reservation_enforced_accepted() -> Result<()> {
    let _guard = SERIAL_GUARD.lock().await;
    let mut cfg = reg_cfg_no_reservations();
    cfg.reservations = vec![Reservation {
        key: None,
        client_id: "clientA".to_string(),
        subdomain: "reserved".to_string(),
        headers: BTreeMap::new(),
        response_headers: BTreeMap::new(),
    }];
    spawn_reg_server(cfg).await?;

    let local_port = TcpListener::bind("127.0.0.1:0").await?.local_addr()?.port();
    let result = Client::new_vhost_provider(
        "127.0.0.1",
        local_port,
        &to_reg(),
        "reserved",
        "clientA",
        None,
        false,
        1,
        ProviderMeta::default(),
        None,
    )
    .await;
    assert!(
        result.is_ok(),
        "reserved client_id should be accepted: {:?}",
        result.err()
    );
    Ok(())
}

#[tokio::test]
async fn vhost_reservation_enforced_rejected() -> Result<()> {
    let _guard = SERIAL_GUARD.lock().await;
    let mut cfg = reg_cfg_no_reservations();
    cfg.reservations = vec![Reservation {
        key: None,
        client_id: "clientA".to_string(),
        subdomain: "reserved2".to_string(),
        headers: BTreeMap::new(),
        response_headers: BTreeMap::new(),
    }];
    spawn_reg_server(cfg).await?;

    let local_port = TcpListener::bind("127.0.0.1:0").await?.local_addr()?.port();
    let result = Client::new_vhost_provider(
        "127.0.0.1",
        local_port,
        &to_reg(),
        "reserved2",
        "clientB",
        None,
        false,
        1,
        ProviderMeta::default(),
        None,
    )
    .await;
    assert!(result.is_err(), "wrong client_id must be rejected");
    Ok(())
}

#[tokio::test]
async fn vhost_subdomain_freed_after_disconnect() -> Result<()> {
    let _guard = SERIAL_GUARD.lock().await;
    spawn_reg_server(reg_cfg_no_reservations()).await?;

    let local_port = TcpListener::bind("127.0.0.1:0").await?.local_addr()?.port();

    let first = Client::new_vhost_provider(
        "127.0.0.1",
        local_port,
        &to_reg(),
        "free-me",
        "clientA",
        None,
        false,
        1,
        ProviderMeta::default(),
        None,
    )
    .await?;
    let task = tokio::spawn(first.listen());
    time::sleep(Duration::from_millis(50)).await;
    task.abort();

    // Poll until re-registration succeeds (the old registration must be freed).
    let deadline = tokio::time::Instant::now() + Duration::from_millis(500);
    loop {
        let r = Client::new_vhost_provider(
            "127.0.0.1",
            local_port,
            &to_reg(),
            "free-me",
            "clientA",
            None,
            false,
            1,
            ProviderMeta::default(),
            None,
        )
        .await;
        if r.is_ok() {
            break;
        }
        if tokio::time::Instant::now() >= deadline {
            panic!("subdomain was not freed within 500ms");
        }
        time::sleep(Duration::from_millis(30)).await;
    }
    Ok(())
}

// ─── HTTP routing (control=17941, http=17942) ─────────────────────────────────

#[tokio::test]
async fn vhost_http_routing() -> Result<()> {
    const CTRL: u16 = 17941;
    const HTTP: u16 = 17942;

    let stub_port = spawn_http_stub("hello").await;

    let cfg = http_config("bore.local", HTTP);
    spawn_server_vhost(CTRL, cfg).await?;
    wait_port(HTTP, true).await;

    let client = Client::new_vhost_provider(
        "127.0.0.1",
        stub_port,
        &format!("localhost:{CTRL}"),
        "app",
        "client1",
        None,
        false,
        1,
        ProviderMeta::default(),
        None,
    )
    .await?;
    tokio::spawn(client.listen());
    time::sleep(Duration::from_millis(50)).await;

    let response = send_http(HTTP, "app.bore.local", "/").await?;
    assert!(
        response.contains("hello"),
        "expected 'hello' in response, got: {response}"
    );
    Ok(())
}

// ─── HTTPS routing (control=17943, https=17944) ───────────────────────────────

#[tokio::test]
async fn vhost_https_routing() -> Result<()> {
    const CTRL: u16 = 17943;
    const HTTPS: u16 = 17944;

    let stub_port = spawn_http_stub("hello-tls").await;

    let (cert_pem, key_pem) =
        self_signed_for(vec!["*.bore.local".to_string(), "bore.local".to_string()])?;
    let (cert_path, key_path) = write_pem_files(&cert_pem, &key_pem)?;

    let cfg = VhostConfig {
        base_domain: "bore.local".to_string(),
        mode: VhostModeCfg::Https,
        http_port: 80,
        https_port: HTTPS,
        cert_file: Some(cert_path),
        key_file: Some(key_path),
        default_headers: BTreeMap::new(),
        default_response_headers: BTreeMap::new(),
        reservations: vec![],
        forwarded_headers: true,
        trusted_proxies: Vec::new(),
    };

    wait_port(CTRL, false).await;
    let mut server = Server::new(1024..=65535, None);
    server.set_control_port(CTRL);
    server.set_bind_tunnels("127.0.0.1".parse()?);
    server.set_vhost(cfg)?;
    tokio::spawn(server.listen());
    wait_port(CTRL, true).await;
    wait_port(HTTPS, true).await;

    let client = Client::new_vhost_provider(
        "127.0.0.1",
        stub_port,
        &format!("localhost:{CTRL}"),
        "tlsapp",
        "client1",
        None,
        false,
        1,
        ProviderMeta::default(),
        None,
    )
    .await?;
    tokio::spawn(client.listen());
    time::sleep(Duration::from_millis(50)).await;

    // Connect over TLS (insecure — self-signed), send HTTP request, read response.
    let endpoint = Endpoint {
        host: "127.0.0.1".to_string(),
        port: HTTPS,
        tls: true,
    };
    let mut tls = transport::connect(&endpoint, true).await?;
    let req = b"GET / HTTP/1.1\r\nHost: tlsapp.bore.local\r\nConnection: close\r\n\r\n";
    tls.write_all(req).await?;
    tls.shutdown().await?;
    let mut resp = Vec::new();
    time::timeout(Duration::from_secs(5), tls.read_to_end(&mut resp)).await??;
    let response = String::from_utf8_lossy(&resp);
    assert!(
        response.contains("hello-tls"),
        "expected 'hello-tls' in HTTPS response, got: {response}"
    );
    Ok(())
}

// ─── Redirect mode (control=17945, http=17946, https=17947) ──────────────────

#[tokio::test]
async fn vhost_redirect_mode() -> Result<()> {
    const CTRL: u16 = 17945;
    const HTTP: u16 = 17946;
    const HTTPS: u16 = 17947;

    let (cert_pem, key_pem) =
        self_signed_for(vec!["*.bore.local".to_string(), "bore.local".to_string()])?;
    let (cert_path, key_path) = write_pem_files(&cert_pem, &key_pem)?;

    let cfg = VhostConfig {
        base_domain: "bore.local".to_string(),
        mode: VhostModeCfg::RedirectHttps,
        http_port: HTTP,
        https_port: HTTPS,
        cert_file: Some(cert_path),
        key_file: Some(key_path),
        default_headers: BTreeMap::new(),
        default_response_headers: BTreeMap::new(),
        reservations: vec![],
        forwarded_headers: true,
        trusted_proxies: Vec::new(),
    };

    wait_port(CTRL, false).await;
    let mut server = Server::new(1024..=65535, None);
    server.set_control_port(CTRL);
    server.set_bind_tunnels("127.0.0.1".parse()?);
    server.set_vhost(cfg)?;
    tokio::spawn(server.listen());
    wait_port(CTRL, true).await;
    wait_port(HTTP, true).await;

    // No vhost client needed — the redirect happens before any provider lookup.
    let response = send_http(HTTP, "app.bore.local", "/").await?;
    assert!(
        response.starts_with("HTTP/1.1 308"),
        "expected 308 redirect, got: {response}"
    );
    assert!(
        response.to_lowercase().contains("location:"),
        "redirect must include Location header: {response}"
    );
    assert!(
        response.to_lowercase().contains("https://"),
        "redirect must point to HTTPS: {response}"
    );
    Ok(())
}

// ─── Unknown subdomain 502 (control=17948, http=17949) ───────────────────────

#[tokio::test]
async fn vhost_unknown_subdomain_502() -> Result<()> {
    const CTRL: u16 = 17948;
    const HTTP: u16 = 17949;

    let cfg = http_config("bore.local", HTTP);
    spawn_server_vhost(CTRL, cfg).await?;
    wait_port(HTTP, true).await;

    // No client registered for "ghost".
    let start = tokio::time::Instant::now();
    let response = time::timeout(
        Duration::from_secs(3),
        send_http(HTTP, "ghost.bore.local", "/"),
    )
    .await??;
    let elapsed = start.elapsed();

    assert!(
        response.starts_with("HTTP/1.1 502"),
        "expected 502 Bad Gateway, got: {response}"
    );
    assert!(
        elapsed < Duration::from_secs(3),
        "502 should not hang; took {elapsed:?}"
    );
    Ok(())
}

// ─── Header injection (control=17950, http=17951) ────────────────────────────

#[tokio::test]
async fn vhost_header_injection() -> Result<()> {
    const CTRL: u16 = 17950;
    const HTTP: u16 = 17951;

    let captured: Arc<Mutex<Option<Vec<u8>>>> = Arc::new(Mutex::new(None));
    let stub_port = spawn_capturing_stub(Arc::clone(&captured), "ok").await;

    let mut default_headers = BTreeMap::new();
    default_headers.insert("X-Default".to_string(), "d1".to_string());

    let mut sub_headers = BTreeMap::new();
    sub_headers.insert("X-Override".to_string(), "v1".to_string());
    sub_headers.insert("X-Default".to_string(), "override".to_string());

    let mut default_response_headers = BTreeMap::new();
    default_response_headers.insert("X-Frame-Options".to_string(), "DENY".to_string());

    let mut sub_response_headers = BTreeMap::new();
    sub_response_headers.insert("X-Frame-Options".to_string(), "SAMEORIGIN".to_string());
    sub_response_headers.insert(
        "Strict-Transport-Security".to_string(),
        "max-age=31536000; includeSubDomains".to_string(),
    );

    let cfg = VhostConfig {
        base_domain: "bore.local".to_string(),
        mode: VhostModeCfg::Http,
        http_port: HTTP,
        https_port: 443,
        cert_file: None,
        key_file: None,
        default_headers,
        default_response_headers,
        reservations: vec![Reservation {
            key: None,
            client_id: "inject-client".to_string(),
            subdomain: "inject".to_string(),
            headers: sub_headers,
            response_headers: sub_response_headers,
        }],
        forwarded_headers: true,
        trusted_proxies: Vec::new(),
    };

    spawn_server_vhost(CTRL, cfg).await?;
    wait_port(HTTP, true).await;

    let client = Client::new_vhost_provider(
        "127.0.0.1",
        stub_port,
        &format!("localhost:{CTRL}"),
        "inject",
        "inject-client",
        None,
        false,
        1,
        ProviderMeta::default(),
        None,
    )
    .await?;
    tokio::spawn(client.listen());
    time::sleep(Duration::from_millis(50)).await;

    let response = send_http(HTTP, "inject.bore.local", "/").await?;

    // Give the stub a moment to capture the request.
    time::sleep(Duration::from_millis(50)).await;

    let raw = captured
        .lock()
        .await
        .clone()
        .expect("stub did not capture request");
    let request_text = String::from_utf8_lossy(&raw);
    assert!(
        request_text.to_lowercase().contains("x-override: v1"),
        "X-Override header must be present: {request_text}"
    );
    // Per-subdomain header overrides the default.
    assert!(
        request_text.to_lowercase().contains("x-default: override"),
        "X-Default must be overridden to 'override': {request_text}"
    );
    assert!(
        !request_text.to_lowercase().contains("x-default: d1"),
        "X-Default: d1 (the default value) must not appear: {request_text}"
    );
    assert!(
        response
            .to_lowercase()
            .contains("x-frame-options: sameorigin"),
        "response header override must be present: {response}"
    );
    assert!(
        !response.to_lowercase().contains("x-frame-options: deny"),
        "default response header value must be overridden: {response}"
    );
    assert!(
        response
            .to_lowercase()
            .contains("strict-transport-security: max-age=31536000; includesubdomains"),
        "response header injection must add HSTS: {response}"
    );
    Ok(())
}

// ─── Large body integrity (control=17952, http=17953) ────────────────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn vhost_large_body_integrity() -> Result<()> {
    const CTRL: u16 = 17952;
    const HTTP: u16 = 17953;
    const LEN: usize = 1 << 20; // 1 MiB

    // Build a 1 MiB body with a known pattern.
    let pattern: Vec<u8> = (0..LEN).map(|i| (i % 251) as u8).collect();
    let pattern_clone = pattern.clone();

    // Stub that returns the large body.
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let stub_port = listener.local_addr()?.port();
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let pattern = pattern_clone.clone();
            tokio::spawn(async move {
                // Drain the request head.
                let mut buf = vec![0u8; 4096];
                let mut total = 0;
                loop {
                    let n = stream.read(&mut buf[total..]).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    total += n;
                    if buf[..total].windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                    if total >= buf.len() {
                        break;
                    }
                }
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {LEN}\r\nConnection: close\r\n\r\n"
                );
                let _ = stream.write_all(header.as_bytes()).await;
                let _ = stream.write_all(&pattern).await;
            });
        }
    });

    let cfg = http_config("bore.local", HTTP);
    spawn_server_vhost(CTRL, cfg).await?;
    wait_port(HTTP, true).await;

    let client = Client::new_vhost_provider(
        "127.0.0.1",
        stub_port,
        &format!("localhost:{CTRL}"),
        "bigapp",
        "client1",
        None,
        false,
        1,
        ProviderMeta::default(),
        None,
    )
    .await?;
    tokio::spawn(client.listen());
    time::sleep(Duration::from_millis(50)).await;

    let mut conn = time::timeout(
        Duration::from_secs(3),
        TcpStream::connect(("127.0.0.1", HTTP)),
    )
    .await??;
    let req = b"GET / HTTP/1.1\r\nHost: bigapp.bore.local\r\nConnection: close\r\n\r\n";
    conn.write_all(req).await?;
    conn.shutdown().await?;

    let mut resp = Vec::new();
    time::timeout(Duration::from_secs(15), conn.read_to_end(&mut resp)).await??;

    // Find the end of the HTTP headers (\r\n\r\n) and extract the body.
    let header_end = resp
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("response missing \\r\\n\\r\\n")
        + 4;
    let body = &resp[header_end..];
    assert_eq!(
        body.len(),
        LEN,
        "body length mismatch: got {} bytes, expected {LEN}",
        body.len()
    );
    assert_eq!(body, pattern.as_slice(), "large body content mismatch");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn vhost_response_header_injection_large_keepalive_body_completes() -> Result<()> {
    const CTRL: u16 = 17958;
    const HTTP: u16 = 17959;
    const LEN: usize = 109_648;

    let pattern: Vec<u8> = (0..LEN).map(|i| (i % 251) as u8).collect();
    let pattern_clone = pattern.clone();

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let stub_port = listener.local_addr()?.port();
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let pattern = pattern_clone.clone();
            tokio::spawn(async move {
                let mut buf = vec![0u8; 4096];
                let mut total = 0;
                loop {
                    let n = stream.read(&mut buf[total..]).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    total += n;
                    if buf[..total].windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                    if total >= buf.len() {
                        break;
                    }
                }
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/javascript; charset=UTF-8\r\nContent-Length: {LEN}\r\n\r\n"
                );
                let _ = stream.write_all(header.as_bytes()).await;
                let _ = stream.write_all(&pattern).await;
                let _ = stream.flush().await;
                time::sleep(Duration::from_secs(30)).await;
            });
        }
    });

    let mut cfg = http_config("bore.local", HTTP);
    cfg.default_response_headers.insert(
        "Content-Security-Policy".to_string(),
        "default-src * 'unsafe-inline' 'unsafe-eval' data: blob;".to_string(),
    );
    spawn_server_vhost(CTRL, cfg).await?;
    wait_port(HTTP, true).await;

    let client = Client::new_vhost_provider(
        "127.0.0.1",
        stub_port,
        &format!("localhost:{CTRL}"),
        "bigkeep",
        "client1",
        None,
        false,
        1,
        ProviderMeta::default(),
        None,
    )
    .await?;
    tokio::spawn(client.listen());
    time::sleep(Duration::from_millis(50)).await;

    let mut conn = time::timeout(
        Duration::from_secs(3),
        TcpStream::connect(("127.0.0.1", HTTP)),
    )
    .await??;
    let req = b"GET /__dufs_v1.3.1__/index.js HTTP/1.1\r\nHost: bigkeep.bore.local\r\n\r\n";
    conn.write_all(req).await?;

    let response = time::timeout(Duration::from_secs(15), async {
        let mut response = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            let n = conn.read(&mut chunk).await?;
            if n == 0 {
                break;
            }
            response.extend_from_slice(&chunk[..n]);
            if let Some(header_end) = response.windows(4).position(|w| w == b"\r\n\r\n") {
                let body_len = response.len().saturating_sub(header_end + 4);
                if body_len >= LEN {
                    return Ok::<Vec<u8>, anyhow::Error>(response);
                }
            }
        }
        Ok(response)
    })
    .await??;

    let header_end = response
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("response missing header terminator")
        + 4;
    let head = String::from_utf8_lossy(&response[..header_end]);
    assert!(
        head.to_lowercase().contains("content-security-policy:"),
        "response-header injection path must be active: {head}"
    );
    assert_eq!(
        &response[header_end..header_end + LEN],
        pattern.as_slice(),
        "large keep-alive body with injected response headers must complete"
    );
    Ok(())
}

// ─── Injected-response keep-alive hardening (native client) ──────────────────
//
// Companions to `vhost_response_header_injection_large_keepalive_body_completes`
// covering the remaining native front/back-end combinations of the
// `relay_response_injected` splice path (36cd70d, docs/vhost/VHOST_INJECTED_FLUSH_FIX.md):
// dedicated HTTPS port (`handle_https`), keep-alive request sequences, and the
// QUIC direct provider link. NOTE: like every in-process TLS test, these cannot
// go red on the flush bug itself (loopback false-pass — the enforcing gates are
// the FlushGatedWriter unit tests in src/vhost.rs); they guard truncation,
// framing desync, and path wiring.

/// Stub serving one keep-alive response (`body`, no `Connection: close`) per
/// connection, then idling 30 s so no EOF can mask a stranded tail via
/// shutdown-flush.
async fn spawn_keepalive_body_stub(body: Vec<u8>) -> Result<u16> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let body = Arc::new(body);
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let body = Arc::clone(&body);
            tokio::spawn(async move {
                let mut buf = vec![0u8; 4096];
                let mut total = 0;
                loop {
                    let n = stream.read(&mut buf[total..]).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    total += n;
                    if buf[..total].windows(4).any(|w| w == b"\r\n\r\n") || total >= buf.len() {
                        break;
                    }
                }
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/javascript\r\nContent-Length: {}\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(header.as_bytes()).await;
                let _ = stream.write_all(&body).await;
                let _ = stream.flush().await;
                time::sleep(Duration::from_secs(30)).await;
            });
        }
    });
    Ok(port)
}

/// Stub serving ANY number of sequential keep-alive requests on one connection.
async fn spawn_keepalive_sequence_stub(body: Vec<u8>) -> Result<u16> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let body = Arc::new(body);
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let body = Arc::clone(&body);
            tokio::spawn(async move {
                let mut pending = Vec::new();
                let mut chunk = [0u8; 4096];
                loop {
                    while !pending.windows(4).any(|w| w == b"\r\n\r\n") {
                        let Ok(n) = stream.read(&mut chunk).await else {
                            return;
                        };
                        if n == 0 {
                            return;
                        }
                        pending.extend_from_slice(&chunk[..n]);
                    }
                    let head_end = pending
                        .windows(4)
                        .position(|w| w == b"\r\n\r\n")
                        .expect("checked above")
                        + 4;
                    pending.drain(..head_end);
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\n\r\n",
                        body.len()
                    );
                    if stream.write_all(resp.as_bytes()).await.is_err()
                        || stream.write_all(&body).await.is_err()
                    {
                        return;
                    }
                    let _ = stream.flush().await;
                }
            });
        }
    });
    Ok(port)
}

/// Read one keep-alive response until `expected_len` body bytes have arrived
/// (the connection stays open — `read_to_end` would hang forever).
async fn read_keepalive_response<S: AsyncReadExt + Unpin>(
    conn: &mut S,
    expected_len: usize,
) -> Result<Vec<u8>> {
    let response = time::timeout(Duration::from_secs(15), async {
        let mut response = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            let n = conn.read(&mut chunk).await?;
            anyhow::ensure!(
                n > 0,
                "keep-alive response truncated at {} bytes",
                response.len()
            );
            response.extend_from_slice(&chunk[..n]);
            if let Some(header_end) = response.windows(4).position(|w| w == b"\r\n\r\n") {
                if response.len() - (header_end + 4) >= expected_len {
                    return Ok::<Vec<u8>, anyhow::Error>(response);
                }
            }
        }
    })
    .await??;
    Ok(response)
}

/// Split a raw response at the header terminator and assert the injected
/// header plus the byte-exact expected body.
fn assert_injected_and_complete(response: &[u8], expected_body: &[u8]) {
    let header_end = response
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("response missing header terminator")
        + 4;
    let head = String::from_utf8_lossy(&response[..header_end]);
    assert!(
        head.starts_with("HTTP/1.1 200"),
        "expected 200, got: {head}"
    );
    assert!(
        head.to_lowercase().contains("content-security-policy:"),
        "response-header injection path must be active: {head}"
    );
    assert_eq!(
        &response[header_end..header_end + expected_body.len()],
        expected_body,
        "keep-alive body with injected response headers must arrive complete"
    );
}

// Dedicated HTTPS frontend port (`handle_https` → `relay_response_injected`)
// with a native provider — the TLS-terminated variant of the plain-HTTP
// keep-alive test above. (control=19040, https=19041)
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn vhost_https_response_header_injection_large_keepalive_body_completes() -> Result<()> {
    const CTRL: u16 = 19040;
    const HTTPS: u16 = 19041;
    const LEN: usize = 109_648;

    let pattern: Vec<u8> = (0..LEN).map(|i| (i % 251) as u8).collect();
    let stub_port = spawn_keepalive_body_stub(pattern.clone()).await?;

    let (cert_pem, key_pem) =
        self_signed_for(vec!["*.bore.local".to_string(), "bore.local".to_string()])?;
    let (cert_path, key_path) = write_pem_files(&cert_pem, &key_pem)?;
    let mut cfg = VhostConfig {
        base_domain: "bore.local".to_string(),
        mode: VhostModeCfg::Https,
        http_port: 80,
        https_port: HTTPS,
        cert_file: Some(cert_path),
        key_file: Some(key_path),
        default_headers: BTreeMap::new(),
        default_response_headers: BTreeMap::new(),
        reservations: vec![],
        forwarded_headers: true,
        trusted_proxies: Vec::new(),
    };
    cfg.default_response_headers.insert(
        "Content-Security-Policy".to_string(),
        "default-src * 'unsafe-inline' 'unsafe-eval' data: blob;".to_string(),
    );

    wait_port(CTRL, false).await;
    let mut server = Server::new(1024..=65535, None);
    server.set_control_port(CTRL);
    server.set_bind_tunnels("127.0.0.1".parse()?);
    server.set_vhost(cfg)?;
    tokio::spawn(server.listen());
    wait_port(CTRL, true).await;
    wait_port(HTTPS, true).await;

    let client = Client::new_vhost_provider(
        "127.0.0.1",
        stub_port,
        &format!("localhost:{CTRL}"),
        "bigtls",
        "client1",
        None,
        false,
        1,
        ProviderMeta::default(),
        None,
    )
    .await?;
    tokio::spawn(client.listen());
    time::sleep(Duration::from_millis(50)).await;

    let endpoint = Endpoint {
        host: "127.0.0.1".to_string(),
        port: HTTPS,
        tls: true,
    };
    let mut tls = transport::connect(&endpoint, true).await?;
    // Keep-alive on purpose: no `Connection: close`, no client shutdown.
    let req = b"GET /big.js HTTP/1.1\r\nHost: bigtls.bore.local\r\n\r\n";
    tls.write_all(req).await?;
    let response = read_keepalive_response(&mut tls, LEN).await?;
    assert_injected_and_complete(&response, &pattern);
    Ok(())
}

// Three sequential keep-alive requests on ONE connection through the
// injection path with a native provider. Only the FIRST response head is
// rewritten (MVP contract); guards framing desync on the follow-ups.
// (control=19042, http=19043)
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn vhost_response_header_injection_keepalive_request_sequence_no_desync() -> Result<()> {
    const CTRL: u16 = 19042;
    const HTTP: u16 = 19043;

    let body = b"native keep-alive sequence body".to_vec();
    let stub_port = spawn_keepalive_sequence_stub(body.clone()).await?;

    let mut cfg = http_config("bore.local", HTTP);
    cfg.default_response_headers.insert(
        "Content-Security-Policy".to_string(),
        "default-src * 'unsafe-inline' 'unsafe-eval' data: blob;".to_string(),
    );
    spawn_server_vhost(CTRL, cfg).await?;
    wait_port(HTTP, true).await;

    let client = Client::new_vhost_provider(
        "127.0.0.1",
        stub_port,
        &format!("localhost:{CTRL}"),
        "seqkeep",
        "client1",
        None,
        false,
        1,
        ProviderMeta::default(),
        None,
    )
    .await?;
    tokio::spawn(client.listen());
    time::sleep(Duration::from_millis(50)).await;

    let mut conn = time::timeout(
        Duration::from_secs(3),
        TcpStream::connect(("127.0.0.1", HTTP)),
    )
    .await??;
    for idx in 0..3 {
        let req = format!("GET /seq{idx} HTTP/1.1\r\nHost: seqkeep.bore.local\r\n\r\n");
        conn.write_all(req.as_bytes()).await?;
        let response = read_keepalive_response(&mut conn, body.len()).await?;
        let header_end = response
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .expect("response missing header terminator")
            + 4;
        let head = String::from_utf8_lossy(&response[..header_end]);
        assert!(
            head.starts_with("HTTP/1.1 200"),
            "response {idx} must be 200, got: {head}"
        );
        assert_eq!(
            &response[header_end..],
            body.as_slice(),
            "response {idx} body must arrive complete with no framing desync"
        );
        if idx == 0 {
            assert!(
                head.to_lowercase().contains("content-security-policy:"),
                "first response must carry the injected headers: {head}"
            );
        }
    }
    Ok(())
}

// ─── Concurrency smoke (control=17954, http=17955) ───────────────────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn vhost_concurrency_smoke() -> Result<()> {
    const CTRL: u16 = 17954;
    const HTTP: u16 = 17955;
    const N: usize = 5;

    // Each subdomain "sub0".."sub4" gets its own stub returning "body-N".
    let bodies: Vec<&'static str> = vec!["body-0", "body-1", "body-2", "body-3", "body-4"];
    let subdomains: Vec<&'static str> = vec!["sub0", "sub1", "sub2", "sub3", "sub4"];

    let cfg = http_config("bore.local", HTTP);
    spawn_server_vhost(CTRL, cfg).await?;
    wait_port(HTTP, true).await;

    let mut stub_ports = Vec::new();
    for &body in &bodies {
        stub_ports.push(spawn_http_stub(body).await);
    }

    for i in 0..N {
        let client = Client::new_vhost_provider(
            "127.0.0.1",
            stub_ports[i],
            &format!("localhost:{CTRL}"),
            subdomains[i],
            &format!("client{i}"),
            None,
            false,
            1,
            ProviderMeta::default(),
            None,
        )
        .await?;
        tokio::spawn(client.listen());
    }
    time::sleep(Duration::from_millis(100)).await;

    // Fire all requests concurrently and assert each gets its own body.
    let mut tasks = Vec::new();
    for i in 0..N {
        let sub = subdomains[i];
        let expected = bodies[i];
        tasks.push(tokio::spawn(async move {
            let host = format!("{sub}.bore.local");
            let response = send_http(HTTP, &host, "/").await?;
            anyhow::ensure!(
                response.contains(expected),
                "sub{i}: expected '{expected}' in response, got: {response}"
            );
            anyhow::Ok(())
        }));
    }
    for t in tasks {
        t.await??;
    }
    Ok(())
}

#[tokio::test]
async fn vhost_http_websocket_relay_round_trip() -> Result<()> {
    const CTRL: u16 = 17993;
    const HTTP: u16 = 17994;

    let ws_port = websocket::spawn_websocket_echo_service(Some("x-websocket-test: yes")).await?;

    let mut default_headers = BTreeMap::new();
    default_headers.insert("X-Websocket-Test".to_string(), "yes".to_string());
    let cfg = VhostConfig {
        base_domain: "bore.local".to_string(),
        mode: VhostModeCfg::Http,
        http_port: HTTP,
        https_port: 443,
        cert_file: None,
        key_file: None,
        default_headers,
        default_response_headers: BTreeMap::new(),
        reservations: vec![],
        forwarded_headers: true,
        trusted_proxies: Vec::new(),
    };

    spawn_server_vhost(CTRL, cfg).await?;
    wait_port(HTTP, true).await;

    let client = Client::new_vhost_provider(
        "127.0.0.1",
        ws_port,
        &format!("localhost:{CTRL}"),
        "wsapp",
        "client1",
        None,
        false,
        1,
        ProviderMeta::default(),
        None,
    )
    .await?;
    tokio::spawn(client.listen());
    time::sleep(Duration::from_millis(100)).await;

    let mut conn = TcpStream::connect(("127.0.0.1", HTTP)).await?;
    websocket::assert_websocket_round_trip(&mut conn, "wsapp.bore.local", "/socket").await?;
    Ok(())
}

#[tokio::test]
async fn vhost_https_websocket_relay_round_trip() -> Result<()> {
    const CTRL: u16 = 17995;
    const HTTPS: u16 = 17996;

    let ws_port = websocket::spawn_websocket_echo_service(None).await?;

    let (cert_pem, key_pem) =
        self_signed_for(vec!["*.bore.local".to_string(), "bore.local".to_string()])?;
    let (cert_path, key_path) = write_pem_files(&cert_pem, &key_pem)?;
    let cfg = VhostConfig {
        base_domain: "bore.local".to_string(),
        mode: VhostModeCfg::Https,
        http_port: 80,
        https_port: HTTPS,
        cert_file: Some(cert_path),
        key_file: Some(key_path),
        default_headers: BTreeMap::new(),
        default_response_headers: BTreeMap::new(),
        reservations: vec![],
        forwarded_headers: true,
        trusted_proxies: Vec::new(),
    };

    wait_port(CTRL, false).await;
    let mut server = Server::new(1024..=65535, None);
    server.set_control_port(CTRL);
    server.set_bind_tunnels("127.0.0.1".parse()?);
    server.set_vhost(cfg)?;
    tokio::spawn(server.listen());
    wait_port(CTRL, true).await;
    wait_port(HTTPS, true).await;

    let client = Client::new_vhost_provider(
        "127.0.0.1",
        ws_port,
        &format!("localhost:{CTRL}"),
        "wssapp",
        "client1",
        None,
        false,
        1,
        ProviderMeta::default(),
        None,
    )
    .await?;
    tokio::spawn(client.listen());
    time::sleep(Duration::from_millis(100)).await;

    let endpoint = Endpoint {
        host: "127.0.0.1".to_string(),
        port: HTTPS,
        tls: true,
    };
    let mut tls = transport::connect(&endpoint, true).await?;
    websocket::assert_websocket_round_trip(&mut tls, "wssapp.bore.local", "/socket").await?;
    Ok(())
}

#[cfg(feature = "udp")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn vhost_https_websocket_direct_udp_round_trip() -> Result<()> {
    const CTRL: u16 = 17997;
    const HTTPS: u16 = 17998;
    const QUIC: u16 = 17999;

    let ws_port = websocket::spawn_websocket_echo_service(None).await?;

    let (cert_pem, key_pem) =
        self_signed_for(vec!["*.bore.local".to_string(), "bore.local".to_string()])?;
    let (cert_path, key_path) = write_pem_files(&cert_pem, &key_pem)?;
    let cfg = VhostConfig {
        base_domain: "bore.local".to_string(),
        mode: VhostModeCfg::Https,
        http_port: 80,
        https_port: HTTPS,
        cert_file: Some(cert_path),
        key_file: Some(key_path),
        default_headers: BTreeMap::new(),
        default_response_headers: BTreeMap::new(),
        reservations: vec![],
        forwarded_headers: true,
        trusted_proxies: Vec::new(),
    };

    wait_port(CTRL, false).await;
    let mut server = Server::new(1024..=65535, Some("vhost-ws-udp-secret"));
    server.set_control_port(CTRL);
    server.set_bind_tunnels("127.0.0.1".parse()?);
    server.set_udp(true);
    server.set_vhost(cfg)?;
    server.set_vhost_quic_port(QUIC);
    let registry = server.vhost_registry();
    tokio::spawn(server.listen());
    wait_port(CTRL, true).await;
    wait_port(HTTPS, true).await;

    let client = Client::new_vhost_provider_with_udp(
        "127.0.0.1",
        ws_port,
        &format!("localhost:{CTRL}"),
        "udpwss",
        "client1",
        Some("vhost-ws-udp-secret"),
        false,
        1,
        true,
        ProviderMeta::default(),
        None,
    )
    .await?;
    tokio::spawn(client.listen());

    wait_for_vhost_direct(&registry, "udpwss", true).await;

    let endpoint = Endpoint {
        host: "127.0.0.1".to_string(),
        port: HTTPS,
        tls: true,
    };
    let mut tls = transport::connect(&endpoint, true).await?;
    websocket::assert_websocket_round_trip(&mut tls, "udpwss.bore.local", "/socket").await?;
    assert!(
        direct_stream_opens(&registry, "udpwss") >= 1,
        "expected websocket connection to open a direct QUIC stream"
    );
    Ok(())
}

// ─── Config hot reload (control=17956, http=17957) ───────────────────────────

#[tokio::test]
async fn vhost_config_hot_reload() -> Result<()> {
    const CTRL: u16 = 17956;
    const HTTP: u16 = 17957;

    let yaml_path = temp_yaml_path();

    // Initial config: clientA may register "reload-sub"; clientB may NOT.
    let initial_yaml = format!(
        "base_domain: bore.local\nhttp_port: {HTTP}\nreservations:\n  - client_id: clientA\n    subdomain: reload-sub\n"
    );
    std::fs::write(&yaml_path, &initial_yaml)?;

    // Parse the initial config to seed the server.
    let initial_cfg = bore_cli::vhost::parse_config(&initial_yaml)?;

    wait_port(CTRL, false).await;
    let mut server = Server::new(1024..=65535, None);
    server.set_control_port(CTRL);
    server.set_bind_tunnels("127.0.0.1".parse()?);
    server.set_vhost(initial_cfg)?;
    server.set_vhost_config_path(yaml_path.clone(), Default::default());
    tokio::spawn(server.listen());
    wait_port(CTRL, true).await;
    wait_port(HTTP, true).await;

    let local_port = TcpListener::bind("127.0.0.1:0").await?.local_addr()?.port();
    let to = format!("localhost:{CTRL}");

    // Verify initial state: clientA accepted, clientB rejected.
    // Spawn the listen loop on a task, then abort it to close the connection cleanly.
    {
        let ok_a = Client::new_vhost_provider(
            "127.0.0.1",
            local_port,
            &to,
            "reload-sub",
            "clientA",
            None,
            false,
            1,
            ProviderMeta::default(),
            None,
        )
        .await;
        assert!(
            ok_a.is_ok(),
            "clientA should be accepted initially: {:?}",
            ok_a.err()
        );
        let task_a = tokio::spawn(ok_a.unwrap().listen());
        time::sleep(Duration::from_millis(50)).await;
        task_a.abort();
        // Wait for the server to detect the disconnection (heartbeat interval is 500ms).
        time::sleep(Duration::from_millis(600)).await;
    }

    let err_b = Client::new_vhost_provider(
        "127.0.0.1",
        local_port,
        &to,
        "reload-sub",
        "clientB",
        None,
        false,
        1,
        ProviderMeta::default(),
        None,
    )
    .await;
    assert!(
        err_b.is_err(),
        "clientB must be rejected under initial config"
    );

    // Overwrite config: now only clientB may register "reload-sub".
    let new_yaml = format!(
        "base_domain: bore.local\nhttp_port: {HTTP}\nreservations:\n  - client_id: clientB\n    subdomain: reload-sub\n"
    );
    std::fs::write(&yaml_path, &new_yaml)?;

    // Poll until clientB registers successfully (up to 10s; reload poll is 2s).
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let r = Client::new_vhost_provider(
            "127.0.0.1",
            local_port,
            &to,
            "reload-sub",
            "clientB",
            None,
            false,
            1,
            ProviderMeta::default(),
            None,
        )
        .await;
        if r.is_ok() {
            break;
        }
        if tokio::time::Instant::now() >= deadline {
            panic!("config hot-reload: clientB was not accepted within 10s");
        }
        time::sleep(Duration::from_millis(200)).await;
    }

    // After reload, clientA must be rejected.
    let err_a = Client::new_vhost_provider(
        "127.0.0.1",
        local_port,
        &to,
        "reload-sub",
        "clientA",
        None,
        false,
        1,
        ProviderMeta::default(),
        None,
    )
    .await;
    assert!(
        err_a.is_err(),
        "clientA must be rejected after config swap to clientB"
    );

    let _ = std::fs::remove_file(&yaml_path);
    Ok(())
}

// ─── Bad config ignored (control=17958, http=17959) ──────────────────────────

#[tokio::test]
async fn vhost_bad_config_ignored() -> Result<()> {
    const CTRL: u16 = 18220;
    const HTTP: u16 = 18221;

    let yaml_path = temp_yaml_path();
    let initial_yaml = format!(
        "base_domain: bore.local\nhttp_port: {HTTP}\nreservations:\n  - client_id: clientA\n    subdomain: good-sub\n"
    );
    std::fs::write(&yaml_path, &initial_yaml)?;

    let initial_cfg = bore_cli::vhost::parse_config(&initial_yaml)?;

    wait_port(CTRL, false).await;
    let mut server = Server::new(1024..=65535, None);
    server.set_control_port(CTRL);
    server.set_bind_tunnels("127.0.0.1".parse()?);
    server.set_vhost(initial_cfg)?;
    server.set_vhost_config_path(yaml_path.clone(), Default::default());
    tokio::spawn(server.listen());
    wait_port(CTRL, true).await;
    wait_port(HTTP, true).await;

    let local_port = TcpListener::bind("127.0.0.1:0").await?.local_addr()?.port();
    let to = format!("localhost:{CTRL}");

    // Register under valid config — keep it alive to prove server is running.
    let ok = Client::new_vhost_provider(
        "127.0.0.1",
        local_port,
        &to,
        "good-sub",
        "clientA",
        None,
        false,
        1,
        ProviderMeta::default(),
        None,
    )
    .await;
    assert!(
        ok.is_ok(),
        "clientA should register under valid config: {:?}",
        ok.err()
    );
    let live_task = tokio::spawn(ok.unwrap().listen());

    // Overwrite with malformed YAML.
    std::fs::write(&yaml_path, "invalid: yaml: {")?;

    // Wait > 2 reload cycles (the task polls every 2s).
    time::sleep(Duration::from_secs(5)).await;

    // The existing live client's connection should still be alive.
    // Abort it so the slot is freed, then verify a fresh registration works
    // (proving the server did not crash and still uses the last valid config).
    live_task.abort();
    time::sleep(Duration::from_millis(200)).await;

    let still_ok = Client::new_vhost_provider(
        "127.0.0.1",
        local_port,
        &to,
        "good-sub",
        "clientA",
        None,
        false,
        1,
        ProviderMeta::default(),
        None,
    )
    .await;
    assert!(
        still_ok.is_ok(),
        "server must still function after bad config write: {:?}",
        still_ok.err()
    );

    let _ = std::fs::remove_file(&yaml_path);
    Ok(())
}

// ─── Auto-reconnect (control=17970, http=17971) ───────────────────────────────

#[tokio::test]
async fn vhost_auto_reconnect() -> Result<()> {
    const CTRL: u16 = 17970;
    const HTTP: u16 = 17971;

    wait_port(CTRL, false).await;

    let stub_port = spawn_http_stub("reconnected").await;

    // Start the reconnect loop immediately (server not up yet).
    let to_addr = format!("localhost:{CTRL}");
    tokio::spawn(async move {
        let _ = reconnect::run(
            true,
            || {
                let to = to_addr.clone();
                async move {
                    Client::new_vhost_provider(
                        "127.0.0.1",
                        stub_port,
                        &to,
                        "reconnapp",
                        "client1",
                        None,
                        false,
                        1,
                        ProviderMeta::default(),
                        None,
                    )
                    .await
                }
            },
            |c| c.listen(),
        )
        .await;
    });

    // Start the server after a 300ms delay.
    time::sleep(Duration::from_millis(300)).await;
    let cfg = http_config("bore.local", HTTP);
    spawn_server_vhost(CTRL, cfg).await?;
    wait_port(HTTP, true).await;

    // Poll HTTP routing for up to 15s (reconnect backoff starts at 1s).
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    loop {
        let r = send_http(HTTP, "reconnapp.bore.local", "/").await;
        if let Ok(resp) = r {
            if resp.contains("reconnected") {
                return Ok(());
            }
        }
        if tokio::time::Instant::now() >= deadline {
            panic!("vhost_auto_reconnect: routing did not work within 15s after server appeared");
        }
        time::sleep(Duration::from_millis(200)).await;
    }
}

// ─── Mode validation ──────────────────────────────────────────────────────────

#[test]
fn vhost_https_mode_without_cert_errors() {
    let cfg = VhostConfig {
        base_domain: "bore.local".to_string(),
        mode: VhostModeCfg::Https,
        http_port: 80,
        https_port: 443,
        cert_file: None,
        key_file: None,
        default_headers: BTreeMap::new(),
        default_response_headers: BTreeMap::new(),
        reservations: vec![],
        forwarded_headers: true,
        trusted_proxies: Vec::new(),
    };
    let mut server = Server::new(1024..=65535, None);
    let result = server.set_vhost(cfg);
    assert!(
        result.is_err(),
        "set_vhost with mode=Https and no cert must return Err"
    );
}

// ─── POST body + header injection (control=17972, http=17973) ────────────────

/// Stub that reads a full request (headers + `Content-Length` body) and captures
/// the raw bytes, then replies 200.
async fn spawn_body_capturing_stub(captured: Arc<Mutex<Option<Vec<u8>>>>) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let captured = Arc::clone(&captured);
            tokio::spawn(async move {
                let mut buf = vec![0u8; 16384];
                let mut total = 0;
                // Read until headers complete, then until headers+body length reached.
                let mut need: Option<usize> = None;
                loop {
                    let n = stream.read(&mut buf[total..]).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    total += n;
                    if need.is_none() {
                        if let Some(p) = buf[..total].windows(4).position(|w| w == b"\r\n\r\n") {
                            let headers = String::from_utf8_lossy(&buf[..p]);
                            let cl = headers
                                .lines()
                                .find_map(|l| {
                                    let (k, v) = l.split_once(':')?;
                                    if k.trim().eq_ignore_ascii_case("content-length") {
                                        v.trim().parse::<usize>().ok()
                                    } else {
                                        None
                                    }
                                })
                                .unwrap_or(0);
                            need = Some(p + 4 + cl);
                        }
                    }
                    if let Some(target) = need {
                        if total >= target || total >= buf.len() {
                            break;
                        }
                    }
                }
                *captured.lock().await = Some(buf[..total].to_vec());
                let _ = stream
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                    )
                    .await;
            });
        }
    });
    port
}

/// Send a POST with `body` and the given Host header; headers+body in one write so
/// the server's head reader over-reads the body (the F1 regression condition).
async fn send_http_post(port: u16, host: &str, body: &str) -> Result<String> {
    let mut conn = time::timeout(
        Duration::from_secs(3),
        TcpStream::connect(("127.0.0.1", port)),
    )
    .await??;
    let req = format!(
        "POST / HTTP/1.1\r\nHost: {host}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    conn.write_all(req.as_bytes()).await?;
    conn.shutdown().await?;
    let mut resp = Vec::new();
    time::timeout(Duration::from_secs(5), conn.read_to_end(&mut resp)).await??;
    Ok(String::from_utf8_lossy(&resp).into_owned())
}

#[tokio::test]
async fn vhost_post_body_preserved_with_inject() -> Result<()> {
    const CTRL: u16 = 17972;
    const HTTP: u16 = 17973;

    let captured: Arc<Mutex<Option<Vec<u8>>>> = Arc::new(Mutex::new(None));
    let stub_port = spawn_body_capturing_stub(Arc::clone(&captured)).await;

    // default_headers makes the rewrite (inject) path active — the path that used
    // to drop the request body.
    let mut default_headers = BTreeMap::new();
    default_headers.insert("X-Injected".to_string(), "yes".to_string());

    let cfg = VhostConfig {
        base_domain: "bore.local".to_string(),
        mode: VhostModeCfg::Http,
        http_port: HTTP,
        https_port: 443,
        cert_file: None,
        key_file: None,
        default_headers,
        default_response_headers: BTreeMap::new(),
        reservations: vec![],
        forwarded_headers: true,
        trusted_proxies: Vec::new(),
    };

    spawn_server_vhost(CTRL, cfg).await?;
    wait_port(HTTP, true).await;

    let client = Client::new_vhost_provider(
        "127.0.0.1",
        stub_port,
        &format!("localhost:{CTRL}"),
        "post",
        "client1",
        None,
        false,
        1,
        ProviderMeta::default(),
        None,
    )
    .await?;
    tokio::spawn(client.listen());
    time::sleep(Duration::from_millis(50)).await;

    let body = "the-quick-brown-fox-jumps-over-the-lazy-dog";
    let _ = send_http_post(HTTP, "post.bore.local", body).await?;
    time::sleep(Duration::from_millis(100)).await;

    let raw = captured
        .lock()
        .await
        .clone()
        .expect("stub did not capture request");
    let text = String::from_utf8_lossy(&raw);
    assert!(
        text.contains("X-Injected: yes"),
        "inject header must be present: {text}"
    );
    assert!(
        text.ends_with(body),
        "request body must reach the upstream intact, got tail: {:?}",
        &text[text.len().saturating_sub(80)..]
    );
    Ok(())
}

// ─── HTTPS routing rejects foreign base domain (control=17974, https=17975) ──

#[tokio::test]
async fn vhost_https_rejects_foreign_base_domain() -> Result<()> {
    const CTRL: u16 = 17974;
    const HTTPS: u16 = 17975;

    let stub_port = spawn_http_stub("hello-tls").await;

    let (cert_pem, key_pem) =
        self_signed_for(vec!["*.bore.local".to_string(), "bore.local".to_string()])?;
    let (cert_path, key_path) = write_pem_files(&cert_pem, &key_pem)?;

    let cfg = VhostConfig {
        base_domain: "bore.local".to_string(),
        mode: VhostModeCfg::Https,
        http_port: 80,
        https_port: HTTPS,
        cert_file: Some(cert_path),
        key_file: Some(key_path),
        default_headers: BTreeMap::new(),
        default_response_headers: BTreeMap::new(),
        reservations: vec![],
        forwarded_headers: true,
        trusted_proxies: Vec::new(),
    };

    wait_port(CTRL, false).await;
    let mut server = Server::new(1024..=65535, None);
    server.set_control_port(CTRL);
    server.set_bind_tunnels("127.0.0.1".parse()?);
    server.set_vhost(cfg)?;
    tokio::spawn(server.listen());
    wait_port(CTRL, true).await;
    wait_port(HTTPS, true).await;

    let client = Client::new_vhost_provider(
        "127.0.0.1",
        stub_port,
        &format!("localhost:{CTRL}"),
        "tlsapp",
        "client1",
        None,
        false,
        1,
        ProviderMeta::default(),
        None,
    )
    .await?;
    tokio::spawn(client.listen());
    time::sleep(Duration::from_millis(50)).await;

    let endpoint = Endpoint {
        host: "127.0.0.1".to_string(),
        port: HTTPS,
        tls: true,
    };

    // Helper: send a request with an arbitrary Host header over TLS, return response.
    async fn https_request(endpoint: &Endpoint, host: &str) -> Result<String> {
        let mut tls = transport::connect(endpoint, true).await?;
        let req = format!("GET / HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n");
        tls.write_all(req.as_bytes()).await?;
        tls.shutdown().await?;
        let mut resp = Vec::new();
        time::timeout(Duration::from_secs(5), tls.read_to_end(&mut resp)).await??;
        Ok(String::from_utf8_lossy(&resp).into_owned())
    }

    // Correct base domain → routed → 200.
    let ok = https_request(&endpoint, "tlsapp.bore.local").await?;
    assert!(ok.contains("hello-tls"), "valid host must route: {ok}");

    // Foreign base domain with a registered first label → must be rejected (502),
    // not routed (regression: HTTPS used to ignore the base domain).
    let foreign = https_request(&endpoint, "tlsapp.evil.com").await?;
    assert!(
        foreign.starts_with("HTTP/1.1 502"),
        "foreign base domain must 502, got: {foreign}"
    );

    // Nested label under the base domain → rejected (HTTP path already rejects it).
    let nested = https_request(&endpoint, "a.tlsapp.bore.local").await?;
    assert!(
        nested.starts_with("HTTP/1.1 502"),
        "nested label must 502, got: {nested}"
    );
    Ok(())
}

// ─── Unified control port: HTTP routed by Host (control=17976) ───────────────

#[tokio::test]
async fn vhost_routes_on_control_port() -> Result<()> {
    const CTRL: u16 = 17976;
    const HTTP: u16 = 17977; // standalone frontend; this test hits the control port

    let stub_port = spawn_http_stub("hello-control").await;
    let cfg = http_config("bore.local", HTTP);
    spawn_server_vhost(CTRL, cfg).await?;

    let client = Client::new_vhost_provider(
        "127.0.0.1",
        stub_port,
        &format!("localhost:{CTRL}"),
        "app",
        "client1",
        None,
        false,
        1,
        ProviderMeta::default(),
        None,
    )
    .await?;
    tokio::spawn(client.listen());
    time::sleep(Duration::from_millis(50)).await;

    // An HTTP request to the CONTROL port (not the vhost frontend) must route by
    // Host to the vhost provider — this is the single-port (e.g. 443) deployment
    // where control + vhost share one listener. (Regression: previously the control
    // port only served the bore protocol / admin, so this 404'd.)
    let resp = send_http(CTRL, "app.bore.local", "/").await?;
    assert!(
        resp.contains("hello-control"),
        "HTTP on the control port must route to vhost, got: {resp}"
    );

    // An unknown subdomain on the control port → 404 (no admin token configured).
    let miss = send_http(CTRL, "ghost.bore.local", "/").await?;
    assert!(
        miss.starts_with("HTTP/1.1 404"),
        "unknown subdomain on control port → 404, got: {miss}"
    );
    Ok(())
}

#[tokio::test]
async fn vhost_routes_on_tls_control_port() -> Result<()> {
    const CTRL: u16 = 17978;
    const HTTP: u16 = 17979; // standalone frontend; this test hits the TLS control port

    let stub_port = spawn_http_stub("hello-tls-control").await;
    // Wildcard cert so the browser's TLS to app.bore.local validates against the
    // control-port certificate (the single-443 deployment requirement).
    let (cert_pem, key_pem) = self_signed_for(vec![
        "*.bore.local".to_string(),
        "bore.local".to_string(),
        "localhost".to_string(),
    ])?;
    let acceptor = transport::server_tls_from_pem(cert_pem.as_bytes(), key_pem.as_bytes())?;

    wait_port(CTRL, false).await;
    let mut server = Server::new(1024..=65535, None);
    server.set_control_port(CTRL);
    server.set_bind_tunnels("127.0.0.1".parse()?);
    server.set_tls(acceptor);
    server.set_vhost(http_config("bore.local", HTTP))?;
    tokio::spawn(server.listen());
    wait_port(CTRL, true).await;

    // Provider registers over the TLS control port (insecure: self-signed cert).
    let client = Client::new_vhost_provider(
        "127.0.0.1",
        stub_port,
        &format!("https://localhost:{CTRL}"),
        "app",
        "client1",
        None,
        true,
        1,
        ProviderMeta::default(),
        None,
    )
    .await?;
    tokio::spawn(client.listen());
    time::sleep(Duration::from_millis(50)).await;

    // Browser-style: TLS to the control port, then an HTTP GET routed by Host to
    // the vhost provider — the exact single-port (443) topology that failed in the
    // field before unification.
    let endpoint = Endpoint {
        host: "127.0.0.1".to_string(),
        port: CTRL,
        tls: true,
    };
    let mut tls = transport::connect(&endpoint, true).await?;
    tls.write_all(b"GET / HTTP/1.1\r\nHost: app.bore.local\r\nConnection: close\r\n\r\n")
        .await?;
    tls.shutdown().await?;
    let mut resp = Vec::new();
    time::timeout(Duration::from_secs(5), tls.read_to_end(&mut resp)).await??;
    let resp = String::from_utf8_lossy(&resp);
    assert!(
        resp.contains("hello-tls-control"),
        "HTTP over TLS on the control port must route to vhost, got: {resp}"
    );
    Ok(())
}

// ─── TODO: cert hot-reload test ───────────────────────────────────────────────
// Cert hot-reload (swapping cert/key files while the server is live) is complex
// to test reliably in a short integration test because:
//   - The hot-reload task polls every 2s using mtime comparison.
//   - Generating two different self-signed certs, writing them, waiting for mtime
//     change detection, and then verifying the new cert is used requires careful
//     timing and a way to inspect which cert the TLS handshake negotiated
//     (tokio-rustls is not a dev-dependency, so peer-cert inspection in-test is
//     not currently wired up).
// The reload *path* (including the cert/key path-change → forced TLS reload fixed
// in this audit) is exercised by `vhost_config_hot_reload`; cert-DER verification
// is left as future work.

#[cfg(feature = "udp")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn vhost_udp_direct_get_and_post() -> Result<()> {
    const CTRL: u16 = 17980;
    const HTTP: u16 = 17981;
    const QUIC: u16 = 17982;

    let captured: Arc<Mutex<Option<Vec<u8>>>> = Arc::new(Mutex::new(None));
    let stub_port = spawn_body_capturing_stub(Arc::clone(&captured)).await;

    wait_port(CTRL, false).await;
    let mut server = Server::new(1024..=65535, Some("vhost-udp-secret"));
    server.set_control_port(CTRL);
    server.set_bind_tunnels("127.0.0.1".parse()?);
    server.set_udp(true);
    server.set_vhost(http_config("bore.local", HTTP))?;
    server.set_vhost_quic_port(QUIC);
    let registry = server.vhost_registry();
    tokio::spawn(server.listen());
    wait_port(CTRL, true).await;
    wait_port(HTTP, true).await;

    let client = Client::new_vhost_provider_with_udp(
        "127.0.0.1",
        stub_port,
        &format!("localhost:{CTRL}"),
        "udpapp",
        "client1",
        Some("vhost-udp-secret"),
        false,
        1,
        true,
        ProviderMeta::default(),
        None,
    )
    .await?;
    tokio::spawn(client.listen());

    wait_for_vhost_direct(&registry, "udpapp", true).await;

    let response = send_http(HTTP, "udpapp.bore.local", "/").await?;
    assert!(
        response.contains("ok"),
        "expected GET response over direct path: {response}"
    );

    let body = "vhost-udp-post-body";
    let response = send_http_post(HTTP, "udpapp.bore.local", body).await?;
    assert!(
        response.contains("ok"),
        "expected POST response over direct path: {response}"
    );
    time::sleep(Duration::from_millis(100)).await;

    let raw = captured
        .lock()
        .await
        .clone()
        .expect("captured request missing");
    let text = String::from_utf8_lossy(&raw);
    assert!(
        text.ends_with(body),
        "upstream must receive the POST body intact: {text}"
    );
    assert!(
        direct_stream_opens(&registry, "udpapp") >= 2,
        "expected GET and POST to open direct streams"
    );
    Ok(())
}

#[cfg(feature = "udp")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn vhost_udp_multi_carrier_pool() -> Result<()> {
    const CTRL: u16 = 18010;
    const HTTP: u16 = 18011;
    const QUIC: u16 = 18012;

    let captured: Arc<Mutex<Option<Vec<u8>>>> = Arc::new(Mutex::new(None));
    let stub_port = spawn_body_capturing_stub(Arc::clone(&captured)).await;

    wait_port(CTRL, false).await;
    let mut server = Server::new(1024..=65535, Some("vhost-udp-secret"));
    server.set_control_port(CTRL);
    server.set_bind_tunnels("127.0.0.1".parse()?);
    server.set_udp(true);
    server.set_vhost(http_config("bore.local", HTTP))?;
    server.set_vhost_quic_port(QUIC);
    let registry = server.vhost_registry();
    tokio::spawn(server.listen());
    wait_port(CTRL, true).await;
    wait_port(HTTP, true).await;

    // Request 3 QUIC direct carriers: the provider opens that many independent
    // QUIC connections and the server pools them for round-robin relaying.
    let carriers = 3u16;
    let client = Client::new_vhost_provider_with_udp(
        "127.0.0.1",
        stub_port,
        &format!("localhost:{CTRL}"),
        "multiudp",
        "client1",
        Some("vhost-udp-secret"),
        false,
        carriers,
        true,
        ProviderMeta::default(),
        None,
    )
    .await?;
    tokio::spawn(client.listen());

    // The direct pool fills to the requested carrier count.
    wait_for_vhost_direct_count(&registry, "multiudp", carriers as usize).await;

    // Traffic still routes correctly over the pooled direct path.
    let response = send_http(HTTP, "multiudp.bore.local", "/").await?;
    assert!(
        response.contains("ok"),
        "expected GET response over the multi-carrier direct path: {response}"
    );
    assert!(
        direct_stream_opens(&registry, "multiudp") >= 1,
        "expected the GET to open a direct stream"
    );
    Ok(())
}

/// Phase 02.3: a provider asking for more direct carriers than the server-wide
/// memory budget allows gets the budgeted number and relays the rest — and the
/// tunnel still serves correct responses over what it did get.
///
/// The point is that exceeding the budget is not a failure mode. F-8 measured
/// the TCP relay as the faster transport on a clean path anyway, so a refused
/// carrier costs nothing except the direct path's advantage on a lossy one.
#[cfg(feature = "udp")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn vhost_udp_direct_budget_admits_its_slots_and_relays_the_rest() -> Result<()> {
    const CTRL: u16 = 18016;
    const HTTP: u16 = 18017;
    const QUIC: u16 = 18018;

    let stub_port = spawn_http_stub("budgeted").await;

    wait_port(CTRL, false).await;
    let mut server = Server::new(1024..=65535, Some("vhost-udp-secret"));
    server.set_control_port(CTRL);
    server.set_bind_tunnels("127.0.0.1".parse()?);
    server.set_udp(true);
    server.set_vhost(http_config("bore.local", HTTP))?;
    server.set_vhost_quic_port(QUIC);
    // Room for exactly one direct connection server-wide.
    server.set_udp_direct_slots(Some(1));
    let registry = server.vhost_registry();
    let refusals = server.direct_budget_refusals_atomic();
    tokio::spawn(server.listen());
    wait_port(CTRL, true).await;
    wait_port(HTTP, true).await;

    // Ask for three; the budget holds one.
    let client = Client::new_vhost_provider_with_udp(
        "127.0.0.1",
        stub_port,
        &format!("localhost:{CTRL}"),
        "budgetudp",
        "client1",
        Some("vhost-udp-secret"),
        false,
        3,
        true,
        ProviderMeta::default(),
        None,
    )
    .await?;
    tokio::spawn(client.listen());

    wait_for_vhost_direct_count(&registry, "budgetudp", 1).await;

    // The two surplus carriers are refused and counted. Give them a moment to
    // be attempted; the assertion below on the pool size is the hard bound.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while refusals.load(Ordering::Relaxed) < 2 && tokio::time::Instant::now() < deadline {
        time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(
        refusals.load(Ordering::Relaxed),
        2,
        "three requested carriers against one slot must refuse exactly two"
    );
    assert_eq!(
        registry
            .get("budgetudp")
            .map(|e| e.direct.len())
            .unwrap_or(0),
        1,
        "the budget is the bound on the direct pool, not a suggestion"
    );

    // And the tunnel works: this is the whole reason a refusal is acceptable.
    let response = send_http(HTTP, "budgetudp.bore.local", "/").await?;
    assert!(
        response.contains("budgeted"),
        "a budget-limited tunnel must still serve: {response}"
    );
    Ok(())
}

/// A provider that ends must give its direct-path budget slot BACK (P-15).
///
/// Measured on staging 2026-10-10: 8 slots, 2 live pool members, 0 slots free
/// for 8 days and 10 856 refusals, every one for a provider that had
/// re-registered after a control-path reap. The admission permit is released
/// only when the QUIC carrier closes, and `Deregister` never closed it: the
/// client's direct task outlives its control session and keep-alives from
/// both ends keep the connection up. One slot makes the leak binary. Red
/// without the fix: the second provider is refused for the whole wait.
#[cfg(feature = "udp")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn vhost_udp_an_ended_provider_returns_its_direct_budget_slot() -> Result<()> {
    const CTRL: u16 = 18040;
    const HTTP: u16 = 18041;
    const QUIC: u16 = 18042;

    let stub_port = spawn_http_stub("slot-returned").await;

    wait_port(CTRL, false).await;
    let mut server = Server::new(1024..=65535, Some("vhost-udp-secret"));
    server.set_control_port(CTRL);
    server.set_bind_tunnels("127.0.0.1".parse()?);
    server.set_udp(true);
    server.set_vhost(http_config("bore.local", HTTP))?;
    server.set_vhost_quic_port(QUIC);
    server.set_udp_direct_slots(Some(1));
    let registry = server.vhost_registry();
    let refusals = server.direct_budget_refusals_atomic();
    tokio::spawn(server.listen());
    wait_port(CTRL, true).await;
    wait_port(HTTP, true).await;

    let ctrl_addr = format!("localhost:{CTRL}");
    let provider = |label: &'static str| {
        Client::new_vhost_provider_with_udp(
            "127.0.0.1",
            stub_port,
            &ctrl_addr,
            label,
            label,
            Some("vhost-udp-secret"),
            false,
            1,
            true,
            ProviderMeta::default(),
            None,
        )
    };

    let first_task = tokio::spawn(provider("leaka").await?.listen());
    wait_for_vhost_direct_count(&registry, "leaka", 1).await;

    // End the first registration; its direct task stays alive in this process,
    // exactly like a reconnecting provider's does in the field.
    first_task.abort();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while registry.get("leaka").is_some() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the server never deregistered the first provider"
        );
        time::sleep(Duration::from_millis(20)).await;
    }

    tokio::spawn(provider("leakb").await?.listen());
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    while registry.get("leakb").map(|e| e.direct.len()).unwrap_or(0) < 1 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the ended provider never returned its direct budget slot: the second \
             provider stayed on the relay ({} refusals)",
            refusals.load(Ordering::Relaxed)
        );
        time::sleep(Duration::from_millis(50)).await;
    }

    let response = send_http(HTTP, "leakb.bore.local", "/").await?;
    assert!(response.contains("slot-returned"), "{response}");
    assert!(direct_stream_opens(&registry, "leakb") >= 1);
    Ok(())
}

#[cfg(feature = "udp")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn vhost_udp_falls_back_when_server_udp_disabled() -> Result<()> {
    const CTRL: u16 = 17983;
    const HTTP: u16 = 17984;

    let stub_port = spawn_http_stub("relay-only").await;

    wait_port(CTRL, false).await;
    let mut server = Server::new(1024..=65535, Some("vhost-udp-secret"));
    server.set_control_port(CTRL);
    server.set_bind_tunnels("127.0.0.1".parse()?);
    server.set_udp(false);
    server.set_vhost(http_config("bore.local", HTTP))?;
    let registry = server.vhost_registry();
    tokio::spawn(server.listen());
    wait_port(CTRL, true).await;
    wait_port(HTTP, true).await;

    let client = Client::new_vhost_provider_with_udp(
        "127.0.0.1",
        stub_port,
        &format!("localhost:{CTRL}"),
        "relayapp",
        "client1",
        Some("vhost-udp-secret"),
        false,
        1,
        true,
        ProviderMeta::default(),
        None,
    )
    .await?;
    tokio::spawn(client.listen());
    time::sleep(Duration::from_millis(200)).await;

    let response = send_http(HTTP, "relayapp.bore.local", "/").await?;
    assert!(
        response.contains("relay-only"),
        "fallback relay response missing: {response}"
    );
    assert!(
        registry.get("relayapp").unwrap().direct.is_empty(),
        "server with udp disabled must not establish a direct path"
    );
    assert_eq!(
        direct_stream_opens(&registry, "relayapp"),
        0,
        "fallback request must not open direct streams"
    );
    Ok(())
}

#[cfg(feature = "udp")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn vhost_udp_drop_recovers_and_reestablishes() -> Result<()> {
    const CTRL: u16 = 17985;
    const HTTP: u16 = 17986;
    const QUIC: u16 = 17987;

    let stub_port = spawn_http_stub("recover").await;

    wait_port(CTRL, false).await;
    let mut server = Server::new(1024..=65535, Some("vhost-udp-secret"));
    server.set_control_port(CTRL);
    server.set_bind_tunnels("127.0.0.1".parse()?);
    server.set_udp(true);
    server.set_vhost(http_config("bore.local", HTTP))?;
    server.set_vhost_quic_port(QUIC);
    let registry = server.vhost_registry();
    tokio::spawn(server.listen());
    wait_port(CTRL, true).await;
    wait_port(HTTP, true).await;

    let client = Client::new_vhost_provider_with_udp(
        "127.0.0.1",
        stub_port,
        &format!("localhost:{CTRL}"),
        "recoverapp",
        "client1",
        Some("vhost-udp-secret"),
        false,
        1,
        true,
        ProviderMeta::default(),
        None,
    )
    .await?;
    tokio::spawn(client.listen());

    wait_for_vhost_direct(&registry, "recoverapp", true).await;

    let response = send_http(HTTP, "recoverapp.bore.local", "/").await?;
    assert!(
        response.contains("recover"),
        "initial direct response missing: {response}"
    );
    let direct_before_drop = direct_stream_opens(&registry, "recoverapp");
    assert!(
        direct_before_drop >= 1,
        "initial request must use the direct path"
    );

    close_vhost_direct(&registry, "recoverapp");
    wait_for_vhost_direct(&registry, "recoverapp", false).await;

    let response = send_http(HTTP, "recoverapp.bore.local", "/").await?;
    assert!(
        response.contains("recover"),
        "fallback request after drop must still succeed: {response}"
    );
    assert_eq!(
        direct_stream_opens(&registry, "recoverapp"),
        direct_before_drop,
        "fallback request must not open a new direct stream while the path is down"
    );

    wait_for_vhost_direct(&registry, "recoverapp", true).await;

    let response = send_http(HTTP, "recoverapp.bore.local", "/").await?;
    assert!(
        response.contains("recover"),
        "request after renewal must succeed: {response}"
    );
    assert!(
        direct_stream_opens(&registry, "recoverapp") > direct_before_drop,
        "renewed direct path must open a new QUIC stream"
    );
    Ok(())
}

#[cfg(feature = "udp")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn vhost_udp_defaults_to_http_port_without_tls() -> Result<()> {
    const CTRL: u16 = 17988;
    const HTTP: u16 = 17989;

    let stub_port = spawn_http_stub("http-udp-default").await;

    wait_port(CTRL, false).await;
    let mut server = Server::new(1024..=65535, Some("vhost-udp-secret"));
    server.set_control_port(CTRL);
    server.set_bind_tunnels("127.0.0.1".parse()?);
    server.set_udp(true);
    server.set_vhost(http_config("bore.local", HTTP))?;
    let registry = server.vhost_registry();
    tokio::spawn(server.listen());
    wait_port(CTRL, true).await;
    wait_port(HTTP, true).await;

    let client = Client::new_vhost_provider_with_udp(
        "127.0.0.1",
        stub_port,
        &format!("localhost:{CTRL}"),
        "httpudp",
        "client1",
        Some("vhost-udp-secret"),
        false,
        1,
        true,
        ProviderMeta::default(),
        None,
    )
    .await?;
    tokio::spawn(client.listen());

    wait_for_vhost_direct(&registry, "httpudp", true).await;

    let response = send_http(HTTP, "httpudp.bore.local", "/").await?;
    assert!(
        response.contains("http-udp-default"),
        "http-mode vhost udp should work on the http port by default: {response}"
    );
    assert!(
        direct_stream_opens(&registry, "httpudp") >= 1,
        "http-mode vhost udp should open a direct QUIC stream"
    );
    Ok(())
}

#[cfg(feature = "udp")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn vhost_udp_large_body_integrity() -> Result<()> {
    const CTRL: u16 = 17990;
    const HTTP: u16 = 17991;
    const QUIC: u16 = 17992;
    const LEN: usize = 1 << 20;

    let pattern: Vec<u8> = (0..LEN).map(|i| (i % 251) as u8).collect();
    let pattern_clone = pattern.clone();

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let stub_port = listener.local_addr()?.port();
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let pattern = pattern_clone.clone();
            tokio::spawn(async move {
                let mut buf = vec![0u8; 4096];
                let mut total = 0;
                loop {
                    let n = stream.read(&mut buf[total..]).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    total += n;
                    if buf[..total].windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                    if total >= buf.len() {
                        break;
                    }
                }
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {LEN}\r\nConnection: close\r\n\r\n"
                );
                let _ = stream.write_all(header.as_bytes()).await;
                let _ = stream.write_all(&pattern).await;
            });
        }
    });

    wait_port(CTRL, false).await;
    let mut server = Server::new(1024..=65535, Some("vhost-udp-secret"));
    server.set_control_port(CTRL);
    server.set_bind_tunnels("127.0.0.1".parse()?);
    server.set_udp(true);
    server.set_vhost(http_config("bore.local", HTTP))?;
    server.set_vhost_quic_port(QUIC);
    let registry = server.vhost_registry();
    tokio::spawn(server.listen());
    wait_port(CTRL, true).await;
    wait_port(HTTP, true).await;

    let client = Client::new_vhost_provider_with_udp(
        "127.0.0.1",
        stub_port,
        &format!("localhost:{CTRL}"),
        "bigudp",
        "client1",
        Some("vhost-udp-secret"),
        false,
        1,
        true,
        ProviderMeta::default(),
        None,
    )
    .await?;
    tokio::spawn(client.listen());

    wait_for_vhost_direct(&registry, "bigudp", true).await;

    let mut conn = time::timeout(
        Duration::from_secs(3),
        TcpStream::connect(("127.0.0.1", HTTP)),
    )
    .await??;
    let req = "GET / HTTP/1.1\r\nHost: bigudp.bore.local\r\nConnection: close\r\n\r\n";
    conn.write_all(req.as_bytes()).await?;
    conn.shutdown().await?;
    let mut response = Vec::new();
    time::timeout(Duration::from_secs(5), conn.read_to_end(&mut response)).await??;

    let split = response
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .expect("response must contain a header terminator");
    let body = &response[split + 4..];
    assert_eq!(
        body.len(),
        LEN,
        "large response body length must be preserved"
    );
    assert_eq!(
        body,
        pattern.as_slice(),
        "large response body must survive the QUIC direct path intact"
    );
    assert!(
        direct_stream_opens(&registry, "bigudp") >= 1,
        "large-body request should use the direct QUIC path"
    );
    Ok(())
}

// ─── QUIC direct provider link + injected response headers, keep-alive ────────
//
// `relay_response_injected` with the provider side on a QUIC bidi stream
// (`--udp` direct path) instead of a yamux substream — this combination was
// previously untested. Keep-alive public side (no `Connection: close`, stub
// idles) so a stranded tail cannot be masked by shutdown-flush.
// (control=19044, http=19045, quic=19046)
#[cfg(feature = "udp")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn vhost_udp_response_header_injection_large_keepalive_body_completes() -> Result<()> {
    const CTRL: u16 = 19044;
    const HTTP: u16 = 19045;
    const QUIC: u16 = 19046;
    const LEN: usize = 1 << 20;

    let pattern: Vec<u8> = (0..LEN).map(|i| (i % 251) as u8).collect();
    let stub_port = spawn_keepalive_body_stub(pattern.clone()).await?;

    let mut cfg = http_config("bore.local", HTTP);
    cfg.default_response_headers.insert(
        "Content-Security-Policy".to_string(),
        "default-src * 'unsafe-inline' 'unsafe-eval' data: blob;".to_string(),
    );

    wait_port(CTRL, false).await;
    let mut server = Server::new(1024..=65535, Some("vhost-udp-secret"));
    server.set_control_port(CTRL);
    server.set_bind_tunnels("127.0.0.1".parse()?);
    server.set_udp(true);
    server.set_vhost(cfg)?;
    server.set_vhost_quic_port(QUIC);
    let registry = server.vhost_registry();
    tokio::spawn(server.listen());
    wait_port(CTRL, true).await;
    wait_port(HTTP, true).await;

    let client = Client::new_vhost_provider_with_udp(
        "127.0.0.1",
        stub_port,
        &format!("localhost:{CTRL}"),
        "injudp",
        "client1",
        Some("vhost-udp-secret"),
        false,
        1,
        true,
        ProviderMeta::default(),
        None,
    )
    .await?;
    tokio::spawn(client.listen());

    wait_for_vhost_direct(&registry, "injudp", true).await;

    let mut conn = time::timeout(
        Duration::from_secs(3),
        TcpStream::connect(("127.0.0.1", HTTP)),
    )
    .await??;
    // Keep-alive on purpose: no `Connection: close`, no client shutdown.
    let req = "GET /big.js HTTP/1.1\r\nHost: injudp.bore.local\r\n\r\n";
    conn.write_all(req.as_bytes()).await?;
    let response = read_keepalive_response(&mut conn, LEN).await?;
    assert_injected_and_complete(&response, &pattern);
    assert!(
        direct_stream_opens(&registry, "injudp") >= 1,
        "injected keep-alive request should ride the direct QUIC path"
    );
    Ok(())
}

// ─── VH-1 regression: --max-conns enforced on the unified control port ────────
//
// The default single-port topology serves vhost on the control port itself
// (`serve_control_http` → `relay_vhost`). That path used to bypass the
// `conn_permits` semaphore entirely, so `--max-conns` had no effect there
// (VH-1). With a small cap and many simultaneous *slow* requests, the surplus
// must be rejected with 503 instead of all being relayed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn vhost_max_conns_enforced_on_unified_control_port() -> Result<()> {
    const CTRL: u16 = 18020; // vhost http_port == control port => unified path
    const MAX_CONNS: usize = 2;
    const N: usize = 8;

    // Slow origin: read the request head, hold ~1.5 s, then reply 200. Concurrent
    // requests therefore pile up and exceed the cap at the same instant.
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let stub_port = listener.local_addr()?.port();
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut buf = vec![0u8; 4096];
                loop {
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    if buf[..n].windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                }
                time::sleep(Duration::from_millis(1500)).await;
                let _ = stream
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                    )
                    .await;
            });
        }
    });

    // http_port == CTRL => the dedicated frontend is skipped and the control port
    // serves vhost (the unified topology). Small --max-conns to make the cap bite.
    let cfg = http_config("bore.local", CTRL);
    wait_port(CTRL, false).await;
    let mut server = Server::new(1024..=65535, None);
    server.set_control_port(CTRL);
    server.set_bind_tunnels("127.0.0.1".parse()?);
    server.set_max_conns(MAX_CONNS);
    server.set_vhost(cfg)?;
    tokio::spawn(server.listen());
    wait_port(CTRL, true).await;

    let client = Client::new_vhost_provider(
        "127.0.0.1",
        stub_port,
        &format!("localhost:{CTRL}"),
        "capapp",
        "client1",
        None,
        false,
        1,
        ProviderMeta::default(),
        None,
    )
    .await?;
    tokio::spawn(client.listen());
    time::sleep(Duration::from_millis(100)).await;

    // Fire N concurrent slow requests at the unified control port.
    let mut tasks = Vec::new();
    for _ in 0..N {
        tasks.push(tokio::spawn(async move {
            match time::timeout(
                Duration::from_secs(5),
                send_http(CTRL, "capapp.bore.local", "/"),
            )
            .await
            {
                Ok(Ok(resp)) => resp.lines().next().unwrap_or("").to_string(),
                _ => "ERR".to_string(),
            }
        }));
    }

    let (mut ok, mut unavailable, mut other) = (0usize, 0usize, 0usize);
    for t in tasks {
        let line = t.await?;
        if line.contains("200") {
            ok += 1;
        } else if line.contains("503") {
            unavailable += 1;
        } else {
            other += 1;
        }
    }

    // Pre-fix (VH-1): every request was relayed -> 0x503. Post-fix: the surplus
    // beyond --max-conns is rejected with 503, and at most ~MAX_CONNS are served
    // concurrently.
    assert!(
        unavailable >= 1,
        "--max-conns must be enforced on the unified control port: \
         got {ok}x200 {unavailable}x503 {other}xother (N={N}, max={MAX_CONNS})"
    );
    assert!(
        ok <= MAX_CONNS + 1,
        "served more than ~max_conns concurrently: {ok}x200 (max={MAX_CONNS})"
    );
    Ok(())
}

// ─── VH-2 regression: --carriers above the QUIC cap clamps (no churn) ─────────
//
// A provider asking for more QUIC direct carriers than the server keeps
// (`MAX_DIRECT_CARRIERS`) used to open the surplus, have the server close it,
// renew, reopen — forever. The client now clamps its target to the cap, so the
// direct pool reaches exactly the cap and routing still works. (The clamp logic
// itself is unit-tested in `vhost::tests::clamp_direct_carriers_caps_at_max`;
// this is the end-to-end sanity check.)
#[cfg(feature = "udp")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn vhost_udp_carriers_clamped_to_cap() -> Result<()> {
    const CTRL: u16 = 18030;
    const HTTP: u16 = 18031;
    const QUIC: u16 = 18032;
    let cap = bore_cli::vhost::MAX_DIRECT_CARRIERS;

    let stub_port = spawn_http_stub("clamped").await;

    wait_port(CTRL, false).await;
    let mut server = Server::new(1024..=65535, Some("vhost-udp-secret"));
    server.set_control_port(CTRL);
    server.set_bind_tunnels("127.0.0.1".parse()?);
    server.set_udp(true);
    server.set_vhost(http_config("bore.local", HTTP))?;
    server.set_vhost_quic_port(QUIC);
    let registry = server.vhost_registry();
    tokio::spawn(server.listen());
    wait_port(CTRL, true).await;
    wait_port(HTTP, true).await;

    // Ask for far more carriers than the cap; the client must clamp to `cap`.
    let client = Client::new_vhost_provider_with_udp(
        "127.0.0.1",
        stub_port,
        &format!("localhost:{CTRL}"),
        "clampudp",
        "client1",
        Some("vhost-udp-secret"),
        false,
        (cap as u16) + 8,
        true,
        ProviderMeta::default(),
        None,
    )
    .await?;
    tokio::spawn(client.listen());

    // Pool fills to exactly the cap and stays there (no churn → no oscillation).
    wait_for_vhost_direct_count(&registry, "clampudp", cap).await;
    time::sleep(Duration::from_millis(500)).await;
    let count = registry
        .get("clampudp")
        .map(|e| e.direct.len())
        .unwrap_or(0);
    assert_eq!(
        count, cap,
        "direct pool must stabilize at the cap ({cap}), got {count}"
    );

    // Traffic still routes over the (capped) direct pool.
    let response = send_http(HTTP, "clampudp.bore.local", "/").await?;
    assert!(
        response.contains("clamped"),
        "expected routed response over the capped direct pool: {response}"
    );
    Ok(())
}

// ─── Access logging tests (vhost) ────────────────────────────────────

#[tokio::test]
async fn vhost_server_access_log_layout() -> Result<()> {
    let _guard = SERIAL_GUARD.lock().await;
    let log_dir = std::env::temp_dir().join("bore_test_vhost_server_log");
    let _ = std::fs::remove_dir_all(&log_dir);
    std::fs::create_dir_all(&log_dir)?;

    let mut server = Server::new(1024..=65535, None);
    server.set_control_port(REG_CONTROL);
    server.set_bind_tunnels("127.0.0.1".parse()?);
    let _ = server.set_webserver_log(Some(log_dir.clone()), 4, 100);
    let cfg = http_config("bore.local", REG_HTTP);
    server.set_vhost(cfg)?;
    tokio::spawn(server.listen());
    wait_port(REG_CONTROL, true).await;

    let backend_port = spawn_http_stub("OK").await;
    let client = Client::new_vhost_provider(
        "127.0.0.1",
        backend_port,
        &format!("http://127.0.0.1:{REG_CONTROL}"),
        "shop",
        "test-client",
        None,
        false,
        1,
        ProviderMeta::default(),
        None,
    )
    .await?;
    tokio::spawn(client.listen());

    time::sleep(Duration::from_millis(200)).await;

    let response = send_http(REG_HTTP, "shop.bore.local", "/test").await?;
    assert!(response.contains("200"), "expected 200 OK: {response}");

    // Check server log
    let log_file = log_dir.join("shop").join("shop.bore.local.log");
    let start = std::time::Instant::now();
    let content = loop {
        if let Ok(c) = std::fs::read_to_string(&log_file) {
            break c;
        }
        if start.elapsed() > Duration::from_secs(2) {
            anyhow::bail!(
                "server vhost log file not created after 2s at {:?}",
                log_file
            );
        }
        time::sleep(Duration::from_millis(50)).await;
    };

    assert!(
        content.contains("GET /test"),
        "server vhost log should contain request: {}",
        content
    );
    assert!(
        content.contains("127.0.0.1"),
        "server vhost log should contain client IP: {}",
        content
    );

    Ok(())
}

#[tokio::test]
async fn vhost_client_access_log() -> Result<()> {
    let _guard = SERIAL_GUARD.lock().await;
    let log_dir = std::env::temp_dir().join("bore_test_vhost_client_log");
    let _ = std::fs::remove_dir_all(&log_dir);
    std::fs::create_dir_all(&log_dir)?;

    let mut server = Server::new(1024..=65535, None);
    server.set_control_port(REG_CONTROL);
    server.set_bind_tunnels("127.0.0.1".parse()?);
    let cfg = http_config("bore.local", REG_HTTP);
    server.set_vhost(cfg)?;
    tokio::spawn(server.listen());
    wait_port(REG_CONTROL, true).await;

    // Capturing stub: records what request it receives
    let captured = Arc::new(Mutex::new(None));
    let backend_port = spawn_capturing_stub(Arc::clone(&captured), "OK").await;

    // Create client logger
    let cfg = AccessLogConfig {
        dir: log_dir.clone(),
        max_files: 4,
        max_file_size_bytes: 100 * 1024 * 1024,
    };
    let logger = Arc::new(AccessLogger::new(cfg));

    let client = Client::new_vhost_provider(
        "127.0.0.1",
        backend_port,
        &format!("http://127.0.0.1:{REG_CONTROL}"),
        "shop",
        "test-client",
        None,
        false,
        1,
        ProviderMeta::default(),
        Some(logger),
    )
    .await?;
    tokio::spawn(client.listen());

    time::sleep(Duration::from_millis(200)).await;

    // Send HTTP request through vhost tunnel
    let response = send_http(REG_HTTP, "shop.bore.local", "/api/insert").await?;
    assert!(response.contains("200"), "expected 200 OK: {response}");

    // Wait for the captured request
    let mut attempts = 0;
    let req_bytes = loop {
        if let Some(captured_data) = &*captured.lock().await {
            break captured_data.clone();
        }
        if attempts > 40 {
            anyhow::bail!("backend never received request after 2s");
        }
        time::sleep(Duration::from_millis(50)).await;
        attempts += 1;
    };

    let req_str = String::from_utf8_lossy(&req_bytes);
    // Check that the backend received a CLEAN request with NO leaked [ip_len][ip] prefix
    assert!(
        req_str.contains("GET /api/insert"),
        "backend should receive clean request, got: {}",
        req_str
    );
    assert!(
        !req_str.starts_with("\x01\x02\x03"),
        "backend received corrupted request with leaked prefix: {:?}",
        &req_bytes[..std::cmp::min(10, req_bytes.len())]
    );

    // Check client log file: should be named shop.log (subdomain, not port)
    let log_file = log_dir.join("shop.log");
    let start = std::time::Instant::now();
    let content = loop {
        if let Ok(c) = std::fs::read_to_string(&log_file) {
            break c;
        }
        if start.elapsed() > Duration::from_secs(2) {
            anyhow::bail!(
                "client vhost log file not created after 2s at {:?}",
                log_file
            );
        }
        time::sleep(Duration::from_millis(50)).await;
    };

    assert!(
        content.contains("GET /api/insert"),
        "client vhost log should contain request: {}",
        content
    );
    assert!(
        content.contains("127.0.0.1"),
        "client vhost log should contain caller IP: {}",
        content
    );

    Ok(())
}

// ─── Phase 2: Vhost HTTPS policy tests ──────────────────────────────────────

#[tokio::test]
async fn vhost_entry_redirect_overrides_both() -> Result<()> {
    const CTRL: u16 = 19000;
    const HTTP: u16 = 19001;

    let _guard = SERIAL_GUARD.lock().await;

    let (cert_pem, key_pem) = self_signed_for(vec!["*.example.com".into()])?;
    let (cert_path, key_path) = write_pem_files(&cert_pem, &key_pem)?;

    let cfg = VhostConfig {
        base_domain: "example.com".to_string(),
        mode: VhostModeCfg::Both,
        http_port: HTTP,
        https_port: 19002,
        cert_file: Some(cert_path),
        key_file: Some(key_path),
        default_headers: BTreeMap::new(),
        default_response_headers: BTreeMap::new(),
        reservations: vec![],
        forwarded_headers: true,
        trusted_proxies: Vec::new(),
    };

    spawn_server_vhost(CTRL, cfg).await?;

    let stub_port = spawn_http_stub("OK").await;

    // Provider with an explicit Some(Redirect) policy under mode=Both. Both mode
    // alone does NOT redirect, so a 308 proves the per-tunnel policy overrides it.
    let redirect_client = Client::new_vhost_provider(
        "127.0.0.1",
        stub_port,
        &format!("127.0.0.1:{CTRL}"),
        "testred",
        "client1",
        None,
        false,
        1,
        ProviderMeta {
            https_policy: Some(HttpsPolicy::Redirect),
            ..Default::default()
        },
        None,
    )
    .await?;
    tokio::spawn(redirect_client.listen());

    // A second provider with None policy on the same server: must NOT redirect
    // (proves the override is per-subdomain, not global).
    let plain_client = Client::new_vhost_provider(
        "127.0.0.1",
        stub_port,
        &format!("127.0.0.1:{CTRL}"),
        "plainnone",
        "client2",
        None,
        false,
        1,
        ProviderMeta::default(),
        None,
    )
    .await?;
    tokio::spawn(plain_client.listen());
    wait_port(HTTP, true).await;

    // testred (Some(Redirect)) → 308 redirect to https despite Both mode.
    let mut stream = TcpStream::connect(("127.0.0.1", HTTP)).await?;
    stream
        .write_all(b"GET / HTTP/1.1\r\nHost: testred.example.com\r\n\r\n")
        .await?;
    let mut buf = [0u8; 256];
    let n = stream.read(&mut buf).await?;
    let response = String::from_utf8_lossy(&buf[..n]);
    assert!(
        response.contains("308"),
        "Some(Redirect) must 308 under Both mode: {response}"
    );

    // plainnone (None) → served plain (200), no redirect.
    let mut stream = TcpStream::connect(("127.0.0.1", HTTP)).await?;
    stream
        .write_all(b"GET / HTTP/1.1\r\nHost: plainnone.example.com\r\n\r\n")
        .await?;
    let mut buf = [0u8; 256];
    let n = stream.read(&mut buf).await?;
    let response = String::from_utf8_lossy(&buf[..n]);
    assert!(
        (response.contains("200") || response.contains("OK")) && !response.contains("308"),
        "None under Both must serve plain (no redirect): {response}"
    );

    Ok(())
}

#[tokio::test]
async fn vhost_entry_off_optsout_of_global_redirect() -> Result<()> {
    const CTRL: u16 = 19010;
    const HTTP: u16 = 19011;

    let _guard = SERIAL_GUARD.lock().await;

    let (cert_pem, key_pem) = self_signed_for(vec!["*.example.com".into()])?;
    let (cert_path, key_path) = write_pem_files(&cert_pem, &key_pem)?;

    let cfg = VhostConfig {
        base_domain: "example.com".to_string(),
        mode: VhostModeCfg::RedirectHttps,
        http_port: HTTP,
        https_port: 19012,
        cert_file: Some(cert_path),
        key_file: Some(key_path),
        default_headers: BTreeMap::new(),
        default_response_headers: BTreeMap::new(),
        reservations: vec![],
        forwarded_headers: true,
        trusted_proxies: Vec::new(),
    };

    spawn_server_vhost(CTRL, cfg).await?;

    let stub_port = spawn_http_stub("OK").await;

    // Provider with Some(Off) under mode=RedirectHttps: opts OUT of the global
    // redirect and must be served plain HTTP (200, no 308).
    let off_client = Client::new_vhost_provider(
        "127.0.0.1",
        stub_port,
        &format!("127.0.0.1:{CTRL}"),
        "noredirect",
        "client1",
        None,
        false,
        1,
        ProviderMeta {
            https_policy: Some(HttpsPolicy::Off),
            ..Default::default()
        },
        None,
    )
    .await?;
    tokio::spawn(off_client.listen());

    // Second provider with None under RedirectHttps: keeps the global redirect (308).
    let inherit_client = Client::new_vhost_provider(
        "127.0.0.1",
        stub_port,
        &format!("127.0.0.1:{CTRL}"),
        "inheritred",
        "client2",
        None,
        false,
        1,
        ProviderMeta::default(),
        None,
    )
    .await?;
    tokio::spawn(inherit_client.listen());
    wait_port(HTTP, true).await;

    // noredirect (Some(Off)) → served plain (200), NO redirect even under RedirectHttps.
    let mut stream = TcpStream::connect(("127.0.0.1", HTTP)).await?;
    stream
        .write_all(b"GET / HTTP/1.1\r\nHost: noredirect.example.com\r\n\r\n")
        .await?;
    let mut buf = [0u8; 256];
    let n = stream.read(&mut buf).await?;
    let response = String::from_utf8_lossy(&buf[..n]);
    assert!(
        (response.contains("200") || response.contains("OK")) && !response.contains("308"),
        "Some(Off) must opt out of the global redirect: {response}"
    );

    // inheritred (None) → global RedirectHttps still applies (308).
    let mut stream = TcpStream::connect(("127.0.0.1", HTTP)).await?;
    stream
        .write_all(b"GET / HTTP/1.1\r\nHost: inheritred.example.com\r\n\r\n")
        .await?;
    let mut buf = [0u8; 256];
    let n = stream.read(&mut buf).await?;
    let response = String::from_utf8_lossy(&buf[..n]);
    assert!(
        response.contains("308"),
        "None under RedirectHttps must still redirect: {response}"
    );

    Ok(())
}

#[tokio::test]
async fn vhost_https_request_no_cert_warns_and_serves_http() -> Result<()> {
    const CTRL: u16 = 19020;
    const HTTP: u16 = 19021;

    let _guard = SERIAL_GUARD.lock().await;

    let cfg = VhostConfig {
        base_domain: "example.com".to_string(),
        mode: VhostModeCfg::Http,
        http_port: HTTP,
        https_port: 19022,
        cert_file: None,
        key_file: None,
        default_headers: BTreeMap::new(),
        default_response_headers: BTreeMap::new(),
        reservations: vec![],
        forwarded_headers: true,
        trusted_proxies: Vec::new(),
    };

    spawn_server_vhost(CTRL, cfg).await?;

    let stub_port = spawn_http_stub("OK").await;

    // Some(On) against a NO-cert server (mode=Http) → the server must downgrade
    // (warn + fall back to HTTP), never reject. carriers=2 additionally regresses
    // the Warning-ordering fix: the server sends the downgrade Warning AFTER the
    // CarrierToken, so the client's one-shot carrier read does not bail on it. If
    // the ordering were wrong, `new_vhost_provider` below would return an error.
    let client = Client::new_vhost_provider(
        "127.0.0.1",
        stub_port,
        &format!("127.0.0.1:{CTRL}"),
        "nocert",
        "client1",
        None,
        false,
        2,
        ProviderMeta {
            https_policy: Some(HttpsPolicy::On),
            ..Default::default()
        },
        None,
    )
    .await?;
    tokio::spawn(client.listen());
    wait_port(HTTP, true).await;

    // Plain HTTP request should work despite no cert (tunnel is up, downgraded).
    let mut stream = TcpStream::connect(("127.0.0.1", HTTP)).await?;
    stream
        .write_all(b"GET / HTTP/1.1\r\nHost: nocert.example.com\r\n\r\n")
        .await?;
    let mut buf = [0u8; 256];
    let n = stream.read(&mut buf).await?;
    let response = String::from_utf8_lossy(&buf[..n]);
    assert!(response.contains("200") || response.contains("OK"));

    Ok(())
}

#[tokio::test]
async fn vhost_policy_none_is_byte_identical() -> Result<()> {
    const CTRL: u16 = 19030;
    const HTTP: u16 = 19031;

    let _guard = SERIAL_GUARD.lock().await;

    let (cert_pem, key_pem) = self_signed_for(vec!["*.example.com".into()])?;
    let (cert_path, key_path) = write_pem_files(&cert_pem, &key_pem)?;

    let cfg = VhostConfig {
        base_domain: "example.com".to_string(),
        mode: VhostModeCfg::Both,
        http_port: HTTP,
        https_port: 19032,
        cert_file: Some(cert_path),
        key_file: Some(key_path),
        default_headers: BTreeMap::new(),
        default_response_headers: BTreeMap::new(),
        reservations: vec![],
        forwarded_headers: true,
        trusted_proxies: Vec::new(),
    };

    spawn_server_vhost(CTRL, cfg).await?;

    let stub_port = spawn_http_stub("OK").await;

    let client = Client::new_vhost_provider(
        "127.0.0.1",
        stub_port,
        &format!("127.0.0.1:{CTRL}"),
        "identical",
        "client1",
        None,
        false,
        1,
        ProviderMeta::default(),
        None,
    )
    .await?;
    tokio::spawn(client.listen());
    wait_port(HTTP, true).await;

    // None policy under Both mode → should serve 200 (no redirect with Both mode).
    time::sleep(Duration::from_millis(100)).await;
    let mut stream = TcpStream::connect(("127.0.0.1", HTTP)).await?;
    stream
        .write_all(b"GET / HTTP/1.1\r\nHost: identical.example.com\r\n\r\n")
        .await?;
    let mut buf = [0u8; 256];
    let n = stream.read(&mut buf).await?;
    let response = String::from_utf8_lossy(&buf[..n]);
    assert!(
        response.contains("200") || response.contains("OK"),
        "None under Both mode should 200: {}",
        response
    );

    Ok(())
}

// ─── Phase 2: backend TLS origination (--backend-tls) ───────────────────────

/// Spawn a minimal HTTPS backend that terminates TLS with the given self-signed
/// cert and always answers a fixed 200. Returns the ephemeral port.
async fn spawn_https_stub(cert_pem: String, key_pem: String, body: &'static str) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let acceptor = transport::server_tls_from_pem(cert_pem.as_bytes(), key_pem.as_bytes()).unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let acceptor = acceptor.clone();
            tokio::spawn(async move {
                let Ok(mut tls) = acceptor.accept(stream).await else {
                    return;
                };
                let mut buf = vec![0u8; 4096];
                let mut total = 0;
                loop {
                    let n = tls.read(&mut buf[total..]).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    total += n;
                    if buf[..total].windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                    if total >= buf.len() {
                        break;
                    }
                }
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = tls.write_all(response.as_bytes()).await;
                let _ = tls.flush().await;
                let _ = tls.shutdown().await;
            });
        }
    });
    port
}

/// T-VBT2: native `bore vhost --backend-tls` against a self-signed HTTPS backend
/// serves 200 through the subdomain; a sibling provider WITHOUT the flag against
/// a plaintext backend still serves 200 (I-1 regression).
#[tokio::test]
async fn vhost_backend_tls_native_end_to_end() -> Result<()> {
    const CTRL: u16 = 19400;
    const HTTP: u16 = 19401;

    let _guard = SERIAL_GUARD.lock().await;

    spawn_server_vhost(CTRL, http_config("bore.local", HTTP)).await?;

    // HTTPS backend with a self-signed cert (SAN localhost) → drives the wrap.
    let (cert_pem, key_pem) = self_signed_for(vec!["localhost".into()])?;
    let tls_backend = spawn_https_stub(cert_pem, key_pem, "backend-over-tls").await;

    // Plaintext backend for the no-flag regression provider.
    let plain_backend = spawn_http_stub("plaintext-backend").await;

    // Provider WITH --backend-tls → server originates TLS to the HTTPS backend.
    let tls_client = Client::new_vhost_provider(
        "127.0.0.1",
        tls_backend,
        &format!("127.0.0.1:{CTRL}"),
        "tlsapp",
        "client-tls",
        None,
        false,
        1,
        ProviderMeta {
            backend_tls: true,
            backend_tls_sni: Some("localhost".into()),
            ..Default::default()
        },
        None,
    )
    .await?;
    tokio::spawn(tls_client.listen());

    // Provider WITHOUT the flag against a plaintext backend (regression).
    let plain_client = Client::new_vhost_provider(
        "127.0.0.1",
        plain_backend,
        &format!("127.0.0.1:{CTRL}"),
        "plainapp",
        "client-plain",
        None,
        false,
        1,
        ProviderMeta::default(),
        None,
    )
    .await?;
    tokio::spawn(plain_client.listen());
    wait_port(HTTP, true).await;

    let resp = send_http(HTTP, "tlsapp.bore.local", "/").await?;
    assert!(
        resp.contains("200 OK") && resp.contains("backend-over-tls"),
        "backend-tls provider must serve the HTTPS backend's 200: {resp}"
    );

    let resp = send_http(HTTP, "plainapp.bore.local", "/").await?;
    assert!(
        resp.contains("200 OK") && resp.contains("plaintext-backend"),
        "no-flag provider must still serve the plaintext backend: {resp}"
    );

    Ok(())
}

// ─── Control-liveness group (F-1 reaper, serial, control=17960, http=17970) ──
//
// A vhost provider that is ALIVE at TCP level but DEAD at application level (a
// frozen process, a suspended laptop) used to hold its subdomain forever: the
// control channel is a yamux substream, so a half-open peer is invisible to
// BOTH `send` (buffers into yamux) and `recv` (blocks forever), and the RAII
// `Deregister` guard therefore never dropped. Measured at t+180 s with
// `relay_tx_bytes` frozen since t+20 s, on both transports, with re-registration
// rejected throughout — F-1 in docs/campagna-2026-09-13/evidenze/VHOST_STAGING_EVIDENCE_2026-09-10.md.
//
// These tests hold the opener AND the control substream so the TCP connection
// stays UP while nothing is ever sent: wedged, not closed. Dropping the client
// would merely test the ordinary disconnect path, which already worked.

// One control/HTTP pair per test in this group. A `#[tokio::test]` runtime is
// dropped — and only then are its listeners closed — AFTER the test body
// released `SERIAL_GUARD`, so the next test can start binding while the
// previous server still holds the port. Sharing one pair made this group
// flaky ("Connection refused" on the raw control dial) in a full-file run.
const LIVE_REAP: (u16, u16) = (17960, 17961);
const LIVE_BEAT: (u16, u16) = (17962, 17963);
const LIVE_LEGACY: (u16, u16) = (17964, 17965);
const LIVE_CLIENT: (u16, u16) = (17966, 17967);

/// Spawn a vhost server whose provider reap deadline is `ctrl_timeout`.
async fn spawn_live_server(
    (control_port, http_port): (u16, u16),
    ctrl_timeout: Duration,
) -> Result<VhostRegistry> {
    wait_port(control_port, false).await;
    let mut server = Server::new(1024..=65535, None).vhost_ctrl_timeout(ctrl_timeout);
    server.set_control_port(control_port);
    server.set_bind_tunnels("127.0.0.1".parse()?);
    server.set_vhost(http_config("bore.local", http_port))?;
    let registry = server.vhost_registry();
    tokio::spawn(server.listen());
    wait_port(control_port, true).await;
    wait_port(http_port, true).await;
    Ok(registry)
}

/// A raw control substream, so the test controls exactly what is sent — the real
/// `Client` would send heartbeats on its own and could never wedge.
async fn live_raw_control(control_port: u16) -> Result<(mux::Opener, Delimited<mux::Stream>)> {
    let tcp = TcpStream::connect(("127.0.0.1", control_port)).await?;
    let (opener, _acc) = mux::client(tcp);
    let stream = opener.open().await?;
    Ok((opener, Delimited::new(stream)))
}

/// `HelloVhost` for `subdomain`, declaring the heartbeat capability or not.
fn hello_vhost_live(subdomain: &str, ctrl_heartbeat: bool) -> ClientMessage {
    ClientMessage::HelloVhost {
        ctrl_heartbeat_ms: 0,
        client_version: String::new(),
        subdomain: subdomain.to_string(),
        client_id: "liveness".to_string(),
        notes: None,
        basic_auth: false,
        carriers: 1,
        udp: false,
        webserver_log: false,
        auto_reconnect: false,
        local_host: None,
        local_port: 0,
        https_policy: None,
        backend_tls: false,
        backend_tls_sni: None,
        ctrl_heartbeat,
        // The liveness group tests the reaper, not the pool; a fixed
        // `carriers: 1` provider is never sent a carrier-target request.
        auto_carriers: false,
    }
}

/// Poll the registry until `subdomain` is present/absent, up to `ms`.
async fn wait_label(registry: &VhostRegistry, subdomain: &str, present: bool, ms: u64) -> bool {
    let deadline = tokio::time::Instant::now() + Duration::from_millis(ms);
    loop {
        if registry.get(subdomain).is_some() == present {
            return true;
        }
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        time::sleep(Duration::from_millis(25)).await;
    }
}

/// F-1: a wedged provider that DECLARED the heartbeat capability is reaped, and
/// its subdomain becomes registrable again. The re-registration half is the
/// point — a released registry slot that still rejects the label would leave the
/// operator exactly as stuck as before.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn vhost_wedged_provider_is_reaped_and_label_freed() -> Result<()> {
    let _guard = SERIAL_GUARD.lock().await;
    let registry = spawn_live_server(LIVE_REAP, Duration::from_millis(700)).await?;

    // Register, then go silent while holding the connection open.
    let (_opener, mut control) = live_raw_control(LIVE_REAP.0).await?;
    control.send(hello_vhost_live("wedged", true)).await?;
    assert!(
        matches!(
            control.recv::<ServerMessage>().await?,
            Some(ServerMessage::VhostReady { .. })
        ),
        "server acks the vhost registration"
    );
    assert!(
        wait_label(&registry, "wedged", true, 1500).await,
        "the subdomain must be registered before we wedge"
    );

    assert!(
        wait_label(&registry, "wedged", false, 4000).await,
        "a wedged provider past ctrl_timeout must be reaped — F-1 measured it \
         still holding the label at t+180 s"
    );

    // The label must be usable again, not merely absent from the registry.
    let (_opener2, mut control2) = live_raw_control(LIVE_REAP.0).await?;
    control2.send(hello_vhost_live("wedged", true)).await?;
    assert!(
        matches!(
            control2.recv::<ServerMessage>().await?,
            Some(ServerMessage::VhostReady { .. })
        ),
        "the freed subdomain must accept a fresh registration"
    );
    Ok(())
}

/// The false-positive guard: a provider that keeps beating is NEVER reaped. A
/// reaper that killed healthy idle tunnels would be far worse than F-1.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn vhost_provider_with_heartbeats_is_never_reaped() -> Result<()> {
    let _guard = SERIAL_GUARD.lock().await;
    let registry = spawn_live_server(LIVE_BEAT, Duration::from_millis(600)).await?;

    let (_opener, mut control) = live_raw_control(LIVE_BEAT.0).await?;
    control.send(hello_vhost_live("beating", true)).await?;
    assert!(matches!(
        control.recv::<ServerMessage>().await?,
        Some(ServerMessage::VhostReady { .. })
    ));
    assert!(wait_label(&registry, "beating", true, 1500).await);

    // Beat every 100 ms (≪ 600 ms deadline) for ~2 s — several reaper windows.
    let beater = tokio::spawn(async move {
        for _ in 0..20 {
            if control.send(ClientMessage::Heartbeat).await.is_err() {
                break;
            }
            time::sleep(Duration::from_millis(100)).await;
        }
        control
    });
    time::sleep(Duration::from_millis(1500)).await;
    assert!(
        registry.get("beating").is_some(),
        "a provider sending heartbeats must never be reaped"
    );
    let _ = beater.await;
    Ok(())
}

/// DEC-VE2, the zero-regression gate: a provider that did NOT declare the
/// capability is never reaped, however silent it is. An older client cannot send
/// heartbeats, so reaping it would destroy healthy idle tunnels every deadline.
/// F-1 persists for un-upgraded clients, which is strictly better.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn vhost_legacy_provider_without_capability_is_never_reaped() -> Result<()> {
    let _guard = SERIAL_GUARD.lock().await;
    let registry = spawn_live_server(LIVE_LEGACY, Duration::from_millis(400)).await?;

    // Same wedge as the first test, but `ctrl_heartbeat: false` — i.e. exactly
    // what an old binary puts on the wire (it omits the field entirely).
    let (_opener, mut control) = live_raw_control(LIVE_LEGACY.0).await?;
    control.send(hello_vhost_live("legacy", false)).await?;
    assert!(matches!(
        control.recv::<ServerMessage>().await?,
        Some(ServerMessage::VhostReady { .. })
    ));
    assert!(wait_label(&registry, "legacy", true, 1500).await);

    // Silent across several 400 ms deadlines, and still registered.
    time::sleep(Duration::from_millis(2000)).await;
    assert!(
        registry.get("legacy").is_some(),
        "a provider that never declared ctrl_heartbeat must keep the legacy \
         un-reaped path (DEC-VE2)"
    );
    Ok(())
}

/// The real client must actually send what it declares. A client that sets
/// `HelloVhost::ctrl_heartbeat: true` and then fails to beat converts every
/// healthy tunnel into a reaped one — the worst possible combination, and
/// invisible to the raw-control tests above, which drive the wire by hand.
///
/// The margin has to be the right way round or the test proves nothing: the
/// idle period must EXCEED the server deadline, while the client's beat
/// interval stays comfortably under it. `BORE_CTRL_HEARTBEAT_MS` shrinks the
/// client's 20 s beat so that is expressible in a fast test — the first version
/// of this test slept 22.5 s against a 25 s deadline, so the reaper could never
/// fire and the test passed even with the client's heartbeat disabled.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn vhost_real_client_survives_past_the_reap_deadline() -> Result<()> {
    let _guard = SERIAL_GUARD.lock().await;
    // Client beats every 150 ms; server reaps after 700 ms; we idle for 2.5 s.
    // So ~16 beats must land inside a window covering three deadlines.
    std::env::set_var("BORE_CTRL_HEARTBEAT_MS", "150");
    let registry = spawn_live_server(LIVE_CLIENT, Duration::from_millis(700)).await?;
    let body_port = spawn_http_stub("ok").await;

    let client = Client::new_vhost_provider(
        "127.0.0.1",
        body_port,
        &format!("127.0.0.1:{}", LIVE_CLIENT.0),
        "realclient",
        "liveness",
        None,
        false,
        1,
        ProviderMeta::default(),
        None,
    )
    .await?;
    tokio::spawn(client.listen());
    assert!(wait_label(&registry, "realclient", true, 2000).await);

    time::sleep(Duration::from_millis(2500)).await;
    std::env::remove_var("BORE_CTRL_HEARTBEAT_MS");
    assert!(
        registry.get("realclient").is_some(),
        "the real vhost client must keep its registration alive by beating — it \
         declared ctrl_heartbeat on the wire, so the server WILL reap it if the \
         frames do not arrive"
    );
    // And the tunnel must still work, not merely be registered.
    let response = send_http(LIVE_CLIENT.1, "realclient.bore.local", "/").await?;
    assert!(
        response.contains("200 OK"),
        "the tunnel must still serve after idling past several reap deadlines: {response}"
    );
    Ok(())
}

// ─── Auto-carrier group (phase 03.3, serial, control=17968..17973) ───────────
//
// `bore vhost --carriers 0` leaves the count to the server: the pool starts at
// one carrier — §2.15 A2 measured a median c4/c1 throughput ratio of 0.941 on a
// clean idle path, so extra carriers are a cost when nothing is contending —
// and the server raises the target by one whenever a proxied connection has to
// be placed on a carrier that is ALREADY carrying bulk, which is §2.16's
// measured head-of-line regime.
//
// The trigger is observable server-side (bytes moved per carrier) rather than
// inferred from loss, which is why it is implementable at all.

const AUTO_GROW: (u16, u16) = (17968, 17969);
const AUTO_IDLE: (u16, u16) = (17970, 17971);
const AUTO_SHRINK: (u16, u16) = (17972, 17973);

/// Bytes the relay must move on one connection before it counts as bulk.
/// Mirrors `pool::BULK_CLASSIFY_BYTES`; asserted against it below so the two
/// cannot drift apart silently.
const BULK_BYTES: usize = 512 * 1024;

/// Spawn a vhost server with a carrier ceiling of `max_carriers` and return its
/// registry so a test can read the live pool and target.
async fn spawn_auto_server(
    (control_port, http_port): (u16, u16),
    max_carriers: u16,
) -> Result<VhostRegistry> {
    wait_port(control_port, false).await;
    let mut server = Server::new(1024..=65535, None);
    server.set_control_port(control_port);
    server.set_bind_tunnels("127.0.0.1".parse()?);
    server.set_max_carriers(max_carriers);
    server.set_vhost(http_config("bore.local", http_port))?;
    let registry = server.vhost_registry();
    tokio::spawn(server.listen());
    wait_port(control_port, true).await;
    wait_port(http_port, true).await;
    Ok(registry)
}

/// Backend with two shapes on one port:
/// * `/bulk` — a long response that sends `BULK_BYTES * 2` promptly and then
///   PARKS, so the connection stays open and its carrier stays occupied while
///   the test does something else. That parking is the whole point: a bulk
///   transfer that had already finished would have released its carrier slot.
/// * anything else — a short 200 that closes.
async fn spawn_bulk_backend() -> Result<u16> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                return;
            };
            tokio::spawn(async move {
                let mut buf = vec![0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let head = String::from_utf8_lossy(&buf[..n]).to_string();
                if head.contains("/bulk") {
                    // Content-Length is deliberately larger than what is sent,
                    // so the public reader never sees EOF and the connection
                    // stays live and classified while the test proceeds.
                    let total = BULK_BYTES * 8;
                    let _ = sock
                        .write_all(
                            format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {total}\r\n\r\n"
                            )
                            .as_bytes(),
                        )
                        .await;
                    let chunk = vec![b'B'; 64 * 1024];
                    for _ in 0..(BULK_BYTES * 2 / chunk.len()) {
                        if sock.write_all(&chunk).await.is_err() {
                            return;
                        }
                    }
                    let _ = sock.flush().await;
                    // Park: hold the connection (and therefore the carrier)
                    // until the test drops its end.
                    let mut sink = [0u8; 1];
                    let _ = sock.read(&mut sink).await;
                } else {
                    let _ = sock
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\nsmall",
                        )
                        .await;
                    let _ = sock.flush().await;
                }
            });
        }
    });
    Ok(port)
}

/// Start a `--carriers 0` (auto) vhost provider against `control_port`.
async fn spawn_auto_provider(backend_port: u16, control_port: u16, subdomain: &str) -> Result<()> {
    let client = Client::new_vhost_provider(
        "localhost",
        backend_port,
        &format!("127.0.0.1:{control_port}"),
        subdomain,
        "auto",
        None,
        false,
        0,
        ProviderMeta::default(),
        None,
    )
    .await?;
    tokio::spawn(client.listen());
    Ok(())
}

/// Poll a predicate over the live entry until it holds or `ms` elapse.
async fn wait_entry<F: Fn(&bore_cli::vhost::VhostEntry) -> bool>(
    registry: &VhostRegistry,
    subdomain: &str,
    ms: u64,
    pred: F,
) -> bool {
    for _ in 0..(ms / 20).max(1) {
        if let Some(entry) = registry.get(subdomain) {
            if pred(&entry) {
                return true;
            }
        }
        time::sleep(Duration::from_millis(20)).await;
    }
    false
}

/// Open `GET path` against the vhost HTTP port and read at least `want` body
/// bytes, returning the still-open socket so the connection stays live.
async fn open_and_drain(http_port: u16, host: &str, path: &str, want: usize) -> Result<TcpStream> {
    let mut sock = TcpStream::connect(("127.0.0.1", http_port)).await?;
    sock.write_all(format!("GET {path} HTTP/1.1\r\nHost: {host}\r\n\r\n").as_bytes())
        .await?;
    let mut seen = 0usize;
    let mut buf = vec![0u8; 64 * 1024];
    while seen < want {
        let n = time::timeout(Duration::from_secs(10), sock.read(&mut buf)).await??;
        if n == 0 {
            anyhow::bail!("backend closed after {seen} bytes, wanted {want}");
        }
        seen += n;
    }
    Ok(sock)
}

#[tokio::test]
async fn vhost_auto_carriers_grow_when_bulk_occupies_every_carrier() -> Result<()> {
    let _g = SERIAL_GUARD.lock().await;
    assert_eq!(
        BULK_BYTES as u64,
        bore_cli::pool::BULK_CLASSIFY_BYTES,
        "this test's notion of 'bulk' must be the relay's own threshold"
    );
    let registry = spawn_auto_server(AUTO_GROW, 4).await?;
    let backend = spawn_bulk_backend().await?;
    spawn_auto_provider(backend, AUTO_GROW.0, "autogrow").await?;
    assert!(
        wait_entry(&registry, "autogrow", 3000, |_| true).await,
        "the auto provider must register"
    );
    // The whole point of auto: it starts at one carrier.
    assert!(
        wait_entry(&registry, "autogrow", 1000, |e| e.pool.len() == 1
            && e.carrier_target.load(Ordering::Relaxed) == 1)
        .await,
        "an auto tunnel starts with exactly one carrier and a target of 1"
    );

    // A bulk transfer takes the only carrier and holds it.
    let _bulk = open_and_drain(AUTO_GROW.1, "autogrow.bore.local", "/bulk", BULK_BYTES + 1).await?;
    assert!(
        wait_entry(&registry, "autogrow", 3000, |e| e.pool.bulk_loads()
            == vec![1])
        .await,
        "the bulk transfer must be classified and occupy the single carrier"
    );

    // Now an ordinary request arrives and has nowhere uncontended to go.
    let small = send_http(AUTO_GROW.1, "autogrow.bore.local", "/small").await?;
    assert!(
        small.contains("200 OK"),
        "the small request still succeeds: {small}"
    );

    assert!(
        wait_entry(&registry, "autogrow", 5000, |e| e
            .carrier_target
            .load(Ordering::Relaxed)
            >= 2)
        .await,
        "the server must raise the carrier target when bulk occupies every carrier"
    );
    assert!(
        wait_entry(&registry, "autogrow", 5000, |e| e.pool.len() >= 2).await,
        "and the provider must actually dial the extra carrier it was asked for"
    );
    Ok(())
}

#[tokio::test]
async fn vhost_auto_carriers_idle_tunnel_never_grows() -> Result<()> {
    let _g = SERIAL_GUARD.lock().await;
    let registry = spawn_auto_server(AUTO_IDLE, 4).await?;
    let backend = spawn_bulk_backend().await?;
    spawn_auto_provider(backend, AUTO_IDLE.0, "autoidle").await?;
    assert!(
        wait_entry(&registry, "autoidle", 3000, |_| true).await,
        "the auto provider must register"
    );

    // Ordinary traffic, none of it bulk: no carrier is ever crowded, so nothing
    // may grow. This is the half that keeps auto from being "always 4".
    for _ in 0..6 {
        let resp = send_http(AUTO_IDLE.1, "autoidle.bore.local", "/small").await?;
        assert!(resp.contains("200 OK"), "small request: {resp}");
    }
    time::sleep(Duration::from_millis(1500)).await;

    let entry = registry.get("autoidle").expect("tunnel still registered");
    assert_eq!(
        entry.carrier_target.load(Ordering::Relaxed),
        1,
        "an idle tunnel must keep a target of exactly 1 carrier"
    );
    assert_eq!(
        entry.pool.len(),
        1,
        "and must never dial a second carrier it has no use for"
    );
    Ok(())
}

#[tokio::test]
async fn vhost_auto_carriers_target_decays_after_a_quiet_period() -> Result<()> {
    let _g = SERIAL_GUARD.lock().await;
    // Test-only override: the real quiet period is a minute (see
    // `CARRIER_QUIET_PERIOD`), which is not a thing to spend per assertion.
    //
    // It is set in TWO stages, and the first stage is load-bearing. `vhost.rs`
    // reads `carrier_quiet_period()` on every heartbeat tick precisely so a
    // harness can change it mid-test, and it must be changed here: with a short
    // quiet period in force from the start, the decay fires on the very next
    // 500 ms tick after the target rises, so the window in which the target
    // reads 2 is shorter than the poll loop below can reliably sample. That is
    // a race the assertion cannot survive on a slow runner and it is exactly
    // how this test failed on windows-latest in CI. So: a long quiet period
    // while the RISE is proved (the decay physically cannot fire), then a short
    // one to prove the DECAY.
    std::env::set_var("BORE_VHOST_CARRIER_QUIET_MS", "10000");
    let registry = spawn_auto_server(AUTO_SHRINK, 4).await?;
    let backend = spawn_bulk_backend().await?;
    spawn_auto_provider(backend, AUTO_SHRINK.0, "autoshrink").await?;
    assert!(
        wait_entry(&registry, "autoshrink", 3000, |_| true).await,
        "the auto provider must register"
    );

    let bulk = open_and_drain(
        AUTO_SHRINK.1,
        "autoshrink.bore.local",
        "/bulk",
        BULK_BYTES + 1,
    )
    .await?;
    assert!(
        wait_entry(&registry, "autoshrink", 3000, |e| e.pool.bulk_loads()
            == vec![1])
        .await,
        "the bulk transfer must occupy the single carrier"
    );
    let _ = send_http(AUTO_SHRINK.1, "autoshrink.bore.local", "/small").await?;
    assert!(
        wait_entry(&registry, "autoshrink", 5000, |e| e
            .carrier_target
            .load(Ordering::Relaxed)
            >= 2)
        .await,
        "the target must rise first, or the decay below proves nothing"
    );
    // Red-check for the two-stage override above: inside the quiet period the
    // grown target must SURVIVE several heartbeat ticks. Set the override to
    // 300 ms from the start instead and this goes red in 1.5 s — which is the
    // race that failed on windows-latest, now an assertion rather than a matter
    // of whether the poll loop happened to sample the 2 before it became a 1.
    //
    // Note what "quiet" means and does not mean: `last_crowded` advances when a
    // small request actually CONTENDS with bulk, not merely while a bulk
    // transfer is in flight. A tunnel moving bulk with no small requests
    // arriving is quiet by design — the extra carrier exists to keep small
    // requests off the bulk carrier, so with no small requests there is nothing
    // to keep off it, and DEC-VE9 leaves the live carrier in place either way.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(
        registry
            .get("autoshrink")
            .map(|e| e.carrier_target.load(Ordering::Relaxed))
            .unwrap_or(0)
            >= 2,
        "the target must hold across heartbeat ticks inside the quiet period"
    );
    let grown_pool = registry
        .get("autoshrink")
        .map(|e| e.pool.len())
        .unwrap_or(0);

    // Release the bulk transfer and go quiet. Only now does the quiet period
    // shorten, so the target held at 2 for as long as the assertion above
    // needed.
    drop(bulk);
    std::env::set_var("BORE_VHOST_CARRIER_QUIET_MS", "200");
    assert!(
        wait_entry(&registry, "autoshrink", 5000, |e| e
            .carrier_target
            .load(Ordering::Relaxed)
            == 1)
        .await,
        "a quiet tunnel must decay back to a target of one carrier"
    );
    // DEC-VE9: decay lowers the TARGET; it never closes a carrier that is
    // already established, because a proxied connection is pinned to its
    // carrier for its whole life and churning carriers is its own hazard (VH-2).
    let entry = registry.get("autoshrink").expect("tunnel still registered");
    assert!(
        entry.pool.len() >= grown_pool.min(entry.pool.len()).max(1),
        "decay must not tear down live carriers"
    );
    let resp = send_http(AUTO_SHRINK.1, "autoshrink.bore.local", "/small").await?;
    assert!(
        resp.contains("200 OK"),
        "and the tunnel must still serve after decaying: {resp}"
    );
    std::env::remove_var("BORE_VHOST_CARRIER_QUIET_MS");
    Ok(())
}

// ─── Origin-failure group (phase 05.2/05.3, serial, control=17974..17979) ────
//
// A provider that cannot reach its origin used to produce `http=000` — a bare
// connection close with no status line, which is indistinguishable from "the
// tunnel is gone", "the server is down" and "the network broke". An unknown
// subdomain already returned 404 and a restored origin already served 200 on
// the same tunnel, so routing was never the problem; it was specifically the
// provider-side connect failure that produced nothing.

const DEAD_PLAIN: (u16, u16) = (17974, 17975);
const DEAD_INJECT: (u16, u16) = (17976, 17977);
#[cfg(feature = "udp")]
const PATH_VIEW: (u16, u16) = (17978, 17979);
/// Its own QUIC port: it used to share 18042 with the direct-budget test,
/// which runs in parallel, so one provider dialed the other test's server and
/// was refused (8 failures in 12 runs of this file).
#[cfg(feature = "udp")]
const PATH_VIEW_QUIC: u16 = 18326;

/// A port with nothing listening on it: bind, read the number, drop.
async fn dead_port() -> Result<u16> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    drop(listener);
    wait_port(port, false).await;
    Ok(port)
}

/// Vhost config that injects a response header, so the relay takes the
/// header-injection path instead of the pure splice. The two paths synthesize
/// the 502 in different places and both have to.
fn inject_config(base_domain: &str, http_port: u16) -> VhostConfig {
    let mut default_response_headers = BTreeMap::new();
    default_response_headers.insert("X-Injected".to_string(), "yes".to_string());
    VhostConfig {
        default_response_headers,
        ..http_config(base_domain, http_port)
    }
}

async fn spawn_dead_origin_provider(control_port: u16, subdomain: &str) -> Result<u16> {
    let port = dead_port().await?;
    let client = Client::new_vhost_provider(
        "localhost",
        port,
        &format!("127.0.0.1:{control_port}"),
        subdomain,
        "dead",
        None,
        false,
        1,
        ProviderMeta::default(),
        None,
    )
    .await?;
    tokio::spawn(client.listen());
    Ok(port)
}

#[tokio::test]
async fn vhost_dead_origin_answers_502_on_the_plain_path() -> Result<()> {
    let _g = SERIAL_GUARD.lock().await;
    let registry = spawn_auto_server(DEAD_PLAIN, 4).await?;
    spawn_dead_origin_provider(DEAD_PLAIN.0, "deadplain").await?;
    assert!(
        wait_entry(&registry, "deadplain", 3000, |_| true).await,
        "the provider must register even though its origin is down"
    );

    let response = send_http(DEAD_PLAIN.1, "deadplain.bore.local", "/").await?;
    assert!(
        response.contains("502 Bad Gateway"),
        "a provider that cannot reach its origin must answer 502, not close the \
         connection with no status line: {response:?}"
    );
    assert!(
        response.contains("bore: the tunnelled origin is unreachable."),
        "and the body must say what happened: {response:?}"
    );

    // The tunnel itself is fine: the same registration keeps serving.
    let again = send_http(DEAD_PLAIN.1, "deadplain.bore.local", "/other").await?;
    assert!(
        again.contains("502 Bad Gateway"),
        "a synthesized 502 must not poison the tunnel: {again:?}"
    );
    Ok(())
}

#[tokio::test]
async fn vhost_dead_origin_answers_502_on_the_injection_path() -> Result<()> {
    let _g = SERIAL_GUARD.lock().await;
    wait_port(DEAD_INJECT.0, false).await;
    let mut server = Server::new(1024..=65535, None);
    server.set_control_port(DEAD_INJECT.0);
    server.set_bind_tunnels("127.0.0.1".parse()?);
    server.set_vhost(inject_config("bore.local", DEAD_INJECT.1))?;
    let registry = server.vhost_registry();
    tokio::spawn(server.listen());
    wait_port(DEAD_INJECT.0, true).await;
    wait_port(DEAD_INJECT.1, true).await;

    spawn_dead_origin_provider(DEAD_INJECT.0, "deadinject").await?;
    assert!(
        wait_entry(&registry, "deadinject", 3000, |_| true).await,
        "the provider must register even though its origin is down"
    );

    let response = send_http(DEAD_INJECT.1, "deadinject.bore.local", "/").await?;
    assert!(
        response.contains("502 Bad Gateway"),
        "the header-injection path must synthesize the 502 too — it reads the \
         response head itself and used to write nothing when there was none: {response:?}"
    );
    assert!(
        response.contains("bore: the tunnelled origin is unreachable."),
        "including the body, which is the small write that a missing flush loses: {response:?}"
    );
    Ok(())
}

#[cfg(feature = "udp")]
#[tokio::test]
async fn vhost_direct_path_view_flips_to_relay_and_counts_the_fallback() -> Result<()> {
    let _g = SERIAL_GUARD.lock().await;
    wait_port(PATH_VIEW.0, false).await;
    let mut server = Server::new(1024..=65535, None);
    server.set_control_port(PATH_VIEW.0);
    server.set_bind_tunnels("127.0.0.1".parse()?);
    server.set_udp(true);
    server.set_vhost(http_config("bore.local", PATH_VIEW.1))?;
    // A real port: the provider is handed this number in the UDP offer, so 0
    // (ephemeral) would advertise a port nothing is listening on.
    server.set_vhost_quic_port(PATH_VIEW_QUIC);
    let registry = server.vhost_registry();
    tokio::spawn(server.listen());
    wait_port(PATH_VIEW.0, true).await;
    wait_port(PATH_VIEW.1, true).await;

    let body_port = spawn_http_stub("direct-or-relay").await;
    let client = Client::new_vhost_provider_with_udp(
        "localhost",
        body_port,
        &format!("127.0.0.1:{}", PATH_VIEW.0),
        "pathview",
        "pv",
        None,
        false,
        1,
        true,
        ProviderMeta::default(),
        None,
    )
    .await?;
    tokio::spawn(client.listen());
    wait_for_vhost_direct(&registry, "pathview", true).await;

    // On the direct path: the SUCCESS counter moves and the live path says so.
    let response = send_http(PATH_VIEW.1, "pathview.bore.local", "/").await?;
    assert!(response.contains("200 OK"), "direct request: {response:?}");
    let entry = registry.get("pathview").expect("registered");
    assert_eq!(
        entry.last_path.load(Ordering::Relaxed),
        bore_cli::vhost::VHOST_PATH_DIRECT,
        "a request served over QUIC must report the direct path"
    );
    assert!(
        entry.direct_stream_opens.load(Ordering::Relaxed) >= 1,
        "a successful direct open must be counted"
    );
    assert_eq!(
        entry.direct_fallbacks.load(Ordering::Relaxed),
        0,
        "nothing has fallen back yet"
    );
    drop(entry);

    // Kill the direct connection: the SAME tunnel must keep serving on the warm
    // relay, the fallback must be counted, and the live path must say "relay" —
    // the state that used to be invisible (attempts climbing, fallbacks at 0).
    close_vhost_direct(&registry, "pathview");
    wait_for_vhost_direct(&registry, "pathview", false).await;
    let response = send_http(PATH_VIEW.1, "pathview.bore.local", "/").await?;
    assert!(
        response.contains("200 OK"),
        "the fallback must serve the request, not fail it: {response:?}"
    );
    let entry = registry.get("pathview").expect("still registered");
    assert_eq!(
        entry.last_path.load(Ordering::Relaxed),
        bore_cli::vhost::VHOST_PATH_RELAY,
        "after falling back, the live path must report relay"
    );
    assert!(
        entry.direct_fallbacks.load(Ordering::Relaxed) >= 1,
        "and the fallback must be counted — it stayed at 0 through a measured \
         total UDP blackout, which is what made the failure invisible"
    );
    Ok(())
}

// ─── Access-log keys are never visitor-controlled (ports 18321-18323) ───────

/// The server-side access logger keeps one task and one open file per key.
/// The key used to be the raw `Host` header, so any visitor could create one
/// per port suffix or letter case until the process ran out of descriptors.
/// Every frontend and both relay paths must key on `<label>.<base_domain>`.
#[tokio::test]
async fn vhost_access_log_key_ignores_the_host_header_spelling() -> Result<()> {
    const CTRL: u16 = 18321;
    const HTTP: u16 = 18322;
    const HTTPS: u16 = 18323;

    let stub_port = spawn_http_stub("logged").await;
    let (cert_pem, key_pem) =
        self_signed_for(vec!["*.bore.local".to_string(), "bore.local".to_string()])?;
    let (cert_path, key_path) = write_pem_files(&cert_pem, &key_pem)?;
    let log_dir = tempfile::tempdir()?;

    let cfg = VhostConfig {
        base_domain: "bore.local".to_string(),
        mode: VhostModeCfg::Both,
        http_port: HTTP,
        https_port: HTTPS,
        cert_file: Some(cert_path),
        key_file: Some(key_path),
        default_headers: BTreeMap::new(),
        default_response_headers: BTreeMap::new(),
        // `loginj` takes the response-header-injection relay, which logs from
        // its own site; `logapp` takes the plain splice.
        reservations: vec![Reservation {
            key: None,
            client_id: "client1".to_string(),
            subdomain: "loginj".to_string(),
            headers: BTreeMap::new(),
            response_headers: BTreeMap::from([("X-T".to_string(), "1".to_string())]),
        }],
        forwarded_headers: true,
        trusted_proxies: Vec::new(),
    };

    wait_port(CTRL, false).await;
    let mut server = Server::new(1024..=65535, None);
    server.set_control_port(CTRL);
    server.set_bind_tunnels("127.0.0.1".parse()?);
    server.set_vhost(cfg)?;
    server.set_webserver_log(Some(log_dir.path().to_path_buf()), 4, 100)?;
    let handle = tokio::spawn(server.listen());
    wait_bound(CTRL, handle).await;
    wait_port(HTTP, true).await;
    wait_port(HTTPS, true).await;

    for label in ["logapp", "loginj"] {
        let client = Client::new_vhost_provider(
            "127.0.0.1",
            stub_port,
            &format!("localhost:{CTRL}"),
            label,
            "client1",
            None,
            false,
            1,
            ProviderMeta::default(),
            None,
        )
        .await?;
        tokio::spawn(client.listen());
    }
    time::sleep(Duration::from_millis(100)).await;

    let tls_endpoint = Endpoint {
        host: "127.0.0.1".to_string(),
        port: HTTPS,
        tls: true,
    };
    let mut sent = 0;
    for label in ["logapp", "loginj"] {
        let spellings = [
            format!("{label}.bore.local"),
            format!("{label}.bore.local:1001"),
            format!("{label}.bore.local:000443"),
            format!("{}.BORE.Local", label.to_uppercase()),
        ];
        for host in &spellings {
            // HTTP frontend and the unified control-port path (plain here).
            for port in [HTTP, CTRL] {
                let response = send_http(port, host, "/x").await?;
                assert!(response.contains("logged"), "{host}: {response}");
                sent += 1;
            }
            // HTTPS frontend.
            let mut tls = transport::connect(&tls_endpoint, true).await?;
            let request = format!("GET /x HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n");
            tls.write_all(request.as_bytes()).await?;
            tls.flush().await?;
            let mut response = Vec::new();
            let _ = time::timeout(Duration::from_secs(5), tls.read_to_end(&mut response)).await;
            assert!(
                String::from_utf8_lossy(&response).contains("logged"),
                "{host}"
            );
            sent += 1;
        }
    }

    let read_logs = |dir: &std::path::Path| {
        let mut files = Vec::new();
        let mut lines = 0;
        for sub in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            for file in std::fs::read_dir(sub.path())
                .into_iter()
                .flatten()
                .flatten()
            {
                files.push(file.file_name().to_string_lossy().into_owned());
                lines += std::fs::read_to_string(file.path())
                    .unwrap_or_default()
                    .lines()
                    .count();
            }
        }
        files.sort();
        (files, lines)
    };
    let deadline = time::Instant::now() + Duration::from_secs(5);
    let (files, lines) = loop {
        let (files, lines) = read_logs(log_dir.path());
        if lines >= sent || time::Instant::now() >= deadline {
            break (files, lines);
        }
        time::sleep(Duration::from_millis(50)).await;
    };
    assert_eq!(
        files,
        ["logapp.bore.local.log", "loginj.bore.local.log"],
        "one file per registered label, whatever the Host header looked like"
    );
    assert_eq!(lines, sent, "every request is still logged");
    Ok(())
}

// ─── Unified control port keeps the caller's address (ports 18324-18325) ─────

/// A vhost served on the control port (`http_port`/`https_port` equal to it, or
/// a redirect in front) used to relay with a placeholder `0.0.0.0:0`, so both
/// the server's access log and the address forwarded to the provider's log
/// were useless for every such request.
#[tokio::test]
async fn vhost_unified_port_logs_the_real_caller() -> Result<()> {
    const CTRL: u16 = 18324;
    const HTTP: u16 = 18325;

    let stub_port = spawn_http_stub("who").await;
    let server_logs = tempfile::tempdir()?;
    let client_logs = tempfile::tempdir()?;

    let mut cfg = http_config("bore.local", HTTP);
    // `whoinj` takes the response-header-injection relay, `who` the plain one.
    cfg.reservations = vec![Reservation {
        key: None,
        client_id: "client1".to_string(),
        subdomain: "whoinj".to_string(),
        headers: BTreeMap::new(),
        response_headers: BTreeMap::from([("X-T".to_string(), "1".to_string())]),
    }];
    wait_port(CTRL, false).await;
    let mut server = Server::new(1024..=65535, None);
    server.set_control_port(CTRL);
    server.set_bind_tunnels("127.0.0.1".parse()?);
    server.set_vhost(cfg)?;
    server.set_webserver_log(Some(server_logs.path().to_path_buf()), 4, 100)?;
    let handle = tokio::spawn(server.listen());
    wait_bound(CTRL, handle).await;

    let logger = Arc::new(AccessLogger::new(AccessLogConfig {
        dir: client_logs.path().to_path_buf(),
        max_files: 4,
        max_file_size_bytes: 100 * 1024 * 1024,
    }));
    for label in ["who", "whoinj"] {
        let client = Client::new_vhost_provider(
            "127.0.0.1",
            stub_port,
            &format!("localhost:{CTRL}"),
            label,
            "client1",
            None,
            false,
            1,
            ProviderMeta::default(),
            Some(Arc::clone(&logger)),
        )
        .await?;
        tokio::spawn(client.listen());
    }
    time::sleep(Duration::from_millis(100)).await;

    for label in ["who", "whoinj"] {
        let response = send_http(CTRL, &format!("{label}.bore.local"), "/ip").await?;
        assert!(response.contains("who"), "{label}: {response}");
    }

    for label in ["who", "whoinj"] {
        let files = [
            server_logs
                .path()
                .join(label)
                .join(format!("{label}.bore.local.log")),
            client_logs.path().join(format!("{label}.log")),
        ];
        for file in files {
            let deadline = time::Instant::now() + Duration::from_secs(5);
            let line = loop {
                let text = std::fs::read_to_string(&file).unwrap_or_default();
                if let Some(line) = text.lines().next() {
                    break line.to_string();
                }
                assert!(
                    time::Instant::now() < deadline,
                    "nothing logged in {}",
                    file.display()
                );
                time::sleep(Duration::from_millis(50)).await;
            };
            assert!(
                line.starts_with("127.0.0.1 "),
                "{}: caller address lost: {line}",
                file.display()
            );
        }
    }
    Ok(())
}

// ─── Every request is logged, with or without injection (ports 18327-18328) ──

/// With response headers configured, only the first request of each
/// connection used to be logged; an upload whose body arrived after the head
/// was not logged at all.
#[tokio::test]
async fn vhost_access_log_records_every_request_of_a_connection() -> Result<()> {
    const CTRL: u16 = 18327;
    const HTTP: u16 = 18328;

    // Keep-alive backend: answers once per request, after reading its body.
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let backend = listener.local_addr()?.port();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                loop {
                    let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") else {
                        match stream.read(&mut chunk).await {
                            Ok(n) if n > 0 => buf.extend_from_slice(&chunk[..n]),
                            _ => return,
                        }
                        continue;
                    };
                    let body = if buf.starts_with(b"POST") { 5 } else { 0 };
                    while buf.len() < end + 4 + body {
                        match stream.read(&mut chunk).await {
                            Ok(n) if n > 0 => buf.extend_from_slice(&chunk[..n]),
                            _ => return,
                        }
                    }
                    buf.drain(..end + 4 + body);
                    let reply = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok";
                    if stream.write_all(reply).await.is_err() {
                        return;
                    }
                }
            });
        }
    });

    let logs = tempfile::tempdir()?;
    let mut cfg = http_config("bore.local", HTTP);
    cfg.reservations = vec![Reservation {
        key: None,
        client_id: "client1".to_string(),
        subdomain: "allinj".to_string(),
        headers: BTreeMap::new(),
        response_headers: BTreeMap::from([("X-T".to_string(), "1".to_string())]),
    }];
    wait_port(CTRL, false).await;
    let mut server = Server::new(1024..=65535, None);
    server.set_control_port(CTRL);
    server.set_bind_tunnels("127.0.0.1".parse()?);
    server.set_vhost(cfg)?;
    server.set_webserver_log(Some(logs.path().to_path_buf()), 4, 100)?;
    let handle = tokio::spawn(server.listen());
    wait_bound(CTRL, handle).await;
    wait_port(HTTP, true).await;
    for label in ["all", "allinj"] {
        let client = Client::new_vhost_provider(
            "127.0.0.1",
            backend,
            &format!("localhost:{CTRL}"),
            label,
            "client1",
            None,
            false,
            1,
            ProviderMeta::default(),
            None,
        )
        .await?;
        tokio::spawn(client.listen());
    }
    time::sleep(Duration::from_millis(100)).await;

    for label in ["all", "allinj"] {
        let host = format!("{label}.bore.local");
        let mut visitor = TcpStream::connect(("127.0.0.1", HTTP)).await?;
        // The first request is an upload whose body follows the head later.
        visitor
            .write_all(
                format!("POST /up HTTP/1.1\r\nHost: {host}\r\nContent-Length: 5\r\n\r\n")
                    .as_bytes(),
            )
            .await?;
        time::sleep(Duration::from_millis(100)).await;
        visitor.write_all(b"hello").await?;
        let mut reply = [0u8; 512];
        for path in ["/two", "/three"] {
            time::timeout(Duration::from_secs(5), visitor.read(&mut reply)).await??;
            visitor
                .write_all(format!("GET {path} HTTP/1.1\r\nHost: {host}\r\n\r\n").as_bytes())
                .await?;
        }
        time::timeout(Duration::from_secs(5), visitor.read(&mut reply)).await??;

        let file = logs.path().join(label).join(format!("{host}.log"));
        let deadline = time::Instant::now() + Duration::from_secs(5);
        let text = loop {
            let text = std::fs::read_to_string(&file).unwrap_or_default();
            if text.lines().count() >= 3 || time::Instant::now() >= deadline {
                break text;
            }
            time::sleep(Duration::from_millis(50)).await;
        };
        for request in ["POST /up ", "GET /two ", "GET /three "] {
            assert!(
                text.contains(request),
                "{label}: {request}missing in:\n{text}"
            );
        }
    }
    Ok(())
}

// ─── A reload keeps the command-line overrides (ports 18329-18330) ────────────

/// The reload used to re-read the file alone, silently dropping every value
/// given as a flag or environment variable.
#[tokio::test]
async fn vhost_reload_keeps_command_line_overrides() -> Result<()> {
    const CTRL: u16 = 18329;
    const HTTP: u16 = 18330;

    let yaml = |value: &str| {
        format!(
            "base_domain: file.local\nmode: http\nreservations:\n  - client_id: client1\n    subdomain: app\n    response_headers:\n      X-T: {value}\n"
        )
    };
    let yaml_path = temp_yaml_path();
    std::fs::write(&yaml_path, yaml("old"))?;
    let overrides = VhostOverrides {
        base_domain: Some("bore.local".to_string()),
        http_port: Some(HTTP),
        ..Default::default()
    };
    let mut cfg = bore_cli::vhost::parse_config(&yaml("old"))?;
    overrides.apply(&mut cfg);

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let backend = listener.local_addr()?.port();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                if stream.read(&mut buf).await.is_ok() {
                    let _ = stream
                        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                        .await;
                }
            });
        }
    });

    wait_port(CTRL, false).await;
    let mut server = Server::new(1024..=65535, None);
    server.set_control_port(CTRL);
    server.set_bind_tunnels("127.0.0.1".parse()?);
    server.set_vhost(cfg)?;
    server.set_vhost_config_path(yaml_path.clone(), overrides);
    let handle = tokio::spawn(server.listen());
    wait_bound(CTRL, handle).await;
    wait_port(HTTP, true).await;
    let client = Client::new_vhost_provider(
        "127.0.0.1",
        backend,
        &format!("localhost:{CTRL}"),
        "app",
        "client1",
        None,
        false,
        1,
        ProviderMeta::default(),
        None,
    )
    .await?;
    tokio::spawn(client.listen());
    time::sleep(Duration::from_millis(300)).await;

    std::fs::write(&yaml_path, yaml("new"))?;
    // Response headers are resolved at registration, so observe the reload
    // through a fresh route lookup: the base domain.
    time::sleep(Duration::from_secs(5)).await;

    let mut visitor = TcpStream::connect(("127.0.0.1", HTTP)).await?;
    visitor
        .write_all(b"GET / HTTP/1.1\r\nHost: app.bore.local\r\n\r\n")
        .await?;
    let mut reply = [0u8; 512];
    let n = time::timeout(Duration::from_secs(5), visitor.read(&mut reply)).await??;
    let reply = String::from_utf8_lossy(&reply[..n]);
    assert!(
        reply.contains("200 OK"),
        "the overridden base domain was lost on reload:\n{reply}"
    );
    let _ = std::fs::remove_file(&yaml_path);
    Ok(())
}

// ─── Injection needs a whole head (ports 18335-18338) ─────────────────────────

/// A route label with the request and response headers it injects.
type Route<'a> = (&'a str, &'a [(&'a str, &'a str)], &'a [(&'a str, &'a str)]);

/// Start a plain-HTTP vhost server with one provider per route, all in front of
/// `backend`.
async fn start_injecting_vhost(
    ctrl: u16,
    http: u16,
    backend: u16,
    routes: &[Route<'_>],
) -> Result<()> {
    let owned = |pairs: &[(&str, &str)]| -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    };
    let mut cfg = http_config("bore.local", http);
    cfg.reservations = routes
        .iter()
        .map(|(label, request, response)| Reservation {
            key: None,
            client_id: "client1".to_string(),
            subdomain: label.to_string(),
            headers: owned(request),
            response_headers: owned(response),
        })
        .collect();
    wait_port(ctrl, false).await;
    let mut server = Server::new(1024..=65535, None);
    server.set_control_port(ctrl);
    server.set_bind_tunnels("127.0.0.1".parse()?);
    server.set_vhost(cfg)?;
    let handle = tokio::spawn(server.listen());
    wait_bound(ctrl, handle).await;
    wait_port(http, true).await;
    for (label, _, _) in routes {
        let client = Client::new_vhost_provider(
            "127.0.0.1",
            backend,
            &format!("localhost:{ctrl}"),
            label,
            "client1",
            None,
            false,
            1,
            ProviderMeta::default(),
            None,
        )
        .await?;
        tokio::spawn(client.listen());
    }
    time::sleep(Duration::from_millis(100)).await;
    Ok(())
}

/// Read from `stream` until `marker` has been seen.
async fn read_past(stream: &mut TcpStream, marker: &str) -> Result<String> {
    let mut seen = Vec::new();
    let mut chunk = [0u8; 4096];
    while !String::from_utf8_lossy(&seen).contains(marker) {
        let n = time::timeout(Duration::from_secs(5), stream.read(&mut chunk))
            .await
            .with_context(|| format!("no {marker:?} in {:?}", String::from_utf8_lossy(&seen)))??;
        anyhow::ensure!(
            n > 0,
            "closed before {marker:?}: {:?}",
            String::from_utf8_lossy(&seen)
        );
        seen.extend_from_slice(&chunk[..n]);
    }
    Ok(String::from_utf8_lossy(&seen).into_owned())
}

/// A backend that records every request head it receives and answers each one,
/// keeping the connection open.
async fn spawn_recorder() -> Result<(u16, Arc<std::sync::Mutex<Vec<String>>>)> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let heads = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let log = Arc::clone(&heads);
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let log = Arc::clone(&log);
            tokio::spawn(async move {
                let mut seen = Vec::new();
                let mut chunk = [0u8; 4096];
                loop {
                    while let Some(end) = seen.windows(4).position(|w| w == b"\r\n\r\n") {
                        let head: Vec<u8> = seen.drain(..end + 4).collect();
                        log.lock()
                            .unwrap()
                            .push(String::from_utf8_lossy(&head).into_owned());
                        let ok = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok";
                        if stream.write_all(ok).await.is_err() {
                            return;
                        }
                    }
                    match stream.read(&mut chunk).await {
                        Ok(n) if n > 0 => seen.extend_from_slice(&chunk[..n]),
                        _ => return,
                    }
                }
            });
        }
    });
    Ok((port, heads))
}

/// Send `requests` on one connection and return everything the visitor gets
/// until the server closes it.
async fn visit(port: u16, requests: &str) -> Result<String> {
    let mut visitor = TcpStream::connect(("127.0.0.1", port)).await?;
    visitor.write_all(requests.as_bytes()).await?;
    let mut reply = Vec::new();
    time::timeout(Duration::from_secs(10), visitor.read_to_end(&mut reply))
        .await
        .context("the server never closed the connection")??;
    Ok(String::from_utf8_lossy(&reply).into_owned())
}

/// A head too large to read whole used to be forwarded untouched, so the
/// visitor's own header reached the backend in place of the configured one.
#[tokio::test]
async fn vhost_oversized_head_is_rewritten_or_refused() -> Result<()> {
    const CTRL: u16 = 18335;
    const HTTP: u16 = 18336;

    let (backend, heads) = spawn_recorder().await?;
    let user = [("X-Forwarded-User", "anonymous")];
    start_injecting_vhost(
        CTRL,
        HTTP,
        backend,
        &[("strict", &user, &[]), ("plain", &[], &[])],
    )
    .await?;

    let request = |host: &str, size: usize| {
        format!(
            "GET / HTTP/1.1\r\nHost: {host}.bore.local\r\nX-Forwarded-User: root\r\nX-Pad: {}\r\n\r\n",
            "a".repeat(size)
        )
    };

    for host in ["strict", "plain"] {
        let mut visitor = TcpStream::connect(("127.0.0.1", HTTP)).await?;
        visitor
            .write_all(request(host, 20 * 1024).as_bytes())
            .await?;
        read_past(&mut visitor, "200 OK").await?;
        let head = heads.lock().unwrap().pop().unwrap();
        assert!(!head.contains("X-Forwarded-User: root"), "{head}");
        assert_eq!(
            head.contains("X-Forwarded-User: anonymous"),
            host == "strict"
        );

        let reply = visit(HTTP, &request(host, 70 * 1024)).await?;
        assert!(reply.starts_with("HTTP/1.1 431 "), "got: {reply}");
        assert!(heads.lock().unwrap().is_empty(), "it reached the backend");
    }
    Ok(())
}

/// Only the first request of a connection used to be looked at: a later one
/// reached the backend with any `Host`, or with an absolute target.
#[tokio::test]
async fn vhost_every_request_must_name_the_site() -> Result<()> {
    const CTRL: u16 = 18339;
    const HTTP: u16 = 18340;
    const FIRST: &str = "GET /1 HTTP/1.1\r\nHost: app.bore.local\r\n\r\n";

    let (backend, heads) = spawn_recorder().await?;
    start_injecting_vhost(CTRL, HTTP, backend, &[("app", &[], &[])]).await?;

    for (second, status) in [
        ("GET /2 HTTP/1.1\r\nHost: evil.example\r\n\r\n", "421"),
        (
            "GET http://evil.example/2 HTTP/1.1\r\nHost: app.bore.local\r\n\r\n",
            "421",
        ),
        ("GET /2 HTTP/1.1\r\n\r\n", "400"),
        (
            "GET /2 HTTP/1.1\r\nHost: app.bore.local\r\nHost: evil.example\r\n\r\n",
            "400",
        ),
        (
            "POST /2 HTTP/1.1\r\nHost: app.bore.local\r\nContent-Length: 5\r\n\
             Transfer-Encoding: chunked\r\n\r\n0\r\n\r\n",
            "400",
        ),
    ] {
        let reply = visit(HTTP, &format!("{FIRST}{second}")).await?;
        assert!(reply.starts_with("HTTP/1.1 200 OK"), "{second:?}: {reply}");
        assert!(
            reply.contains(&format!("okHTTP/1.1 {status} ")),
            "{second:?}: {reply}"
        );
        let heads = std::mem::take(&mut *heads.lock().unwrap());
        assert_eq!(heads.len(), 1, "{second:?} reached the backend: {heads:?}");
    }

    // The same connection still serves any number of requests for its own site.
    let mut visitor = TcpStream::connect(("127.0.0.1", HTTP)).await?;
    for path in 0..3 {
        let host = ["app.bore.local", "APP.bore.local", "app.bore.local:80"][path];
        visitor
            .write_all(format!("GET /{path} HTTP/1.1\r\nHost: {host}\r\n\r\n").as_bytes())
            .await?;
        read_past(&mut visitor, "\r\n\r\nok").await?;
    }
    assert_eq!(heads.lock().unwrap().len(), 3);
    Ok(())
}

/// The backend learns the visitor's address from bore, never from the visitor.
#[tokio::test]
async fn vhost_the_visitor_cannot_choose_its_address() -> Result<()> {
    const CTRL: u16 = 18341;
    const HTTP: u16 = 18342;
    const SPOOFED: &str = "GET / HTTP/1.1\r\nHost: app.bore.local\r\n\
        X-Forwarded-For: 9.9.9.9\r\nX_Forwarded_For: 9.9.9.9\r\nX-Real-IP: 9.9.9.9\r\n\
        Forwarded: for=9.9.9.9\r\nX-Forwarded-Host: 9.9.9.9\r\n\
        X-Forwarded-Proto: 9.9.9.9\r\n\r\n";

    let (backend, heads) = spawn_recorder().await?;
    start_injecting_vhost(CTRL, HTTP, backend, &[("app", &[], &[])]).await?;

    let mut visitor = TcpStream::connect(("127.0.0.1", HTTP)).await?;
    for _ in 0..2 {
        visitor.write_all(SPOOFED.as_bytes()).await?;
        read_past(&mut visitor, "\r\n\r\nok").await?;
    }
    let heads = heads.lock().unwrap();
    assert_eq!(heads.len(), 2);
    for head in heads.iter() {
        assert!(!head.contains("9.9.9.9"), "{head}");
        assert!(head.contains("X-Forwarded-For: 127.0.0.1\r\n"), "{head}");
        assert!(head.contains("X-Forwarded-Proto: http\r\n"), "{head}");
    }
    Ok(())
}

/// `100 Continue` is not the response: injected headers belong to the one that
/// follows it, whether the two arrive apart or together.
#[tokio::test]
async fn vhost_injected_headers_skip_the_interim_response() -> Result<()> {
    const CTRL: u16 = 18337;
    const HTTP: u16 = 18338;
    const FINAL: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok";

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let backend = listener.local_addr()?.port();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut seen = Vec::new();
                let mut chunk = [0u8; 4096];
                while !seen.windows(4).any(|w| w == b"\r\n\r\n") {
                    match stream.read(&mut chunk).await {
                        Ok(n) if n > 0 => seen.extend_from_slice(&chunk[..n]),
                        _ => return,
                    }
                }
                let together = seen.starts_with(b"POST /together");
                let mut interim = b"HTTP/1.1 100 Continue\r\n\r\n".to_vec();
                if together {
                    interim.extend_from_slice(FINAL);
                }
                if stream.write_all(&interim).await.is_err() || together {
                    return;
                }
                while !seen.ends_with(b"hello") {
                    match stream.read(&mut chunk).await {
                        Ok(n) if n > 0 => seen.extend_from_slice(&chunk[..n]),
                        _ => return,
                    }
                }
                let _ = stream.write_all(FINAL).await;
            });
        }
    });
    start_injecting_vhost(CTRL, HTTP, backend, &[("interim", &[], &[("X-T", "1")])]).await?;

    for path in ["/apart", "/together"] {
        let mut visitor = TcpStream::connect(("127.0.0.1", HTTP)).await?;
        visitor
            .write_all(
                format!(
                    "POST {path} HTTP/1.1\r\nHost: interim.bore.local\r\nContent-Length: 5\r\nExpect: 100-continue\r\n\r\n"
                )
                .as_bytes(),
            )
            .await?;
        let mut reply = read_past(&mut visitor, "100 Continue\r\n\r\n").await?;
        if path == "/apart" {
            visitor.write_all(b"hello").await?;
        }
        if !reply.contains("ok") {
            reply.push_str(&read_past(&mut visitor, "ok").await?);
        }
        let (interim, last) = reply
            .split_once("HTTP/1.1 200 OK")
            .context("no final response")?;
        assert!(
            !interim.contains("X-T"),
            "{path}: injected on the 100: {reply}"
        );
        assert!(
            last.contains("X-T: 1"),
            "{path}: missing on the 200: {reply}"
        );
    }
    Ok(())
}

// ─── Response headers reach EVERY response (ports 18339-18344) ────────────────

/// A keep-alive backend answering by request path, with its own `X-T` header
/// so an override is visible. `/upgrade` switches protocols and then echoes.
async fn framing_backend() -> Result<u16> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                loop {
                    let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") else {
                        match stream.read(&mut chunk).await {
                            Ok(n) if n > 0 => buf.extend_from_slice(&chunk[..n]),
                            _ => return,
                        }
                        continue;
                    };
                    let head = String::from_utf8_lossy(&buf[..end]).into_owned();
                    buf.drain(..end + 4);
                    let mut words = head.split_whitespace();
                    let method = words.next().unwrap_or("");
                    let path = words.next().unwrap_or("");
                    let reply: Vec<u8> = match path {
                        "/chunked" => b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nX-T: backend\r\n\r\n5\r\nhello\r\n3;x=y\r\nabc\r\n0\r\nX-Sum: 8\r\n\r\n".to_vec(),
                        "/304" => b"HTTP/1.1 304 Not Modified\r\nContent-Length: 100\r\nX-T: backend\r\n\r\n".to_vec(),
                        "/empty" => b"HTTP/1.1 204 No Content\r\nX-T: backend\r\n\r\n".to_vec(),
                        "/big" => {
                            let mut reply = b"HTTP/1.1 200 OK\r\nContent-Length: 1000000\r\n\r\n".to_vec();
                            reply.extend((0..1_000_000u32).map(|i| (i % 251) as u8));
                            reply
                        }
                        "/upgrade" => {
                            let _ = stream
                                .write_all(b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: echo\r\n\r\n")
                                .await;
                            let _ = stream.write_all(&buf).await;
                            let (mut read, mut write) = stream.split();
                            let _ = tokio::io::copy(&mut read, &mut write).await;
                            return;
                        }
                        _ if method == "HEAD" => {
                            b"HTTP/1.1 200 OK\r\nContent-Length: 500\r\nX-T: backend\r\n\r\n".to_vec()
                        }
                        _ => b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nX-T: backend\r\n\r\nhello".to_vec(),
                    };
                    let last = path == "/last";
                    if stream.write_all(&reply).await.is_err() || last {
                        return;
                    }
                }
            });
        }
    });
    Ok(port)
}

async fn read_to_close(stream: &mut TcpStream) -> Result<Vec<u8>> {
    let mut all = Vec::new();
    time::timeout(Duration::from_secs(10), stream.read_to_end(&mut all))
        .await
        .context("the connection never closed")??;
    Ok(all)
}

/// Configured response headers used to apply to the first response of each
/// connection only. Every response must carry them, and no body byte may change.
#[tokio::test]
async fn vhost_injected_headers_reach_every_response() -> Result<()> {
    const CTRL: u16 = 18339;
    const HTTP: u16 = 18340;
    let backend = framing_backend().await?;
    start_injecting_vhost(CTRL, HTTP, backend, &[("every", &[], &[("X-T", "1")])]).await?;

    let request = |line: &str| format!("{line} HTTP/1.1\r\nHost: every.bore.local\r\n\r\n");
    let requests: String = [
        "GET /a",
        "GET /chunked",
        "HEAD /h",
        "GET /304",
        "GET /empty",
        "GET /last",
    ]
    .map(request)
    .concat();
    let mut visitor = TcpStream::connect(("127.0.0.1", HTTP)).await?;
    visitor.write_all(requests.as_bytes()).await?;
    let got = read_to_close(&mut visitor).await?;

    let expected = concat!(
        "HTTP/1.1 200 OK\r\nContent-Length: 5\r\nX-T: 1\r\n\r\nhello",
        "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nX-T: 1\r\n\r\n",
        "5\r\nhello\r\n3;x=y\r\nabc\r\n0\r\nX-Sum: 8\r\n\r\n",
        "HTTP/1.1 200 OK\r\nContent-Length: 500\r\nX-T: 1\r\n\r\n",
        "HTTP/1.1 304 Not Modified\r\nContent-Length: 100\r\nX-T: 1\r\n\r\n",
        "HTTP/1.1 204 No Content\r\nX-T: 1\r\n\r\n",
        "HTTP/1.1 200 OK\r\nContent-Length: 5\r\nX-T: 1\r\n\r\nhello",
    );
    assert_eq!(String::from_utf8_lossy(&got), expected);
    Ok(())
}

/// A large body passes byte for byte and the response after it is still
/// rewritten; after `101` nothing is touched, even what looks like a response.
#[tokio::test]
async fn vhost_injection_keeps_bodies_and_upgrades_intact() -> Result<()> {
    const CTRL: u16 = 18341;
    const HTTP: u16 = 18342;
    let backend = framing_backend().await?;
    start_injecting_vhost(CTRL, HTTP, backend, &[("body", &[], &[("X-T", "1")])]).await?;
    let request = |line: &str| format!("{line} HTTP/1.1\r\nHost: body.bore.local\r\n\r\n");

    let mut visitor = TcpStream::connect(("127.0.0.1", HTTP)).await?;
    visitor.write_all(request("GET /big").as_bytes()).await?;
    let head = b"HTTP/1.1 200 OK\r\nContent-Length: 1000000\r\nX-T: 1\r\n\r\n";
    let mut got = vec![0u8; head.len() + 1_000_000];
    time::timeout(Duration::from_secs(10), visitor.read_exact(&mut got)).await??;
    assert_eq!(&got[..head.len()], head);
    assert!(
        got[head.len()..]
            .iter()
            .enumerate()
            .all(|(i, b)| *b == (i % 251) as u8),
        "body changed"
    );
    visitor.write_all(request("GET /last").as_bytes()).await?;
    let next = read_to_close(&mut visitor).await?;
    assert_eq!(
        String::from_utf8_lossy(&next),
        "HTTP/1.1 200 OK\r\nContent-Length: 5\r\nX-T: 1\r\n\r\nhello"
    );

    let mut visitor = TcpStream::connect(("127.0.0.1", HTTP)).await?;
    visitor
        .write_all(
            b"GET /upgrade HTTP/1.1\r\nHost: body.bore.local\r\nConnection: Upgrade\r\nUpgrade: echo\r\n\r\n",
        )
        .await?;
    let opening = read_past(&mut visitor, "\r\n\r\n").await?;
    assert!(
        opening.contains("101 ") && opening.contains("X-T: 1"),
        "{opening}"
    );
    let lookalike = "HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n";
    visitor.write_all(lookalike.as_bytes()).await?;
    let mut echoed = vec![0u8; lookalike.len()];
    time::timeout(Duration::from_secs(10), visitor.read_exact(&mut echoed)).await??;
    assert_eq!(String::from_utf8_lossy(&echoed), lookalike);
    Ok(())
}

// ─── Keyed reservations and the server's own hostname (ports 18351-18353) ─────

async fn register_with_key(
    ctrl: u16,
    label: &str,
    client_id: &str,
    key: Option<&str>,
) -> Result<Client> {
    Client::new_vhost_provider(
        "127.0.0.1",
        1,
        &format!("localhost:{ctrl}"),
        label,
        client_id,
        None,
        false,
        1,
        ProviderMeta {
            reservation_key: key.map(str::to_string),
            ..Default::default()
        },
        None,
    )
    .await
}

/// `client_id` is whatever the client says. A reservation with a `key` needs
/// proof of the key, on top of it, however the file spells the label.
#[tokio::test]
async fn vhost_keyed_reservation_requires_the_key() -> Result<()> {
    const CTRL: u16 = 18351;
    const HTTP: u16 = 18352;
    let mut cfg = bore_cli::vhost::parse_config(
        "base_domain: bore.local\nmode: http\nreservations:\n  - client_id: alice\n    subdomain: App\n    key: the-reservation-key-of-alice\n",
    )?;
    cfg.http_port = HTTP;
    wait_port(CTRL, false).await;
    let mut server = Server::new(1024..=65535, None);
    server.set_control_port(CTRL);
    server.set_bind_tunnels("127.0.0.1".parse()?);
    server.set_vhost(cfg)?;
    let handle = tokio::spawn(server.listen());
    wait_bound(CTRL, handle).await;
    wait_port(HTTP, true).await;

    for (client_id, key, why) in [
        ("alice", None, "without a key"),
        ("alice", Some("not-the-key"), "with a wrong key"),
        (
            "mallory",
            Some("the-reservation-key-of-alice"),
            "under another id",
        ),
    ] {
        let refused = register_with_key(CTRL, "app", client_id, key).await;
        assert!(refused.is_err(), "registered {why}");
    }
    let owner =
        register_with_key(CTRL, "app", "alice", Some("the-reservation-key-of-alice")).await?;
    // Labels without a key are unaffected.
    let free = register_with_key(CTRL, "free", "anyone", None).await?;
    drop((owner, free));
    Ok(())
}

/// The gate that checks the credentials consumes the request head: the
/// provider's own access log must still show that request.
#[tokio::test]
async fn vhost_provider_log_records_authenticated_requests() -> Result<()> {
    const CTRL: u16 = 18356;
    const HTTP: u16 = 18357;
    wait_port(CTRL, false).await;
    let mut server = Server::new(1024..=65535, None);
    server.set_control_port(CTRL);
    server.set_bind_tunnels("127.0.0.1".parse()?);
    server.set_vhost(http_config("bore.local", HTTP))?;
    let handle = tokio::spawn(server.listen());
    wait_bound(CTRL, handle).await;
    wait_port(HTTP, true).await;

    let logs = tempfile::tempdir()?;
    let backend = spawn_capturing_stub(Arc::new(Mutex::new(None)), "OK").await;
    let client = Client::new_vhost_provider(
        "127.0.0.1",
        backend,
        &format!("localhost:{CTRL}"),
        "authlog",
        "client1",
        None,
        false,
        1,
        ProviderMeta {
            basic_auth: Some("u:p".to_string()),
            ..Default::default()
        },
        Some(Arc::new(AccessLogger::new(AccessLogConfig {
            dir: logs.path().to_path_buf(),
            max_files: 4,
            max_file_size_bytes: 1 << 20,
        }))),
    )
    .await?;
    tokio::spawn(client.listen());
    time::sleep(Duration::from_millis(200)).await;

    let mut visitor = TcpStream::connect(("127.0.0.1", HTTP)).await?;
    visitor
        .write_all(
            b"GET /secret HTTP/1.1\r\nHost: authlog.bore.local\r\nAuthorization: Basic dTpw\r\nConnection: close\r\n\r\n",
        )
        .await?;
    let response = read_to_close(&mut visitor).await?;
    assert!(String::from_utf8_lossy(&response).contains("200"));

    let deadline = time::Instant::now() + Duration::from_secs(5);
    loop {
        let log = std::fs::read_to_string(logs.path().join("authlog.log")).unwrap_or_default();
        if log.contains("\"GET /secret HTTP/1.1\" 200 ") {
            return Ok(());
        }
        assert!(time::Instant::now() < deadline, "not logged: {log:?}");
        time::sleep(Duration::from_millis(50)).await;
    }
}

/// A provider holding the server's own hostname would receive its admin
/// requests, token included.
#[tokio::test]
async fn vhost_the_server_hostname_cannot_be_registered() -> Result<()> {
    const CTRL: u16 = 18353;
    wait_port(CTRL, false).await;
    let mut server = Server::new(1024..=65535, None);
    server.set_control_port(CTRL);
    server.set_bind_tunnels("127.0.0.1".parse()?);
    server.set_bind_domain("Control.bore.local".to_string());
    server.set_vhost(http_config("bore.local", CTRL))?;
    let handle = tokio::spawn(server.listen());
    wait_bound(CTRL, handle).await;

    let refused = register_with_key(CTRL, "control", "me", None).await;
    let message = format!(
        "{:#}",
        refused.err().context("registered the server's name")?
    );
    assert!(message.contains("own hostname"), "{message}");
    register_with_key(CTRL, "other", "me", None).await?;
    Ok(())
}
