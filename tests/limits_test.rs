//! `--max-conns-per-tunnel` and `--max-conns-per-ip`: one tunnel, or one visitor
//! address, cannot take the whole of `--max-conns`.

use std::collections::BTreeMap;
use std::time::Duration;

use anyhow::{Context, Result};
use bore_cli::client::{Client, ProviderMeta};
use bore_cli::server::Server;
use bore_cli::vhost::{VhostConfig, VhostModeCfg};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::{self, Instant};

async fn start(mut server: Server, port: u16) -> Result<()> {
    server.set_control_port(port);
    server.set_bind_addr("127.0.0.1".parse()?);
    server.set_bind_tunnels("127.0.0.1".parse()?);
    tokio::spawn(server.listen());
    wait_listening(port).await
}

async fn wait_listening(port: u16) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(30);
    while TcpStream::connect(("127.0.0.1", port)).await.is_err() {
        assert!(Instant::now() < deadline, "nothing listened on {port}");
        time::sleep(Duration::from_millis(10)).await;
    }
    Ok(())
}

/// A keep-alive HTTP backend.
async fn backend() -> Result<u16> {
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

async fn vhost_server(ctrl: u16, http: u16, server: Server) -> Result<()> {
    let mut server = server;
    server.set_vhost(VhostConfig {
        base_domain: "bore.local".to_string(),
        mode: VhostModeCfg::Http,
        http_port: http,
        https_port: 443,
        cert_file: None,
        key_file: None,
        default_headers: BTreeMap::new(),
        default_response_headers: BTreeMap::new(),
        reservations: vec![],
        forwarded_headers: true,
        trusted_proxies: Vec::new(),
    })?;
    start(server, ctrl).await?;
    wait_listening(http).await?;
    let origin = backend().await?;
    for label in ["one", "two"] {
        let client = Client::new_vhost_provider(
            "127.0.0.1",
            origin,
            &format!("127.0.0.1:{ctrl}"),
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

/// Open a visitor, make one request and keep the connection; returns it with
/// the status line it got.
async fn visit(http: u16, label: &str) -> Result<(TcpStream, String)> {
    let mut stream = TcpStream::connect(("127.0.0.1", http)).await?;
    stream
        .write_all(format!("GET / HTTP/1.1\r\nHost: {label}.bore.local\r\n\r\n").as_bytes())
        .await?;
    let mut buf = [0u8; 512];
    let n = time::timeout(Duration::from_secs(10), stream.read(&mut buf)).await??;
    let status = String::from_utf8_lossy(&buf[..n])
        .lines()
        .next()
        .context("no response")?
        .to_string();
    Ok((stream, status))
}

/// Retry until a released slot is taken: the server notices a closed visitor a
/// moment after it closes.
async fn visit_until_ok(http: u16, label: &str) -> Result<TcpStream> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let (stream, status) = visit(http, label).await?;
        if status.contains("200") {
            return Ok(stream);
        }
        assert!(Instant::now() < deadline, "slot never released: {status}");
        time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test]
async fn a_full_vhost_does_not_take_the_others_down() -> Result<()> {
    const CTRL: u16 = 18345;
    const HTTP: u16 = 18346;
    let mut server = Server::new(1024..=65535, None);
    server.set_max_conns_per_tunnel(2);
    vhost_server(CTRL, HTTP, server).await?;

    let (first, a) = visit(HTTP, "one").await?;
    let (_second, b) = visit(HTTP, "one").await?;
    assert!(a.contains("200") && b.contains("200"), "{a} / {b}");
    let (_refused, c) = visit(HTTP, "one").await?;
    assert!(c.contains("503"), "third connection of a full vhost: {c}");
    let (_other, d) = visit(HTTP, "two").await?;
    assert!(d.contains("200"), "the other vhost must still serve: {d}");

    drop(first);
    visit_until_ok(HTTP, "one").await?;
    Ok(())
}

#[tokio::test]
async fn one_address_is_capped_across_vhosts() -> Result<()> {
    const CTRL: u16 = 18347;
    const HTTP: u16 = 18348;
    let mut server = Server::new(1024..=65535, None);
    server.set_max_conns_per_ip(2);
    vhost_server(CTRL, HTTP, server).await?;

    let (first, a) = visit(HTTP, "one").await?;
    let (_second, b) = visit(HTTP, "two").await?;
    assert!(a.contains("200") && b.contains("200"), "{a} / {b}");
    let (_refused, c) = visit(HTTP, "two").await?;
    assert!(c.contains("429"), "third connection of one address: {c}");

    drop(first);
    visit_until_ok(HTTP, "one").await?;
    Ok(())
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

async fn public_tunnel(ctrl: u16) -> Result<u16> {
    let client = Client::new(
        "127.0.0.1",
        echo_service().await?,
        &format!("127.0.0.1:{ctrl}"),
        0,
        None,
        false,
        Default::default(),
        None,
    )
    .await?;
    let port = client.remote_port();
    tokio::spawn(client.listen());
    Ok(port)
}

/// `Some` when a connection to `port` is served (the stream is kept open).
async fn echoes(port: u16) -> Result<Option<TcpStream>> {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).await?;
    let _ = stream.write_all(b"ping").await;
    let mut buf = [0u8; 4];
    match time::timeout(Duration::from_secs(10), stream.read_exact(&mut buf)).await? {
        Ok(_) => Ok(Some(stream)),
        Err(_) => Ok(None),
    }
}

async fn assert_one_at_a_time(port: u16, other: Option<u16>) -> Result<()> {
    let held = echoes(port).await?.context("first connection refused")?;
    assert!(
        echoes(other.unwrap_or(port)).await?.is_none(),
        "the cap was not applied"
    );
    drop(held);
    let deadline = Instant::now() + Duration::from_secs(10);
    while echoes(port).await?.is_none() {
        assert!(Instant::now() < deadline, "slot never released");
        time::sleep(Duration::from_millis(50)).await;
    }
    Ok(())
}

#[tokio::test]
async fn a_public_tunnel_is_capped_by_the_server() -> Result<()> {
    const CTRL: u16 = 18349;
    let mut server = Server::new(1024..=65535, None);
    server.set_max_conns_per_tunnel(1);
    start(server, CTRL).await?;
    assert_one_at_a_time(public_tunnel(CTRL).await?, None).await
}

#[tokio::test]
async fn one_address_is_capped_across_public_tunnels() -> Result<()> {
    const CTRL: u16 = 18350;
    let mut server = Server::new(1024..=65535, None);
    server.set_max_conns_per_ip(1);
    start(server, CTRL).await?;
    let first = public_tunnel(CTRL).await?;
    let second = public_tunnel(CTRL).await?;
    assert_one_at_a_time(first, Some(second)).await
}

/// A visitor that connects and says nothing takes no `--max-conns` slot: a
/// handful of silent sockets on the vhost port used to refuse every tunnel, and
/// a per-address cap could not help because it applies to routed requests.
#[tokio::test]
async fn silent_visitors_do_not_take_max_conns() -> Result<()> {
    const CTRL: u16 = 18354;
    const HTTP: u16 = 18355;
    let mut server = Server::new(1024..=65535, None);
    server.set_max_conns(2);
    vhost_server(CTRL, HTTP, server).await?;

    let mut silent = Vec::new();
    for _ in 0..8 {
        silent.push(TcpStream::connect(("127.0.0.1", HTTP)).await?);
    }
    time::sleep(Duration::from_millis(200)).await;
    let (_one, a) = visit(HTTP, "one").await?;
    let (_two, b) = visit(HTTP, "two").await?;
    assert!(a.contains("200") && b.contains("200"), "{a} / {b}");
    // Routed requests do count, and the refusal is an answer.
    let (_refused, c) = visit(HTTP, "one").await?;
    assert!(
        c.contains("503"),
        "third connection with --max-conns 2: {c}"
    );
    Ok(())
}
