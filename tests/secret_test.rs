use std::time::Duration;

use anyhow::Result;
use bore_cli::{
    admin::{AdminRegistry, Role},
    client::{Client, ProviderMeta},
    mux,
    secret::Proxy,
    server::Server,
    shared::{ClientMessage, Delimited, ServerMessage, TunnelOptions, CONTROL_PORT},
};
use lazy_static::lazy_static;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Mutex;
use tokio::time;

/// How long a port wait may take before the harness declares its OWN failure.
/// A silent timeout hands the failure to the next line, where a precondition
/// that never held reads as a product defect (B-A019).
const PORT_WAIT_BUDGET: Duration = Duration::from_secs(30);

#[path = "support/websocket.rs"]
mod websocket;

lazy_static! {
    /// Serializes tests that bind the fixed control port.
    static ref SERIAL_GUARD: Mutex<()> = Mutex::new(());
}

/// Wait until the control port is either accepting or fully released.
async fn wait_for_control_port(listening: bool) {
    let deadline = time::Instant::now() + PORT_WAIT_BUDGET;
    loop {
        if TcpStream::connect(("localhost", CONTROL_PORT))
            .await
            .is_ok()
            == listening
        {
            return;
        }
        assert!(
            time::Instant::now() < deadline,
            "port {CONTROL_PORT} never became {} within {PORT_WAIT_BUDGET:?}",
            if listening { "reachable" } else { "free" },
        );
        time::sleep(Duration::from_millis(10)).await;
    }
}

async fn spawn_server(secret: Option<&str>) {
    wait_for_control_port(false).await;
    tokio::spawn(Server::new(1024..=65535, secret).listen());
    wait_for_control_port(true).await;
}

/// Bind a throwaway local listener; provider registration does not dial it.
async fn local_port() -> Result<(TcpListener, u16)> {
    let listener = TcpListener::bind("localhost:0").await?;
    let port = listener.local_addr()?.port();
    Ok((listener, port))
}

#[tokio::test]
async fn secret_provider_registers() -> Result<()> {
    let _guard = SERIAL_GUARD.lock().await;
    spawn_server(Some("s3cr3t")).await;

    let (_local, port) = local_port().await?;
    let provider = Client::new_secret_provider(
        "localhost",
        port,
        "localhost",
        "svc-a",
        Some("s3cr3t"),
        false,
        false,
        None,
        bore_cli::holepunch::GatherOptions::from_flags(false, false),
        0,
        0, // release timeout
        1024,
        1, // carriers
        ProviderMeta::default(),
        None,
    )
    .await;
    if let Err(err) = provider {
        panic!("provider should register: {err}");
    }

    Ok(())
}

#[tokio::test]
async fn secret_duplicate_id_rejected() -> Result<()> {
    let _guard = SERIAL_GUARD.lock().await;
    spawn_server(Some("s3cr3t")).await;

    let (_local, port) = local_port().await?;
    let first = Client::new_secret_provider(
        "localhost",
        port,
        "localhost",
        "dup",
        Some("s3cr3t"),
        false,
        false,
        None,
        bore_cli::holepunch::GatherOptions::from_flags(false, false),
        0,
        0, // release timeout
        1024,
        1, // carriers
        ProviderMeta::default(),
        None,
    )
    .await?;
    tokio::spawn(first.listen()); // keep the registration alive
    time::sleep(Duration::from_millis(50)).await;

    let second = Client::new_secret_provider(
        "localhost",
        port,
        "localhost",
        "dup",
        Some("s3cr3t"),
        false,
        false,
        None,
        bore_cli::holepunch::GatherOptions::from_flags(false, false),
        0,
        0, // release timeout
        1024,
        1, // carriers
        ProviderMeta::default(),
        None,
    )
    .await;
    assert!(second.is_err(), "duplicate tcp-secret-id must be rejected");

    Ok(())
}

