#![cfg(feature = "ssh-gateway")]
//! Phase 4.3 end-to-end tests (`docs/plans/plan_SshGateway/phase_04.md`): drives a
//! real `bore_cli::server::Server` with `set_ssh_gateway` configured through the
//! real OpenSSH CLI, exercising `-R` (`tcpip-forward`) public-tunnel handling,
//! `permit=`/`max-conns=`/`notes=` enforcement, transport-only-key warnings, and
//! forward teardown on session end.
//!
//! Skips (prints a warning, passes) when `ssh`/`ssh-keygen` are not on `PATH` —
//! CI installs them in phase 7.3, mirroring `ssh_gateway_spike_test.rs`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{ensure, Context, Result};
use bore_cli::vhost::{Reservation, VhostConfig, VhostModeCfg};
use bore_cli::{
    client::{Client, ProviderMeta},
    fast_link,
    secret::Proxy,
    server::Server,
    shared::CONTROL_PORT,
    sshgw::SshGatewayConfig,
    transport,
};
use lazy_static::lazy_static;
use rcgen::generate_simple_self_signed;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::process::Command;
use tokio::sync::Mutex;
use tokio::time;
use tokio_rustls::rustls::client::danger::{
    HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier,
};
use tokio_rustls::rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use tokio_rustls::rustls::{
    ClientConfig, DigitallySignedStruct, Error as TlsError, SignatureScheme,
};
use tokio_rustls::TlsConnector;

lazy_static! {
    static ref SERIAL_GUARD: Mutex<()> = Mutex::new(());
}

#[derive(Debug)]
struct TestNoVerifier;

impl ServerCertVerifier for TestNoVerifier {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> std::result::Result<ServerCertVerified, TlsError> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, TlsError> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, TlsError> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        bore_cli::transport::ring_provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}

// A realistic >=32-char admin token (same shape as `tests/admin_test.rs`).
const TOKEN: &str = "0123456789abcdef0123456789abcdef01234567";

// ---------------------------------------------------------------------------
// Harness (mirrors `tests/ssh_gateway_spike_test.rs` for the SSH CLI side and
// `tests/admin_test.rs` for the full-`Server`/admin-HTTP side).
// ---------------------------------------------------------------------------

async fn has_ssh_cli() -> bool {
    for bin in ["ssh", "ssh-keygen"] {
        match Command::new(bin).arg("-V").output().await {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return false,
            Err(_) => {}
        }
    }
    true
}

macro_rules! skip_without_ssh_cli {
    () => {
        if !has_ssh_cli().await {
            eprintln!(
                "WARNING: `ssh`/`ssh-keygen` not found on PATH — skipping {}",
                module_path!()
            );
            return Ok(());
        }
    };
}

/// For T-SSH-TLS1 (SSH-over-TLS via an `openssl s_client` `ProxyCommand`).
async fn has_openssl() -> bool {
    Command::new("openssl")
        .arg("version")
        .output()
        .await
        .is_ok()
}

macro_rules! skip_without_openssl {
    () => {
        if !has_openssl().await {
            eprintln!(
                "WARNING: `openssl` not found on PATH — skipping {}",
                module_path!()
            );
            return Ok(());
        }
    };
}

/// Generates a throwaway ed25519 keypair via the real `ssh-keygen` CLI and
/// returns the private key path (the matching `<path>.pub` is created
/// alongside it).
async fn gen_keypair(dir: &Path, name: &str) -> Result<PathBuf> {
    gen_keypair_with_comment(dir, name, "gwtest").await
}

/// Like [`gen_keypair`], but with a caller-chosen pubkey comment — the
/// comment becomes the key's [`KeyGrant::identity`] (`crate::sshgw_auth`),
/// which `resolve_route`'s reservation `client_id` check compares against.
async fn gen_keypair_with_comment(dir: &Path, name: &str, comment: &str) -> Result<PathBuf> {
    let priv_path = dir.join(name);
    let status = Command::new("ssh-keygen")
        .args(["-t", "ed25519", "-N", "", "-f"])
        .arg(&priv_path)
        .args(["-C", comment])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await
        .context("spawn ssh-keygen")?;
    ensure!(status.success(), "ssh-keygen exited with {status}");
    Ok(priv_path)
}

/// Writes an `authorized_keys` file in `auth_dir` granting `priv_path`'s
/// public key, with an optional leading authorized-keys options string (e.g.
/// `permit="port/9000-9010",max-conns=1`).
fn write_authorized_keys(auth_dir: &Path, priv_path: &Path, options: Option<&str>) -> Result<()> {
    write_authorized_keys_named(auth_dir, "authorized_keys", priv_path, options)
}

/// Like [`write_authorized_keys`], but under a caller-chosen filename —
/// `KeyStore` (`src/sshgw_auth.rs`) scans every extensionless/`.pub` file in
/// `auth_dir`, so granting a SECOND, distinct identity alongside an existing
/// one (e.g. for a same-identity-takeover test where a third session must
/// use a genuinely different key) just needs its own file.
fn write_authorized_keys_named(
    auth_dir: &Path,
    filename: &str,
    priv_path: &Path,
    options: Option<&str>,
) -> Result<()> {
    let pub_line = std::fs::read_to_string(priv_path.with_extension("pub"))?;
    let pub_line = pub_line.trim();
    let line = match options {
        Some(opts) => format!("{opts} {pub_line}\n"),
        None => format!("{pub_line}\n"),
    };
    std::fs::write(auth_dir.join(filename), line)?;
    Ok(())
}

/// Binds an ephemeral port and immediately releases it. Small accepted TOCTOU
/// race, matching the bind-then-drop idiom already used elsewhere in this
/// suite (e.g. `tests/vhost_test.rs`) to pick a free port for a listener that
/// something else will bind moments later.
async fn free_port() -> Result<u16> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    Ok(listener.local_addr()?.port())
}

// 20s cap (was 5s): a real `ssh`/subprocess-backed check needs headroom for
// CI scheduling contention, not just localhost network latency — see
// PARAMS_GRACE's history in `src/sshgw.rs` for the same class of bug.
async fn wait_port(port: u16, listening: bool) {
    for _ in 0..2000 {
        if TcpStream::connect(("127.0.0.1", port)).await.is_ok() == listening {
            return;
        }
        time::sleep(Duration::from_millis(10)).await;
    }
}

/// A local TCP echo service standing in for the "service on localhost" that
/// every named Phase 4.3 test forwards through the gateway. Binds the literal
/// IPv4 loopback, not the `"localhost"` hostname: every `-R` spec in this
/// suite targets `127.0.0.1` literally (`ssh_args`), and on a host where
/// `"localhost"` resolves IPv6-first/-only (observed on GH Actions' hosted
/// runners, not reproducible on every dev machine) `TcpListener::bind` would
/// bind `[::1]` only — the real `ssh` client's own local connect attempt to
/// `127.0.0.1:<port>` then gets a genuine `ECONNREFUSED`, which surfaces as
/// `russh::Error::ChannelOpenFailure` on the server and (pre-hardening, see
/// `run_public_forward` in `src/sshgw.rs`) tore down the whole forward. This
/// was the actual root cause of every CI failure in this suite, not a race.
async fn spawn_echo_service() -> Result<u16> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    tokio::spawn(async move {
        loop {
            let (mut stream, _) = listener.accept().await?;
            tokio::spawn(async move {
                let mut buf = [0u8; 1024];
                loop {
                    let n = stream.read(&mut buf).await?;
                    if n == 0 {
                        break;
                    }
                    stream.write_all(&buf[..n]).await?;
                }
                anyhow::Ok(())
            });
        }
        #[allow(unreachable_code)]
        anyhow::Ok(())
    });
    Ok(port)
}

/// A local TCP service that floods `X` bytes as fast as the socket accepts
/// them — a stand-in for a large download / continuously streaming video that
/// a client consumes more slowly than it is produced. Used by T-SSH-HOL1 to
/// prove one slow/stalled consumer cannot head-of-line-block its peers on the
/// same SSH connection. Drains (and ignores) any request bytes first so it
/// also works behind an HTTP-speaking edge.
async fn spawn_flood_service() -> Result<u16> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    tokio::spawn(async move {
        loop {
            let (mut stream, _) = listener.accept().await?;
            tokio::spawn(async move {
                let chunk = vec![b'X'; 65536];
                loop {
                    if stream.write_all(&chunk).await.is_err() {
                        break;
                    }
                }
                anyhow::Ok(())
            });
        }
        #[allow(unreachable_code)]
        anyhow::Ok(())
    });
    Ok(port)
}

/// Issues one HTTP/1.1 GET over `stream` and returns the full response text.
async fn http_get<S: AsyncRead + AsyncWrite + Unpin>(
    mut stream: S,
    path: &str,
    token: Option<&str>,
) -> Result<String> {
    let auth = token
        .map(|t| format!("Authorization: Bearer {t}\r\n"))
        .unwrap_or_default();
    let req = format!("GET {path} HTTP/1.1\r\nHost: x\r\n{auth}Connection: close\r\n\r\n");
    stream.write_all(req.as_bytes()).await?;
    stream.flush().await?;
    let mut buf = Vec::new();
    time::timeout(Duration::from_secs(20), stream.read_to_end(&mut buf)).await??;
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

/// Polls `GET /admin/status/data` until the response contains `needle`,
/// opening a fresh connection each attempt (the endpoint closes after one
/// reply). Unlike probing the forwarded port directly, this only touches
/// `CONTROL_PORT` — it never risks stealing the forward's own connection
/// permit (see T-SSH-PUB3: a `wait_port` probe against a `max-conns=1`
/// forward is a real proxied connection from the gateway's point of view and
/// raced the test's own first connection for the tunnel's sole permit).
// 20s cap (was 5s) — same CI-scheduling-headroom reasoning as `wait_port`.
async fn wait_admin_data_contains(needle: &str) -> Result<String> {
    for _ in 0..800 {
        let s = TcpStream::connect(("127.0.0.1", CONTROL_PORT)).await?;
        let resp = http_get(s, "/admin/status/data", Some(TOKEN)).await?;
        if resp.contains(needle) {
            return Ok(resp);
        }
        time::sleep(Duration::from_millis(25)).await;
    }
    anyhow::bail!("admin data never contained {needle:?} within timeout")
}

/// Spawns `ssh` with a piped stdout, continuously drained into a shared
/// buffer by a background task. A tunnel's info banner (§7) can be delivered
/// seconds after the session channel opens — well past any fixed-window
/// read — so the buffer must be a running accumulator, not a single `read`.
fn spawn_ssh_capturing(args: &[String], context_msg: &'static str) -> Result<SshCapture> {
    let mut child = Command::new("ssh")
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .context(context_msg)?;
    let mut stdout = child.stdout.take().expect("piped stdout");
    let buf = Arc::new(Mutex::new(String::new()));
    let buf_writer = Arc::clone(&buf);
    tokio::spawn(async move {
        let mut chunk = [0u8; 1024];
        loop {
            match stdout.read(&mut chunk).await {
                Ok(0) | Err(_) => break,
                Ok(n) => buf_writer
                    .lock()
                    .await
                    .push_str(&String::from_utf8_lossy(&chunk[..n])),
            }
        }
    });
    Ok(SshCapture { child, buf })
}

struct SshCapture {
    child: tokio::process::Child,
    buf: Arc<Mutex<String>>,
}

/// Polls the captured buffer until it contains `needle` and has stopped growing
/// (a banner arrives line by line, and callers look at more than its first
/// one), or `dur` elapses. Returns the buffer's full contents so far either way
/// (for assertion messages that show what WAS captured on a timeout).
async fn wait_buf_contains(buf: &Arc<Mutex<String>>, needle: &str, dur: Duration) -> String {
    const QUIET: Duration = Duration::from_millis(300);
    let deadline = time::Instant::now() + dur;
    let mut seen = (0, time::Instant::now());
    loop {
        {
            let s = buf.lock().await;
            if s.len() != seen.0 {
                seen = (s.len(), time::Instant::now());
            } else if s.contains(needle) && seen.1.elapsed() >= QUIET {
                return s.clone();
            }
        }
        if time::Instant::now() >= deadline {
            return buf.lock().await.clone();
        }
        time::sleep(Duration::from_millis(20)).await;
    }
}

/// Round-trips `payload` through a plain TCP connection to `port` and reports
/// whether the bytes came back unchanged — proof the forward actually carries
/// traffic end to end (real OpenSSH client -> gateway -> local service).
async fn roundtrip(port: u16, payload: &[u8]) -> Result<bool> {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).await?;
    stream.write_all(payload).await?;
    let mut buf = vec![0u8; payload.len()];
    time::timeout(Duration::from_secs(20), stream.read_exact(&mut buf)).await??;
    Ok(buf == payload)
}

/// Starts a full `Server` with the ssh-gateway enabled against `host_key_file`
/// and `authorized_keys_dir`, admin API enabled with [`TOKEN`]. Returns the
/// gateway's dedicated listening port.
async fn start_gateway_server(host_key_file: PathBuf, authorized_keys_dir: PathBuf) -> Result<u16> {
    let gw_port = free_port().await?;
    let config = SshGatewayConfig {
        port: Some(gw_port),
        host_key_file,
        authorized_keys_dir: Some(authorized_keys_dir),
        passwords_file: None,
        banner: None,
        window_size: bore_cli::sshgw::SSH_DEFAULT_WINDOW_SIZE,
        advertise_address: None,
        advertise_port: None,
    };
    let mut server = Server::new(1024..=65535, None);
    server.set_admin_token(Some(TOKEN.to_string()));
    server.set_ssh_gateway(config)?;
    tokio::spawn(server.listen());
    wait_port(CONTROL_PORT, true).await;
    wait_port(gw_port, true).await;
    Ok(gw_port)
}

/// Minimal HTTP-only [`VhostConfig`] for `base_domain` on `http_port`, with
/// the given `reservations` (empty = unrestricted).
fn vhost_config(base_domain: &str, http_port: u16, reservations: Vec<Reservation>) -> VhostConfig {
    VhostConfig {
        base_domain: base_domain.to_string(),
        mode: VhostModeCfg::Http,
        http_port,
        https_port: 443,
        cert_file: None,
        key_file: None,
        default_headers: BTreeMap::new(),
        default_response_headers: BTreeMap::new(),
        reservations,
        forwarded_headers: true,
        trusted_proxies: Vec::new(),
    }
}

/// Like [`start_gateway_server`], but also wires vhost (`vhost/<label>`
/// forwards route through the vhost HTTP frontend on `cfg.http_port`).
/// `set_vhost` must run before `set_ssh_gateway` — the gateway snapshots
/// `Server::vhost_config` at that call (see `src/sshgw.rs`
/// `tcpip_forward_vhost`).
async fn start_gateway_server_vhost(
    host_key_file: PathBuf,
    authorized_keys_dir: PathBuf,
    cfg: VhostConfig,
) -> Result<u16> {
    let http_port = cfg.http_port;
    let gw_port = free_port().await?;
    let config = SshGatewayConfig {
        port: Some(gw_port),
        host_key_file,
        authorized_keys_dir: Some(authorized_keys_dir),
        passwords_file: None,
        banner: None,
        window_size: bore_cli::sshgw::SSH_DEFAULT_WINDOW_SIZE,
        advertise_address: None,
        advertise_port: None,
    };
    let mut server = Server::new(1024..=65535, None);
    server.set_admin_token(Some(TOKEN.to_string()));
    server.set_bind_tunnels("127.0.0.1".parse()?);
    server.set_vhost(cfg)?;
    server.set_ssh_gateway(config)?;
    tokio::spawn(server.listen());
    wait_port(CONTROL_PORT, true).await;
    wait_port(gw_port, true).await;
    wait_port(http_port, true).await;
    Ok(gw_port)
}

/// Like [`start_gateway_server_vhost`], but also enables fast link transfer
/// on `fast.<cfg.base_domain>` (D16/D20: this reserves the `fast` label
/// against both native and SSH `vhost/<label>` registrations). The control
/// port carries a throwaway TLS cert purely to satisfy `set_fast_link`'s
/// HTTPS requirement — this test never makes a live HTTPS request.
async fn start_gateway_server_vhost_fast_link(
    host_key_file: PathBuf,
    authorized_keys_dir: PathBuf,
    cfg: VhostConfig,
) -> Result<u16> {
    let http_port = cfg.http_port;
    let base_domain = cfg.base_domain.clone();
    let gw_port = free_port().await?;
    let config = SshGatewayConfig {
        port: Some(gw_port),
        host_key_file,
        authorized_keys_dir: Some(authorized_keys_dir),
        passwords_file: None,
        banner: None,
        window_size: bore_cli::sshgw::SSH_DEFAULT_WINDOW_SIZE,
        advertise_address: None,
        advertise_port: None,
    };
    let (cert_pem, key_pem) = self_signed_cert()?;
    let acceptor = transport::server_tls_from_pem(cert_pem.as_bytes(), key_pem.as_bytes())?;

    let mut server = Server::new(1024..=65535, None);
    server.set_admin_token(Some(TOKEN.to_string()));
    server.set_bind_tunnels("127.0.0.1".parse()?);
    server.set_tls(acceptor);
    server.set_vhost(cfg)?;

    let args = fast_link::FastLinkServerArgs {
        enabled: true,
        vhost: Some(format!("fast.{base_domain}")),
        auth: Some("u:p".to_string()),
        wait_timeout_secs: fast_link::DEFAULT_WAIT_TIMEOUT_SECS,
        max_active: fast_link::DEFAULT_MAX_ACTIVE,
    };
    let resolution =
        fast_link::resolve_server_config(&args, server.vhost_base_domain().as_deref())?;
    server.set_fast_link(resolution.config.expect("fast link transfer enabled"))?;

    server.set_ssh_gateway(config)?;
    tokio::spawn(server.listen());
    wait_port(CONTROL_PORT, true).await;
    wait_port(gw_port, true).await;
    wait_port(http_port, true).await;
    Ok(gw_port)
}

/// Generates a throwaway self-signed cert/key pair for "localhost" (PEM),
/// same pattern as `tests/tls_test.rs`.
fn self_signed_cert() -> Result<(String, String)> {
    let key = generate_simple_self_signed(["localhost".to_string()])?;
    Ok((key.cert.pem(), key.signing_key.serialize_pem()))
}

/// Starts a full `Server` on [`CONTROL_PORT`] with the ssh-gateway enabled
/// WITHOUT a dedicated `--ssh-port` (demux only, Phase 6, D8) AND TLS
/// configured on that same control port — the scenario T-SSH-DMX1/DMX2/TLS1
/// exercise: one port serving SSH, TLS, HTTP (admin) and native bore
/// concurrently.
async fn start_demux_server(host_key_file: PathBuf, authorized_keys_dir: PathBuf) -> Result<()> {
    let (cert_pem, key_pem) = self_signed_cert()?;
    let acceptor = transport::server_tls_from_pem(cert_pem.as_bytes(), key_pem.as_bytes())?;
    let config = SshGatewayConfig {
        port: None,
        host_key_file,
        authorized_keys_dir: Some(authorized_keys_dir),
        passwords_file: None,
        banner: None,
        window_size: bore_cli::sshgw::SSH_DEFAULT_WINDOW_SIZE,
        advertise_address: None,
        advertise_port: None,
    };
    let mut server = Server::new(1024..=65535, None);
    server.set_tls(acceptor);
    server.set_admin_token(Some(TOKEN.to_string()));
    server.set_ssh_gateway(config)?;
    tokio::spawn(server.listen());
    wait_port(CONTROL_PORT, true).await;
    Ok(())
}

/// Starts the real single-port deployment shape: raw SSH, HTTPS admin/vhost,
/// and native bore all demuxed on the control port. The vhost frontend is
/// configured with `http_port == CONTROL_PORT`, so no duplicate listener is
/// spawned; HTTPS arrives through the control TLS acceptor and then routes by
/// Host in `serve_control_http`.
async fn start_unified_tls_vhost_server(
    host_key_file: PathBuf,
    authorized_keys_dir: PathBuf,
    base_domain: &str,
) -> Result<()> {
    let (cert_pem, key_pem) = self_signed_cert()?;
    let acceptor = transport::server_tls_from_pem(cert_pem.as_bytes(), key_pem.as_bytes())?;
    let config = SshGatewayConfig {
        port: None,
        host_key_file,
        authorized_keys_dir: Some(authorized_keys_dir),
        passwords_file: None,
        banner: None,
        window_size: bore_cli::sshgw::SSH_DEFAULT_WINDOW_SIZE,
        advertise_address: None,
        advertise_port: None,
    };
    let mut cfg = vhost_config(base_domain, CONTROL_PORT, vec![]);
    cfg.https_port = CONTROL_PORT;
    cfg.default_response_headers.insert(
        "Content-Security-Policy".to_string(),
        "default-src * 'unsafe-inline' 'unsafe-eval' data: blob;".to_string(),
    );
    cfg.default_response_headers.insert(
        "Strict-Transport-Security".to_string(),
        "max-age=31536000; includeSubDomains".to_string(),
    );
    cfg.default_response_headers
        .insert("X-Frame-Options".to_string(), "SAMEORIGIN".to_string());

    let mut server = Server::new(1024..=65535, None);
    server.set_tls(acceptor);
    server.set_admin_token(Some(TOKEN.to_string()));
    server.set_bind_tunnels("127.0.0.1".parse()?);
    server.set_vhost(cfg)?;
    server.set_ssh_gateway(config)?;
    tokio::spawn(server.listen());
    wait_port(CONTROL_PORT, true).await;
    Ok(())
}

