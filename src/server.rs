//! Server implementation for the `bore` service.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::{io, ops::RangeInclusive, sync::Arc, time::Duration};

use anyhow::{bail, Result};
use dashmap::DashMap;
use tokio::io::AsyncReadExt;
#[cfg(feature = "ssh-gateway")]
use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;
// `Semaphore` (conn_permits) and `mpsc` (carrier token channel) are used on the
// default build; only `vpn_link_permits` is vpn-gated. Keep the import
// unconditional so `--no-default-features`/non-vpn builds compile.
use tokio::sync::{mpsc, Semaphore};
use tokio::time::{interval, sleep, timeout, MissedTickBehavior};
use tokio_rustls::TlsAcceptor;
use tracing::{debug, info, info_span, trace, warn, Instrument};
use uuid::Uuid;

use crate::admin::{ActiveGuard, AdminRegistry, NewEntry, Role};
use crate::admin_http::{self, ServerStatus};
use crate::auth::Authenticator;
use crate::edge;
use crate::firewall::{self, Firewall, Kind, Pass, Target, Visit};
use crate::holepunch;
use crate::last_day::{LastDay, Quarter};
use crate::limits::{Admission, ConnLimits};
use crate::mux;
use crate::pool::{self, Carrier, CarrierPool, PendingCarriers, TokenGuard};
use crate::preauth;
use crate::prefixed::{ConnSecurity, Prefixed};
use crate::secret::{self, Registry, UdpRegistry};
use crate::shared::{
    resolve_https_policy, tune_tcp, ClientMessage, Delimited, ServerMessage, TunnelOptions,
    UdpDirectTuning, CONTROL_PORT, NETWORK_TIMEOUT,
};
#[cfg(feature = "ssh-gateway")]
use crate::sshgw;
use crate::udp_diagnostic;
use crate::vhost::{self, VhostRegistry};
#[cfg(feature = "vpn")]
use crate::vpn_server;
use crate::web_transfer_http;

/// What a client asks for, for the operator who only watches (`mode: monitor`).
fn wanted(request: &ClientMessage) -> String {
    match request {
        ClientMessage::Hello(0, _) => "bore local".into(),
        ClientMessage::Hello(port, _) => format!("bore local, port {port}"),
        ClientMessage::HelloVhost { subdomain, .. } => format!("bore vhost, '{subdomain}'"),
        ClientMessage::HelloSecret { id, .. } => format!("bore local, secret '{id}'"),
        ClientMessage::ConnectSecret { id, .. } => format!("bore proxy, secret '{id}'"),
        ClientMessage::HelloVpn { id, .. } => format!("bore vpn listen, '{id}'"),
        ClientMessage::ConnectVpn { id, .. } => format!("bore vpn connect, '{id}'"),
        ClientMessage::HelloSshJump { .. } => "bore ssh-jump".into(),
        ClientMessage::TestUdpJoin { .. } => "bore test-udp".into(),
        ClientMessage::JoinCarrier { .. } => "bore, one more connection of a tunnel".into(),
        ClientMessage::CreateWebTransferRoom { .. }
        | ClientMessage::ResumeWebTransferRoom { .. }
        | ClientMessage::CloseWebTransferRoom { .. } => "bore transfer web".into(),
        _ => "bore client".into(),
    }
}

/// What a bore client's connection `ended` with. `None`: the firewall no longer
/// allows it, and everything that runs over it ends too.
fn cut_unless_done(ended: Option<Result<()>>, connection: &mux::ConnActivity) -> Result<()> {
    ended.unwrap_or_else(|| {
        info!("closing a connection that the firewall no longer allows");
        connection.terminate();
        Ok(())
    })
}

/// Compute transmitted/received bytes per second from byte counters and time delta.
/// Returns 0 if dt_ms is 0 or if the current bytes is less than previous (saturation).
/// Otherwise returns (cur - prev) * 1000 / dt_ms.
pub(crate) fn compute_rate_bps(prev_bytes: u64, cur_bytes: u64, dt_ms: u64) -> u64 {
    if dt_ms == 0 {
        return 0;
    }
    match cur_bytes.checked_sub(prev_bytes) {
        Some(delta) => {
            // Use u128 to avoid overflow: (delta as u128) * 1000 / (dt_ms as u128)
            ((delta as u128).saturating_mul(1000) / (dt_ms as u128)) as u64
        }
        None => 0, // cur < prev (wrapped or decreased)
    }
}

/// STUN and the shared server-direct QUIC endpoint require distinct UDP binds.
fn direct_udp_collides_with_stun(control_port: u16, direct_port: u16) -> bool {
    control_port == direct_port
}

/// Default cap on the number of concurrently proxied connections per tunnel
/// connection. Bounds memory and file-descriptor use under a connection flood.
/// Overridable with [`Server::set_max_conns`].
pub const DEFAULT_MAX_CONNS: usize = 1024;

/// Default cap on the number of parallel TCP carrier connections a single tunnel
/// may use for its data path. Overridable with [`Server::set_max_carriers`].
pub const DEFAULT_MAX_CARRIERS: u16 = 16;

/// How long a bore peer has to open its control substream after connecting.
const CONTROL_HELLO_TIMEOUT: Duration = Duration::from_secs(10);

/// Pre-authentication capacity of a server that has not started listening;
/// [`Server::listen`] replaces it before the first accept.
const MAX_PENDING_BEFORE_LISTEN: usize = 256;

/// An unidentified connection was dropped to make room: it counts as a
/// rejection, the operator's signal that connections arrive faster than they
/// identify themselves.
fn note_eviction(rejections: &AtomicU64) {
    rejections.fetch_add(1, Ordering::Relaxed);
    debug!("dropped the oldest unidentified connection: too many pending");
}

/// Default HSTS value served on HTTPS control-port HTTP responses.
pub const DEFAULT_CONTROL_HSTS: &str = "max-age=31536000; includeSubDomains";

/// Interval at which the server sends heartbeats to detect a dead client.
const HEARTBEAT_INTERVAL: Duration = Duration::from_millis(500);

/// How often the last 24 hours are written, with a `--firewall-log`.
const LAST_DAY_SAVED_EVERY: Duration = Duration::from_secs(60);

/// One registered public-tunnel UDP direct path: its QUIC connection pool.
#[cfg(feature = "udp")]
pub struct PublicDirectEntry {
    /// Pool of live QUIC direct connections to the client.
    pub direct: vhost::DirectPool,
    /// Number of proxied requests that successfully opened a direct QUIC stream.
    pub direct_stream_opens: std::sync::atomic::AtomicU64,
    /// Number of proxied connections that asked for the direct path and were
    /// served on the warm TCP relay instead. Counted per tunnel, not only into
    /// the server-wide metric, because the server-wide one cannot answer "is
    /// THIS tunnel falling back?".
    pub direct_fallbacks: std::sync::atomic::AtomicU64,
    /// Transport the most recent proxied connection actually used
    /// ([`vhost::VHOST_PATH_UNKNOWN`] / `_RELAY` / `_DIRECT`). No counter can
    /// express this: a tunnel that negotiated direct and has since fallen back
    /// for every connection is otherwise indistinguishable from a healthy one
    /// (the same reason `VhostEntry::last_path` exists, phase 05.3).
    pub last_path: std::sync::atomic::AtomicU8,
}

/// Snapshot of one public tunnel's direct-path state, as returned by
/// [`Server::public_direct_stats`].
#[cfg(feature = "udp")]
#[derive(Debug, Clone, Copy)]
pub struct PublicDirectStats {
    /// Proxied connections that successfully opened a direct QUIC stream.
    pub stream_opens: u64,
    /// Proxied connections that fell back to the warm TCP relay.
    pub fallbacks: u64,
    /// Live QUIC carriers in this tunnel's direct pool.
    pub carriers: usize,
    /// [`vhost::VHOST_PATH_UNKNOWN`] / `_RELAY` / `_DIRECT` for the most recent
    /// proxied connection.
    pub last_path: u8,
    /// Why the pool is empty, when it was this server that refused.
    pub refused: Option<&'static str>,
}

/// Handle to the live registry of public-tunnel UDP direct paths, keyed by
/// `"port:{public_port}"`. Cloned out of the server before [`Server::listen`]
/// (which consumes `self`) so tests/operators can observe direct-path usage.
#[cfg(feature = "udp")]
pub type PublicUdpRegistry = Arc<DashMap<String, Arc<PublicDirectEntry>>>;

/// Removes a public-tunnel UDP direct registry entry when the tunnel ends,
/// and CLOSES that entry's direct pool (P-15, same defect and same fix as the
/// vhost `Deregister`): the client's direct tasks outlive its control
/// session, so an unclosed carrier kept its `--udp-memory-budget` permit for
/// as long as the client process lived.
#[cfg(feature = "udp")]
struct PublicDeregister {
    registry: Arc<DashMap<String, Arc<PublicDirectEntry>>>,
    pending_udp: Arc<DashMap<String, [u8; crate::shared::UDP_NONCE_LEN]>>,
    key: String,
    entry: Arc<PublicDirectEntry>,
}

#[cfg(feature = "udp")]
impl Drop for PublicDeregister {
    fn drop(&mut self) {
        self.entry.direct.close_all();
        // Only OUR entry: a re-registration on the same port owns a fresh one.
        self.registry
            .remove_if(&self.key, |_, current| Arc::ptr_eq(current, &self.entry));
        self.pending_udp.remove(&self.key);
    }
}

/// Read the kernel's threshold below which an unprivileged process may not
/// bind a TCP port, or `None` where the knob does not exist.
///
/// It is READ and never assumed, because the remedy depends on its value: a
/// host that has already lowered it has a different problem and must not be
/// told to lower it again.
fn unprivileged_port_start() -> Option<u16> {
    std::fs::read_to_string("/proc/sys/net/ipv4/ip_unprivileged_port_start")
        .ok()?
        .trim()
        .parse()
        .ok()
}

/// Explain why one of the server's startup listeners could not bind.
///
/// Pure, so the wording is unit-testable without a privileged port.
///
/// The reason this exists: every startup bind used to be a bare
/// `TcpListener::bind(..).await?`, and on failure the process printed exactly
/// `Error: Permission denied (os error 13)` — no role, no port, and no hint
/// which of four listeners died. MEASURED 2026-09-12 on Docker 29.8.0: that
/// single line was the ENTIRE output of a server started under
/// `network_mode: host`, and the cause was not the container's capabilities
/// but `net.ipv4.ip_unprivileged_port_start`, which is PER NETWORK NAMESPACE.
/// Docker sets it to 0 in the namespace it creates for a bridge container —
/// which is why binding 80/443 as uid 1000 works there and nobody notices —
/// while host networking shares the host's namespace, where it is the stock
/// 1024. The operator had followed this repository's own advice to prefer host
/// networking for STUN correctness, and got an error that named none of it.
fn bind_failure_message(
    role: &str,
    addr: IpAddr,
    port: u16,
    err: &io::Error,
    unprivileged_start: Option<u16>,
) -> String {
    let mut msg = format!("failed to bind the {role} listener on {addr}:{port}: {err}");
    match err.kind() {
        io::ErrorKind::PermissionDenied => {
            // Only blame the threshold when the kernel actually says the port
            // is under it. Otherwise the advice would be confidently wrong.
            if let Some(start) = unprivileged_start {
                if port < start {
                    msg.push_str(&format!(
                        " — this process does not have CAP_NET_BIND_SERVICE and the kernel \
refuses ports below {start} to unprivileged processes \
(net.ipv4.ip_unprivileged_port_start = {start}). In Docker this almost always means \
`network_mode: host` with a non-root image: that sysctl is per network namespace, and \
Docker sets it to 0 only in namespaces it creates itself. Use ONE of: run the container \
as root (`user: \"0:0\"`), lower the host threshold \
(`sysctl -w net.ipv4.ip_unprivileged_port_start={port}`), or keep bridge networking for \
this port. `cap_add: [NET_BIND_SERVICE]` does NOT help a non-root process — Docker leaves \
the capability out of the ambient set, so execve clears it."
                    ));
                } else {
                    msg.push_str(
                        " — the port is above the unprivileged threshold, so this is not the \
usual non-root case; check for a socket LSM policy (SELinux/AppArmor) or a seccomp filter.",
                    );
                }
            }
        }
        io::ErrorKind::AddrInUse => {
            msg.push_str(
                " — another process already holds that port. Under `network_mode: host` the \
container competes with the host's own services for it.",
            );
        }
        _ => {}
    }
    msg
}

/// Bind one of the server's startup listeners, reporting a failure in terms an
/// operator can act on. See [`bind_failure_message`].
async fn bind_startup_listener(role: &str, addr: IpAddr, port: u16) -> Result<TcpListener> {
    match TcpListener::bind((addr, port)).await {
        Ok(listener) => Ok(listener),
        Err(err) => Err(anyhow::anyhow!(bind_failure_message(
            role,
            addr,
            port,
            &err,
            unprivileged_port_start()
        ))),
    }
}

/// Binds a public tunnel listener, either on a caller-requested port (validated
/// against `port_range`) or on a randomly chosen free port within `port_range`
/// when `port == 0`. Shared by the native public accept loop
/// (`Server::create_listener`) and the SSH gateway's `tcpip-forward` handling,
/// so port allocation semantics never drift between the two ingress paths.
///
/// A port with firewall rules of its own is meant for one tunnel: it is given
/// only to who asks for it.
pub(crate) async fn bind_public_listener(
    bind_tunnels: IpAddr,
    port_range: &RangeInclusive<u16>,
    port: u16,
    firewall: Option<&Arc<Firewall>>,
) -> Result<TcpListener, &'static str> {
    let try_bind = |port: u16| async move {
        TcpListener::bind((bind_tunnels, port))
            .await
            .map_err(|err| match err.kind() {
                io::ErrorKind::AddrInUse => "port already in use",
                io::ErrorKind::PermissionDenied => "permission denied",
                _ => "failed to bind to port",
            })
    };
    if port > 0 {
        // Client requests a specific port number.
        if !port_range.contains(&port) {
            return Err("client port number not in allowed range");
        }
        try_bind(port).await
    } else {
        // Client requests any available port in range.
        //
        // In this case, we bind to 150 random port numbers. We choose this value because in
        // order to find a free port with probability at least 1-δ, when ε proportion of the
        // ports are currently available, it suffices to check approximately -2 ln(δ) / ε
        // independently and uniformly chosen ports (up to a second-order term in ε).
        //
        // Checking 150 times gives us 99.999% success at utilizing 85% of ports under these
        // conditions, when ε=0.15 and δ=0.00001.
        for _ in 0..150 {
            let port = fastrand::u16(port_range.clone());
            if firewall.is_some_and(|f| f.has_own_file(Kind::Port, &port.to_string())) {
                continue;
            }
            match try_bind(port).await {
                Ok(listener) => return Ok(listener),
                Err(_) => continue,
            }
        }
        Err("failed to find an available port")
    }
}

/// Send (or re-send) a public tunnel's direct-UDP offer, minting a FRESH nonce.
///
/// Factored out because the offer has two call sites that must never drift: the
/// one made when the tunnel registers, and the one made in answer to a
/// `PublicUdpRenew`. The nonce is regenerated on every offer, exactly as
/// `vhost::send_vhost_udp_offer` does — carriers that already authenticated are
/// unaffected (the token is only checked at handshake time) and a renewed dial
/// must not be able to replay the previous one.
#[cfg(feature = "udp")]
async fn send_public_udp_offer(
    control: &mut Delimited<mux::Stream>,
    public_port: u16,
    quic_port: u16,
    pending: &Arc<DashMap<String, [u8; crate::shared::UDP_NONCE_LEN]>>,
    tuning: crate::shared::UdpDirectTuning,
) -> Result<()> {
    let nonce = {
        use ring::rand::{SecureRandom, SystemRandom};
        let mut n = [0u8; crate::shared::UDP_NONCE_LEN];
        SystemRandom::new()
            .fill(&mut n)
            .expect("system CSPRNG must not fail");
        n
    };
    pending.insert(format!("port:{public_port}"), nonce);
    control
        .send(ServerMessage::PublicUdp {
            cert: crate::holepunch::local_cert_fingerprint(),
            port: quic_port,
            nonce,
            tuning,
        })
        .await?;
    info!(
        port = public_port,
        quic_port, "offered public direct udp path"
    );
    Ok(())
}

/// Log a finished connection's error at the level it deserves (F-3, phase 06.3).
///
/// An ordinary client close — the missing TLS `close_notify` every browser and
/// `curl` produces, a reset, a broken pipe — is `debug!`; anything else stays
/// `warn!`. 718 of 786 warnings in a 3 h staging window were the first kind,
/// which buried the one line that mattered. Same rule and same warning as the
/// secret path's benign hole-punch strays (BUG-S3): **do not re-promote these
/// to `warn!`** — the classification is by error KIND, so a real protocol or
/// certificate failure is unaffected.
fn log_connection_exit(err: &anyhow::Error) {
    if crate::shared::is_benign_disconnect(err) {
        debug!(%err, "connection closed by peer");
    } else {
        warn!(%err, "connection exited with error");
    }
}

/// The TLS-handshake half of [`log_connection_exit`].
///
/// A handshake that ends in EOF is a browser abandoning a speculative or
/// preconnect socket it never used — the same behaviour that made the I-SSH9
/// misroute possible — not an operator's problem. A certificate or protocol
/// failure carries a different error kind and still warns.
/// Runs a control-port TLS handshake under [`TLS_HANDSHAKE_TIMEOUT`]. A peer
/// that connects and then stalls mid-handshake would otherwise keep its task
/// and descriptor for the life of the process.
///
/// [`TLS_HANDSHAKE_TIMEOUT`]: crate::shared::TLS_HANDSHAKE_TIMEOUT
/// Concurrent QUIC connections on the shared direct endpoint that have not
/// authenticated yet. Legitimate carriers authenticate within milliseconds, so
/// the figure is far above any real burst and only bounds abuse.
#[cfg(feature = "udp")]
const MAX_PENDING_QUIC_HANDSHAKES: usize = 256;

async fn bounded_tls_handshake<T>(
    handshake: impl std::future::Future<Output = std::io::Result<T>>,
) -> std::io::Result<T> {
    match tokio::time::timeout(crate::shared::TLS_HANDSHAKE_TIMEOUT, handshake).await {
        Ok(result) => result,
        Err(_) => Err(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "TLS handshake timed out",
        )),
    }
}

fn log_tls_handshake_failure(err: &std::io::Error) {
    if crate::shared::is_benign_io_error(err) || err.kind() == std::io::ErrorKind::TimedOut {
        debug!(%err, "TLS handshake abandoned by peer");
    } else {
        warn!(%err, "TLS handshake failed");
    }
}

/// Logs an SSH gateway connection's outcome: the zombie-entry reaper's own
/// keepalive-timeout disconnect (I-3) is escalated to `warn!` — it means a
/// half-open/unresponsive client was reaped, unlike an ordinary
/// client-initiated close (`debug!`). Shared by the dedicated `--ssh-port`
/// listener and the control-port demux (Phase 6).
#[cfg(feature = "ssh-gateway")]
fn log_ssh_gateway_outcome(result: Result<(), russh::Error>, addr: SocketAddr) {
    match result {
        Ok(()) => {}
        Err(err @ (russh::Error::KeepaliveTimeout | russh::Error::InactivityTimeout)) => {
            warn!(%err, %addr, "ssh gateway: reaped unresponsive connection");
        }
        Err(err) => {
            debug!(%err, %addr, "ssh gateway session ended");
        }
    }
}

/// The CONFIGURED web-transfer totals published on `/admin/api/v1/config`.
///
/// They live beside the registry rather than only inside a `ConfigView`
/// because `main.rs` builds and installs its view AFTER enabling the service:
/// holding them here is what lets `set_config_view` refill them, so the order
/// of the two calls cannot change what an operator reads.
#[derive(Clone)]
struct WebTransferConfigView {
    /// Same-origin root browsers reach (`--web-transfer-base-url`).
    origin: String,
    /// Validated caps, immutable for the life of the process.
    limits: crate::web_transfer::WebTransferLimits,
    /// How many STUN servers are brokered — never which ones.
    stun_count: u64,
}

impl WebTransferConfigView {
    /// Writes the enabled bit and every configured total into `view`.
    fn apply(&self, view: &mut crate::admin_views::ConfigView) {
        view.web_transfer_enabled = true;
        view.web_transfer_base_origin = Some(self.origin.clone());
        let limits = &self.limits;
        view.web_transfer_max_rooms = Some(limits.max_rooms);
        view.web_transfer_max_peers = Some(limits.max_peers_global);
        view.web_transfer_max_peers_per_room = Some(limits.max_peers_per_room);
        view.web_transfer_max_offers_per_peer = Some(limits.max_offers_per_peer);
        view.web_transfer_max_entries_per_offer = Some(limits.max_entries_per_offer);
        view.web_transfer_max_offer_bytes = Some(limits.max_offer_bytes);
        view.web_transfer_max_metadata_per_room = Some(limits.max_metadata_per_room_bytes);
        view.web_transfer_max_metadata_total = Some(limits.max_metadata_total_bytes);
        view.web_transfer_max_transfers_per_peer = Some(limits.max_transfers_per_peer);
        view.web_transfer_max_relays = Some(limits.max_relays_global);
        view.web_transfer_relay_rate_bytes_per_second = Some(limits.relay_rate_bytes_per_s);
        view.web_transfer_owner_grace_seconds = Some(limits.owner_grace_secs);
        view.web_transfer_stun_count = Some(self.stun_count);
    }
}

/// State structure for the server.
pub struct Server {
    /// Range of TCP ports that can be forwarded.
    port_range: RangeInclusive<u16>,

    /// Optional secret used to authenticate clients.
    auth: Option<Authenticator>,

    /// Raw shared secret retained for vhost QUIC token derivation.
    secret: Option<String>,

    /// Limits the number of concurrently proxied connections per client.
    conn_permits: Arc<Semaphore>,

    /// Configured per-client connection cap, retained for per-jump semaphores.
    max_conns: usize,

    /// Maximum number of parallel TCP carrier connections a tunnel may use.
    max_carriers: u16,

    /// Direct-UDP transport tuning brokered to peers.
    udp_tuning: UdpDirectTuning,

    /// Kill switch for the server-computed adaptive traversal plan (plan
    /// Fase 3): when `false`, `UdpPunchV2.plan` is never filled and clients
    /// run their default (Fase 2) check rounds.
    udp_adaptive_plan: bool,

    /// Pending carrier pools, keyed by the per-tunnel token issued in
    /// [`ServerMessage::CarrierToken`]. An extra connection presenting the token
    /// (via [`ClientMessage::JoinCarrier`]) has its substream opener delivered to
    /// whoever registered the token — a public tunnel ([`Server::serve_tunnel`]) or
    /// a secret provider ([`secret::serve_provider`]).
    pending_carriers: PendingCarriers,

    /// Registry of named secret-tunnel providers, keyed by `tcp-secret-id`.
    providers: Registry,

    /// Registry of UDP-capable providers, used to broker direct hole-punched
    /// paths between a provider and a consumer.
    udp_providers: UdpRegistry,

    /// Whether to broker UDP direct paths and run the STUN responder.
    udp: bool,
    /// UDP port for the RFC 5780 ALTERNATE STUN socket, or `0` for ephemeral.
    /// See [`Server::set_stun_alt_port`].
    stun_alt_port: u16,