#[tokio::test]
async fn secret_registration_requires_correct_secret() -> Result<()> {
    let _guard = SERIAL_GUARD.lock().await;
    spawn_server(Some("right")).await;

    let (_local, port) = local_port().await?;
    let wrong = Client::new_secret_provider(
        "localhost",
        port,
        "localhost",
        "svc",
        Some("wrong"),
        false,
        false,
        None,
        bore_cli::holepunch::GatherOptions::from_flags(false, false),
        0,
        0, // release timeout
        1024,
        1, // carriers
        ProviderMeta::default(),
        None,
    )
    .await;
    assert!(wrong.is_err(), "wrong secret must be rejected");

    let missing = Client::new_secret_provider(
        "localhost",
        port,
        "localhost",
        "svc2",
        None,
        false,
        false,
        None,
        bore_cli::holepunch::GatherOptions::from_flags(false, false),
        0,
        0, // release timeout
        1024,
        1, // carriers
        ProviderMeta::default(),
        None,
    )
    .await;
    assert!(missing.is_err(), "missing secret must be rejected");

    Ok(())
}

/// Spawn an echoing local service and return the port it listens on.
async fn spawn_echo_service() -> Result<u16> {
    let listener = TcpListener::bind("localhost:0").await?;
    let port = listener.local_addr()?.port();
    tokio::spawn(async move {
        loop {
            let (mut stream, _) = listener.accept().await?;
            tokio::spawn(async move {
                let mut buf = [0u8; 16 * 1024];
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

/// Bring up server + provider (echo) + proxy for id, returning the proxy address.
async fn spawn_secret_tunnel(id: &str, secret: Option<&str>) -> Result<std::net::SocketAddr> {
    spawn_server(secret).await;

    let echo_port = spawn_echo_service().await?;
    let provider = Client::new_secret_provider(
        "localhost",
        echo_port,
        "localhost",
        id,
        secret,
        false,
        false,
        None,
        bore_cli::holepunch::GatherOptions::from_flags(false, false),
        0,
        0, // release timeout
        1024,
        1, // carriers
        ProviderMeta::default(),
        None,
    )
    .await?;
    tokio::spawn(provider.listen());

    let proxy = Proxy::new(
        "localhost",
        "127.0.0.1:0".parse()?,
        id,
        secret,
        false,
        false,
        None,
        bore_cli::holepunch::GatherOptions::from_flags(false, false),
        0,
        0, // release timeout
        1, // carriers
        None,
        false,
    )
    .await?;
    let addr = proxy.local_addr()?;
    tokio::spawn(proxy.listen());

    // Let the provider registration settle before connections arrive.
    time::sleep(Duration::from_millis(50)).await;
    Ok(addr)
}

#[tokio::test]
async fn secret_tunnel_round_trip() -> Result<()> {
    let _guard = SERIAL_GUARD.lock().await;
    let addr = spawn_secret_tunnel("rt", Some("s3cr3t")).await?;

    let mut conn = TcpStream::connect(addr).await?;
    conn.write_all(b"hello secret").await?;
    let mut buf = [0u8; 12];
    conn.read_exact(&mut buf).await?;
    assert_eq!(&buf, b"hello secret");

    Ok(())
}

#[tokio::test]
async fn secret_tunnel_websocket_relay_round_trip() -> Result<()> {
    let _guard = SERIAL_GUARD.lock().await;
    spawn_server(Some("ws-secret")).await;

    let ws_port = websocket::spawn_websocket_echo_service(None).await?;
    let provider = Client::new_secret_provider(
        "localhost",
        ws_port,
        "localhost",
        "ws-relay",
        Some("ws-secret"),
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

    let proxy = Proxy::new(
        "localhost",
        "127.0.0.1:0".parse()?,
        "ws-relay",
        Some("ws-secret"),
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

    let mut conn = TcpStream::connect(addr).await?;
    websocket::assert_websocket_round_trip(&mut conn, "secret-relay.local", "/chat").await?;
    Ok(())
}

#[cfg(feature = "udp")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn secret_tunnel_websocket_direct_udp_round_trip() -> Result<()> {
    let _guard = SERIAL_GUARD.lock().await;
    wait_for_control_port(false).await;
    let mut server = Server::new(1024..=65535, Some("ws-udp-secret"));
    server.set_udp(true);
    tokio::spawn(server.listen());
    wait_for_control_port(true).await;

    let ws_port = websocket::spawn_websocket_echo_service(None).await?;
    let provider = Client::new_secret_provider(
        "localhost",
        ws_port,
        "localhost",
        "ws-direct",
        Some("ws-udp-secret"),
        false,
        true,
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
    time::sleep(Duration::from_millis(200)).await;

    let mut proxy = Proxy::new(
        "localhost",
        "127.0.0.1:0".parse()?,
        "ws-direct",
        Some("ws-udp-secret"),
        false,
        true,
        None,
        bore_cli::holepunch::GatherOptions::from_flags(false, false),
        0,
        0,
        1,
        None,
        false,
    )
    .await?;
    proxy.settle_initial().await?;
    assert!(
        proxy.is_direct(),
        "expected the secret websocket test to negotiate direct UDP"
    );
    let addr = proxy.local_addr()?;
    tokio::spawn(proxy.listen());
    time::sleep(Duration::from_millis(100)).await;

    let mut conn = TcpStream::connect(addr).await?;
    websocket::assert_websocket_round_trip(&mut conn, "secret-direct.local", "/chat").await?;
    Ok(())
}

#[tokio::test]
async fn secret_tunnel_large_payload() -> Result<()> {
    // Exercise the double-hop relay (consumer -> server -> provider) with a
    // payload larger than the proxy buffers, asserting byte-exact transfer.
    let _guard = SERIAL_GUARD.lock().await;
    let addr = spawn_secret_tunnel("big", None).await?;

    const LEN: usize = 1 << 20; // 1 MiB
    let payload: Vec<u8> = (0..LEN).map(|i| (i % 251) as u8).collect();

    let mut conn = TcpStream::connect(addr).await?;
    let (mut rd, mut wr) = conn.split();
    let mut received = vec![0u8; LEN];
    let expected = payload.clone();
    let writer = async {
        wr.write_all(&payload).await?;
        wr.shutdown().await?;
        anyhow::Ok(())
    };
    let reader = async {
        rd.read_exact(&mut received).await?;
        anyhow::Ok(())
    };
    tokio::try_join!(writer, reader)?;
    assert_eq!(received, expected);

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn secret_multiple_consumers_concurrent() -> Result<()> {
    // One provider must serve many simultaneous `bore proxy` consumers on the same
    // id. Each consumer is its own server-side `serve_consumer`; the server relays
    // every consumer's substreams to the *one* shared provider connection over
    // yamux. Distinct per-consumer payloads assert there is no cross-talk.
    let _guard = SERIAL_GUARD.lock().await;
    spawn_server(Some("s3cr3t")).await;

    let echo_port = spawn_echo_service().await?;
    let provider = Client::new_secret_provider(
        "localhost",
        echo_port,
        "localhost",
        "multi",
        Some("s3cr3t"),
        false,
        false,
        None,
        bore_cli::holepunch::GatherOptions::from_flags(false, false),
        0,
        0, // release timeout
        1024,
        1, // carriers
        ProviderMeta::default(),
        None,
    )
    .await?;
    tokio::spawn(provider.listen());

    // Bring up three independent consumers on the same id.
    let mut addrs = Vec::new();
    for _ in 0..3 {
        let proxy = Proxy::new(
            "localhost",
            "127.0.0.1:0".parse()?,
            "multi",
            Some("s3cr3t"),
            false,
            false,
            None,
            bore_cli::holepunch::GatherOptions::from_flags(false, false),
            0,
            0, // release timeout
            1, // carriers
            None,
            false,
        )
        .await?;
        addrs.push(proxy.local_addr()?);
        tokio::spawn(proxy.listen());
    }
    time::sleep(Duration::from_millis(100)).await;

    // Drive all three concurrently with a large, distinct payload each; every
    // consumer must get exactly its own bytes back.
    let mut tasks = Vec::new();
    for (i, addr) in addrs.into_iter().enumerate() {
        tasks.push(tokio::spawn(async move {
            const LEN: usize = 256 * 1024;
            let payload: Vec<u8> = (0..LEN).map(|j| (j.wrapping_add(i) % 251) as u8).collect();
            let mut conn = TcpStream::connect(addr).await?;
            let (mut rd, mut wr) = conn.split();
            let mut received = vec![0u8; LEN];
            let expected = payload.clone();
            let writer = async {
                wr.write_all(&payload).await?;
                wr.shutdown().await?;
                anyhow::Ok(())
            };
            let reader = async {
                rd.read_exact(&mut received).await?;
                anyhow::Ok(())
            };
            tokio::try_join!(writer, reader)?;
            anyhow::ensure!(received == expected, "consumer {i} got mismatched bytes");
            anyhow::Ok(())
        }));
    }
    for t in tasks {
        t.await??;
    }

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn secret_single_consumer_many_connections() -> Result<()> {
    // A single consumer opening many simultaneous connections must have each one
    // served independently (per-connection substream over the consumer's mux).
    let _guard = SERIAL_GUARD.lock().await;
    let addr = spawn_secret_tunnel("fanout", Some("s3cr3t")).await?;

    let mut tasks = Vec::new();
    for i in 0..16u8 {
        tasks.push(tokio::spawn(async move {
            let mut conn = TcpStream::connect(addr).await?;
            let msg = [i; 32];
            conn.write_all(&msg).await?;
            let mut buf = [0u8; 32];
            time::timeout(Duration::from_secs(5), conn.read_exact(&mut buf)).await??;
            anyhow::ensure!(buf == msg, "connection {i} got mismatched bytes");
            anyhow::Ok(())
        }));
    }
    for t in tasks {
        t.await??;
    }

    Ok(())
}

#[tokio::test]
async fn secret_proxy_without_provider_closes() -> Result<()> {
    // A consumer connecting for an unregistered id must have its connection
    // closed (no provider to relay to), not hang.
    let _guard = SERIAL_GUARD.lock().await;
    spawn_server(Some("s3cr3t")).await;

    let proxy = Proxy::new(
        "localhost",
        "127.0.0.1:0".parse()?,
        "ghost",
        Some("s3cr3t"),
        false,
        false,
        None,
        bore_cli::holepunch::GatherOptions::from_flags(false, false),
        0,
        0, // release timeout
        1, // carriers
        None,
        false,
    )
    .await?;
    let addr = proxy.local_addr()?;
    tokio::spawn(proxy.listen());

    let mut conn = TcpStream::connect(addr).await?;
    conn.write_all(b"anyone there?").await?;
    let mut buf = [0u8; 8];
    let n = time::timeout(Duration::from_secs(3), conn.read(&mut buf)).await??;
    assert_eq!(
        n, 0,
        "connection should be closed when no provider is registered"
    );

    Ok(())
}

#[tokio::test]
async fn secret_proxy_requires_correct_secret() -> Result<()> {
    let _guard = SERIAL_GUARD.lock().await;
    spawn_server(Some("right")).await;

    let bad = Proxy::new(
        "localhost",
        "127.0.0.1:0".parse()?,
        "svc",
        Some("wrong"),
        false,
        false,
        None,
        bore_cli::holepunch::GatherOptions::from_flags(false, false),
        0,
        0, // release timeout
        1, // carriers
        None,
        false,
    )
    .await;
    assert!(bad.is_err(), "proxy with wrong secret must be rejected");

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn admin_registry_reflects_connections() -> Result<()> {
    // The in-memory admin registry must reflect live connections: a public
    // tunnel, a secret provider (with notes + a basic-auth flag), and a secret
    // consumer (with notes) all appear with the right fields, and an entry
    // disappears when its connection ends.
    let _guard = SERIAL_GUARD.lock().await;
    wait_for_control_port(false).await;
    let server = Server::new(1024..=65535, None);
    let admin = server.admin_registry();
    tokio::spawn(server.listen());
    wait_for_control_port(true).await;

    let echo = spawn_echo_service().await?;

    // Public tunnel with basic-auth + notes.
    let pub_client = Client::new(
        "localhost",
        echo,
        "localhost",
        0,
        None,
        false,
        TunnelOptions {
            https: false,
            force_https: false,
            basic_auth: Some("a:b".into()),
            notes: Some("pub note".into()),
            ..Default::default()
        },
        None,
    )
    .await?;
    let pub_port = pub_client.remote_port();
    tokio::spawn(pub_client.listen());

    // Secret provider with notes + basic-auth flag.
    let provider = Client::new_secret_provider(
        "localhost",
        echo,
        "localhost",
        "admined",
        None,
        false,
        false,
        None,
        bore_cli::holepunch::GatherOptions::from_flags(false, false),
        0,
        0, // release timeout
        1024,
        1, // carriers
        ProviderMeta {
            notes: Some("prov note".into()),
            basic_auth: Some("u:p".into()),
            auto_reconnect: false,
            https_policy: None,
            backend_tls: false,
            backend_tls_sni: None,
            ..Default::default()
        },
        None,
    )
    .await?;
    tokio::spawn(provider.listen());

    // Secret consumer with notes.
    let proxy = Proxy::new(
        "localhost",
        "127.0.0.1:0".parse()?,
        "admined",
        None,
        false,
        false,
        None,
        bore_cli::holepunch::GatherOptions::from_flags(false, false),
        0,
        0, // release timeout
        1, // carriers
        Some("cons note".into()),
        false,
    )
    .await?;
    let consumer = tokio::spawn(proxy.listen());

    time::sleep(Duration::from_millis(200)).await;
    let snap = admin.snapshot();

    let public = snap
        .iter()
        .find(|e| e.role == Role::Public)
        .expect("public entry");
    assert_eq!(public.public_port, Some(pub_port));
    assert_eq!(public.notes.as_deref(), Some("pub note"));
    assert!(public.basic_auth, "public basic_auth flag must be set");

    let prov = snap
        .iter()
        .find(|e| e.role == Role::SecretProvider)
        .expect("provider entry");
    assert_eq!(prov.secret_id.as_deref(), Some("admined"));
    assert_eq!(prov.notes.as_deref(), Some("prov note"));
    assert!(prov.basic_auth, "provider basic_auth flag must be set");

    let cons = snap
        .iter()
        .find(|e| e.role == Role::SecretConsumer)
        .expect("consumer entry");
    assert_eq!(cons.secret_id.as_deref(), Some("admined"));
    assert_eq!(cons.notes.as_deref(), Some("cons note"));

    // Drop the consumer; its entry must disappear from the registry.
    consumer.abort();
    time::sleep(Duration::from_millis(300)).await;
    assert!(
        admin
            .snapshot()
            .iter()
            .all(|e| e.role != Role::SecretConsumer),
        "consumer entry must be removed after disconnect"
    );

    Ok(())
}

// ---- Liveness reaper (zombie secret entries) regression tests ----

/// A bare `ConnectSecret` with all display fields defaulted — mirrors an old /
/// minimal consumer (exactly the bare zombie rows seen in the field).
fn connect_secret(id: &str) -> ClientMessage {
    ClientMessage::ConnectSecret {
        ctrl_heartbeat_ms: 0,
        client_version: String::new(),
        id: id.into(),
        notes: None,
        carriers: 0,
        auto_reconnect: false,
        udp: false,
        local_proxy_port: 0,
        nat_udp_preferred_port: 0,
        nat_udp_release_timeout: 0,
        stun_server: None,
        upnp: false,
        try_port_prediction: false,
        carrier: false,
    }
}

/// Count live admin entries of a given role; poll up to `max_ms` for `want`.
async fn wait_role(admin: &AdminRegistry, role: Role, want: usize, max_ms: u64) -> usize {
    let count = |a: &AdminRegistry| a.snapshot().iter().filter(|e| e.role == role).count();
    for _ in 0..(max_ms / 20).max(1) {
        if count(admin) == want {
            return want;
        }
        time::sleep(Duration::from_millis(20)).await;
    }
    count(admin)
}

/// Open a raw control substream to the server (no auth server), bypassing the
/// real client so the test fully controls whether heartbeats are sent.
async fn raw_control() -> Result<(mux::Opener, Delimited<mux::Stream>)> {
    let tcp = TcpStream::connect(("localhost", CONTROL_PORT)).await?;
    let (opener, _acc) = mux::client(tcp);
    let stream = opener.open().await?;
    Ok((opener, Delimited::new(stream)))
}

/// T-REAP-C1: a secret consumer whose control substream wedges (registers, then
/// goes silent — never sends `ClientMessage::Heartbeat`) must be reaped, so its
/// admin entry cannot survive as a zombie. This is the core data-integrity fix.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn secret_consumer_reaped_when_control_wedges() -> Result<()> {
    let _guard = SERIAL_GUARD.lock().await;
    wait_for_control_port(false).await;
    let server = Server::new(1024..=65535, None).secret_ctrl_timeout(Duration::from_millis(700));
    let admin = server.admin_registry();
    tokio::spawn(server.listen());
    wait_for_control_port(true).await;

    // Hold opener + control so the TCP stays UP (wedged, not closed).
    let (_opener, mut control) = raw_control().await?;
    control.send(connect_secret("svc-reap")).await?;
    assert!(
        matches!(
            control.recv::<ServerMessage>().await?,
            Some(ServerMessage::Ok)
        ),
        "server acks the consumer registration"
    );
    assert_eq!(
        wait_role(&admin, Role::SecretConsumer, 1, 1500).await,
        1,
        "consumer entry must register"
    );

    // Go silent. The reaper must remove the entry past ctrl_timeout (700ms).
    assert_eq!(
        wait_role(&admin, Role::SecretConsumer, 0, 4000).await,
        0,
        "a wedged/silent consumer must be reaped — no zombie entry"
    );
    Ok(())
}

/// T-REAP-C2: a consumer that keeps sending heartbeats is NEVER reaped (no
/// false-positive reaping of a healthy idle tunnel).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn secret_consumer_survives_with_heartbeats() -> Result<()> {
    let _guard = SERIAL_GUARD.lock().await;
    wait_for_control_port(false).await;
    let server = Server::new(1024..=65535, None).secret_ctrl_timeout(Duration::from_millis(600));
    let admin = server.admin_registry();
    tokio::spawn(server.listen());
    wait_for_control_port(true).await;

    let (_opener, mut control) = raw_control().await?;
    control.send(connect_secret("svc-live")).await?;
    assert!(matches!(
        control.recv::<ServerMessage>().await?,
        Some(ServerMessage::Ok)
    ));
    assert_eq!(wait_role(&admin, Role::SecretConsumer, 1, 1500).await, 1);

    // Beat every 100ms (≪ 600ms timeout) for ~2s; the entry must stay alive the
    // whole time — well past several reaper windows.
    let beater = tokio::spawn(async move {
        for _ in 0..20 {
            if control.send(ClientMessage::Heartbeat).await.is_err() {
                break;
            }
            time::sleep(Duration::from_millis(100)).await;
        }
        // Keep the connection open after beating stops only briefly.
        control
    });
    time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(
        admin
            .snapshot()
            .iter()
            .filter(|e| e.role == Role::SecretConsumer)
            .count(),
        1,
        "a heartbeating consumer must NOT be reaped"
    );
    let _ = beater.await;
    Ok(())
}

/// T-REAP-P1: the same reaper guards secret PROVIDERS — a silent provider
/// (registers via HelloSecret, then wedges) must be reaped too.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn secret_provider_reaped_when_control_wedges() -> Result<()> {
    let _guard = SERIAL_GUARD.lock().await;
    wait_for_control_port(false).await;
    let server = Server::new(1024..=65535, None).secret_ctrl_timeout(Duration::from_millis(700));
    let admin = server.admin_registry();
    tokio::spawn(server.listen());
    wait_for_control_port(true).await;

    let (_opener, mut control) = raw_control().await?;
    control
        .send(ClientMessage::HelloSecret {
            quic_cert: None,
            ctrl_heartbeat_ms: 0,
            client_version: String::new(),
            id: "svc-prov-reap".into(),
            notes: None,
            basic_auth: false,
            carriers: 1,
            udp: false,
            auto_reconnect: false,
            webserver_log: false,
            nat_udp_preferred_port: 0,
            nat_udp_release_timeout: 0,
            stun_server: None,
            upnp: false,
            try_port_prediction: false,
            max_conns: 0,
            local_host: None,
            local_port: 0,
        })
        .await?;
    assert!(matches!(
        control.recv::<ServerMessage>().await?,
        Some(ServerMessage::Ok)
    ));
    assert_eq!(
        wait_role(&admin, Role::SecretProvider, 1, 1500).await,
        1,
        "provider entry must register"
    );

    assert_eq!(
        wait_role(&admin, Role::SecretProvider, 0, 4000).await,
        0,
        "a wedged/silent provider must be reaped — no zombie entry"
    );
    Ok(())
}

/// Open `n` concurrent connections through `addr`, echo 32 bytes on each, and
/// verify the round-trip — exercises the consumer's carrier pool.
async fn drive_echo(addr: std::net::SocketAddr, n: u8) -> Result<()> {
    let mut tasks = Vec::new();
    for i in 0..n {
        tasks.push(tokio::spawn(async move {
            let mut conn = TcpStream::connect(addr).await?;
            let msg = [i; 32];
            conn.write_all(&msg).await?;
            let mut buf = [0u8; 32];
            time::timeout(Duration::from_secs(5), conn.read_exact(&mut buf)).await??;
            anyhow::ensure!(buf == msg, "connection {i} echoed mismatched bytes");
            anyhow::Ok(())
        }));
    }
    for t in tasks {
        t.await??;
    }
    Ok(())
}

/// T-CARRIER1 (BUG-S1): a single secret consumer with `--carriers 4` on the RELAY
/// path must register EXACTLY ONE admin entry — the 3 extra relay carriers must NOT
/// each create a spurious row — and the count must stay 1 over time (no transient
/// spurious rows). Carrier liveness/no-reap is covered separately by T-CARRIER2.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn secret_consumer_carriers_make_one_admin_entry() -> Result<()> {
    let _guard = SERIAL_GUARD.lock().await;
    wait_for_control_port(false).await;
    let server = Server::new(1024..=65535, None);
    let admin = server.admin_registry();
    tokio::spawn(server.listen());
    wait_for_control_port(true).await;

    let echo_port = spawn_echo_service().await?;
    let provider = Client::new_secret_provider(
        "localhost",
        echo_port,
        "localhost",
        "carr",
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
    assert_eq!(wait_role(&admin, Role::SecretProvider, 1, 1500).await, 1);

    // Consumer with 4 relay carriers (udp = false ⇒ the relay path opens 3 extra).
    let proxy = Proxy::new(
        "localhost",
        "127.0.0.1:0".parse()?,
        "carr",
        None,
        false,
        false,
        None,
        bore_cli::holepunch::GatherOptions::from_flags(false, false),
        0,
        0,
        4, // carriers
        Some("carrier-test".into()),
        false,
    )
    .await?;
    let addr = proxy.local_addr()?;
    tokio::spawn(proxy.listen());

    // Exactly ONE consumer entry despite 4 carriers (BUG-S1).
    assert_eq!(
        wait_role(&admin, Role::SecretConsumer, 1, 1500).await,
        1,
        "4 relay carriers must collapse to ONE admin entry (no spurious carrier rows)"
    );
    assert_eq!(
        admin
            .snapshot()
            .iter()
            .filter(|e| e.role == Role::SecretConsumer)
            .count(),
        1,
        "no spurious carrier rows may appear at all"
    );

    // Relay works across the carrier pool.
    drive_echo(addr, 8).await?;

    // The count must stay at exactly 1 over time — no carrier ever produces a
    // transient spurious row — and relay keeps working.
    time::sleep(Duration::from_millis(500)).await;
    assert_eq!(
        admin
            .snapshot()
            .iter()
            .filter(|e| e.role == Role::SecretConsumer)
            .count(),
        1,
        "consumer entry count must stay 1 (no spurious carrier rows over time)"
    );
    drive_echo(addr, 8).await?;
    Ok(())
}

/// A carrier `ConnectSecret` (`carrier: true`): an extra relay carrier of a
/// consumer, which must create no admin entry and never be reaped.
fn connect_secret_carrier(id: &str) -> ClientMessage {
    ClientMessage::ConnectSecret {
        ctrl_heartbeat_ms: 0,
        client_version: String::new(),
        id: id.into(),
        notes: None,
        carriers: 0,
        auto_reconnect: false,
        udp: false,
        local_proxy_port: 0,
        nat_udp_preferred_port: 0,
        nat_udp_release_timeout: 0,
        stun_server: None,
        upnp: false,
        try_port_prediction: false,
        carrier: true,
    }
}

/// T-CARRIER2 (BUG-S2): a consumer CARRIER sends no heartbeats by design, so it
/// must NOT be reaped by the consumer control reaper (its liveness is owned by the
/// consumer's main control connection). A buggy build that routed carriers through
/// the reaper would close the carrier connection after `ctrl_timeout`; here the
/// server must instead keep heartbeating it and never close it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn secret_consumer_carrier_not_reaped() -> Result<()> {
    let _guard = SERIAL_GUARD.lock().await;
    wait_for_control_port(false).await;
    // Short reaper window so a buggy build would reap quickly; the carrier must
    // survive it (a primary consumer with this timeout WOULD be reaped — that is
    // the inverse case in `secret_consumer_reaped_when_control_wedges`).
    let server = Server::new(1024..=65535, None).secret_ctrl_timeout(Duration::from_millis(400));
    tokio::spawn(server.listen());
    wait_for_control_port(true).await;

    let (_opener, mut control) = raw_control().await?;
    control.send(connect_secret_carrier("svc-carrier")).await?;
    assert!(matches!(
        control.recv::<ServerMessage>().await?,
        Some(ServerMessage::Ok)
    ));

    // Stay silent well past ctrl_timeout (400ms). The server must keep the carrier
    // connection alive (heartbeating it) and never reap it: we keep receiving
    // ServerMessage::Heartbeat and never observe a clean close (None).
    let mut beats = 0;
    let deadline = time::Instant::now() + Duration::from_millis(1600);
    while time::Instant::now() < deadline {
        match time::timeout(Duration::from_millis(700), control.recv::<ServerMessage>()).await {
            Ok(Ok(Some(ServerMessage::Heartbeat))) => beats += 1,
            Ok(Ok(Some(_))) => {}
            Ok(Ok(None)) => {
                panic!("carrier connection was reaped/closed — carriers must not be reaped")
            }
            Ok(Err(e)) => return Err(e),
            Err(_) => {} // no frame this window; keep waiting
        }
    }
    assert!(
        beats >= 1,
        "server must keep heartbeating the carrier connection (got {beats} beats)"
    );
    Ok(())
}

/// The consumer dials the provider, so the server hands it the certificate
/// fingerprint the provider registered with.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn secret_consumer_is_given_the_providers_certificate() -> Result<()> {
    let _guard = SERIAL_GUARD.lock().await;
    wait_for_control_port(false).await;
    tokio::spawn(Server::new(1024..=65535, None).listen());
    wait_for_control_port(true).await;

    let offer = |addr: &str| {
        ClientMessage::UdpCandidateOffer(bore_cli::shared::UdpCandidateOffer {
            candidates: vec![addr.parse().unwrap()],
            ..Default::default()
        })
    };
    let (_provider_opener, mut provider) = raw_control().await?;
    provider
        .send(ClientMessage::HelloSecret {
            quic_cert: Some("EF".repeat(32)),
            ctrl_heartbeat_ms: 0,
            client_version: String::new(),
            id: "svc-cert".into(),
            notes: None,
            basic_auth: false,
            carriers: 0,
            udp: true,
            auto_reconnect: false,
            webserver_log: false,
            nat_udp_preferred_port: 0,
            nat_udp_release_timeout: 0,
            stun_server: None,
            upnp: false,
            try_port_prediction: false,
            max_conns: 0,
            local_host: None,
            local_port: 0,
        })
        .await?;
    provider.send(offer("203.0.113.1:1000")).await?;
    time::sleep(Duration::from_millis(100)).await;

    let (_consumer_opener, mut consumer) = raw_control().await?;
    consumer.send(connect_secret("svc-cert")).await?;
    consumer.send(offer("203.0.113.2:2000")).await?;
    let cert = time::timeout(Duration::from_secs(5), async {
        loop {
            match consumer.recv::<ServerMessage>().await? {
                Some(ServerMessage::UdpPunch { peer_cert, .. }) => {
                    return anyhow::Ok(peer_cert);
                }
                Some(_) => continue,
                None => anyhow::bail!("control closed before UdpPunch"),
            }
        }
    })
    .await??;
    assert_eq!(cert, Some("ef".repeat(32)));
    Ok(())
}
