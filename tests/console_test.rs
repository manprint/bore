//! What the dashboard tells about tunnels, compared with what really happened.
//!
//! One server for each test, on ports of its own.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU16, Ordering};
use std::time::Duration;

use anyhow::{Context, Result};
use bore_cli::client::{Client, ProviderMeta};
use bore_cli::holepunch::GatherOptions;
use bore_cli::secret::Proxy;
use bore_cli::server::Server;
use bore_cli::vhost::{VhostConfig, VhostModeCfg};
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::time;

const TOKEN: &str = "0123456789abcdef0123456789abcdef01234567";
const PATIENCE: Duration = Duration::from_secs(15);

/// A port nobody uses, and that no outgoing connection can take in the meantime:
/// systems give those from 32768 up.
fn free_port() -> u16 {
    static NEXT: AtomicU16 = AtomicU16::new(26_100);
    loop {
        let port = NEXT.fetch_add(1, Ordering::Relaxed);
        if std::net::TcpListener::bind(("127.0.0.1", port)).is_ok() {
            return port;
        }
    }
}

async fn wait_port(port: u16) {
    let is_open = async {
        while TcpStream::connect(("127.0.0.1", port)).await.is_err() {
            time::sleep(Duration::from_millis(10)).await;
        }
    };
    time::timeout(PATIENCE, is_open).await.expect("a port");
}

/// Start a server and return its control port.
async fn serve(set_up: impl FnOnce(&mut Server)) -> u16 {
    let control = free_port();
    let mut server = Server::new(1024..=65535, None);
    server.set_control_port(control);
    server.set_bind_tunnels("127.0.0.1".parse().unwrap());
    server.set_admin_token(Some(TOKEN.into()));
    set_up(&mut server);
    tokio::spawn(server.listen());
    wait_port(control).await;
    control
}

async fn api(control: u16, page: &str) -> Value {
    let get = async {
        let mut stream = TcpStream::connect(("127.0.0.1", control)).await?;
        let request = format!(
            "GET /admin/api/v1/{page} HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {TOKEN}\r\nConnection: close\r\n\r\n"
        );
        stream.write_all(request.as_bytes()).await?;
        let mut answer = String::new();
        stream.read_to_string(&mut answer).await?;
        let body = answer.split_once("\r\n\r\n").context("an answer")?.1;
        anyhow::Ok(serde_json::from_str(body)?)
    };
    time::timeout(PATIENCE, get).await.unwrap().unwrap()
}

/// Read `page` until `is_right`.
async fn until(control: u16, page: &str, is_right: impl Fn(&Value) -> bool) -> Value {
    let started = time::Instant::now();
    loop {
        let view = api(control, page).await;
        if is_right(&view) {
            return view;
        }
        assert!(started.elapsed() < PATIENCE, "{page}: {view:#}");
        time::sleep(Duration::from_millis(50)).await;
    }
}

async fn echo_service() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let (mut from, mut to) = stream.split();
                tokio::io::copy(&mut from, &mut to).await
            });
        }
    });
    port
}

/// A connection that sent `size` bytes and got them back, still open.
async fn echo(address: SocketAddr, size: usize) -> TcpStream {
    let talk = async {
        let mut stream = TcpStream::connect(address).await?;
        stream.write_all(&vec![7; size]).await?;
        stream.read_exact(&mut vec![0; size]).await?;
        anyhow::Ok(stream)
    };
    time::timeout(PATIENCE, talk).await.unwrap().unwrap()
}

fn gather() -> GatherOptions {
    GatherOptions::from_flags(false, false)
}