    /// Pending paired `bore test-udp` sessions, keyed by diagnostic id.
    udp_tests: udp_diagnostic::Registry,

    /// TCP port the control listener binds to.
    control_port: u16,

    /// TLS acceptor for the control connection; `None` means plain TCP.
    tls: Option<TlsAcceptor>,

    /// Path to the control TLS certificate file (retained for cert inspection).
    tls_cert_path: Option<PathBuf>,

    /// The files behind `tls`, when it was given as files.
    tls_source: Option<Arc<crate::transport::ReloadingCert>>,

    /// Public domain advertised for this server (informational).
    bind_domain: Option<String>,

    /// IP address where the control server will bind to.
    bind_addr: IpAddr,

    /// IP address where tunnels will listen on.
    bind_tunnels: IpAddr,

    /// Live registry of connected tunnels, exposed by the admin status page.
    admin: AdminRegistry,

    /// Admin status-page access token. `None` disables the admin page entirely
    /// (and the HTTP detection on the control port), preserving the plain
    /// bore-protocol behaviour.
    admin_token: Option<String>,

    /// Optional HSTS value added to HTTPS control-port HTTP responses.
    control_hsts: Option<String>,

    /// `--require-tls`: refuse plaintext HTTP and plaintext bore on the control
    /// port. Only the `--ssh-gateway` demux accepts them on a TLS-configured
    /// port; without it the TLS acceptor already refuses both.
    require_tls: bool,

    /// Control connections that have not identified themselves yet.
    pre_auth: Arc<preauth::Gate>,

    /// Per-tunnel and per-address connection caps.
    limits: Arc<ConnLimits>,

    /// Explicit capacity for `pre_auth`; `None` = derived in `listen`.
    max_pending: Option<usize>,

    /// Registry of live vhost providers, keyed by subdomain label.
    vhost_registry: VhostRegistry,

    /// SSH jump namespace; `None` keeps every legacy path unchanged.
    ssh_jump_base_domain: Option<String>,

    /// Live native and pure-OpenSSH jump providers, keyed by alias.
    ssh_jump_registry: crate::ssh_jump::SshJumpRegistry,

    /// Native jump direct-path nonces keyed by `jump:<alias>`.
    #[cfg_attr(not(feature = "ssh-gateway"), allow(dead_code))]
    pending_ssh_jump_udp: crate::ssh_jump::PendingSshJumpUdp,

    /// Hot-swappable vhost config; `None` when vhost is not configured.
    vhost_config: Option<vhost::SharedVhostConfig>,

    /// Hot-swappable TLS acceptor for the vhost HTTPS frontend.
    vhost_tls: Arc<std::sync::RwLock<Option<Arc<TlsAcceptor>>>>,

    /// UDP port used by the vhost QUIC direct path.
    vhost_quic_port: u16,

    /// Whether the vhost QUIC port was explicitly overridden. When false, the
    /// default tracks the active vhost frontend port at startup: HTTPS when the
    /// resolved mode serves HTTPS, otherwise HTTP.
    vhost_quic_port_explicit: bool,

    /// Server-issued nonces for live vhost direct-path negotiations.
    pending_vhost_udp: vhost::PendingVhostUdp,

    /// Path to the vhost config file, retained for the hot-reload task.
    vhost_config_path: Option<PathBuf>,

    /// Flag/environment values that every reload of that file must keep.
    vhost_overrides: vhost::VhostOverrides,

    /// Web-transfer room registry; `None` keeps every legacy path unchanged.
    /// Exactly one shared registry per enabled server, built once from the
    /// validated `--web-transfer-*` flags before the first listener binds.
    web_transfer: Option<Arc<crate::web_transfer::WebTransferRegistry>>,

    /// The CONFIGURED web-transfer totals, kept beside the registry so any
    /// config view installed later can be refilled from them (see
    /// `set_config_view`). `None` when the service is disabled, which is what
    /// makes a disabled server publish `null` and never a zero.
    web_transfer_view: Option<WebTransferConfigView>,

    /// Fast link transfer engine; `None` keeps every legacy path unchanged
    /// (I-1). Set at most once by `set_fast_link`.
    fast_link: Option<Arc<crate::fast_link::FastLink>>,

    /// The vhost subdomain label reserved for the fast link transfer service
    /// (D16), shared with [`crate::sshgw::SshGateway`]. Unset when fast link
    /// transfer is disabled.
    reserved_vhost_label: crate::vhost::ReservedVhostLabel,

    /// Registry of live public-tunnel UDP direct paths, keyed by `port:{N}`.
    #[cfg(feature = "udp")]
    public_udp_registry: Arc<DashMap<String, Arc<PublicDirectEntry>>>,

    /// Server-issued nonces for live public UDP direct-path negotiations.
    #[cfg(feature = "udp")]
    pending_public_udp: Arc<DashMap<String, [u8; crate::shared::UDP_NONCE_LEN]>>,

    /// Whether VPN brokering is enabled.
    #[cfg(feature = "vpn")]
    vpn_enabled: bool,
    /// The overlay address pool for VPN (from --vpn-pool).
    #[cfg(feature = "vpn")]
    vpn_pool: Option<crate::vpn_server::VpnPoolHandle>,

    /// Registry of live VPN providers, keyed by VPN link ID.
    #[cfg(feature = "vpn")]
    vpn_providers: crate::vpn_server::VpnRegistry,

    /// Semaphore bounding concurrent VPN links.
    #[cfg(feature = "vpn")]
    vpn_link_permits: Arc<Semaphore>,

    /// How long the VPN broker waits for the listener's UDP candidates after
    /// the connector's offer before sending `UdpUnavailable` (DEC-3).
    #[cfg(feature = "vpn")]
    vpn_punch_timeout: std::time::Duration,

    /// Overlay subnet prefix allocated per hub from --vpn-pool (default 24).
    #[cfg(feature = "vpn")]
    vpn_hub_prefix: u8,

    /// Server startup instant (for uptime calculation).
    started_at: std::time::Instant,

    /// Cumulative bytes sent over all relay tunnels (all time).
    total_tx_bytes: Arc<AtomicU64>,

    /// Cumulative bytes received over all relay tunnels (all time).
    total_rx_bytes: Arc<AtomicU64>,

    /// Authentication / handshake failures.
    auth_failures: Arc<AtomicU64>,

    /// Connection rejections (semaphore exhaustion).
    conn_rejections: Arc<AtomicU64>,

    /// Direct-to-relay fallback count.
    direct_fallbacks: Arc<AtomicU64>,

    /// Server-wide direct-path admission budget (F-13, phase 02.3), or `None`
    /// for the historical behaviour of admitting every authenticated direct
    /// connection. The QUIC connection receive window is a per-connection
    /// CEILING with no aggregate bound, so `tunnels x carriers` of them had no
    /// bound at all: one client with slow readers took 536.8 MiB on a 903 MiB
    /// host and degraded unrelated tunnels. A permit is held for the life of an
    /// admitted connection; a refused one falls back to the warm TCP relay,
    /// which is a path that already exists and is already the faster transport
    /// on a clean network (F-8).
    udp_direct_permits: Option<Arc<Semaphore>>,

    /// How many slots the budget was SIZED for, kept beside the semaphore
    /// because `Semaphore` cannot report its own initial permit count and
    /// `available_permits()` is a live gauge, not a configuration value
    /// (P-11: `/admin/api/v1/config` used to publish the gauge under the
    /// configuration's name, so an operator reading "how many slots did I
    /// configure?" got an answer that changed with load and could read 0 on a
    /// busy server).
    udp_direct_slots_total: Option<usize>,

    /// Direct admissions refused for budget. Counted and logged, never silent —
    /// a number an operator can act on, unlike a silently shrinking window.
    direct_budget_refusals: Arc<AtomicU64>,

    /// Server-side rate sampler: transmitted bytes per second (EWMA over 1s ticks).
    rate_tx_bps: Arc<AtomicU64>,

    /// Server-side rate sampler: received bytes per second (EWMA over 1s ticks).
    rate_rx_bps: Arc<AtomicU64>,

    /// What the same sampler saw in the last 24 hours.
    last_day: Arc<LastDay>,

    /// Serializable snapshot of server startup configuration (sanitized, D11).
    config_view: Arc<crate::admin_views::ConfigView>,

    /// Optional access logger for webserver logs (Phase 2.3).
    access_logger: Option<Arc<crate::weblog::AccessLogger>>,

    /// Shared dropped-record counter for all loggers (Phase 2.3).
    access_logger_dropped: Arc<std::sync::atomic::AtomicU64>,

    /// How long a secret provider/consumer control loop waits for any frame
    /// before reaping the connection (and its admin entry). Defaults to
    /// [`secret::SECRET_CTRL_TIMEOUT`]; lowered by tests to reap fast.
    secret_ctrl_timeout: std::time::Duration,

    /// Native SSH jump provider receive deadline. Separate from secret tunnels
    /// so focused liveness tests never perturb an unrelated registry.
    ssh_jump_ctrl_timeout: std::time::Duration,

    /// Vhost provider receive deadline (F-1). Applied ONLY to a provider that
    /// declared `HelloVhost::ctrl_heartbeat`; a legacy provider is never reaped
    /// (DEC-VE2), because a client that cannot send heartbeats would be killed
    /// every `vhost_ctrl_timeout` while perfectly healthy. Separate from
    /// `secret_ctrl_timeout` so a focused liveness test never perturbs an
    /// unrelated registry.
    vhost_ctrl_timeout: std::time::Duration,

    /// Public tunnel receive deadline (P-4). Applied ONLY to a client that
    /// declared `TunnelOptions::ctrl_heartbeat`; a legacy client is never reaped
    /// (DEC-VE2) — it cannot beat, so a deadline would kill it every 60 s while
    /// perfectly healthy. Separate from the other three so a focused liveness
    /// test never perturbs an unrelated registry.
    public_ctrl_timeout: std::time::Duration,

    /// Floor of the TRANSPORT deadline applied to a client that declared its
    /// heartbeat interval (plan 005, D3): the registration is reaped once its
    /// connection has delivered no byte for
    /// `max(3 x declared, transport_reap_floor)`. Defaults to
    /// [`crate::liveness::TRANSPORT_REAP_FLOOR`]; lowered by tests.
    transport_reap_floor: std::time::Duration,

    /// Who may reach what. `None` without `--firewall-dir`: nothing is asked.
    firewall: Option<Arc<Firewall>>,

    /// Web-transfer owner control receive deadline. Defaults to
    /// [`crate::web_transfer::WEB_TRANSFER_CTRL_TIMEOUT`]; lowered by tests
    /// to reap fast. Separate from the other four so a focused liveness test
    /// never perturbs an unrelated registry.
    web_transfer_ctrl_timeout: std::time::Duration,
    /// Embedded SSH ingress gateway (Phase 4), when enabled via `--ssh-gateway`.
    #[cfg(feature = "ssh-gateway")]
    ssh_gateway: Option<Arc<crate::sshgw::SshGateway>>,
}

/// Seconds since 1970.
fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

impl Server {
    /// Create a new server with a specified minimum port number.
    pub fn new(port_range: RangeInclusive<u16>, secret: Option<&str>) -> Self {
        assert!(!port_range.is_empty(), "must provide at least one port");
        let port_range_str = format!("{}-{}", port_range.start(), port_range.end());
        let udp_defaults = UdpDirectTuning::default();
        let admin = AdminRegistry::default();
        let totals = admin.totals().clone();
        Server {
            port_range,
            conn_permits: Arc::new(Semaphore::new(DEFAULT_MAX_CONNS)),
            max_conns: DEFAULT_MAX_CONNS,
            max_carriers: DEFAULT_MAX_CARRIERS,
            udp_tuning: UdpDirectTuning::default(),
            udp_adaptive_plan: true,
            pending_carriers: Arc::new(DashMap::new()),
            providers: Registry::default(),
            udp_providers: UdpRegistry::default(),
            udp: false,
            stun_alt_port: 0,
            udp_tests: udp_diagnostic::Registry::default(),
            control_port: CONTROL_PORT,
            tls: None,
            tls_cert_path: None,
            tls_source: None,
            bind_domain: None,
            secret: secret.map(str::to_string),
            auth: secret.map(Authenticator::new),
            bind_addr: IpAddr::V4(Ipv4Addr::UNSPECIFIED),
            bind_tunnels: IpAddr::V4(Ipv4Addr::UNSPECIFIED),
            admin,
            admin_token: None,
            control_hsts: Some(DEFAULT_CONTROL_HSTS.to_string()),
            require_tls: false,
            pre_auth: preauth::Gate::new(MAX_PENDING_BEFORE_LISTEN),
            limits: ConnLimits::new(Arc::clone(&totals.conn_rejections)),
            max_pending: None,
            vhost_registry: VhostRegistry::default(),
            ssh_jump_base_domain: None,
            ssh_jump_registry: crate::ssh_jump::SshJumpRegistry::default(),
            pending_ssh_jump_udp: crate::ssh_jump::PendingSshJumpUdp::default(),
            vhost_config: None,
            vhost_tls: Arc::new(std::sync::RwLock::new(None)),
            vhost_quic_port: 443,
            vhost_quic_port_explicit: false,
            pending_vhost_udp: vhost::PendingVhostUdp::default(),
            vhost_config_path: None,
            vhost_overrides: Default::default(),
            web_transfer: None,
            web_transfer_view: None,
            fast_link: None,
            reserved_vhost_label: Arc::new(std::sync::OnceLock::new()),
            #[cfg(feature = "udp")]
            public_udp_registry: Arc::new(DashMap::new()),
            #[cfg(feature = "udp")]
            pending_public_udp: Arc::new(DashMap::new()),
            #[cfg(feature = "vpn")]
            vpn_enabled: false,
            #[cfg(feature = "vpn")]
            vpn_pool: None,
            #[cfg(feature = "vpn")]
            vpn_providers: Arc::new(DashMap::new()),
            #[cfg(feature = "vpn")]
            vpn_link_permits: Arc::new(Semaphore::new(100)),
            #[cfg(feature = "vpn")]
            vpn_punch_timeout: vpn_server::DEFAULT_VPN_PUNCH_TIMEOUT,
            #[cfg(feature = "vpn")]
            vpn_hub_prefix: 24,
            started_at: std::time::Instant::now(),
            total_tx_bytes: Arc::new(AtomicU64::new(0)),
            total_rx_bytes: Arc::new(AtomicU64::new(0)),
            auth_failures: Arc::new(AtomicU64::new(0)),
            conn_rejections: totals.conn_rejections,
            direct_fallbacks: totals.direct_fallbacks,
            udp_direct_permits: None,
            udp_direct_slots_total: None,
            direct_budget_refusals: Arc::new(AtomicU64::new(0)),

            rate_tx_bps: Arc::new(AtomicU64::new(0)),
            rate_rx_bps: Arc::new(AtomicU64::new(0)),
            last_day: Arc::default(),

            config_view: Arc::new(crate::admin_views::ConfigView {
                server_version: crate::FULL_VERSION.to_string(),
                port_range: port_range_str,
                control_port: CONTROL_PORT,
                max_conns: DEFAULT_MAX_CONNS as u32,
                max_conns_per_tunnel: 0,
                max_conns_per_ip: 0,
                max_carriers: DEFAULT_MAX_CARRIERS,
                bind_addr: "0.0.0.0".into(),
                bind_tunnels: "0.0.0.0".into(),
                udp: false,
                udp_socket_send_buffer: None,
                udp_socket_recv_buffer: None,
                // Derived, never restated: three of these were literals that
                // had drifted from the constants they claimed to report (F-6,
                // phase 02.1).
                udp_stream_receive_window: crate::shared::format_iec_size(
                    udp_defaults.stream_receive_window as u64,
                ),
                udp_connection_receive_window: crate::shared::format_iec_size(
                    udp_defaults.connection_receive_window as u64,
                ),
                udp_send_window: crate::shared::format_iec_size(udp_defaults.send_window),
                udp_max_streams: udp_defaults.max_direct_streams,
                // Placeholder: derived live by `admin_api::config`.
                proxy_buffer_size: String::new(),
                direct_quic_keepalive_ms: None,
                direct_quic_idle_ms: None,
                udp_direct_slots: None,
                web_transfer_enabled: false,
                web_transfer_max_rooms: None,
                web_transfer_max_peers: None,
                web_transfer_max_peers_per_room: None,
                web_transfer_max_offers_per_peer: None,
                web_transfer_max_entries_per_offer: None,
                web_transfer_max_offer_bytes: None,
                web_transfer_max_metadata_per_room: None,
                web_transfer_max_metadata_total: None,
                web_transfer_max_transfers_per_peer: None,
                web_transfer_max_relays: None,
                web_transfer_relay_rate_bytes_per_second: None,
                web_transfer_owner_grace_seconds: None,
                web_transfer_stun_count: None,
                web_transfer_base_origin: None,
                fast_link: None,
                bind_domain: None,
                control_hsts: "max-age=31536000".into(),
                #[cfg(feature = "vpn")]
                vpn_enabled: false,
                #[cfg(feature = "vpn")]
                vpn_pool: None,
                #[cfg(feature = "vpn")]
                vpn_max_links: 32,
                #[cfg(feature = "vpn")]
                vpn_hub_prefix: 24,
                #[cfg(feature = "vpn")]
                vpn_punch_timeout: Some(10),
                vhost_enabled: false,
                vhost_base_domain: None,
                vhost_http_port: None,
                vhost_https_port: None,
                vhost_quic_port: None,
                stun_alt_port: Some(0),
                vhost_mode: None,
                vhost_config: None,
                vhost_cert_file: None,
                vhost_default_request_headers: Default::default(),
                vhost_default_response_headers: Default::default(),
                vhost_reservations: Vec::new(),
                tls: false,
                ssh_gateway: false,
                ssh_jump_enabled: false,
                ssh_jump_base_domain: None,
                ssh_jump_classic_auth_required: false,
                ssh_jump_direct_quic_port: None,
                ssh_port: None,
                ssh_advertise_address: None,
                ssh_advertise_port: None,
                ssh_auth_pubkey: false,
                ssh_auth_password: false,
                ssh_banner: false,
                ssh_host_key_file: None,
            }),
            access_logger: None,
            access_logger_dropped: Arc::new(AtomicU64::new(0)),
            secret_ctrl_timeout: crate::secret::SECRET_CTRL_TIMEOUT,
            ssh_jump_ctrl_timeout: crate::secret::SECRET_CTRL_TIMEOUT,
            vhost_ctrl_timeout: crate::secret::SECRET_CTRL_TIMEOUT,
            public_ctrl_timeout: crate::secret::SECRET_CTRL_TIMEOUT,
            transport_reap_floor: crate::liveness::TRANSPORT_REAP_FLOOR,
            web_transfer_ctrl_timeout: crate::web_transfer::WEB_TRANSFER_CTRL_TIMEOUT,
            firewall: None,
            #[cfg(feature = "ssh-gateway")]
            ssh_gateway: None,
        }
    }

    /// Override the secret-tunnel control-loop reap timeout (test hook). The
    /// default ([`secret::SECRET_CTRL_TIMEOUT`], 60 s) is correct in production;
    /// tests lower it to assert the reaper removes a wedged entry quickly.
    pub fn secret_ctrl_timeout(mut self, timeout: std::time::Duration) -> Self {
        self.secret_ctrl_timeout = timeout;
        self
    }

    /// Override native SSH jump provider liveness timeout (tests only).
    pub fn ssh_jump_ctrl_timeout(mut self, timeout: std::time::Duration) -> Self {
        self.ssh_jump_ctrl_timeout = timeout;
        self
    }

    /// Override the vhost provider liveness timeout (tests only). Production
    /// keeps [`secret::SECRET_CTRL_TIMEOUT`] (60 s), comfortably above the
    /// client's 20 s heartbeat.
    pub fn vhost_ctrl_timeout(mut self, timeout: std::time::Duration) -> Self {
        self.vhost_ctrl_timeout = timeout;
        self
    }

    /// Override the public-tunnel liveness timeout (tests only). Production
    /// keeps [`secret::SECRET_CTRL_TIMEOUT`] (60 s), comfortably above the
    /// client's heartbeat.
    pub fn public_ctrl_timeout(mut self, timeout: std::time::Duration) -> Self {
        self.public_ctrl_timeout = timeout;
        self
    }

    /// Override the transport reap floor (tests only). Production keeps
    /// [`crate::liveness::TRANSPORT_REAP_FLOOR`] (15 s).
    pub fn transport_reap_floor(mut self, floor: std::time::Duration) -> Self {
        self.transport_reap_floor = floor;
        self
    }

    /// Override the web-transfer owner control timeout (tests only).
    /// Production keeps [`crate::web_transfer::WEB_TRANSFER_CTRL_TIMEOUT`].
    pub fn web_transfer_ctrl_timeout(mut self, timeout: std::time::Duration) -> Self {
        self.web_transfer_ctrl_timeout = timeout;
        self
    }

    /// Configure the exact base domain used by OpenSSH `direct-tcpip` jump
    /// destinations. Must be called before [`Server::set_ssh_gateway`].
    pub fn set_ssh_jump_base_domain(&mut self, domain: Option<String>) -> Result<()> {
        #[cfg(feature = "ssh-gateway")]
        if self.ssh_gateway.is_some() {
            anyhow::bail!("set SSH jump base domain before enabling the SSH gateway");
        }
        self.ssh_jump_base_domain = domain
            .map(|domain| crate::ssh_jump::validate_base_domain(&domain))
            .transpose()?;
        let view = Arc::make_mut(&mut self.config_view);
        view.ssh_jump_enabled = self.ssh_jump_base_domain.is_some();
        view.ssh_jump_base_domain = self.ssh_jump_base_domain.clone();
        view.ssh_jump_classic_auth_required = self.ssh_jump_base_domain.is_some();
        view.ssh_jump_direct_quic_port =
            self.ssh_jump_base_domain.as_ref().and(view.vhost_quic_port);
        Ok(())
    }

    /// Shared SSH jump registry (used by integration tests and the gateway).
    pub fn ssh_jump_registry(&self) -> crate::ssh_jump::SshJumpRegistry {
        self.ssh_jump_registry.clone()
    }

    /// Get the TCP port the control listener binds to.
    pub fn control_port(&self) -> u16 {
        self.control_port
    }

    /// Set the TCP port the control listener binds to (default [`CONTROL_PORT`]).
    pub fn set_control_port(&mut self, control_port: u16) {
        self.control_port = control_port;
    }

    /// Enable brokering of UDP direct paths and the STUN responder (bound on the
    /// control port over UDP). See [`crate::holepunch`].
    pub fn set_udp(&mut self, udp: bool) {
        self.udp = udp;
    }

    /// Enable TLS on the control connection using the given acceptor.
    pub fn set_tls(&mut self, acceptor: TlsAcceptor) {
        self.tls = Some(acceptor);
    }

    /// Cap the concurrent connections of each vhost and public tunnel (`0` =
    /// no cap, the default).
    pub fn set_max_conns_per_tunnel(&mut self, cap: usize) {
        self.limits.set_per_tunnel(cap);
    }

    /// Cap the concurrent visitor connections of one source address across
    /// vhosts and public tunnels (`0` = no cap, the default).
    pub fn set_max_conns_per_ip(&mut self, cap: usize) {
        self.limits.set_per_ip(cap);
    }

