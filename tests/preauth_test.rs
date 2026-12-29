//! Control connections that have not identified themselves are bounded in time
//! and in number, and identified ones are never affected by that bound.

use std::collections::BTreeMap;
use std::time::Duration;

use anyhow::Result;
use bore_cli::client::{Client, ProviderMeta};
use bore_cli::server::Server;
use bore_cli::vhost::{VhostConfig, VhostModeCfg};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::{self, Instant};

const TOKEN: &str = "preauth-test-admin-token-32-characters!";

async fn start(mut server: Server, port: u16) -> Result<()> {
    server.set_control_port(port);
    server.set_bind_addr("127.0.0.1".parse()?);
    server.set_bind_tunnels("127.0.0.1".parse()?);
    tokio::spawn(server.listen());
    let deadline = Instant::now() + Duration::from_secs(30);
    // The probe connection is closed at once, so it holds no slot.
    while TcpStream::connect(("127.0.0.1", port)).await.is_err() {
        assert!(Instant::now() < deadline, "server never listened on {port}");
        time::sleep(Duration::from_millis(10)).await;
    }
    time::sleep(Duration::from_millis(100)).await;
    Ok(())
}

/// Whether the server closed `stream` within `within`.
async fn closed_within(stream: &mut TcpStream, within: Duration) -> bool {
    let deadline = Instant::now() + within;
    let mut buf = [0u8; 256];
    loop {
        match time::timeout_at(deadline, stream.read(&mut buf)).await {
            Ok(Ok(0)) | Ok(Err(_)) => return true,
            Ok(Ok(_)) => continue,
            Err(_) => return false,
        }
    }
}

async fn idle(port: u16) -> Result<TcpStream> {
    let stream = TcpStream::connect(("127.0.0.1", port)).await?;
    // Let the server admit this one before the next is opened: "oldest" is
    // the order of admission.
    time::sleep(Duration::from_millis(100)).await;
    Ok(stream)
}

async fn echo_service() -> Result<u16> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let (mut read, mut write) = stream.split();
                let _ = tokio::io::copy(&mut read, &mut write).await;
            });
        }
    });
    Ok(port)
}

async fn roundtrip(port: u16) -> Result<()> {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).await?;
    stream.write_all(b"ping").await?;
    let mut buf = [0u8; 4];
    time::timeout(Duration::from_secs(10), stream.read_exact(&mut buf)).await??;
    assert_eq!(&buf, b"ping");
    Ok(())
}

/// A peer that completes TCP and then says nothing used to be held for as long
/// as it liked, on both the plain protocol path and the HTTP-detecting one.
#[tokio::test]
async fn a_connection_that_never_opens_a_stream_is_closed() -> Result<()> {
    const PLAIN: u16 = 18331;
    const WITH_HTTP: u16 = 18332;
    start(Server::new(1024..=65535, None), PLAIN).await?;
    let mut server = Server::new(1024..=65535, None);
    server.set_admin_token(Some(TOKEN.to_string()));
    start(server, WITH_HTTP).await?;

    let mut plain = idle(PLAIN).await?;
    let mut with_http = idle(WITH_HTTP).await?;
    let (plain_closed, with_http_closed) = tokio::join!(
        closed_within(&mut plain, Duration::from_secs(25)),
        closed_within(&mut with_http, Duration::from_secs(25)),
    );
    assert!(plain_closed, "silent connection still open (plain path)");
    assert!(with_http_closed, "silent connection still open (HTTP path)");
    Ok(())
}

/// At capacity the OLDEST unidentified connection makes room, so a flood of
/// silent peers cannot lock a legitimate client out, and an authenticated
/// tunnel is never a candidate.
#[tokio::test]
async fn a_full_gate_evicts_the_oldest_unidentified_connection() -> Result<()> {
    const PORT: u16 = 18333;
    let mut server = Server::new(1024..=65535, Some("preauth-secret"));
    server.set_admin_token(Some(TOKEN.to_string()));
    server.set_max_pending_connections(2);
    start(server, PORT).await?;

    let mut oldest = idle(PORT).await?;
    let mut newer = idle(PORT).await?;

    let echo = echo_service().await?;
    let client = Client::new(
        "127.0.0.1",
        echo,
        &format!("127.0.0.1:{PORT}"),
        0,
        Some("preauth-secret"),
        false,
        Default::default(),
        None,
    )
    .await?;
    let public = client.remote_port();
    tokio::spawn(client.listen());

    assert!(
        closed_within(&mut oldest, Duration::from_secs(2)).await,
        "the oldest unidentified connection must be evicted to admit the client"
    );
    assert!(
        !closed_within(&mut newer, Duration::from_millis(500)).await,
        "only as many as needed are evicted"
    );
    roundtrip(public).await?;

    let mut flood = Vec::new();
    for _ in 0..6 {
        flood.push(idle(PORT).await?);
    }
    assert!(closed_within(&mut newer, Duration::from_secs(2)).await);
    // The tunnel's control connection is identified: still serving.
    roundtrip(public).await?;
    Ok(())
}

/// A keep-alive backend: answers every request on the connection.
async fn keepalive_backend() -> Result<u16> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                while let Ok(n) = stream.read(&mut buf).await {
                    if n == 0
                        || stream
                            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                            .await
                            .is_err()
                    {
                        break;
                    }
                }
            });
        }
    });
    Ok(port)
}

async fn get(stream: &mut TcpStream, host: &str) -> Result<String> {
    stream
        .write_all(format!("GET / HTTP/1.1\r\nHost: {host}\r\n\r\n").as_bytes())
        .await?;
    let mut buf = [0u8; 512];
    let n = time::timeout(Duration::from_secs(10), stream.read(&mut buf)).await??;
    Ok(String::from_utf8_lossy(&buf[..n]).into_owned())
}

/// A vhost visitor on the control port is identified by its request head: the
/// long-lived relay it becomes is bounded by `--max-conns`, not by this gate.
#[tokio::test]
async fn a_routed_http_connection_is_not_evictable() -> Result<()> {
    const PORT: u16 = 18334;
    let backend = keepalive_backend().await?;
    let mut server = Server::new(1024..=65535, None);
    server.set_max_pending_connections(1);
    server.set_vhost(VhostConfig {
        base_domain: "bore.local".to_string(),
        mode: VhostModeCfg::Http,
        http_port: PORT,
        https_port: 443,
        cert_file: None,
        key_file: None,
        default_headers: BTreeMap::new(),
        default_response_headers: BTreeMap::new(),
        reservations: vec![],
        forwarded_headers: true,
        trusted_proxies: Vec::new(),
    })?;
    // `set_vhost` comes first: `start` sets the control port it shares.
    start(server, PORT).await?;

    let provider = Client::new_vhost_provider(
        "127.0.0.1",
        backend,
        &format!("127.0.0.1:{PORT}"),
        "gate",
        "client1",
        None,
        false,
        1,
        ProviderMeta::default(),
        None,
    )
    .await?;
    tokio::spawn(provider.listen());
    time::sleep(Duration::from_millis(100)).await;

    let mut visitor = TcpStream::connect(("127.0.0.1", PORT)).await?;
    assert!(get(&mut visitor, "gate.bore.local")
        .await?
        .contains("200 OK"));
    let mut flood = Vec::new();
    for _ in 0..3 {
        flood.push(idle(PORT).await?);
    }
    assert!(
        get(&mut visitor, "gate.bore.local")
            .await?
            .contains("200 OK"),
        "a routed visitor was evicted by the pre-authentication gate"
    );
    Ok(())
}