fn vhosts(http_port: u16) -> VhostConfig {
    VhostConfig {
        base_domain: "example.test".into(),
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

/// A site made of an echo service.
async fn publish(control: u16, name: &str, udp: bool) -> Result<()> {
    let site = Client::new_vhost_provider_with_udp(
        "127.0.0.1",
        echo_service().await,
        &format!("127.0.0.1:{control}"),
        name,
        "client",
        None,
        false,
        1,
        udp,
        ProviderMeta::default(),
        None,
    )
    .await?;
    tokio::spawn(site.listen());
    Ok(())
}

async fn provide(control: u16, id: &str) -> Result<()> {
    let provider = Client::new_secret_provider(
        "127.0.0.1",
        echo_service().await,
        &format!("127.0.0.1:{control}"),
        id,
        None,
        false,
        false,
        None,
        gather(),
        0,
        0,
        1024,
        1,
        ProviderMeta::default(),
        None,
    )
    .await?;
    tokio::spawn(provider.listen());
    Ok(())
}

async fn consume(control: u16, id: &str, carriers: u16) -> Result<SocketAddr> {
    let address = SocketAddr::from(([127, 0, 0, 1], free_port()));
    let proxy = Proxy::new(
        &format!("127.0.0.1:{control}"),
        address,
        id,
        None,
        false,
        false,
        None,
        gather(),
        0,
        0,
        carriers,
        None,
        false,
    )
    .await?;
    tokio::spawn(proxy.listen());
    wait_port(address.port()).await;
    Ok(address)
}

fn number(view: &Value, field: &str) -> u64 {
    view[field]
        .as_u64()
        .unwrap_or_else(|| panic!("{field}: {view}"))
}

/// The provider's row stayed at zero, and of a consumer with several carriers only
/// what went over the first one was counted.
#[tokio::test(flavor = "multi_thread")]
async fn a_secret_provider_shows_what_all_its_consumers_use() -> Result<()> {
    let control = serve(|_| ()).await;
    provide(control, "db").await?;
    let many = consume(control, "db", 3).await?;
    let one = consume(control, "db", 1).await?;
    let mut open = Vec::new();
    for _ in 0..6 {
        open.push(echo(many, 1000).await);
    }
    open.push(echo(one, 500).await);

    let of = |view: &Value, role: &str, port: Option<u16>| -> Value {
        let rows = view.as_array().unwrap().iter();
        let port = port.map_or(Value::Null, Value::from);
        let mut rows = rows.filter(|row| row["role"] == role && row["local_proxy_port"] == port);
        rows.next()
            .unwrap_or_else(|| panic!("{role}: {view:#}"))
            .clone()
    };
    // `wait_port` connected once to each, without sending anything.
    let view = until(control, "secret", |view| {
        number(&of(view, "secretprovider", None), "active") == 7
    })
    .await;
    let provider = of(&view, "secretprovider", None);
    for field in ["relay_tx_bytes", "relay_rx_bytes"] {
        assert_eq!(number(&provider, field), 6500, "{field}");
        assert_eq!(
            number(&of(&view, "secretconsumer", Some(many.port())), field),
            6000
        );
        assert_eq!(
            number(&of(&view, "secretconsumer", Some(one.port())), field),
            500
        );
    }
    assert_eq!(
        number(&of(&view, "secretconsumer", Some(many.port())), "active"),
        6
    );
    drop(open);
    until(control, "secret", |view| {
        let rows = view.as_array().unwrap();
        rows.iter().all(|row| number(row, "active") == 0)
    })
    .await;
    Ok(())
}

/// The connections of the vhosts were missing, and those of a secret tunnel would
/// be counted twice, at each of its ends.
#[tokio::test(flavor = "multi_thread")]
async fn the_metrics_count_the_connections_of_every_kind_of_tunnel() -> Result<()> {
    let http_port = free_port();
    let control = serve(|server| {
        server.set_max_conns(50);
        server.set_vhost(vhosts(http_port)).unwrap();
    })
    .await;
    let idle = api(control, "metrics").await;
    assert_eq!(number(&idle, "active_connections"), 0);
    assert_eq!(number(&idle, "conn_slots_total"), 50);
    let summary = api(control, "summary").await;
    assert_eq!(summary["vhost_enabled"], true, "also with no client");

    provide(control, "db").await?;
    let secret = consume(control, "db", 1).await?;
    let to = format!("127.0.0.1:{control}");
    let service = echo_service().await;
    let public = Client::new(
        "127.0.0.1",
        service,
        &to,
        0,
        None,
        false,
        Default::default(),
        None,
    )
    .await?;
    let public_address = SocketAddr::from(([127, 0, 0, 1], public.remote_port()));
    tokio::spawn(public.listen());
    publish(control, "site", true).await?;
    let view = until(control, "vhost", |view| view[0]["subdomain"] == "site").await;
    assert_eq!(
        view[0]["current_path"], "unknown",
        "it has served nobody yet"
    );
    publish(control, "plain", false).await?;
    let view = until(control, "vhost", |view| view[1]["subdomain"] == "site").await;
    let path = &view[0]["current_path"];
    assert_eq!(path, "relay", "it did not ask for UDP: there is no other");

    let _secret = echo(secret, 100).await;
    let _public = echo(public_address, 100).await;
    // The service sends the request back: enough to see that it got there.
    let request = b"POST / HTTP/1.1\r\nHost: site.example.test\r\nContent-Length: 1000\r\n\r\n";
    let mut visitor = TcpStream::connect(("127.0.0.1", http_port)).await?;
    visitor.write_all(request).await?;
    let metrics = until(control, "metrics", |view| {
        number(view, "active_connections") == 3
    })
    .await;
    assert!(number(&metrics, "conn_slots_used") >= 3);
    assert_eq!(number(&metrics, "secret_tunnels"), 1);
    // The vhost asked for a direct path that this server does not offer.
    assert_eq!(number(&metrics, "udp_tunnels"), 1);
    assert_eq!(number(&metrics, "udp_tunnels_direct"), 0);
    // The head of the request is counted, as what comes after it.
    until(control, "vhost", |view| {
        number(&view[1], "relay_rx_bytes") >= request.len() as u64
    })
    .await;
    Ok(())
}

/// "relay" was all the page told of a tunnel left out of `--udp-memory-budget`: the
/// operator went looking for a firewall.
#[cfg(feature = "udp")]
#[tokio::test(flavor = "multi_thread")]
async fn a_tunnel_without_a_place_for_udp_says_so() -> Result<()> {
    let control = serve(|server| {
        server.set_udp(true);
        server.set_vhost_quic_port(free_port());
        server.set_udp_direct_slots(Some(1));
        server.set_vhost(vhosts(free_port())).unwrap();
    })
    .await;
    publish(control, "first", true).await?;
    let view = until(control, "vhost", |view| view[0]["direct_pool"] == 1).await;
    assert_eq!(view[0]["path_reason"], Value::Null);

    let of = |view: &Value, name: &str| -> Value {
        let mut rows = view.as_array().unwrap().iter();
        let row = rows.find(|row| row["subdomain"] == name);
        row.cloned().unwrap_or_default()
    };
    publish(control, "second", true).await?;
    let view = until(control, "vhost", |view| {
        of(view, "second")["path_reason"].is_string()
    })
    .await;
    let reason = of(&view, "second")["path_reason"].to_string();
    assert!(reason.contains("--udp-memory-budget is full"), "{reason}");
    assert_eq!(of(&view, "first")["path_reason"], Value::Null);
    Ok(())
}

/// Of a hub's clients the list told nothing but the address, and gave them the
/// networks of the hub.
#[cfg(feature = "vpn")]
#[tokio::test(flavor = "multi_thread")]
async fn a_vpn_hub_shows_its_clients_and_the_options_of_each_side() -> Result<()> {
    use bore_cli::shared::{ClientMessage, Delimited, ServerMessage, VpnAddrRequest, VpnOptions};

    let control = serve(|server| {
        server.set_vpn(true);
        server
            .set_vpn_pool("10.96.0.0/16".parse().unwrap())
            .unwrap();
    })
    .await;
    let connect = || async move {
        let stream = TcpStream::connect(("127.0.0.1", control)).await?;
        let (opener, acceptor) = bore_cli::mux::client(stream);
        // Kept as long as the session: without them it would end.
        let control = Delimited::new(opener.open().await?);
        anyhow::Ok((control, opener, acceptor))
    };
    let (mut hub, _hub_opener, _hub_acceptor) = connect().await?;
    let options = VpnOptions {
        auto_reconnect: true,
        tun_queues: 2,
        stun_server: Some(format!("stun.example.com:3478\n{}", "x".repeat(500))),
        ..VpnOptions::default()
    };
    let hello = ClientMessage::HelloVpn {
        options: Some(options),
        quic_cert: None,
        max_clients: 4,
        id: "hub".into(),
        advertised: vec!["192.168.1.0/24".parse()?],
        addr: VpnAddrRequest::Pool,
        notes: None,
        carriers: 1,
        relay_only: false,
        pin_mtu: false,
        mtu: Some(1350),
        forward_accept: false,
        nat_masquerade: true,
        route_policy: Some("accept-all".into()),
        nat_udp_preferred_port: 0,
        ctrl_heartbeat_ms: 0,
        client_version: "2.2.0 - main - 00000000".into(),
    };
    hub.send(hello).await?;
    let ready = time::timeout(PATIENCE, hub.recv::<ServerMessage>()).await??;
    assert!(
        matches!(ready, Some(ServerMessage::VpnReady { .. })),
        "{ready:?}"
    );
    let mut clients = Vec::new();
    for version in ["1.7.1 - main - 00000000", "2.2.0 - main - 00000000"] {
        let (mut client, opener, acceptor) = connect().await?;
        let connect = ClientMessage::ConnectVpn {
            options: None,
            id: "hub".into(),
            advertised: vec![],
            addr: VpnAddrRequest::Pool,
            notes: Some("a spoke".into()),
            carriers: 1,
            relay_only: true,
            pin_mtu: false,
            mtu: Some(1350),
            forward_accept: false,
            nat_masquerade: false,
            route_policy: None,
            nat_udp_preferred_port: 0,
            ctrl_heartbeat_ms: 0,
            client_version: version.into(),
        };
        client.send(connect).await?;
        let ready = time::timeout(PATIENCE, client.recv::<ServerMessage>()).await??;
        assert!(
            matches!(ready, Some(ServerMessage::VpnReady { .. })),
            "{ready:?}"
        );
        clients.push((client, opener, acceptor));
    }

    // The server answers a client first, and writes its row right after.
    let view = until(control, "vpn", |view| {
        let links = view["links"].as_array().unwrap();
        let mut spokes = links.iter().filter(|link| link["role"] == "vpnconnector");
        links.len() == 3 && spokes.all(|spoke| spoke["overlay"].is_string())
    })
    .await;
    let links = view["links"].as_array().unwrap();
    let hub = links
        .iter()
        .find(|link| link["role"] == "vpnlistener")
        .unwrap();
    assert_eq!(hub["max_clients"], 4);
    assert_eq!(hub["auto_reconnect"], true);
    assert_eq!(hub["route_policy"], "accept-all");
    assert_eq!(hub["options"]["tun_queues"], 2);
    let stun = hub["options"]["stun_server"].as_str().unwrap();
    assert!(stun.starts_with("stun.example.com:3478x"), "{stun}");
    assert_eq!(stun.len(), 100, "a client does not choose how much is kept");

    let peers = hub["hub_peers"].as_array().unwrap();
    let told: Vec<_> = peers
        .iter()
        .map(|peer| {
            (
                peer["peer_id"].as_u64().unwrap(),
                peer["client_version"].as_str().unwrap_or_default(),
                peer["advertised"].as_array().unwrap().len(),
                peer["peer"].as_str().unwrap().starts_with("127.0.0.1:"),
            )
        })
        .collect();
    let expected = [
        (1, "1.7.1 - main - 00000000", 0, true),
        (2, "2.2.0 - main - 00000000", 0, true),
    ];
    assert_eq!(told, expected);
    let mut spokes = links.iter().filter(|link| link["role"] == "vpnconnector");
    assert!(spokes.all(|spoke| spoke["options"].is_null() && spoke["max_clients"].is_null()));
    Ok(())
}