/// Wrap an already-connected control-port TCP stream in a test TLS client
/// session offering browser ALPN (`h2`/`http/1.1`).
async fn control_tls_client(tcp: TcpStream) -> Result<tokio_rustls::client::TlsStream<TcpStream>> {
    let mut config =
        ClientConfig::builder_with_provider(Arc::new(bore_cli::transport::ring_provider()))
            .with_safe_default_protocol_versions()
            .context("failed to configure test TLS protocol versions")?
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(TestNoVerifier))
            .with_no_client_auth();
    config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    let connector = TlsConnector::from(Arc::new(config));
    let server_name = ServerName::try_from("localhost".to_string())?;
    Ok(connector.connect(server_name, tcp).await?)
}

async fn send_https_control_get(host: &str, path: &str) -> Result<String> {
    let tcp = TcpStream::connect(("127.0.0.1", CONTROL_PORT)).await?;
    let mut conn = control_tls_client(tcp).await?;
    let req = format!("GET {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n");
    conn.write_all(req.as_bytes()).await?;
    let mut buf = Vec::new();
    time::timeout(Duration::from_secs(20), conn.read_to_end(&mut buf)).await??;
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

async fn send_https_control_get_complete_body(host: &str, path: &str) -> Result<Vec<u8>> {
    let read_response = async {
        let tcp = TcpStream::connect(("127.0.0.1", CONTROL_PORT)).await?;
        let mut conn = control_tls_client(tcp).await?;
        let req = format!("GET {path} HTTP/1.1\r\nHost: {host}\r\n\r\n");
        conn.write_all(req.as_bytes()).await?;

        let mut resp = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            let n = conn.read(&mut chunk).await?;
            if n == 0 {
                break;
            }
            resp.extend_from_slice(&chunk[..n]);
            if let Some(header_end) = resp.windows(4).position(|w| w == b"\r\n\r\n") {
                let head = String::from_utf8_lossy(&resp[..header_end + 4]);
                let content_length = head.lines().find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().ok())?
                });
                if let Some(content_length) = content_length {
                    let body_len = resp.len().saturating_sub(header_end + 4);
                    if body_len >= content_length {
                        return Ok::<Vec<u8>, anyhow::Error>(resp);
                    }
                }
            }
        }
        Ok(resp)
    };
    time::timeout(Duration::from_secs(20), read_response)
        .await
        .context("timed out waiting for the complete HTTPS response body")?
}

async fn spawn_http_body_stub(body: Vec<u8>) -> Result<u16> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let body = Arc::new(body);
    tokio::spawn(async move {
        loop {
            let (mut conn, _) = listener.accept().await?;
            let body = Arc::clone(&body);
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let mut total = 0;
                loop {
                    let n = conn.read(&mut buf[total..]).await?;
                    total += n;
                    if n == 0 || buf[..total].windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                }
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/javascript; charset=UTF-8\r\nContent-Length: {}\r\n\r\n",
                    body.len()
                );
                conn.write_all(resp.as_bytes()).await?;
                conn.write_all(&body).await?;
                conn.flush().await?;
                time::sleep(Duration::from_secs(30)).await;
                anyhow::Ok(())
            });
        }
        #[allow(unreachable_code)]
        anyhow::Ok(())
    });
    Ok(port)
}

/// HTTP stub that serves ANY number of sequential requests on one keep-alive
/// connection (unlike [`spawn_http_body_stub`], which answers once and idles).
/// Used to guard against framing desync on the response-header-injection
/// splice path, where only the FIRST response head is rewritten.
async fn spawn_http_keepalive_stub(body: Vec<u8>) -> Result<u16> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let body = Arc::new(body);
    tokio::spawn(async move {
        loop {
            let (mut conn, _) = listener.accept().await?;
            let body = Arc::clone(&body);
            tokio::spawn(async move {
                let mut pending = Vec::new();
                let mut chunk = [0u8; 4096];
                loop {
                    // Wait for one complete request head (GET: no body).
                    while !pending.windows(4).any(|w| w == b"\r\n\r\n") {
                        let n = conn.read(&mut chunk).await?;
                        if n == 0 {
                            return anyhow::Ok(());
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
                    conn.write_all(resp.as_bytes()).await?;
                    conn.write_all(&body).await?;
                    conn.flush().await?;
                }
            });
        }
        #[allow(unreachable_code)]
        anyhow::Ok(())
    });
    Ok(port)
}

/// Read exactly one HTTP response (head + Content-Length-delimited body) off a
/// keep-alive connection. Errors if the peer over-delivers past the declared
/// body length — that is a framing desync, exactly what the injection-path
/// regression tests are guarding against.
async fn read_http_response<S: AsyncRead + Unpin>(conn: &mut S) -> Result<(String, Vec<u8>)> {
    let mut resp = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        if let Some(pos) = resp.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
        let n = conn.read(&mut chunk).await?;
        anyhow::ensure!(
            n > 0,
            "connection closed before the response head completed"
        );
        resp.extend_from_slice(&chunk[..n]);
    };
    let head = String::from_utf8_lossy(&resp[..header_end]).into_owned();
    let content_length = head
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse::<usize>().ok())?
        })
        .context("response missing Content-Length")?;
    let mut body = resp[header_end..].to_vec();
    while body.len() < content_length {
        let n = conn.read(&mut chunk).await?;
        anyhow::ensure!(n > 0, "connection closed mid-body");
        body.extend_from_slice(&chunk[..n]);
    }
    anyhow::ensure!(
        body.len() == content_length,
        "read {} bytes past the declared body — response framing desync",
        body.len() - content_length
    );
    Ok((head, body))
}

/// Fetch `path` over control-port TLS with a deliberately slow reader: a tiny
/// SO_RCVBUF plus a pause between small reads keeps the server's public socket
/// full while the relay writes, so encrypted residue is parked in the server's
/// rustls session at the final body write — the exact field shape of the
/// 36cd70d keep-alive stall (docs/vhost/VHOST_INJECTED_FLUSH_FIX.md). The request is
/// keep-alive (no `Connection: close`), so nothing but an explicit flush can
/// push that residue out.
async fn send_https_control_get_slow_reader(
    host: &str,
    path: &str,
    expected_len: usize,
) -> Result<Vec<u8>> {
    let read_response = async {
        let sock = tokio::net::TcpSocket::new_v4()?;
        sock.set_recv_buffer_size(16 * 1024)?;
        let tcp = sock
            .connect(format!("127.0.0.1:{CONTROL_PORT}").parse()?)
            .await?;
        let mut conn = control_tls_client(tcp).await?;
        let req = format!("GET {path} HTTP/1.1\r\nHost: {host}\r\n\r\n");
        conn.write_all(req.as_bytes()).await?;
        // Let the relay run ahead and fill every buffer between it and us
        // before the first read.
        time::sleep(Duration::from_millis(1500)).await;

        let mut resp = Vec::new();
        let mut chunk = [0u8; 16 * 1024];
        loop {
            let n = conn.read(&mut chunk).await?;
            anyhow::ensure!(
                n > 0,
                "keep-alive response truncated at {} of {} expected body bytes",
                resp.len(),
                expected_len
            );
            resp.extend_from_slice(&chunk[..n]);
            if let Some(header_end) = resp.windows(4).position(|w| w == b"\r\n\r\n") {
                if resp.len() - (header_end + 4) >= expected_len {
                    return Ok::<Vec<u8>, anyhow::Error>(resp);
                }
            }
            // Stay slower than the relay for the whole transfer.
            time::sleep(Duration::from_millis(1)).await;
        }
    };
    time::timeout(Duration::from_secs(60), read_response)
        .await
        .context("timed out waiting for the slow-read HTTPS response body")?
}

/// Like [`start_gateway_server`], but the server also has a TLS certificate
/// configured (`set_tls`, called before `set_ssh_gateway` per `main.rs`'s
/// real ordering — `SshGateway` snapshots `Server::tls` at that call). Used
/// by T-SSH-PUB4/PUB5 to exercise `https=on`/`force-https=on` termination on
/// a PUBLIC tunnel's own port (`edge::accept`, §5.6 of `README-SSH-GATEWAY.md`).
async fn start_gateway_server_tls(
    host_key_file: PathBuf,
    authorized_keys_dir: PathBuf,
) -> Result<u16> {
    let (cert_pem, key_pem) = self_signed_cert()?;
    let acceptor = transport::server_tls_from_pem(cert_pem.as_bytes(), key_pem.as_bytes())?;
    let gw_port = free_port().await?;
    let config = SshGatewayConfig {
        port: Some(gw_port),
        host_key_file,
        authorized_keys_dir: Some(authorized_keys_dir),
        passwords_file: None,
        banner: None,
        window_size: bore_cli::sshgw::SSH_DEFAULT_WINDOW_SIZE,
        advertise_address: None,
        advertise_port: None,
    };
    let mut server = Server::new(1024..=65535, None);
    server.set_tls(acceptor);
    server.set_admin_token(Some(TOKEN.to_string()));
    server.set_ssh_gateway(config)?;
    tokio::spawn(server.listen());
    wait_port(CONTROL_PORT, true).await;
    wait_port(gw_port, true).await;
    Ok(gw_port)
}

/// Round-trips `payload` through `openssl s_client` (TLS client, self-signed
/// cert accepted via `-verify_quiet`) against `port` and returns whether the
/// decrypted echo matches. Proves the server actually terminates TLS on that
/// port (a plain-TCP client would just see ciphertext, never a valid echo).
async fn tls_roundtrip(port: u16, payload: &[u8]) -> Result<bool> {
    let mut child = Command::new("openssl")
        .args([
            "s_client",
            "-quiet",
            "-verify_quiet",
            "-connect",
            &format!("127.0.0.1:{port}"),
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("spawn openssl s_client")?;
    let mut stdin = child.stdin.take().expect("piped stdin");
    let mut stdout = child.stdout.take().expect("piped stdout");
    stdin.write_all(payload).await?;
    stdin.flush().await?;
    let mut buf = vec![0u8; payload.len()];
    let matched = time::timeout(Duration::from_secs(20), stdout.read_exact(&mut buf))
        .await
        .is_ok()
        && buf == payload;
    drop(stdin);
    child.kill().await.ok();
    Ok(matched)
}

/// Builds `ssh` CLI args that reach the gateway through an `openssl
/// s_client` TLS tunnel (`ProxyCommand`) instead of a direct TCP connect —
/// SSH-over-TLS (T-SSH-TLS1, D4). `-verify_quiet` accepts the self-signed
/// cert without a trust store, matching how a real deployment would use a
/// CA-issued one instead.
fn ssh_proxycommand_args(
    identity: &Path,
    forwards: &[String],
    command: Option<&str>,
) -> Vec<String> {
    let proxy = format!("openssl s_client -quiet -verify_quiet -connect 127.0.0.1:{CONTROL_PORT}");
    let mut args = vec![
        "-o".into(),
        "StrictHostKeyChecking=no".into(),
        "-o".into(),
        "UserKnownHostsFile=/dev/null".into(),
        "-o".into(),
        "GlobalKnownHostsFile=/dev/null".into(),
        "-o".into(),
        "IdentitiesOnly=yes".into(),
        "-o".into(),
        "PreferredAuthentications=publickey".into(),
        "-o".into(),
        "BatchMode=yes".into(),
        "-o".into(),
        "ExitOnForwardFailure=yes".into(),
        "-o".into(),
        "ConnectTimeout=30".into(),
        "-o".into(),
        format!("ProxyCommand={proxy}"),
        "-i".into(),
        identity.display().to_string(),
    ];
    if command.is_none() {
        args.push("-N".into());
    }
    for f in forwards {
        args.push("-R".into());
        args.push(f.clone());
    }
    args.push("gwtest@127.0.0.1".into());
    if let Some(cmd) = command {
        args.push(cmd.into());
    }
    args
}

/// A local HTTP service standing in for the "service on localhost" that a
/// vhost forward proxies to: replies to every request with a fixed 200 body.
async fn spawn_http_stub(body: &'static str) -> Result<u16> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    tokio::spawn(async move {
        loop {
            let (mut conn, _) = listener.accept().await?;
            let mut buf = [0u8; 4096];
            let mut total = 0;
            loop {
                let n = conn.read(&mut buf[total..]).await?;
                total += n;
                if n == 0 || buf[..total].windows(4).any(|w| w == b"\r\n\r\n") {
                    break;
                }
            }
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            conn.write_all(resp.as_bytes()).await?;
            conn.shutdown().await?;
        }
        #[allow(unreachable_code)]
        anyhow::Ok(())
    });
    Ok(port)
}

/// Like [`spawn_http_stub`], but the backend terminates TLS with the given
/// self-signed cert — stands in for a local HTTPS service (`--backend-tls`).
async fn spawn_https_stub(cert_pem: String, key_pem: String, body: &'static str) -> Result<u16> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let acceptor = transport::server_tls_from_pem(cert_pem.as_bytes(), key_pem.as_bytes())?;
    tokio::spawn(async move {
        loop {
            let (conn, _) = listener.accept().await?;
            let acceptor = acceptor.clone();
            tokio::spawn(async move {
                let mut tls = acceptor.accept(conn).await?;
                let mut buf = [0u8; 4096];
                let mut total = 0;
                loop {
                    let n = tls.read(&mut buf[total..]).await?;
                    total += n;
                    if n == 0 || buf[..total].windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                }
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                tls.write_all(resp.as_bytes()).await?;
                tls.flush().await?;
                tls.shutdown().await?;
                anyhow::Ok(())
            });
        }
        #[allow(unreachable_code)]
        anyhow::Ok(())
    });
    Ok(port)
}

/// Issues one HTTP/1.1 GET against `port` with the given `Host` header and
/// returns the full raw response text.
async fn send_http(port: u16, host: &str, path: &str) -> Result<String> {
    send_http_auth(port, host, path, None).await
}

