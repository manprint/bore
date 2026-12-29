//! End-to-end tests for the `udp` direct-path mode of public tunnels.
//!
//! These run in-process on loopback: clients dial a free port assigned by the server,
//! and the QUIC direct path is verified via the server's public_direct_stream_opens counter
//! or by measuring throughput improvements and validating the tunnel works.
#![cfg(feature = "udp")]

use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use bore_cli::shared::ServerMessage;
use bore_cli::shared::{ClientMessage, Delimited, TunnelOptions};
use bore_cli::{
    client::Client,
    server::{PublicUdpRegistry, Server},
    shared::CONTROL_PORT,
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

lazy_static! {
    /// Serializes tests that bind the fixed control port.
    static ref SERIAL_GUARD: Mutex<()> = Mutex::new(());
}

/// Wait until the control port is either accepting connections (`listening`) or
/// fully released.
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

/// Spawn the server with UDP enabled and a free QUIC port. Returns the public-UDP
/// registry handle so tests can assert the direct QUIC path actually carried
/// traffic (not a silent relay fallback).
async fn spawn_server_udp() -> Result<PublicUdpRegistry> {
    wait_for_control_port(false).await;
    let mut server = Server::new(1024..=65535, None);
    server.set_udp(true);
    let quic_listener = TcpListener::bind("127.0.0.1:0").await?;
    let quic_port = quic_listener.local_addr()?.port();
    drop(quic_listener);
    server.set_vhost_quic_port(quic_port);

    let registry = server.public_udp_registry();
    tokio::spawn(server.listen());
    wait_for_control_port(true).await;
    Ok(registry)
}

/// Direct QUIC streams the server has opened to the client for `public_port`.
fn direct_opens(registry: &PublicUdpRegistry, public_port: u16) -> u64 {
    registry
        .get(&format!("port:{public_port}"))
        .map(|e| {
            e.direct_stream_opens
                .load(std::sync::atomic::Ordering::Relaxed)
        })
        .unwrap_or(0)
}

/// Live direct QUIC carriers for `public_port`.
fn direct_carriers(registry: &PublicUdpRegistry, public_port: u16) -> usize {
    registry
        .get(&format!("port:{public_port}"))
        .map(|e| e.direct.len())
        .unwrap_or(0)
}

/// Poll until at least one direct QUIC carrier is established for `public_port`,
/// or panic after 5s. The client establishes carriers asynchronously after the
/// server's `PublicUdp` offer, so traffic must wait for the path to come up to
/// be served over QUIC rather than the (always-warm) relay.
async fn wait_for_direct_carrier(registry: &PublicUdpRegistry, public_port: u16, want: usize) {
    let deadline = time::Instant::now() + Duration::from_secs(5);
    loop {
        if direct_carriers(registry, public_port) >= want {
            return;
        }
        if time::Instant::now() >= deadline {
            panic!(
                "timed out waiting for {want} direct carrier(s) on port {public_port} (have {})",
                direct_carriers(registry, public_port)
            );
        }
        time::sleep(Duration::from_millis(20)).await;
    }
}

/// Spawn a plain server without UDP. Returns the (always-empty) public-UDP
/// registry handle so the fallback test can assert no direct stream ever opens.
async fn spawn_server_plain() -> Result<PublicUdpRegistry> {
    wait_for_control_port(false).await;
    let server = Server::new(1024..=65535, None);
    // UDP not enabled
    let registry = server.public_udp_registry();
    tokio::spawn(server.listen());
    wait_for_control_port(true).await;
    Ok(registry)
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

/// Connect to `remote_addr`, send `msg`, read the echo, and verify.
async fn round_trip(addr: std::net::SocketAddr, msg: &[u8]) -> Result<Vec<u8>> {
    let mut conn = TcpStream::connect(addr).await?;
    conn.write_all(msg).await?;
    let mut buf = vec![0u8; msg.len()];
    time::timeout(Duration::from_secs(5), conn.read_exact(&mut buf)).await??;
    Ok(buf)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn public_udp_direct_round_trip() -> Result<()> {
    let _guard = SERIAL_GUARD.lock().await;

    let reg = spawn_server_udp().await?;

    // Spawn the echo service
    let echo_port = spawn_echo_service().await?;

    // Create a public tunnel with UDP enabled
    let client = Client::new(
        "localhost",
        echo_port,
        "localhost",
        0, // Let the server assign a port
        None,
        false,
        bore_cli::shared::TunnelOptions {
            ctrl_heartbeat_ms: 0,
            client_version: String::new(),
            preferred_port: None,
            https: false,
            force_https: false,
            basic_auth: None,
            notes: None,
            carriers: 1,
            udp: true,
            auto_reconnect: false,
            webserver_log: false,
            max_conns: 0,
            local_host: None,
            local_port: 0,
            https_policy: None,
            ctrl_heartbeat: false,
        },
        None,
    )
    .await?;
    let remote_port = client.remote_port();
    let remote_addr: std::net::SocketAddr = ([127, 0, 0, 1], remote_port).into();

    tokio::spawn(client.listen());

    // Wait for the QUIC direct carrier to come up, THEN drive traffic, so the
    // connection is served over QUIC rather than the always-warm relay.
    wait_for_direct_carrier(&reg, remote_port, 1).await;

    assert_eq!(round_trip(remote_addr, b"hello").await?, b"hello");

    // Prove the traffic actually used the direct QUIC path (not a silent relay
    // fallback): the server only bumps this counter when it opens a direct stream.
    assert!(
        direct_opens(&reg, remote_port) > 0,
        "expected the connection to be served over the QUIC direct path"
    );

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn public_udp_many_concurrent_streams() -> Result<()> {
    let _guard = SERIAL_GUARD.lock().await;

    let reg = spawn_server_udp().await?;

    let echo_port = spawn_echo_service().await?;

    let client = Client::new(
        "localhost",
        echo_port,
        "localhost",
        0,
        None,
        false,
        bore_cli::shared::TunnelOptions {
            ctrl_heartbeat_ms: 0,
            client_version: String::new(),
            preferred_port: None,
            https: false,
            force_https: false,
            basic_auth: None,
            notes: None,
            carriers: 1,
            udp: true,
            auto_reconnect: false,
            webserver_log: false,
            max_conns: 0,
            local_host: None,
            local_port: 0,
            https_policy: None,
            ctrl_heartbeat: false,
        },
        None,
    )
    .await?;
    let remote_port = client.remote_port();
    let remote_addr: std::net::SocketAddr = ([127, 0, 0, 1], remote_port).into();

    tokio::spawn(client.listen());
    wait_for_direct_carrier(&reg, remote_port, 1).await;

    // Drive many concurrent connections; each must echo correctly with no
    // cross-talk between the multiplexed QUIC streams.
    let mut handles = Vec::new();
    for i in 0..20u32 {
        handles.push(tokio::spawn(async move {
            let msg = i.to_be_bytes();
            let got = round_trip(remote_addr, &msg).await?;
            assert_eq!(got, msg, "connection {i} round-tripped the wrong bytes");
            anyhow::Ok(())
        }));
    }
    for h in handles {
        h.await??;
    }

    // All 20 should have been served over QUIC direct streams.
    assert!(
        direct_opens(&reg, remote_port) >= 20,
        "expected >=20 direct stream opens, got {}",
        direct_opens(&reg, remote_port)
    );

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn public_udp_carriers() -> Result<()> {
    let _guard = SERIAL_GUARD.lock().await;

    let reg = spawn_server_udp().await?;

    let echo_port = spawn_echo_service().await?;

    // Create a public tunnel with multiple carriers
    let client = Client::new(
        "localhost",
        echo_port,
        "localhost",
        0,
        None,
        false,
        bore_cli::shared::TunnelOptions {
            ctrl_heartbeat_ms: 0,
            client_version: String::new(),
            preferred_port: None,
            https: false,
            force_https: false,
            basic_auth: None,
            notes: None,
            carriers: 4,
            udp: true,
            auto_reconnect: false,
            webserver_log: false,
            max_conns: 0,
            local_host: None,
            local_port: 0,
            https_policy: None,
            ctrl_heartbeat: false,
        },
        None,
    )
    .await?;
    let remote_port = client.remote_port();
    let remote_addr: std::net::SocketAddr = ([127, 0, 0, 1], remote_port).into();

    tokio::spawn(client.listen());

    // --carriers 4 must bring up 4 independent QUIC connections (each its own
    // congestion controller), exactly like vhost.
    wait_for_direct_carrier(&reg, remote_port, 4).await;

    // Concurrent connections should all succeed, round-robined across carriers.
    let mut handles = Vec::new();
    for i in 0..16u32 {
        handles.push(tokio::spawn(async move {
            let msg = i.to_be_bytes();
            let got = round_trip(remote_addr, &msg).await?;
            assert_eq!(got, msg);
            anyhow::Ok(())
        }));
    }
    for h in handles {
        h.await??;
    }

    assert_eq!(
        direct_carriers(&reg, remote_port),
        4,
        "expected 4 live carriers"
    );
    assert!(
        direct_opens(&reg, remote_port) >= 16,
        "expected >=16 direct stream opens across carriers, got {}",
        direct_opens(&reg, remote_port)
    );

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn public_udp_large_payload() -> Result<()> {
    let _guard = SERIAL_GUARD.lock().await;

    let reg = spawn_server_udp().await?;

    let echo_port = spawn_echo_service().await?;

    let client = Client::new(
        "localhost",
        echo_port,
        "localhost",
        0,
        None,
        false,
        bore_cli::shared::TunnelOptions {
            ctrl_heartbeat_ms: 0,
            client_version: String::new(),
            preferred_port: None,
            https: false,
            force_https: false,
            basic_auth: None,
            notes: None,
            carriers: 1,
            udp: true,
            auto_reconnect: false,
            webserver_log: false,
            max_conns: 0,
            local_host: None,
            local_port: 0,
            https_policy: None,
            ctrl_heartbeat: false,
        },
        None,
    )
    .await?;
    let remote_port = client.remote_port();
    let remote_addr: std::net::SocketAddr = ([127, 0, 0, 1], remote_port).into();

    tokio::spawn(client.listen());
    wait_for_direct_carrier(&reg, remote_port, 1).await;

    // Send a large payload (~1 MiB) and verify it round-trips byte-for-byte
    const PAYLOAD_SIZE: usize = 1024 * 1024;
    let payload: Vec<u8> = (0..PAYLOAD_SIZE).map(|i| (i % 251) as u8).collect();

    let (mut rd, mut wr) = TcpStream::connect(remote_addr).await?.into_split();

    let write_task = async {
        wr.write_all(&payload).await?;
        wr.shutdown().await?;
        anyhow::Ok(())
    };

    let read_task = async {
        let mut received = vec![0u8; PAYLOAD_SIZE];
        rd.read_exact(&mut received).await?;
        anyhow::Ok(received)
    };

    let (write_res, read_res) = tokio::join!(write_task, read_task);
    write_res?;
    let received = read_res?;
    assert_eq!(received, payload, "large payload should round-trip exactly");
    assert!(
        direct_opens(&reg, remote_port) > 0,
        "large payload should have ridden the QUIC direct path"
    );

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn public_udp_falls_back_to_relay_when_server_lacks_udp() -> Result<()> {
    let _guard = SERIAL_GUARD.lock().await;

    // Create server WITHOUT UDP
    let reg = spawn_server_plain().await?;

    let echo_port = spawn_echo_service().await?;

    // Client REQUESTS UDP, but server doesn't have it enabled
    let client = Client::new(
        "localhost",
        echo_port,
        "localhost",
        0,
        None,
        false,
        bore_cli::shared::TunnelOptions {
            ctrl_heartbeat_ms: 0,
            client_version: String::new(),
            preferred_port: None,
            https: false,
            force_https: false,
            basic_auth: None,
            notes: None,
            carriers: 1,
            udp: true,
            auto_reconnect: false,
            webserver_log: false,
            max_conns: 0,
            local_host: None,
            local_port: 0,
            https_policy: None,
            ctrl_heartbeat: false,
        },
        None,
    )
    .await?;
    let remote_port = client.remote_port();
    let remote_addr: std::net::SocketAddr = ([127, 0, 0, 1], remote_port).into();

    tokio::spawn(client.listen());
    time::sleep(Duration::from_millis(200)).await;

    // Traffic still works via relay - no UDP offer from server,
    // so tunnel gracefully falls back to TCP relay
    assert_eq!(
        round_trip(remote_addr, b"relay works").await?,
        b"relay works"
    );
    // And it never opened a direct QUIC stream (graceful fallback, not a hang).
    assert_eq!(
        direct_opens(&reg, remote_port),
        0,
        "no direct stream should open against a non-UDP server"
    );

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn public_tcp_still_works_without_udp() -> Result<()> {
    let _guard = SERIAL_GUARD.lock().await;

    wait_for_control_port(false).await;
    let server = Server::new(1024..=65535, None);
    tokio::spawn(server.listen());
    wait_for_control_port(true).await;

    let echo_port = spawn_echo_service().await?;

    // Client explicitly disables UDP
    let client = Client::new(
        "localhost",
        echo_port,
        "localhost",
        0,
        None,
        false,
        bore_cli::shared::TunnelOptions {
            ctrl_heartbeat_ms: 0,
            client_version: String::new(),
            preferred_port: None,
            https: false,
            force_https: false,
            basic_auth: None,
            notes: None,
            carriers: 1,
            udp: false,
            auto_reconnect: false,
            webserver_log: false,
            max_conns: 0,
            local_host: None,
            local_port: 0,
            https_policy: None,
            ctrl_heartbeat: false,
        },
        None,
    )
    .await?;
    let remote_addr: std::net::SocketAddr = ([127, 0, 0, 1], client.remote_port()).into();

    tokio::spawn(client.listen());
    time::sleep(Duration::from_millis(200)).await;

    // TCP relay should work when UDP is not requested
    assert_eq!(round_trip(remote_addr, b"tcp only").await?, b"tcp only");

    Ok(())
}

/// A tunnel that re-registers on the same port must keep ITS OWN direct carrier
/// when the PREVIOUS tunnel's connection finally closes.
///
/// THE DEFECT THIS REFUSES (§48, measured in the field before it was fixed).
/// `Server::serve_tunnel` builds a fresh `PublicDirectEntry` on every
/// registration, so its `DirectPool` ids restart at 0, and it inserts it under
/// the same `port:<N>` key. The close monitor used to re-resolve that key AT
/// CLOSE TIME, so when the previous tunnel's connection closed its monitor
/// found the entry that existed NOW and removed id 0 from it -- evicting the
/// new tunnel's live carrier. Every later connection then took the relay, for
/// the life of the tunnel, and nothing said so: the QUIC connection was never
/// closed (so the client never noticed and never renewed), the direct pool is
/// topped up ONLY by that close signal, and the removal is logged at `debug`.
///
/// Field measurement: a port nobody had used survived 45 s of idle 2/2, while
/// the same port re-registered right after a tunnel died on it lost its carrier
/// at t=12 s 2/2 -- the previous connection's QUIC idle timeout.
///
/// WHY THE OLD CONNECTION IS CLOSED BY HAND HERE. In the field the old client
/// was killed, so its socket vanished and the server's side idle-timed-out ten
/// seconds later -- comfortably after the new tunnel had registered. In process
/// the old client's direct task is still alive and still answering keep-alives,
/// so the connection would never close on its own. The test therefore holds the
/// OLD entry (the registry drops it, but an `Arc` keeps it reachable) and closes
/// its pool at exactly the moment the field arranged by accident: after the new
/// tunnel is up. That is the whole experiment, and it is what makes this a
/// red-check rather than a smoke test -- revert the fix and the assertion at the
/// end reads 0 instead of 1.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_reregistered_tunnel_keeps_its_carrier_when_the_previous_one_closes() -> Result<()> {
    let _guard = SERIAL_GUARD.lock().await;

    let reg = spawn_server_udp().await?;
    let echo_port = spawn_echo_service().await?;

    let opts = || bore_cli::shared::TunnelOptions {
        ctrl_heartbeat_ms: 0,
        client_version: String::new(),
        preferred_port: None,
        https: false,
        force_https: false,
        basic_auth: None,
        notes: None,
        carriers: 1,
        udp: true,
        auto_reconnect: false,
        webserver_log: false,
        max_conns: 0,
        local_host: None,
        local_port: 0,
        https_policy: None,
        ctrl_heartbeat: false,
    };

    // The first tunnel on this port.
    let first = Client::new(
        "localhost",
        echo_port,
        "localhost",
        0,
        None,
        false,
        opts(),
        None,
    )
    .await?;
    let port = first.remote_port();
    let first_task = tokio::spawn(first.listen());
    wait_for_direct_carrier(&reg, port, 1).await;

    // Keep the OLD entry reachable after the registry drops it. This is the
    // stale monitor's victim-to-be, and holding it is how the test can decide
    // WHEN that monitor fires instead of waiting on an idle timeout.
    let old_entry = reg
        .get(&format!("port:{port}"))
        .map(|e| Arc::clone(e.value()))
        .expect("the first tunnel must be registered");

    // Drop the first tunnel's control connection. Its detached direct task
    // stays alive, so the old QUIC connection stays OPEN -- exactly the state a
    // killed client leaves behind for the length of its idle timeout.
    first_task.abort();
    let deadline = time::Instant::now() + Duration::from_secs(5);
    while reg.get(&format!("port:{port}")).is_some() {
        assert!(
            time::Instant::now() < deadline,
            "the server never released port {port} after the first tunnel ended"
        );
        time::sleep(Duration::from_millis(20)).await;
    }

    // The second tunnel, on the SAME port: a fresh entry, a fresh pool, and a
    // carrier that is once again id 0.
    let second = Client::new(
        "localhost",
        echo_port,
        "localhost",
        port,
        None,
        false,
        opts(),
        None,
    )
    .await?;
    assert_eq!(
        second.remote_port(),
        port,
        "the re-registration must reuse the port"
    );
    let _second_task = tokio::spawn(second.listen());
    wait_for_direct_carrier(&reg, port, 1).await;

    // Now let the PREVIOUS tunnel's connection close, which is what arms the
    // stale monitor.
    old_entry.direct.close_all();

    // The new tunnel's carrier must survive it. Poll rather than sleep once, so
    // a slow monitor is still caught rather than silently passing.
    let deadline = time::Instant::now() + Duration::from_secs(2);
    while time::Instant::now() < deadline {
        assert_eq!(
            direct_carriers(&reg, port),
            1,
            "the previous tunnel's close monitor evicted the CURRENT tunnel's \
             live direct carrier: both pools mint id 0, so re-resolving the \
             registry key at close time cannot tell them apart (§48)"
        );
        time::sleep(Duration::from_millis(50)).await;
    }

    // And the surviving carrier is a working one, not merely a counter.
    let addr: std::net::SocketAddr = ([127, 0, 0, 1], port).into();
    assert_eq!(round_trip(addr, b"still-direct").await?, b"still-direct");
    assert!(
        direct_opens(&reg, port) > 0,
        "the re-registered tunnel served on the relay, so its direct path is gone"
    );

    Ok(())
}

/// A tunnel that ends must give its direct-path budget slot BACK (P-15).
///
/// THE DEFECT THIS REFUSES (measured on staging 2026-10-10: 8 slots, 2 live
/// pool members, 0 slots free for 8 days, 10 856 refusals). The admission
/// permit is released only when the QUIC connection closes, and nothing closed
/// it when the registration ended: the client's direct task outlives its
/// control session (the reason the P-14 test above has to close the old pool by
/// hand) and keep-alives from both ends keep the connection up, so a
/// deregistered tunnel held its slot for as long as the client process lived.
/// Every later `--udp` carrier on the server was then refused.
///
/// One slot makes the leak binary: the first tunnel takes it, ends, and the
/// second tunnel can only go direct if the first one's carrier was closed. Red
/// without the fix: the second tunnel's carriers are refused for the whole
/// wait and the refusal counter climbs.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_ended_tunnel_returns_its_direct_budget_slot() -> Result<()> {
    let _guard = SERIAL_GUARD.lock().await;

    wait_for_control_port(false).await;
    let mut server = Server::new(1024..=65535, None);
    server.set_udp(true);
    let quic_listener = TcpListener::bind("127.0.0.1:0").await?;
    let quic_port = quic_listener.local_addr()?.port();
    drop(quic_listener);
    server.set_vhost_quic_port(quic_port);
    server.set_udp_direct_slots(Some(1));
    let reg = server.public_udp_registry();
    let refusals = server.direct_budget_refusals_atomic();
    tokio::spawn(server.listen());
    wait_for_control_port(true).await;

    let echo_port = spawn_echo_service().await?;
    let opts = || bore_cli::shared::TunnelOptions {
        ctrl_heartbeat_ms: 0,
        client_version: String::new(),
        preferred_port: None,
        https: false,
        force_https: false,
        basic_auth: None,
        notes: None,
        carriers: 1,
        udp: true,
        auto_reconnect: false,
        webserver_log: false,
        max_conns: 0,
        local_host: None,
        local_port: 0,
        https_policy: None,
        ctrl_heartbeat: false,
    };

    let first = Client::new(
        "localhost",
        echo_port,
        "localhost",
        0,
        None,
        false,
        opts(),
        None,
    )
    .await?;
    let first_port = first.remote_port();
    let first_task = tokio::spawn(first.listen());
    wait_for_direct_carrier(&reg, first_port, 1).await;

    // End the first tunnel's registration. Its direct task stays alive in this
    // process, exactly like a reconnecting client's does in the field.
    first_task.abort();
    let deadline = time::Instant::now() + Duration::from_secs(5);
    while reg.get(&format!("port:{first_port}")).is_some() {
        assert!(
            time::Instant::now() < deadline,
            "the server never deregistered the first tunnel"
        );
        time::sleep(Duration::from_millis(20)).await;
    }

    // A different tunnel must now be able to take the one slot.
    let second = Client::new(
        "localhost",
        echo_port,
        "localhost",
        0,
        None,
        false,
        opts(),
        None,
    )
    .await?;
    let second_port = second.remote_port();
    let _second_task = tokio::spawn(second.listen());
    let deadline = time::Instant::now() + Duration::from_secs(20);
    while direct_carriers(&reg, second_port) < 1 {
        assert!(
            time::Instant::now() < deadline,
            "the ended tunnel never returned its direct budget slot: the second \
             tunnel stayed on the relay ({} refusals)",
            refusals.load(std::sync::atomic::Ordering::Relaxed)
        );
        time::sleep(Duration::from_millis(50)).await;
    }

    let addr: std::net::SocketAddr = ([127, 0, 0, 1], second_port).into();
    assert_eq!(round_trip(addr, b"slot-returned").await?, b"slot-returned");
    assert!(direct_opens(&reg, second_port) > 0);
    Ok(())
}

/// The QUIC carriers of vhosts, public tunnels and jump hosts are told apart by
/// their key: the bare label, `port:<N>`, `jump:<alias>`. A provider that could
/// register the label `port:<N>` would join the pool of somebody else's public
/// tunnel and receive part of its visitors.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_vhost_label_cannot_name_a_public_tunnel() -> Result<()> {
    let _guard = SERIAL_GUARD.lock().await;
    wait_for_control_port(false).await;
    let mut server = Server::new(1024..=65535, None);
    server.set_udp(true);
    let free = TcpListener::bind("127.0.0.1:0").await?;
    server.set_vhost_quic_port(free.local_addr()?.port());
    let http = TcpListener::bind("127.0.0.1:0").await?;
    let http_port = http.local_addr()?.port();
    drop((free, http));
    server.set_vhost(bore_cli::vhost::parse_config(&format!(
        "base_domain: b.test\nmode: http\nhttp_port: {http_port}\n"
    ))?)?;
    let reg = server.public_udp_registry();
    tokio::spawn(server.listen());
    wait_for_control_port(true).await;

    let tunnel = Client::new(
        "localhost",
        spawn_echo_service().await?,
        "localhost",
        0,
        None,
        false,
        bore_cli::shared::TunnelOptions {
            carriers: 1,
            udp: true,
            ..Default::default()
        },
        None,
    )
    .await?;
    let port = tunnel.remote_port();
    tokio::spawn(tunnel.listen());
    wait_for_direct_carrier(&reg, port, 1).await;

    for label in [
        format!("port:{port}"),
        "MyApp".into(),
        "a.b".into(),
        "-a".into(),
    ] {
        let intruder = Client::new_vhost_provider_with_udp(
            "localhost",
            9,
            "localhost",
            &label,
            "x",
            None,
            false,
            1,
            true,
            Default::default(),
            None,
        )
        .await;
        if let Ok(intruder) = intruder {
            tokio::spawn(intruder.listen());
            time::sleep(Duration::from_secs(2)).await;
            panic!(
                "label {label:?} was registered; carriers of port {port}: {}",
                direct_carriers(&reg, port)
            );
        }
    }
    assert_eq!(direct_carriers(&reg, port), 1);
    Ok(())
}

/// The server's offer names its certificate, so the client can check that the
/// QUIC endpoint it reaches is the server and not someone on the way.
#[tokio::test]
async fn public_udp_offer_carries_the_server_certificate() -> Result<()> {
    let _guard = SERIAL_GUARD.lock().await;
    spawn_server_udp().await?;
    let tcp = TcpStream::connect(("localhost", CONTROL_PORT)).await?;
    let (opener, _acceptor) = bore_cli::mux::client(tcp);
    let mut control = Delimited::new(opener.open().await?);
    control
        .send(ClientMessage::Hello(
            0,
            TunnelOptions {
                udp: true,
                ..Default::default()
            },
        ))
        .await?;
    let cert = time::timeout(Duration::from_secs(5), async {
        loop {
            match control.recv::<ServerMessage>().await? {
                Some(ServerMessage::PublicUdp { cert, .. }) => return anyhow::Ok(cert),
                Some(_) => continue,
                None => anyhow::bail!("control closed before PublicUdp"),
            }
        }
    })
    .await??;
    assert!(cert.is_some(), "offer without a certificate fingerprint");
    assert_eq!(cert, bore_cli::holepunch::local_cert_fingerprint());
    Ok(())
}