    /// Restrict who may reach what (`--firewall-dir`).
    pub fn set_firewall(&mut self, firewall: Arc<Firewall>) {
        #[cfg(feature = "ssh-gateway")]
        if let Some(gateway) = &self.ssh_gateway {
            gateway.set_firewall(Arc::clone(&firewall));
        }
        self.firewall = Some(firewall);
    }

    pub(crate) fn firewall(&self) -> Option<&Arc<Firewall>> {
        self.firewall.as_ref()
    }

    /// Override how many control connections may be unidentified at once. The
    /// default follows the descriptor limit (see `preauth::capacity`).
    pub fn set_max_pending_connections(&mut self, capacity: usize) {
        self.max_pending = Some(capacity);
    }

    /// Refuse plaintext HTTP and plaintext bore on the control port. Needs TLS
    /// ([`Server::set_tls`]): [`Server::listen`] fails otherwise.
    pub fn set_require_tls(&mut self, require_tls: bool) {
        self.require_tls = require_tls;
    }

    /// Serve TLS on the control port with the certificate and key in these files,
    /// which are followed: a renewed pair is served without a restart.
    pub fn set_tls_files(&mut self, cert_file: PathBuf, key_file: PathBuf) -> Result<()> {
        let source = crate::transport::ReloadingCert::load(cert_file.clone(), key_file)?;
        self.set_tls(source.acceptor()?);
        self.set_tls_cert_path(Some(cert_file));
        self.tls_source = Some(source);
        Ok(())
    }

    /// Set the path to the control TLS certificate file.
    pub fn set_tls_cert_path(&mut self, path: Option<PathBuf>) {
        self.tls_cert_path = path;
    }

    /// Set the public domain advertised for this server (informational).
    pub fn set_bind_domain(&mut self, domain: String) {
        self.bind_domain = Some(domain);
    }

    /// Set the maximum number of concurrently proxied connections held per client
    /// connection at once. See [`DEFAULT_MAX_CONNS`].
    pub fn set_max_conns(&mut self, max_conns: usize) {
        self.conn_permits = Arc::new(Semaphore::new(max_conns));
        self.max_conns = max_conns;
    }

    /// Set the maximum number of parallel TCP carrier connections a single tunnel
    /// may use for its data path (the cap on a client's `carriers` request). See
    /// [`DEFAULT_MAX_CARRIERS`].
    pub fn set_max_carriers(&mut self, max_carriers: u16) {
        self.max_carriers = max_carriers;
    }

    /// Enable the web-transfer service from an already-validated config.
    /// Builds exactly one shared room registry and records the CONFIGURED
    /// totals the admin config view publishes (live gauges are metrics and
    /// are never conflated with them, P-11).
    pub fn set_web_transfer(
        &mut self,
        config: crate::web_transfer::WebTransferConfig,
    ) -> anyhow::Result<()> {
        let origin = config.base_url.origin().to_string();
        let limits = config.limits;
        // A COUNT, never the list: the admin view has no reason to publish
        // which STUN servers a deployment brokers to browsers.
        let stun_count = config.ice.servers.len() as u64;
        let registry = crate::web_transfer::WebTransferRegistry::new(config)
            .map_err(|e| anyhow::anyhow!("invalid web-transfer config: {e}"))?;
        self.web_transfer = Some(Arc::new(registry));
        self.web_transfer_view = Some(WebTransferConfigView {
            origin,
            limits,
            stun_count,
        });
        let totals = self.web_transfer_view.clone();
        if let Some(totals) = totals {
            totals.apply(Arc::make_mut(&mut self.config_view));
        }
        Ok(())
    }

    /// Shared web-transfer room registry, or `None` when disabled.
    pub fn web_transfer(&self) -> Option<Arc<crate::web_transfer::WebTransferRegistry>> {
        self.web_transfer.clone()
    }

    /// The live vhost base domain (e.g. `bore.mydomain.com`), or `None` when
    /// the vhost frontend is not configured.
    pub fn vhost_base_domain(&self) -> Option<String> {
        self.vhost_config
            .as_ref()
            .map(|cfg| cfg.read().unwrap().base_domain.clone())
    }

    /// Enable the fast link transfer service from an already-validated
    /// configuration (D20). Requires the vhost frontend, HTTPS on either the
    /// vhost frontend or the control port, and a host distinct from the
    /// web-transfer origin; reserves the vhost label against native and SSH
    /// registrations (D16) and refuses a second call.
    pub fn set_fast_link(&mut self, config: crate::fast_link::FastLinkConfig) -> Result<()> {
        if self.vhost_config.is_none() {
            anyhow::bail!(
                "fast link transfer requires the vhost frontend (--vhost-config or --vhost-base-domain)"
            );
        }

        // A loaded vhost certificate is not enough on its own: `mode: http`
        // keeps the HTTPS frontend closed, and an HTTPS port equal to the
        // control port is served by the control port's own TLS (unified
        // topology, `listen`). A fast host reachable only over plain HTTP
        // could never serve a single upload (D9).
        let control_port = self.control_port;
        let vhost_https = self.vhost_tls.read().unwrap().is_some()
            && self.vhost_config.as_ref().is_some_and(|cfg| {
                let cfg = cfg.read().unwrap();
                cfg.https_port != control_port
                    && vhost::resolve_mode(&cfg, vhost::cert_present(&cfg))
                        .is_ok_and(|mode| mode.serves_https())
            });
        if !vhost_https && self.tls.is_none() {
            anyhow::bail!(
                "fast link transfer requires HTTPS: configure --vhost-cert-file/--vhost-key-file or the control port --cert-file/--key-file"
            );
        }

        if let Some(web_transfer) = &self.web_transfer {
            if web_transfer_http::host_matches_authority(
                &config.host,
                &web_transfer.config().base_url,
            ) {
                let host = &config.host;
                anyhow::bail!(
                    "fast link transfer host '{host}' is also the web transfer origin; use a different label"
                );
            }
        }

        self.reserved_vhost_label
            .set(config.label.clone())
            .map_err(|_| anyhow::anyhow!("fast link transfer is already configured"))?;

        let mut fast = crate::fast_link::FastLink::new(
            config,
            Arc::clone(&self.total_rx_bytes),
            Arc::clone(&self.total_tx_bytes),
        );
        // Plain-HTTP requests are redirected to the listener that actually
        // terminates TLS for the fast host: the dedicated vhost HTTPS
        // frontend when it serves, the control port otherwise.
        let https_port = match &self.vhost_config {
            Some(cfg) if vhost_https => cfg.read().unwrap().https_port,
            _ => self.control_port,
        };
        fast.set_https_port(https_port);
        self.fast_link = Some(Arc::new(fast));
        Ok(())
    }

    /// Shared fast link transfer engine, or `None` when disabled.
    pub fn fast_link(&self) -> Option<Arc<crate::fast_link::FastLink>> {
        self.fast_link.clone()
    }

    /// Set the direct-UDP transport tuning brokered to peers.
    pub fn set_udp_tuning(&mut self, udp_tuning: UdpDirectTuning) {
        self.udp_tuning = udp_tuning;
    }

    /// The direct-UDP transport tuning actually in force.
    ///
    /// Needed because `--udp-memory-budget` DERIVES the three flow-control
    /// windows from one number after the CLI values were already snapshotted
    /// into `ConfigView`: without this the admin API reported the requested
    /// windows while the server ran the derived ones.
    pub fn udp_tuning(&self) -> UdpDirectTuning {
        self.udp_tuning
    }

    /// Enable/disable the server-computed adaptive traversal plan (plan
    /// Fase 3 kill switch, `--no-udp-adaptive-plan`). Off ⇒ `UdpPunchV2.plan`
    /// stays `None` and clients keep their default check rounds.
    pub fn set_udp_adaptive_plan(&mut self, enabled: bool) {
        self.udp_adaptive_plan = enabled;
    }

    /// Set the IP address where the control server will bind to.
    pub fn set_bind_addr(&mut self, bind_addr: IpAddr) {
        self.bind_addr = bind_addr;
    }

    /// Set the IP address where tunnels will listen on.
    pub fn set_bind_tunnels(&mut self, bind_tunnels: IpAddr) {
        self.bind_tunnels = bind_tunnels;
    }

    /// Enable the admin status page on the control port, guarded by `token`.
    /// `None` (the default) leaves it disabled.
    pub fn set_admin_token(&mut self, token: Option<String>) {
        self.admin_token = token;
    }

    /// Update the server configuration view (called from main.rs after
    /// construction).
    ///
    /// The web-transfer totals are RE-APPLIED from the enabled service, so the
    /// order of `set_web_transfer` and this call cannot matter. It mattered:
    /// `main.rs` enables the service first and installs its own view later,
    /// so a view built from the CLI values — which do not know the resolved
    /// limits — silently replaced every total with `null` and the enabled bit
    /// with `false`. Every Rust test passed because a test builds its
    /// `Server` directly and never installs a second view, so a real server
    /// reported "web transfer is off" while serving it. Do not "simplify"
    /// this back to a plain assignment.
    pub fn set_config_view(&mut self, view: crate::admin_views::ConfigView) {
        self.config_view = Arc::new(view);
        let totals = self.web_transfer_view.clone();
        if let Some(totals) = totals {
            totals.apply(Arc::make_mut(&mut self.config_view));
        }
    }

    /// Retrieve the server configuration view.
    pub fn config_view(&self) -> Arc<crate::admin_views::ConfigView> {
        Arc::clone(&self.config_view)
    }

    /// Server uptime in seconds.
    pub fn uptime_secs(&self) -> u64 {
        self.started_at.elapsed().as_secs()
    }

    /// Connections open right now, in every tunnel and vhost.
    pub(crate) fn active_connections(&self) -> usize {
        let vhosts = self.vhost_registry.iter();
        let vhosts: usize = vhosts
            .map(|vhost| vhost.active.load(Ordering::Relaxed))
            .sum();
        self.admin.active_connections() + vhosts
    }

    /// The places of `--max-conns`: those taken now, and all of them.
    pub(crate) fn conn_slots(&self) -> (usize, usize) {
        let free = self.conn_permits.available_permits();
        (self.max_conns.saturating_sub(free), self.max_conns)
    }

    /// The last 24 hours, a quarter of an hour at a time. Empty without the
    /// admin page: nobody could look at it.
    pub(crate) fn last_day(&self) -> Vec<Quarter> {
        self.last_day.quarters()
    }

    /// Cumulative bytes sent to visitors by all tunnels.
    pub fn total_tx_bytes(&self) -> u64 {
        self.total_tx_bytes.load(Ordering::Relaxed)
    }

    /// Cumulative bytes received from visitors by all tunnels.
    pub fn total_rx_bytes(&self) -> u64 {
        self.total_rx_bytes.load(Ordering::Relaxed)
    }

    /// Server-side transmitted bytes per second (1s EWMA sampler).
    pub fn rate_tx_bps(&self) -> u64 {
        self.rate_tx_bps.load(Ordering::Relaxed)
    }

    /// Server-side received bytes per second (1s EWMA sampler).
    pub fn rate_rx_bps(&self) -> u64 {
        self.rate_rx_bps.load(Ordering::Relaxed)
    }