/// Like [`send_http`] but with an optional extra header line (e.g.
/// `"Authorization: Basic ..."`) appended before the terminating blank line.
async fn send_http_auth(
    port: u16,
    host: &str,
    path: &str,
    extra_header: Option<&str>,
) -> Result<String> {
    let mut conn = TcpStream::connect(("127.0.0.1", port)).await?;
    let extra = extra_header.map(|h| format!("{h}\r\n")).unwrap_or_default();
    let req = format!("GET {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n{extra}\r\n");
    conn.write_all(req.as_bytes()).await?;
    let mut buf = Vec::new();
    time::timeout(Duration::from_secs(20), conn.read_to_end(&mut buf)).await??;
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

/// Builds `ssh` CLI args connecting to the gateway on `gw_port` as `identity`,
/// with one `-R <bind_port>:127.0.0.1:<local_port>` per entry in `forwards`,
/// and an optional trailing remote command (mutually exclusive with `-N`,
/// which is added automatically when `command` is `None`).
fn ssh_base_args(gw_port: u16, identity: &Path) -> Vec<String> {
    vec![
        "-o".into(),
        "StrictHostKeyChecking=no".into(),
        "-o".into(),
        "UserKnownHostsFile=/dev/null".into(),
        "-o".into(),
        "GlobalKnownHostsFile=/dev/null".into(),
        "-o".into(),
        "IdentitiesOnly=yes".into(),
        "-o".into(),
        "PreferredAuthentications=publickey".into(),
        "-o".into(),
        "BatchMode=yes".into(),
        "-o".into(),
        "ExitOnForwardFailure=yes".into(),
        // Covers TCP connect AND the full SSH handshake/KEX (ssh_config(5)),
        // not just the TCP connect syscall. 5s was tuned on a fast dev
        // machine and the real `ssh` CLI's handshake reliably takes longer
        // than that on a loaded CI runner — the client then self-aborts,
        // which the server sees as "Connection reset by peer" (closing a
        // socket with unread protocol bytes still buffered sends an RST).
        // This is the actual root cause behind CI's long-standing
        // "Connection reset by peer" failures (`t_ssh_cancel1`/`pub1`/`pub2`/
        // etc.) that raising `PARAMS_GRACE` alone did not fix.
        "-o".into(),
        "ConnectTimeout=30".into(),
        "-i".into(),
        identity.display().to_string(),
        "-p".into(),
        gw_port.to_string(),
    ]
}

fn ssh_args(
    gw_port: u16,
    identity: &Path,
    forwards: &[(u16, u16)],
    command: Option<&str>,
) -> Vec<String> {
    let mut args = ssh_base_args(gw_port, identity);
    if command.is_none() {
        args.push("-N".into());
    }
    for (bind_port, local_port) in forwards {
        args.push("-R".into());
        args.push(format!("{bind_port}:127.0.0.1:{local_port}"));
    }
    args.push("gwtest@127.0.0.1".into());
    if let Some(cmd) = command {
        args.push(cmd.into());
    }
    args
}

/// Like [`ssh_args`], but each forward is a raw `-R` tail string (e.g.
/// `"vhost/pfx:0:127.0.0.1:9000"`), for the `vhost/`/`secret/` prefixed
/// bind-address forms that don't fit the `(bind_port, local_port)` shape.
fn ssh_args_raw(
    gw_port: u16,
    identity: &Path,
    raw_forwards: &[String],
    command: Option<&str>,
) -> Vec<String> {
    let mut args = ssh_base_args(gw_port, identity);
    if command.is_none() {
        args.push("-N".into());
    }
    for f in raw_forwards {
        args.push("-R".into());
        args.push(f.clone());
    }
    args.push("gwtest@127.0.0.1".into());
    if let Some(cmd) = command {
        args.push(cmd.into());
    }
    args
}

/// Builds `ssh -N -L <bind_port>:<dest>` args for a secret-consumer forward
/// (e.g. `dest = "tcp-id:1"` or `"secret/tcp-id:1"` — the destination port is
/// an ignored placeholder; it must be nonzero because OpenSSH's `-L` parser
/// rejects a literal `0` outright, unlike `-R`), which the gateway dispatches
/// as a `direct-tcpip` channel open (`channel_open_direct_tcpip`, Phase 5.3)
/// rather than a `tcpip-forward` request.
fn ssh_local_forward_args(
    gw_port: u16,
    identity: &Path,
    bind_port: u16,
    dest: &str,
) -> Vec<String> {
    let mut args = ssh_base_args(gw_port, identity);
    args.push("-N".into());
    args.push("-L".into());
    args.push(format!("{bind_port}:{dest}"));
    args.push("gwtest@127.0.0.1".into());
    args
}

/// Like [`ssh_args_raw`] but NEVER adds `-N`, even with no `exec` command —
/// used by the T-SSH-BANNER*/T-SSH-NOKILL* tests, which specifically cover
/// the bare (`-N`-less, command-less) case: `-N` (`SessionType=none`) never
/// opens a session channel at all (confirmed empirically), so it is the one
/// invocation shape that can NEVER see an info banner, and it is also not
/// what these tests are probing for (the shell-request bugfix, §7 of
/// `docs/ssh-gateway/SSH_GATEWAY.md`, is specifically about the no-`-N` path).
fn ssh_args_raw_no_n(gw_port: u16, identity: &Path, raw_forwards: &[String]) -> Vec<String> {
    let mut args = ssh_base_args(gw_port, identity);
    for f in raw_forwards {
        args.push("-R".into());
        args.push(f.clone());
    }
    args.push("gwtest@127.0.0.1".into());
    args
}

/// Like [`ssh_local_forward_args`] but omits `-N` (see `ssh_args_raw_no_n`).
fn ssh_local_forward_args_no_n(
    gw_port: u16,
    identity: &Path,
    bind_port: u16,
    dest: &str,
) -> Vec<String> {
    let mut args = ssh_base_args(gw_port, identity);
    args.push("-L".into());
    args.push(format!("{bind_port}:{dest}"));
    args.push("gwtest@127.0.0.1".into());
    args
}

/// A bare interactive `ssh host` invocation with no `-R`/`-L` at all and no
/// `-N` — used by T-SSH-NOKILL-ZERO to confirm the shell-request fix didn't
/// weaken the (still correct) rejection for a genuine no-forward mistake.
fn ssh_args_interactive_no_forward(gw_port: u16, identity: &Path) -> Vec<String> {
    let mut args = ssh_base_args(gw_port, identity);
    args.push("gwtest@127.0.0.1".into());
    args
}

// ---------------------------------------------------------------------------
// T-SSH-PUB1 — fixed-port `-R`: roundtrip + admin API shows an ssh-transport
// Public entry.
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t_ssh_pub1_fixed_port_forward_and_admin_entry() -> Result<()> {
    let _g = SERIAL_GUARD.lock().await;
    skip_without_ssh_cli!();
    wait_port(CONTROL_PORT, false).await;

    let dir = tempfile::tempdir()?;
    let auth_dir = dir.path().join("auth");
    std::fs::create_dir_all(&auth_dir)?;
    let client_priv = gen_keypair(dir.path(), "client").await?;
    write_authorized_keys(&auth_dir, &client_priv, None)?;

    let gw_port = start_gateway_server(dir.path().join("host_key"), auth_dir).await?;
    let svc_port = spawn_echo_service().await?;

    let fwd_port = 19005u16;
    let args = ssh_args(gw_port, &client_priv, &[(fwd_port, svc_port)], None);
    let mut child = Command::new("ssh")
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .context("spawn ssh -R (T-SSH-PUB1)")?;

    wait_port(fwd_port, true).await;
    assert!(
        roundtrip(fwd_port, b"ping-pub1").await?,
        "forwarded connection did not echo the request"
    );

    let s = TcpStream::connect(("127.0.0.1", CONTROL_PORT)).await?;
    let resp = http_get(s, "/admin/status/data", Some(TOKEN)).await?;
    assert!(
        resp.contains("\"transport\":\"ssh\""),
        "admin data missing ssh transport: {resp}"
    );
    assert!(
        resp.contains(&format!("\"public_port\":{fwd_port}")),
        "admin data missing public_port {fwd_port}: {resp}"
    );
    // An SSH row reports the client's SSH identification string as its
    // "client version", and is never ordered against the server's build.
    assert!(
        resp.contains("\"client_version\":\"SSH-2.0-"),
        "admin data missing the SSH identification string: {resp}"
    );
    assert!(
        resp.contains("\"client_version_status\":\"ssh\""),
        "an SSH row must carry the `ssh` status: {resp}"
    );

    child.kill().await.ok();
    Ok(())
}

// ---------------------------------------------------------------------------
// T-SSH-CAP1 — on `--ssh-port` a session takes a `--max-conns` slot when it has
// authenticated: a silent peer takes none, an authenticated one is refused when
// they are all taken.
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t_ssh_cap1_only_authenticated_sessions_take_max_conns() -> Result<()> {
    let _g = SERIAL_GUARD.lock().await;
    skip_without_ssh_cli!();
    wait_port(CONTROL_PORT, false).await;

    let dir = tempfile::tempdir()?;
    let auth_dir = dir.path().join("auth");
    std::fs::create_dir_all(&auth_dir)?;
    let client_priv = gen_keypair(dir.path(), "client").await?;
    write_authorized_keys(&auth_dir, &client_priv, None)?;

    let gw_port = free_port().await?;
    let mut server = Server::new(1024..=65535, None);
    server.set_max_conns(2);
    server.set_ssh_gateway(SshGatewayConfig {
        port: Some(gw_port),
        host_key_file: dir.path().join("host_key"),
        authorized_keys_dir: Some(auth_dir),
        passwords_file: None,
        banner: None,
        window_size: bore_cli::sshgw::SSH_DEFAULT_WINDOW_SIZE,
        advertise_address: None,
        advertise_port: None,
    })?;
    tokio::spawn(server.listen());
    wait_port(gw_port, true).await;

    let mut silent = Vec::new();
    for _ in 0..4 {
        silent.push(TcpStream::connect(("127.0.0.1", gw_port)).await?);
    }
    time::sleep(Duration::from_millis(200)).await;

    let service = spawn_echo_service().await?;
    let forward = |port: u16| {
        Command::new("ssh")
            .args(ssh_args(gw_port, &client_priv, &[(port, service)], None))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
    };
    let (first, second) = (free_port().await?, free_port().await?);
    let _one = forward(first)?;
    wait_port(first, true).await;
    // One slot is the session's, the other this connection's (once the port
    // probe above has given it back).
    let deadline = time::Instant::now() + Duration::from_secs(10);
    let held = loop {
        let mut stream = TcpStream::connect(("127.0.0.1", first)).await?;
        let mut buf = [0u8; 4];
        if stream.write_all(b"cap1").await.is_ok() && stream.read_exact(&mut buf).await.is_ok() {
            break stream;
        }
        anyhow::ensure!(time::Instant::now() < deadline, "the tunnel never served");
        time::sleep(Duration::from_millis(50)).await;
    };
    let mut two = forward(second)?;
    let status = time::timeout(Duration::from_secs(20), two.wait()).await??;
    assert!(!status.success(), "a third slot was found");
    drop((held, silent));
    Ok(())
}

// ---------------------------------------------------------------------------
// T-SSH-PUB2 — `-R 0:...`: parse the "Allocated port" ssh announces, roundtrip
// against it.
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t_ssh_pub2_auto_assigned_port_forward() -> Result<()> {
    let _g = SERIAL_GUARD.lock().await;
    skip_without_ssh_cli!();
    wait_port(CONTROL_PORT, false).await;

    let dir = tempfile::tempdir()?;
    let auth_dir = dir.path().join("auth");
    std::fs::create_dir_all(&auth_dir)?;
    let client_priv = gen_keypair(dir.path(), "client").await?;
    write_authorized_keys(&auth_dir, &client_priv, None)?;

    let gw_port = start_gateway_server(dir.path().join("host_key"), auth_dir).await?;
    let svc_port = spawn_echo_service().await?;

    let args = ssh_args(gw_port, &client_priv, &[(0, svc_port)], None);
    let mut child = Command::new("ssh")
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .context("spawn ssh -R 0:... (T-SSH-PUB2)")?;

    let mut stderr = child.stderr.take().expect("piped stderr");
    let mut collected = String::new();
    let allocated_port: u16 = time::timeout(Duration::from_secs(20), async {
        loop {
            let mut buf = [0u8; 256];
            let n = stderr.read(&mut buf).await?;
            ensure!(n > 0, "ssh exited before announcing an allocated port");
            collected.push_str(&String::from_utf8_lossy(&buf[..n]));
            if let Some(port) = collected
                .lines()
                .find_map(|line| line.split("Allocated port ").nth(1))
                .and_then(|rest| rest.split_whitespace().next())
                .and_then(|tok| tok.parse::<u16>().ok())
            {
                return anyhow::Ok(port);
            }
        }
    })
    .await
    .context("timed out waiting for \"Allocated port\"")??;

    wait_port(allocated_port, true).await;
    assert!(
        roundtrip(allocated_port, b"ping-pub2").await?,
        "auto-assigned forwarded connection did not echo the request"
    );

    child.kill().await.ok();
    Ok(())
}

// ---------------------------------------------------------------------------
// T-SSH-PUB3 — exec `notes=... max-conns=1`: admin JSON carries the note, a
// second concurrent connection is refused while the first is held, and a
// third succeeds once the first releases the permit.
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t_ssh_pub3_notes_and_max_conns_enforced() -> Result<()> {
    let _g = SERIAL_GUARD.lock().await;
    skip_without_ssh_cli!();
    wait_port(CONTROL_PORT, false).await;

    let dir = tempfile::tempdir()?;
    let auth_dir = dir.path().join("auth");
    std::fs::create_dir_all(&auth_dir)?;
    let client_priv = gen_keypair(dir.path(), "client").await?;
    write_authorized_keys(&auth_dir, &client_priv, None)?;

    let gw_port = start_gateway_server(dir.path().join("host_key"), auth_dir).await?;
    let svc_port = spawn_echo_service().await?;

    let fwd_port = 19006u16;
    let args = ssh_args(
        gw_port,
        &client_priv,
        &[(fwd_port, svc_port)],
        Some("notes=itest max-conns=1"),
    );
    let mut child = Command::new("ssh")
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .context("spawn ssh with exec params (T-SSH-PUB3)")?;

    // Wait for the forward to be registered via the admin API rather than
    // probing `fwd_port` directly: a bare connect-and-drop probe against a
    // `max-conns=1` forward IS a real proxied connection to the gateway and
    // would race the "first" connection below for the tunnel's sole permit.
    wait_admin_data_contains("\"notes\":\"itest\"").await?;

    // First connection holds the tunnel's sole permit: prove it is actually
    // live through the tunnel before racing a second connection against it.
    let mut first = TcpStream::connect(("127.0.0.1", fwd_port)).await?;
    first.write_all(b"first").await?;
    let mut buf = [0u8; 5];
    time::timeout(Duration::from_secs(20), first.read_exact(&mut buf)).await??;
    assert_eq!(&buf, b"first");

    // A second concurrent connection is accepted at the TCP level, then
    // dropped immediately by the gateway because the tunnel's permit
    // (max-conns=1) is exhausted — never echoed.
    let mut second = TcpStream::connect(("127.0.0.1", fwd_port)).await?;
    let _ = second.write_all(b"second").await;
    let mut sbuf = [0u8; 8];
    match time::timeout(Duration::from_secs(20), second.read(&mut sbuf)).await {
        Ok(Ok(0)) => {} // clean close — expected refusal
        Ok(Ok(n)) => panic!("second connection should be refused at max-conns=1, got {n} bytes"),
        Ok(Err(_)) => {} // reset — also an acceptable refusal signal
        Err(_) => panic!("second connection was neither echoed nor closed within 5s"),
    }

    // Releasing the first connection frees the permit for a new one.
    drop(first);
    let mut freed = false;
    for _ in 0..40 {
        if matches!(roundtrip(fwd_port, b"third").await, Ok(true)) {
            freed = true;
            break;
        }
        time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        freed,
        "third connection should succeed once the permit is freed"
    );

    child.kill().await.ok();
    Ok(())
}

// ---------------------------------------------------------------------------
// T-SSH-PUB4 — exec `https=on`: the SSH gateway terminates TLS on a PUBLIC
// tunnel's own port using the server's configured certificate, exactly like
// the native `bore local --https` client flag (`edge::accept`, shared
// code). A non-TLS raw client is still forwarded as plain (additive, not
// exclusive — see T-SSH-PUB5 for the `force-https=on` redirect case).
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t_ssh_pub4_https_terminates_tls() -> Result<()> {
    let _g = SERIAL_GUARD.lock().await;
    skip_without_ssh_cli!();
    skip_without_openssl!();
    wait_port(CONTROL_PORT, false).await;

    let dir = tempfile::tempdir()?;
    let auth_dir = dir.path().join("auth");
    std::fs::create_dir_all(&auth_dir)?;
    let client_priv = gen_keypair(dir.path(), "client").await?;
    write_authorized_keys(&auth_dir, &client_priv, None)?;

    let gw_port = start_gateway_server_tls(dir.path().join("host_key"), auth_dir).await?;
    let svc_port = spawn_echo_service().await?;

    let fwd_port = 19007u16;
    let args = ssh_args(
        gw_port,
        &client_priv,
        &[(fwd_port, svc_port)],
        Some("https=on"),
    );
    let mut child = Command::new("ssh")
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .context("spawn ssh -R with https=on (T-SSH-PUB4)")?;

    wait_admin_data_contains(&format!("\"public_port\":{fwd_port}")).await?;

    // A real TLS client terminates against the server's cert and gets the
    // decrypted echo from the local service behind the tunnel — `https=on`
    // works exactly like the native `bore local --https` flag.
    assert!(
        tls_roundtrip(fwd_port, b"ping-https").await?,
        "https=on tunnel must terminate TLS and forward the decrypted payload"
    );

    // A raw (non-TLS, non-HTTP) TCP client still gets forwarded as plain —
    // `edge::accept` is additive, not TLS-exclusive (`src/edge.rs`'s own doc:
    // "so raw clients keep working"), same as the native client's `--https`.
    assert!(
        roundtrip(fwd_port, b"ping-plain").await?,
        "https=on tunnel must still forward a non-TLS raw TCP client as plain"
    );

    child.kill().await.ok();
    Ok(())
}

// ---------------------------------------------------------------------------
// T-SSH-PUB5 — exec `https=on force-https=on`: a plain HTTP request on the
// tunnel port gets redirected to `https://` instead of forwarded raw.
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t_ssh_pub5_force_https_redirects_plain_http() -> Result<()> {
    let _g = SERIAL_GUARD.lock().await;
    skip_without_ssh_cli!();
    wait_port(CONTROL_PORT, false).await;

    let dir = tempfile::tempdir()?;
    let auth_dir = dir.path().join("auth");
    std::fs::create_dir_all(&auth_dir)?;
    let client_priv = gen_keypair(dir.path(), "client").await?;
    write_authorized_keys(&auth_dir, &client_priv, None)?;

    let gw_port = start_gateway_server_tls(dir.path().join("host_key"), auth_dir).await?;
    let svc_port = spawn_http_stub("should never be reached").await?;

    let fwd_port = 19008u16;
    let args = ssh_args(
        gw_port,
        &client_priv,
        &[(fwd_port, svc_port)],
        Some("https=on force-https=on"),
    );
    let mut child = Command::new("ssh")
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .context("spawn ssh -R with https=on force-https=on (T-SSH-PUB5)")?;

    let admin_json = wait_admin_data_contains(&format!("\"public_port\":{fwd_port}")).await?;

    // Regression guard: the admin dashboard's "Tunnels" section must reflect
    // `https=on`/`force-https=on` for an SSH-originated public tunnel same
    // as it does for a native client's `--https`/`--force-https` — this was
    // never actually checked by a test before (only the TLS *behavior* was),
    // so a wiring gap between `parse_params`/`NewEntry` and the admin JSON
    // (e.g. from a future refactor) could regress silently.
    assert!(
        admin_json.contains("\"https\":true"),
        "admin entry must report https:true for this https=on SSH tunnel, got: {admin_json}"
    );
    assert!(
        admin_json.contains("\"force_https\":true"),
        "admin entry must report force_https:true for this force-https=on SSH tunnel, got: {admin_json}"
    );

    let stream = TcpStream::connect(("127.0.0.1", fwd_port)).await?;
    let resp = http_get(stream, "/", None).await?;
    assert!(
        resp.starts_with("HTTP/1.1 308"),
        "plain HTTP on a force-https=on tunnel must get a 308 redirect, got: {resp}"
    );
    assert!(
        resp.contains("Location: https://"),
        "308 redirect must point at https://, got: {resp}"
    );

    child.kill().await.ok();
    Ok(())
}

// ---------------------------------------------------------------------------
// T-SSH-HOL1 — per-channel flow control: one stalled consumer on a tunnel must
// NEVER block other connections on the SAME tunnel (same SSH connection). This
// is the regression guard for the head-of-line-blocking bug fixed in the
// vendored russh (crates/russh, upstream Eugeny/russh#730): stock russh
// forwarded inbound CHANNEL_DATA to the per-channel mpsc with a blocking
// `chan.send().await` inside the single session read loop and replenished the
// SSH window on receipt, so a slow/paused consumer (a browser buffering a
// video) parked the whole connection and every other channel starved until it
// drained. A real repro (two browsers, one streaming, the second stuck on
// "loading" until the first closed) motivated the fix.
//
// Setup: one public `-R` tunnel to a byte-flooder. Reader A reads a little
// then STALLS (never reads again, holds the socket) — enough to fill its
// channel window + mpsc. Reader B, opened afterwards on the same tunnel, must
// still be served concurrently. Finally A must resume cleanly (proving the
// fix THROTTLES A's peer via the withheld WINDOW_ADJUST rather than dropping
// data or wedging).
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn t_ssh_hol1_slow_consumer_does_not_block_peers() -> Result<()> {
    let _g = SERIAL_GUARD.lock().await;
    skip_without_ssh_cli!();
    wait_port(CONTROL_PORT, false).await;

    let dir = tempfile::tempdir()?;
    let auth_dir = dir.path().join("auth");
    std::fs::create_dir_all(&auth_dir)?;
    let client_priv = gen_keypair(dir.path(), "client").await?;
    write_authorized_keys(&auth_dir, &client_priv, None)?;

    let gw_port = start_gateway_server(dir.path().join("host_key"), auth_dir).await?;
    let svc_port = spawn_flood_service().await?;

    let fwd_port = free_port().await?;
    let args = ssh_args(gw_port, &client_priv, &[(fwd_port, svc_port)], None);
    let mut child = Command::new("ssh")
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .context("spawn ssh -R (T-SSH-HOL1)")?;
    wait_port(fwd_port, true).await;

    // Reader A: pull an initial chunk to confirm the tunnel carries data, then
    // STALL — hold the connection open without ever reading again.
    let mut reader_a = TcpStream::connect(("127.0.0.1", fwd_port)).await?;
    let mut probe = [0u8; 65536];
    let first = time::timeout(Duration::from_secs(10), reader_a.read(&mut probe))
        .await
        .context("reader A initial read timed out")??;
    assert!(
        first > 0,
        "reader A received no initial data from the tunnel"
    );
    // Let the flooder fill A's SSH window + channel mpsc; under the old code
    // the session read loop is now parked on A's full mpsc.
    time::sleep(Duration::from_secs(2)).await;

    // Reader B: a second, independent connection on the SAME tunnel. It must
    // be served promptly despite A being wedged.
    let mut reader_b = TcpStream::connect(("127.0.0.1", fwd_port)).await?;
    let mut got_b = 0usize;
    let mut buf = [0u8; 65536];
    let deadline = time::Instant::now() + Duration::from_secs(8);
    while time::Instant::now() < deadline && got_b < 512 * 1024 {
        match time::timeout(Duration::from_secs(5), reader_b.read(&mut buf)).await {
            Ok(Ok(0)) => break,
            Ok(Ok(n)) => got_b += n,
            _ => break,
        }
    }
    assert!(
        got_b >= 256 * 1024,
        "reader B was starved ({got_b} bytes in 8s) while reader A stalled — \
         per-channel head-of-line-blocking regression (see crates/russh)"
    );

    // A's peer was throttled (window withheld), not dropped: once A drains, it
    // must resume delivering bytes cleanly.
    drop(reader_b);
    let resumed = time::timeout(Duration::from_secs(10), reader_a.read(&mut probe))
        .await
        .context("reader A did not resume after draining")??;
    assert!(resumed > 0, "reader A did not resume after B finished");

    child.kill().await.ok();
    Ok(())
}

// ---------------------------------------------------------------------------
// T-SSH-WARN1 — exec `udp=on`: a transport-only key produces a warning on the
// channel rather than being silently accepted or dropped (I-2).
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t_ssh_warn1_transport_only_key_warns() -> Result<()> {
    let _g = SERIAL_GUARD.lock().await;
    skip_without_ssh_cli!();
    wait_port(CONTROL_PORT, false).await;

    let dir = tempfile::tempdir()?;
    let auth_dir = dir.path().join("auth");
    std::fs::create_dir_all(&auth_dir)?;
    let client_priv = gen_keypair(dir.path(), "client").await?;
    write_authorized_keys(&auth_dir, &client_priv, None)?;

    let gw_port = start_gateway_server(dir.path().join("host_key"), auth_dir).await?;
    let svc_port = spawn_echo_service().await?;

    let fwd_port = 19012u16;
    let args = ssh_args(
        gw_port,
        &client_priv,
        &[(fwd_port, svc_port)],
        Some("udp=on"),
    );
    let mut child = Command::new("ssh")
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .context("spawn ssh with exec udp=on (T-SSH-WARN1)")?;

    let mut stdout = child.stdout.take().expect("piped stdout");
    let mut collected = String::new();
    time::timeout(Duration::from_secs(20), async {
        let mut buf = [0u8; 256];
        loop {
            let n = stdout.read(&mut buf).await?;
            ensure!(n > 0, "ssh exited before sending the warning");
            collected.push_str(&String::from_utf8_lossy(&buf[..n]));
            if collected.contains("not available via SSH") {
                return anyhow::Ok(());
            }
        }
    })
    .await
    .context("timed out waiting for the transport-only-key warning")??;

    child.kill().await.ok();
    Ok(())
}

// ---------------------------------------------------------------------------
// T-SSH-CANCEL1 — closing the whole SSH session tears down every outstanding
// forward (`ConnState::Drop`) within 2s.
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t_ssh_cancel1_session_close_frees_forwards() -> Result<()> {
    let _g = SERIAL_GUARD.lock().await;
    skip_without_ssh_cli!();
    wait_port(CONTROL_PORT, false).await;

    let dir = tempfile::tempdir()?;
    let auth_dir = dir.path().join("auth");
    std::fs::create_dir_all(&auth_dir)?;
    let client_priv = gen_keypair(dir.path(), "client").await?;
    write_authorized_keys(&auth_dir, &client_priv, None)?;

    let gw_port = start_gateway_server(dir.path().join("host_key"), auth_dir).await?;
    let svc_a = spawn_echo_service().await?;
    let svc_b = spawn_echo_service().await?;

    let fwd_a = 19010u16;
    let fwd_b = 19011u16;
    let args = ssh_args(
        gw_port,
        &client_priv,
        &[(fwd_a, svc_a), (fwd_b, svc_b)],
        None,
    );
    let mut child = Command::new("ssh")
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .context("spawn ssh with two -R forwards (T-SSH-CANCEL1)")?;

    wait_port(fwd_a, true).await;
    wait_port(fwd_b, true).await;
    assert!(
        roundtrip(fwd_a, b"ping-a").await?,
        "forward A not live before teardown"
    );
    assert!(
        roundtrip(fwd_b, b"ping-b").await?,
        "forward B not live before teardown"
    );

    // Closing the whole SSH session must tear down both forwards' listeners.
    child.kill().await.ok();

    let freed = time::timeout(Duration::from_secs(2), async {
        loop {
            let a_gone = TcpStream::connect(("127.0.0.1", fwd_a)).await.is_err();
            let b_gone = TcpStream::connect(("127.0.0.1", fwd_b)).await.is_err();
            if a_gone && b_gone {
                return;
            }
            time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    assert!(
        freed.is_ok(),
        "both forward listeners must be freed within 2s of session close"
    );

    Ok(())
}

// ---------------------------------------------------------------------------
// T-SSH-PUB6 — an ungraceful disconnect (SIGKILL, no `cancel-tcpip-forward`
// ever sent) on a PUBLIC `-R <port>:...` forward must free the bound
// listener/admin row, just like T-SSH-CANCEL1 already proves for the
// underlying session-close path in general. This is the *same*
// `Arc<ConnState>` reference-cycle bug class that 523fa32 fixed for the
// vhost/secret finalize tasks (`drop(state)` before their `pending()` tail)
// — missed for the public path because its tail is `run_public_forward`'s
// real accept loop, not a bare `pending()`, so a grep for the sibling
// pattern didn't surface it. Symptom in the wild: `Ctrl+C` the ssh client,
// reconnect with the same `-R <port>` a moment later, get "remote port
// forwarding failed" forever.
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t_ssh_pub6_zombie_port_on_ungraceful_disconnect() -> Result<()> {
    let _g = SERIAL_GUARD.lock().await;
    skip_without_ssh_cli!();
    wait_port(CONTROL_PORT, false).await;

    let dir = tempfile::tempdir()?;
    let auth_dir = dir.path().join("auth");
    std::fs::create_dir_all(&auth_dir)?;
    let client_priv = gen_keypair(dir.path(), "client").await?;
    write_authorized_keys(&auth_dir, &client_priv, None)?;

    let gw_port = start_gateway_server(dir.path().join("host_key"), auth_dir).await?;
    let svc = spawn_echo_service().await?;
    let fwd_port = free_port().await?;

    let args_a = ssh_args(gw_port, &client_priv, &[(fwd_port, svc)], None);
    let mut child_a = Command::new("ssh")
        .args(&args_a)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .context("spawn first ssh -R holding the port (T-SSH-PUB6)")?;

    wait_port(fwd_port, true).await;
    assert!(
        roundtrip(fwd_port, b"ping-before-kill").await?,
        "forward not live before the ungraceful kill"
    );

    // SIGKILL, not a graceful client exit: no `cancel-tcpip-forward` global
    // request ever reaches the gateway — matches Ctrl+C/a crashed client.
    child_a.kill().await.ok();
    let _ = child_a.wait().await;

    // Deliberately no probe against `fwd_port` between the kill and the
    // reconnect attempts below: a `TcpStream::connect` reaching the dead
    // listener's `accept()` would itself trigger `run_public_forward`'s
    // "channel-open failed, session is gone, return" exit path and mask the
    // exact bug under test — the *idle* zombie listener that just sits there
    // blocking a fresh bind with no intervening traffic on the old port,
    // which is what the real-world report looked like.
    let mut rebound = false;
    for _ in 0..10 {
        let args_b = ssh_args(gw_port, &client_priv, &[(fwd_port, svc)], None);
        let mut child_b = Command::new("ssh")
            .args(&args_b)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .context("spawn second ssh -R reusing the same port (T-SSH-PUB6)")?;

        // `ExitOnForwardFailure=yes` (baked into `ssh_base_args`) makes a
        // denied `-R` (e.g. `EADDRINUSE` from a still-live zombie listener)
        // exit the client with a nonzero status once the full handshake +
        // auth + global-request round trip completes; a successful bind
        // instead holds `-N` open indefinitely. The grace window here MUST
        // be generous (3s, not e.g. 200ms): a `try_wait`/short-timeout check
        // taken while the client is still mid-KEX/auth (hasn't even sent its
        // `-R` request yet) reads as "still alive" too and is a false
        // positive for "bind accepted" — this cost real debugging time
        // (confirmed by instrumenting `ss -tlnp` directly: the zombie
        // listener's fd was provably still open across the entire window a
        // shorter check was sampling).
        // Timing out waiting for exit means it's still running, i.e. bind accepted.
        if time::timeout(Duration::from_secs(3), child_b.wait())
            .await
            .is_err()
        {
            rebound = true;
            child_b.kill().await.ok();
            break;
        }
        // Otherwise it already exited (forwarding denied) — retry.
        time::sleep(Duration::from_millis(200)).await;
    }

    assert!(
        rebound,
        "same public port must be rebindable shortly after an ungraceful \
         disconnect (Ctrl+C/SIGKILL), not left zombie forever"
    );

    Ok(())
}

// ---------------------------------------------------------------------------
// T-SSH-PREAUTH1 — a connection that never completes the SSH handshake is
// disconnected unilaterally by russh's `inactivity_timeout` (`SSH_PREAUTH_GRACE`,
// set in `SshGateway::russh_config`), not left to hang forever. Pure raw-socket
// probe: no real `ssh` client involved, so no `skip_without_ssh_cli!()`.
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t_ssh_preauth1_stalled_handshake_is_disconnected() -> Result<()> {
    let _g = SERIAL_GUARD.lock().await;
    wait_port(CONTROL_PORT, false).await;

    let dir = tempfile::tempdir()?;
    let auth_dir = dir.path().join("auth");
    std::fs::create_dir_all(&auth_dir)?;

    let gw_port = start_gateway_server(dir.path().join("host_key"), auth_dir).await?;

    let mut stream = TcpStream::connect(("127.0.0.1", gw_port)).await?;
    stream
        .write_all(b"SSH-2.0-t-ssh-preauth1-probe\r\n")
        .await?;

    // Never send another byte, never complete key exchange. The gateway's
    // own version banner may arrive first; keep draining until it closes
    // the socket (or errors) rather than expecting an immediate EOF.
    let closed = time::timeout(Duration::from_secs(35), async {
        let mut buf = [0u8; 64];
        loop {
            match stream.read(&mut buf).await {
                Ok(0) => return,
                Ok(_) => continue,
                Err(_) => return,
            }
        }
    })
    .await;
    assert!(
        closed.is_ok(),
        "gateway did not disconnect a stalled pre-auth handshake within SSH_PREAUTH_GRACE + margin"
    );

    Ok(())
}

// ---------------------------------------------------------------------------
// T-SSH-AUTHCAP — russh now enforces `max_auth_attempts` (GHSA-g6xm; it was
// stored and never consulted). The cap must stop a client that keeps guessing
// WITHOUT disconnecting a legitimate multi-key client: the `none` probe and
// every unauthorized agent key each count as one rejected request, so
// `SSH_MAX_AUTH_ATTEMPTS` has to leave room for a handful of wrong keys.
// ---------------------------------------------------------------------------

/// `ssh_args` for one forward, preceded by `wrong` extra identities that the
/// gateway does not authorize (OpenSSH offers them in command-line order).
fn ssh_args_with_wrong_keys(
    gw_port: u16,
    good: &Path,
    wrong: &[PathBuf],
    forwards: &[(u16, u16)],
) -> Vec<String> {
    let mut args = ssh_args(gw_port, good, forwards, None);
    // `ssh_base_args` already carries `-i <good>`; prepend the wrong ones so
    // they are tried first.
    let mut front: Vec<String> = Vec::new();
    for w in wrong {
        front.push("-i".into());
        front.push(w.display().to_string());
    }
    front.append(&mut args);
    front
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t_ssh_authcap1_client_with_a_few_wrong_keys_still_authenticates() -> Result<()> {
    let _g = SERIAL_GUARD.lock().await;
    skip_without_ssh_cli!();
    wait_port(CONTROL_PORT, false).await;

    let dir = tempfile::tempdir()?;
    let auth_dir = dir.path().join("auth");
    std::fs::create_dir_all(&auth_dir)?;
    let good = gen_keypair(dir.path(), "good").await?;
    write_authorized_keys(&auth_dir, &good, None)?;
    // 3 unauthorized keys + the `none` probe = 4 rejections < the cap.
    let mut wrong = Vec::new();
    for i in 0..3 {
        wrong.push(gen_keypair(dir.path(), &format!("wrong{i}")).await?);
    }

    let gw_port = start_gateway_server(dir.path().join("host_key"), auth_dir).await?;
    let svc_port = spawn_echo_service().await?;

    let fwd_port = 19071u16;
    let args = ssh_args_with_wrong_keys(gw_port, &good, &wrong, &[(fwd_port, svc_port)]);
    let mut child = Command::new("ssh")
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .context("spawn ssh -R (T-SSH-AUTHCAP1)")?;

    wait_port(fwd_port, true).await;
    assert!(
        roundtrip(fwd_port, b"ping-authcap1").await?,
        "a client that offered 3 wrong keys before the right one was cut off"
    );

    child.kill().await.ok();
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t_ssh_authcap2_client_that_keeps_guessing_is_disconnected() -> Result<()> {
    let _g = SERIAL_GUARD.lock().await;
    skip_without_ssh_cli!();
    wait_port(CONTROL_PORT, false).await;

    let dir = tempfile::tempdir()?;
    let auth_dir = dir.path().join("auth");
    std::fs::create_dir_all(&auth_dir)?;
    let good = gen_keypair(dir.path(), "good").await?;
    write_authorized_keys(&auth_dir, &good, None)?;
    // More unauthorized keys than the cap, THEN the right one: the cap must
    // trip before the right key is ever tried.
    let mut wrong = Vec::new();
    for i in 0..(bore_cli::sshgw::SSH_MAX_AUTH_ATTEMPTS + 2) {
        wrong.push(gen_keypair(dir.path(), &format!("wrong{i}")).await?);
    }

    let gw_port = start_gateway_server(dir.path().join("host_key"), auth_dir).await?;
    let svc_port = spawn_echo_service().await?;

    let fwd_port = 19072u16;
    let args = ssh_args_with_wrong_keys(gw_port, &good, &wrong, &[(fwd_port, svc_port)]);
    let mut child = Command::new("ssh")
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .context("spawn ssh -R (T-SSH-AUTHCAP2)")?;

    // ssh must give up on its own (server disconnect), and never get the
    // forward up.
    let status = time::timeout(Duration::from_secs(60), child.wait())
        .await
        .context("ssh kept the session open past the auth-attempt cap")??;
    assert!(
        !status.success(),
        "ssh authenticated even though the cap should have tripped first"
    );
    wait_port(fwd_port, false).await;

    // The gateway is unharmed: a well-behaved client still gets in.
    let ok_args = ssh_args(gw_port, &good, &[(fwd_port, svc_port)], None);
    let mut ok = Command::new("ssh")
        .args(&ok_args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .context("spawn ssh -R (T-SSH-AUTHCAP2 follow-up)")?;
    wait_port(fwd_port, true).await;
    assert!(roundtrip(fwd_port, b"ping-authcap2").await?);
    ok.kill().await.ok();
    Ok(())
}

// ---------------------------------------------------------------------------
// T-SSH-KEEP1 — an idle, authenticated `-N -R` session with zero tunnel
// traffic survives well past `SSH_CTRL_TIMEOUT` (15 s) on keepalives alone
// (the server's 1 s probes, answered by the client), and the tunnel still
// relays afterwards (I-3: the reaper must not fire on a healthy connection —
// see `SshGateway::russh_config`'s doc for why this is russh's own
// `keepalive_max`, not a callback-driven tracker).
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t_ssh_keep1_idle_session_survives_ctrl_timeout() -> Result<()> {
    let _g = SERIAL_GUARD.lock().await;
    skip_without_ssh_cli!();
    wait_port(CONTROL_PORT, false).await;

    let dir = tempfile::tempdir()?;
    let auth_dir = dir.path().join("auth");
    std::fs::create_dir_all(&auth_dir)?;
    let client_priv = gen_keypair(dir.path(), "client").await?;
    write_authorized_keys(&auth_dir, &client_priv, None)?;

    let gw_port = start_gateway_server(dir.path().join("host_key"), auth_dir).await?;
    let svc_port = spawn_echo_service().await?;

    let fwd_port = 19012u16;
    let mut args = vec![
        "-o".into(),
        "ServerAliveInterval=15".to_string(),
        "-o".into(),
        "ServerAliveCountMax=6".to_string(),
    ];
    args.extend(ssh_args(
        gw_port,
        &client_priv,
        &[(fwd_port, svc_port)],
        None,
    ));
    let mut child = Command::new("ssh")
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .context("spawn ssh -R with ServerAlive keepalives (T-SSH-KEEP1)")?;

    wait_port(fwd_port, true).await;
    assert!(
        roundtrip(fwd_port, b"ping-keep1-before").await?,
        "forward not live before the idle window"
    );

    // Zero tunnel traffic for twice SSH_CTRL_TIMEOUT (15 s): only keepalive
    // traffic (invisible to any Handler callback) keeps the connection alive
    // on russh's side.
    time::sleep(Duration::from_secs(30)).await;

    assert!(
        roundtrip(fwd_port, b"ping-keep1-after").await?,
        "idle session was reaped despite healthy keepalives"
    );

    child.kill().await.ok();
    Ok(())
}

// ---------------------------------------------------------------------------
// T-SSH-VH1 — `-R vhost/<label>`: real HTTP traffic routes through the vhost
// frontend to the forwarded local service, and the admin API shows an
// ssh-transport Vhost entry (`docs/plans/plan_SshGateway/phase_05.md`).
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t_ssh_vh1_vhost_forward_routes_http_and_admin_entry() -> Result<()> {
    let _g = SERIAL_GUARD.lock().await;
    skip_without_ssh_cli!();
    wait_port(CONTROL_PORT, false).await;

    let dir = tempfile::tempdir()?;
    let host_key = gen_keypair(dir.path(), "host_key").await?;
    let client_priv = gen_keypair(dir.path(), "client").await?;
    write_authorized_keys(dir.path(), &client_priv, None)?;

    let http_port = free_port().await?;
    let cfg = vhost_config("bore.sshtest", http_port, vec![]);
    let gw_port = start_gateway_server_vhost(host_key, dir.path().to_path_buf(), cfg).await?;

    let svc_port = spawn_http_stub("hello from vh1").await?;
    let raw_forward = format!("vhost/vh1sub:0:127.0.0.1:{svc_port}");

    let mut child = Command::new("ssh")
        .args(ssh_args_raw(gw_port, &client_priv, &[raw_forward], None))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .context("spawn ssh (T-SSH-VH1)")?;

    let admin = wait_admin_data_contains("vh1sub").await?;
    assert!(
        admin.contains("\"ssh\""),
        "admin entry for an SSH vhost forward should show transport ssh: {admin}"
    );

    let resp = send_http(http_port, "vh1sub.bore.sshtest", "/").await?;
    assert!(
        resp.contains("hello from vh1"),
        "expected the forwarded stub's body in the vhost response, got: {resp}"
    );

    child.kill().await.ok();
    Ok(())
}

// ---------------------------------------------------------------------------
// T-VBT3 (`docs/plans/plan_VhostBackendTls/phase_04.md`) — `-R vhost/<label>`
// with the exec param `backend-tls=on` toward a self-signed HTTPS backend:
// the server originates TLS to the backend and a request to the subdomain
// returns the backend's 200. A sibling vhost forward WITHOUT the param toward
// a plaintext backend still returns 200 (regression, I-1).
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t_ssh_vbt3_backend_tls_forward_serves_https_backend() -> Result<()> {
    let _g = SERIAL_GUARD.lock().await;
    skip_without_ssh_cli!();
    wait_port(CONTROL_PORT, false).await;

    let dir = tempfile::tempdir()?;
    let host_key = gen_keypair(dir.path(), "host_key").await?;
    let client_priv = gen_keypair(dir.path(), "client").await?;
    write_authorized_keys(dir.path(), &client_priv, None)?;

    let http_port = free_port().await?;
    let cfg = vhost_config("bore.sshtest", http_port, vec![]);
    let gw_port = start_gateway_server_vhost(host_key, dir.path().to_path_buf(), cfg).await?;

    // Self-signed HTTPS backend (SAN localhost) → exercises the wrap.
    let (cert_pem, key_pem) = self_signed_cert()?;
    let tls_svc = spawn_https_stub(cert_pem, key_pem, "https-backend-ok").await?;
    let plain_svc = spawn_http_stub("plain-backend-ok").await?;

    // Vhost forward WITH backend-tls=on (exec param → no `-N`, session opens).
    let tls_forward = format!("vhost/tlssub:0:127.0.0.1:{tls_svc}");
    let mut tls_child = Command::new("ssh")
        .args(ssh_args_raw(
            gw_port,
            &client_priv,
            &[tls_forward],
            Some("backend-tls=on backend-tls-sni=localhost"),
        ))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .context("spawn ssh backend-tls (T-VBT3)")?;

    // Sibling vhost forward WITHOUT the param toward a plaintext backend.
    let plain_forward = format!("vhost/plainsub:0:127.0.0.1:{plain_svc}");
    let mut plain_child = Command::new("ssh")
        .args(ssh_args_raw(gw_port, &client_priv, &[plain_forward], None))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .context("spawn ssh plaintext (T-VBT3)")?;

    wait_admin_data_contains("tlssub").await?;
    wait_admin_data_contains("plainsub").await?;

    let resp = send_http(http_port, "tlssub.bore.sshtest", "/").await?;
    assert!(
        resp.contains("200 OK") && resp.contains("https-backend-ok"),
        "backend-tls forward must serve the HTTPS backend's 200: {resp}"
    );

    let resp = send_http(http_port, "plainsub.bore.sshtest", "/").await?;
    assert!(
        resp.contains("200 OK") && resp.contains("plain-backend-ok"),
        "no-flag forward must still serve the plaintext backend: {resp}"
    );

    tls_child.kill().await.ok();
    plain_child.kill().await.ok();
    Ok(())
}

// ---------------------------------------------------------------------------
// T-SSH-VH2 (`docs/plans/plan_SshGateway/phase_05.md`) — exec `basic-auth=u:p`
// on an SSH vhost forward: a request without the header gets 401, one with
// the correct `Authorization` header reaches the backend.
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t_ssh_vh2_basic_auth_enforced() -> Result<()> {
    let _g = SERIAL_GUARD.lock().await;
    skip_without_ssh_cli!();
    wait_port(CONTROL_PORT, false).await;

    let dir = tempfile::tempdir()?;
    let host_key = gen_keypair(dir.path(), "host_key").await?;
    let client_priv = gen_keypair(dir.path(), "client").await?;
    write_authorized_keys(dir.path(), &client_priv, None)?;

    let http_port = free_port().await?;
    let cfg = vhost_config("bore.sshtest", http_port, vec![]);
    let gw_port = start_gateway_server_vhost(host_key, dir.path().to_path_buf(), cfg).await?;

    let svc_port = spawn_http_stub("hello from vh2").await?;
    let raw_forward = format!("vhost/vh2sub:0:127.0.0.1:{svc_port}");

    let mut child = Command::new("ssh")
        .args(ssh_args_raw(
            gw_port,
            &client_priv,
            &[raw_forward],
            Some("basic-auth=user:pass"),
        ))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .context("spawn ssh (T-SSH-VH2)")?;

    // Wait for `basic_auth: true` specifically, not just the label's
    // presence: the admin entry registers before the `exec`-carried
    // `basic-auth=user:pass` param is applied (`await_params`, up to
    // `PARAMS_GRACE`), so polling for the label alone races ahead of
    // enforcement actually being armed and can observe a plain 200.
    wait_admin_data_contains("\"basic_auth\":true").await?;

    // No credentials -> 401.
    let unauthed = send_http(http_port, "vh2sub.bore.sshtest", "/").await?;
    assert!(
        unauthed.starts_with("HTTP/1.1 401"),
        "expected 401 without credentials, got: {unauthed}"
    );

    // base64("user:pass") == "dXNlcjpwYXNz".
    let authed = send_http_auth(
        http_port,
        "vh2sub.bore.sshtest",
        "/",
        Some("Authorization: Basic dXNlcjpwYXNz"),
    )
    .await?;
    assert!(
        authed.contains("hello from vh2"),
        "expected the backend body with correct credentials, got: {authed}"
    );

    child.kill().await.ok();
    Ok(())
}

// ---------------------------------------------------------------------------
// T-SSH-FAST-LINK (plan 004, sub-phase 1.3, T-FL-I8) — the fast link
// transfer host's vhost label is reserved against SSH registration exactly
// like native registration (D16/D20): `-R vhost/fast:...` is rejected with
// the reservation reason and never reaches the vhost registry, while an
// unrelated label registers normally.
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t_ssh_fast_link_label_is_reserved() -> Result<()> {
    let _g = SERIAL_GUARD.lock().await;
    skip_without_ssh_cli!();
    wait_port(CONTROL_PORT, false).await;

    let dir = tempfile::tempdir()?;
    let host_key = gen_keypair(dir.path(), "host_key").await?;
    let client_priv = gen_keypair(dir.path(), "client").await?;
    write_authorized_keys(dir.path(), &client_priv, None)?;

    let http_port = free_port().await?;
    let cfg = vhost_config("bore.fastlinktest", http_port, vec![]);
    let gw_port =
        start_gateway_server_vhost_fast_link(host_key, dir.path().to_path_buf(), cfg).await?;

    let svc_fast = spawn_http_stub("should never be reachable").await?;
    let raw_forward = format!("vhost/fast:0:127.0.0.1:{svc_fast}");

    // `ExitOnForwardFailure=no` and no `-N`, so the client keeps its session
    // channel open after the rejected global request and the reason is
    // visible on stdout. A real OpenSSH client may open that channel BEFORE
    // the server handles `tcpip-forward`; the rejection is then written to
    // the live channel (`GatewayHandler::reject_line`) instead of a queue
    // whose one-shot drain already ran — the first version of this test
    // observed exactly that loss 3/3.
    let args: Vec<String> = ssh_args_raw_no_n(gw_port, &client_priv, &[raw_forward])
        .into_iter()
        .map(|a| {
            if a == "ExitOnForwardFailure=yes" {
                "ExitOnForwardFailure=no".to_string()
            } else {
                a
            }
        })
        .collect();
    let mut cap = spawn_ssh_capturing(&args, "spawn ssh -R vhost/fast (T-SSH-FAST-LINK)")?;
    let seen = wait_buf_contains(
        &cap.buf,
        "reserved for the fast link transfer service",
        Duration::from_secs(10),
    )
    .await;
    assert!(
        seen.contains(
            "bore ssh-gateway: subdomain 'fast' is reserved for the fast link transfer service"
        ),
        "the client must be told why vhost/fast was refused, got: {seen:?}"
    );

    // The label never reached the registry: the fast host still answers as
    // the fast link service, never with the SSH-forwarded stub's body.
    let resp = send_http(http_port, "fast.bore.fastlinktest", "/").await?;
    assert!(
        resp.starts_with("HTTP/1.1 308"),
        "the fast host must still answer as the fast link service, got: {resp}"
    );
    assert!(
        !resp.contains("should never be reachable"),
        "the 'fast' label must never be registered by SSH, got: {resp}"
    );
    cap.child.kill().await.ok();

    // An unrelated label still registers normally.
    let svc_other = spawn_http_stub("hello from other").await?;
    let raw_forward_other = format!("vhost/otherlabel:0:127.0.0.1:{svc_other}");
    let mut child_other = Command::new("ssh")
        .args(ssh_args_raw(
            gw_port,
            &client_priv,
            &[raw_forward_other],
            None,
        ))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .context("spawn ssh -R vhost/other (T-SSH-FAST-LINK)")?;

    wait_admin_data_contains("otherlabel").await?;
    let resp = send_http(http_port, "otherlabel.bore.fastlinktest", "/").await?;
    assert!(
        resp.contains("hello from other"),
        "an unrelated label must still register normally, got: {resp}"
    );

    child_other.kill().await.ok();
    Ok(())
}

// ---------------------------------------------------------------------------
// T-SSH-PFX1 — `vhost/`/`secret/` prefixes override the bare-label port
// heuristic (`parse_forward_spec`, `src/sshgw.rs`): `vhost/pfx:0:...`
// registers a vhost subdomain despite port 0 (which alone means "secret
// provider"), and `secret/sid:80:...` is dispatched as a secret provider
// forward despite port 80 (which alone means "vhost").
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t_ssh_pfx1_prefix_overrides_port_heuristic() -> Result<()> {
    let _g = SERIAL_GUARD.lock().await;
    skip_without_ssh_cli!();
    wait_port(CONTROL_PORT, false).await;

    let dir = tempfile::tempdir()?;
    let host_key = gen_keypair(dir.path(), "host_key").await?;
    let client_priv = gen_keypair(dir.path(), "client").await?;
    write_authorized_keys(dir.path(), &client_priv, None)?;

    let http_port = free_port().await?;
    let cfg = vhost_config("bore.sshtest", http_port, vec![]);
    let gw_port = start_gateway_server_vhost(host_key, dir.path().to_path_buf(), cfg).await?;

    // `vhost/pfx` on port 0: the prefix wins over the "port 0 -> secret"
    // heuristic, so this must register as a vhost subdomain and proxy real
    // traffic exactly like T-SSH-VH1.
    let svc_port = spawn_http_stub("hello from pfx").await?;
    let vhost_forward = format!("vhost/pfx:0:127.0.0.1:{svc_port}");
    let mut vhost_child = Command::new("ssh")
        .args(ssh_args_raw(gw_port, &client_priv, &[vhost_forward], None))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .context("spawn ssh vhost/pfx (T-SSH-PFX1)")?;

    wait_admin_data_contains("pfx").await?;
    let resp = send_http(http_port, "pfx.bore.sshtest", "/").await?;
    assert!(
        resp.contains("hello from pfx"),
        "vhost/pfx on port 0 should register as a vhost subdomain, got: {resp}"
    );
    vhost_child.kill().await.ok();
    time::sleep(Duration::from_millis(200)).await;

    // `secret/sid` on port 80: the prefix wins over the "port 80 -> vhost"
    // heuristic, so this dispatches as a secret-provider forward (Phase 5.3).
    // If this had instead been misclassified as `vhost/sid` on port 80, the
    // admin dashboard would show a vhost entry for "sid", not a
    // `secret-provider`-role entry with `secret_id":"sid"` — so asserting
    // that row is specifically proof the `secret/` prefix was honored over
    // the port heuristic.
    let secret_svc_port = spawn_http_stub("unreachable").await?;
    let secret_forward = format!("secret/sid:80:127.0.0.1:{secret_svc_port}");
    let mut secret_child = Command::new("ssh")
        .args(ssh_args_raw(gw_port, &client_priv, &[secret_forward], None))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .context("spawn ssh secret/sid (T-SSH-PFX1)")?;

    let admin = wait_admin_data_contains("\"secret_id\":\"sid\"").await?;
    assert!(
        admin.contains("\"role\":\"secret-provider\""),
        "secret/sid on port 80 must dispatch as a secret-provider forward, \
         not silently succeed as a vhost forward: {admin}"
    );
    secret_child.kill().await.ok();

    Ok(())
}

/// Locates the single-level JSON object containing `needle` within an
/// `/admin/status/data` response — `EntryView` (`src/admin.rs`) has no nested
/// `{}` (arrays like `vpn_advertised` use `[]`), so the nearest enclosing
/// `{`/`}` pair around a field match is exactly one tunnel row.
fn entry_json_containing<'a>(data: &'a str, needle: &str) -> Option<&'a str> {
    let at = data.find(needle)?;
    let start = data[..at].rfind('{')?;
    let end = at + data[at..].find('}')?;
    Some(&data[start..=end])
}

// ---------------------------------------------------------------------------
// T-SSH-SEC1 — `secret/` provider over SSH (`-R secret/<id>:0:...`) served by
// a NATIVE consumer (`secret::Proxy`, the same library API `secret_test.rs`
// uses): proves `channel_open_direct_tcpip`'s provider side (Phase 5.3) works
// transparently against an unmodified native consumer.
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t_ssh_sec1_ssh_provider_native_consumer() -> Result<()> {
    let _g = SERIAL_GUARD.lock().await;
    skip_without_ssh_cli!();
    wait_port(CONTROL_PORT, false).await;

    let dir = tempfile::tempdir()?;
    let host_key = gen_keypair(dir.path(), "host_key").await?;
    let client_priv = gen_keypair(dir.path(), "client").await?;
    write_authorized_keys(dir.path(), &client_priv, None)?;

    let gw_port = start_gateway_server(host_key, dir.path().to_path_buf()).await?;
    let svc_port = spawn_echo_service().await?;

    let id = "sec1";
    let forward = format!("secret/{id}:0:127.0.0.1:{svc_port}");
    let mut ssh_child = Command::new("ssh")
        .args(ssh_args_raw(gw_port, &client_priv, &[forward], None))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .context("spawn ssh secret provider (T-SSH-SEC1)")?;

    wait_admin_data_contains(&format!("\"secret_id\":\"{id}\"")).await?;

    let proxy = Proxy::new(
        "localhost",
        "127.0.0.1:0".parse()?,
        id,
        None,
        false,
        false,
        None,
        bore_cli::holepunch::GatherOptions::from_flags(false, false),
        0,
        0,
        1,
        None,
        false,
    )
    .await?;
    let addr = proxy.local_addr()?;
    tokio::spawn(proxy.listen());
    time::sleep(Duration::from_millis(100)).await;

    assert!(
        roundtrip(addr.port(), b"hello from native consumer").await?,
        "native consumer must round-trip through the ssh-backed secret provider"
    );

    ssh_child.kill().await.ok();
    Ok(())
}

// ---------------------------------------------------------------------------
// T-SSH-SEC2 — NATIVE provider (`Client::new_secret_provider`) served by a
// secret consumer over SSH (`-L <local>:<id>:0`, dispatched by
// `channel_open_direct_tcpip`): proves the SSH-gateway consumer side (Phase
// 5.3) works transparently against an unmodified native provider.
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t_ssh_sec2_native_provider_ssh_consumer() -> Result<()> {
    let _g = SERIAL_GUARD.lock().await;
    skip_without_ssh_cli!();
    wait_port(CONTROL_PORT, false).await;

    let dir = tempfile::tempdir()?;
    let host_key = gen_keypair(dir.path(), "host_key").await?;
    let client_priv = gen_keypair(dir.path(), "client").await?;
    write_authorized_keys(dir.path(), &client_priv, None)?;

    let gw_port = start_gateway_server(host_key, dir.path().to_path_buf()).await?;
    let echo_port = spawn_echo_service().await?;

    let id = "sec2";
    let provider = Client::new_secret_provider(
        "localhost",
        echo_port,
        "localhost",
        id,
        None,
        false,
        false,
        None,
        bore_cli::holepunch::GatherOptions::from_flags(false, false),
        0,
        0,
        1024,
        1,
        ProviderMeta::default(),
        None,
    )
    .await?;
    tokio::spawn(provider.listen());
    time::sleep(Duration::from_millis(50)).await;

    let lp = free_port().await?;
    let mut ssh_child = Command::new("ssh")
        .args(ssh_local_forward_args(
            gw_port,
            &client_priv,
            lp,
            &format!("{id}:1"),
        ))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .context("spawn ssh secret consumer (T-SSH-SEC2)")?;
    wait_port(lp, true).await;

    assert!(
        roundtrip(lp, b"hello from ssh consumer").await?,
        "ssh consumer -L forward must round-trip through the native secret provider"
    );

    ssh_child.kill().await.ok();
    Ok(())
}

// ---------------------------------------------------------------------------
// T-SSH-SEC4 — `permit=` limits what a key may ATTACH to (`-L`), not only what
// it may publish (`-R`): a key meant for one public port reached every secret
// tunnel of the server.
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t_ssh_sec4_permit_limits_secret_consumers() -> Result<()> {
    let _g = SERIAL_GUARD.lock().await;
    skip_without_ssh_cli!();
    wait_port(CONTROL_PORT, false).await;

    let dir = tempfile::tempdir()?;
    let auth_dir = dir.path().join("auth");
    std::fs::create_dir_all(&auth_dir)?;
    let host_key = gen_keypair(dir.path(), "host_key").await?;
    let mut keys = Vec::new();
    for (name, permit) in [
        ("free", None),
        ("ci", Some(r#"permit="secret/ci-*""#)),
        ("port", Some(r#"permit="port/9000-9010""#)),
    ] {
        let key = gen_keypair_with_comment(dir.path(), name, name).await?;
        write_authorized_keys_named(&auth_dir, name, &key, permit)?;
        keys.push(key);
    }
    let [free, ci, port] = &keys[..] else {
        unreachable!()
    };

    let gw_port = start_gateway_server(host_key, auth_dir).await?;
    let echo_port = spawn_echo_service().await?;
    for id in ["ci-db", "private-db"] {
        let provider = Client::new_secret_provider(
            "localhost",
            echo_port,
            "localhost",
            id,
            None,
            false,
            false,
            None,
            bore_cli::holepunch::GatherOptions::from_flags(false, false),
            0,
            0,
            1024,
            1,
            ProviderMeta::default(),
            None,
        )
        .await?;
        tokio::spawn(provider.listen());
    }
    time::sleep(Duration::from_millis(50)).await;

    for (key, id, allowed) in [
        (free, "private-db", true),
        (ci, "ci-db", true),
        (ci, "secret/ci-db", true),
        (ci, "private-db", false),
        (port, "private-db", false),
        (port, "ci-db", false),
    ] {
        let lp = free_port().await?;
        let mut ssh_child = Command::new("ssh")
            .args(ssh_local_forward_args(gw_port, key, lp, &format!("{id}:1")))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .context("spawn ssh secret consumer (T-SSH-SEC4)")?;
        wait_port(lp, true).await;
        let reached = matches!(roundtrip(lp, b"ping").await, Ok(true));
        assert_eq!(reached, allowed, "{} -> {id}", key.display());
        ssh_child.kill().await.ok();
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// T-SSH-SEC3 — ssh on both sides: roundtrip + admin shows exactly one
// secret-provider row and one secret-consumer row (transport ssh); opening 3
// concurrent proxied connections through the `-L` consumer must NOT create
// extra admin rows — `active` increments to 3 on the SAME row (D11/BUG-S1
// parity: one row per (session, id), never one row per channel).
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t_ssh_sec3_ssh_both_sides_admin_rows() -> Result<()> {
    let _g = SERIAL_GUARD.lock().await;
    skip_without_ssh_cli!();
    wait_port(CONTROL_PORT, false).await;

    let dir = tempfile::tempdir()?;
    let host_key = gen_keypair(dir.path(), "host_key").await?;
    let client_priv = gen_keypair(dir.path(), "client").await?;
    write_authorized_keys(dir.path(), &client_priv, None)?;

    let gw_port = start_gateway_server(host_key, dir.path().to_path_buf()).await?;
    let svc_port = spawn_echo_service().await?;

    let id = "sec3";
    let provider_forward = format!("secret/{id}:0:127.0.0.1:{svc_port}");
    let mut provider_child = Command::new("ssh")
        .args(ssh_args_raw(
            gw_port,
            &client_priv,
            &[provider_forward],
            None,
        ))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .context("spawn ssh secret provider (T-SSH-SEC3)")?;

    wait_admin_data_contains(&format!("\"secret_id\":\"{id}\"")).await?;

    let lp = free_port().await?;
    let mut consumer_child = Command::new("ssh")
        .args(ssh_local_forward_args(
            gw_port,
            &client_priv,
            lp,
            &format!("{id}:1"),
        ))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .context("spawn ssh secret consumer (T-SSH-SEC3)")?;
    wait_port(lp, true).await;

    assert!(
        roundtrip(lp, b"hello ssh-to-ssh").await?,
        "ssh consumer -L forward must round-trip through the ssh secret provider"
    );

    let admin = wait_admin_data_contains("\"role\":\"secret-consumer\"").await?;
    assert_eq!(
        admin.matches("\"transport\":\"ssh\"").count(),
        2,
        "expected exactly one secret-provider row and one secret-consumer row: {admin}"
    );
    let consumer_row = entry_json_containing(&admin, "\"role\":\"secret-consumer\"")
        .context("no secret-consumer admin row found")?;
    assert!(
        consumer_row.contains(&format!("\"secret_id\":\"{id}\"")),
        "consumer row must be scoped to '{id}': {consumer_row}"
    );

    // 3 concurrent proxied connections must bump `active` on the SAME
    // consumer row, never spawn a second row (BUG-S1 parity).
    let mut conns = Vec::new();
    for _ in 0..3 {
        conns.push(TcpStream::connect(("127.0.0.1", lp)).await?);
    }

    let mut admin = String::new();
    for _ in 0..800 {
        let s = TcpStream::connect(("127.0.0.1", CONTROL_PORT)).await?;
        admin = http_get(s, "/admin/status/data", Some(TOKEN)).await?;
        if entry_json_containing(&admin, "\"role\":\"secret-consumer\"")
            .is_some_and(|row| row.contains("\"active\":3"))
        {
            break;
        }
        time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(
        admin.matches("\"transport\":\"ssh\"").count(),
        2,
        "3 concurrent channels on one id must not create extra admin rows: {admin}"
    );
    let consumer_row = entry_json_containing(&admin, "\"role\":\"secret-consumer\"")
        .context("no secret-consumer admin row found")?;
    assert!(
        consumer_row.contains("\"active\":3"),
        "consumer active must be 3 with 3 open channels: {consumer_row}"
    );

    drop(conns);
    provider_child.kill().await.ok();
    consumer_child.kill().await.ok();
    Ok(())
}

// ---------------------------------------------------------------------------
// T-SSH-TAKE1 (`docs/plans/plan_SshGateway/phase_05.md`, D2/I-5) — a second
// SSH session authenticating with the SAME key as the incumbent takes over
// an already-registered vhost label: traffic switches to the new backend,
// and the evicted session (which had no other forwards) is disconnected by
// the gateway.
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t_ssh_take1_same_identity_vhost_takeover() -> Result<()> {
    let _g = SERIAL_GUARD.lock().await;
    skip_without_ssh_cli!();
    wait_port(CONTROL_PORT, false).await;

    let dir = tempfile::tempdir()?;
    let host_key = gen_keypair(dir.path(), "host_key").await?;
    // Both sessions authenticate with this SAME key, so both get the SAME
    // `KeyGrant::identity` — the exact scenario D2/I-5 evicts on.
    let client_priv = gen_keypair(dir.path(), "client").await?;
    write_authorized_keys(dir.path(), &client_priv, None)?;

    let http_port = free_port().await?;
    let cfg = vhost_config("bore.sshtest", http_port, vec![]);
    let gw_port = start_gateway_server_vhost(host_key, dir.path().to_path_buf(), cfg).await?;

    let svc1 = spawn_http_stub("body one").await?;
    let svc2 = spawn_http_stub("body two").await?;

    let mut child_a = Command::new("ssh")
        .args(ssh_args_raw(
            gw_port,
            &client_priv,
            &[format!("vhost/take1:0:127.0.0.1:{svc1}")],
            None,
        ))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .context("spawn ssh session A (T-SSH-TAKE1)")?;

    wait_admin_data_contains("take1").await?;
    let first = send_http(http_port, "take1.bore.sshtest", "/").await?;
    assert!(
        first.contains("body one"),
        "expected session A's backend before takeover, got: {first}"
    );

    let mut child_b = Command::new("ssh")
        .args(ssh_args_raw(
            gw_port,
            &client_priv,
            &[format!("vhost/take1:0:127.0.0.1:{svc2}")],
            None,
        ))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .context("spawn ssh session B (T-SSH-TAKE1)")?;

    // Session A held exactly one forward, so evicting it leaves it with zero
    // remaining forwards: the gateway must disconnect it (D2 step 2).
    let a_exit = time::timeout(Duration::from_secs(20), child_a.wait())
        .await
        .context("evicted session A never exited")??;
    assert!(
        !a_exit.success(),
        "evicted session A should not exit cleanly, got {a_exit:?}"
    );

    // Traffic must switch to session B's backend (poll: the plan's 2s
    // switchover tolerance, given generous headroom for CI scheduling).
    let mut switched = false;
    for _ in 0..800 {
        if let Ok(resp) = send_http(http_port, "take1.bore.sshtest", "/").await {
            if resp.contains("body two") {
                switched = true;
                break;
            }
        }
        time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        switched,
        "traffic never switched to the takeover winner's backend"
    );

    child_b.kill().await.ok();
    Ok(())
}

// ---------------------------------------------------------------------------
// T-SSH-TAKE2 (`docs/plans/plan_SshGateway/phase_05.md`, D2/I-5) — a third
// session authenticating with a DIFFERENT key can never take over a label:
// rejected outright, and the incumbent's tunnel keeps serving.
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t_ssh_take2_different_identity_rejected() -> Result<()> {
    let _g = SERIAL_GUARD.lock().await;
    skip_without_ssh_cli!();
    wait_port(CONTROL_PORT, false).await;

    let dir = tempfile::tempdir()?;
    let host_key = gen_keypair(dir.path(), "host_key").await?;
    let bob_priv = gen_keypair_with_comment(dir.path(), "bob", "bob").await?;
    let carol_priv = gen_keypair_with_comment(dir.path(), "carol", "carol").await?;
    write_authorized_keys_named(dir.path(), "authorized_keys_bob", &bob_priv, None)?;
    write_authorized_keys_named(dir.path(), "authorized_keys_carol", &carol_priv, None)?;

    let http_port = free_port().await?;
    let cfg = vhost_config("bore.sshtest", http_port, vec![]);
    let gw_port = start_gateway_server_vhost(host_key, dir.path().to_path_buf(), cfg).await?;

    let svc_b = spawn_http_stub("bob's backend").await?;
    let svc_c = spawn_http_stub("carol's backend").await?;

    let mut child_b = Command::new("ssh")
        .args(ssh_args_raw(
            gw_port,
            &bob_priv,
            &[format!("vhost/take2:0:127.0.0.1:{svc_b}")],
            None,
        ))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .context("spawn ssh session B (T-SSH-TAKE2)")?;

    wait_admin_data_contains("take2").await?;
    let resp = send_http(http_port, "take2.bore.sshtest", "/").await?;
    assert!(
        resp.contains("bob's backend"),
        "expected bob's backend before carol's attempt, got: {resp}"
    );

    // `ExitOnForwardFailure=yes` makes a rejected `-R` exit the client
    // non-zero — the label must never be handed to a different identity.
    let child_c = Command::new("ssh")
        .args(ssh_args_raw(
            gw_port,
            &carol_priv,
            &[format!("vhost/take2:0:127.0.0.1:{svc_c}")],
            None,
        ))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .output()
        .await
        .context("spawn ssh session C (T-SSH-TAKE2)")?;
    assert!(
        !child_c.status.success(),
        "a different identity's takeover attempt must be rejected, got {:?}",
        child_c.status
    );

    // Bob's tunnel must be completely unaffected by the rejected attempt.
    let after = send_http(http_port, "take2.bore.sshtest", "/").await?;
    assert!(
        after.contains("bob's backend"),
        "incumbent's tunnel must still serve after a rejected takeover attempt, got: {after}"
    );

    child_b.kill().await.ok();
    Ok(())
}

// ---------------------------------------------------------------------------
// T-SSH-DMX1 (`docs/plans/plan_SshGateway/phase_06.md`, D8) — control-port
// demux: ONE port serves SSH, TLS, plain HTTP and native bore concurrently.
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn t_ssh_dmx1_one_port_serves_ssh_tls_http_bore_concurrently() -> Result<()> {
    let _g = SERIAL_GUARD.lock().await;
    skip_without_ssh_cli!();
    wait_port(CONTROL_PORT, false).await;

    let dir = tempfile::tempdir()?;
    let host_key = gen_keypair(dir.path(), "host_key").await?;
    let client_priv = gen_keypair(dir.path(), "client").await?;
    write_authorized_keys(dir.path(), &client_priv, None)?;

    start_demux_server(host_key, dir.path().to_path_buf()).await?;

    // (a) native public tunnel over a TLS control connection.
    let echo_a = spawn_echo_service().await?;
    let client_a = Client::new(
        "localhost",
        echo_a,
        &format!("https://127.0.0.1:{CONTROL_PORT}"),
        0,
        None,
        true,
        Default::default(),
        None,
    )
    .await
    .context("native TLS client (T-SSH-DMX1)")?;
    let port_a = client_a.remote_port();
    tokio::spawn(client_a.listen());

    // (b) ssh -N -R public tunnel on the SAME control port (no dedicated
    // --ssh-port is configured — this only works if the demux is live).
    let echo_b = spawn_echo_service().await?;
    let bind_port_b = free_port().await?;
    let mut ssh_child = Command::new("ssh")
        .args(ssh_args(
            CONTROL_PORT,
            &client_priv,
            &[(bind_port_b, echo_b)],
            None,
        ))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .context("spawn ssh (T-SSH-DMX1)")?;
    wait_port(bind_port_b, true).await;

    // (d) plain bore client (no TLS scheme) on the same port.
    let echo_d = spawn_echo_service().await?;
    let client_d = Client::new(
        "localhost",
        echo_d,
        &format!("127.0.0.1:{CONTROL_PORT}"),
        0,
        None,
        false,
        Default::default(),
        None,
    )
    .await
    .context("native plain client (T-SSH-DMX1)")?;
    let port_d = client_d.remote_port();
    tokio::spawn(client_d.listen());

    // (c) plain-HTTP admin request on the same port, concurrently with (a),
    // (b) and (d) all still live.
    let admin = wait_admin_data_contains("\"role\"").await?;
    assert!(!admin.is_empty());

    // All four succeed simultaneously.
    assert!(
        roundtrip(port_a, b"via-tls-1").await?,
        "TLS-scheme native tunnel must round-trip"
    );
    assert!(
        roundtrip(bind_port_b, b"via-ssh-12").await?,
        "ssh -R tunnel must round-trip on the demuxed control port"
    );
    assert!(
        roundtrip(port_d, b"via-plain-1").await?,
        "plain (no-TLS-scheme) native tunnel must round-trip on a TLS-configured port"
    );

    ssh_child.kill().await.ok();
    Ok(())
}

// ---------------------------------------------------------------------------
// T-SSH-DMX2 — a silent client (sends nothing) gets the SSH banner spoken
// first, within the timeout fallback (sslh-style).
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t_ssh_dmx2_silent_client_gets_ssh_banner() -> Result<()> {
    let _g = SERIAL_GUARD.lock().await;
    skip_without_ssh_cli!();
    wait_port(CONTROL_PORT, false).await;

    let dir = tempfile::tempdir()?;
    let host_key = gen_keypair(dir.path(), "host_key").await?;
    let client_priv = gen_keypair(dir.path(), "client").await?;
    write_authorized_keys(dir.path(), &client_priv, None)?;

    start_demux_server(host_key, dir.path().to_path_buf()).await?;

    let mut conn = TcpStream::connect(("127.0.0.1", CONTROL_PORT)).await?;
    let mut buf = [0u8; 8];
    time::timeout(Duration::from_millis(2500), conn.read_exact(&mut buf))
        .await
        .context("server never spoke first within the timeout fallback")??;
    assert_eq!(&buf, b"SSH-2.0-", "expected an SSH banner, got: {buf:?}");

    Ok(())
}

// ---------------------------------------------------------------------------
// T-SSH-TLS1 (D4) — SSH-over-TLS: an `openssl s_client` `ProxyCommand`
// tunnels a real ssh session through the control port's TLS listener.
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t_ssh_tls1_ssh_over_tls_via_proxycommand() -> Result<()> {
    let _g = SERIAL_GUARD.lock().await;
    skip_without_ssh_cli!();
    skip_without_openssl!();
    wait_port(CONTROL_PORT, false).await;

    let dir = tempfile::tempdir()?;
    let host_key = gen_keypair(dir.path(), "host_key").await?;
    let client_priv = gen_keypair(dir.path(), "client").await?;
    write_authorized_keys(dir.path(), &client_priv, None)?;

    start_demux_server(host_key, dir.path().to_path_buf()).await?;

    let svc_port = spawn_echo_service().await?;
    let bind_port = free_port().await?;
    let mut ssh_child = Command::new("ssh")
        .args(ssh_proxycommand_args(
            &client_priv,
            &[format!("{bind_port}:127.0.0.1:{svc_port}")],
            None,
        ))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .context("spawn ssh over TLS ProxyCommand (T-SSH-TLS1)")?;
    wait_port(bind_port, true).await;

    assert!(
        roundtrip(bind_port, b"hello over ssh-over-tls").await?,
        "SSH-over-TLS tunnel must round-trip"
    );

    ssh_child.kill().await.ok();
    Ok(())
}

// ---------------------------------------------------------------------------
// T-SSH-DMX3 — browser-shaped TLS connection (ALPN `h2,http/1.1`) that idles
// past SSH_PEEK_TIMEOUT before its first request must be served as HTTP and
// never handed to russh. Regression test for the field bug where a browser's
// speculative/pool connections (which complete TLS, then idle) hit the
// post-TLS silence fallback: russh's `SSH-2.0-russh_...` banner surfaced as
// the page body and the poisoned sockets left asset requests hanging
// `pending` across reloads.
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t_ssh_dmx3_browser_preconnect_idle_alpn_gets_http_not_ssh() -> Result<()> {
    let _g = SERIAL_GUARD.lock().await;
    skip_without_ssh_cli!();
    skip_without_openssl!();
    wait_port(CONTROL_PORT, false).await;

    let dir = tempfile::tempdir()?;
    let host_key = gen_keypair(dir.path(), "host_key").await?;
    let client_priv = gen_keypair(dir.path(), "client").await?;
    write_authorized_keys(dir.path(), &client_priv, None)?;

    start_demux_server(host_key, dir.path().to_path_buf()).await?;

    let mut child = Command::new("openssl")
        .args([
            "s_client",
            "-quiet",
            "-verify_quiet",
            "-alpn",
            "h2,http/1.1",
            "-connect",
            &format!("127.0.0.1:{CONTROL_PORT}"),
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .context("spawn openssl s_client (T-SSH-DMX3)")?;
    let mut stdin = child.stdin.take().expect("piped stdin");
    let mut stdout = child.stdout.take().expect("piped stdout");

    // Idle past SSH_PEEK_TIMEOUT (2s) AND past the generic NETWORK_TIMEOUT
    // (3s), like a browser preconnect. The buggy demux spoke the russh
    // banner ~2s in; the server must stay silent instead.
    let mut sniff = [0u8; 8];
    let early = time::timeout(Duration::from_millis(4000), stdout.read(&mut sniff)).await;
    assert!(
        early.is_err(),
        "server spoke first on an ALPN-http TLS connection (SSH banner leak): {early:?} {sniff:?}"
    );

    // Only now send the first request: it must be served as HTTP.
    stdin
        .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .await?;
    stdin.flush().await?;
    let mut buf = vec![0u8; 512];
    let n = time::timeout(Duration::from_secs(10), stdout.read(&mut buf))
        .await
        .context("no HTTP response after the idle period (connection misrouted?)")??;
    let head = String::from_utf8_lossy(&buf[..n]);
    assert!(
        !head.contains("SSH-2.0"),
        "got an SSH banner instead of an HTTP response: {head}"
    );
    assert!(
        head.starts_with("HTTP/1.1"),
        "expected an HTTP response, got: {head}"
    );

    child.kill().await.ok();
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn t_ssh_dmx5_unified_tls_vhost_ssh_parallel_assets() -> Result<()> {
    let _g = SERIAL_GUARD.lock().await;
    skip_without_ssh_cli!();
    wait_port(CONTROL_PORT, false).await;

    let dir = tempfile::tempdir()?;
    let host_key = gen_keypair(dir.path(), "host_key").await?;
    let client_priv = gen_keypair(dir.path(), "client").await?;
    write_authorized_keys(dir.path(), &client_priv, None)?;

    start_unified_tls_vhost_server(host_key, dir.path().to_path_buf(), "bore.sshtest").await?;

    let svc_port = spawn_http_stub("hello from unified vhost asset").await?;
    let raw_forward = format!("vhost/dufsgh:0:127.0.0.1:{svc_port}");
    let mut child = Command::new("ssh")
        .args(ssh_args_raw(
            CONTROL_PORT,
            &client_priv,
            &[raw_forward],
            Some(r#"notes="assistenza bss dufs""#),
        ))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .context("spawn ssh unified vhost provider")?;

    wait_admin_data_contains("dufsgh").await?;

    let host = "dufsgh.bore.sshtest";
    let (doc, css, js) = tokio::try_join!(
        send_https_control_get(host, "/"),
        send_https_control_get(host, "/index.css"),
        send_https_control_get(host, "/index.js"),
    )?;
    for resp in [doc, css, js] {
        assert!(
            resp.starts_with("HTTP/1.1 200"),
            "unified TLS vhost asset request must return 200, got: {resp}"
        );
        assert!(
            resp.contains("hello from unified vhost asset"),
            "asset response must come from the SSH-backed service, got: {resp}"
        );
        assert!(
            !resp.contains("SSH-2.0"),
            "asset response must never contain an SSH banner: {resp}"
        );
    }

    child.kill().await.ok();
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn t_ssh_dmx6_unified_tls_vhost_large_keepalive_asset_completes() -> Result<()> {
    let _g = SERIAL_GUARD.lock().await;
    skip_without_ssh_cli!();
    wait_port(CONTROL_PORT, false).await;

    let dir = tempfile::tempdir()?;
    let host_key = gen_keypair(dir.path(), "host_key").await?;
    let client_priv = gen_keypair(dir.path(), "client").await?;
    write_authorized_keys(dir.path(), &client_priv, None)?;

    start_unified_tls_vhost_server(host_key, dir.path().to_path_buf(), "bore.sshtest").await?;

    const LEN: usize = 109_648;
    let body: Vec<u8> = (0..LEN).map(|idx| (idx % 251) as u8).collect();
    let svc_port = spawn_http_body_stub(body.clone()).await?;
    let raw_forward = format!("vhost/dufsgh:0:127.0.0.1:{svc_port}");
    let mut child = Command::new("ssh")
        .args(ssh_args_raw(
            CONTROL_PORT,
            &client_priv,
            &[raw_forward],
            Some(r#"notes="assistenza bss dufs""#),
        ))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .context("spawn ssh unified vhost provider")?;

    wait_admin_data_contains("dufsgh").await?;

    let resp =
        send_https_control_get_complete_body("dufsgh.bore.sshtest", "/__dufs_v1.3.1__/index.js")
            .await?;
    let header_end = resp
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .context("response missing header terminator")?
        + 4;
    let head = String::from_utf8_lossy(&resp[..header_end]);
    assert!(
        head.starts_with("HTTP/1.1 200"),
        "asset request must return 200, got: {head}"
    );
    assert!(
        head.to_lowercase().contains("content-security-policy:"),
        "response-header injection path must be active: {head}"
    );
    assert_eq!(
        &resp[header_end..header_end + LEN],
        body.as_slice(),
        "large keep-alive asset body must be complete and unmodified"
    );

    child.kill().await.ok();
    Ok(())
}

// ---------------------------------------------------------------------------
// T-SSH-DMX7 — flush-before-park under REAL socket backpressure (36cd70d,
// docs/vhost/VHOST_INJECTED_FLUSH_FIX.md). A slow reader with a tiny SO_RCVBUF keeps
// the public socket full for the whole 12 MiB transfer, so the relay's final
// body write is guaranteed to leave encrypted residue parked in the server's
// rustls session; keep-alive means no EOF/shutdown ever flushes it. Without
// the explicit flushes in `copy_one_direction_with_shutdown` the response
// tail never arrives and this test times out.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn t_ssh_dmx7_unified_tls_vhost_slow_reader_backpressure_completes() -> Result<()> {
    let _g = SERIAL_GUARD.lock().await;
    skip_without_ssh_cli!();
    wait_port(CONTROL_PORT, false).await;

    let dir = tempfile::tempdir()?;
    let host_key = gen_keypair(dir.path(), "host_key").await?;
    let client_priv = gen_keypair(dir.path(), "client").await?;
    write_authorized_keys(dir.path(), &client_priv, None)?;

    start_unified_tls_vhost_server(host_key, dir.path().to_path_buf(), "bore.sshtest").await?;

    // Big enough to beat kernel TCP send-buffer autotuning (tcp_wmem max is
    // typically 4 MiB) — the relay MUST hit a full socket on the final write.
    const LEN: usize = 12 * 1024 * 1024;
    let body: Vec<u8> = (0..LEN).map(|idx| (idx % 251) as u8).collect();
    let svc_port = spawn_http_body_stub(body.clone()).await?;
    let raw_forward = format!("vhost/dufsgh:0:127.0.0.1:{svc_port}");
    let mut child = Command::new("ssh")
        .args(ssh_args_raw(
            CONTROL_PORT,
            &client_priv,
            &[raw_forward],
            None,
        ))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .context("spawn ssh unified vhost provider")?;

    wait_admin_data_contains("dufsgh").await?;

    let resp = send_https_control_get_slow_reader("dufsgh.bore.sshtest", "/big.bin", LEN).await?;
    let header_end = resp
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .context("response missing header terminator")?
        + 4;
    let head = String::from_utf8_lossy(&resp[..header_end]);
    assert!(
        head.starts_with("HTTP/1.1 200"),
        "slow-read asset request must return 200, got: {head}"
    );
    assert!(
        head.to_lowercase().contains("content-security-policy:"),
        "response-header injection path must be active: {head}"
    );
    assert_eq!(
        &resp[header_end..header_end + LEN],
        body.as_slice(),
        "slow-read keep-alive body must arrive complete — a missing tail means \
         bytes were left parked unflushed in the rustls session"
    );

    child.kill().await.ok();
    Ok(())
}

// ---------------------------------------------------------------------------
// T-SSH-DMX8 — keep-alive request SEQUENCE on one TLS connection through the
// response-header-injection path. Only the FIRST response head is rewritten
// (MVP contract); requests 2 and 3 are spliced raw. Guards framing: a rewrite
// that corrupts lengths, or a flush regression that strands a tail, shows up
// as a desync or timeout on the NEXT response.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn t_ssh_dmx8_unified_tls_vhost_keepalive_request_sequence_no_desync() -> Result<()> {
    let _g = SERIAL_GUARD.lock().await;
    skip_without_ssh_cli!();
    wait_port(CONTROL_PORT, false).await;

    let dir = tempfile::tempdir()?;
    let host_key = gen_keypair(dir.path(), "host_key").await?;
    let client_priv = gen_keypair(dir.path(), "client").await?;
    write_authorized_keys(dir.path(), &client_priv, None)?;

    start_unified_tls_vhost_server(host_key, dir.path().to_path_buf(), "bore.sshtest").await?;

    let body = b"unified keep-alive sequence body".to_vec();
    let svc_port = spawn_http_keepalive_stub(body.clone()).await?;
    let raw_forward = format!("vhost/dufsgh:0:127.0.0.1:{svc_port}");
    let mut child = Command::new("ssh")
        .args(ssh_args_raw(
            CONTROL_PORT,
            &client_priv,
            &[raw_forward],
            None,
        ))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .context("spawn ssh unified vhost provider")?;

    wait_admin_data_contains("dufsgh").await?;

    let tcp = TcpStream::connect(("127.0.0.1", CONTROL_PORT)).await?;
    let mut conn = control_tls_client(tcp).await?;
    for idx in 0..3 {
        let req = format!("GET /seq{idx} HTTP/1.1\r\nHost: dufsgh.bore.sshtest\r\n\r\n");
        conn.write_all(req.as_bytes()).await?;
        let (head, got) = time::timeout(Duration::from_secs(10), read_http_response(&mut conn))
            .await
            .with_context(|| format!("response {idx} never completed (keep-alive stall)"))??;
        assert!(
            head.starts_with("HTTP/1.1 200"),
            "response {idx} must be 200, got: {head}"
        );
        assert_eq!(
            got, body,
            "response {idx} body must arrive complete and unmodified"
        );
        if idx == 0 {
            assert!(
                head.to_lowercase().contains("content-security-policy:"),
                "first response must carry the injected headers: {head}"
            );
        }
    }

    child.kill().await.ok();
    Ok(())
}

// ---------------------------------------------------------------------------
// T-SSH-DMX4 — explicit `-alpn ssh` on the TLS connection routes to the SSH
// gateway immediately (no banner-silence wait): the ALPN classifier's `ssh`
// arm, the zero-ambiguity counterpart of DMX3.
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t_ssh_dmx4_alpn_ssh_routes_to_gateway() -> Result<()> {
    let _g = SERIAL_GUARD.lock().await;
    skip_without_ssh_cli!();
    skip_without_openssl!();
    wait_port(CONTROL_PORT, false).await;

    let dir = tempfile::tempdir()?;
    let host_key = gen_keypair(dir.path(), "host_key").await?;
    let client_priv = gen_keypair(dir.path(), "client").await?;
    write_authorized_keys(dir.path(), &client_priv, None)?;

    start_demux_server(host_key, dir.path().to_path_buf()).await?;

    let mut child = Command::new("openssl")
        .args([
            "s_client",
            "-quiet",
            "-verify_quiet",
            "-alpn",
            "ssh",
            "-connect",
            &format!("127.0.0.1:{CONTROL_PORT}"),
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .context("spawn openssl s_client (T-SSH-DMX4)")?;
    let mut stdout = child.stdout.take().expect("piped stdout");

    let mut buf = [0u8; 8];
    time::timeout(Duration::from_secs(10), stdout.read_exact(&mut buf))
        .await
        .context("no SSH banner on an `-alpn ssh` TLS connection")??;
    assert_eq!(&buf, b"SSH-2.0-", "expected an SSH banner, got: {buf:?}");

    child.kill().await.ok();
    Ok(())
}

// ---------------------------------------------------------------------------
// T-DMX-OFF — gateway DISABLED, TLS configured: a client sending
// `SSH-2.0-...` gets no SSH banner back and the connection is not served as
// SSH (proves the demux branch is truly off; the existing TLS/plain/admin
// paths staying green is covered by `tests/tls_test.rs` + `tests/admin_test.rs`,
// run unmodified as part of the same `cargo test --all-features` gate).
// ---------------------------------------------------------------------------

#[tokio::test]
async fn t_dmx_off_gateway_disabled_ignores_ssh_looking_bytes() -> Result<()> {
    let _g = SERIAL_GUARD.lock().await;
    wait_port(CONTROL_PORT, false).await;

    let (cert_pem, key_pem) = self_signed_cert()?;
    let acceptor = transport::server_tls_from_pem(cert_pem.as_bytes(), key_pem.as_bytes())?;
    let mut server = Server::new(1024..=65535, None);
    server.set_tls(acceptor);
    // No `set_ssh_gateway` call: the gateway is disabled.
    tokio::spawn(server.listen());
    wait_port(CONTROL_PORT, true).await;

    let mut conn = TcpStream::connect(("127.0.0.1", CONTROL_PORT)).await?;
    conn.write_all(b"SSH-2.0-OpenSSH_9.0\r\n").await?;

    // Without the gateway, this port always TLS-accepts every connection
    // (I-1, the untouched legacy path) — plain bytes are not a valid TLS
    // ClientHello, so the handshake fails and the connection is dropped
    // (EOF), never an SSH banner.
    let mut buf = [0u8; 8];
    let result = time::timeout(Duration::from_secs(3), conn.read_exact(&mut buf)).await;
    match result {
        Ok(Ok(_)) => panic!("gateway disabled but still served an SSH-looking response: {buf:?}"),
        Ok(Err(_)) => {} // connection closed/reset: expected
        Err(_) => panic!("connection neither closed nor produced a banner within the timeout"),
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// T-SSH-NOKILL*/T-SSH-BANNER* — the shell-request bugfix and the §7 tunnel-
// info banners it enables. Real report: a bare `ssh -p 443 -R
// secret/id:0:localhost:8080 host` (no `-N`, no `exec` command — the
// ordinary way to invoke `-R`) got "interactive shells are not supported"
// and the WHOLE connection closed, killing the just-granted forward. Root
// cause: OpenSSH's default (absent `-N`/a command) is to ALSO request an
// interactive shell on the session channel; denying it with a nonzero exit
// status makes the client treat its "primary session" as having failed and
// disconnect entirely, taking every other channel (the forward) down with
// it. Fix: hold the channel open instead whenever this connection has a live
// forward — which doubles as the delivery channel for the info banners.
//
// Mirrors production's own `banner_line` (`  {label:<18}{value}`) exactly so
// assertions check both label AND value, not just presence of the label.
// ---------------------------------------------------------------------------

fn banner_field(label: &str, value: &str) -> String {
    format!("  {label:<18}{value}")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t_ssh_nokill_zero_bare_interactive_still_rejected() -> Result<()> {
    let _g = SERIAL_GUARD.lock().await;
    skip_without_ssh_cli!();
    wait_port(CONTROL_PORT, false).await;

    let dir = tempfile::tempdir()?;
    let auth_dir = dir.path().join("auth");
    std::fs::create_dir_all(&auth_dir)?;
    let client_priv = gen_keypair(dir.path(), "client").await?;
    write_authorized_keys(&auth_dir, &client_priv, None)?;

    let gw_port = start_gateway_server(dir.path().join("host_key"), auth_dir).await?;

    let args = ssh_args_interactive_no_forward(gw_port, &client_priv);
    let mut capture = spawn_ssh_capturing(&args, "spawn bare interactive ssh (T-SSH-NOKILL-ZERO)")?;

    // A genuine interactive-login mistake still gets a clear, immediate
    // diagnostic — but the channel (and connection) is deliberately no
    // longer force-closed with a nonzero exit status (that was the exact
    // shape of the original bug for a legitimate tunnel connection; a
    // secret *consumer* has no way to distinguish itself from this case at
    // shell-request time, so the fix must not act destructively on it
    // either way — see `shell_request`'s doc). The client is expected to
    // just sit there afterward, same as a `-N` session would.
    let seen = wait_buf_contains(
        &capture.buf,
        "interactive shells are not supported",
        Duration::from_secs(10),
    )
    .await;
    assert!(
        seen.contains("interactive shells are not supported"),
        "a connection with zero forwards must still get a clear diagnostic, got: {seen:?}"
    );
    assert!(
        capture.child.try_wait()?.is_none(),
        "the connection must NOT be force-closed just because nothing is \
         established yet — see the doc comment on why"
    );

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t_ssh_banner_vhost_no_n_survives_and_reports() -> Result<()> {
    let _g = SERIAL_GUARD.lock().await;
    skip_without_ssh_cli!();
    wait_port(CONTROL_PORT, false).await;

    let dir = tempfile::tempdir()?;
    let host_key = gen_keypair(dir.path(), "host_key").await?;
    let client_priv = gen_keypair(dir.path(), "client").await?;
    write_authorized_keys(dir.path(), &client_priv, None)?;

    let http_port = free_port().await?;
    let cfg = vhost_config("bore.bannertest", http_port, vec![]);
    let gw_port = start_gateway_server_vhost(host_key, dir.path().to_path_buf(), cfg).await?;

    let svc_port = spawn_http_stub("hello from banner-vhost").await?;
    let raw_forward = format!("vhost/bannervh:0:127.0.0.1:{svc_port}");

    let args = ssh_args_raw_no_n(gw_port, &client_priv, &[raw_forward]);
    let mut capture =
        spawn_ssh_capturing(&args, "spawn bare -N-less vhost ssh (T-SSH-BANNER-VHOST)")?;

    let banner = wait_buf_contains(
        &capture.buf,
        "Vhost tunnel established",
        Duration::from_secs(10),
    )
    .await;
    assert!(
        capture.child.try_wait()?.is_none(),
        "the connection must survive the implicit shell request instead of \
         disconnecting (the original bug); captured so far: {banner:?}"
    );
    assert!(banner.contains("Vhost tunnel established"));
    assert!(banner.contains(&banner_field(
        "Public URL:",
        "http://bannervh.bore.bannertest"
    )));
    assert!(banner.contains(&banner_field("Mode:", "HTTP only")));
    assert!(banner.contains(&banner_field("Basic-auth:", on_off_for_test(false))));
    assert!(banner.contains(&banner_field("Webserver-log:", on_off_for_test(false))));
    assert!(banner.contains(&banner_field(
        "Max-conns:",
        "n/a for vhost (server-wide --max-conns applies; no per-tunnel cap)"
    )));
    assert!(banner.contains(&banner_field("Request headers:", "(none)")));
    assert!(banner.contains(&banner_field("Response headers:", "(none)")));
    assert!(
        banner.lines().any(|l| l.starts_with("  Identity:")),
        "banner missing Identity line: {banner:?}"
    );
    assert!(
        banner.lines().any(|l| l.starts_with("  Notes:")),
        "banner missing Notes line: {banner:?}"
    );

    capture.child.kill().await.ok();

    // Admin dashboard check (task #8): the banner delivery happens BEFORE
    // `drop(state)` inside the finalize task — it must not interfere with
    // the existing RAII admin-entry teardown, i.e. no stale row survives
    // the session close.
    let gone = time::timeout(Duration::from_secs(5), async {
        loop {
            let s = TcpStream::connect(("127.0.0.1", CONTROL_PORT)).await?;
            let resp = http_get(s, "/admin/status/data", Some(TOKEN)).await?;
            if !resp.contains("bannervh") {
                return anyhow::Ok(());
            }
            time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await;
    assert!(
        gone.is_ok(),
        "vhost admin entry must be removed within 5s of session close (no stale row)"
    );

    Ok(())
}

/// Mirrors production's `on_off` — kept separate (not `pub(crate)`-exported
/// from the crate) so this integration test doesn't need internal access.
fn on_off_for_test(flag: bool) -> &'static str {
    if flag {
        "enabled"
    } else {
        "disabled"
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t_ssh_banner_public_no_n_survives_and_reports() -> Result<()> {
    let _g = SERIAL_GUARD.lock().await;
    skip_without_ssh_cli!();
    wait_port(CONTROL_PORT, false).await;

    let dir = tempfile::tempdir()?;
    let auth_dir = dir.path().join("auth");
    std::fs::create_dir_all(&auth_dir)?;
    let client_priv = gen_keypair(dir.path(), "client").await?;
    write_authorized_keys(&auth_dir, &client_priv, None)?;

    let gw_port = start_gateway_server(dir.path().join("host_key"), auth_dir).await?;
    let svc_port = spawn_echo_service().await?;
    let fwd_port = free_port().await?;

    let raw_forward = format!("{fwd_port}:127.0.0.1:{svc_port}");
    let args = ssh_args_raw_no_n(gw_port, &client_priv, &[raw_forward]);
    let mut capture =
        spawn_ssh_capturing(&args, "spawn bare -N-less public ssh (T-SSH-BANNER-PUBLIC)")?;

    let banner = wait_buf_contains(
        &capture.buf,
        "Public tunnel established",
        Duration::from_secs(10),
    )
    .await;
    assert!(
        capture.child.try_wait()?.is_none(),
        "the connection must survive the implicit shell request instead of \
         disconnecting (the original bug); captured so far: {banner:?}"
    );
    assert!(banner.contains("Public tunnel established"));
    assert!(banner.contains(&banner_field("Public port:", &fwd_port.to_string())));
    assert!(banner.contains(&banner_field("Basic-auth:", "disabled")));
    assert!(banner.contains(&banner_field("HTTPS:", "disabled")));
    assert!(banner.contains(&banner_field("Force-HTTPS:", "disabled")));
    assert!(banner.contains(&banner_field("Webserver-log:", "disabled")));
    assert!(banner.contains(&banner_field("Max-conns:", "1024 (default)")));

    // The forward must actually still carry traffic, not just "not disconnected".
    assert!(
        roundtrip(fwd_port, b"ping-after-banner").await?,
        "forward must still carry traffic after the banner"
    );

    capture.child.kill().await.ok();
    Ok(())
}

// ---------------------------------------------------------------------------
// T-SSH-BANNER-PUBLIC-HTTPS — same as above but with `https=on
// force-https=on` (via `exec`, so `-N` is correctly omitted either way):
// confirms the banner reflects the FINAL resolved https/force-https state,
// not just the bare-default one.
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t_ssh_banner_public_https_reports_enabled() -> Result<()> {
    let _g = SERIAL_GUARD.lock().await;
    skip_without_ssh_cli!();
    skip_without_openssl!();
    wait_port(CONTROL_PORT, false).await;

    let dir = tempfile::tempdir()?;
    let auth_dir = dir.path().join("auth");
    std::fs::create_dir_all(&auth_dir)?;
    let client_priv = gen_keypair(dir.path(), "client").await?;
    write_authorized_keys(&auth_dir, &client_priv, None)?;

    let gw_port = start_gateway_server_tls(dir.path().join("host_key"), auth_dir).await?;
    let svc_port = spawn_http_stub("hello from banner-https").await?;
    let fwd_port = 19013u16;

    let args = ssh_args(
        gw_port,
        &client_priv,
        &[(fwd_port, svc_port)],
        Some("https=on force-https=on notes=\"prod api\" max-conns=250"),
    );
    let mut capture = spawn_ssh_capturing(
        &args,
        "spawn public ssh with https=on force-https=on (T-SSH-BANNER-PUBLIC-HTTPS)",
    )?;

    let banner = wait_buf_contains(
        &capture.buf,
        "Public tunnel established",
        Duration::from_secs(10),
    )
    .await;
    assert!(banner.contains(&banner_field("HTTPS:", "enabled")));
    assert!(banner.contains(&banner_field("Force-HTTPS:", "enabled")));
    assert!(banner.contains(&banner_field("Notes:", "prod api")));
    assert!(banner.contains(&banner_field("Max-conns:", "250 (requested)")));

    capture.child.kill().await.ok();
    Ok(())
}

// T-VBT-WARN-PUBLIC (`docs/plans/plan_VhostBackendTls/phase_04.md`, I-SSH8):
// `backend-tls` is a vhost-only concern; on a PUBLIC SSH forward it must warn,
// never be silently ignored.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t_ssh_vbt_backend_tls_inapplicable_to_public_warns() -> Result<()> {
    let _g = SERIAL_GUARD.lock().await;
    skip_without_ssh_cli!();
    wait_port(CONTROL_PORT, false).await;

    let dir = tempfile::tempdir()?;
    let auth_dir = dir.path().join("auth");
    std::fs::create_dir_all(&auth_dir)?;
    let client_priv = gen_keypair(dir.path(), "client").await?;
    write_authorized_keys(&auth_dir, &client_priv, None)?;

    let gw_port = start_gateway_server(dir.path().join("host_key"), auth_dir).await?;
    let svc_port = spawn_http_stub("hello public").await?;
    let fwd_port = 19017u16;

    let args = ssh_args(
        gw_port,
        &client_priv,
        &[(fwd_port, svc_port)],
        Some("backend-tls=on backend-tls-sni=x"),
    );
    let mut capture = spawn_ssh_capturing(
        &args,
        "spawn public ssh with backend-tls (T-VBT-WARN-PUBLIC)",
    )?;

    let seen = wait_buf_contains(
        &capture.buf,
        "Public tunnel established",
        Duration::from_secs(10),
    )
    .await;
    for expected in [
        "backend-tls: not applicable to public tunnels; ignoring",
        "backend-tls-sni: not applicable to public tunnels; ignoring",
    ] {
        assert!(
            seen.contains(expected),
            "public forward must warn for backend-tls, missing {expected:?}: {seen:?}"
        );
    }

    capture.child.kill().await.ok();
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t_ssh_banner_secret_provider_no_n_survives_and_reports() -> Result<()> {
    let _g = SERIAL_GUARD.lock().await;
    skip_without_ssh_cli!();
    wait_port(CONTROL_PORT, false).await;

    let dir = tempfile::tempdir()?;
    let auth_dir = dir.path().join("auth");
    std::fs::create_dir_all(&auth_dir)?;
    let client_priv = gen_keypair(dir.path(), "client").await?;
    write_authorized_keys(&auth_dir, &client_priv, None)?;

    let gw_port = start_gateway_server(dir.path().join("host_key"), auth_dir).await?;
    let svc_port = spawn_echo_service().await?;

    let id = "bannersec";
    let raw_forward = format!("secret/{id}:0:127.0.0.1:{svc_port}");
    let args = ssh_args_raw_no_n(gw_port, &client_priv, &[raw_forward]);
    let mut capture = spawn_ssh_capturing(
        &args,
        "spawn bare -N-less secret provider ssh (T-SSH-BANNER-SECRET-PROVIDER)",
    )?;

    let banner = wait_buf_contains(
        &capture.buf,
        "Secret provider tunnel established",
        Duration::from_secs(10),
    )
    .await;
    assert!(
        capture.child.try_wait()?.is_none(),
        "the connection must survive the implicit shell request instead of \
         disconnecting — this is the EXACT bug from the original report \
         (bare `ssh -R secret/<id>:0:...` got \"interactive shells are not \
         supported\" and disconnected); captured so far: {banner:?}"
    );
    assert!(banner.contains("Secret provider tunnel established"));
    assert!(banner.contains(&banner_field("Secret ID:", id)));
    assert!(banner.contains(&banner_field(
        "Max-conns:",
        "n/a for secret provider (not enforced per-tunnel)"
    )));
    assert!(banner.contains(&banner_field(
        "Basic-auth:",
        "n/a for secret provider (opaque TCP, no HTTP layer)"
    )));
    assert!(
        banner.contains("Consumer command"),
        "banner must tell the operator the exact command to run on the other \
         side: {banner:?}"
    );
    assert!(
        banner.contains(&format!("secret/{id}:1")),
        "consumer command hint must name this exact secret id: {banner:?}"
    );

    capture.child.kill().await.ok();
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t_ssh_banner_secret_consumer_fires_once() -> Result<()> {
    let _g = SERIAL_GUARD.lock().await;
    skip_without_ssh_cli!();
    wait_port(CONTROL_PORT, false).await;

    let dir = tempfile::tempdir()?;
    let host_key = gen_keypair(dir.path(), "host_key").await?;
    let client_priv = gen_keypair(dir.path(), "client").await?;
    write_authorized_keys(dir.path(), &client_priv, None)?;

    let gw_port = start_gateway_server(host_key, dir.path().to_path_buf()).await?;
    let svc_port = spawn_echo_service().await?;

    let id = "bannersec2";
    let provider_forward = format!("secret/{id}:0:127.0.0.1:{svc_port}");
    let mut provider_child = Command::new("ssh")
        .args(ssh_args_raw(
            gw_port,
            &client_priv,
            &[provider_forward],
            None,
        ))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .context("spawn ssh secret provider (T-SSH-BANNER-SECRET-CONSUMER)")?;

    wait_admin_data_contains(&format!("\"secret_id\":\"{id}\"")).await?;

    let lp = free_port().await?;
    let args = ssh_local_forward_args_no_n(gw_port, &client_priv, lp, &format!("{id}:1"));
    let mut capture = spawn_ssh_capturing(
        &args,
        "spawn bare -N-less secret consumer ssh (T-SSH-BANNER-SECRET-CONSUMER)",
    )?;
    wait_port(lp, true).await;

    let banner =
        wait_buf_contains(&capture.buf, "Provider identity:", Duration::from_secs(10)).await;
    assert!(
        capture.child.try_wait()?.is_none(),
        "consumer connection must survive the implicit shell request; captured: {banner:?}"
    );
    assert!(
        banner.contains(&format!("Attached to secret '{id}'")),
        "consumer banner missing secret id, got: {banner:?}"
    );
    assert!(banner.contains(&banner_field("Secret ID:", id)));
    assert!(
        banner
            .lines()
            .any(|l| l.starts_with("  Provider identity:")),
        "consumer banner missing provider identity line: {banner:?}"
    );

    // Two proxied connections through the SAME consumer session must not
    // re-fire the banner (D11 parity: one row/one banner per session, never
    // once per proxied connection).
    assert!(roundtrip(lp, b"first").await?, "first roundtrip failed");
    assert!(roundtrip(lp, b"second").await?, "second roundtrip failed");
    time::sleep(Duration::from_millis(300)).await;
    let final_banner = capture.buf.lock().await.clone();
    assert_eq!(
        final_banner.matches("Attached to secret").count(),
        1,
        "banner must fire exactly once per session, not once per proxied \
         connection: {final_banner:?}"
    );

    provider_child.kill().await.ok();
    capture.child.kill().await.ok();
    Ok(())
}

// ---------------------------------------------------------------------------
// T-SSH-WARN-INAPPLICABLE — a real report: `https=on force-https=on` on a
// VHOST forward (HTTPS there is governed server-side by `--vhost-mode`,
// never per-tunnel) was silently swallowed, no warning anywhere. Secret
// provider has the same gap for `https`/`force-https`/`basic-auth`/
// `webserver-log`/`max-conns` — all no-ops on an opaque TCP relay. I-2
// forbids a param looking "accepted" when it has zero effect.
// ---------------------------------------------------------------------------

// T-SSH-VH-HTTPS3 (was t_ssh_warn_https_inapplicable_to_vhost): I-SSH8 flip.
// `https`/`force-https` are now APPLIED to vhost forwards (mapped to the
// per-subdomain policy), not warned as "not applicable". Against a server with
// NO vhost cert (mode=Http) the request DOWNGRADES: the forward comes up over
// HTTP with a non-fatal notice, never rejected. `max-conns` remains inapplicable
// to vhost and still warns.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t_ssh_vhost_https_downgrades_no_cert() -> Result<()> {
    let _g = SERIAL_GUARD.lock().await;
    skip_without_ssh_cli!();
    wait_port(CONTROL_PORT, false).await;

    let dir = tempfile::tempdir()?;
    let host_key = gen_keypair(dir.path(), "host_key").await?;
    let client_priv = gen_keypair(dir.path(), "client").await?;
    write_authorized_keys(dir.path(), &client_priv, None)?;

    let http_port = free_port().await?;
    let cfg = vhost_config("bore.warntest", http_port, vec![]);
    let gw_port = start_gateway_server_vhost(host_key, dir.path().to_path_buf(), cfg).await?;

    let svc_port = spawn_http_stub("hello from warn-vhost").await?;
    let raw_forward = format!("vhost/warnvh:0:127.0.0.1:{svc_port}");

    let args = ssh_args_raw(
        gw_port,
        &client_priv,
        &[raw_forward],
        Some("https=on force-https=on max-conns=42"),
    );
    let mut capture = spawn_ssh_capturing(
        &args,
        "spawn vhost ssh with https/force-https (applied) + inapplicable max-conns",
    )?;

    let seen = wait_buf_contains(
        &capture.buf,
        "Vhost tunnel established",
        Duration::from_secs(10),
    )
    .await;
    // I-SSH8 flip: https/force-https are APPLIED now, NOT warned as inapplicable.
    assert!(
        !seen.contains("https: not applicable to vhost tunnels"),
        "https is now applied to vhost, must NOT warn inapplicable: {seen:?}"
    );
    assert!(
        !seen.contains("force-https: not applicable to vhost tunnels"),
        "force-https is now applied to vhost, must NOT warn inapplicable: {seen:?}"
    );
    // max-conns stays inapplicable to vhost and must still warn.
    assert!(
        seen.contains("max-conns: not applicable to vhost tunnels; ignoring"),
        "max-conns= on a vhost forward must still warn: {seen:?}"
    );
    // No vhost cert (mode=Http) → the HTTPS request downgrades with a notice.
    assert!(
        seen.contains("server not configured for vhost HTTPS")
            && seen.contains("serving warnvh over HTTP"),
        "https=on with no vhost cert must deliver a downgrade notice: {seen:?}"
    );
    // The banner reports the effective (downgraded) HTTPS policy.
    assert!(
        seen.contains("HTTPS policy:") && seen.contains("downgraded to HTTP"),
        "banner must report the downgraded HTTPS policy: {seen:?}"
    );

    capture.child.kill().await.ok();
    Ok(())
}

// T-SSH-VH-HTTPS1: with a vhost cert configured (mode=both), an SSH client
// passing `https=redirect` on a vhost forward gets a per-subdomain 308 redirect
// (mode=both alone would NOT redirect), proving the policy is applied end-to-end
// over the SSH ingress path.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t_ssh_vhost_https_redirect_applied() -> Result<()> {
    let _g = SERIAL_GUARD.lock().await;
    skip_without_ssh_cli!();
    wait_port(CONTROL_PORT, false).await;

    let dir = tempfile::tempdir()?;
    let host_key = gen_keypair(dir.path(), "host_key").await?;
    let client_priv = gen_keypair(dir.path(), "client").await?;
    write_authorized_keys(dir.path(), &client_priv, None)?;

    // Build a vhost config WITH a self-signed cert so mode resolves to `both`.
    let (cert_pem, key_pem) = self_signed_cert()?;
    let cert_path = dir.path().join("vhost_cert.pem");
    let key_path = dir.path().join("vhost_key.pem");
    std::fs::write(&cert_path, cert_pem)?;
    std::fs::write(&key_path, key_pem)?;
    let http_port = free_port().await?;
    let https_port = free_port().await?;
    let mut cfg = vhost_config("bore.certtest", http_port, vec![]);
    cfg.mode = VhostModeCfg::Both;
    cfg.cert_file = Some(cert_path);
    cfg.key_file = Some(key_path);
    cfg.https_port = https_port;

    let gw_port = start_gateway_server_vhost(host_key, dir.path().to_path_buf(), cfg).await?;

    let svc_port = spawn_http_stub("hello from redirect-vhost").await?;
    let raw_forward = format!("vhost/redir:0:127.0.0.1:{svc_port}");

    let args = ssh_args_raw(
        gw_port,
        &client_priv,
        &[raw_forward],
        Some("https=redirect"),
    );
    let mut capture = spawn_ssh_capturing(&args, "spawn vhost ssh with https=redirect (applied)")?;

    let seen = wait_buf_contains(
        &capture.buf,
        "Vhost tunnel established",
        Duration::from_secs(10),
    )
    .await;
    // Banner reports the active redirect policy; no inapplicable warning.
    assert!(
        !seen.contains("https: not applicable to vhost tunnels"),
        "https=redirect must be applied, not warned: {seen:?}"
    );
    assert!(
        seen.contains("HTTPS policy:") && seen.contains("redirect"),
        "banner must report the redirect policy: {seen:?}"
    );

    // Wait for the HTTP frontend, then a plain GET must get a 308 redirect.
    wait_port(http_port, true).await;
    let response = send_http(http_port, "redir.bore.certtest", "/").await?;
    assert!(
        response.contains("308"),
        "https=redirect over SSH must 308 a plain HTTP request under mode=both: {response}"
    );

    capture.child.kill().await.ok();
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t_ssh_warn_all_params_inapplicable_to_secret_provider() -> Result<()> {
    let _g = SERIAL_GUARD.lock().await;
    skip_without_ssh_cli!();
    wait_port(CONTROL_PORT, false).await;

    let dir = tempfile::tempdir()?;
    let auth_dir = dir.path().join("auth");
    std::fs::create_dir_all(&auth_dir)?;
    let client_priv = gen_keypair(dir.path(), "client").await?;
    write_authorized_keys(&auth_dir, &client_priv, None)?;

    let gw_port = start_gateway_server(dir.path().join("host_key"), auth_dir).await?;
    let svc_port = spawn_echo_service().await?;

    let id = "warnsec";
    let raw_forward = format!("secret/{id}:0:127.0.0.1:{svc_port}");
    let args = ssh_args_raw(
        gw_port,
        &client_priv,
        &[raw_forward],
        Some(
            "https=on force-https=on basic-auth=u:p webserver-log=on max-conns=42 \
             backend-tls=on backend-tls-sni=x",
        ),
    );
    let mut capture = spawn_ssh_capturing(
        &args,
        "spawn secret provider ssh with every param inapplicable (T-SSH-WARN-INAPPLICABLE)",
    )?;

    let seen = wait_buf_contains(
        &capture.buf,
        "Secret provider tunnel established",
        Duration::from_secs(10),
    )
    .await;
    for expected in [
        "https: not applicable to secret provider tunnels; ignoring",
        "force-https: not applicable to secret provider tunnels; ignoring",
        "basic-auth: not applicable to secret provider tunnels; ignoring",
        "webserver-log: not applicable to secret provider tunnels; ignoring",
        "max-conns: not applicable to secret provider tunnels; ignoring",
        "backend-tls: not applicable to secret provider tunnels; ignoring",
        "backend-tls-sni: not applicable to secret provider tunnels; ignoring",
    ] {
        assert!(
            seen.contains(expected),
            "secret provider must warn for every inapplicable param, missing {expected:?}: {seen:?}"
        );
    }

    capture.child.kill().await.ok();
    Ok(())
}

// ---------------------------------------------------------------------------
// I-SSH10 — a wedged-but-TCP-alive OpenSSH client (frozen with SIGSTOP: the
// kernel keeps ACKing, the process answers nothing) must not leave proxied
// connections `pending` forever. Every server-initiated `forwarded-tcpip`
// open is bounded by `ssh_open_timeout()`; after `SSH_OPEN_TIMEOUT_EVICT`
// consecutive unanswered opens the whole session is force-evicted
// (`RunningSession::abort`), freeing the vhost label / public port so a
// reconnecting client (autossh in the field) re-establishes a WORKING tunnel
// — the manual "restart the ssh client" fix, automated.
// ---------------------------------------------------------------------------

/// Polls the admin API until `needle` is ABSENT (tunnel torn down), 20s cap.
async fn wait_admin_data_lacks(needle: &str) -> Result<String> {
    let mut last = String::new();
    for _ in 0..800 {
        let s = TcpStream::connect(("127.0.0.1", CONTROL_PORT)).await?;
        last = http_get(s, "/admin/status/data", Some(TOKEN)).await?;
        if !last.contains(needle) {
            return Ok(last);
        }
        time::sleep(Duration::from_millis(25)).await;
    }
    anyhow::bail!("admin data still contained {needle:?} after timeout: {last}")
}

/// SIGSTOP/SIGCONT by pid via the coreutils `kill` binary (avoids a libc dep
/// in the test crate). SIGSTOP cannot be caught or ignored: the ssh client
/// stays frozen mid-protocol, its socket kernel-alive.
fn signal_pid(pid: u32, sig: &str) -> Result<()> {
    let status = std::process::Command::new("kill")
        .arg(sig)
        .arg(pid.to_string())
        .status()?;
    anyhow::ensure!(status.success(), "kill {sig} {pid} failed");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t_ssh_i10_wedged_client_vhost_evicts_and_recovers() -> Result<()> {
    let _g = SERIAL_GUARD.lock().await;
    skip_without_ssh_cli!();
    wait_port(CONTROL_PORT, false).await;
    // Shrink the per-open timeout so the test proves eviction in seconds,
    // not 2×15s. Healthy opens answer in milliseconds, so this cannot
    // destabilize the rest of this serial test binary.
    std::env::set_var("BORE_SSH_OPEN_TIMEOUT_MS", "1500");

    let dir = tempfile::tempdir()?;
    let host_key = gen_keypair(dir.path(), "host_key").await?;
    let client_priv = gen_keypair(dir.path(), "client").await?;
    write_authorized_keys(dir.path(), &client_priv, None)?;

    let http_port = free_port().await?;
    let cfg = vhost_config("bore.sshtest", http_port, vec![]);
    let gw_port = start_gateway_server_vhost(host_key, dir.path().to_path_buf(), cfg).await?;

    let svc_port = spawn_http_stub("hello from i10").await?;
    let raw_forward = format!("vhost/i10sub:0:127.0.0.1:{svc_port}");

    let mut child = Command::new("ssh")
        .args(ssh_args_raw(
            gw_port,
            &client_priv,
            std::slice::from_ref(&raw_forward),
            None,
        ))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .context("spawn ssh (I-SSH10 vhost)")?;

    wait_admin_data_contains("i10sub").await?;
    let resp = send_http(http_port, "i10sub.bore.sshtest", "/").await?;
    assert!(
        resp.contains("hello from i10"),
        "baseline request through the healthy tunnel must succeed: {resp}"
    );

    // Freeze the client: TCP stays established (kernel ACKs), but every
    // forwarded-tcpip CHANNEL_OPEN from now on goes unanswered.
    let pid = child.id().context("ssh child pid")?;
    signal_pid(pid, "-STOP")?;

    // Two consecutive unanswered opens (SSH_OPEN_TIMEOUT_EVICT) — each
    // bounded by the 1.5s override; the caller sees a fast clean close, not
    // an indefinite `pending`.
    for i in 0..2 {
        let started = time::Instant::now();
        let resp = send_http(http_port, "i10sub.bore.sshtest", "/").await;
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_secs(10),
            "request {i} against the wedged tunnel must fail fast (bounded open), took {elapsed:?}"
        );
        if let Ok(body) = resp {
            assert!(
                !body.contains("hello from i10"),
                "request {i} cannot have been served by a frozen client: {body}"
            );
        }
    }

    // The session must be evicted: vhost registration (and admin row) gone.
    wait_admin_data_lacks("i10sub").await?;

    // Self-heal: a fresh client (autossh's reconnect, simulated) re-registers
    // the same label and serves traffic again.
    signal_pid(pid, "-CONT").ok();
    child.kill().await.ok();
    let mut child2 = Command::new("ssh")
        .args(ssh_args_raw(gw_port, &client_priv, &[raw_forward], None))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .context("spawn ssh reconnect (I-SSH10 vhost)")?;
    wait_admin_data_contains("i10sub").await?;
    let resp = send_http(http_port, "i10sub.bore.sshtest", "/").await?;
    assert!(
        resp.contains("hello from i10"),
        "reconnected tunnel must serve traffic again: {resp}"
    );

    child2.kill().await.ok();
    std::env::remove_var("BORE_SSH_OPEN_TIMEOUT_MS");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t_ssh_i10_wedged_client_public_evicts_and_frees_port() -> Result<()> {
    let _g = SERIAL_GUARD.lock().await;
    skip_without_ssh_cli!();
    wait_port(CONTROL_PORT, false).await;
    std::env::set_var("BORE_SSH_OPEN_TIMEOUT_MS", "1500");

    let dir = tempfile::tempdir()?;
    let host_key = gen_keypair(dir.path(), "host_key").await?;
    let client_priv = gen_keypair(dir.path(), "client").await?;
    write_authorized_keys(dir.path(), &client_priv, None)?;
    let gw_port = start_gateway_server(host_key, dir.path().to_path_buf()).await?;

    let echo_port = spawn_echo_service().await?;
    let bind_port = free_port().await?;

    let mut child = Command::new("ssh")
        .args(ssh_args(
            gw_port,
            &client_priv,
            &[(bind_port, echo_port)],
            None,
        ))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .context("spawn ssh (I-SSH10 public)")?;

    wait_port(bind_port, true).await;
    assert!(
        roundtrip(bind_port, b"i10-baseline").await?,
        "baseline roundtrip through the healthy public forward must succeed"
    );

    let pid = child.id().context("ssh child pid")?;
    signal_pid(pid, "-STOP")?;

    // Two unanswered inline opens: each is bounded, the accept loop is NOT
    // frozen past the timeout, and the second strike evicts the session.
    for _ in 0..2 {
        let started = time::Instant::now();
        let _ = time::timeout(Duration::from_secs(10), roundtrip(bind_port, b"x")).await;
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "wedged public forward must fail fast, not hang the accept loop"
        );
    }

    // Eviction frees the bound public port (RAII teardown of the forward).
    let deadline = time::Instant::now() + Duration::from_secs(20);
    loop {
        if TcpStream::connect(("127.0.0.1", bind_port)).await.is_err() {
            break;
        }
        anyhow::ensure!(
            time::Instant::now() < deadline,
            "public bind port should be released after eviction"
        );
        time::sleep(Duration::from_millis(50)).await;
    }

    signal_pid(pid, "-CONT").ok();
    child.kill().await.ok();
    std::env::remove_var("BORE_SSH_OPEN_TIMEOUT_MS");
    Ok(())
}

// ---------------------------------------------------------------------------
// T-SSH-DMX9 — `--require-tls`: the demux lets plaintext HTTP and plaintext
// bore onto a TLS-configured port (T-SSH-DMX1, the default). With the flag set
// neither gets through, while TLS bore, HTTPS and SSH keep working.
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn t_ssh_dmx9_require_tls_refuses_plaintext_and_keeps_ssh() -> Result<()> {
    let _g = SERIAL_GUARD.lock().await;
    skip_without_ssh_cli!();
    wait_port(CONTROL_PORT, false).await;

    let dir = tempfile::tempdir()?;
    let host_key = gen_keypair(dir.path(), "host_key").await?;
    let client_priv = gen_keypair(dir.path(), "client").await?;
    write_authorized_keys(dir.path(), &client_priv, None)?;

    let (cert_pem, key_pem) = self_signed_cert()?;
    let acceptor = transport::server_tls_from_pem(cert_pem.as_bytes(), key_pem.as_bytes())?;
    let mut server = Server::new(1024..=65535, Some("dmx9-secret"));
    server.set_tls(acceptor);
    server.set_require_tls(true);
    server.set_admin_token(Some(TOKEN.to_string()));
    server.set_ssh_gateway(SshGatewayConfig {
        port: None,
        host_key_file: host_key,
        authorized_keys_dir: Some(dir.path().to_path_buf()),
        passwords_file: None,
        banner: None,
        window_size: bore_cli::sshgw::SSH_DEFAULT_WINDOW_SIZE,
        advertise_address: None,
        advertise_port: None,
    })?;
    tokio::spawn(server.listen());
    wait_port(CONTROL_PORT, true).await;

    // Plaintext bore is refused, with the message that names the fix.
    let echo = spawn_echo_service().await?;
    let plain = Client::new(
        "localhost",
        echo,
        &format!("127.0.0.1:{CONTROL_PORT}"),
        0,
        Some("dmx9-secret"),
        false,
        Default::default(),
        None,
    )
    .await;
    let error = match plain {
        Ok(_) => anyhow::bail!("a plaintext bore client must be refused"),
        Err(error) => format!("{error:#}"),
    };
    assert!(error.contains("https://"), "unhelpful refusal: {error}");

    // Plaintext HTTP is redirected, and the admin token it carried is not served.
    for path in ["/admin/status/data", "/some/path?q=1"] {
        let stream = TcpStream::connect(("127.0.0.1", CONTROL_PORT)).await?;
        let response = http_get(stream, path, Some(TOKEN)).await?;
        assert!(response.starts_with("HTTP/1.1 308 "), "{path}: {response}");
        assert!(
            response.contains(&format!("Location: https://x:443{path}\r\n")),
            "{path}: {response}"
        );
        assert!(
            !response.contains("\"role\""),
            "admin data leaked in plaintext"
        );
    }

    // TLS bore still works, and so does ssh -R on the same port.
    let echo_tls = spawn_echo_service().await?;
    let tls_client = Client::new(
        "localhost",
        echo_tls,
        &format!("https://127.0.0.1:{CONTROL_PORT}"),
        0,
        Some("dmx9-secret"),
        true,
        Default::default(),
        None,
    )
    .await
    .context("native TLS client (T-SSH-DMX9)")?;
    let tls_port = tls_client.remote_port();
    tokio::spawn(tls_client.listen());
    assert!(roundtrip(tls_port, b"via-tls-9").await?);

    let echo_ssh = spawn_echo_service().await?;
    let ssh_port = free_port().await?;
    let mut ssh_child = Command::new("ssh")
        .args(ssh_args(
            CONTROL_PORT,
            &client_priv,
            &[(ssh_port, echo_ssh)],
            None,
        ))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .context("spawn ssh (T-SSH-DMX9)")?;
    wait_port(ssh_port, true).await;
    assert!(roundtrip(ssh_port, b"via-ssh-9").await?);
    ssh_child.kill().await.ok();
    Ok(())
}

// ---------------------------------------------------------------------------
// T-SSH-DMX10 — pre-authentication eviction on the gateway: a silent peer that
// reached russh is closed (its session task included) when the slot is needed,
// and an authenticated `ssh -R` is never a candidate.
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn t_ssh_dmx10_pre_auth_eviction_closes_silent_sessions_only() -> Result<()> {
    let _g = SERIAL_GUARD.lock().await;
    skip_without_ssh_cli!();
    wait_port(CONTROL_PORT, false).await;

    let dir = tempfile::tempdir()?;
    let host_key = gen_keypair(dir.path(), "host_key").await?;
    let client_priv = gen_keypair(dir.path(), "client").await?;
    write_authorized_keys(dir.path(), &client_priv, None)?;

    let mut server = Server::new(1024..=65535, None);
    server.set_max_pending_connections(1);
    server.set_ssh_gateway(SshGatewayConfig {
        port: None,
        host_key_file: host_key,
        authorized_keys_dir: Some(dir.path().to_path_buf()),
        passwords_file: None,
        banner: None,
        window_size: bore_cli::sshgw::SSH_DEFAULT_WINDOW_SIZE,
        advertise_address: None,
        advertise_port: None,
    })?;
    tokio::spawn(server.listen());
    wait_port(CONTROL_PORT, true).await;

    let echo = spawn_echo_service().await?;
    let public = free_port().await?;
    let mut ssh_child = Command::new("ssh")
        .args(ssh_args(
            CONTROL_PORT,
            &client_priv,
            &[(public, echo)],
            None,
        ))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .context("spawn ssh (T-SSH-DMX10)")?;
    wait_port(public, true).await;

    // Exchange identification strings, then stop: russh now runs this session
    // on its own task, unauthenticated, so eviction has to abort that task.
    let mut silent = TcpStream::connect(("127.0.0.1", CONTROL_PORT)).await?;
    let mut banner = [0u8; 4];
    time::timeout(Duration::from_secs(10), silent.read_exact(&mut banner)).await??;
    assert_eq!(&banner, b"SSH-");
    silent.write_all(b"SSH-2.0-idle_probe\r\n").await?;
    time::sleep(Duration::from_millis(300)).await;

    // The next connection needs the only slot.
    let _newer = TcpStream::connect(("127.0.0.1", CONTROL_PORT)).await?;
    let closed = time::timeout(Duration::from_secs(5), async {
        let mut rest = [0u8; 256];
        while !matches!(silent.read(&mut rest).await, Ok(0) | Err(_)) {}
    })
    .await;
    assert!(closed.is_ok(), "the evicted SSH session is still open");
    assert!(
        roundtrip(public, b"still-here").await?,
        "an authenticated tunnel was evicted"
    );
    ssh_child.kill().await.ok();
    Ok(())
}

// ---------------------------------------------------------------------------
// T-SSH-VH-KEY — a reservation with a `key` needs no key over SSH: its
// `client_id` is compared with the identity the login proved (the key comment),
// so the owner gets it and anybody else does not.
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t_ssh_vh_key_reservation_follows_the_proven_identity() -> Result<()> {
    let _g = SERIAL_GUARD.lock().await;
    skip_without_ssh_cli!();
    wait_port(CONTROL_PORT, false).await;

    let dir = tempfile::tempdir()?;
    let host_key = gen_keypair(dir.path(), "host_key").await?;
    // `gen_keypair` writes the comment `gwtest`: that is the login's identity.
    let client_priv = gen_keypair(dir.path(), "client").await?;
    write_authorized_keys(dir.path(), &client_priv, None)?;

    let http_port = free_port().await?;
    let mut cfg = bore_cli::vhost::parse_config(
        "base_domain: bore.sshtest\nmode: http\nreservations:\n  - client_id: gwtest\n    subdomain: mine\n    key: a-long-enough-reservation-key\n  - client_id: someone-else\n    subdomain: theirs\n    key: a-long-enough-reservation-key\n",
    )?;
    cfg.http_port = http_port;
    let gw_port = start_gateway_server_vhost(host_key, dir.path().to_path_buf(), cfg).await?;

    let svc_port = spawn_http_stub("over-ssh").await?;
    let mut child = Command::new("ssh")
        .args(ssh_args_raw(
            gw_port,
            &client_priv,
            &[
                format!("vhost/theirs:0:127.0.0.1:{svc_port}"),
                format!("vhost/mine:0:127.0.0.1:{svc_port}"),
            ],
            Some("id=someone-else"),
        ))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .context("spawn ssh (T-SSH-VH-KEY)")?;

    wait_admin_data_contains("mine").await?;
    let mine = send_http(http_port, "mine.bore.sshtest", "/").await?;
    assert!(mine.contains("over-ssh"), "the owner was refused: {mine}");
    time::sleep(Duration::from_millis(500)).await;
    let theirs = send_http(http_port, "theirs.bore.sshtest", "/").await?;
    assert!(
        theirs.contains("502"),
        "`id=` claimed someone else's label: {theirs}"
    );
    child.kill().await.ok();
    Ok(())
}