    /// Shared atomic for accumulating sent bytes (used by relay code).
    pub fn total_tx_bytes_atomic(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.total_tx_bytes)
    }

    /// Shared atomic for accumulating received bytes (used by relay code).
    pub fn total_rx_bytes_atomic(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.total_rx_bytes)
    }

    /// Authentication / handshake failures.
    pub fn auth_failures(&self) -> u64 {
        self.auth_failures.load(Ordering::Relaxed)
    }

    /// Connection rejections (semaphore exhaustion).
    pub fn conn_rejections(&self) -> u64 {
        self.conn_rejections.load(Ordering::Relaxed)
    }

    /// Direct admissions refused because the server-wide direct-path memory
    /// budget was full (phase 02.3). Each refusal is one carrier that took the
    /// warm TCP relay instead; no request fails.
    pub fn direct_budget_refusals(&self) -> u64 {
        self.direct_budget_refusals.load(Ordering::Relaxed)
    }

    /// Pin the UDP port of the RFC 5780 ALTERNATE STUN socket.
    ///
    /// `0` (the default) takes an ephemeral port, which is the right answer
    /// almost always: the socket only ever SENDS — it answers a client that
    /// asked for its response from "the other port" — and the client learns
    /// the address from the datagram's own source, never from configuration.
    /// Pinning exists for the deployment whose EGRESS firewall is allow-listed
    /// by source port, where an ephemeral port would silently make every
    /// filtering probe read as a restrictive NAT.
    pub fn set_stun_alt_port(&mut self, port: u16) {
        self.stun_alt_port = port;
        let view = Arc::make_mut(&mut self.config_view);
        view.stun_alt_port = Some(port);
    }

    /// Apply a server-wide direct-path memory budget. `None` restores the
    /// unbounded historical behaviour. Sizing comes from
    /// [`UdpDirectTuning::from_memory_budget`], whose slot count is the exact
    /// aggregate bound; this setter takes the already-derived slot count so the
    /// caller can also report the plan's shortfall to the operator.
    pub fn set_udp_direct_slots(&mut self, slots: Option<usize>) {
        self.udp_direct_permits = slots.map(|n| Arc::new(Semaphore::new(n.max(1))));
        self.udp_direct_slots_total = slots.map(|n| n.max(1));
    }

    /// Shared handle to the budget-refusal counter, so a test (or an embedder)
    /// can observe refusals after the server has been moved into `listen`.
    pub fn direct_budget_refusals_atomic(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.direct_budget_refusals)
    }

    /// Direct-path admission slots the budget was SIZED for, if one was
    /// applied. This is the configuration value and does not move with load —
    /// see [`Server::udp_direct_slots_available`] for the live gauge.
    pub fn udp_direct_slots(&self) -> Option<usize> {
        self.udp_direct_slots_total
    }

    /// The admission semaphore itself, for tests that need to hold permits.
    #[cfg(test)]
    pub(crate) fn udp_direct_permits_for_test(&self) -> Option<Arc<Semaphore>> {
        self.udp_direct_permits.clone()
    }

    /// Direct-path admission slots still FREE right now, if a budget was
    /// applied. A live gauge: it drops as connections are admitted and rises
    /// as they close, so it belongs on `/admin/api/v1/metrics` beside
    /// `direct_budget_refusals` and never in the config view.
    pub fn udp_direct_slots_available(&self) -> Option<usize> {
        self.udp_direct_permits
            .as_ref()
            .map(|s| s.available_permits())
    }

    /// Direct-to-relay fallback count.
    pub fn direct_fallbacks(&self) -> u64 {
        self.direct_fallbacks.load(Ordering::Relaxed)
    }

    /// Shared atomic for auth failures (used by auth code).
    pub fn auth_failures_atomic(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.auth_failures)
    }

    /// Shared atomic for connection rejections (used by semaphore code).
    pub fn conn_rejections_atomic(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.conn_rejections)
    }

    /// Shared atomic for direct fallbacks (used by direct path code).
    pub fn direct_fallbacks_atomic(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.direct_fallbacks)
    }

    /// Set the HSTS value served on HTTPS control-port HTTP responses.
    /// Pass `off`, `false`, `none`, or an empty string to disable it.
    pub fn set_control_hsts(&mut self, hsts: &str) {
        let value = hsts.trim();
        self.control_hsts = if value.is_empty()
            || value.eq_ignore_ascii_case("off")
            || value.eq_ignore_ascii_case("false")
            || value.eq_ignore_ascii_case("none")
        {
            None
        } else {
            Some(value.to_string())
        };
    }

    /// Set the UDP port of the SHARED QUIC direct endpoint.
    ///
    /// Despite the name (kept for wire/flag compatibility) this is not a
    /// vhost-only setting: the one endpoint serves vhost subdomains, public
    /// tunnels (`port:N`) and SSH jump hosts (`jump:<alias>`), and it is bound
    /// whenever the server runs with `--udp`, with or without a vhost config.
    pub fn set_vhost_quic_port(&mut self, port: u16) {
        self.vhost_quic_port = port;
        self.vhost_quic_port_explicit = true;
        let view = Arc::make_mut(&mut self.config_view);
        view.vhost_quic_port = Some(port);
        if view.ssh_jump_enabled {
            view.ssh_jump_direct_quic_port = Some(port);
        }
    }

    fn default_vhost_quic_port(cfg: &vhost::VhostConfig) -> u16 {
        let mode =
            vhost::resolve_mode(cfg, vhost::cert_present(cfg)).unwrap_or(vhost::VhostMode::Http);
        if mode.serves_https() {
            cfg.https_port
        } else {
            cfg.http_port
        }
    }

    /// Shared handle to the live tunnel registry (for the admin status page).
    pub fn admin_registry(&self) -> AdminRegistry {
        self.admin.clone()
    }

    /// Shared handle to the live vhost registry.
    pub fn vhost_registry(&self) -> VhostRegistry {
        self.vhost_registry.clone()
    }

    /// Get the vhost configuration (if set).
    pub fn vhost_config(&self) -> Option<vhost::SharedVhostConfig> {
        self.vhost_config.clone()
    }

    /// Whether TLS is enabled on the vhost HTTPS frontend.
    pub fn vhost_has_tls(&self) -> bool {
        self.vhost_tls.read().unwrap().is_some()
    }

    /// Shared handle to the live VPN provider registry (cfg vpn).
    #[cfg(feature = "vpn")]
    pub fn vpn_providers(&self) -> crate::vpn_server::VpnRegistry {
        Arc::clone(&self.vpn_providers)
    }

    /// Get the path to the control TLS certificate file (if set).
    pub fn tls_cert_path(&self) -> Option<&PathBuf> {
        self.tls_cert_path.as_ref()
    }

    /// Whether TLS is enabled on the control port.
    pub fn is_tls(&self) -> bool {
        self.tls.is_some()
    }

    /// Get the SSH gateway instance, if enabled.
    #[cfg(feature = "ssh-gateway")]
    pub fn ssh_gateway(&self) -> Option<Arc<crate::sshgw::SshGateway>> {
        self.ssh_gateway.clone()
    }

    /// Whether UDP direct-path brokering is enabled.
    pub fn is_udp(&self) -> bool {
        self.udp
    }

    /// Whether VPN brokering is enabled (cfg vpn).
    #[cfg(feature = "vpn")]
    pub fn is_vpn_enabled(&self) -> bool {
        self.vpn_enabled
    }

    /// Whether VPN brokering is enabled (non-vpn always returns false).
    #[cfg(not(feature = "vpn"))]
    pub fn is_vpn_enabled(&self) -> bool {
        false
    }

    /// Clone the public-tunnel UDP direct registry handle. Call before
    /// [`Server::listen`] (which consumes `self`) to observe per-tunnel direct
    /// QUIC usage afterwards (carrier count / `direct_stream_opens`).
    #[cfg(feature = "udp")]
    pub fn public_udp_registry(&self) -> PublicUdpRegistry {
        Arc::clone(&self.public_udp_registry)
    }

    /// Number of direct QUIC streams opened for a public tunnel UDP path.
    /// Returns 0 if the tunnel is not found or not using UDP.
    #[cfg(feature = "udp")]
    pub fn public_direct_stream_opens(&self, public_port: u16) -> u64 {
        let key = format!("port:{public_port}");
        self.public_udp_registry
            .get(&key)
            .map(|entry| entry.direct_stream_opens.load(Ordering::Relaxed))
            .unwrap_or(0)
    }

    /// Number of live QUIC carriers for a public tunnel UDP direct path.
    /// Returns 0 if the tunnel is not found or not using UDP.
    #[cfg(feature = "udp")]
    pub fn public_direct_carriers(&self, public_port: u16) -> usize {
        let key = format!("port:{public_port}");
        self.public_udp_registry
            .get(&key)
            .map(|entry| entry.direct.len())
            .unwrap_or(0)
    }

    /// Per-tunnel direct-path observability for a public tunnel, in ONE lookup:
    /// `(successful stream opens, fallbacks to the relay, live QUIC carriers,
    /// transport the last proxied connection actually used)`.
    ///
    /// `None` when this port has no direct path registered (the tunnel did not
    /// ask for `--udp`, or the server has UDP disabled). Exists because the
    /// server-wide `direct_fallbacks` metric cannot answer the question an
    /// operator actually asks — "is THIS tunnel on QUIC right now?" — which is
    /// the same gap `VhostEntry::last_path` closed for vhost (phase 05.3).
    #[cfg(feature = "udp")]
    pub fn public_direct_stats(&self, public_port: u16) -> Option<PublicDirectStats> {
        let key = format!("port:{public_port}");
        self.public_udp_registry
            .get(&key)
            .map(|entry| PublicDirectStats {
                stream_opens: entry.direct_stream_opens.load(Ordering::Relaxed),
                fallbacks: entry.direct_fallbacks.load(Ordering::Relaxed),
                carriers: entry.direct.len(),
                last_path: entry.last_path.load(Ordering::Relaxed),
                refused: entry.direct.why_empty(),
            })
    }

    /// Enable the vhost frontend with the given config.
    ///
    /// Loads the config once at startup; the hot-reload task updates it later.
    /// Returns an error if the mode requires a cert that is not present.
    pub fn set_vhost(&mut self, cfg: vhost::VhostConfig) -> Result<()> {
        use crate::transport;
        use crate::vhost::{cert_present, resolve_mode};
        use std::sync::RwLock;

        let cert_present = cert_present(&cfg);
        let _ = resolve_mode(&cfg, cert_present)?; // fail fast on bad mode+cert combo

        // Load TLS if cert+key are present.
        let tls_acceptor: Option<Arc<TlsAcceptor>> = if cert_present {
            let cert = cfg.cert_file.as_ref().unwrap();
            let key = cfg.key_file.as_ref().unwrap();
            let acceptor = transport::load_server_tls(
                cert.to_str().unwrap_or_default(),
                key.to_str().unwrap_or_default(),
            )
            .map(Arc::new)?;
            Some(acceptor)
        } else {
            None
        };

        let shared_cfg = Arc::new(RwLock::new(Arc::new(cfg)));
        let shared_tls = Arc::new(RwLock::new(tls_acceptor));
        if !self.vhost_quic_port_explicit {
            self.vhost_quic_port =
                Self::default_vhost_quic_port(shared_cfg.read().unwrap().as_ref());
        }
        self.vhost_config = Some(shared_cfg);
        self.vhost_tls = shared_tls;
        Ok(())
    }

    /// Store the path to the vhost config file so the hot-reload task can poll
    /// it, with the overrides already applied to the config given to
    /// [`Server::set_vhost`].
    pub fn set_vhost_config_path(&mut self, path: PathBuf, overrides: vhost::VhostOverrides) {
        self.vhost_config_path = Some(path);
        self.vhost_overrides = overrides;
    }

    /// Set the access logger (Phase 2.3 — server-side integration).
    pub fn set_webserver_log(
        &mut self,
        dir: Option<PathBuf>,
        max_files: usize,
        max_file_size_mb: u64,
    ) -> Result<()> {
        match crate::weblog::AccessLogConfig::from_flags(dir, max_files, max_file_size_mb)? {
            Some(cfg) => {
                self.access_logger = Some(Arc::new(crate::weblog::AccessLogger::new(cfg)));
            }
            None => {
                self.access_logger = None;
            }
        }
        Ok(())
    }

    /// Enable VPN brokering.
    #[cfg(feature = "vpn")]
    pub fn set_vpn(&mut self, enabled: bool) {
        self.vpn_enabled = enabled;
    }

    /// Set the overlay address pool for VPN (from --vpn-pool).
    #[cfg(feature = "vpn")]
    pub fn set_vpn_pool(&mut self, pool: crate::shared::Ipv4Net) -> Result<()> {
        let p = vpn_server::VpnPool::new(pool)?;
        self.vpn_pool = Some(Arc::new(std::sync::Mutex::new(p)));
        Ok(())
    }

    /// Set the maximum number of concurrent VPN links.
    #[cfg(feature = "vpn")]
    pub fn set_vpn_max_links(&mut self, max: usize) {
        self.vpn_link_permits = Arc::new(Semaphore::new(max));
    }

    /// Override the broker's wait for the listener's UDP candidates (DEC-3).
    /// Intended for tests; production uses [`vpn_server::DEFAULT_VPN_PUNCH_TIMEOUT`].
    #[cfg(feature = "vpn")]
    pub fn set_vpn_punch_timeout(&mut self, timeout: std::time::Duration) {
        self.vpn_punch_timeout = timeout;
    }

    /// Set the overlay subnet prefix allocated per hub from --vpn-pool (default 24).
    #[cfg(feature = "vpn")]
    pub fn set_vpn_hub_prefix(&mut self, prefix: u8) {
        self.vpn_hub_prefix = prefix;
    }

    /// Enable the embedded SSH ingress gateway. Builds it from clones of this
    /// server's own registries and helpers (never re-derived) so it shares
    /// the exact same tunnel-serving state as the native accept paths.
    #[cfg(feature = "ssh-gateway")]
    pub fn set_ssh_gateway(&mut self, config: crate::sshgw::SshGatewayConfig) -> Result<()> {
        let view_port = config.port;
        let view_address = config.advertise_address.clone();
        let view_advertise_port = config.advertise_port;
        let view_pubkey = config.authorized_keys_dir.is_some();
        let view_password = config.passwords_file.is_some();
        let view_banner = config.banner.is_some();
        let view_host_key = Some(config.host_key_file.to_string_lossy().to_string());
        let gateway = crate::sshgw::SshGateway::new(
            config,
            self.providers.clone(),
            self.vhost_registry.clone(),
            self.ssh_jump_registry.clone(),
            self.pending_ssh_jump_udp.clone(),
            self.ssh_jump_base_domain.clone(),
            self.vhost_config.clone(),
            self.admin.clone(),
            Arc::clone(&self.conn_permits),
            self.port_range.clone(),
            self.bind_tunnels,
            Arc::clone(&self.total_rx_bytes),
            Arc::clone(&self.total_tx_bytes),
            Arc::clone(&self.conn_rejections),
            self.tls.clone(),
            self.bind_domain.clone(),
            Arc::clone(&self.reserved_vhost_label),
        )?;
        let gateway = gateway.with_limits(Arc::clone(&self.limits));
        if let Some(firewall) = &self.firewall {
            gateway.set_firewall(Arc::clone(firewall));
        }
        self.ssh_gateway = Some(Arc::new(gateway));
        let view = Arc::make_mut(&mut self.config_view);
        view.ssh_gateway = true;
        view.ssh_port = view_port;
        view.ssh_advertise_address = view_address;
        view.ssh_advertise_port = view_advertise_port;
        view.ssh_auth_pubkey = view_pubkey;
        view.ssh_auth_password = view_password;
        view.ssh_banner = view_banner;
        view.ssh_host_key_file = view_host_key;
        Ok(())
    }

    /// Start the server, listening for new connections.
    pub async fn listen(self) -> Result<()> {
        if self.require_tls && self.tls.is_none() {
            bail!("--require-tls needs TLS on the control port: set --cert-file and --key-file");
        }
        // Nothing holds a `--max-conns` permit yet, so the available count IS
        // the configured bound.
        let capacity = self.max_pending.unwrap_or_else(|| {
            preauth::capacity(
                self.conn_permits.available_permits(),
                crate::fdlimit::soft_limit(),
            )
        });
        self.pre_auth.set_capacity(capacity);
        if let Some(source) = self.tls_source.clone() {
            tokio::spawn(source.watch(Duration::from_secs(2)));
        }
        let this = Arc::new(self);
        let listener = bind_startup_listener("control", this.bind_addr, this.control_port).await?;
        info!(
            addr = ?this.bind_addr,
            port = this.control_port,
            domain = ?this.bind_domain,
            tls = this.tls.is_some(),
            udp = this.udp,
            "server listening"
        );

        // Server-side TX/RX rate sampler (admin metrics). Samples the global byte
        // counters on a fixed 1 s tick and stores an EWMA-smoothed bytes/sec into
        // `rate_tx_bps`/`rate_rx_bps`, so the admin API reports an instantaneous rate
        // that does not depend on the client's poll cadence or wall clock (the old
        // client-side two-poll delta showed 0 on idle 30 s intervals). Only spawned
        // when the admin status page is enabled; it runs for the server's lifetime
        // (`this` is owned by the process; unit tests never enter `listen`).
        if this.admin_token.is_some() {
            let tx_total = Arc::clone(&this.total_tx_bytes);
            let rx_total = Arc::clone(&this.total_rx_bytes);
            let tx_rate = Arc::clone(&this.rate_tx_bps);
            let rx_rate = Arc::clone(&this.rate_rx_bps);
            let server = Arc::downgrade(&this);
            let firewall = this.firewall.as_ref();
            if let Some(dir) = firewall.and_then(|firewall| firewall.log_dir()) {
                this.last_day.keep_in(dir, unix_now());
            }
            tokio::spawn(async move {
                const TICK_MS: u64 = 1000;
                let mut last_save = tokio::time::Instant::now();
                let mut ticker = interval(std::time::Duration::from_millis(TICK_MS));
                ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
                let mut prev_tx = tx_total.load(Ordering::Relaxed);
                let mut prev_rx = rx_total.load(Ordering::Relaxed);
                // Consume the immediate first tick (no delta yet).
                ticker.tick().await;
                // Light EWMA (α = 0.5): smoothed = raw/2 + previous/2 (overflow-safe).
                let smooth = |raw: u64, slot: &Arc<AtomicU64>| {
                    let prev = slot.load(Ordering::Relaxed);
                    slot.store((raw / 2).saturating_add(prev / 2), Ordering::Relaxed);
                };
                loop {
                    ticker.tick().await;
                    let Some(server) = server.upgrade() else {
                        return;
                    };
                    let cur_tx = tx_total.load(Ordering::Relaxed);
                    let cur_rx = rx_total.load(Ordering::Relaxed);
                    smooth(compute_rate_bps(prev_tx, cur_tx, TICK_MS), &tx_rate);
                    smooth(compute_rate_bps(prev_rx, cur_rx, TICK_MS), &rx_rate);
                    server.last_day.add(
                        unix_now(),
                        cur_tx.saturating_sub(prev_tx),
                        cur_rx.saturating_sub(prev_rx),
                        server.active_connections() as u64,
                    );
                    if last_save.elapsed() >= LAST_DAY_SAVED_EVERY {
                        last_save = tokio::time::Instant::now();
                        let last_day = Arc::clone(&server.last_day);
                        tokio::task::spawn_blocking(move || last_day.save());
                    }
                    prev_tx = cur_tx;
                    prev_rx = cur_rx;
                }
            });
        }

        // When vhost is configured, spawn the HTTP and/or HTTPS frontend listeners.
        if let Some(cfg_arc) = &this.vhost_config {
            let cfg = cfg_arc.read().unwrap().clone();
            let mode = vhost::resolve_mode(&cfg, vhost::cert_present(&cfg))
                .unwrap_or(vhost::VhostMode::Http);
            // In the unified topology the control port doubles as the vhost frontend
            // (it routes HTTP by Host). When a configured frontend port equals the
            // control port, skip the standalone listener so the two don't fight over
            // the same bind ("address in use"); the control port serves it instead.
            let http_unified = cfg.http_port == this.control_port;
            let https_unified = cfg.https_port == this.control_port;
            if http_unified || https_unified {
                info!(
                    control_port = this.control_port,
                    "vhost served on the control port (unified); skipping the duplicate frontend listener"
                );
            }
            if mode.serves_http() && !http_unified {
                let http_listener =
                    bind_startup_listener("vhost HTTP frontend", this.bind_tunnels, cfg.http_port)
                        .await?;
                let port = http_listener.local_addr()?.port();
                info!(port, "vhost HTTP frontend listening");
                let this2 = Arc::clone(&this);
                tokio::spawn(async move {
                    loop {
                        match http_listener.accept().await {
                            Ok((stream, addr)) => {
                                tune_tcp(&stream);
                                let this3 = Arc::clone(&this2);
                                let grx = Arc::clone(&this3.total_rx_bytes);
                                let gtx = Arc::clone(&this3.total_tx_bytes);
                                let access_logger = this3.access_logger.clone();
                                let access_logger_dropped =
                                    Arc::clone(&this3.access_logger_dropped);
                                let gate = Arc::clone(&this3.pre_auth);
                                let rejections = Arc::clone(&this3.conn_rejections);
                                let connection = async move {
                                    if let Err(e) = vhost::handle_http(
                                        stream,
                                        addr,
                                        &this3.vhost_registry,
                                        &this3.vhost_config,
                                        mode,
                                        grx,
                                        gtx,
                                        vhost::LogContext {
                                            logger: access_logger,
                                            dropped: access_logger_dropped,
                                        },
                                        this3.fast_link.clone(),
                                        this3.admission(),
                                        this3.firewall.clone(),
                                    )
                                    .await
                                    {
                                        trace!(%e, "vhost http connection closed");
                                    }
                                };
                                tokio::spawn(async move {
                                    if gate.run(connection).await {
                                        note_eviction(&rejections);
                                    }
                                });
                            }
                            Err(err) => warn!(%err, "vhost HTTP accept error"),
                        }
                    }
                });
            }
            if mode.serves_https() && !https_unified {
                let https_listener = bind_startup_listener(
                    "vhost HTTPS frontend",
                    this.bind_tunnels,
                    cfg.https_port,
                )
                .await?;
                let port = https_listener.local_addr()?.port();
                info!(port, "vhost HTTPS frontend listening");
                let this2 = Arc::clone(&this);
                tokio::spawn(async move {
                    loop {
                        match https_listener.accept().await {
                            Ok((stream, addr)) => {
                                tune_tcp(&stream);
                                let this3 = Arc::clone(&this2);
                                let grx = Arc::clone(&this3.total_rx_bytes);
                                let gtx = Arc::clone(&this3.total_tx_bytes);
                                let access_logger = this3.access_logger.clone();
                                let access_logger_dropped =
                                    Arc::clone(&this3.access_logger_dropped);
                                let gate = Arc::clone(&this3.pre_auth);
                                let rejections = Arc::clone(&this3.conn_rejections);
                                let connection = async move {
                                    if let Err(e) = vhost::handle_https(
                                        stream,
                                        addr,
                                        &this3.vhost_registry,
                                        &this3.vhost_config,
                                        &this3.vhost_tls,
                                        grx,
                                        gtx,
                                        vhost::LogContext {
                                            logger: access_logger,
                                            dropped: access_logger_dropped,
                                        },
                                        this3.fast_link.clone(),
                                        this3.admission(),
                                        this3.firewall.clone(),
                                    )
                                    .await
                                    {
                                        trace!(%e, "vhost https connection closed");
                                    }
                                };
                                tokio::spawn(async move {
                                    if gate.run(connection).await {
                                        note_eviction(&rejections);
                                    }
                                });
                            }
                            Err(err) => warn!(%err, "vhost HTTPS accept error"),
                        }
                    }
                });
            }

            // Hot-reload task: poll config + cert mtimes every 2s.
            let this2 = Arc::clone(&this);
            tokio::spawn(vhost::run_reload_task(
                this2.vhost_config.clone(),
                this2.vhost_tls.clone(),
                this2.vhost_config_path.clone(),
                this2.vhost_overrides.clone(),
            ));
        }

        // When UDP direct paths are enabled, run a STUN responder on the control
        // port over UDP so clients can discover their reflexive address without
        // any external infrastructure.
        if this.udp {
            if direct_udp_collides_with_stun(this.control_port, this.vhost_quic_port) {
                warn!(
                    control_port = this.control_port,
                    direct_port = this.vhost_quic_port,
                    "shared direct QUIC endpoint collides with the STUN UDP socket; choose distinct internal UDP ports"
                );
            }
            match tokio::net::UdpSocket::bind((this.bind_addr, this.control_port)).await {
                Ok(udp) => {
                    // The ALTERNATE socket is what makes this server able to
                    // answer the FILTERING question (RFC 5780 §4.4): a
                    // CHANGE-REQUEST is answered from it, so the datagram
                    // reaches the client from an address the client never
                    // wrote to. Mapping alone does not decide whether a direct
                    // path is possible — `eim:adf` and `eim:apdf` differ in
                    // filtering ONLY and only the first reaches a symmetric
                    // peer (`scripts/udp_nat_netns_test.sh`).
                    //
                    // Failing to bind it is NOT fatal and is deliberately a
                    // single info line: the server keeps serving reflexive
                    // addresses exactly as before, and clients report their
                    // filtering as `unknown` rather than guessing.
                    let alt =
                        match tokio::net::UdpSocket::bind((this.bind_addr, this.stun_alt_port))
                            .await
                        {
                            Ok(sock) => {
                                let port = sock.local_addr().map(|a| a.port()).unwrap_or(0);
                                info!(port, "alternate STUN responder listening (RFC 5780)");
                                Some(Arc::new(sock))
                            }
                            Err(err) => {
                                warn!(%err, requested = this.stun_alt_port,
                                  "failed to bind the alternate STUN socket; \
                                   clients cannot measure NAT filtering against this server");
                                None
                            }
                        };
                    info!(port = this.control_port, "STUN responder listening");
                    tokio::spawn(holepunch::run_stun_responder_with_alt(Arc::new(udp), alt));
                }
                Err(err) => warn!(%err, "failed to bind STUN responder; udp disabled"),
            }
        }

        #[cfg(feature = "udp")]
        if this.udp {
            match tokio::net::UdpSocket::bind((this.bind_addr, this.vhost_quic_port)).await {
                Ok(udp) => match holepunch::vhost_server_endpoint(udp, &this.udp_tuning) {
                    Ok(endpoint) => {
                        info!(
                            port = this.vhost_quic_port,
                            "shared QUIC direct endpoint listening"
                        );
                        let vhost_reg = this.vhost_registry.clone();
                        let vhost_pending = this.pending_vhost_udp.clone();
                        let jump_reg = this.ssh_jump_registry.clone();
                        let jump_pending = this.pending_ssh_jump_udp.clone();
                        #[cfg(feature = "udp")]
                        let public_reg = this.public_udp_registry.clone();
                        #[cfg(feature = "udp")]
                        let public_pending = this.pending_public_udp.clone();
                        let secret = this.secret.clone();
                        let direct_permits = this.udp_direct_permits.clone();
                        let budget_refusals = Arc::clone(&this.direct_budget_refusals);
                        let ep = endpoint.clone();
                        // Bound on QUIC connections that have not authenticated yet.
                        // The endpoint is public and each handshake costs a task,
                        // TLS state and up to `NETWORK_TIMEOUT` of the auth wait;
                        // nothing limited how many could be in flight.
                        let handshakes = Arc::new(Semaphore::new(MAX_PENDING_QUIC_HANDSHAKES));
                        tokio::spawn(async move {
                            while let Some(incoming) = ep.accept().await {
                                let Ok(handshake_permit) =
                                    Arc::clone(&handshakes).try_acquire_owned()
                                else {
                                    debug!("QUIC handshake backlog full; refusing connection");
                                    incoming.refuse();
                                    continue;
                                };
                                // Under pressure, make the peer prove it owns its
                                // source address before any handshake state exists
                                // (one extra round trip, paid only then).
                                if handshakes.available_permits() < MAX_PENDING_QUIC_HANDSHAKES / 2
                                    && !incoming.remote_address_validated()
                                    && incoming.may_retry()
                                {
                                    let _ = incoming.retry();
                                    continue;
                                }
                                let vhost_reg = vhost_reg.clone();
                                let vhost_pending = vhost_pending.clone();
                                let jump_reg = jump_reg.clone();
                                let jump_pending = jump_pending.clone();
                                #[cfg(feature = "udp")]
                                let public_reg = public_reg.clone();
                                #[cfg(feature = "udp")]
                                let public_pending = public_pending.clone();
                                let secret = secret.clone();
                                let direct_permits = direct_permits.clone();
                                let budget_refusals = Arc::clone(&budget_refusals);
                                let endpoint = ep.clone();
                                tokio::spawn(async move {
                                    let conn = match incoming.await {
                                        Ok(conn) => conn,
                                        Err(err) => {
                                            debug!(%err, "QUIC handshake failed");
                                            return;
                                        }
                                    };

                                    let matched_jump_owner = AtomicU64::new(0);
                                    let lookup = |key: &str| {
                                        if let Some(nonce) = vhost_pending.get(key) {
                                            Some(holepunch::derive_token(
                                                secret.as_deref(),
                                                nonce.value(),
                                            ))
                                        } else {
                                            #[cfg(feature = "udp")]
                                            if let Some(nonce) = public_pending.get(key) {
                                                return Some(holepunch::derive_token(
                                                    secret.as_deref(),
                                                    nonce.value(),
                                                ));
                                            }
                                            if let Some(pending) = jump_pending.get(key) {
                                                let alias = key.strip_prefix("jump:")?;
                                                let entry = jump_reg.get(alias)?;
                                                if pending.belongs_to(entry.value()) {
                                                    matched_jump_owner.store(
                                                        pending.owner_id(),
                                                        Ordering::Relaxed,
                                                    );
                                                    return Some(holepunch::derive_token(
                                                        secret.as_deref(),
                                                        &pending.nonce,
                                                    ));
                                                }
                                            }
                                            None
                                        }
                                    };

                                    let authenticated =
                                        holepunch::vhost_server_handshake(conn, endpoint, lookup)
                                            .await;
                                    // Authenticated or rejected: either way it no
                                    // longer counts as a pending handshake.
                                    drop(handshake_permit);
                                    match authenticated {
                                        Ok((key, direct)) => {
                                            // Server-wide direct-path memory
                                            // budget (F-13, phase 02.3). The
                                            // per-connection receive window is
                                            // a ceiling with no aggregate
                                            // bound, so this is the only place
                                            // the total can be bounded: every
                                            // authenticated direct connection
                                            // for every tunnel kind is
                                            // admitted here. A refusal is not a
                                            // failure — the provider keeps the
                                            // warm TCP relay for this carrier.
                                            match admit_direct(&direct_permits, &budget_refusals) {
                                                DirectAdmission::Admitted(slot) => {
                                                    // Hold the slot for the
                                                    // life of the connection,
                                                    // whichever branch below
                                                    // claims it (or drops it
                                                    // as a surplus carrier) —
                                                    // every one of those paths
                                                    // closes the connection,
                                                    // so `closed()` is the one
                                                    // release point that
                                                    // cannot be missed.
                                                    if slot.is_some() {
                                                        let watcher = direct.clone();
                                                        tokio::spawn(async move {
                                                            watcher.closed().await;
                                                            drop(slot);
                                                        });
                                                    }
                                                }
                                                DirectAdmission::RefusedForBudget => {
                                                    warn!(
                                                        key = %key,
                                                        "direct UDP admission refused: server-wide memory budget is full; this carrier falls back to the warm TCP relay (raise --udp-memory-budget to admit more)"
                                                    );
                                                    direct.close();
                                                    if let Some(alias) = key.strip_prefix("jump:") {
                                                        if let Some(entry) = jump_reg.get(alias) {
                                                            entry.direct.refuse();
                                                        }
                                                    } else if key.starts_with("port:") {
                                                        if let Some(entry) = public_reg.get(&key) {
                                                            entry.direct.refuse();
                                                        }
                                                    } else if let Some(entry) = vhost_reg.get(&key)
                                                    {
                                                        entry.direct.refuse();
                                                    }
                                                    return;
                                                }
                                            }
                                            if let Some(alias) =
                                                key.strip_prefix("jump:").map(str::to_owned)
                                            {
                                                if let Some(entry) = jump_reg
                                                    .get(&alias)
                                                    .map(|entry| Arc::clone(entry.value()))
                                                {
                                                    if matched_jump_owner.load(Ordering::Relaxed)
                                                        != entry.registration_id()
                                                    {
                                                        debug!(%alias, "stale SSH jump QUIC authentication owner; dropping carrier");
                                                        direct.close();
                                                        return;
                                                    }
                                                    match entry.direct.install(direct.clone()) {
                                                        Some(id) => {
                                                            info!(%alias, id, carriers = entry.direct.len(), "SSH jump QUIC direct carrier established");
                                                            tokio::spawn(async move {
                                                                direct.closed().await;
                                                                entry.direct.remove(id);
                                                                debug!(%alias, id, carriers = entry.direct.len(), "SSH jump QUIC direct carrier closed");
                                                            });
                                                        }
                                                        None => {
                                                            debug!(%alias, "SSH jump QUIC direct pool full; dropping extra carrier");
                                                            direct.close();
                                                        }
                                                    }
                                                } else {
                                                    debug!(%alias, "SSH jump QUIC connection arrived after provider deregistered");
                                                    // Close it: the admission watcher holds a clone, so merely
                                                    // dropping ours would keep it -- and its budget permit -- alive (P-15).
                                                    direct.close();
                                                }
                                            // Check if this is a public tunnel (port:N key) or vhost (subdomain key)
                                            } else if key.starts_with("port:") {
                                                #[cfg(feature = "udp")]
                                                {
                                                    if let Some(entry) = public_reg
                                                        .get(&key)
                                                        .map(|e| Arc::clone(e.value()))
                                                    {
                                                        match entry.direct.install(direct.clone()) {
                                                            Some(id) => {
                                                                info!(key = %key, id, carriers = entry.direct.len(), "public QUIC direct carrier established");
                                                                // Remove from the pool this carrier was INSTALLED
                                                                // into, never from whatever the key resolves to
                                                                // at close time. A tunnel that re-registers on
                                                                // the same port gets a FRESH PublicDirectEntry
                                                                // whose DirectPool ids restart at 0, so a stale
                                                                // monitor re-resolving `port:<N>` removed id 0
                                                                // from the NEW tunnel's pool -- evicting a live
                                                                // carrier. MEASURED: FRESH port survived 45 s
                                                                // idle 2/2, RECYCLED port died at t=12 s 2/2
                                                                // (the previous connection's idle timeout),
                                                                // while tcpdump showed that connection still
                                                                // exchanging keep-alives. See §48.
                                                                // `Weak`, not `Arc`: a monitor waiting on a
                                                                // connection that outlives the registration must
                                                                // not keep the entry alive (I-SSH10's precedent).
                                                                let entry_ref =
                                                                    Arc::downgrade(&entry);
                                                                tokio::spawn(async move {
                                                                    direct.closed().await;
                                                                    if let Some(entry) =
                                                                        entry_ref.upgrade()
                                                                    {
                                                                        entry.direct.remove(id);
                                                                        debug!(key = %key, id, carriers = entry.direct.len(), "public QUIC direct carrier closed");
                                                                    }
                                                                });
                                                            }
                                                            None => {
                                                                debug!(key = %key, "public QUIC direct pool full; dropping extra carrier");
                                                                direct.close();
                                                            }
                                                        }
                                                    } else {
                                                        debug!(key = %key, "public QUIC connection arrived after tunnel deregistered");
                                                        // Close it: the admission watcher holds a clone, so merely
                                                        // dropping ours would keep it -- and its budget permit -- alive (P-15).
                                                        direct.close();
                                                    }
                                                }
                                            } else {
                                                // Vhost subdomain
                                                if let Some(entry) = vhost_reg
                                                    .get(&key)
                                                    .map(|e| Arc::clone(e.value()))
                                                {
                                                    match entry.direct.install(direct.clone()) {
                                                        Some(id) => {
                                                            info!(id, carriers = entry.direct.len(), "vhost QUIC direct carrier established");
                                                            // Same defect, same fix as the public branch above:
                                                            // a provider that reconnects gets a fresh VhostEntry
                                                            // under the same label, whose DirectPool ids restart
                                                            // at 0, so the previous provider's monitor evicted
                                                            // the new provider's live carrier. vhost is the MORE
                                                            // exposed of the two -- a provider reconnects as a
                                                            // matter of course (autossh, restart, a network
                                                            // blip) and every reconnection armed one of these.
                                                            let entry_ref = Arc::downgrade(&entry);
                                                            tokio::spawn(async move {
                                                                direct.closed().await;
                                                                if let Some(entry) =
                                                                    entry_ref.upgrade()
                                                                {
                                                                    entry.direct.remove(id);
                                                                    debug!(id, carriers = entry.direct.len(), "vhost QUIC direct carrier closed");
                                                                }
                                                            });
                                                        }
                                                        None => {
                                                            debug!("vhost QUIC direct pool full; dropping extra carrier");
                                                            direct.close();
                                                        }
                                                    }
                                                } else {
                                                    debug!("vhost QUIC connection arrived after provider deregistered");
                                                    // Close it: the admission watcher holds a clone, so merely
                                                    // dropping ours would keep it -- and its budget permit -- alive (P-15).
                                                    direct.close();
                                                }
                                            }
                                        }
                                        Err(err) => debug!(%err, "QUIC handshake rejected"),
                                    }
                                });
                            }
                        });
                    }
                    Err(err) => {
                        warn!(%err, "failed to configure vhost QUIC endpoint; vhost --udp disabled")
                    }
                },
                Err(err) => warn!(
                    %err,
                    port = this.vhost_quic_port,
                    "failed to bind the shared QUIC direct endpoint; the direct UDP path is \
                     disabled for vhost, public tunnels AND ssh jump hosts, and every tunnel \
                     that asked for --udp will silently stay on the TCP relay. Choose a free \
                     port with --vhost-quic-port (the default 443 needs root and collides with \
                     any other HTTPS service on this host)."
                ),
            }
        }

        // SSH ingress gateway (Phase 4): dedicated TCP listener handing accepted
        // connections to russh. The control port ALSO demuxes SSH in (Phase 6,
        // D8, below) — the two listeners are independent and both work when
        // both are configured (a client can reach either).
        #[cfg(feature = "ssh-gateway")]
        if let Some(gateway) = this.ssh_gateway.clone() {
            if let Some(port) = gateway.port() {
                let ssh_listener =
                    bind_startup_listener("ssh gateway", this.bind_addr, port).await?;
                info!(port, "ssh gateway listening");
                let this2 = Arc::clone(&this);
                tokio::spawn(async move {
                    loop {
                        match ssh_listener.accept().await {
                            Ok((stream, addr)) => {
                                tune_tcp(&stream);
                                let gateway = Arc::clone(&gateway);
                                let gate = Arc::clone(&this2.pre_auth);
                                let rejections = Arc::clone(&this2.conn_rejections);
                                let admission = this2.admission();
                                tokio::spawn(async move {
                                    let connection = async move {
                                        let result = gateway
                                            .serve_connection(stream, addr, Some(admission))
                                            .await;
                                        log_ssh_gateway_outcome(result, addr);
                                    };
                                    if gate.run(connection).await {
                                        note_eviction(&rejections);
                                    }
                                });
                            }
                            Err(err) => warn!(%err, "ssh gateway accept error"),
                        }
                    }
                });
            }
        }

        loop {
            let (stream, addr) = listener.accept().await?;
            tune_tcp(&stream);
            let this = Arc::clone(&this);
            let gate = Arc::clone(&this.pre_auth);
            let rejections = Arc::clone(&this.conn_rejections);
            let connection = async move {
                info!("incoming connection");

                // Control-port demux (Phase 6, D8): when the SSH gateway is
                // enabled, classify the connection before anything else so
                // ONE port serves SSH alongside TLS/HTTP/native bore. I-1:
                // with the gateway disabled (or the feature compiled out)
                // this whole `if` is skipped — no added read, no timeout, no
                // wrapper — and the unchanged legacy code below runs exactly
                // as it always has, on the untouched `stream`.
                #[cfg(feature = "ssh-gateway")]
                if let Some(gateway) = this.ssh_gateway.clone() {
                    match sshgw::demux_pre_tls(stream).await {
                        sshgw::PreTlsRoute::Ssh(ssh_stream) => {
                            let result = gateway.serve_connection(ssh_stream, addr, None).await;
                            log_ssh_gateway_outcome(result, addr);
                            return;
                        }
                        sshgw::PreTlsRoute::Tls(prefixed) => {
                            let result = match &this.tls {
                                // ALPN-aware accept: classify the ClientHello
                                // BEFORE the post-TLS silence peek. A browser
                                // preconnect/pool spare completes TLS and then
                                // idles past SSH_PEEK_TIMEOUT before its first
                                // request, so "silence means SSH" alone handed
                                // real HTTPS connections to russh (its banner
                                // surfaced in the page; poisoned sockets hung
                                // in the browser pool). Browsers always offer
                                // ALPN; a stock `openssl s_client` ProxyCommand
                                // (SSH-over-TLS, D4) offers none and keeps the
                                // silence-peek path.
                                Some(acceptor) => {
                                    match bounded_tls_handshake(sshgw::accept_tls_with_alpn(
                                        Arc::clone(acceptor.config()),
                                        prefixed,
                                    ))
                                    .await
                                    {
                                        Ok((tls, sshgw::AlpnRoute::Ssh)) => {
                                            let result =
                                                gateway.serve_connection(tls, addr, None).await;
                                            log_ssh_gateway_outcome(result, addr);
                                            return;
                                        }
                                        Ok((tls, sshgw::AlpnRoute::NotSsh)) => {
                                            this.route_connection_known_http(tls, addr).await
                                        }
                                        Ok((tls, sshgw::AlpnRoute::Unknown)) => {
                                            match sshgw::demux_post_tls(tls).await {
                                                // SSH-over-TLS (D4): a `ProxyCommand`
                                                // tunneling ssh through this TLS
                                                // connection.
                                                sshgw::PostTlsRoute::Ssh(ssh_tls) => {
                                                    let result = gateway
                                                        .serve_connection(ssh_tls, addr, None)
                                                        .await;
                                                    log_ssh_gateway_outcome(result, addr);
                                                    return;
                                                }
                                                sshgw::PostTlsRoute::NotSsh(tls2) => {
                                                    this.route_connection(tls2, addr).await
                                                }
                                            }
                                        }
                                        Err(err) => {
                                            log_tls_handshake_failure(&err);
                                            return;
                                        }
                                    }
                                }
                                // No TLS configured on this port, yet the
                                // first byte still looked like a
                                // ClientHello: per the plan, do not invent
                                // TLS handling here — hand it to the
                                // existing routing exactly like any other
                                // non-SSH byte, which will reject it
                                // exactly as it does today.
                                None => this.route_connection(prefixed, addr).await,
                            };
                            match result {
                                Ok(_) => info!("connection exited"),
                                Err(err) => log_connection_exit(&err),
                            }
                            return;
                        }
                        sshgw::PreTlsRoute::Direct(prefixed) => {
                            // `--require-tls`: nothing is served in
                            // plaintext. SSH is classified before this arm
                            // and is unaffected.
                            if this.require_tls {
                                this.refuse_plaintext(prefixed).await;
                                return;
                            }
                            // Plain HTTP or plain bore: bypass any
                            // configured TLS acceptor entirely (T-SSH-DMX1
                            // — a plain client keeps working on a port
                            // that also serves TLS).
                            let result = this.route_connection(prefixed, addr).await;
                            match result {
                                Ok(_) => info!("connection exited"),
                                Err(err) => log_connection_exit(&err),
                            }
                            return;
                        }
                    }
                }

                // The TLS handshake (if any) runs here, off the accept path.
                let result = match &this.tls {
                    Some(acceptor) => match bounded_tls_handshake(acceptor.accept(stream)).await {
                        Ok(tls) => this.route_connection(tls, addr).await,
                        Err(err) => {
                            log_tls_handshake_failure(&err);
                            return;
                        }
                    },
                    None => this.route_connection(stream, addr).await,
                };
                match result {
                    Ok(_) => info!("connection exited"),
                    Err(err) => log_connection_exit(&err),
                }
            };
            tokio::spawn(
                async move {
                    if gate.run(connection).await {
                        note_eviction(&rejections);
                    }
                }
                .instrument(info_span!("control", ?addr)),
            );
        }
    }

    /// `--require-tls`: close a plaintext control-port connection without
    /// serving it. HTTP is redirected to `https://`; anything else is a bore
    /// client that dialed without `https://`, which reports the closed
    /// connection as a wrong `--to` scheme.
    #[cfg(feature = "ssh-gateway")]
    async fn refuse_plaintext<S: mux::Transport>(&self, mut stream: Prefixed<S>) {
        let mut first = [0u8; 1];
        let read = timeout(NETWORK_TIMEOUT, stream.read(&mut first)).await;
        if !matches!(read, Ok(Ok(1))) {
            return;
        }
        let mut stream = Prefixed::new(first.to_vec(), stream);
        if admin_http::is_http_first_byte(first[0]) {
            debug!("redirecting a plaintext HTTP request to https (--require-tls)");
            if let Ok(Ok(head)) =
                timeout(NETWORK_TIMEOUT, vhost::read_head_async(&mut stream)).await
            {
                // 443 is used only when `Host` names no port.
                let _ = edge::write_https_redirect(
                    &mut stream,
                    &head,
                    443,
                    self.bind_domain.as_deref(),
                )
                .await;
            }
        } else if first[0] == 0 {
            // yamux version 0: a real bore client, worth telling the operator.
            warn!("refused a plaintext bore connection (--require-tls): use --to https://...");
        } else {
            debug!("refused a plaintext connection (--require-tls)");
        }
        // Close with a FIN: dropping a socket that still has unread bytes sends
        // a RST, which can discard the answer before the peer reads it.
        let _ = stream.shutdown().await;
        let _ = timeout(
            NETWORK_TIMEOUT,
            tokio::io::copy(&mut stream, &mut tokio::io::sink()),
        )
        .await;
    }

    fn admission(&self) -> Admission {
        Admission::new(
            Arc::clone(&self.conn_permits),
            Arc::clone(&self.conn_rejections),
        )
    }

    async fn create_listener(&self, port: u16) -> Result<TcpListener, &'static str> {
        let firewall = self.firewall.as_ref();
        bind_public_listener(self.bind_tunnels, &self.port_range, port, firewall).await
    }

    /// [`Server::create_listener`] for a client that accepts any port (`port`
    /// 0) but prefers the one it held before an outage (plan 005, D7). The
    /// preferred port is tried first and is ignored when it is outside the
    /// range or taken, so the request can never fail because of it. It grants
    /// nothing new: any client may already ask for a specific port in range.
    async fn create_listener_preferring(
        &self,
        port: u16,
        preferred: Option<u16>,
    ) -> Result<TcpListener, &'static str> {
        if port == 0 {
            if let Some(preferred) = preferred.filter(|p| *p != 0 && self.port_range.contains(p)) {
                match self.create_listener(preferred).await {
                    Ok(listener) => return Ok(listener),
                    Err(err) => debug!(preferred, err, "preferred public port unavailable"),
                }
            }
        }
        self.create_listener(port).await
    }

    /// Route an accepted (and TLS-terminated, if applicable) control connection.
    ///
    /// When the admin status page or the vhost frontend is enabled, the first byte
    /// is inspected: an HTTP request is handled by [`Server::serve_control_http`]
    /// (vhost routing by Host, then admin / 404), anything else falls through to the
    /// bore protocol. When neither is enabled this is a thin pass-through to
    /// [`Server::handle_connection`], so the plain protocol path is unchanged.
    async fn route_connection<S: mux::Transport + ConnSecurity>(
        &self,
        mut socket: S,
        peer: SocketAddr,
    ) -> Result<()> {
        // Neither admin page, vhost frontend nor web-transfer surface → never
        // inspect; behave exactly as before (the plain bore-protocol path stays
        // byte-for-byte unchanged).
        if self.admin_token.is_none() && self.vhost_config.is_none() && self.web_transfer.is_none()
        {
            return self.handle_connection(socket, peer).await;
        }

        // Peek the first byte to tell an HTTP request from the bore protocol (yamux,
        // first byte 0x00). A bore client writes its Hello eagerly and an HTTP client
        // sends its request line, so this arrives promptly; on timeout we hand the
        // untouched socket to the protocol path.
        let mut first = [0u8; 1];
        match timeout(NETWORK_TIMEOUT, socket.read(&mut first)).await {
            Ok(Ok(0)) | Ok(Err(_)) => Ok(()), // EOF or read error: drop
            Ok(Ok(_)) => {
                let stream = Prefixed::new(first.to_vec(), socket);
                if admin_http::is_http_first_byte(first[0]) {
                    self.serve_control_http(stream, peer).await
                } else {
                    self.handle_connection(stream, peer).await
                }
            }
            // Timed out waiting for the first byte: the byte (if any) is still
            // pending, so forward the untouched socket to the protocol path.
            Err(_) => self.handle_connection(socket, peer).await,
        }
    }

    /// [`Server::route_connection`] variant for a TLS connection whose
    /// `ClientHello` ALPN offer already proved it is NOT SSH
    /// ([`sshgw::AlpnRoute::NotSsh`] — browsers offer `h2`/`http/1.1`, native
    /// bore clients offer `bore`). Two differences from the generic path:
    /// the first-byte wait is [`sshgw::HTTP_ALPN_FIRST_REQUEST_TIMEOUT`]
    /// (a browser preconnect/pool spare legitimately idles far past
    /// `NETWORK_TIMEOUT` before its first request), and on timeout the
    /// socket is CLOSED cleanly instead of being handed to the bore
    /// protocol path — feeding a never-used browser preconnect to yamux
    /// would just garbage-close it mid-request later; closing it idle is
    /// exactly what any web server's keep-alive timeout does.
    #[cfg(feature = "ssh-gateway")]
    async fn route_connection_known_http<S: mux::Transport + ConnSecurity>(
        &self,
        mut socket: S,
        peer: SocketAddr,
    ) -> Result<()> {
        // No HTTP handler on this port at all: same short-circuit as
        // `route_connection` (nothing better to offer the client).
        if self.admin_token.is_none() && self.vhost_config.is_none() && self.web_transfer.is_none()
        {
            return self.handle_connection(socket, peer).await;
        }

        let mut first = [0u8; 1];
        match timeout(
            sshgw::HTTP_ALPN_FIRST_REQUEST_TIMEOUT,
            socket.read(&mut first),
        )
        .await
        {
            Ok(Ok(0)) | Ok(Err(_)) => Ok(()), // EOF or read error: drop
            Ok(Ok(_)) => {
                let stream = Prefixed::new(first.to_vec(), socket);
                if admin_http::is_http_first_byte(first[0]) {
                    self.serve_control_http(stream, peer).await
                } else {
                    self.handle_connection(stream, peer).await
                }
            }
            // Never spoke: an abandoned speculative connection. Close it.
            Err(_) => Ok(()),
        }
    }

    /// Handle an HTTP request that arrived on the control port. When the
    /// web-transfer surface is enabled and the `Host` exactly matches its
    /// configured authority, `/transfer/` paths are served here; anything else
    /// replays the already-read head into the existing vhost-first/admin
    /// chain byte-for-byte. When a vhost frontend is configured, route by Host
    /// header to the matching live subdomain, so a single public port (e.g.
    /// 443) serves both the bore control protocol and the vhost reverse proxy.
    /// A request that matches no subdomain falls through to the admin status
    /// page (if enabled) or a 404.
    async fn serve_control_http<S: mux::Transport + ConnSecurity>(
        &self,
        mut stream: Prefixed<S>,
        peer: SocketAddr,
    ) -> Result<()> {
        if let Some(registry) = self.web_transfer.clone() {
            // Read the head once so authority/path can be classified; the
            // fallthrough path replays these exact bytes, never re-reads.
            let head = match timeout(NETWORK_TIMEOUT, vhost::read_head_async(&mut stream)).await {
                Ok(Ok(head)) => head,
                _ => return Ok(()),
            };
            // Not identified yet: `try_serve` says so once the peer joins a room
            // or a relay, which have their own capacity limits.
            let control_hsts = if self.tls.is_some() {
                self.control_hsts.as_deref()
            } else {
                None
            };
            let visit = if web_transfer_http::is_web_request(&head, &registry) {
                match self.ask_http(Kind::WebTransfer, "", peer, &head) {
                    Ok(visit) => visit,
                    Err(status) => return vhost::send_refusal(stream, status).await,
                }
            } else {
                None
            };
            let served = firewall::during(
                visit.map(Visit::revoked),
                web_transfer_http::try_serve(stream, head, &registry, control_hsts, peer),
            );
            return match served.await {
                Some(web_transfer_http::TryServeOutcome::Fallthrough(stream, head)) => {
                    self.serve_control_http_after_web(stream, peer, Some(head))
                        .await
                }
                Some(web_transfer_http::TryServeOutcome::Handled) | None => Ok(()),
            };
        }
        self.serve_control_http_after_web(stream, peer, None).await
    }

    /// The firewall's say on an HTTP request to the control port.
    fn ask_http(
        &self,
        kind: Kind,
        name: &str,
        peer: SocketAddr,
        head: &[u8],
    ) -> Result<Option<Arc<Visit>>, &'static str> {
        let target = Target::new(kind, name);
        let proxies = self.proxies();
        firewall::admit(self.firewall.as_ref(), target, peer, proxies.as_ref(), head)
    }

    /// The configuration that says which peers are proxies, to be believed about
    /// who the visitor is.
    fn proxies(&self) -> Option<Arc<vhost::VhostConfig>> {
        let config = self.vhost_config.as_ref()?;
        Some(config.read().unwrap().clone())
    }

    /// Vhost-first/admin-fallback chain shared by the legacy path (no
    /// pre-read head) and the web-transfer fallthrough (exact replayed head).
    async fn serve_control_http_after_web<S: mux::Transport + ConnSecurity>(
        &self,
        mut stream: Prefixed<S>,
        peer: SocketAddr,
        pre_read: Option<Vec<u8>>,
    ) -> Result<()> {
        if let Some(cfg_lock) = &self.vhost_config {
            // Read the request head so we can route by Host; on timeout/error, drop.
            // A web-transfer fallthrough supplies the exact already-read bytes.
            let head = match pre_read {
                Some(head) => head,
                None => match timeout(NETWORK_TIMEOUT, vhost::read_head_async(&mut stream)).await {
                    Ok(Ok(head)) => head,
                    _ => return Ok(()),
                },
            };
            // Still a pending connection: `admit` below ends that for a routed
            // request. An answer the server writes itself (admin, 404) does not:
            // a peer that never reads it must stay among those that can be
            // dropped.
            // Fast link transfer (D17) on the unified port: only when enabled,
            // on the head already read, metered against `--max-conns` like the
            // vhost relay below. The permit travels with the stream, so a
            // downloader handed to its uploader's task keeps holding it.
            if let Some(fast) = &self.fast_link {
                if vhost::extract_host_from_head(&head).is_some_and(|h| fast.matches_host(h)) {
                    let visit = match self.ask_http(Kind::FastLink, "", peer, &head) {
                        Ok(visit) => visit,
                        Err(status) => return vhost::send_refusal(stream, status).await,
                    };
                    let Some(permit) = self.admission().admit() else {
                        debug!("fast link connection on control port refused: max-conns reached");
                        return vhost::send_service_unavailable(stream).await;
                    };
                    vhost::serve_fast_link(fast, stream, head, peer, S::TLS, permit, visit).await;
                    return Ok(());
                }
            }
            let cfg = cfg_lock.read().unwrap().clone();
            let sub = vhost::extract_host_from_head(&head)
                .and_then(|h| vhost::extract_subdomain(h, &cfg.base_domain));
            if let Some(sub) = sub {
                if let Some(entry) = self.vhost_registry.get(&sub).map(|e| Arc::clone(e.value())) {
                    let visit = match self.ask_http(Kind::Vhost, &sub, peer, &head) {
                        Ok(visit) => visit,
                        Err(status) => return vhost::send_refusal(stream, status).await,
                    };
                    // Meter unified-port vhost relays against `--max-conns`, exactly
                    // like the dedicated frontend listeners do (VH-1: this path used
                    // to bypass the semaphore entirely, so the default single-port
                    // topology had no effective connection bound). The permit is held
                    // for the lifetime of the relay and released when it finishes.
                    let Some(_permit) = self.admission().admit() else {
                        debug!(%sub, "vhost connection on control port refused: max-conns reached");
                        return vhost::send_service_unavailable(stream).await;
                    };
                    // The real caller, as on the dedicated listeners: it is
                    // what the access log and the address forwarded to the
                    // provider record.
                    let relay = firewall::during(
                        visit.clone().map(Visit::revoked),
                        vhost::relay_vhost(
                            stream,
                            peer,
                            &entry,
                            head,
                            Arc::clone(&self.total_rx_bytes),
                            Arc::clone(&self.total_tx_bytes),
                            Arc::clone(&entry.active),
                            &sub,
                            &cfg.base_domain,
                            vhost::LogContext {
                                logger: self.access_logger.clone(),
                                dropped: Arc::clone(&self.access_logger_dropped),
                            },
                            cfg.forwarding(peer.ip(), S::TLS),
                            visit,
                        ),
                    );
                    return relay.await.unwrap_or(Ok(()));
                }
            }
            // Not a vhost route: replay the already-read head for the admin / 404 path.
            return self.serve_admin_http(stream, head, peer).await;
        }
        // No vhost frontend. A web-transfer fallthrough still replays its exact
        // head so the admin reader sees the same bytes as the legacy path.
        if let Some(head) = pre_read {
            return self.serve_admin_http(stream, head, peer).await;
        }
        if self.firewall.is_some() {
            return match timeout(NETWORK_TIMEOUT, vhost::read_head_async(&mut stream)).await {
                Ok(Ok(head)) => self.serve_admin_http(stream, head, peer).await,
                _ => Ok(()),
            };
        }
        self.serve_admin_page(stream, None).await
    }

    /// [`Server::serve_admin_page`] for a request whose `head` has been read.
    async fn serve_admin_http<S: mux::Transport>(
        &self,
        stream: S,
        head: Vec<u8>,
        peer: SocketAddr,
    ) -> Result<()> {
        // Without a dashboard there is only a 404, and nothing to protect.
        let mut visit = None;
        if self.admin_token.is_some() {
            visit = match self.ask_http(Kind::Admin, "", peer, &head) {
                Ok(visit) => visit,
                Err(status) => return vhost::send_refusal(stream, status).await,
            };
        }
        self.serve_admin_page(Prefixed::new(head, stream), visit)
            .await
    }

    /// Serve the admin status page when an admin token is configured, otherwise a
    /// minimal 404 (the request reached the control port but matched no vhost route).
    async fn serve_admin_page<S: mux::Transport>(
        &self,
        mut stream: S,
        visit: Option<Arc<Visit>>,
    ) -> Result<()> {
        let control_hsts = if self.tls.is_some() {
            self.control_hsts.as_deref()
        } else {
            None
        };
        match self.admin_token.clone() {
            Some(token) => {
                let server = ServerStatus {
                    control_port: self.control_port,
                    tls: self.tls.is_some(),
                    udp: self.udp,
                };
                if let Err(err) = admin_http::serve(
                    stream,
                    &self.admin,
                    &token,
                    server,
                    control_hsts,
                    Some(self),
                    visit.as_deref(),
                )
                .await
                {
                    trace!(%err, "admin request failed");
                }
                Ok(())
            }
            None => {
                let _ = admin_http::respond_not_found(&mut stream, control_hsts).await;
                Ok(())
            }
        }
    }

    async fn handle_connection<S: mux::Transport>(
        &self,
        socket: S,
        peer: SocketAddr,
    ) -> Result<()> {
        // `control.yml`: nothing is read from who may not use bore. Who is only
        // watched is taken note of once it has said what it wants.
        let mut asked = self
            .firewall
            .as_ref()
            .map(|firewall| firewall.enter(Target::new(Kind::Control, ""), peer.ip()));
        if let Some(refused) = asked.take_if(|asked| asked.is_refused()) {
            info!(%peer, "bore client refused by the firewall (control.yml)");
            refused.settle("bore client");
            return Ok(());
        }
        // Multiplex everything over this single connection. The client opens the
        // control substream first; what it requests on it selects the role.
        let (opener, mut acceptor) = mux::server(socket);
        // Every client writes its request as soon as it is connected, so a peer
        // that has not opened the control substream by now never will.
        let mut control = match timeout(CONTROL_HELLO_TIMEOUT, acceptor.accept()).await {
            Ok(Some(stream)) => Delimited::with_label(stream, "server/control"),
            Ok(None) => return Ok(()),
            Err(_) => {
                debug!("closing a connection that never opened its control stream");
                return Ok(());
            }
        };
        // The client sends its first message before authenticating (it must write
        // to announce the lazily-opened substream; the server speaks first during
        // auth). The request is only acted on once auth succeeds.
        let request = control.recv_timeout().await?;
        let pass = asked
            .and_then(|asked| asked.settle(&request.as_ref().map_or_else(String::new, wanted)));

        if let Some(auth) = &self.auth {
            if let Err(err) = auth.server_handshake(&mut control).await {
                warn!(%err, "server handshake failed");
                self.auth_failures
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                if let Some(firewall) = &self.firewall {
                    let control = Target::new(Kind::Control, "");
                    firewall.failed_login(&control, peer.ip(), "bore client");
                }
                control.send(ServerMessage::Error(err.to_string())).await?;
                return Ok(());
            }
        }
        preauth::identified();

        let connection = opener.activity();
        let ended = firewall::during(
            pass.map(Pass::revoked),
            self.serve_request(request, control, opener, acceptor, peer),
        );
        cut_unless_done(ended.await, &connection)
    }

    /// Ask the firewall whether a bore client may enter a tunnel. The error has
    /// been sent to nobody yet.
    fn ask_tunnel(
        &self,
        kind: Kind,
        id: &str,
        peer: SocketAddr,
        what: &str,
    ) -> Result<Option<Pass>, String> {
        let Some(firewall) = &self.firewall else {
            return Ok(None);
        };
        let asked = firewall.enter(Target::new(kind, id), peer.ip());
        match asked.settle(what) {
            Some(pass) => Ok(Some(pass)),
            None => {
                info!(%id, %peer, ?kind, "refused by the firewall");
                Err(format!(
                    "the firewall of this server does not let you reach '{id}'"
                ))
            }
        }
    }

    /// Serve what an authenticated client asked for.
    async fn serve_request(
        &self,
        request: Option<ClientMessage>,
        mut control: Delimited<mux::Stream>,
        opener: mux::Opener,
        acceptor: mux::Acceptor,
        peer: SocketAddr,
    ) -> Result<()> {
        // The transport reaper for a client that declared its heartbeat
        // (plan 005, D3); `None` for a client that declared nothing.
        let connection = opener.activity();
        let activity = connection.clone();
        let transport_floor = self.transport_reap_floor;
        let reaper = move |declared_ms: u32| {
            crate::liveness::TransportReaper::new(activity.clone(), declared_ms, transport_floor)
        };

        match request {
            Some(ClientMessage::Hello(port, opts)) => {
                let transport = reaper(opts.ctrl_heartbeat_ms);
                self.serve_tunnel(control, opener, port, opts, peer, transport)
                    .await
            }
            Some(ClientMessage::JoinCarrier { token }) => {
                self.serve_carrier(control, opener, token).await
            }
            Some(ClientMessage::HelloSecret {
                quic_cert,
                ctrl_heartbeat_ms,
                client_version,
                id,
                notes,
                basic_auth,
                carriers,
                udp,
                auto_reconnect,
                webserver_log,
                nat_udp_preferred_port,
                nat_udp_release_timeout,
                stun_server,
                upnp,
                try_port_prediction,
                max_conns,
                local_host,
                local_port,
            }) => {
                secret::serve_provider(
                    control,
                    opener,
                    self.providers.clone(),
                    self.udp_providers.clone(),
                    id,
                    self.admin.clone(),
                    peer,
                    notes,
                    basic_auth,
                    self.pending_carriers.clone(),
                    self.max_carriers,
                    carriers,
                    self.udp_tuning,
                    secret::SecretDisplay {
                        udp,
                        auto_reconnect,
                        webserver_log,
                        nat_udp_preferred_port,
                        nat_udp_release_timeout,
                        stun_server,
                        upnp,
                        try_port_prediction,
                        max_conns,
                        local_host,
                        local_port,
                        local_proxy_port: 0,
                        carriers,
                        client_version,
                    },
                    self.secret_ctrl_timeout,
                    reaper(ctrl_heartbeat_ms),
                    crate::holepunch::sanitize_cert_fingerprint(quic_cert),
                )
                .await
            }
            Some(ClientMessage::ConnectSecret {
                ctrl_heartbeat_ms,
                client_version,
                id,
                notes,
                carriers,
                auto_reconnect,
                udp,
                local_proxy_port,
                nat_udp_preferred_port,
                nat_udp_release_timeout,
                stun_server,
                upnp,
                try_port_prediction,
                carrier,
            }) => {
                let pass = match self.ask_tunnel(Kind::Secret, &id, peer, "bore proxy") {
                    Ok(pass) => pass,
                    Err(why) => return control.send(ServerMessage::Error(why)).await,
                };
                let ended = firewall::during(
                    pass.map(Pass::revoked),
                    secret::serve_consumer(
                        control,
                        acceptor,
                        self.providers.clone(),
                        self.udp_providers.clone(),
                        self.conn_permits.clone(),
                        id,
                        self.admin.clone(),
                        peer,
                        notes,
                        self.udp_tuning,
                        self.udp_adaptive_plan,
                        Arc::clone(&self.total_rx_bytes),
                        Arc::clone(&self.total_tx_bytes),
                        secret::SecretDisplay {
                            udp,
                            auto_reconnect,
                            webserver_log: false,
                            nat_udp_preferred_port,
                            nat_udp_release_timeout,
                            stun_server,
                            upnp,
                            try_port_prediction,
                            max_conns: 0,
                            local_host: None,
                            local_port: 0,
                            local_proxy_port,
                            carriers,
                            client_version,
                        },
                        self.secret_ctrl_timeout,
                        carrier,
                        // A carrier never beats and is never reaped (BUG-S2), even
                        // if a confused client declared an interval for it.
                        if carrier {
                            None
                        } else {
                            reaper(ctrl_heartbeat_ms)
                        },
                    ),
                );
                cut_unless_done(ended.await, &connection)
            }
            Some(ClientMessage::HelloVhost {
                ctrl_heartbeat_ms,
                client_version,
                subdomain,
                client_id,
                notes,
                basic_auth,
                carriers,
                udp,
                webserver_log,
                auto_reconnect,
                local_host,
                local_port,
                https_policy,
                backend_tls,
                backend_tls_sni,
                ctrl_heartbeat,
                auto_carriers,
            }) => {
                let Some(cfg) = self.vhost_config.clone() else {
                    warn!("vhost not configured on this server");
                    let _ = control
                        .send(ServerMessage::Error("vhost not configured".into()))
                        .await;
                    return Ok(());
                };
                // The live config: a reload changes what new registrations need.
                let (key, control_host) = match &self.vhost_config {
                    Some(cfg) => {
                        let cfg = cfg.read().unwrap().clone();
                        (
                            vhost::reservation_key(&cfg, &subdomain).cloned(),
                            vhost::control_host_reason(
                                &subdomain,
                                &cfg.base_domain,
                                self.bind_domain.as_deref(),
                            ),
                        )
                    }
                    None => (None, None),
                };
                if let Some(reason) = control_host {
                    warn!(%reason, "vhost registration rejected");
                    let _ = control.send(ServerMessage::Error(reason)).await;
                    return Ok(());
                }
                if let Some(key) = key {
                    if let Err(err) = Authenticator::new(key.expose())
                        .server_handshake(&mut control)
                        .await
                    {
                        warn!(%subdomain, %err, "vhost registration rejected: reservation key");
                        self.auth_failures
                            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        let _ = control
                            .send(ServerMessage::Error(format!(
                                "subdomain '{subdomain}' is reserved: wrong or missing \
                                 reservation key"
                            )))
                            .await;
                        return Ok(());
                    }
                }
                if let Some(reason) =
                    vhost::reserved_label_reason(&subdomain, &self.reserved_vhost_label)
                {
                    warn!(%reason, "vhost registration rejected");
                    let _ = control.send(ServerMessage::Error(reason)).await;
                    return Ok(());
                }
                vhost::serve_vhost_provider(
                    control,
                    opener,
                    self.vhost_registry.clone(),
                    cfg,
                    subdomain,
                    client_id,
                    self.admin.clone(),
                    peer,
                    notes,
                    basic_auth,
                    udp,
                    webserver_log,
                    auto_reconnect,
                    self.pending_carriers.clone(),
                    self.max_carriers,
                    carriers,
                    self.udp,
                    self.vhost_quic_port,
                    self.pending_vhost_udp.clone(),
                    self.secret.clone(),
                    self.udp_tuning,
                    local_host,
                    local_port,
                    https_policy,
                    backend_tls,
                    backend_tls_sni,
                    // Reap only what declared it can be reaped (DEC-VE2).
                    ctrl_heartbeat.then_some(self.vhost_ctrl_timeout),
                    // Grow the pool only for a provider that can receive the
                    // request (same reason, same pattern).
                    auto_carriers,
                    reaper(ctrl_heartbeat_ms),
                    crate::admin::sanitize_client_version(&client_version),
                    Arc::clone(&self.limits),
                )
                .await
            }
            Some(message @ ClientMessage::HelloSshJump { .. }) => {
                let ClientMessage::HelloSshJump {
                    ctrl_heartbeat_ms, ..
                } = &message
                else {
                    unreachable!("matched as HelloSshJump");
                };
                let transport = reaper(*ctrl_heartbeat_ms);
                let Some(base_domain) = self.ssh_jump_base_domain.clone() else {
                    warn!(%peer, "SSH jump registration received while service is disabled");
                    let _ = control
                        .send(ServerMessage::Error(
                            "SSH jump host service is not configured".into(),
                        ))
                        .await;
                    return Ok(());
                };
                #[cfg(not(feature = "ssh-gateway"))]
                {
                    let _ = (message, base_domain, transport);
                    let _ = control
                        .send(ServerMessage::Error(
                            "server was built without SSH gateway support".into(),
                        ))
                        .await;
                    Ok(())
                }
                #[cfg(feature = "ssh-gateway")]
                {
                    if self.ssh_gateway.is_none() {
                        let _ = control
                            .send(ServerMessage::Error(
                                "SSH jump host service requires the SSH gateway".into(),
                            ))
                            .await;
                        return Ok(());
                    }
                    let registration =
                        match crate::ssh_jump::SshJumpRegistration::try_from(&message) {
                            Ok(registration) => registration,
                            Err(err) => {
                                let _ = control.send(ServerMessage::Error(err.to_string())).await;
                                return Ok(());
                            }
                        };
                    crate::ssh_jump::serve_native_provider(
                        control,
                        opener,
                        self.ssh_jump_registry.clone(),
                        self.pending_ssh_jump_udp.clone(),
                        self.pending_carriers.clone(),
                        base_domain,
                        registration,
                        self.admin.clone(),
                        peer,
                        self.max_carriers,
                        self.max_conns,
                        self.ssh_jump_ctrl_timeout,
                        self.udp,
                        self.vhost_quic_port,
                        self.udp_tuning,
                        transport,
                    )
                    .await
                }
            }
            Some(
                msg @ (ClientMessage::CreateWebTransferRoom { .. }
                | ClientMessage::ResumeWebTransferRoom { .. }
                | ClientMessage::CloseWebTransferRoom { .. }),
            ) => {
                // Owner control runs its own dedicated loop (heartbeat tick
                // reaper, epoch-matched close). Auth ordering and transport
                // setup above are unchanged; a disabled service answers the
                // generic upgrade error from inside. A declared owner
                // (plan 005, D8) is also reaped on transport silence.
                let declared_ms = match &msg {
                    ClientMessage::CreateWebTransferRoom {
                        ctrl_heartbeat_ms, ..
                    }
                    | ClientMessage::ResumeWebTransferRoom {
                        ctrl_heartbeat_ms, ..
                    } => *ctrl_heartbeat_ms,
                    _ => 0,
                };
                crate::web_transfer::serve_owner_first_message(
                    self.web_transfer.clone(),
                    &mut control,
                    msg,
                    self.web_transfer_ctrl_timeout,
                    reaper(declared_ms),
                )
                .await?;
                Ok(())
            }
            Some(ClientMessage::Authenticate(_)) => {
                warn!("unexpected authenticate");
                Ok(())
            }
            Some(ClientMessage::VpnPathReport { .. }) => {
                warn!("unexpected vpn path report as first message");
                Ok(())
            }
            Some(ClientMessage::SecretPathReport { .. }) => {
                // S-1: only ever valid on an ESTABLISHED secret consumer's
                // control loop, which `serve_consumer` owns. As a first
                // message it names no tunnel, so there is nothing to record.
                warn!("unexpected secret path report as first message");
                Ok(())
            }
            Some(ClientMessage::UdpCandidates(_))
            | Some(ClientMessage::UdpCandidateOffer(_))
            | Some(ClientMessage::UdpStunHintRequest)
            | Some(ClientMessage::VhostUdpRenew { .. })
            | Some(ClientMessage::PublicUdpRenew { .. })
            | Some(ClientMessage::SshJumpUdpRenew { .. }) => {
                warn!("unexpected udp renewal as first message");
                Ok(())
            }
            Some(ClientMessage::TestUdpJoin {
                id,
                candidates,
                summary,
                options,
            }) => {
                udp_diagnostic::serve_peer(
                    control,
                    opener,
                    acceptor,
                    self.udp_tests.clone(),
                    id,
                    peer,
                    candidates,
                    summary,
                    options,
                    self.udp_tuning,
                )
                .await
            }
            Some(ClientMessage::HelloVpn {
                options,
                quic_cert,
                id,
                advertised,
                addr,
                notes,
                carriers,
                max_clients,
                relay_only,
                pin_mtu,
                mtu,
                forward_accept,
                nat_masquerade,
                route_policy,
                nat_udp_preferred_port,
                ctrl_heartbeat_ms,
                client_version,
            }) => {
                #[cfg(feature = "vpn")]
                if self.vpn_enabled {
                    return vpn_server::serve_vpn_listener(
                        control,
                        opener,
                        self.vpn_providers.clone(),
                        id,
                        advertised,
                        addr,
                        notes,
                        self.admin.clone(),
                        peer,
                        self.udp_providers.clone(),
                        self.udp_tuning,
                        self.vpn_link_permits.clone(),
                        carriers,
                        max_clients,
                        self.vpn_hub_prefix,
                        self.vpn_pool.clone(),
                        relay_only,
                        pin_mtu,
                        mtu,
                        forward_accept,
                        nat_masquerade,
                        route_policy,
                        nat_udp_preferred_port,
                        reaper(ctrl_heartbeat_ms),
                        crate::admin::sanitize_client_version(&client_version),
                        crate::holepunch::sanitize_cert_fingerprint(quic_cert),
                        options,
                    )
                    .await;
                }
                #[cfg(not(feature = "vpn"))]
                let _ = (
                    ctrl_heartbeat_ms,
                    carriers,
                    max_clients,
                    relay_only,
                    pin_mtu,
                    mtu,
                    forward_accept,
                    nat_masquerade,
                    route_policy,
                    nat_udp_preferred_port,
                );
                #[cfg(not(feature = "vpn"))]
                let _ = (
                    &advertised,
                    &addr,
                    &notes,
                    &client_version,
                    &quic_cert,
                    &options,
                ); // Suppress unused warnings when vpn feature is off
                warn!(%id, "vpn not enabled on this server");
                let _ = control
                    .send(ServerMessage::VpnError(
                        "vpn not supported/enabled on this server".into(),
                    ))
                    .await;
                Ok(())
            }
            Some(ClientMessage::ConnectVpn {
                options,
                id,
                advertised,
                addr,
                notes,
                carriers,
                relay_only,
                pin_mtu,
                mtu,
                forward_accept,
                nat_masquerade,
                route_policy,
                nat_udp_preferred_port,
                ctrl_heartbeat_ms,
                client_version,
            }) => {
                #[cfg(feature = "vpn")]
                if self.vpn_enabled {
                    let pass = match self.ask_tunnel(Kind::Vpn, &id, peer, "bore vpn connect") {
                        Ok(pass) => pass,
                        Err(why) => return control.send(ServerMessage::VpnError(why)).await,
                    };
                    let ended = firewall::during(
                        pass.map(Pass::revoked),
                        vpn_server::serve_vpn_connector(
                            control,
                            acceptor,
                            self.vpn_providers.clone(),
                            self.vpn_pool.clone(),
                            self.conn_permits.clone(),
                            id,
                            advertised,
                            addr,
                            notes,
                            self.admin.clone(),
                            peer,
                            self.udp_providers.clone(),
                            self.udp_tuning,
                            self.udp_adaptive_plan,
                            self.vpn_punch_timeout,
                            carriers,
                            self.max_carriers,
                            Arc::clone(&self.total_rx_bytes),
                            Arc::clone(&self.total_tx_bytes),
                            relay_only,
                            pin_mtu,
                            mtu,
                            forward_accept,
                            nat_masquerade,
                            route_policy,
                            nat_udp_preferred_port,
                            reaper(ctrl_heartbeat_ms),
                            crate::admin::sanitize_client_version(&client_version),
                            options,
                        ),
                    );
                    return cut_unless_done(ended.await, &connection);
                }
                #[cfg(not(feature = "vpn"))]
                let _ = (
                    ctrl_heartbeat_ms,
                    carriers,
                    relay_only,
                    pin_mtu,
                    mtu,
                    forward_accept,
                    nat_masquerade,
                    route_policy,
                    nat_udp_preferred_port,
                );
                #[cfg(not(feature = "vpn"))]
                let _ = (&advertised, &addr, &notes, &client_version, &options); // Suppress unused warnings when vpn feature is off
                warn!(%id, "vpn not enabled on this server");
                let _ = control
                    .send(ServerMessage::VpnError(
                        "vpn not supported/enabled on this server".into(),
                    ))
                    .await;
                Ok(())
            }
            // A Heartbeat is a liveness ping for an *established* secret control
            // loop, never a valid first message. A client that opens a control
            // substream and only pings without registering is dropped.
            Some(ClientMessage::Heartbeat) => {
                warn!(%peer, "unexpected heartbeat before registration");
                Ok(())
            }
            None => Ok(()),
        }
    }

    /// Serve a public-port tunnel: bind a remote port and forward each incoming
    /// connection to the client over a fresh multiplexed substream.
    async fn serve_tunnel(
        &self,
        mut control: Delimited<mux::Stream>,
        opener: mux::Opener,
        port: u16,
        mut opts: TunnelOptions,
        peer: SocketAddr,
        transport: Option<crate::liveness::TransportReaper>,
    ) -> Result<()> {
        // Resolve effective HTTPS flags from the policy (or legacy bools if no policy).
        let capable = self.tls.is_some();
        let (eff_https, eff_force_https, downgraded) = match opts.https_policy {
            Some(policy) => resolve_https_policy(policy, capable),
            None => (opts.https, opts.force_https, false), // legacy path, byte-identical
        };

        // Handle HTTPS capability mismatches: warn (policy path) or reject (legacy path).
        if downgraded {
            let msg = "server has no TLS certificate (--cert-file/--key-file); \
                       falling back to plain HTTP for this tunnel";
            warn!(%port, "{msg}");
            // Defer the Warning send: see the ordering comment below after CarrierToken.
        } else if opts.https_policy.is_none() && opts.https && self.tls.is_none() {
            // LEGACY path: an OLD client asked for https without a cert. Preserve the
            // exact fatal behavior (old client cannot decode Warning). Byte-identical.
            control
                .send(ServerMessage::Error(
                    "server has no TLS certificate configured".into(),
                ))
                .await?;
            return Ok(());
        }

        // Apply the resolved effective flags to opts before it's cloned per-connection.
        opts.https = eff_https;
        opts.force_https = eff_force_https;

        let listener = match self
            .create_listener_preferring(port, opts.preferred_port)
            .await
        {
            Ok(listener) => listener,
            Err(err) => {
                control.send(ServerMessage::Error(err.into())).await?;
                return Ok(());
            }
        };
        let host = listener.local_addr()?.ip();
        let port = listener.local_addr()?.port();
        info!(?host, ?port, https = opts.https, "new client");
        control.send(ServerMessage::Hello(port)).await?;

        // Carrier pool: when the client requests more than one carrier, issue a
        // per-tunnel token and tell it how many extra connections to open (clamped
        // to `--max-carriers`). Those connections arrive as separate `JoinCarrier`
        // handshakes and deliver their substream openers through `carrier_rx`. The
        // data path is unchanged — only *which* connection opens each substream.
        let effective = opts.carriers.clamp(1, self.max_carriers.max(1));
        let pool = Arc::new(CarrierPool::new(mux::LinkOpener::Mux(opener)));
        // Per-tunnel connection cap: the client's `--max-conns`, never above the
        // server's. `0` (a client that predates the field) means no tunnel cap.
        // `--max-conns-per-tunnel` lowers it further.
        let tunnel_cap = self.limits.tunnel_cap(opts.max_conns);
        let tunnel_permits = (tunnel_cap != 0)
            .then(|| Arc::new(Semaphore::new(tunnel_cap.min(self.max_conns.max(1)))));
        let mut carrier_rx = if opts.carriers > 1 {
            let extra = effective - 1;
            let token = Uuid::new_v4().to_string();
            let (tx, rx) = mpsc::unbounded_channel();
            self.pending_carriers.insert(token.clone(), tx);
            // Build the RAII guard BEFORE the fallible send: if the send fails,
            // the `?` early-return unwinds through the guard's Drop and removes
            // the token. Constructing it after the send (the previous order) left
            // the token orphaned in `pending_carriers` forever on a send failure.
            let guard = TokenGuard::new(Arc::clone(&self.pending_carriers), token.clone());
            control
                .send(ServerMessage::CarrierToken { token, extra })
                .await?;
            info!(extra, "carrier pool offered");
            // The guard removes the token when this tunnel ends.
            Some((rx, guard))
        } else {
            None
        };

        // Send deferred Warning after readiness handshake (Hello + CarrierToken).
        // CRITICAL ORDERING (from Opus review): the client's one-shot registration
        // reads (client.rs:210 public Hello, :229 carrier token) BAIL on an unexpected
        // Warning by design; only the main control loop (client.rs:981) handles it
        // non-fatally (warn+continue). Therefore we send Warning AFTER the readiness
        // handshake so it is consumed on the main loop, never at a one-shot read.
        if downgraded && opts.https_policy.is_some() {
            let msg = "server has no TLS certificate (--cert-file/--key-file); \
                       falling back to plain HTTP for this tunnel";
            let _ = control.send(ServerMessage::Warning(msg.into())).await;
        }

        // Register this tunnel in the admin registry for its whole lifetime; the
        // registration is removed when this function returns (client gone).
        let registration = self.admin.register(NewEntry {
            role: Role::Public,
            peer,
            secret_id: None,
            public_port: Some(port),
            notes: opts.notes.clone(),
            basic_auth: opts.basic_auth.is_some(),
            https: eff_https,
            force_https: eff_force_https,
            carriers: opts.carriers,
            auto_reconnect: opts.auto_reconnect,
            webserver_log: opts.webserver_log,
            udp: opts.udp,
            vpn_relay_only: false,
            vpn_pin_mtu: false,
            vpn_mtu: None,
            vpn_forward_accept: false,
            vpn_nat_masquerade: false,
            vpn_route_policy: None,
            vpn_advertised: vec![],
            vpn_nat_udp_port: None,
            local_proxy_port: None,
            local_host: opts.local_host.clone(),
            local_port: (opts.local_port != 0).then_some(opts.local_port),
            // Public tunnels do not use the secret-tunnel holepunch helper flags
            // (D4 / CLAUDE.md): they are warned-and-ignored client-side.
            nat_udp_preferred_port: None,
            nat_udp_release_timeout: None,
            stun_server: None,
            upnp: false,
            try_port_prediction: false,
            // The one in force: the server may allow less than what was asked.
            max_conns: (tunnel_cap != 0).then(|| tunnel_cap.min(self.max_conns)),
            transport: crate::admin::Transport::Bore,
            identity: None,
            client_version: crate::admin::sanitize_client_version(&opts.client_version),
        });
        let active = registration.active();
        // Per-tunnel relay byte counters (shown on /admin/status#/tunnels). These
        // are summed off the hot path — once per closed proxied connection, from
        // the totals `copy_bidirectional_with_sizes` returns — never per byte.
        let (relay_tx, relay_rx) = registration.relay_bytes();

        // Register UDP direct path when the client requests it (DEC-LU3/LU4).
        #[cfg(feature = "udp")]
        let _public_deregister = if opts.udp && self.udp {
            let key = format!("port:{}", port);
            let entry = Arc::new(PublicDirectEntry {
                direct: vhost::DirectPool::default(),
                direct_stream_opens: std::sync::atomic::AtomicU64::new(0),
                direct_fallbacks: std::sync::atomic::AtomicU64::new(0),
                last_path: std::sync::atomic::AtomicU8::new(vhost::VHOST_PATH_UNKNOWN),
            });
            self.public_udp_registry
                .insert(key.clone(), Arc::clone(&entry));

            // Offer the direct path to the client. Uses the same helper the
            // renewal arm below uses, so a renewed offer can never drift from
            // the first one.
            if let Err(err) = send_public_udp_offer(
                &mut control,
                port,
                self.vhost_quic_port,
                &self.pending_public_udp,
                self.udp_tuning,
            )
            .await
            {
                warn!(%err, port, "failed to send PublicUdp offer");
            }

            Some(PublicDeregister {
                registry: Arc::clone(&self.public_udp_registry),
                pending_udp: Arc::clone(&self.pending_public_udp),
                key,
                entry,
            })
        } else {
            None
        };

        let mut heartbeat = interval(HEARTBEAT_INTERVAL);
        heartbeat.set_missed_tick_behavior(MissedTickBehavior::Delay);

        // Control-liveness reaper for public tunnels (P-4), the same shape the
        // secret and vhost loops already use. A public tunnel holds a PUBLIC
        // PORT, and the control substream is a yamux stream: a wedged-but-
        // TCP-alive client (frozen process, suspended laptop, a peer whose
        // kernel still ACKs) is invisible to both `send` (buffers into yamux)
        // and `recv` (blocks forever), so the port stayed bound until the
        // server restarted. `Option` IS the compat gate (DEC-VE2): only a
        // client that declared `ctrl_heartbeat` — and therefore actually beats
        // — is ever reaped; a legacy client gets `None` and the byte-identical
        // historical behaviour.
        let ctrl_timeout = opts.ctrl_heartbeat.then_some(self.public_ctrl_timeout);
        let mut last_recv = tokio::time::Instant::now();
        let port_name = port.to_string();
        loop {
            tokio::select! {
                _ = heartbeat.tick() => {
                    // This send is deliberately NOT bounded the way the CLIENT's
                    // heartbeat is (`client::beat_once`, P-9), and the reason is
                    // arithmetic rather than taste. A peer that never reads this
                    // substream fills its 256 KiB yamux credit and then this
                    // `send` blocks forever, which would also block the reap
                    // check below it. `ServerMessage::Heartbeat` serializes to
                    // ~15 bytes with its length delimiter, so exhausting the
                    // credit takes ~17 000 frames, i.e. ~2.4 hours at the 500 ms
                    // tick — 145x the 60 s reap deadline, which therefore always
                    // fires first. IF `public_ctrl_timeout` IS EVER RAISED past
                    // an hour, or this message ever grows, bound this send the
                    // way `beat_once` does; until then a bound would add a
                    // failure mode without removing one.
                    if control.send(ServerMessage::Heartbeat).await.is_err() {
                        // Assume that the client connection has been dropped.
                        return Ok(());
                    }
                    // Checked HERE, on the tick — never as `timeout(control.recv())`.
                    // The heartbeat branch wins this `select!` every 500 ms and
                    // would reset a recv timeout future before its deadline could
                    // ever elapse (DEC-VE3).
                    if let Some(deadline) = ctrl_timeout {
                        if last_recv.elapsed() >= deadline {
                            warn!(
                                port,
                                timeout = ?deadline,
                                "public tunnel control idle; reaping (peer wedged/abandoned) \
                                 and releasing the public port"
                            );
                            return Ok(());
                        }
                    }
                    // Transport liveness (plan 005, D3): no byte at all from a
                    // client that promised to beat — the path is dead (an ISP IP
                    // change, a dropped NAT mapping). Free the port now so the
                    // client's reconnect gets it, instead of when the kernel
                    // gives up on the socket (~15 min).
                    if let Some(idle) = crate::liveness::reap_if_due(&transport) {
                        warn!(
                            port,
                            ?idle,
                            "public tunnel connection silent; reaping (path dead) \
                             and releasing the public port"
                        );
                        return Ok(());
                    }
                }
                // Messages FROM the public client. This arm used to not exist at
                // all: the loop only ticked, accepted carriers and accepted
                // connections, so anything the client sent on the control
                // substream was never read. The visible consequence was that a
                // public `--udp` tunnel whose direct path died sent exactly one
                // `PublicUdpRenew`, waited for an answer that could not come and
                // stayed on the TCP relay for the whole life of the control
                // connection — measured at 100 s and still degraded
                // (`scripts/perf/public_idle_window.sh recover`). The vhost
                // provider loop and the SSH jump loop both answered their own
                // renewal already; only this one did not.
                msg = control.recv() => {
                    // ANY frame proves the peer is alive, including the client's
                    // own heartbeat. Advance before matching so an unexpected
                    // frame still counts as liveness.
                    last_recv = tokio::time::Instant::now();
                    match msg {
                        Ok(Some(ClientMessage::PublicUdpRenew { port: renew_port })) => {
                            #[cfg(feature = "udp")]
                            {
                                if renew_port != port {
                                    warn!(
                                        tunnel_port = port,
                                        requested = renew_port,
                                        "public udp renew for a different port; ignoring"
                                    );
                                } else if opts.udp && self.udp {
                                    if let Err(err) = send_public_udp_offer(
                                        &mut control,
                                        port,
                                        self.vhost_quic_port,
                                        &self.pending_public_udp,
                                        self.udp_tuning,
                                    )
                                    .await
                                    {
                                        warn!(%err, port, "failed to re-send PublicUdp offer");
                                        return Ok(());
                                    }
                                } else {
                                    debug!(
                                        port,
                                        "ignoring public udp renew request while udp is disabled"
                                    );
                                }
                            }
                            #[cfg(not(feature = "udp"))]
                            {
                                let _ = renew_port;
                                debug!(port, "ignoring public udp renew: built without udp");
                            }
                        }
                        // A client heartbeat keeps the substream warm and is not
                        // an error; everything else is unexpected on this loop
                        // but must never tear the tunnel down.
                        Ok(Some(ClientMessage::Heartbeat)) => {}
                        Ok(Some(other)) => {
                            debug!(port, message = %crate::shared::ControlFrameSummary::control_frame_summary(&other), "unexpected message from public client");
                        }
                        // EOF: the client closed its control substream. The
                        // tunnel is over; returning here drops the registration
                        // and frees the public port immediately instead of
                        // waiting for the next heartbeat write to fail.
                        Ok(None) => return Ok(()),
                        Err(err) => {
                            debug!(%err, port, "public control stream closed");
                            return Ok(());
                        }
                    }
                }
                // An extra connection joined the carrier pool. Cap the pool at the
                // effective size so a misbehaving client cannot grow it without bound.
                joined = pool::recv_carrier(carrier_rx.as_mut()) => {
                    if let Some(carrier) = joined {
                        if pool.push(carrier, effective as usize) {
                            info!(size = pool.len(), "carrier joined pool");
                        }
                    }
                }
                result = listener.accept() => {
                    let (stream2, addr) = match result {
                        Ok(pair) => pair,
                        Err(err) => {
                            // A transient accept error (e.g. EMFILE when out of file
                            // descriptors, or a peer that reset before we accepted)
                            // must not tear down the whole tunnel. Back off briefly to
                            // avoid busy-spinning, then keep serving.
                            warn!(%err, "failed to accept tunnel connection");
                            sleep(Duration::from_millis(100)).await;
                            continue;
                        }
                    };
                    tune_tcp(&stream2);

                    // Asked about now or, when its rules tell paths apart,
                    // once it is known what it asks for.
                    let (mut pass, mut asks) = (None, None);
                    if let Some(firewall) = &self.firewall {
                        if firewall.has_paths(&port_name) {
                            asks = Some((Arc::clone(firewall), self.proxies()));
                        } else {
                            let target = Target::new(Kind::Port, &port_name);
                            pass = firewall.enter(target, addr.ip()).settle("");
                            if pass.is_none() {
                                continue;
                            }
                        }
                    }

                    // Bound the number of concurrently proxied connections. At
                    // capacity, drop the connection rather than exhausting memory
                    // and file descriptors under a flood. The permit is released
                    // when the proxied connection finishes.
                    let permit = match Arc::clone(&self.conn_permits).try_acquire_owned() {
                        Ok(permit) => permit,
                        Err(_) => {
                            self.conn_rejections
                                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            warn!(?addr, ?port, "too many active connections, dropping");
                            continue;
                        }
                    };
                    // The tunnel's own cap, on top of the server-wide one: a
                    // flood on this port must not spend every other tunnel's
                    // share of `--max-conns`.
                    let tunnel_permit = match &tunnel_permits {
                        Some(permits) => match Arc::clone(permits).try_acquire_owned() {
                            Ok(permit) => Some(permit),
                            Err(_) => {
                                self.conn_rejections
                                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                                warn!(?addr, ?port, "tunnel at its --max-conns, dropping");
                                continue;
                            }
                        },
                        None => None,
                    };
                    let Some(ip_slot) = self.limits.try_ip(addr.ip()) else {
                        self.limits.refused();
                        debug!(?addr, ?port, "address at --max-conns-per-ip, dropping");
                        continue;
                    };
                    debug!(?addr, ?port, "new connection");

                    // The relay carrier is chosen where the relay is used, not
                    // here: a connection served on the direct path never needed
                    // one, and choosing late lets the open fail over to another
                    // live carrier.
                    let pool = Arc::clone(&pool);
                    let tls = self.tls.clone();
                    let domain = self.bind_domain.clone();
                    let opts = opts.clone();
                    let active = Arc::clone(&active);
                    let grx = Arc::clone(&self.total_rx_bytes);
                    let gtx = Arc::clone(&self.total_tx_bytes);
                    let erx = Arc::clone(&relay_rx);
                    let etx = Arc::clone(&relay_tx);
                    let access_logger = self.access_logger.clone();
                    let access_logger_dropped = Arc::clone(&self.access_logger_dropped);
                    #[cfg(feature = "udp")]
                    let public_direct_entry = if opts.udp {
                        let key = format!("port:{}", port);
                        self.public_udp_registry.get(&key).map(|e| Arc::clone(e.value()))
                    } else {
                        None
                    };
                    #[cfg(feature = "udp")]
                    let direct_fallbacks = Arc::clone(&self.direct_fallbacks);
                    #[cfg(not(feature = "udp"))]
                    let _public_direct_entry: Option<Arc<()>> = None;
                    let connection = async move {
                        let _permit = permit;
                        let _tunnel_permit = tunnel_permit;
                        let _ip_slot = ip_slot;
                        let _active = ActiveGuard::new(active);
                        // Extract webserver_log before opts is moved (Phase 3).
                        let client_wants_logging = opts.webserver_log;
                        // Terminate TLS / handle redirects at the edge as needed.
                        let edge =
                            match edge::accept(stream2, opts, tls.as_ref(), port, domain.as_deref())
                                .await
                            {
                                Ok(Some(edge)) => edge,
                                Ok(None) => return, // redirected or closed at the edge
                                Err(err) => {
                                    trace!(%err, "edge handling failed");
                                    return;
                                }
                            };
                        let (edge, visit) = match asks {
                            None => (edge, None),
                            Some((firewall, proxies)) => {
                                let name = port.to_string();
                                let asked = firewall.enter_port(&name, addr, proxies.as_ref(), edge);
                                match Box::pin(asked).await {
                                    Some((edge, visit)) => {
                                        (edge::TunnelStream::Buffered(Box::new(edge)), Some(visit))
                                    }
                                    None => return,
                                }
                            }
                        };
                        // Try direct QUIC path first (DEC-LU4), fall back to relay on error.
                        #[cfg(feature = "udp")]
                        if let Some(entry) = &public_direct_entry {
                            // Write STREAM_READY marker (DEC-LU6) with optional caller IP (Phase 3).
                            let forward_ip = if client_wants_logging {
                                Some(addr.ip().to_string())
                            } else {
                                None
                            };
                            // The deadline covers the open AND the marker write
                            // TOGETHER, exactly as the vhost relay does
                            // (`vhost::direct_open_timeout`, phase 05 F-14). On a
                            // silent peer a half-open QUIC path accepts `open_bi`
                            // and then never delivers the marker, so bounding only
                            // the open would leave the whole QUIC idle timeout as
                            // the loss window: measured at 10.00 s with
                            // `http_code=000` before this bound existed
                            // (`scripts/perf/public_idle_window.sh`).
                            let direct_stream = match entry.direct.pick() {
                                Some(direct_conn) => {
                                    let deadline = crate::vhost::direct_open_timeout();
                                    match tokio::time::timeout(deadline, async {
                                        let mut stream = direct_conn.open_stream().await?;
                                        mux::write_stream_ready(&mut stream, forward_ip.as_deref())
                                            .await?;
                                        anyhow::Ok(stream)
                                    })
                                    .await
                                    {
                                        Ok(Ok(stream)) => Some(stream),
                                        // An ANSWERED failure is not a timeout and
                                        // is not conflated with one (the I-SSH10
                                        // distinction): a client that is merely
                                        // restarting must not look like a wedged
                                        // path. Either way the SAME connection goes
                                        // to the warm TCP relay.
                                        Ok(Err(err)) => {
                                            debug!(%err, port, "public QUIC open_stream failed; using the TCP relay");
                                            None
                                        }
                                        Err(_) => {
                                            warn!(
                                                ?deadline,
                                                port,
                                                "public QUIC direct open timed out; serving this \
                                                 connection on the warm TCP relay"
                                            );
                                            None
                                        }
                                    }
                                }
                                None => None,
                            };
                            if let Some(stream) = direct_stream {
                                let mut stream = stream;
                                {
                                        entry.direct_stream_opens.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                                        entry.last_path.store(
                                            crate::vhost::VHOST_PATH_DIRECT,
                                            std::sync::atomic::Ordering::Relaxed,
                                        );
                                        // Count bytes LIVE as they flow (not only on close) so the
                                        // admin TX/RX columns update for long-lived connections.
                                        let counted = crate::shared::CountingStream::new(
                                            edge,
                                            Arc::clone(&erx),
                                            Arc::clone(&etx),
                                            Arc::clone(&grx),
                                            Arc::clone(&gtx),
                                        );
                                        // Wrap in tap if logger is present (Phase 2.1 — I-WL1 guard).
                                        let result = if let Some(logger) = &access_logger {
                                            let tx = logger.sender_for(&port.to_string(), crate::weblog::PathLayout::Flat);
                                            let mut tap = crate::weblog::HttpAccessTap::new(counted, Some(addr.ip().to_string()), tx, access_logger_dropped.clone());
                                            firewall::carry(&mut tap, &mut stream, visit).await
                                        } else {
                                            let mut counted = counted;
                                            firewall::carry(&mut counted, &mut stream, visit).await
                                        };
                                        if let Err(err) = result {
                                            trace!(%err, "direct proxied connection closed");
                                        }
                                        return;
                                }
                            }
                            // The direct path was offered and did not carry THIS
                            // connection. Count it twice on purpose: once on the
                            // tunnel (so an operator can see which tunnel is
                            // degraded) and once server-wide (the existing
                            // `direct_fallbacks` metric), and publish the path so a
                            // permanently-degraded tunnel is not indistinguishable
                            // from a healthy one.
                            entry
                                .direct_fallbacks
                                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            entry.last_path.store(
                                crate::vhost::VHOST_PATH_RELAY,
                                std::sync::atomic::Ordering::Relaxed,
                            );
                            direct_fallbacks.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        }

                        // Relay fallback. Announce the lazily-opened substream so the
                        // client dials the local service before any payload flows (Phase 3).
                        let forward_ip = if client_wants_logging {
                            Some(addr.ip().to_string())
                        } else {
                            None
                        };
                        match pool.open_ready(forward_ip.as_deref(), Some(addr)).await {
                            Ok(mut stream) => {
                                // Count bytes LIVE as they flow (not only on close) so the
                                // admin TX/RX columns update for long-lived connections.
                                let counted = crate::shared::CountingStream::new(
                                    edge,
                                    Arc::clone(&erx),
                                    Arc::clone(&etx),
                                    Arc::clone(&grx),
                                    Arc::clone(&gtx),
                                );
                                // Wrap in tap if logger is present (Phase 2.1 — I-WL1 guard).
                                let result = if let Some(logger) = &access_logger {
                                    let tx = logger.sender_for(&port.to_string(), crate::weblog::PathLayout::Flat);
                                    let mut tap = crate::weblog::HttpAccessTap::new(counted, Some(addr.ip().to_string()), tx, access_logger_dropped.clone());
                                    firewall::carry(&mut tap, &mut stream, visit).await
                                } else {
                                    let mut counted = counted;
                                    firewall::carry(&mut counted, &mut stream, visit).await
                                };
                                if let Err(err) = result {
                                    trace!(%err, "proxied connection closed");
                                }
                            }
                            Err(err) => warn!(%err, "failed to open multiplexed stream"),
                        }
                    };
                    tokio::spawn(firewall::during(pass.map(Pass::revoked), connection));
                }
            }
        }
    }

    /// Serve an extra connection that joins a public tunnel's carrier pool: match
    /// its `token` to the pending tunnel, hand that tunnel this connection's
    /// substream opener, then hold the connection open (reading the control
    /// substream only to detect teardown) so the pool can use it. When the
    /// connection drops, the carrier is marked dead and pruned by the tunnel loop.
    async fn serve_carrier(
        &self,
        mut control: Delimited<mux::Stream>,
        opener: mux::Opener,
        token: String,
    ) -> Result<()> {
        // The token is a 122-bit random UUID, so a hash-map lookup is adequate (it
        // cannot be feasibly guessed; a constant-time scan would only leak the
        // pool count via timing). An unknown/expired token is rejected quietly.
        let Some(tx) = self.pending_carriers.get(&token).map(|e| e.value().clone()) else {
            warn!("carrier join with unknown token");
            return Ok(());
        };
        let carrier = Carrier::new(mux::LinkOpener::Mux(opener));
        let alive = Arc::clone(&carrier.alive);
        if tx.send(carrier).is_err() {
            // The tunnel ended between the lookup and the send.
            return Ok(());
        }
        info!("carrier connection joined");
        // The client sends nothing more on this substream; recv resolves only when
        // the connection drops (gracefully → None, hard kill → keepalive → Err).
        while let Ok(Some(_)) = control.recv::<ClientMessage>().await {}
        alive.store(false, Ordering::Relaxed);
        Ok(())
    }
}

/// Outcome of the server-wide direct-path admission check (phase 02.3).
#[cfg(feature = "udp")]
enum DirectAdmission {
    /// Admitted. `Some` carries the slot to hold for the connection's life;
    /// `None` means no budget is configured, i.e. the historical behaviour.
    Admitted(Option<tokio::sync::OwnedSemaphorePermit>),
    /// The budget is full. The caller closes this connection so the provider
    /// keeps the warm TCP relay for the same carrier — never a failed request.
    RefusedForBudget,
}

/// Take one direct-path admission slot, counting a refusal.
///
/// Deliberately non-blocking: waiting for a slot would leave the provider's
/// carrier neither direct nor relayed for as long as the wait lasted, whereas
/// an immediate refusal puts it on the warm relay at once — which F-8 measured
/// as the faster transport on a clean network anyway.
#[cfg(feature = "udp")]
fn admit_direct(permits: &Option<Arc<Semaphore>>, refusals: &AtomicU64) -> DirectAdmission {
    let Some(sem) = permits.clone() else {
        return DirectAdmission::Admitted(None);
    };
    match Semaphore::try_acquire_owned(sem) {
        Ok(slot) => DirectAdmission::Admitted(Some(slot)),
        Err(_) => {
            refusals.fetch_add(1, Ordering::Relaxed);
            DirectAdmission::RefusedForBudget
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A handshake that never completes is cut at the bound instead of holding
    /// its task and descriptor for ever; a completed one passes through.
    #[tokio::test(start_paused = true)]
    async fn a_stalled_tls_handshake_is_bounded() {
        let stalled = bounded_tls_handshake(std::future::pending::<std::io::Result<()>>()).await;
        assert_eq!(stalled.unwrap_err().kind(), std::io::ErrorKind::TimedOut);
        let done = bounded_tls_handshake(async { Ok::<_, std::io::Error>(7) }).await;
        assert_eq!(done.unwrap(), 7);
    }

    /// F-6 / phase 02.1: the admin config view must report the direct-UDP
    /// windows actually in force on a default-configured server. Three of these
    /// four fields were hardcoded literals that had drifted — the view claimed a
    /// 16 MiB connection window against a real 256 MiB, i.e. a **1:1**
    /// connection/stream ratio, which is a configuration `CLAUDE.md` forbids
    /// (it is the carriers=1 stall). An operator reading the API to size a host
    /// was reading fiction.
    #[test]
    fn config_view_udp_defaults_are_derived_from_the_tuning_in_force() {
        let server = Server::new(1024..=65535, None);
        let view = &server.config_view;
        let d = UdpDirectTuning::default();

        assert_eq!(
            view.udp_stream_receive_window,
            crate::shared::format_iec_size(d.stream_receive_window as u64)
        );
        assert_eq!(
            view.udp_connection_receive_window,
            crate::shared::format_iec_size(d.connection_receive_window as u64)
        );
        assert_eq!(
            view.udp_send_window,
            crate::shared::format_iec_size(d.send_window)
        );
        assert_eq!(view.udp_max_streams, d.max_direct_streams);

        // And the invariant those numbers exist to express, asserted on the
        // reported strings rather than on the constants — a view that parses
        // back to a 1:1 ratio is the bug, whatever the constants say.
        assert_eq!(view.udp_connection_receive_window, "256MiB");
        assert_eq!(view.udp_stream_receive_window, "16MiB");
    }

    #[test]
    fn format_iec_size_only_rounds_exact_multiples() {
        use crate::shared::format_iec_size;
        assert_eq!(format_iec_size(16 * 1024 * 1024), "16MiB");
        assert_eq!(format_iec_size(256 * 1024 * 1024), "256MiB");
        assert_eq!(format_iec_size(2 * 1024 * 1024 * 1024), "2GiB");
        assert_eq!(format_iec_size(64 * 1024), "64KiB");
        // Not an exact multiple: raw bytes, because a rounded string fed back
        // into `--udp-connection-receive-window` would change the value.
        assert_eq!(format_iec_size(1024 * 1024 + 1), "1048577");
        assert_eq!(format_iec_size(0), "0");
    }

    /// Phase 02.3: N+1 direct admissions against a budget of N must yield
    /// exactly N admissions and one refusal, and the refusal must be counted.
    /// The refused carrier is not a failure — it takes the warm TCP relay.
    #[cfg(feature = "udp")]
    #[test]
    fn direct_admission_budget_admits_exactly_the_slot_count() {
        let refusals = AtomicU64::new(0);
        let permits = Some(Arc::new(Semaphore::new(3)));

        // Hold every admitted slot, the way a live connection does.
        let mut held = Vec::new();
        for i in 0..3 {
            match admit_direct(&permits, &refusals) {
                DirectAdmission::Admitted(slot) => {
                    held.push(slot.expect("a configured budget hands out a slot"));
                }
                DirectAdmission::RefusedForBudget => panic!("refused admission {i} of 3"),
            }
        }
        assert_eq!(refusals.load(Ordering::Relaxed), 0);

        // The fourth is refused.
        assert!(matches!(
            admit_direct(&permits, &refusals),
            DirectAdmission::RefusedForBudget
        ));
        assert_eq!(refusals.load(Ordering::Relaxed), 1);

        // A closed connection releases its slot, and the next carrier is
        // admitted again — the bound is concurrent, not cumulative.
        drop(held.pop());
        assert!(matches!(
            admit_direct(&permits, &refusals),
            DirectAdmission::Admitted(Some(_))
        ));
        assert_eq!(refusals.load(Ordering::Relaxed), 1);
    }

    /// No budget configured must stay byte-for-byte the historical path: every
    /// authenticated direct connection admitted, no permit, no counter.
    #[cfg(feature = "udp")]
    #[test]
    fn direct_admission_without_a_budget_never_refuses() {
        let refusals = AtomicU64::new(0);
        for _ in 0..1000 {
            match admit_direct(&None, &refusals) {
                DirectAdmission::Admitted(slot) => assert!(slot.is_none()),
                DirectAdmission::RefusedForBudget => panic!("refused with no budget configured"),
            }
        }
        assert_eq!(refusals.load(Ordering::Relaxed), 0);
    }

    /// The budget wiring an operator actually touches: a derived plan's slot
    /// count reaches the semaphore, and `None` restores the unbounded path.
    #[cfg(feature = "udp")]
    #[test]
    fn set_udp_direct_slots_installs_the_derived_budget() {
        let mut server = Server::new(1024..=65535, None);
        assert_eq!(server.udp_direct_slots(), None);

        let plan = UdpDirectTuning::from_memory_budget(512 * 1024 * 1024, 4);
        assert_eq!(plan.direct_slots, 4);
        server.set_udp_direct_slots(Some(plan.direct_slots));
        assert_eq!(server.udp_direct_slots(), Some(4));

        server.set_udp_direct_slots(None);
        assert_eq!(server.udp_direct_slots(), None);
        // A nonsensical zero budget still admits one connection rather than
        // refusing the direct path outright.
        server.set_udp_direct_slots(Some(0));
        assert_eq!(server.udp_direct_slots(), Some(1));
    }

    #[test]
    fn t_compute_rate_bps_zero_dt() {
        // Zero time delta should always return 0.
        assert_eq!(compute_rate_bps(0, 100, 0), 0);
        assert_eq!(compute_rate_bps(100, 200, 0), 0);
    }

    #[test]
    fn t_compute_rate_bps_growth() {
        // 100 bytes in 1000ms = 100 B/s.
        assert_eq!(compute_rate_bps(0, 100, 1000), 100);
        // 1000 bytes in 500ms = 2000 B/s.
        assert_eq!(compute_rate_bps(0, 1000, 500), 2000);
        // 1024 bytes in 1024ms ≈ 1000 B/s.
        assert_eq!(compute_rate_bps(0, 1024, 1024), 1000);
    }

    #[test]
    fn t_compute_rate_bps_decrease() {
        // Current bytes < previous bytes (wrapped or decreased) → 0.
        assert_eq!(compute_rate_bps(200, 100, 1000), 0);
        assert_eq!(compute_rate_bps(1000, 500, 1000), 0);
    }

    #[test]
    fn t_compute_rate_bps_large_values() {
        // Large byte counts should not overflow (using u128 intermediate).
        // 1 GB transferred in 1000ms = 1 GB/s ≈ 1_000_000_000 B/s.
        let gb = 1_000_000_000u64;
        let rate = compute_rate_bps(0, gb, 1000);
        assert_eq!(rate, gb); // 1 GB/s
    }

    #[test]
    fn t_compute_rate_bps_saturation() {
        // Saturation: rate when saturating an interval.
        // 1 MB in 1s = 1,000,000 B/s.
        assert_eq!(compute_rate_bps(0, 1_000_000, 1000), 1_000_000);
    }

    #[test]
    fn ssh_jump_phase_one_scaffolding_is_disabled_and_empty() {
        let server = Server::new(1024..=65535, Some("must-not-leak"));
        assert_eq!(server.ssh_jump_base_domain, None);
        assert!(server.ssh_jump_registry.is_empty());
        assert!(server.pending_ssh_jump_udp.is_empty());

        let view = server.config_view();
        let config = serde_json::to_value(view.as_ref()).unwrap();
        assert_eq!(config["ssh_jump_enabled"], false);
        assert!(config["ssh_jump_base_domain"].is_null());
        assert!(config.get("secret").is_none());
        assert!(!config.to_string().contains("must-not-leak"));
    }

    #[test]
    fn ssh_jump_compose_direct_port_does_not_collide_with_stun() {
        assert!(!direct_udp_collides_with_stun(7835, 443));
        assert!(direct_udp_collides_with_stun(443, 443));

        let mut server = Server::new(1024..=65535, None);
        server.set_vhost_quic_port(443);
        server
            .set_ssh_jump_base_domain(Some("ssh.example.test".to_string()))
            .unwrap();
        let config = serde_json::to_value(server.config_view().as_ref()).unwrap();
        assert_eq!(config["control_port"], 7835);
        assert_eq!(config["ssh_jump_direct_quic_port"], 443);
    }

    #[cfg(feature = "ssh-gateway")]
    #[test]
    fn ssh_jump_configuration_populates_sanitized_view() {
        let dir = tempfile::tempdir().unwrap();
        let keys = dir.path().join("authorized_keys.d");
        std::fs::create_dir(&keys).unwrap();
        let mut server = Server::new(1024..=65535, Some("must-not-leak"));
        server.set_vhost_quic_port(8443);
        server
            .set_ssh_jump_base_domain(Some("SSH.Example.Test.".to_string()))
            .unwrap();
        server
            .set_ssh_gateway(crate::sshgw::SshGatewayConfig {
                port: Some(2222),
                host_key_file: dir.path().join("host-key"),
                authorized_keys_dir: Some(keys),
                passwords_file: None,
                banner: Some("test banner".to_string()),
                window_size: crate::sshgw::SSH_DEFAULT_WINDOW_SIZE,
                advertise_address: Some("bore.example.test".to_string()),
                advertise_port: Some(443),
            })
            .unwrap();

        let view = server.config_view();
        let config = serde_json::to_value(view.as_ref()).unwrap();
        assert_eq!(config["ssh_gateway"], true);
        assert_eq!(config["ssh_jump_enabled"], true);
        assert_eq!(config["ssh_jump_base_domain"], "ssh.example.test");
        assert_eq!(config["ssh_jump_classic_auth_required"], true);
        assert_eq!(config["ssh_jump_direct_quic_port"], 8443);
        assert_eq!(config["ssh_port"], 2222);
        assert_eq!(config["ssh_advertise_port"], 443);
        assert_eq!(config["ssh_auth_pubkey"], true);
        assert_eq!(config["ssh_auth_password"], false);
        assert_eq!(config["ssh_banner"], true);
        assert!(!config.to_string().contains("must-not-leak"));
    }

    /// The failure an operator actually sees when a non-root container is
    /// switched to host networking. It must name the listener, the port, and a
    /// remedy that works — `cap_add` is the natural guess and was MEASURED not
    /// to help, so the message says so rather than leaving it to be discovered.
    #[test]
    fn a_refused_low_port_names_the_threshold_and_the_remedies() {
        let err = io::Error::from(io::ErrorKind::PermissionDenied);
        let msg = bind_failure_message(
            "vhost HTTPS frontend",
            IpAddr::V4(Ipv4Addr::UNSPECIFIED),
            443,
            &err,
            Some(1024),
        );
        assert!(msg.contains("vhost HTTPS frontend"), "{msg}");
        assert!(msg.contains("443"), "{msg}");
        assert!(msg.contains("ip_unprivileged_port_start"), "{msg}");
        assert!(msg.contains("network_mode: host"), "{msg}");
        assert!(msg.contains("user: \"0:0\""), "{msg}");
        assert!(msg.contains("NET_BIND_SERVICE"), "{msg}");
    }

    /// The other half of the same gate, and the one that keeps the advice
    /// honest: on a host that has ALREADY lowered the threshold, a refusal is
    /// not the non-root case and telling the operator to lower it again would
    /// be confidently wrong.
    #[test]
    fn a_refusal_above_the_threshold_is_never_blamed_on_the_sysctl() {
        let err = io::Error::from(io::ErrorKind::PermissionDenied);
        let msg = bind_failure_message(
            "control",
            IpAddr::V4(Ipv4Addr::UNSPECIFIED),
            443,
            &err,
            Some(0),
        );
        assert!(!msg.contains("sysctl -w"), "{msg}");
        assert!(msg.contains("not the usual non-root case"), "{msg}");
    }

    /// A port collision must not be dressed up as a permissions problem — under
    /// host networking it is the likelier of the two.
    #[test]
    fn a_busy_port_says_so_and_offers_no_sysctl_advice() {
        let err = io::Error::from(io::ErrorKind::AddrInUse);
        let msg = bind_failure_message(
            "control",
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            7835,
            &err,
            Some(1024),
        );
        assert!(msg.contains("already holds that port"), "{msg}");
        assert!(!msg.contains("ip_unprivileged_port_start"), "{msg}");
    }

    /// Where the knob does not exist (non-Linux), the message stays plain
    /// rather than inventing a cause.
    #[test]
    fn without_the_kernel_knob_no_cause_is_invented() {
        let err = io::Error::from(io::ErrorKind::PermissionDenied);
        let msg =
            bind_failure_message("control", IpAddr::V4(Ipv4Addr::UNSPECIFIED), 80, &err, None);
        assert!(msg.contains("failed to bind the control listener"), "{msg}");
        assert!(!msg.contains("ip_unprivileged_port_start"), "{msg}");
    }
}

#[cfg(test)]
mod web_transfer_config_tests {
    use super::Server;

    #[test]
    fn disabled_server_has_no_registry() {
        let server = Server::new(1024..=65535, None);
        assert!(server.web_transfer().is_none());
        let view = serde_json::to_value(server.config_view().as_ref()).unwrap();
        assert_eq!(view["web_transfer_enabled"], false);
        assert!(view["web_transfer_base_origin"].is_null());
    }

    #[test]
    fn enabled_server_constructs_one_shared_registry() {
        let mut server = Server::new(1024..=65535, None);
        let args = crate::web_transfer::WebTransferServerArgs {
            base_url: Some("https://files.example.com".to_string()),
            ..crate::web_transfer::WebTransferServerArgs::default()
        };
        let config = crate::web_transfer::resolve_server_config(&args, false, 7835)
            .unwrap()
            .unwrap();
        server.set_web_transfer(config).unwrap();
        let first = server.web_transfer().unwrap();
        let second = server.web_transfer().unwrap();
        assert!(std::sync::Arc::ptr_eq(&first, &second));
        assert_eq!(
            first.totals(),
            crate::web_transfer::WebTransferLimits::default()
        );
        let view = serde_json::to_value(server.config_view().as_ref()).unwrap();
        assert_eq!(view["web_transfer_enabled"], true);
        assert_eq!(
            view["web_transfer_base_origin"],
            "https://files.example.com"
        );
    }

    /// A config view installed AFTER the service was enabled must not erase
    /// what the service published.
    ///
    /// This is the real shape of `main.rs`: it enables web transfer while the
    /// resolved config is in hand, then builds its own `ConfigView` from the
    /// CLI values — which do not know the resolved limits — and installs it.
    /// Before the fix that second install replaced the enabled bit with
    /// `false` and every total with `null`, so a real server reported "web
    /// transfer is off" on `/admin/api/v1/config` while serving the rooms,
    /// and no Rust test saw it: a test builds its `Server` directly and never
    /// installs a second view. Found by the `T-WEBUI-E2E` group in
    /// `scripts/admin_dashboard_test.sh`, which reads a REAL server.
    #[test]
    fn a_config_view_installed_later_keeps_the_web_transfer_totals() {
        let mut server = Server::new(1024..=65535, None);
        let args = crate::web_transfer::WebTransferServerArgs {
            base_url: Some("https://files.example.com".to_string()),
            max_rooms: 5,
            max_relays_global: 2,
            ..crate::web_transfer::WebTransferServerArgs::default()
        };
        let config = crate::web_transfer::resolve_server_config(&args, false, 7835)
            .unwrap()
            .unwrap();
        server.set_web_transfer(config).unwrap();

        // The view main.rs builds: every web-transfer field at its default,
        // because the CLI literal cannot know the resolved values.
        let mut later = (*server.config_view()).clone();
        later.web_transfer_enabled = false;
        later.web_transfer_base_origin = None;
        later.web_transfer_max_rooms = None;
        later.web_transfer_max_relays = None;
        later.web_transfer_stun_count = None;
        server.set_config_view(later);

        let view = serde_json::to_value(server.config_view().as_ref()).unwrap();
        assert_eq!(view["web_transfer_enabled"], true);
        assert_eq!(
            view["web_transfer_base_origin"],
            "https://files.example.com"
        );
        assert_eq!(view["web_transfer_max_rooms"], 5);
        assert_eq!(view["web_transfer_max_relays"], 2);
        assert!(
            view["web_transfer_stun_count"].is_u64(),
            "the STUN count came back as {}",
            view["web_transfer_stun_count"]
        );
        // ... and a DISABLED server is still untouched by the same path.
        let mut plain = Server::new(1024..=65535, None);
        let plain_view = (*plain.config_view()).clone();
        plain.set_config_view(plain_view);
        let view = serde_json::to_value(plain.config_view().as_ref()).unwrap();
        assert_eq!(view["web_transfer_enabled"], false);
        assert!(view["web_transfer_max_rooms"].is_null());
    }
}

#[cfg(test)]
mod fast_link_config_tests {
    use super::Server;
    use crate::vhost::{VhostConfig, VhostModeCfg};

    fn vhost_cfg(base_domain: &str) -> VhostConfig {
        VhostConfig {
            base_domain: base_domain.to_string(),
            mode: VhostModeCfg::Http,
            http_port: 0,
            https_port: 0,
            cert_file: None,
            key_file: None,
            default_headers: Default::default(),
            default_response_headers: Default::default(),
            reservations: Vec::new(),
            forwarded_headers: true,
            trusted_proxies: Vec::new(),
        }
    }

    fn fast_config(host: &str) -> crate::fast_link::FastLinkConfig {
        crate::fast_link::FastLinkConfig {
            host: host.to_string(),
            label: host.split('.').next().unwrap().to_string(),
            auth: crate::basicauth::BasicAuth::parse("u:p").unwrap(),
            wait_timeout: std::time::Duration::from_secs(3600),
            max_active: 32,
        }
    }

    /// A self-signed certificate covering `fast.bore.tld`, built entirely in
    /// memory (no disk I/O): enough to make the control-port HTTPS check pass.
    fn test_tls_acceptor() -> tokio_rustls::TlsAcceptor {
        let cert = rcgen::generate_simple_self_signed(vec!["fast.bore.tld".to_string()])
            .expect("self-signed cert");
        let cert_pem = cert.cert.pem();
        let key_pem = cert.signing_key.serialize_pem();
        crate::transport::server_tls_from_pem(cert_pem.as_bytes(), key_pem.as_bytes())
            .expect("build TLS acceptor")
    }

    /// D20: every validation `Server::set_fast_link` performs, in order, each
    /// with its exact error message, plus the success case.
    #[test]
    fn set_fast_link_requires_vhost_https_and_a_distinct_web_origin() {
        // 1. No vhost frontend configured at all.
        let mut server = Server::new(20200..=20200, None);
        let err = server
            .set_fast_link(fast_config("fast.bore.tld"))
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "fast link transfer requires the vhost frontend (--vhost-config or --vhost-base-domain)"
        );

        // 2. Vhost configured, but no HTTPS anywhere (no vhost cert, no
        //    control-port TLS).
        let mut server = Server::new(20201..=20201, None);
        server.set_vhost(vhost_cfg("bore.tld")).unwrap();
        let err = server
            .set_fast_link(fast_config("fast.bore.tld"))
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "fast link transfer requires HTTPS: configure --vhost-cert-file/--vhost-key-file or the control port --cert-file/--key-file"
        );

        // 2b. A vhost certificate is loaded but `mode: http` keeps the HTTPS
        //     frontend closed: still no HTTPS. The same certificate under
        //     `mode: auto` serves HTTPS and is accepted.
        let dir = tempfile::tempdir().unwrap();
        let cert = rcgen::generate_simple_self_signed(vec!["*.bore.tld".to_string()]).unwrap();
        let cert_path = dir.path().join("cert.pem");
        let key_path = dir.path().join("key.pem");
        std::fs::write(&cert_path, cert.cert.pem()).unwrap();
        std::fs::write(&key_path, cert.signing_key.serialize_pem()).unwrap();
        let with_cert = |mode: VhostModeCfg| VhostConfig {
            mode,
            cert_file: Some(cert_path.clone()),
            key_file: Some(key_path.clone()),
            ..vhost_cfg("bore.tld")
        };
        let mut server = Server::new(20205..=20205, None);
        server.set_vhost(with_cert(VhostModeCfg::Http)).unwrap();
        let err = server
            .set_fast_link(fast_config("fast.bore.tld"))
            .unwrap_err();
        assert!(err
            .to_string()
            .starts_with("fast link transfer requires HTTPS"));
        let mut server = Server::new(20206..=20206, None);
        server.set_vhost(with_cert(VhostModeCfg::Auto)).unwrap();
        server.set_fast_link(fast_config("fast.bore.tld")).unwrap();
        // Unified topology: the vhost HTTPS port IS the control port, whose
        // plain listener never uses the vhost certificate.
        let mut server = Server::new(20207..=20207, None);
        server.set_control_port(7835);
        server
            .set_vhost(VhostConfig {
                https_port: 7835,
                ..with_cert(VhostModeCfg::Auto)
            })
            .unwrap();
        let err = server
            .set_fast_link(fast_config("fast.bore.tld"))
            .unwrap_err();
        assert!(err
            .to_string()
            .starts_with("fast link transfer requires HTTPS"));

        // 3. HTTPS present (control port), but the host is also the web
        //    transfer origin.
        let mut server = Server::new(20202..=20202, None);
        server.set_vhost(vhost_cfg("bore.tld")).unwrap();
        server.set_tls(test_tls_acceptor());
        let web_args = crate::web_transfer::WebTransferServerArgs {
            base_url: Some("https://fast.bore.tld".to_string()),
            ..crate::web_transfer::WebTransferServerArgs::default()
        };
        let web_config = crate::web_transfer::resolve_server_config(&web_args, false, 7835)
            .unwrap()
            .unwrap();
        server.set_web_transfer(web_config).unwrap();
        let err = server
            .set_fast_link(fast_config("fast.bore.tld"))
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "fast link transfer host 'fast.bore.tld' is also the web transfer origin; use a different label"
        );

        // 4. Already configured: a second call is rejected even for a
        //    different host.
        let mut server = Server::new(20203..=20203, None);
        server.set_vhost(vhost_cfg("bore.tld")).unwrap();
        server.set_tls(test_tls_acceptor());
        server.set_fast_link(fast_config("fast.bore.tld")).unwrap();
        let err = server
            .set_fast_link(fast_config("other.bore.tld"))
            .unwrap_err();
        assert_eq!(err.to_string(), "fast link transfer is already configured");

        // Ok case: vhost + HTTPS + a distinct host, first call.
        let mut server = Server::new(20204..=20204, None);
        server.set_vhost(vhost_cfg("bore.tld")).unwrap();
        server.set_tls(test_tls_acceptor());
        server.set_fast_link(fast_config("fast.bore.tld")).unwrap();
        let fast = server.fast_link().expect("fast link installed");
        assert_eq!(fast.host(), "fast.bore.tld");
        assert_eq!(fast.label(), "fast");
    }
}
