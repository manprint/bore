//! Shared data structures, utilities, and protocol definitions.

use std::net::SocketAddr;
use std::sync::OnceLock;
use std::time::Duration;

use anyhow::{Context, Result};
use futures_util::{SinkExt, StreamExt};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use socket2::{SockRef, TcpKeepalive};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio::time::timeout;
use tokio_util::codec::{AnyDelimiterCodec, Framed, FramedParts};
use tracing::trace;
use uuid::Uuid;

/// TCP port used for control connections with the server.
pub const CONTROL_PORT: u16 = 7835;

/// Maximum byte length for a JSON frame in the stream.
///
/// Sized for the largest legitimate control frame: an `UdpPunch` carrying a
/// full candidate-model-v2 rider — up to [`crate::holepunch::MAX_UDP_CANDIDATES`]
/// (16) addresses BOTH as the legacy plain list and as typed candidates, plus
/// capabilities, the structured NAT profile, and the server-computed adaptive
/// plan (plan Fase 3; ~2.5 KiB worst case at 16 candidates). The old 1024-byte
/// cap silently broke UDP negotiation once port prediction pushed a v2 offer
/// past it ("frame error, invalid byte length" → relay fallback). Still a
/// tight bound on untrusted control-channel input.
pub const MAX_FRAME_LENGTH: usize = 8192;

/// Number of random bytes in a UDP hole-punch session nonce. The shared QUIC
/// authentication token is derived from this nonce and the tunnel secret.
pub const UDP_NONCE_LEN: usize = 16;

/// Transparent byte-counting wrapper around a relay stream: bytes READ from the
/// inner stream bump `rx`/`grx`, bytes WRITTEN to it bump `tx`/`gtx`. The adds
/// happen on every poll, so the per-entry and global counters reflect traffic
/// LIVE — while the connection is still open — not only when it closes. Used by
/// every data-plane splice (public/secret/vhost/vpn relay) so the admin page's
/// TX/RX columns update for long-lived connections instead of reading 0 forever.
///
/// It is byte-for-byte transparent (only atomic adds; never alters or buffers
/// payload) and forwards `poll_shutdown`, so half-close propagation is preserved.
pub(crate) struct CountingStream<S> {
    pub(crate) inner: S,
    /// Counter for bytes read from `inner` (per-entry rx).
    pub(crate) rx: std::sync::Arc<std::sync::atomic::AtomicU64>,
    /// Counter for bytes written to `inner` (per-entry tx).
    pub(crate) tx: std::sync::Arc<std::sync::atomic::AtomicU64>,
    /// Global rx counter (server total).
    pub(crate) grx: std::sync::Arc<std::sync::atomic::AtomicU64>,
    /// Global tx counter (server total).
    pub(crate) gtx: std::sync::Arc<std::sync::atomic::AtomicU64>,
    /// Optional per-PROXIED-CONNECTION bulk classifier (phase 03.1).
    ///
    /// The four counters above are per-subdomain and server-wide, which is the
    /// wrong granularity for scheduling: the question a scheduler asks is how
    /// much *this* connection has moved. Attached only on the paths that
    /// schedule (currently the vhost relay); `None` everywhere else, so those
    /// splices are byte-for-byte unchanged.
    pub(crate) bulk: Option<std::sync::Arc<crate::pool::BulkTicket>>,
    /// A second place where the same bytes are counted: the provider of a secret
    /// tunnel, beside its consumer.
    pub(crate) served: Option<crate::pool::Served>,
}

impl<S> CountingStream<S> {
    /// Wrap `inner`, counting reads into `rx`/`grx` and writes into `tx`/`gtx`.
    pub(crate) fn new(
        inner: S,
        rx: std::sync::Arc<std::sync::atomic::AtomicU64>,
        tx: std::sync::Arc<std::sync::atomic::AtomicU64>,
        grx: std::sync::Arc<std::sync::atomic::AtomicU64>,
        gtx: std::sync::Arc<std::sync::atomic::AtomicU64>,
    ) -> Self {
        Self {
            inner,
            rx,
            tx,
            grx,
            gtx,
            bulk: None,
            served: None,
        }
    }

    /// Also count every byte in `served`.
    pub(crate) fn served_by(mut self, served: &crate::pool::Served) -> Self {
        self.served = Some(served.clone());
        self
    }

    /// Also feed every byte moved to `bulk`, so this connection classifies
    /// itself. A separate builder rather than a new `new` parameter: every
    /// other splice in the codebase calls `new` and must stay untouched.
    pub(crate) fn watching_bulk(mut self, bulk: std::sync::Arc<crate::pool::BulkTicket>) -> Self {
        self.bulk = Some(bulk);
        self
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for CountingStream<S> {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let before = buf.filled().len();
        let res = std::pin::Pin::new(&mut self.inner).poll_read(cx, buf);
        if let std::task::Poll::Ready(Ok(())) = &res {
            let n = (buf.filled().len() - before) as u64;
            self.rx.fetch_add(n, std::sync::atomic::Ordering::Relaxed);
            self.grx.fetch_add(n, std::sync::atomic::Ordering::Relaxed);
            if let Some(bulk) = &self.bulk {
                bulk.record(n);
            }
            if let Some(served) = &self.served {
                served
                    .rx_bytes
                    .fetch_add(n, std::sync::atomic::Ordering::Relaxed);
            }
        }
        res
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for CountingStream<S> {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        let res = std::pin::Pin::new(&mut self.inner).poll_write(cx, buf);
        if let std::task::Poll::Ready(Ok(n)) = &res {
            self.tx
                .fetch_add(*n as u64, std::sync::atomic::Ordering::Relaxed);
            self.gtx
                .fetch_add(*n as u64, std::sync::atomic::Ordering::Relaxed);
            if let Some(bulk) = &self.bulk {
                bulk.record(*n as u64);
            }
            if let Some(served) = &self.served {
                served
                    .tx_bytes
                    .fetch_add(*n as u64, std::sync::atomic::Ordering::Relaxed);
            }
        }
        res
    }

    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// What a VPN client was started with, beside what the link itself needs to know.
/// The server only shows it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VpnOptions {
    /// `--auto-reconnect`.
    #[serde(default)]
    pub auto_reconnect: bool,
    /// `--tun-queues`.
    #[serde(default)]
    pub tun_queues: u16,
    /// `--no-route-manage`: routes and NAT are left to who runs it.
    #[serde(default)]
    pub no_route_manage: bool,
    /// `--stun-server`.
    #[serde(default)]
    pub stun_server: Option<String>,
    /// `--upnp`.
    #[serde(default)]
    pub upnp: bool,
    /// `--try-port-prediction`.
    #[serde(default)]
    pub try_port_prediction: bool,
    /// `--nat-udp-release-timeout`, in seconds.
    #[serde(default)]
    pub nat_udp_release_timeout: u64,
}

impl VpnOptions {
    /// As it is kept: the text is of whoever wrote the client.
    #[cfg(feature = "vpn")]
    pub(crate) fn bounded(mut self) -> Self {
        let kept = |text: String| text.chars().filter(|c| !c.is_control()).take(100).collect();
        self.stun_server = self.stun_server.map(kept);
        self
    }
}

/// Serde default for VPN relay carrier counts: old peers without the field
/// behave exactly like a single-carrier build.
fn default_vpn_carriers() -> u16 {
    1
}

/// Default per-direction buffer used when proxying data between two streams.
///
/// 256 KiB is tuned for large-file throughput on high bandwidth-delay-product
/// links (far above Tokio's 8 KiB default), while keeping per-connection memory
/// bounded. Override at runtime with [`proxy_buffer_size`].
pub const DEFAULT_PROXY_BUFFER_SIZE: usize = 256 * 1024;

/// Lower clamp for the resolved proxy buffer size (a tiny buffer would throttle
/// throughput and is almost never intended).
const MIN_PROXY_BUFFER_SIZE: usize = 4 * 1024;

/// Upper clamp for the resolved proxy buffer size. Bounds the worst-case memory
/// an operator can request per proxied direction.
const MAX_PROXY_BUFFER_SIZE: usize = 16 * 1024 * 1024;

/// Per-direction buffer size used when proxying data between two streams.
///
/// Honors the `BORE_PROXY_BUFFER_SIZE` environment variable (raw bytes or a
/// `KB`/`MB`/`GB`/`KiB`/`MiB`/`GiB` suffix), clamped to
/// `[4 KiB, 16 MiB]`; defaults to [`DEFAULT_PROXY_BUFFER_SIZE`] when unset or
/// unparseable. Resolved once and cached for the process lifetime.
///
/// Set it on the **server** to size the relay-side copy buffers (public tunnel,
/// secret relay, and vhost), and on a **client/provider** process (`bore local`,
/// `bore proxy`, `bore vhost`) to size that side's local splice. A larger buffer
/// trades memory for fewer wakeups on high-throughput, high-latency links.
pub fn proxy_buffer_size() -> usize {
    static SIZE: OnceLock<usize> = OnceLock::new();
    *SIZE.get_or_init(|| match std::env::var("BORE_PROXY_BUFFER_SIZE") {
        Ok(raw) => match parse_size_bytes(&raw) {
            Some(bytes) => {
                let resolved = (bytes as usize).clamp(MIN_PROXY_BUFFER_SIZE, MAX_PROXY_BUFFER_SIZE);
                trace!(
                    requested = bytes,
                    resolved,
                    "proxy buffer size set via BORE_PROXY_BUFFER_SIZE"
                );
                resolved
            }
            None => {
                trace!(
                    value = %raw,
                    "ignoring unparseable BORE_PROXY_BUFFER_SIZE; using default"
                );
                DEFAULT_PROXY_BUFFER_SIZE
            }
        },
        Err(_) => DEFAULT_PROXY_BUFFER_SIZE,
    })
}

/// Parse a byte size with an optional unit suffix (`B`/`KB`/`MB`/`GB` decimal,
/// `KiB`/`MiB`/`GiB` binary). Returns `None` for empty, non-numeric, or
/// overflowing input. Shared shape with the server's `--udp-*` size parsing.
pub fn parse_size_bytes(value: &str) -> Option<u64> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }
    let split_at = trimmed
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(trimmed.len());
    let (number, suffix) = trimmed.split_at(split_at);
    let bytes: u64 = number.parse().ok()?;
    let multiplier = match suffix.trim().to_ascii_lowercase().as_str() {
        "" | "b" => 1,
        "k" | "kb" => 1_000,
        "m" | "mb" => 1_000_000,
        "g" | "gb" => 1_000_000_000,
        "ki" | "kib" => 1024,
        "mi" | "mib" => 1024 * 1024,
        "gi" | "gib" => 1024 * 1024 * 1024,
        _ => return None,
    };
    bytes.checked_mul(multiplier)
}

/// Timeout for network connections and initial protocol messages.
pub const NETWORK_TIMEOUT: Duration = Duration::from_secs(3);

/// Bound on a server-side TLS handshake (control port and vhost HTTPS).
///
/// Unbounded, a peer that connects and never finishes the handshake holds a
/// task, a descriptor and (on the vhost listener) a `--max-conns` permit for
/// ever. Looser than [`NETWORK_TIMEOUT`] because a handshake is several round
/// trips on what may be a slow mobile link.
pub const TLS_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// Time a peer has to read a whole response the server itself produces (admin
/// page, web-transfer assets). Unbounded, a peer that sends a request and never
/// reads the answer holds a task and a descriptor for ever. The largest asset is
/// a few hundred KiB, so this only cuts off links below ~5 KB/s.
pub(crate) const RESPONSE_WRITE_TIMEOUT: Duration = Duration::from_secs(60);

/// Default timeout (seconds) before re-checking the preferred UDP port after
/// detecting it was remapped by NAT. During this window the socket binds on an
/// ephemeral port so the NAT entry for the preferred port expires naturally.
pub const NAT_UDP_RELEASE_TIMEOUT: u64 = 600;

/// Default per-stream QUIC receive window for the direct UDP path.
pub const DIRECT_QUIC_STREAM_RECEIVE_WINDOW: u32 = 16 * 1024 * 1024;

/// Default total QUIC receive window for one direct UDP connection.
///
/// CRITICAL for the multiplexed `local`/`vhost --udp` paths: a single direct
/// connection (the `--carriers 1` default) carries EVERY proxied connection as
/// its own QUIC bidi stream. The receiver only returns connection-level
/// flow-control credit as it DRAINS each stream into its public socket, so a
/// slow/paused public reader (a browser pausing some assets while it parses
/// blocking CSS/JS) lets quinn buffer up to one full `STREAM_RECEIVE_WINDOW`
/// (16 MiB) of unread data per stalled stream AGAINST this shared window. Once
/// `CONNECTION_RECEIVE_WINDOW / STREAM_RECEIVE_WINDOW` streams stall, the whole
/// connection runs out of credit and EVERY other stream on it starves —
/// requests hang "pending" until a stalled reader drains. At 64 MiB only ~4
/// stalled streams triggered this (the carriers=1 stall reproduced by
/// `scripts/vhost_udp_concurrency_repro.sh`). 256 MiB tolerates ~16 — the same
/// headroom four 64 MiB carriers gave, now in the single-connection default.
/// It is a CEILING (quinn only buffers what actually arrives unread), not a
/// reservation, so a healthy tunnel that keeps draining costs ~0. Tunable via
/// the direct-path tuning flags for hosts that need a tighter memory bound.
pub const DIRECT_QUIC_CONNECTION_RECEIVE_WINDOW: u32 = 256 * 1024 * 1024;

/// Default upper bound on bytes sent but not yet acknowledged on the direct
/// UDP path. Kept at parity with the connection receive window so the sender's
/// own connection-level send budget never becomes the bottleneck before the
/// peer's advertised receive window does.
pub const DIRECT_QUIC_SEND_WINDOW: u64 = 256 * 1024 * 1024;

/// Default UDP socket receive buffer requested for each direct-path socket.
pub const DIRECT_UDP_SOCKET_RECV_BUFFER: usize = 16 * 1024 * 1024;

/// Default UDP socket send buffer requested for each direct-path socket.
pub const DIRECT_UDP_SOCKET_SEND_BUFFER: usize = 16 * 1024 * 1024;

/// Default cap on the number of concurrent native QUIC streams on a direct
/// connection.
pub const MAX_DIRECT_STREAMS: u32 = 4096;

/// Renders a byte count the way the `--udp-*-window` flags accept it, so the
/// admin config view can be DERIVED from the constants in force instead of
/// restating them as literals — which drifted twice (F-6: the view reported a
/// 1:1 connection/stream ratio on a default server, a configuration that would
/// violate the direct-window invariant if it were true).
///
/// Exact IEC multiples only; anything else falls back to raw bytes, because a
/// rounded string fed back to `--udp-connection-receive-window` would silently
/// change the value.
pub fn format_iec_size(bytes: u64) -> String {
    const GIB: u64 = 1024 * 1024 * 1024;
    const MIB: u64 = 1024 * 1024;
    const KIB: u64 = 1024;
    for (unit, suffix) in [(GIB, "GiB"), (MIB, "MiB"), (KIB, "KiB")] {
        if bytes >= unit && bytes.is_multiple_of(unit) {
            return format!("{}{suffix}", bytes / unit);
        }
    }
    bytes.to_string()
}

/// Idle time before the first TCP keepalive probe, and the interval between
/// probes. Kept well under common NAT/firewall idle timeouts so that long but
/// quiet transfers (e.g. a slow `tar | rclone rcat`) keep their middlebox
/// mappings alive and dead peers are detected — bore itself never times out an
/// established data stream.
const TCP_KEEPALIVE_TIME: Duration = Duration::from_secs(15);
const TCP_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(15);

/// Apply the standard socket options to a proxied or control TCP stream:
/// `TCP_NODELAY` (latency) and `SO_KEEPALIVE` with a short interval (stability).
///
/// Best-effort: failures to set an option are ignored rather than dropping the
/// connection.
pub fn tune_tcp(stream: &TcpStream) {
    let _ = stream.set_nodelay(true);
    let keepalive = TcpKeepalive::new()
        .with_time(TCP_KEEPALIVE_TIME)
        .with_interval(TCP_KEEPALIVE_INTERVAL);
    let _ = SockRef::from(stream).set_tcp_keepalive(&keepalive);
}

/// Maximum length (in characters) of a user-supplied `--notes` string. Kept well
/// within [`MAX_FRAME_LENGTH`] so the control-channel frame carrying it (alongside
/// the tunnel id / options) never exceeds the codec's limit.
pub const MAX_NOTES_LEN: usize = 256;

/// Per-tunnel HTTPS behavior requested by the client. `None` (an `Option<HttpsPolicy>`)
/// means "inherit the server default".
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
#[clap(rename_all = "lowercase")]
pub enum HttpsPolicy {
    /// No TLS termination, no redirect; plain HTTP/raw only.
    Off,
    /// Terminate TLS; serve both HTTP and HTTPS; no redirect.
    On,
    /// Terminate TLS and 308-redirect plain HTTP to HTTPS.
    Redirect,
}

/// Resolve a requested per-tunnel HTTPS policy against server capability into
/// the effective `(https, force_https)` edge flags.
///
/// `capable` = the server can terminate TLS for this tunnel family
/// (public: `self.tls.is_some()`; vhost: cert present and mode serves https).
/// Returns `(https, force_https, downgraded)` where `downgraded` is true when
/// the client asked for TLS (`On`/`Redirect`) but the server is not capable,
/// so the caller must warn and fall back to plain HTTP.
pub fn resolve_https_policy(policy: HttpsPolicy, capable: bool) -> (bool, bool, bool) {
    match policy {
        HttpsPolicy::Off => (false, false, false),
        HttpsPolicy::On if capable => (true, false, false),
        HttpsPolicy::On => (false, false, true),
        HttpsPolicy::Redirect if capable => (true, true, false),
        HttpsPolicy::Redirect => (false, false, true),
    }
}

/// This build's version as a client puts it on the wire
/// (`client_version` of [`TunnelOptions`] and of every registering
/// [`ClientMessage`]): [`crate::FULL_VERSION`], cut to
/// [`crate::admin::CLIENT_VERSION_MAX_LEN`] characters. The cut is what keeps
/// the worst-case registration frame independent of the branch name embedded
/// at build time — it only ever bites a build from a very long branch, and
/// the server would truncate the value to the same length anyway.
pub fn client_version_for_wire() -> String {
    crate::FULL_VERSION
        .chars()
        .take(crate::admin::CLIENT_VERSION_MAX_LEN)
        .collect()
}

/// Per-tunnel options requested by the client for a public-port tunnel.
///
/// No longer `Copy`: it now carries owned `String`s (basic-auth credentials and a
/// free-form note), so the server clones it per proxied connection.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TunnelOptions {
    /// Terminate TLS on the tunnel port (the server must have a certificate).
    pub https: bool,
    /// Redirect plain HTTP requests on the tunnel port to `https://`.
    pub force_https: bool,
    /// Optional HTTP Basic auth credentials (`"user:pass"`) the **server** enforces
    /// on the public tunnel port: HTTP requests without valid credentials get a
    /// `401`. Non-HTTP connections are forwarded unprotected. `None` = no auth.
    pub basic_auth: Option<String>,
    /// Optional free-form note shown on the admin status page (no behavior).
    pub notes: Option<String>,
    /// Number of parallel TCP carrier connections the client wants for this
    /// tunnel's data path. `0`/`1` mean the single-connection default (current
    /// behavior). `>1` requests a carrier pool: the server replies with a
    /// [`ServerMessage::CarrierToken`] and the client opens extra connections that
    /// join the pool, spreading proxied connections across several TCP streams to
    /// avoid yamux's single-connection head-of-line blocking. `#[serde(default)]`
    /// keeps the wire format backward-compatible (a missing field reads as `0`).
    #[serde(default)]
    pub carriers: u16,
    /// Whether the client wants the QUIC direct data path for this public tunnel.
    /// `#[serde(default)]` keeps the wire format backward-compatible.
    #[serde(default)]
    pub udp: bool,
    /// Whether the client runs with `--auto-reconnect` (a client-side reconnect
    /// loop). Sent purely so the admin status page can show it; the server takes
    /// no action on it. `#[serde(default)]` keeps the wire format
    /// backward-compatible (an old client omits it ⇒ reads as `false`).
    #[serde(default)]
    pub auto_reconnect: bool,
    /// Whether the client wants access logging with real caller IP forwarding.
    /// `#[serde(default)]` keeps the wire format backward-compatible.
    #[serde(default)]
    pub webserver_log: bool,
    /// The client's `--max-conns` cap on concurrent proxied connections. The
    /// server applies it to a public tunnel's port (never above its own);
    /// `0` = undeclared, no tunnel cap. `#[serde(default)]` keeps the wire
    /// format backward-compatible.
    #[serde(default)]
    pub max_conns: usize,
    /// The client's local service host (`-l/--local-host`). Display-only.
    #[serde(default)]
    pub local_host: Option<String>,
    /// The client's local service port. `0` = unknown. Display-only.
    #[serde(default)]
    pub local_port: u16,
    /// Per-tunnel HTTPS policy. `None` = inherit the server default (byte-identical
    /// to the pre-policy behavior). `#[serde(default)]` keeps the wire backward-compatible.
    #[serde(default)]
    pub https_policy: Option<HttpsPolicy>,
    /// Whether this client sends periodic [`ClientMessage::Heartbeat`] frames on
    /// the public tunnel's control substream.
    ///
    /// This is the compat gate for the public control-liveness reaper, exactly as
    /// `HelloVhost::ctrl_heartbeat` is for vhost (DEC-VE2): the server applies a
    /// receive deadline ONLY to a client that declared it. `#[serde(default)]`
    /// means an old client reads as `false` and is therefore NEVER reaped —
    /// reaping a client that cannot heartbeat would kill a healthy idle tunnel
    /// every deadline. Never set this without also setting
    /// `Client::sends_ctrl_heartbeat`.
    #[serde(default)]
    pub ctrl_heartbeat: bool,
    /// The client's control heartbeat interval in milliseconds (plan 005, D3).
    /// `0` = undeclared: never transport-reaped. See
    /// `ClientMessage::HelloVhost::ctrl_heartbeat_ms`.
    #[serde(default)]
    pub ctrl_heartbeat_ms: u32,
    /// The client's build, as `bore --version` prints it
    /// ([`crate::FULL_VERSION`]). Display-only: the server shows it in the
    /// admin UI ("Client Version") and never acts on it. `#[serde(default)]`
    /// keeps the wire backward-compatible in both directions: a client that
    /// predates the field reads as empty, i.e. "not reported".
    #[serde(default)]
    pub client_version: String,
    /// The public port this client held before reconnecting, asked for again
    /// when it requests port `0` (plan 005, D7), so a reconnect after an outage
    /// gets the same address back when it is still free. `None` = no
    /// preference. Ignored for an explicit port or one outside the server's
    /// range; a port that is taken falls back to a random one.
    #[serde(default)]
    pub preferred_port: Option<u16>,
}

/// Options negotiated by two `bore test-udp` peers once the server pairs them.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct UdpTestOptions {
    /// Whether to run throughput tests in addition to the latency checks.
    pub bandwidth: bool,
    /// Bytes sent per direction and per path when [`UdpTestOptions::bandwidth`] is enabled.
    pub transfer_quota: u64,
    /// Skip the TCP relay benchmark and only run the direct UDP path.
    #[serde(default, skip_serializing_if = "is_false")]
    pub udp_only: bool,
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// Role assigned by the server to a paired `bore test-udp` peer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum UdpTestRole {
    /// Wait for the peer's direct QUIC connection.
    Listener,
    /// Dial the peer's direct QUIC listener.
    Dialer,
}

/// Compact NAT/candidate summary exchanged between paired `bore test-udp` peers.
///
/// The local command prints the detailed STUN verdict directly; this summary is
/// intentionally small enough to fit comfortably inside the bounded control frame.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UdpTestPeerSummary {
    /// NAT class derived from this peer's public STUN probes.
    pub nat_class: String,
    /// Local UDP socket used by the peer for the direct-path test.
    pub local_udp: String,
    /// Primary local IP, if one could be discovered.
    pub primary_local_ip: Option<String>,
    /// Public reflexive mappings reported by public STUN servers.
    pub reflexive: Vec<String>,
    /// Classified roles of the candidate list, in the same order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub candidate_kinds: Vec<UdpCandidateKind>,
    /// STUN host:port selected by this peer, if a STUN probe succeeded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selected_stun: Option<String>,
    /// Whether the bore server's own STUN responder answered this peer.
    pub bore_stun: Option<bool>,
    /// Number of candidate addresses offered for hole punching.
    pub candidate_count: usize,
    /// Whether the first reflexive mapping preserved the local UDP port.
    pub port_preserved: Option<bool>,
    /// Measured NAT FILTERING behaviour: `"adf-or-eif"`, `"apdf"` or
    /// `"unknown"` (plan Fase 6).
    ///
    /// Additive and a STRING on purpose. It is a string because this axis is
    /// expected to gain finer readings (a two-IP probe separates EIF from ADF)
    /// and a new variant of a serde enum is a hard decode error for an older
    /// peer, while an unrecognised string is just a label it does not act on.
    /// It is additive because the whole point of the field is that a peer
    /// which cannot measure it must report nothing rather than a default that
    /// reads as a measurement — `#[serde(default)]` gives `None`, and `None`
    /// means "not measured", never "unrestricted".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filtering: Option<String>,
    /// Whether this peer runs the AUTHENTICATED connectivity-check round
    /// (Fase 2) on its direct attempt, rather than the legacy blind punch.
    ///
    /// This flag IS the compatibility gate, and it is read off the OTHER
    /// peer's summary: `bore test-udp` must reproduce what the real tunnel
    /// paths do, and the real paths gate the round on `UdpPunchV2`'s check
    /// generation — a capability the peer asserts. The diagnostic has no
    /// equivalent rider, so the capability travels here. `#[serde(default)]`
    /// gives `false` for every peer built before this field existed, and
    /// `false` keeps BOTH sides on the byte-identical blind path: a round is
    /// only useful if the other end answers it, and a peer that cannot answer
    /// is indistinguishable from a network that ate the frames — which is
    /// precisely the false negative this diagnostic exists to avoid
    /// producing.
    #[serde(default)]
    pub checks: bool,
}

/// Role assigned to a paired-UDP candidate address.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum UdpCandidateKind {
    /// STUN-discovered reflexive address.
    Reflexive,
    /// Router-mapped candidate (UPnP-IGD or equivalent).
    RouterMapped,
    /// Predicted port near the reflexive one for symmetric NATs.
    Predicted,
    /// Primary local address for same-LAN peers.
    Local,
}

impl UdpCandidateKind {
    /// Stable lowercase label used in logs and reports.
    pub fn as_str(self) -> &'static str {
        match self {
            UdpCandidateKind::Reflexive => "reflexive",
            UdpCandidateKind::RouterMapped => "router-mapped",
            UdpCandidateKind::Predicted => "predicted",
            UdpCandidateKind::Local => "local",
        }
    }
}

/// Adaptive-plan mode negotiated for a paired `bore test-udp` session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum UdpAdaptiveMode {
    /// Try the direct path first and keep the relay as fallback.
    DirectFirst,
    /// Try the direct path with a small retry budget.
    DirectWithRetry,
    /// Prefer the relay first, but still retain the direct candidates.
    RelayFirst,
    /// Skip the direct path and use the relay only.
    RelayOnly,
}

impl UdpAdaptiveMode {
    /// Stable lowercase label used in logs and reports.
    pub fn as_str(self) -> &'static str {
        match self {
            UdpAdaptiveMode::DirectFirst => "direct-first",
            UdpAdaptiveMode::DirectWithRetry => "direct-with-retry",
            UdpAdaptiveMode::RelayFirst => "relay-first",
            UdpAdaptiveMode::RelayOnly => "relay-only",
        }
    }
}

/// Candidate kinds carried by the adaptive plan ordering.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum UdpAdaptiveCandidateKind {
    /// STUN-discovered reflexive address.
    Reflexive,
    /// Primary local address for same-LAN peers.
    Local,
    /// Router-mapped candidate (UPnP-IGD or equivalent).
    RouterMapped,
    /// Predicted port near the reflexive one for symmetric NATs.
    Predicted,
    /// Relay fallback if the direct path should be skipped or exhausted.
    RelayFallback,
}

impl UdpAdaptiveCandidateKind {
    /// Stable lowercase label used in logs and reports.
    pub fn as_str(self) -> &'static str {
        match self {
            UdpAdaptiveCandidateKind::Reflexive => "reflexive",
            UdpAdaptiveCandidateKind::Local => "local",
            UdpAdaptiveCandidateKind::RouterMapped => "router-mapped",
            UdpAdaptiveCandidateKind::Predicted => "predicted",
            UdpAdaptiveCandidateKind::RelayFallback => "relay",
        }
    }
}

/// Compact adaptive plan for a paired `bore test-udp` session.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UdpAdaptivePlan {
    /// Overall strategy chosen for the pair.
    pub mode: UdpAdaptiveMode,
    /// Candidate kinds, in the order the direct path should consider them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub candidate_order: Vec<UdpAdaptiveCandidateKind>,
    /// Number of direct-path attempts before falling back.
    pub retry_budget: u8,
    /// Preferred read timeout for the direct-path handshake, in milliseconds.
    pub read_timeout_ms: u64,
    /// Delay before retrying a failed direct-path attempt, in milliseconds.
    pub send_delay_ms: u64,
    /// Stable machine code for WHY this mode was chosen (Fase 6).
    ///
    /// The server has always logged the reason; the CLIENT could only see the
    /// mode, so an operator on the machine that actually fell back to the
    /// relay had "relay-first" and no way to learn what to change. The codes
    /// are the ones in `docs/nat/NAT_TRAVERSAL.md` §17/§19 and each maps to a
    /// concrete remedy, which is the whole point of carrying it.
    ///
    /// Additive `Option<String>` field: an old peer ignores it, and a peer
    /// that receives a code it does not recognise prints it verbatim rather
    /// than failing — a new code must never be a control-loop error (the rule
    /// that forbids new ENUM variants on this wire).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason_code: Option<String>,
    /// Fase 7 role for the birthday-paradox escape (`"easy"` / `"hard"`).
    ///
    /// Set by the broker — the only party that sees BOTH profiles — and only
    /// for the one cell the measured §6 matrix says an ordinary check round
    /// cannot win: exactly one symmetric side, the other one filtering per
    /// address+port (`reason_code == "peer-port-restricted"`). The two riders
    /// of the same pair therefore carry COMPLEMENTARY values, which is what
    /// lets each side pick its half of the escape with no extra round trip
    /// and no knowledge of the peer's profile.
    ///
    /// `None` — the default, and the only thing a pre-Fase-7 server ever
    /// sends — means "no escape", and an unrecognised string means the same:
    /// a `String` rather than an enum for exactly the reason `reason_code` is
    /// one (an unknown enum variant is a hard decode error on this wire).
    ///
    /// Gated on BOTH peers advertising [`UDP_CAP_SPRAY_V1`]: one side spraying
    /// alone cannot win and would only spend its fallback budget.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spray_role: Option<String>,
}

impl UdpAdaptivePlan {
    /// Compact human-readable summary used in the paired diagnostic.
    pub fn summary(&self) -> String {
        let order = self
            .candidate_order
            .iter()
            .map(|kind| kind.as_str())
            .collect::<Vec<_>>()
            .join(" -> ");
        // Deliberately WITHOUT the reason code: `NatPlan::summary` and this
        // one are pinned equal by `plan_to_wire_preserves_mode_and_order`, and
        // the server side already has its own `summary_with_reason` for logs.
        // The reason reaches a human through the diagnostic's own line and
        // through the client's remedy warning, neither of which needs the
        // two summaries to diverge.
        format!(
            "{} (retry {}, read {}ms, delay {}ms, order {})",
            self.mode.as_str(),
            self.retry_budget,
            self.read_timeout_ms,
            self.send_delay_ms,
            order
        )
    }
}

/// Capability label a peer advertises in [`UdpCandidateOffer::capabilities`]
/// when it understands the typed candidate model v2 (plan Fase 1). V2
/// semantics only ever activate when BOTH peers advertise it; absent ⇒ the
/// legacy `candidates: Vec<SocketAddr>` path is authoritative.
pub const UDP_CAP_CANDIDATE_V2: &str = "cand-v2";

/// Capability label for authenticated connectivity checks (plan Fase 2):
/// HMAC request/response probes that validate a candidate pair and learn
/// peer-reflexive sources BEFORE QUIC. Only active when BOTH peers advertise
/// it; a legacy peer keeps the blind punch + dial-all path byte-identical.
pub const UDP_CAP_CHECK_V1: &str = "check-v1";

/// Capability label for the Fase 7 birthday-paradox escape: the sprayed
/// escape round that runs after a dry check round when exactly one side is
/// symmetric and the other filters per address+port. Only active when BOTH
/// peers advertise it — the escape is a RENDEZVOUS (one side sprays
/// destination ports, the other opens sockets to buy tickets in the same
/// draw), so a peer that sprays alone cannot win and would spend its whole
/// fallback budget proving it.
pub const UDP_CAP_SPRAY_V1: &str = "spray-v1";

/// Observed NAT *mapping* behaviour in RFC 4787 terms, self-reported in a
/// structured enum so the server-side policy never parses text labels (plan
/// Fase 3). Derived live from two independent STUN observations on the same
/// socket: identical mapped addresses ⇒ endpoint-independent, different ⇒
/// symmetric.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum UdpNatMapping {
    /// Fewer than two observations — never treated as hostile by the policy.
    #[default]
    Unknown,
    /// Endpoint-independent mapping: same external `ip:port` toward any peer.
    Eim,
    /// Address/port-dependent mapping (symmetric NAT): fresh mapping per
    /// destination, so the STUN-observed port is not the port the peer sees.
    Symmetric,
}

impl UdpNatMapping {
    /// Stable lowercase label used in logs and reports.
    pub fn as_str(self) -> &'static str {
        match self {
            UdpNatMapping::Unknown => "unknown",
            UdpNatMapping::Eim => "eim",
            UdpNatMapping::Symmetric => "symmetric",
        }
    }
}

/// Observed NAT *filtering* behaviour (RFC 4787). A live gather cannot observe
/// filtering without a two-IP STUN server (plan Fase 6), so this is always
/// `Unknown` today — carried on the wire so the policy and frames need no
/// change when Fase 6 lands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum UdpNatFiltering {
    /// Not observed (the only value produced today).
    #[default]
    Unknown,
    /// Endpoint-independent filtering (full cone).
    Eif,
    /// Address- or port-dependent filtering.
    AddressDependent,
}

impl UdpNatFiltering {
    /// Stable lowercase label used in logs and reports.
    pub fn as_str(self) -> &'static str {
        match self {
            UdpNatFiltering::Unknown => "unknown",
            UdpNatFiltering::Eif => "eif",
            UdpNatFiltering::AddressDependent => "address-dependent",
        }
    }
}

/// Structured NAT self-profile attached to a candidate offer (plan Fase 3).
///
/// The server computes an adaptive plan ONLY when BOTH peers attach one;
/// absence keeps the legacy behaviour (a missing profile must NEVER be read
/// as "relay only"). All fields are additive serde defaults so legacy frames
/// stay byte-identical.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct UdpNatProfile {
    /// Observed mapping behaviour.
    #[serde(default)]
    pub mapping: UdpNatMapping,
    /// Observed filtering behaviour (always `Unknown` until Fase 6).
    #[serde(default)]
    pub filtering: UdpNatFiltering,
    /// Whether the NAT preserved the local UDP port in the mapping.
    #[serde(default)]
    pub port_preserved: Option<bool>,
    /// Independent STUN observations backing `mapping` — the policy's
    /// confidence signal (`< 2` ⇒ mapping is at best a guess).
    #[serde(default)]
    pub observations: u8,
    /// The FILTERING probe's own reading (plan Fase 6), or `None` when the
    /// question could not be asked.
    ///
    /// It sits BESIDE `filtering` rather than replacing it because the two
    /// answer different questions and an old peer can only understand the
    /// first. `filtering` is the coarse legacy enum and is only ever set to
    /// `AddressDependent` — its documented meaning, "address- OR
    /// port-dependent" — when the probe was blocked; a probe that got through
    /// proves the filter is EIF *or* ADF and a single-homed STUN server
    /// cannot say which, so the legacy field stays `Unknown` rather than
    /// claiming a full cone. This field carries the distinction the legacy
    /// enum cannot express, for peers that understand it.
    ///
    /// A NEW field carrying a NEW enum is wire-safe in one direction only:
    /// an older peer skips a field it does not know, but it would HARD-FAIL on
    /// an unknown VARIANT of a field it does know. That is why this enum has
    /// exactly the two states a single-IP probe can produce and why "could not
    /// measure" is `None` rather than a third variant. A finer reading (a
    /// two-IP probe separating EIF from ADF) must therefore NOT add a variant
    /// here: it needs its own additive field, or a capability gate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filtering_probe: Option<UdpFilterProbe>,
}

/// What a single-IP RFC 5780 filtering probe can conclude (plan Fase 6).
///
/// Deliberately two-valued: see the wire note on
/// [`UdpNatProfile::filtering_probe`]. "Not measured" is the `Option`'s
/// `None`, never a variant — an absent measurement and a restrictive filter
/// look identical from a client socket and mean opposite things, so they must
/// not share a representation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum UdpFilterProbe {
    /// A datagram from an address+port this host never wrote to got through:
    /// the filter keys on the ADDRESS at most (ADF), or not at all (EIF).
    /// Both reach a symmetric peer, which is the distinction that decides
    /// whether a direct path exists.
    AddressDependentOrOpen,
    /// The probe was dropped: the filter keys on address AND port (APDF) —
    /// the typical home router.
    AddressAndPortDependent,
}

impl UdpFilterProbe {
    /// Stable lowercase label used in logs, reports and the diagnostic.
    pub fn as_str(self) -> &'static str {
        match self {
            UdpFilterProbe::AddressDependentOrOpen => "adf-or-eif",
            UdpFilterProbe::AddressAndPortDependent => "apdf",
        }
    }
}

impl UdpNatProfile {
    /// Compact log label: `mapping/filtering/port_preserved (N obs)`.
    pub fn summary(&self) -> String {
        format!(
            "{}/{} port_preserved={} ({} obs)",
            self.mapping.as_str(),
            self.filtering_probe
                .map(UdpFilterProbe::as_str)
                .unwrap_or(self.filtering.as_str()),
            match self.port_preserved {
                Some(true) => "yes",
                Some(false) => "no",
                None => "unknown",
            },
            self.observations
        )
    }
}

/// One typed hole-punch candidate (candidate model v2, plan Fase 1).
///
/// Carried ALONGSIDE the legacy plain-address list — same addresses, extra
/// metadata — so an old peer keeps working off `candidates` unchanged.
/// Observe-only in Fase 1 (logged, not yet steering connects).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct UdpTypedCandidate {
    /// The candidate address (also present in the legacy list).
    pub addr: SocketAddr,
    /// How this candidate was obtained.
    pub kind: UdpCandidateKind,
    /// Relative preference, higher = try earlier (advisory until Fase 3).
    #[serde(default)]
    pub priority: u32,
}

/// V2 traversal metadata rider on [`ServerMessage::UdpPunch`] (plan Fase 1).
///
/// `None` for old peers and for paths that have not adopted v2 yet (VPN
/// adopts in Fase 3); everything here is observe-only in Fase 1. A missing
/// or partial rider must NEVER be interpreted as `RelayOnly` — absence of
/// metadata means "use the legacy behaviour".
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UdpPunchV2 {
    /// Traversal round generation the peer candidates belong to.
    #[serde(default)]
    pub generation: u32,
    /// The peer's typed candidates (same addresses as the legacy `peer` list).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub peer_typed: Vec<UdpTypedCandidate>,
    /// The peer's advertised traversal capabilities.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub peer_capabilities: Vec<String>,
    /// Server-computed traversal plan (Fase 3; always `None` before that).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<UdpAdaptivePlan>,
}

impl UdpPunchV2 {
    /// `Some(generation)` when the peer advertised authenticated connectivity
    /// checks ([`UDP_CAP_CHECK_V1`]) — the gate for the Fase 2 check round.
    pub fn check_generation(&self) -> Option<u32> {
        self.peer_capabilities
            .iter()
            .any(|c| c == UDP_CAP_CHECK_V1)
            .then_some(self.generation)
    }

    /// Build the punch rider from a peer's offer. `None` when the offer
    /// carried no v2 metadata (legacy peer) so the relayed wire frame stays
    /// byte-identical for legacy pairs. The adaptive `plan` starts `None`;
    /// the broker attaches one when both peers reported a structured profile
    /// (plan Fase 3). Shared by the secret broker and the VPN server so the
    /// two rider builders can never drift.
    pub fn from_offer(offer: &UdpCandidateOffer) -> Option<Self> {
        if offer.typed_candidates.is_empty()
            && offer.capabilities.is_empty()
            && offer.generation == 0
            && offer.profile.is_none()
        {
            return None;
        }
        Some(Self {
            generation: offer.generation,
            peer_typed: offer.typed_candidates.clone(),
            peer_capabilities: offer.capabilities.clone(),
            plan: None,
        })
    }
}

/// UDP candidate offer with optional metadata about the STUN server that
/// produced the primary reflexive candidate. The metadata is advisory: the wire
/// path still brokers plain candidate addresses, and peers fall back to the
/// normal STUN chain if the hinted server is unreachable from their network.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UdpCandidateOffer {
    /// Candidate addresses this peer can be punched at.
    pub candidates: Vec<SocketAddr>,
    /// STUN host:port selected by this peer, if a STUN probe succeeded.
    #[serde(default)]
    pub selected_stun: Option<String>,
    /// Hub mode: which peer this offer is for; 0 in 1:1.
    #[serde(default)]
    pub peer_id: u32,
    /// Candidate model v2 (plan Fase 1): typed candidates, same addresses as
    /// `candidates`. Old peers ignore it; new peers still read the legacy
    /// list as the source of truth until both sides advertise
    /// [`UDP_CAP_CANDIDATE_V2`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub typed_candidates: Vec<UdpTypedCandidate>,
    /// Traversal round generation these candidates belong to (0 = first).
    #[serde(default)]
    pub generation: u32,
    /// Traversal capabilities this peer understands (e.g. `cand-v2`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub capabilities: Vec<String>,
    /// Compact self-reported NAT profile hint (observe-only; a server MUST
    /// NOT derive `RelayOnly` from a missing hint).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile_hint: Option<String>,
    /// Structured NAT self-profile (plan Fase 3). The server computes an
    /// adaptive plan only when BOTH peers attach one; `None` keeps the
    /// legacy/Fase-2 behaviour and the legacy wire frame byte-identical.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<UdpNatProfile>,
}

/// Bandwidth-oriented tuning for the direct UDP path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct UdpDirectTuning {
    /// Per-stream QUIC receive window.
    pub stream_receive_window: u32,
    /// Total QUIC receive window for one direct connection.
    pub connection_receive_window: u32,
    /// Bytes sent but not yet acknowledged before the sender blocks.
    pub send_window: u64,
    /// Requested UDP receive buffer.
    pub udp_socket_recv_buffer: usize,
    /// Requested UDP send buffer.
    pub udp_socket_send_buffer: usize,
    /// Max concurrent QUIC bidi streams on the direct connection.
    pub max_direct_streams: u32,
}

/// The connection-to-stream receive-window ratio the direct path depends on.
///
/// `CLAUDE.md` records why it is load-bearing rather than arbitrary: the ratio
/// is how many *stalled* streams a connection tolerates before they starve
/// every other stream on it. At 64/16 MiB (4:1) a browser pausing four assets
/// hung the whole tunnel; 256/16 MiB (16:1) tolerates about sixteen. Any
/// derived profile must preserve it — shrinking the connection window toward
/// the stream window reintroduces the stall, and raising the stream window to
/// meet it regresses single-stream throughput.
pub const DIRECT_WINDOW_RATIO: u32 = 16;

/// Smallest per-stream receive window a derived profile will produce. Below
/// roughly this size a single high-BDP stream cannot keep the pipe full, so a
/// budget too small to reach it is reported rather than silently honoured.
pub const MIN_DIRECT_STREAM_RECEIVE_WINDOW: u32 = 1024 * 1024;

/// Total physical memory on this host, when it can be read cheaply.
///
/// Used only to decide whether to warn an operator that the direct path's
/// worst case does not fit the machine. Best effort by design: an unknown value
/// means no warning, never a guess and never a clamp.
pub fn host_total_memory() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        let meminfo = std::fs::read_to_string("/proc/meminfo").ok()?;
        for line in meminfo.lines() {
            if let Some(rest) = line.strip_prefix("MemTotal:") {
                let kib: u64 = rest.split_whitespace().next()?.parse().ok()?;
                return Some(kib * 1024);
            }
        }
        None
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

/// A direct-path memory profile derived from an operator's budget.
///
/// The budget is the **worst-case receive memory the whole server may commit to
/// the direct UDP path**. It is a ceiling, not a reservation: a healthy tunnel
/// buffers approximately nothing, and the windows only fill when a public
/// reader stops draining — which is exactly what a browser pausing assets or a
/// mobile client on a bad link does. F-13 measured one `--udp` tunnel with 32
/// slow readers holding 536.8 MiB on a 903 MiB host, which timed out unrelated
/// requests and made another tunnel reconnect.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UdpBudgetPlan {
    /// Windows to run with, preserving [`DIRECT_WINDOW_RATIO`].
    pub tuning: UdpDirectTuning,
    /// How many direct QUIC connections may be admitted server-wide. Further
    /// connections fall back to the warm TCP relay.
    pub direct_slots: usize,
    /// Set when the budget could not be honoured as asked. Never a silent
    /// clamp — the project's convention is to warn with concrete remediation.
    pub shortfall: Option<UdpBudgetShortfall>,
    /// True when `budget / max_carriers` fell BELOW the floor, so the clamp —
    /// not the operator's budget — chose the window.
    ///
    /// This is a throughput fact, not a memory fact, which is why it is
    /// reported separately from [`UdpBudgetShortfall`]: that enum is about how
    /// many carriers fit, and an operator who reads "32 of 1024 carriers" does
    /// not learn that a SINGLE direct stream is now capped at
    /// `stream_receive_window / RTT`. The divisor is the operator's absolute
    /// ceiling on carriers, which no ordinary tunnel uses, so a ceiling set
    /// generously for concurrency silently buys that concurrency out of
    /// single-stream bandwidth.
    ///
    /// The flag is the SHARPEST case, not the whole of it: the shipped
    /// `--max-carriers` is 16, where a 512 MiB budget yields a 2 MiB stream
    /// window — off the floor and still an eighth of the tested default. The
    /// advisory in `main.rs` therefore fires on "below the default", and uses
    /// this flag only to name the cause.
    ///
    /// MEASURED on staging 2026-09-12 with `--max-carriers 1024` and
    /// `--udp-memory-budget 512MB`, i.e. `budget / carriers` = 512 KiB, well
    /// under the floor: `/admin/api/v1/config` published `stream 1 MiB`, and a
    /// paired `bore test-udp` at 19.13 ms RTT benchmarked a single direct
    /// stream at 376.79 Mbit/s against the `1 MiB / 19.13 ms` = 438 Mbit/s
    /// bound — 86 % of it, the remainder being the turnaround the sender
    /// spends waiting for a window update. quinn reported `loss 0 pkts` and
    /// `cwnd 10.31 MiB`, ten times the window it was allowed to use, so it is
    /// flow control and not the network; and the run called the direct path
    /// SLOWER than the TCP relay on the same pair, the opposite of what the
    /// same link gives with the shipped default windows.
    pub window_at_floor: bool,
}

/// Why a budget could not be honoured exactly.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UdpBudgetShortfall {
    /// The budget cannot hold `max_carriers` connections even at the floor
    /// window, so a single `--udp --carriers N` tunnel gets `direct_slots`
    /// direct carriers and relays the rest.
    BelowCarrierCount {
        /// Carriers the operator allows per tunnel.
        max_carriers: u32,
        /// Direct carriers the budget can actually hold.
        slots: usize,
    },
    /// The budget is smaller than one floor-sized connection window, so the
    /// single admitted connection may exceed it.
    BelowOneConnection {
        /// Bytes one admitted connection may hold.
        per_connection: u64,
    },
}

impl UdpDirectTuning {
    /// Derive a profile from a server-wide budget, so an operator sets one
    /// number instead of hand-computing four that must stay in a fixed ratio.
    ///
    /// The connection window is `budget / max_carriers`, so one tunnel at its
    /// full carrier count fits inside the budget. It is clamped to the tested
    /// default above (a generous budget must not inflate windows past the value
    /// the stall fix shipped with) and to [`DIRECT_WINDOW_RATIO`] ×
    /// [`MIN_DIRECT_STREAM_RECEIVE_WINDOW`] below. Slot count is then
    /// `budget / connection_window`, which is the exact aggregate bound.
    pub fn from_memory_budget(budget: u64, max_carriers: u32) -> UdpBudgetPlan {
        let carriers = max_carriers.max(1) as u64;
        let floor = (DIRECT_WINDOW_RATIO * MIN_DIRECT_STREAM_RECEIVE_WINDOW) as u64;
        let ceiling = DIRECT_QUIC_CONNECTION_RECEIVE_WINDOW as u64;

        let raw = budget / carriers;
        let window_at_floor = raw < floor;
        let mut conn = raw.clamp(floor, ceiling);
        // Keep the ratio exact so `stream = conn / RATIO` loses no bytes.
        conn -= conn % DIRECT_WINDOW_RATIO as u64;

        let slots = (budget / conn).max(1) as usize;
        let shortfall = if budget < floor {
            Some(UdpBudgetShortfall::BelowOneConnection {
                per_connection: conn,
            })
        } else if slots < carriers as usize {
            Some(UdpBudgetShortfall::BelowCarrierCount {
                max_carriers: carriers as u32,
                slots,
            })
        } else {
            None
        };

        let stream = (conn / DIRECT_WINDOW_RATIO as u64) as u32;
        UdpBudgetPlan {
            tuning: Self {
                stream_receive_window: stream,
                connection_receive_window: conn as u32,
                // The default pairs the send window with the connection
                // window; keep that relationship rather than inventing a third
                // number the operator would have to reason about.
                send_window: conn,
                ..Self::default()
            },
            direct_slots: slots,
            shortfall,
            window_at_floor,
        }
    }

    /// Worst-case direct-path receive memory one tunnel can ask the server to
    /// hold: every carrier filling its whole connection window.
    pub fn worst_case_per_tunnel(&self, max_carriers: u32) -> u64 {
        self.connection_receive_window as u64 * max_carriers.max(1) as u64
    }
}

impl Default for UdpDirectTuning {
    fn default() -> Self {
        Self {
            stream_receive_window: DIRECT_QUIC_STREAM_RECEIVE_WINDOW,
            connection_receive_window: DIRECT_QUIC_CONNECTION_RECEIVE_WINDOW,
            send_window: DIRECT_QUIC_SEND_WINDOW,
            udp_socket_recv_buffer: DIRECT_UDP_SOCKET_RECV_BUFFER,
            udp_socket_send_buffer: DIRECT_UDP_SOCKET_SEND_BUFFER,
            max_direct_streams: MAX_DIRECT_STREAMS,
        }
    }
}

impl TunnelOptions {
    fn control_frame_summary(&self) -> String {
        format!(
            "https={}, force_https={}, basic_auth={}, notes={}, carriers={}, udp={}",
            if self.https { "on" } else { "off" },
            if self.force_https { "on" } else { "off" },
            if self.basic_auth.is_some() {
                "on"
            } else {
                "off"
            },
            if self.notes.is_some() {
                "present"
            } else {
                "none"
            },
            self.carriers,
            if self.udp { "on" } else { "off" },
        )
    }
}

impl UdpTestOptions {
    fn control_frame_summary(&self) -> String {
        format!(
            "bandwidth={}, transfer_quota={}, udp_only={}",
            if self.bandwidth { "on" } else { "off" },
            self.transfer_quota,
            if self.udp_only { "on" } else { "off" },
        )
    }
}

impl UdpTestPeerSummary {
    fn control_frame_summary(&self) -> String {
        let candidate_kinds = if self.candidate_kinds.is_empty() {
            "none".to_string()
        } else {
            self.candidate_kinds
                .iter()
                .map(|kind| kind.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        };
        format!(
            "nat_class={}, local_udp={}, primary_local_ip={}, selected_stun={}, bore_stun={}, candidate_count={}, port_preserved={}, candidate_kinds=[{}], reflexive={:?}",
            self.nat_class,
            self.local_udp,
            self.primary_local_ip.as_deref().unwrap_or("<none>"),
            self.selected_stun.as_deref().unwrap_or("<none>"),
            match self.bore_stun {
                Some(true) => "yes",
                Some(false) => "no",
                None => "unknown",
            },
            self.candidate_count,
            match self.port_preserved {
                Some(true) => "yes",
                Some(false) => "no",
                None => "unknown",
            },
            candidate_kinds,
            self.reflexive,
        )
    }
}

impl UdpCandidateOffer {
    fn control_frame_summary(&self) -> String {
        format!(
            "selected_stun={}, candidate_count={}, candidates={:?}, peer_id={}",
            self.selected_stun.as_deref().unwrap_or("<none>"),
            self.candidates.len(),
            self.candidates,
            self.peer_id,
        )
    }
}

impl UdpDirectTuning {
    fn control_frame_summary(&self) -> String {
        format!(
            "stream_recv={}, conn_recv={}, send={}, sock_recv={}, sock_send={}, max_streams={}",
            self.stream_receive_window,
            self.connection_receive_window,
            self.send_window,
            self.udp_socket_recv_buffer,
            self.udp_socket_send_buffer,
            self.max_direct_streams,
        )
    }
}

/// An IPv4 CIDR (address + prefix length). Used for overlay + advertised subnets.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ipv4Net {
    /// The IPv4 address.
    pub addr: std::net::Ipv4Addr,
    /// The prefix length (0-32).
    pub prefix: u8,
}

impl std::str::FromStr for Ipv4Net {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let (addr_str, prefix_str) = s
            .split_once('/')
            .ok_or_else(|| anyhow::anyhow!("missing '/' in CIDR: {s}"))?;
        let addr = addr_str
            .parse::<std::net::Ipv4Addr>()
            .map_err(|e| anyhow::anyhow!("invalid addr in {s}: {e}"))?;
        let prefix = prefix_str
            .parse::<u8>()
            .map_err(|e| anyhow::anyhow!("invalid prefix in {s}: {e}"))?;
        anyhow::ensure!(prefix <= 32, "prefix {prefix} > 32 in {s}");
        Ok(Ipv4Net { addr, prefix })
    }
}

impl std::fmt::Display for Ipv4Net {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}", self.addr, self.prefix)
    }
}

impl Ipv4Net {
    /// Network address (host bits zeroed).
    pub fn network(&self) -> std::net::Ipv4Addr {
        let mask = Self::prefix_to_mask(self.prefix);
        std::net::Ipv4Addr::from(u32::from(self.addr) & mask)
    }

    /// True if `addr` is within this network.
    pub fn contains(&self, addr: std::net::Ipv4Addr) -> bool {
        let mask = Self::prefix_to_mask(self.prefix);
        (u32::from(self.addr) & mask) == (u32::from(addr) & mask)
    }

    /// True if `other` network overlaps with this one.
    pub fn overlaps(&self, other: &Ipv4Net) -> bool {
        let mask = if self.prefix <= other.prefix {
            Self::prefix_to_mask(self.prefix)
        } else {
            Self::prefix_to_mask(other.prefix)
        };
        (u32::from(self.addr) & mask) == (u32::from(other.addr) & mask)
    }

    fn prefix_to_mask(prefix: u8) -> u32 {
        if prefix == 0 {
            0
        } else {
            !0u32 << (32 - prefix)
        }
    }
}

/// One `--advertise` item, optionally NAT-mapped (overlapping-subnet NAT, "E3").
///
/// Parsed from `<real>` (plain, no NAT) or `<real>@<exposed>` (1:1 stateless
/// netmap). The **real** subnet is the actual LAN behind this gateway; the
/// **exposed** subnet is what peers route and address. They are equal for a
/// plain entry. Only the exposed CIDR is ever serialized on the wire (N3/I-NAT2):
/// real subnets are gateway-local. Equal prefix length is enforced (N4): the
/// netmap preserves host bits 1:1, so a `/24@/25` is a hard parse error.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AdvertiseEntry {
    /// Real local subnet (the actual LAN behind this gateway).
    pub real: Ipv4Net,
    /// Subnet exposed to peers over the wire. Equals `real` when no `@` mapping is given.
    pub exposed: Ipv4Net,
}

impl AdvertiseEntry {
    /// True when this entry maps a real subnet to a distinct exposed (virtual) one.
    pub fn is_nat(&self) -> bool {
        self.real != self.exposed
    }
}

impl std::str::FromStr for AdvertiseEntry {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Self> {
        match s.split_once('@') {
            None => {
                let n: Ipv4Net = s.parse()?;
                Ok(Self {
                    real: n,
                    exposed: n,
                })
            }
            Some((r, v)) => {
                anyhow::ensure!(!v.contains('@'), "advertise '{s}': at most one '@'");
                let real: Ipv4Net = r.parse().with_context(|| format!("advertise real '{r}'"))?;
                let exposed: Ipv4Net = v
                    .parse()
                    .with_context(|| format!("advertise virtual '{v}'"))?;
                anyhow::ensure!(
                    real.prefix == exposed.prefix,
                    "advertise '{s}': real /{} and virtual /{} must have equal prefix length (1:1 netmap)",
                    real.prefix,
                    exposed.prefix
                );
                Ok(Self { real, exposed })
            }
        }
    }
}

impl std::fmt::Display for AdvertiseEntry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.is_nat() {
            write!(f, "{}@{}", self.real, self.exposed)
        } else {
            write!(f, "{}", self.real)
        }
    }
}

/// How a side wants its overlay address assigned.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum VpnAddrRequest {
    /// Server allocates a /30 from its pool.
    Pool,
    /// Client specifies its own address, prefix, and peer address.
    Static {
        /// The overlay address requested.
        addr: std::net::Ipv4Addr,
        /// The prefix length.
        prefix: u8,
        /// The peer's overlay address.
        peer: std::net::Ipv4Addr,
    },
}

/// A message from the client on the control substream.
#[derive(Debug, Serialize, Deserialize)]
pub enum ClientMessage {
    /// Response to an authentication challenge from the server.
    Authenticate(String),

    /// Initial client message specifying a port to forward and its options.
    Hello(u16, TunnelOptions),

    /// Register as the provider for a named secret tunnel (no public port).
    /// `notes` is shown on the admin page; `basic_auth` only flags (for display)
    /// that the **provider** enforces HTTP Basic auth itself — the credentials
    /// never leave the provider.
    HelloSecret {
        /// The secret-tunnel identifier to register under.
        id: String,
        /// Optional operator note for the admin status page.
        notes: Option<String>,
        /// Whether the provider enforces HTTP Basic auth itself (display only).
        basic_auth: bool,
        /// Number of parallel TCP carrier connections the provider wants for the
        /// relay data path (server→provider). `0`/`1` = single connection; `>1`
        /// requests a carrier pool (server replies with [`ServerMessage::CarrierToken`]
        /// and round-robins relayed substreams across the joined connections).
        /// `#[serde(default)]` keeps the wire format backward-compatible.
        #[serde(default)]
        carriers: u16,
        /// Whether the provider requested the UDP/QUIC direct path (`--udp`).
        /// Display-only.
        #[serde(default)]
        udp: bool,
        /// Whether the provider runs with `--auto-reconnect`. Display-only.
        #[serde(default)]
        auto_reconnect: bool,
        /// Whether the provider requested HTTP access logging (`--webserver-log`).
        /// Display-only.
        #[serde(default)]
        webserver_log: bool,
        /// The provider's `--nat-udp-preferred-port` (0 = unset/ephemeral).
        /// Display-only.
        #[serde(default)]
        nat_udp_preferred_port: u16,
        /// The provider's `--nat-udp-release-timeout` seconds. Display-only.
        #[serde(default)]
        nat_udp_release_timeout: u64,
        /// The provider's selected `--stun-server`, if any. Display-only.
        #[serde(default)]
        stun_server: Option<String>,
        /// Whether the provider enabled `--upnp`. Display-only.
        #[serde(default)]
        upnp: bool,
        /// Whether the provider enabled `--try-port-prediction`. Display-only.
        #[serde(default)]
        try_port_prediction: bool,
        /// The provider's `--max-conns` cap. Display-only.
        #[serde(default)]
        max_conns: usize,
        /// The provider's local service host (`-l/--local-host`). Display-only.
        #[serde(default)]
        local_host: Option<String>,
        /// The provider's local service port. `0` = unknown. Display-only.
        #[serde(default)]
        local_port: u16,
        /// The client's control heartbeat interval in milliseconds, i.e. a
        /// promise that it sends [`ClientMessage::Heartbeat`] at least this
        /// often (plan 005, D3). A server uses it to reap the registration once
        /// the connection has delivered no byte for
        /// [`crate::liveness::transport_reap_deadline`] — so the name a dead
        /// connection held is free by the time its client reconnects. `0` (an
        /// old client, or a connection that does not beat, like a carrier)
        /// means "never transport-reaped". `#[serde(default)]` keeps the wire
        /// backward-compatible in both directions.
        #[serde(default)]
        ctrl_heartbeat_ms: u32,
        /// The client's build, as `bore --version` prints it
        /// ([`crate::FULL_VERSION`]). Display-only: the server shows it in the
        /// admin UI ("Client Version") and never acts on it. `#[serde(default)]`
        /// keeps the wire backward-compatible in both directions: a client that
        /// predates the field reads as empty, i.e. "not reported".
        #[serde(default)]
        client_version: String,
        /// SHA-256 of this process's QUIC certificate (hex), which the server
        /// passes to the peer that will dial it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        quic_cert: Option<String>,
    },

    /// Connect as a consumer of a named secret tunnel; data substreams opened on
    /// this connection are routed to the matching provider. `notes` is shown on
    /// the admin page.
    ConnectSecret {
        /// The secret-tunnel identifier to connect to.
        id: String,
        /// Optional operator note for the admin status page.
        notes: Option<String>,
        /// Number of parallel relay carrier connections the consumer requested
        /// (`--carriers`). Display-only. `#[serde(default)]` keeps the wire format
        /// backward-compatible (an old client omits it ⇒ reads as `0`).
        #[serde(default)]
        carriers: u16,
        /// Whether the consumer runs with `--auto-reconnect` (client-side reconnect
        /// loop). Display-only; the server takes no action on it.
        #[serde(default)]
        auto_reconnect: bool,
        /// Whether the consumer requested the UDP/QUIC direct path (`--udp`).
        /// Display-only.
        #[serde(default)]
        udp: bool,
        /// The consumer's local proxy listen port (`--local-proxy-port`). `0` =
        /// unset/unknown. Display-only.
        #[serde(default)]
        local_proxy_port: u16,
        /// The consumer's `--nat-udp-preferred-port` (0 = unset/ephemeral).
        /// Display-only.
        #[serde(default)]
        nat_udp_preferred_port: u16,
        /// The consumer's `--nat-udp-release-timeout` seconds. Display-only.
        #[serde(default)]
        nat_udp_release_timeout: u64,
        /// The consumer's selected `--stun-server`, if any. Display-only.
        #[serde(default)]
        stun_server: Option<String>,
        /// Whether the consumer enabled `--upnp`. Display-only.
        #[serde(default)]
        upnp: bool,
        /// Whether the consumer enabled `--try-port-prediction`. Display-only.
        #[serde(default)]
        try_port_prediction: bool,
        /// Whether this connection is an extra relay *carrier* of an existing
        /// consumer rather than a primary consumer (`--carriers N` opens N-1 of
        /// these). A carrier creates NO admin entry and is NOT reaped by the
        /// consumer control-liveness check — its liveness is owned by the
        /// consumer's main control connection (I-2/I-3). `#[serde(default)]` keeps
        /// the wire backward-compatible (an old client omits it ⇒ `false` ⇒ the
        /// legacy behaviour of registering a per-connection entry).
        #[serde(default)]
        carrier: bool,
        /// The client's control heartbeat interval in milliseconds, i.e. a
        /// promise that it sends [`ClientMessage::Heartbeat`] at least this
        /// often (plan 005, D3). A server uses it to reap the registration once
        /// the connection has delivered no byte for
        /// [`crate::liveness::transport_reap_deadline`] — so the name a dead
        /// connection held is free by the time its client reconnects. `0` (an
        /// old client, or a connection that does not beat, like a carrier)
        /// means "never transport-reaped". `#[serde(default)]` keeps the wire
        /// backward-compatible in both directions.
        #[serde(default)]
        ctrl_heartbeat_ms: u32,
        /// The client's build, as `bore --version` prints it
        /// ([`crate::FULL_VERSION`]). Display-only: the server shows it in the
        /// admin UI ("Client Version") and never acts on it. `#[serde(default)]`
        /// keeps the wire backward-compatible in both directions: a client that
        /// predates the field reads as empty, i.e. "not reported".
        #[serde(default)]
        client_version: String,
    },

    /// Offer this peer's UDP hole-punch candidate addresses to the server, which
    /// brokers them to the other peer of the same secret tunnel. Sent only when
    /// both ends opt into the `udp` direct-path mode. Legacy format without STUN
    /// metadata; new clients should prefer [`ClientMessage::UdpCandidateOffer`].
    UdpCandidates(Vec<SocketAddr>),

    /// Offer UDP candidates plus the selected STUN server metadata. The server
    /// stores the provider's selected STUN and returns it to consumers as a
    /// first-choice hint before they gather their own candidates.
    UdpCandidateOffer(UdpCandidateOffer),

    /// Ask the server which STUN server the registered provider selected, if the
    /// provider is already UDP-capable. Consumers send this before gathering
    /// candidates so the provider's STUN can be tried first.
    UdpStunHintRequest,

    /// First message on an extra connection that joins a public tunnel's carrier
    /// pool. `token` is the per-tunnel value issued in [`ServerMessage::CarrierToken`];
    /// the server matches it to the pending tunnel and adds this connection's
    /// substream opener to the pool. Sent before authenticating (lazy-open reason,
    /// like `Hello`).
    JoinCarrier {
        /// The carrier token issued by the server for this tunnel.
        token: String,
    },

    /// Join a two-peer UDP/NAT diagnostic session. The first peer waits; the
    /// second peer with the same `id` triggers server coordination. This is used
    /// only by `bore test-udp --tcp-secret-id` and is separate from production
    /// tunnel registration.
    TestUdpJoin {
        /// Diagnostic session identifier; both peers must use the same value.
        id: String,
        /// Candidate addresses this peer can be punched at.
        candidates: Vec<SocketAddr>,
        /// Compact local NAT summary shown in the peer's final report.
        summary: UdpTestPeerSummary,
        /// Requested diagnostic options.
        options: UdpTestOptions,
    },

    /// Register as the provider for a vhost subdomain reverse-proxy tunnel.
    HelloVhost {
        /// Subdomain label to register (e.g. `myapp` in `myapp.bore.example.com`).
        subdomain: String,
        /// Client identifier used for reservation matching in `vhost.yml`.
        client_id: String,
        /// Optional operator note shown on the admin status page.
        notes: Option<String>,
        /// Whether the provider enforces HTTP Basic auth itself (display only).
        basic_auth: bool,
        /// Number of parallel TCP carrier connections to request.
        #[serde(default)]
        carriers: u16,
        /// Whether the provider wants the QUIC direct data path (`bore vhost --udp`).
        /// `#[serde(default)]` keeps the wire format backward-compatible.
        #[serde(default)]
        udp: bool,
        /// Whether the provider wants access logging with real caller IP forwarding.
        /// `#[serde(default)]` keeps the wire format backward-compatible.
        #[serde(default)]
        webserver_log: bool,
        /// Whether the provider runs with `--auto-reconnect` (client-side reconnect
        /// loop). Sent purely so the admin status page can show it; the server takes
        /// no action on it. `#[serde(default)]` keeps the wire format
        /// backward-compatible (an old client omits it ⇒ reads as `false`).
        #[serde(default)]
        auto_reconnect: bool,
        /// The provider's local target host. Display-only.
        #[serde(default)]
        local_host: Option<String>,
        /// The provider's local target port. `0` = unknown. Display-only.
        #[serde(default)]
        local_port: u16,
        /// Per-tunnel HTTPS policy. `None` = inherit the server default (byte-identical
        /// to the pre-policy behavior). `#[serde(default)]` keeps the wire backward-compatible.
        #[serde(default)]
        https_policy: Option<HttpsPolicy>,
        /// Whether the server should connect to the provider's local backend over
        /// TLS (the backend is itself an HTTPS server, e.g. a self-signed dev app).
        /// The server originates a TLS client session on the provider-facing
        /// `LinkStream`; certificate verification is skipped (accept-any).
        /// `#[serde(default)]` keeps the wire backward-compatible (an old client
        /// omits it ⇒ reads as `false` ⇒ the pre-feature plaintext path).
        #[serde(default)]
        backend_tls: bool,
        /// SNI/server name sent in the backend TLS ClientHello. `None` ⇒ the server
        /// defaults to `localhost`. Ignored when `backend_tls` is `false`.
        /// `#[serde(default)]` keeps the wire backward-compatible.
        #[serde(default)]
        backend_tls_sni: Option<String>,
        /// Whether this provider sends periodic [`ClientMessage::Heartbeat`] frames
        /// on the control substream, so the server may apply its recv-deadline
        /// reaper to this tunnel.
        ///
        /// When `false` the server keeps the legacy heartbeat-free path and NEVER
        /// reaps this registration (DEC-VE2): an old client cannot send heartbeats,
        /// and reaping it would kill a healthy idle tunnel every
        /// `vhost_ctrl_timeout`. The wedged-provider defect (F-1) therefore
        /// persists for un-upgraded clients, which is strictly better than
        /// destroying live ones.
        ///
        /// `#[serde(default)]` keeps the wire format backward-compatible (an old
        /// client omits it ⇒ reads as `false` ⇒ the pre-feature behaviour).
        #[serde(default)]
        ctrl_heartbeat: bool,

        /// Whether this provider left its carrier count to the server
        /// (`--carriers 0`), so the server may resize the pool on demand with
        /// [`ServerMessage::SetCarrierTarget`].
        ///
        /// When `false` the pool is exactly what the operator asked for and the
        /// server NEVER sends that message — an old client cannot deserialize
        /// an unknown `ServerMessage` variant, and on this wire that is a hard
        /// error on its control loop rather than a skipped field.
        #[serde(default)]
        auto_carriers: bool,
        /// The client's control heartbeat interval in milliseconds, i.e. a
        /// promise that it sends [`ClientMessage::Heartbeat`] at least this
        /// often (plan 005, D3). A server uses it to reap the registration once
        /// the connection has delivered no byte for
        /// [`crate::liveness::transport_reap_deadline`] — so the name a dead
        /// connection held is free by the time its client reconnects. `0` (an
        /// old client, or a connection that does not beat, like a carrier)
        /// means "never transport-reaped". `#[serde(default)]` keeps the wire
        /// backward-compatible in both directions.
        #[serde(default)]
        ctrl_heartbeat_ms: u32,
        /// The client's build, as `bore --version` prints it
        /// ([`crate::FULL_VERSION`]). Display-only: the server shows it in the
        /// admin UI ("Client Version") and never acts on it. `#[serde(default)]`
        /// keeps the wire backward-compatible in both directions: a client that
        /// predates the field reads as empty, i.e. "not reported".
        #[serde(default)]
        client_version: String,
    },

    /// Ask the server to issue a fresh vhost-UDP nonce so the provider can
    /// re-dial the direct QUIC path after it dropped.
    VhostUdpRenew {
        /// Subdomain whose direct path should be renewed.
        subdomain: String,
    },

    /// Ask the server to issue a fresh public-UDP nonce so the client can
    /// re-dial the direct QUIC path after it dropped.
    PublicUdpRenew {
        /// Public tunnel port whose direct path should be renewed.
        port: u16,
    },

    /// Register as the listener for a VPN link id.
    HelloVpn {
        /// VPN link identifier to register under.
        id: String,
        /// What else this side was started with. Display-only. `None` from a client
        /// older than the field.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        options: Option<VpnOptions>,
        /// CIDRs this side exposes (empty = host-only).
        advertised: Vec<Ipv4Net>,
        /// How this side wants its overlay address assigned.
        addr: VpnAddrRequest,
        /// Optional operator note for the admin status page.
        notes: Option<String>,
        /// Number of relay carrier connections (always 1 in v1; field reserved for v2).
        #[serde(default)]
        carriers: u16,
        /// Max concurrent connectors (hub mode). 0/absent → treated as 1 = legacy 1:1.
        #[serde(default)]
        max_clients: u16,
        /// Display-only: relay-only mode enabled (no direct QUIC).
        #[serde(default)]
        relay_only: bool,
        /// Display-only: MTU pinning enabled.
        #[serde(default)]
        pin_mtu: bool,
        /// Display-only: TUN interface MTU.
        #[serde(default)]
        mtu: Option<u16>,
        /// Display-only: forward-accept iptables rule inserted.
        #[serde(default)]
        forward_accept: bool,
        /// Display-only: NAT masquerade enabled.
        #[serde(default)]
        nat_masquerade: bool,
        /// Display-only: route accept/refuse policy summary (e.g., "accept-all", "refuse-all", "accept:2 refuse:1").
        #[serde(default)]
        route_policy: Option<String>,
        /// Display-only: client's `--nat-udp-preferred-port` (0 = unset/ephemeral).
        #[serde(default)]
        nat_udp_preferred_port: u16,
        /// The heartbeat interval this client promises to keep after pairing
        /// (plan 005, D6). The server heartbeats a declared listener while it
        /// waits for a connector, accepts [`ClientMessage::Heartbeat`] from it,
        /// answers [`ServerMessage::VpnReady::ctrl_heartbeat`] `true`, and
        /// reaps the link once the connection has delivered no byte for
        /// [`crate::liveness::transport_reap_deadline`]. `0` (an old client)
        /// keeps every legacy path byte-identical. `#[serde(default)]`.
        #[serde(default)]
        ctrl_heartbeat_ms: u32,
        /// The client's build, as `bore --version` prints it
        /// ([`crate::FULL_VERSION`]). Display-only: the server shows it in the
        /// admin UI ("Client Version") and never acts on it. `#[serde(default)]`
        /// keeps the wire backward-compatible in both directions: a client that
        /// predates the field reads as empty, i.e. "not reported".
        #[serde(default)]
        client_version: String,
        /// SHA-256 of this process's QUIC certificate (hex), which the server
        /// passes to the peer that will dial it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        quic_cert: Option<String>,
    },

    /// Connect as the connector for a VPN link id.
    ConnectVpn {
        /// VPN link identifier to connect to.
        id: String,
        /// What else this side was started with. Display-only. `None` from a client
        /// older than the field.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        options: Option<VpnOptions>,
        /// CIDRs this side exposes (empty = host-only).
        advertised: Vec<Ipv4Net>,
        /// How this side wants its overlay address assigned.
        addr: VpnAddrRequest,
        /// Optional operator note.
        notes: Option<String>,
        /// Requested number of relay carrier substream pairs. Old peers omit
        /// the field → 1 → single-pair path, byte-identical to before (I-9).
        #[serde(default = "default_vpn_carriers")]
        carriers: u16,
        /// Display-only: relay-only mode enabled (no direct QUIC).
        #[serde(default)]
        relay_only: bool,
        /// Display-only: MTU pinning enabled.
        #[serde(default)]
        pin_mtu: bool,
        /// Display-only: TUN interface MTU.
        #[serde(default)]
        mtu: Option<u16>,
        /// Display-only: forward-accept iptables rule inserted.
        #[serde(default)]
        forward_accept: bool,
        /// Display-only: NAT masquerade enabled.
        #[serde(default)]
        nat_masquerade: bool,
        /// Display-only: route accept/refuse policy summary (e.g., "accept-all", "refuse-all", "accept:2 refuse:1").
        #[serde(default)]
        route_policy: Option<String>,
        /// Display-only: client's `--nat-udp-preferred-port` (0 = unset/ephemeral).
        #[serde(default)]
        nat_udp_preferred_port: u16,
        /// The heartbeat interval this client promises to keep after pairing
        /// (plan 005, D6). The server heartbeats a declared listener while it
        /// waits for a connector, accepts [`ClientMessage::Heartbeat`] from it,
        /// answers [`ServerMessage::VpnReady::ctrl_heartbeat`] `true`, and
        /// reaps the link once the connection has delivered no byte for
        /// [`crate::liveness::transport_reap_deadline`]. `0` (an old client)
        /// keeps every legacy path byte-identical. `#[serde(default)]`.
        #[serde(default)]
        ctrl_heartbeat_ms: u32,
        /// The client's build, as `bore --version` prints it
        /// ([`crate::FULL_VERSION`]). Display-only: the server shows it in the
        /// admin UI ("Client Version") and never acts on it. `#[serde(default)]`
        /// keeps the wire backward-compatible in both directions: a client that
        /// predates the field reads as empty, i.e. "not reported".
        #[serde(default)]
        client_version: String,
    },

    /// Report the active VPN data-plane path (`"relay"` or `"direct"`) for the
    /// admin page. Sent only when the server advertised support via
    /// [`ServerMessage::VpnReady`]'s `admin_v2` flag (an old server would fail
    /// to deserialize an unknown enum variant).
    VpnPathReport {
        /// `"relay"` or `"direct"`.
        path: String,
    },

    /// Register a native provider for one namespaced SSH jump target.
    HelloSshJump {
        /// Single-label alias below the configured SSH jump base domain.
        alias: String,
        /// Virtual destination port; equal to the local target port in v1.
        ssh_port: u16,
        /// Optional operator note shown on the admin status page.
        notes: Option<String>,
        /// Requested number of warm TCP/direct carriers.
        #[serde(default)]
        carriers: u16,
        /// Whether the native provider requests server-direct QUIC.
        #[serde(default)]
        udp: bool,
        /// Whether the native provider runs with automatic reconnect.
        #[serde(default)]
        auto_reconnect: bool,
        /// Provider-local target host (display-only server metadata).
        #[serde(default)]
        local_host: String,
        /// Provider-local target port; equal to `ssh_port` in v1.
        #[serde(default)]
        local_port: u16,
        /// The client's control heartbeat interval in milliseconds, i.e. a
        /// promise that it sends [`ClientMessage::Heartbeat`] at least this
        /// often (plan 005, D3). A server uses it to reap the registration once
        /// the connection has delivered no byte for
        /// [`crate::liveness::transport_reap_deadline`] — so the name a dead
        /// connection held is free by the time its client reconnects. `0` (an
        /// old client, or a connection that does not beat, like a carrier)
        /// means "never transport-reaped". `#[serde(default)]` keeps the wire
        /// backward-compatible in both directions.
        #[serde(default)]
        ctrl_heartbeat_ms: u32,
        /// The client's build, as `bore --version` prints it
        /// ([`crate::FULL_VERSION`]). Display-only: the server shows it in the
        /// admin UI ("Client Version") and never acts on it. `#[serde(default)]`
        /// keeps the wire backward-compatible in both directions: a client that
        /// predates the field reads as empty, i.e. "not reported".
        #[serde(default)]
        client_version: String,
    },

    /// Ask the server for a fresh direct-path nonce for one SSH jump provider.
    SshJumpUdpRenew {
        /// Alias whose native direct path should be renewed.
        alias: String,
    },

    /// Periodic liveness ping from a secret provider/consumer control loop. The
    /// control channel is a yamux substream, so a half-open/abandoned peer is
    /// invisible to the server's `send`/`recv` (send buffers, recv blocks). This
    /// frame gives the server a positive liveness signal to time out on; the
    /// server treats it as a no-op. Appended last so the wire stays
    /// backward-compatible (an old server fails to deserialize this variant, so
    /// clients must be deployed before / together with the server).
    Heartbeat,

    /// Report which data path a secret tunnel's consumer actually used (S-1).
    ///
    /// Sent ONLY when the server set `path_report` on
    /// [`ServerMessage::UdpPunch`], because an old server cannot decode an
    /// unknown variant. Appended LAST for the same wire-compatibility reason
    /// as `Heartbeat`.
    ///
    /// Why the client and not the server: for a vhost, public or ssh-jump
    /// tunnel the server is one END of the QUIC direct connection and records
    /// the path itself. A secret tunnel's direct path runs consumer↔provider
    /// and the server only brokers the punch, so the server's honest answer
    /// without this message is "unknown" — which is what it used to publish by
    /// publishing nothing at all.
    SecretPathReport {
        /// `"direct"` or `"relay"`.
        path: String,
        /// Why the direct path was not used, when it was not. Free text from a
        /// fixed set the consumer chooses; `None` on a direct report. This is
        /// the field an operator actually needs — "on relay" without a reason
        /// does not say whether to open a port, change the provider's host, or
        /// accept it.
        #[serde(default)]
        reason: Option<String>,
    },

    /// Creates a web-transfer room and takes its owner lease (native owner
    /// protocol v2). The browser control envelopes remain protocol v1; this
    /// version is deliberately separate because this message is not a
    /// browser envelope.
    /// Appended LAST: an old server fails the whole frame, so a new client
    /// maps the failure to "upgrade the server and set
    /// --web-transfer-base-url". Carries only token HASHES, never the raw
    /// member token or room key.
    CreateWebTransferRoom {
        /// Native owner protocol version (must be 2).
        version: u16,
        /// Client-selected room ID derived from the short-link seed.
        /// Required: a new server must reject an old create frame before it
        /// allocates a room.
        room_id: crate::web_transfer::RoomId,
        /// SHA-256 of the member token browsers will present.
        member_token_hash: [u8; 32],
        /// SHA-256 of the CLI owner token.
        owner_token_hash: [u8; 32],
        /// `--relay-only`: no transfer in this room may negotiate the direct
        /// path. Additive `#[serde(default)]`, so an old CLI omits it and
        /// reads `false` — the historical behaviour. A server that predates
        /// the field would IGNORE it, which would silently give the owner the
        /// opposite of what they asked for, so the answer echoes the value
        /// back and the CLI refuses a room that did not confirm it.
        #[serde(default)]
        relay_only: bool,
        /// Plan 005, D8: the owner's control heartbeat interval in ms; `0` =
        /// declares nothing (an old CLI omits the field). A server that reads
        /// a nonzero value heartbeats the owner, so the owner can notice a
        /// dead path, and reaps the owner control on transport silence.
        #[serde(default)]
        ctrl_heartbeat_ms: u32,
    },

    /// Resumes a detached web-transfer room on a fresh control connection.
    /// Appended LAST, same wire-compat reason as above. The raw owner token
    /// rides ONLY this authenticated yamux stream; the server hashes it
    /// immediately and drops the stack value after comparison.
    ResumeWebTransferRoom {
        /// Native owner protocol version (must be 2).
        version: u16,
        /// Room to resume.
        room_id: crate::web_transfer::RoomId,
        /// Owner token proving the lease.
        owner_token: crate::web_transfer::OwnerToken,
        /// Plan 005, D8: same meaning as on `CreateWebTransferRoom`; each
        /// control connection declares for itself.
        #[serde(default)]
        ctrl_heartbeat_ms: u32,
    },

    /// Destroys a web-transfer room immediately (clean owner close).
    /// Appended LAST, same wire-compat reason as above. Must match the live
    /// room AND lease epoch or the loop terminates without destroying.
    CloseWebTransferRoom {
        /// Room to destroy.
        room_id: crate::web_transfer::RoomId,
        /// Lease epoch that must still be current.
        owner_epoch: u64,
    },
}

/// A message from the server on the control substream.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Serialize, Deserialize)]
pub enum ServerMessage {
    /// Authentication challenge, sent as the first message, if enabled.
    Challenge(Uuid),

    /// Response to a client's initial message, with actual public port.
    Hello(u16),

    /// Sent after [`ServerMessage::Hello`] when the client requested a carrier
    /// pool (`TunnelOptions::carriers > 1`). `token` authorizes extra connections
    /// to join this tunnel's pool via [`ClientMessage::JoinCarrier`]; `extra` is
    /// how many additional carrier connections the client should open (after the
    /// server clamps the request to its `--max-carriers`; may be `0`).
    CarrierToken {
        /// Per-tunnel token an extra connection presents to join the pool.
        token: String,
        /// Number of additional carrier connections to open.
        extra: u16,
    },

    /// Acknowledges a secret-tunnel registration ([`ClientMessage::HelloSecret`]
    /// or [`ClientMessage::ConnectSecret`]).
    Ok,

    /// No-op used to test if the client is still reachable.
    Heartbeat,

    /// Indicates a server error that terminates the connection.
    Error(String),

    /// Begin a UDP hole-punch toward the other peer: `nonce` seeds the shared
    /// QUIC authentication token, `peer` lists the other peer's candidate
    /// addresses to punch toward. The provider acts as the QUIC server, the
    /// consumer as the QUIC client.
    UdpPunch {
        /// Session nonce; both peers derive the same token from it + the secret.
        nonce: [u8; UDP_NONCE_LEN],
        /// The other peer's candidate addresses to send hole-punch packets to.
        peer: Vec<SocketAddr>,
        /// STUN server selected by the other peer, when known. Log-only metadata
        /// used to confirm whether both sides aligned on the same STUN server.
        #[serde(default)]
        peer_selected_stun: Option<String>,
        /// Direct-UDP transport tuning requested by the server.
        #[serde(default)]
        tuning: UdpDirectTuning,
        /// Hub mode: which peer this punch belongs to; 0 in 1:1.
        #[serde(default)]
        peer_id: u32,
        /// Candidate model v2 rider (typed candidates, generation,
        /// capabilities, future plan). `None` from old servers / non-v2 paths;
        /// observe-only in Fase 1.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        v2: Option<UdpPunchV2>,
        /// Whether this server accepts [`ClientMessage::SecretPathReport`]
        /// (S-1). The consumer is the ONLY party that knows how a secret
        /// tunnel's data actually travelled — the direct path goes
        /// consumer↔provider and never touches the server — so the server
        /// cannot observe it and must be told.
        ///
        /// `#[serde(default)]` keeps both directions compatible: an old server
        /// omits the field, the consumer reads `false` and never sends the
        /// report (an old server would fail to decode the unknown variant,
        /// which on this wire is a hard control-loop error), and an old
        /// consumer ignores the unknown field and simply never reports. Same
        /// shape as `VpnReady.admin_v2`, for the same reason.
        #[serde(default)]
        path_report: bool,
        /// For the dialing peer: SHA-256 of the listening peer's QUIC certificate
        /// (hex), to pin. Absent when either side predates it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        peer_cert: Option<String>,
    },

    /// Provider-selected STUN server hint returned to a consumer before it
    /// gathers candidates. `None` means no UDP-capable provider or no successful
    /// provider STUN probe is known yet; the consumer should use its normal chain.
    UdpStunHint {
        /// STUN host:port selected by the provider, if available.
        stun_server: Option<String>,
    },

    /// The direct UDP path is unavailable (the other peer did not opt in, or no
    /// peer is registered yet); proceed over the server relay instead.
    UdpUnavailable,

    /// Acknowledges a vhost registration ([`ClientMessage::HelloVhost`]) and
    /// returns the public URL(s) the client should print to the user.
    VhostReady {
        /// Public HTTP URL (e.g. `http://myapp.bore.example.com`), when the
        /// server's frontend serves plain HTTP for this mode.
        http_url: Option<String>,
        /// Public HTTPS URL (e.g. `https://myapp.bore.example.com`), when the
        /// server's frontend serves HTTPS.
        https_url: Option<String>,
    },

    /// Offer the vhost QUIC direct path to a provider that requested `--udp`.
    VhostUdp {
        /// Server UDP port to dial for the QUIC direct path.
        port: u16,
        /// Session nonce; server and provider derive the same token from it + secret.
        nonce: [u8; UDP_NONCE_LEN],
        /// Direct-UDP transport tuning requested by the server.
        #[serde(default)]
        tuning: UdpDirectTuning,
        /// SHA-256 of the server's QUIC certificate (hex), for the client to pin.
        /// Absent from a server that predates it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cert: Option<String>,
    },

    /// Offer the QUIC direct path to a public-tunnel client that requested `--udp`.
    PublicUdp {
        /// Server UDP port to dial for the QUIC direct path.
        port: u16,
        /// Session nonce; server and client derive the same token from it + secret.
        nonce: [u8; UDP_NONCE_LEN],
        /// Direct-UDP transport tuning requested by the server.
        #[serde(default)]
        tuning: UdpDirectTuning,
        /// SHA-256 of the server's QUIC certificate (hex), for the client to pin.
        /// Absent from a server that predates it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cert: Option<String>,
    },

    /// Acknowledge a native SSH jump registration.
    SshJumpReady {
        /// Complete virtual hostname advertised to operators.
        hostname: String,
        /// Virtual SSH destination port.
        port: u16,
    },

    /// Offer the shared server-direct QUIC endpoint to a native jump provider.
    SshJumpUdp {
        /// Existing shared vhost/public/jump UDP endpoint port.
        port: u16,
        /// Session nonce used with the bore secret to derive a direct token.
        nonce: [u8; UDP_NONCE_LEN],
        /// Direct-UDP transport tuning requested by the server.
        #[serde(default)]
        tuning: UdpDirectTuning,
        /// SHA-256 of the server's QUIC certificate (hex), for the client to pin.
        /// Absent from a server that predates it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cert: Option<String>,
    },

    /// A `bore test-udp` peer is registered and waiting for another peer with the
    /// same diagnostic id.
    TestUdpWaiting,

    /// Start the paired `bore test-udp` run with the peer's candidates and the
    /// assigned direct-QUIC role.
    TestUdpStart {
        /// This peer's role for direct QUIC establishment.
        role: UdpTestRole,
        /// Shared nonce used to derive the direct-path authentication token.
        nonce: [u8; UDP_NONCE_LEN],
        /// The other peer's candidate addresses.
        peer_candidates: Vec<SocketAddr>,
        /// The other peer's compact NAT summary.
        peer_summary: UdpTestPeerSummary,
        /// Effective options both peers will use.
        options: UdpTestOptions,
        /// Direct-UDP transport tuning requested by the server.
        #[serde(default)]
        tuning: UdpDirectTuning,
        /// Adaptive NAT plan chosen by the server for this paired diagnostic.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        adaptive_plan: Option<UdpAdaptivePlan>,
        /// Whether this server supports retry re-candidating: a peer may send a
        /// fresh [`ClientMessage::TestUdpJoin`] after a failed direct attempt
        /// and the server re-brokers a new round (fresh nonce + candidates +
        /// plan). Old servers omit it (`false`) → the client skips retries
        /// instead of re-punching stale candidates from a dead socket.
        #[serde(default)]
        recandidate: bool,
        /// Traversal round number: 0 for the initial pairing, incremented for
        /// every re-brokered retry round. Retries MUST carry a new generation
        /// so stale-round candidates are never mixed into a fresh attempt.
        #[serde(default)]
        generation: u32,
    },

    /// VPN link paired; contains overlay addressing and the direct-path nonce.
    VpnReady {
        /// This side's overlay address.
        assigned: std::net::Ipv4Addr,
        /// Overlay link prefix length (always 30 for /30).
        prefix: u8,
        /// The other end's overlay address.
        peer_overlay: std::net::Ipv4Addr,
        /// Install routes toward these CIDRs via the tun interface.
        peer_advertised: Vec<Ipv4Net>,
        /// Seeds both the AEAD key derivation and the direct-path token derivation.
        session_nonce: [u8; UDP_NONCE_LEN],
        /// Direct-UDP transport tuning.
        #[serde(default)]
        tuning: UdpDirectTuning,
        /// Whether this server accepts [`ClientMessage::VpnPathReport`]
        /// (admin page v2). `#[serde(default)]` keeps old peers compatible:
        /// old server → field absent → false → client never sends the report.
        #[serde(default)]
        admin_v2: bool,
        /// Effective number of relay carrier substream pairs, negotiated as
        /// `min(listener, connector, server max)`. Old server → absent → 1.
        #[serde(default = "default_vpn_carriers")]
        carriers: u16,
        /// This server decodes [`ClientMessage::Heartbeat`] on this link's
        /// control stream and reaps it on transport silence: `true` only for a
        /// side that declared `ctrl_heartbeat_ms`. The client beats after
        /// pairing iff it is set — an old server would fail to decode the frame
        /// (I-9). Old server → absent → `false`.
        #[serde(default)]
        ctrl_heartbeat: bool,
    },

    /// VPN pairing failed (duplicate id, pool exhausted, overlap, etc.).
    VpnError(String),

    /// A new connector joined the hub (hub mode only, server → listener).
    /// Sent after the connector is fully paired and ready to accept data substreams.
    VpnPeerJoin {
        /// Hub-assigned peer identifier (monotonic within a hub session).
        peer_id: u32,
        /// This peer's overlay address.
        peer_overlay: std::net::Ipv4Addr,
        /// CIDRs this peer exposes (empty = host-only; connectors don't advertise in v1).
        peer_advertised: Vec<Ipv4Net>,
        /// Seeds the AEAD key derivation for this peer's relay streams.
        session_nonce: [u8; UDP_NONCE_LEN],
        /// Number of relay carrier substream pairs for this peer (negotiated min).
        carriers: u16,
    },

    /// A peer disconnected from the hub (hub mode only, server → listener).
    VpnPeerLeave {
        /// The peer's identifier (from the matching VpnPeerJoin).
        peer_id: u32,
    },

    /// Non-fatal advisory from the server. The client prints it and CONTINUES.
    /// Sent only to policy-aware clients (they sent https_policy = Some). Old clients never receive it.
    Warning(String),

    /// Tell a vhost provider how many carriers the server currently wants in
    /// its pool, including the original control connection (phase 03.3).
    ///
    /// It is a REQUEST, never a command. Raising the target asks the provider to
    /// dial the shortfall with the carrier token it already holds; a provider
    /// that cannot dial simply keeps the pool it has. LOWERING the target only
    /// stops the provider from REPLACING carriers that die — it never closes a
    /// live one, because a proxied connection is pinned to its carrier for its
    /// whole life (`CLAUDE.md` N-5, no migration, no striping) and churning
    /// carriers is itself a known hazard (VH-2). That is the whole of "shrink"
    /// on this path, and it is deliberate (DEC-VE9).
    ///
    /// Sent ONLY to a provider that declared `HelloVhost::auto_carriers`, for
    /// the same reason as [`ServerMessage::Warning`]: an old client cannot
    /// deserialize an unknown variant, and on this wire that is a hard error on
    /// its control loop, not a skipped field.
    SetCarrierTarget {
        /// Total carriers wanted, including the original connection. Never
        /// above the server's `--max-carriers`, never below 1.
        target: u16,
    },

    /// Answers [`ClientMessage::CreateWebTransferRoom`]: the room exists and
    /// this connection holds its owner lease. Appended LAST: an old client
    /// fails its control loop on this variant, which is the correct signal
    /// that the client predates web transfer. `base_url` is the origin only,
    /// never carrying a fragment.
    WebTransferRoomCreated {
        /// Native owner protocol version (must be 2).
        version: u16,
        /// New room ID.
        room_id: crate::web_transfer::RoomId,
        /// Same-origin root serving the browser shell.
        base_url: String,
        /// Initial lease epoch (0).
        owner_epoch: u64,
        /// The relay-only policy the server actually installed. Additive
        /// `#[serde(default)]`: a server that predates the field answers
        /// `false`, which is exactly what lets the CLI tell "not supported"
        /// from "granted" instead of assuming it was honoured.
        #[serde(default)]
        relay_only: bool,
    },

    /// Answers [`ClientMessage::ResumeWebTransferRoom`]: the detached room is
    /// attached to this connection under a fresh epoch. Appended LAST, same
    /// wire-compat reason as above.
    WebTransferRoomResumed {
        /// Native owner protocol version (must be 2).
        version: u16,
        /// Resumed room ID.
        room_id: crate::web_transfer::RoomId,
        /// Same-origin root serving the browser shell.
        base_url: String,
        /// Fresh lease epoch.
        owner_epoch: u64,
    },
}

/// Whether a connection-teardown error is ordinary client behaviour rather than
/// a problem worth an operator's attention (F-3, phase 06.3).
///
/// **Measured:** 718 of 786 warnings in a 3 h staging window were
/// `peer closed connection without sending TLS close_notify` — what every
/// browser and `curl` does when it is finished — and a further 32 were TLS
/// handshake EOFs, which is what a browser's speculative/preconnect sockets do
/// when they are abandoned unused (the same behaviour that made the I-SSH9
/// misroute possible). At WARN they train operators to ignore the log, which is
/// worse than silence: the single genuinely important line in that window (a
/// held-forever subdomain) sat in the same stream.
///
/// The project already holds this principle on the secret path — "benign
/// hole-punch strays are `debug`, never `WARN`" (BUG-S3) — including its
/// explicit instruction not to restore the per-event WARN later. **Do not
/// re-promote these.** A genuinely abnormal termination still warns, because
/// this matches on the error KIND, not on the message text.
pub fn is_benign_disconnect(err: &anyhow::Error) -> bool {
    err.chain()
        .filter_map(|cause| cause.downcast_ref::<std::io::Error>())
        .any(is_benign_io_error)
}

/// The `std::io::Error` half of [`is_benign_disconnect`].
///
/// Kind-based on purpose. rustls reports a missing `close_notify` as
/// `UnexpectedEof` with that message, so matching the kind covers it without
/// pinning a dependency's wording — and it cannot accidentally swallow a
/// protocol or certificate error, which carry different kinds.
pub fn is_benign_io_error(err: &std::io::Error) -> bool {
    matches!(
        err.kind(),
        std::io::ErrorKind::UnexpectedEof
            | std::io::ErrorKind::ConnectionReset
            | std::io::ErrorKind::ConnectionAborted
            | std::io::ErrorKind::BrokenPipe
            | std::io::ErrorKind::NotConnected
    )
}

#[doc(hidden)]
pub trait ControlFrameSummary {
    fn control_frame_summary(&self) -> String;
}

impl ControlFrameSummary for ClientMessage {
    fn control_frame_summary(&self) -> String {
        match self {
            ClientMessage::Authenticate(_) => "Authenticate { tag=<redacted> }".to_string(),
            ClientMessage::Hello(port, options) => {
                format!(
                    "Hello {{ port={}, options={{ {} }} }}",
                    port,
                    options.control_frame_summary()
                )
            }
            ClientMessage::HelloSecret {
                id,
                notes,
                basic_auth,
                carriers,
                ..
            } => {
                format!(
                    "HelloSecret {{ id={}, notes={}, basic_auth={}, carriers={} }}",
                    id,
                    if notes.is_some() { "present" } else { "none" },
                    if *basic_auth { "on" } else { "off" },
                    carriers,
                )
            }
            ClientMessage::ConnectSecret { id, notes, .. } => {
                format!(
                    "ConnectSecret {{ id={}, notes={} }}",
                    id,
                    if notes.is_some() { "present" } else { "none" },
                )
            }
            ClientMessage::UdpCandidates(candidates) => {
                format!("UdpCandidates {{ candidates={:?} }}", candidates)
            }
            ClientMessage::UdpCandidateOffer(offer) => {
                format!("UdpCandidateOffer {{ {} }}", offer.control_frame_summary())
            }
            ClientMessage::UdpStunHintRequest => "UdpStunHintRequest".to_string(),
            ClientMessage::JoinCarrier { .. } => "JoinCarrier { token=<redacted> }".to_string(),
            ClientMessage::TestUdpJoin {
                id,
                candidates,
                summary,
                options,
            } => {
                format!(
                    "TestUdpJoin {{ id={}, candidates={:?}, summary={{ {} }}, options={{ {} }} }}",
                    id,
                    candidates,
                    summary.control_frame_summary(),
                    options.control_frame_summary(),
                )
            }
            ClientMessage::HelloVhost {
                subdomain: _,
                client_id: _,
                notes,
                basic_auth,
                carriers,
                udp,
                webserver_log,
                auto_reconnect,
                ..
            } => {
                format!(
                    "HelloVhost {{ subdomain=<redacted>, client_id=<redacted>, notes={}, basic_auth={}, carriers={}, udp={}, webserver_log={}, auto_reconnect={} }}",
                    if notes.is_some() { "present" } else { "none" },
                    if *basic_auth { "on" } else { "off" },
                    carriers,
                    if *udp { "on" } else { "off" },
                    if *webserver_log { "on" } else { "off" },
                    if *auto_reconnect { "on" } else { "off" },
                )
            }
            ClientMessage::VhostUdpRenew { .. } => {
                "VhostUdpRenew { subdomain=<redacted> }".to_string()
            }
            ClientMessage::PublicUdpRenew { port } => {
                format!("PublicUdpRenew {{ port={} }}", port)
            }
            ClientMessage::HelloVpn {
                id,
                advertised,
                addr,
                notes,
                carriers,
                max_clients,
                ..
            } => {
                format!(
                    "HelloVpn {{ id={}, advertised={:?}, addr={:?}, notes={}, carriers={}, max_clients={} }}",
                    id,
                    advertised,
                    addr,
                    if notes.is_some() { "present" } else { "none" },
                    carriers,
                    max_clients,
                )
            }
            ClientMessage::ConnectVpn {
                id,
                advertised,
                addr,
                notes,
                carriers,
                ..
            } => {
                format!(
                    "ConnectVpn {{ id={}, advertised={:?}, addr={:?}, notes={}, carriers={} }}",
                    id,
                    advertised,
                    addr,
                    if notes.is_some() { "present" } else { "none" },
                    carriers,
                )
            }
            ClientMessage::SecretPathReport { path, reason } => {
                format!(
                    "SecretPathReport {{ path={}, reason={} }}",
                    path,
                    reason.as_deref().unwrap_or("<none>")
                )
            }
            ClientMessage::VpnPathReport { path } => {
                format!("VpnPathReport {{ path={} }}", path)
            }
            ClientMessage::HelloSshJump {
                alias,
                ssh_port,
                notes,
                carriers,
                udp,
                auto_reconnect,
                ..
            } => {
                format!(
                    "HelloSshJump {{ alias={}, ssh_port={}, notes={}, carriers={}, udp={}, auto_reconnect={} }}",
                    alias,
                    ssh_port,
                    if notes.is_some() { "present" } else { "none" },
                    carriers,
                    if *udp { "on" } else { "off" },
                    if *auto_reconnect { "on" } else { "off" },
                )
            }
            ClientMessage::SshJumpUdpRenew { alias } => {
                format!("SshJumpUdpRenew {{ alias={} }}", alias)
            }
            ClientMessage::CreateWebTransferRoom { version, .. } => {
                format!("CreateWebTransferRoom {{ version={version} }}")
            }
            ClientMessage::ResumeWebTransferRoom { room_id, .. } => {
                format!("ResumeWebTransferRoom {{ room={room_id} }}")
            }
            ClientMessage::CloseWebTransferRoom {
                room_id,
                owner_epoch,
            } => {
                format!("CloseWebTransferRoom {{ room={room_id}, epoch={owner_epoch} }}")
            }
            ClientMessage::Heartbeat => "Heartbeat".to_string(),
        }
    }
}

impl ControlFrameSummary for ServerMessage {
    fn control_frame_summary(&self) -> String {
        match self {
            ServerMessage::Challenge(challenge) => {
                format!("Challenge {{ challenge={} }}", challenge)
            }
            ServerMessage::Hello(port) => format!("Hello {{ port={} }}", port),
            ServerMessage::CarrierToken { token: _, extra } => {
                format!("CarrierToken {{ token=<redacted>, extra={} }}", extra)
            }
            ServerMessage::SetCarrierTarget { target } => {
                format!("SetCarrierTarget {{ target={} }}", target)
            }
            ServerMessage::WebTransferRoomCreated {
                room_id,
                owner_epoch,
                ..
            } => {
                format!("WebTransferRoomCreated {{ room={room_id}, epoch={owner_epoch} }}")
            }
            ServerMessage::WebTransferRoomResumed {
                room_id,
                owner_epoch,
                ..
            } => {
                format!("WebTransferRoomResumed {{ room={room_id}, epoch={owner_epoch} }}")
            }
            ServerMessage::Ok => "Ok".to_string(),
            ServerMessage::Heartbeat => "Heartbeat".to_string(),
            ServerMessage::Error(err) => format!("Error {{ message={} }}", err),
            ServerMessage::UdpPunch {
                nonce,
                peer,
                peer_selected_stun,
                tuning,
                peer_id,
                v2,
                path_report,
                peer_cert: _,
            } => {
                format!(
                    "UdpPunch {{ nonce={}, peer={:?}, peer_selected_stun={}, tuning={{ {} }}, peer_id={}, path_report={path_report}, v2={} }}",
                    hex::encode(nonce),
                    peer,
                    peer_selected_stun.as_deref().unwrap_or("<none>"),
                    tuning.control_frame_summary(),
                    peer_id,
                    match v2 {
                        Some(v2) => format!(
                            "{{ generation={}, typed={}, capabilities={:?}, plan={} }}",
                            v2.generation,
                            v2.peer_typed.len(),
                            v2.peer_capabilities,
                            v2.plan
                                .as_ref()
                                .map(|p| p.summary())
                                .unwrap_or_else(|| "<none>".to_string()),
                        ),
                        None => "<none>".to_string(),
                    },
                )
            }
            ServerMessage::UdpStunHint { stun_server } => {
                format!(
                    "UdpStunHint {{ stun_server={} }}",
                    stun_server.as_deref().unwrap_or("<none>")
                )
            }
            ServerMessage::UdpUnavailable => "UdpUnavailable".to_string(),
            ServerMessage::VhostReady { .. } => {
                "VhostReady { http_url=<redacted>, https_url=<redacted> }".to_string()
            }
            ServerMessage::VhostUdp {
                port,
                nonce,
                tuning,
                cert: _,
            } => {
                format!(
                    "VhostUdp {{ port={}, nonce={}, tuning={{ {} }} }}",
                    port,
                    hex::encode(nonce),
                    tuning.control_frame_summary(),
                )
            }
            ServerMessage::PublicUdp {
                port,
                nonce,
                tuning,
                cert: _,
            } => {
                format!(
                    "PublicUdp {{ port={}, nonce={}, tuning={{ {} }} }}",
                    port,
                    hex::encode(nonce),
                    tuning.control_frame_summary(),
                )
            }
            ServerMessage::SshJumpReady { hostname, port } => {
                format!("SshJumpReady {{ hostname={}, port={} }}", hostname, port)
            }
            ServerMessage::SshJumpUdp {
                port,
                nonce: _,
                tuning,
                cert: _,
            } => {
                format!(
                    "SshJumpUdp {{ port={}, nonce=<redacted>, tuning={{ {} }} }}",
                    port,
                    tuning.control_frame_summary(),
                )
            }
            ServerMessage::TestUdpWaiting => "TestUdpWaiting".to_string(),
            ServerMessage::TestUdpStart {
                role,
                nonce,
                peer_candidates,
                peer_summary,
                options,
                tuning,
                adaptive_plan,
                recandidate,
                generation,
            } => {
                format!(
                    "TestUdpStart {{ role={:?}, nonce={}, peer_candidates={:?}, peer_summary={{ {} }}, options={{ {} }}, tuning={{ {} }}, adaptive_plan={}, recandidate={}, generation={} }}",
                    role,
                    hex::encode(nonce),
                    peer_candidates,
                    peer_summary.control_frame_summary(),
                    options.control_frame_summary(),
                    tuning.control_frame_summary(),
                    adaptive_plan.as_ref().map(|plan| plan.summary()).unwrap_or_else(|| "<none>".to_string()),
                    recandidate,
                    generation,
                )
            }
            ServerMessage::VpnReady {
                assigned,
                prefix,
                peer_overlay,
                peer_advertised,
                session_nonce,
                tuning,
                admin_v2,
                carriers,
                ctrl_heartbeat,
            } => {
                format!(
                    "VpnReady {{ assigned={}, prefix={}, peer_overlay={}, peer_advertised={:?}, session_nonce={}, tuning={{ {} }}, admin_v2={}, carriers={}, ctrl_heartbeat={} }}",
                    assigned,
                    prefix,
                    peer_overlay,
                    peer_advertised,
                    hex::encode(session_nonce),
                    tuning.control_frame_summary(),
                    admin_v2,
                    carriers,
                    ctrl_heartbeat,
                )
            }
            ServerMessage::VpnError(msg) => {
                format!("VpnError {{ message={} }}", msg)
            }
            ServerMessage::VpnPeerJoin {
                peer_id,
                peer_overlay,
                peer_advertised,
                session_nonce,
                carriers,
            } => {
                format!(
                    "VpnPeerJoin {{ peer_id={}, peer_overlay={}, peer_advertised={:?}, session_nonce={}, carriers={} }}",
                    peer_id,
                    peer_overlay,
                    peer_advertised,
                    hex::encode(session_nonce),
                    carriers,
                )
            }
            ServerMessage::VpnPeerLeave { peer_id } => {
                format!("VpnPeerLeave {{ peer_id={} }}", peer_id)
            }
            ServerMessage::Warning(msg) => {
                format!("Warning {{ message={} }}", msg)
            }
        }
    }
}

/// Transport stream with JSON frames delimited by null characters.
pub struct Delimited<U> {
    framed: Framed<U, AnyDelimiterCodec>,
    label: &'static str,
}

impl<U: AsyncRead + AsyncWrite + Unpin> Delimited<U> {
    /// Construct a new delimited stream.
    pub fn new(stream: U) -> Self {
        Self::with_label(stream, "control")
    }

    /// Construct a new delimited stream with a log label.
    pub fn with_label(stream: U, label: &'static str) -> Self {
        let codec = AnyDelimiterCodec::new_with_max_length(vec![0], vec![0], MAX_FRAME_LENGTH);
        Self {
            framed: Framed::new(stream, codec),
            label,
        }
    }

    /// Read the next null-delimited JSON instruction from a stream.
    pub async fn recv<T: DeserializeOwned + ControlFrameSummary>(&mut self) -> Result<Option<T>> {
        trace!(
            control = self.label,
            direction = "rx",
            "waiting for control frame"
        );
        if let Some(next_message) = self.framed.next().await {
            let byte_message = next_message.context("frame error, invalid byte length")?;
            let serialized_obj: T =
                serde_json::from_slice(&byte_message).context("unable to parse message")?;
            trace!(
                control = self.label,
                direction = "rx",
                frame = %serialized_obj.control_frame_summary(),
                "control frame received"
            );
            Ok(Some(serialized_obj))
        } else {
            trace!(
                control = self.label,
                direction = "rx",
                frame = "<eof>",
                "control frame closed"
            );
            Ok(None)
        }
    }

    /// Read the next null-delimited JSON instruction, with a default timeout.
    ///
    /// This is useful for parsing the initial message of a stream for handshake or
    /// other protocol purposes, where we do not want to wait indefinitely.
    pub async fn recv_timeout<T: DeserializeOwned + ControlFrameSummary>(
        &mut self,
    ) -> Result<Option<T>> {
        timeout(NETWORK_TIMEOUT, self.recv())
            .await
            .context("timed out waiting for initial message")?
    }

    /// Send a null-terminated JSON instruction on a stream.
    pub async fn send<T: Serialize + ControlFrameSummary>(&mut self, msg: T) -> Result<()> {
        trace!(
            control = self.label,
            direction = "tx",
            frame = %msg.control_frame_summary(),
            "control frame sent"
        );
        self.framed.send(serde_json::to_string(&msg)?).await?;
        Ok(())
    }

    /// Consume this object, returning current buffers and the inner transport.
    pub fn into_parts(self) -> FramedParts<U, AnyDelimiterCodec> {
        self.framed.into_parts()
    }
}

#[cfg(test)]
mod tests {

    /// F-3 / phase 06.3. The classification has to hold for the exact error
    /// that flooded the log (rustls reports a missing `close_notify` as
    /// `UnexpectedEof`) AND has to leave a genuine failure alone, or the demote
    /// would hide real problems instead of the noise.
    #[test]
    fn benign_disconnects_are_recognized_and_real_failures_are_not() {
        use std::io::{Error, ErrorKind};

        // What 718 of 786 staging warnings actually were.
        let close_notify = Error::new(
            ErrorKind::UnexpectedEof,
            "peer closed connection without sending TLS close_notify",
        );
        assert!(is_benign_io_error(&close_notify));
        for kind in [
            ErrorKind::UnexpectedEof,
            ErrorKind::ConnectionReset,
            ErrorKind::ConnectionAborted,
            ErrorKind::BrokenPipe,
            ErrorKind::NotConnected,
        ] {
            assert!(
                is_benign_io_error(&Error::new(kind, "peer went away")),
                "{kind:?} is ordinary client behaviour"
            );
        }

        // A certificate or protocol failure must still reach an operator.
        for kind in [
            ErrorKind::InvalidData,
            ErrorKind::PermissionDenied,
            ErrorKind::TimedOut,
            ErrorKind::Other,
        ] {
            assert!(
                !is_benign_io_error(&Error::new(kind, "bad certificate")),
                "{kind:?} must keep warning"
            );
        }

        // And it must survive being wrapped in context, which is how these
        // errors actually arrive at the log site.
        let wrapped = anyhow::Error::new(close_notify).context("relaying vhost response");
        assert!(is_benign_disconnect(&wrapped));
        let real = anyhow::Error::new(Error::new(ErrorKind::InvalidData, "bad record mac"))
            .context("relaying vhost response");
        assert!(!is_benign_disconnect(&real));
        // An error with no io cause at all is not benign by default.
        assert!(!is_benign_disconnect(&anyhow::anyhow!("no live carrier")));
    }
    use super::*;
    use tokio::net::TcpListener;

    const MIB: u64 = 1024 * 1024;

    /// The ratio is the whole point of the derivation: a profile that drifts
    /// off it reintroduces the carriers=1 stall (small ratio) or regresses
    /// single-stream throughput (large one).
    #[test]
    fn budget_profiles_preserve_the_connection_to_stream_ratio() {
        for budget_mib in [16u64, 64, 256, 512, 1024, 4096, 65536] {
            for carriers in [1u32, 2, 4, 8, 16] {
                let plan = UdpDirectTuning::from_memory_budget(budget_mib * MIB, carriers);
                let t = plan.tuning;
                assert_eq!(
                    t.connection_receive_window / DIRECT_WINDOW_RATIO,
                    t.stream_receive_window,
                    "budget {budget_mib} MiB, carriers {carriers}"
                );
                assert!(
                    t.stream_receive_window >= MIN_DIRECT_STREAM_RECEIVE_WINDOW,
                    "stream window fell below the floor at budget {budget_mib} MiB"
                );
                assert!(
                    t.connection_receive_window <= DIRECT_QUIC_CONNECTION_RECEIVE_WINDOW,
                    "a generous budget must not inflate the window past the tested default"
                );
                assert!(plan.direct_slots >= 1);
            }
        }
    }

    /// The bound an operator is buying: slots x connection window never
    /// exceeds the budget, which is what makes the worst case a number.
    #[test]
    fn budget_aggregate_never_exceeds_the_budget() {
        for budget_mib in [16u64, 48, 100, 256, 700, 1024, 3000] {
            let plan = UdpDirectTuning::from_memory_budget(budget_mib * MIB, 4);
            let aggregate = plan.direct_slots as u64 * plan.tuning.connection_receive_window as u64;
            assert!(
                aggregate <= budget_mib * MIB || plan.shortfall.is_some(),
                "budget {budget_mib} MiB admitted {aggregate} bytes with no shortfall reported"
            );
        }
    }

    #[test]
    fn budget_divides_across_carriers_so_one_tunnel_fits() {
        // 512 MiB over 4 carriers: 128 MiB per connection, 8 MiB per stream,
        // exactly 4 slots — one full-carrier tunnel fills the budget and a
        // second tunnel relays.
        let plan = UdpDirectTuning::from_memory_budget(512 * MIB, 4);
        assert_eq!(plan.tuning.connection_receive_window as u64, 128 * MIB);
        assert_eq!(plan.tuning.stream_receive_window as u64, 8 * MIB);
        assert_eq!(plan.tuning.send_window, 128 * MIB);
        assert_eq!(plan.direct_slots, 4);
        assert_eq!(plan.shortfall, None);
    }

    #[test]
    fn generous_budget_keeps_default_windows_and_buys_slots_instead() {
        // 4 GiB over 4 carriers would compute a 1 GiB window; the clamp keeps
        // the tested 256 MiB default and spends the rest on concurrency.
        let plan = UdpDirectTuning::from_memory_budget(4096 * MIB, 4);
        assert_eq!(
            plan.tuning.connection_receive_window,
            DIRECT_QUIC_CONNECTION_RECEIVE_WINDOW
        );
        assert_eq!(
            plan.tuning.stream_receive_window,
            DIRECT_QUIC_STREAM_RECEIVE_WINDOW
        );
        assert_eq!(plan.direct_slots, 16);
        assert_eq!(plan.shortfall, None);
    }

    /// `--udp-memory-budget` buys concurrency by SHRINKING the per-stream
    /// window, which is a throughput fact the carrier-count shortfall does not
    /// carry — and the divisor is `--max-carriers`, an operator-set number
    /// whose effect on single-stream bandwidth nothing announced.
    ///
    /// Found in the field on 2026-09-12: staging ran `--udp-memory-budget
    /// 512MB` with `--max-carriers 1024`, so `budget / carriers` was 512 KiB —
    /// below the 16 MiB floor — and `/admin/api/v1/config` published
    /// `udp_stream_receive_window = 1MiB`, 16x under the tested default. A
    /// paired `bore test-udp` at 19.13 ms RTT then measured ONE direct stream
    /// at 376.79 Mbit/s against the `1 MiB / 19.13 ms` = 438 Mbit/s ceiling
    /// (86 % of it, the rest being window-update turnaround), with quinn
    /// reporting `loss 0 pkts` and `cwnd 10.31 MiB` — ten times the window it
    /// was allowed to use — and called the direct path SLOWER than the TCP
    /// relay on the same host pair. The operator had been warned about
    /// carriers and not about this.
    #[test]
    fn a_budget_divided_by_the_carrier_cap_decides_the_stream_window() {
        // Staging's own shape: the divisor, not the budget, chose the window.
        let staging = UdpDirectTuning::from_memory_budget(512 * MIB, 1024);
        assert!(
            staging.window_at_floor,
            "the clamp chose the window, not the budget"
        );
        assert_eq!(staging.tuning.connection_receive_window as u64, 16 * MIB);
        assert_eq!(staging.tuning.stream_receive_window as u64, MIB);
        assert_eq!(staging.direct_slots, 32);

        // The SHIPPED default is 16 carriers, and it is the case that shows why
        // the advisory cannot be gated on the floor alone: 512 MiB / 16 is
        // 32 MiB, comfortably off the floor, and the stream window is still an
        // eighth of the default.
        let shipped = UdpDirectTuning::from_memory_budget(512 * MIB, 16);
        assert!(!shipped.window_at_floor);
        assert_eq!(shipped.tuning.connection_receive_window as u64, 32 * MIB);
        assert_eq!(shipped.tuning.stream_receive_window as u64, 2 * MIB);
        assert!(shipped.tuning.stream_receive_window < DIRECT_QUIC_STREAM_RECEIVE_WINDOW);

        // The remedy the advisory names must actually work: a smaller carrier
        // ceiling lifts the window with the SAME budget.
        let fixed = UdpDirectTuning::from_memory_budget(512 * MIB, 8);
        assert!(!fixed.window_at_floor);
        assert_eq!(fixed.tuning.connection_receive_window as u64, 64 * MIB);
        assert_eq!(fixed.tuning.stream_receive_window as u64, 4 * MIB);

        // And the other remedy: `carriers x 256 MiB` is exactly the budget that
        // reaches the tested default, which is the figure the advisory prints.
        let ample = UdpDirectTuning::from_memory_budget(16 * 256 * MIB, 16);
        assert!(!ample.window_at_floor);
        assert_eq!(
            ample.tuning.stream_receive_window,
            DIRECT_QUIC_STREAM_RECEIVE_WINDOW
        );
    }

    /// A budget too small to hold every carrier is honoured, not silently
    /// widened — but it must say so, because the operator's `--carriers 8`
    /// tunnel will relay most of its carriers.
    #[test]
    fn budget_below_the_carrier_count_reports_a_shortfall() {
        let plan = UdpDirectTuning::from_memory_budget(64 * MIB, 8);
        assert_eq!(plan.tuning.connection_receive_window as u64, 16 * MIB);
        assert_eq!(plan.tuning.stream_receive_window as u64, MIB);
        assert_eq!(plan.direct_slots, 4);
        assert_eq!(
            plan.shortfall,
            Some(UdpBudgetShortfall::BelowCarrierCount {
                max_carriers: 8,
                slots: 4
            })
        );
    }

    /// Smaller than one floor-sized window: one connection is still admitted
    /// (refusing every direct connection would be a worse failure than
    /// exceeding a tiny budget), and the overshoot is reported.
    #[test]
    fn budget_below_one_connection_admits_one_and_reports_it() {
        let plan = UdpDirectTuning::from_memory_budget(4 * MIB, 4);
        assert_eq!(plan.direct_slots, 1);
        assert_eq!(
            plan.shortfall,
            Some(UdpBudgetShortfall::BelowOneConnection {
                per_connection: 16 * MIB
            })
        );
    }

    #[test]
    fn worst_case_per_tunnel_is_carriers_times_the_connection_window() {
        let t = UdpDirectTuning::default();
        assert_eq!(t.worst_case_per_tunnel(4), 1024 * MIB);
        assert_eq!(t.worst_case_per_tunnel(1), 256 * MIB);
        // A zero carrier count is nonsense; treat it as one rather than
        // reporting a worst case of zero.
        assert_eq!(t.worst_case_per_tunnel(0), 256 * MIB);
    }

    #[tokio::test]
    async fn tune_tcp_sets_nodelay_and_keepalive() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let stream = TcpStream::connect(addr).await.unwrap();
        tune_tcp(&stream);
        assert!(stream.nodelay().unwrap(), "TCP_NODELAY must be set");
        assert!(
            SockRef::from(&stream).keepalive().unwrap(),
            "SO_KEEPALIVE must be set"
        );
    }

    #[test]
    fn t_wire_secret_default_compat() {
        // D3/I-1: a legacy ConnectSecret carrying only `id`+`notes` must still
        // deserialize on a new server, with every added display field defaulting.
        let msg: ClientMessage =
            serde_json::from_str(r#"{"ConnectSecret":{"id":"db","notes":null}}"#)
                .expect("legacy ConnectSecret must still deserialize");
        match msg {
            ClientMessage::ConnectSecret {
                id,
                carriers,
                auto_reconnect,
                udp,
                local_proxy_port,
                nat_udp_preferred_port,
                upnp,
                try_port_prediction,
                carrier,
                ..
            } => {
                assert_eq!(id, "db");
                assert_eq!(carriers, 0);
                assert!(!auto_reconnect);
                assert!(!udp);
                assert_eq!(local_proxy_port, 0);
                assert_eq!(nat_udp_preferred_port, 0);
                assert!(!upnp);
                assert!(!try_port_prediction);
                assert!(!carrier, "legacy ConnectSecret must default carrier=false");
            }
            other => panic!("unexpected message: {other:?}"),
        }

        // A legacy HelloSecret (id/notes/basic_auth/carriers only) likewise.
        let msg: ClientMessage = serde_json::from_str(
            r#"{"HelloSecret":{"id":"db","notes":null,"basic_auth":false,"carriers":2}}"#,
        )
        .expect("legacy HelloSecret must still deserialize");
        match msg {
            ClientMessage::HelloSecret {
                quic_cert: None,
                id,
                carriers,
                udp,
                auto_reconnect,
                webserver_log,
                max_conns,
                local_host,
                ..
            } => {
                assert_eq!(id, "db");
                assert_eq!(carriers, 2);
                assert!(!udp);
                assert!(!auto_reconnect);
                assert!(!webserver_log);
                assert_eq!(max_conns, 0);
                assert_eq!(local_host, None);
            }
            other => panic!("unexpected message: {other:?}"),
        }

        // Round-trip a fully-populated ConnectSecret survives.
        let full = ClientMessage::ConnectSecret {
            ctrl_heartbeat_ms: 0,
            client_version: String::new(),
            id: "db".into(),
            notes: Some("n".into()),
            carriers: 4,
            auto_reconnect: true,
            udp: true,
            local_proxy_port: 5432,
            nat_udp_preferred_port: 443,
            nat_udp_release_timeout: 30,
            stun_server: Some("stun.example:3478".into()),
            upnp: true,
            try_port_prediction: true,
            carrier: true,
        };
        let back: ClientMessage =
            serde_json::from_str(&serde_json::to_string(&full).unwrap()).unwrap();
        match back {
            ClientMessage::ConnectSecret {
                carriers,
                local_proxy_port,
                nat_udp_preferred_port,
                carrier,
                ..
            } => {
                assert_eq!(carriers, 4);
                assert_eq!(local_proxy_port, 5432);
                assert_eq!(nat_udp_preferred_port, 443);
                assert!(carrier, "carrier flag must round-trip on the wire");
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn old_client_and_server_message_fixtures_are_byte_identical() {
        // Appending web-transfer variants must not alter one byte of the old
        // wire: these literals pin the historical encodings exactly.
        assert_eq!(
            serde_json::to_string(&ClientMessage::Heartbeat).unwrap(),
            r#""Heartbeat""#
        );
        assert_eq!(
            serde_json::to_string(&ServerMessage::Heartbeat).unwrap(),
            r#""Heartbeat""#
        );
        assert_eq!(
            serde_json::to_string(&ServerMessage::Ok).unwrap(),
            r#""Ok""#
        );
        assert_eq!(
            serde_json::to_string(&ServerMessage::Error("boom".to_string())).unwrap(),
            r#"{"Error":"boom"}"#
        );
        assert_eq!(
            serde_json::to_string(&ClientMessage::JoinCarrier {
                token: "t".to_string()
            })
            .unwrap(),
            r#"{"JoinCarrier":{"token":"t"}}"#
        );
        // And the old literals still decode to the old variants.
        let msg: ClientMessage = serde_json::from_str(r#""Heartbeat""#).unwrap();
        assert!(matches!(msg, ClientMessage::Heartbeat));
        let msg: ServerMessage = serde_json::from_str(r#""Ok""#).unwrap();
        assert!(matches!(msg, ServerMessage::Ok));
    }

    #[test]
    fn new_owner_variants_are_appended_and_round_trip() {
        let room_id = crate::web_transfer::RoomId::from_bytes([0xabu8; 16]);
        let owner_token = crate::web_transfer::OwnerToken::from_bytes([0xcdu8; 32]);
        let create = ClientMessage::CreateWebTransferRoom {
            ctrl_heartbeat_ms: 0,
            version: 2,
            room_id,
            member_token_hash: [1u8; 32],
            owner_token_hash: [2u8; 32],
            relay_only: false,
        };
        let json = serde_json::to_string(&create).unwrap();
        assert!(json.starts_with(r#"{"CreateWebTransferRoom":{"#), "{json}");
        let back: ClientMessage = serde_json::from_str(&json).unwrap();
        assert_eq!(serde_json::to_string(&back).unwrap(), json);

        let resume = ClientMessage::ResumeWebTransferRoom {
            ctrl_heartbeat_ms: 0,
            version: 2,
            room_id,
            owner_token,
        };
        let json = serde_json::to_string(&resume).unwrap();
        // IDs and tokens ride as canonical lowercase hex, never byte arrays.
        assert!(json.contains(&"ab".repeat(16)), "{json}");
        assert!(json.contains(&"cd".repeat(32)), "{json}");
        let back: ClientMessage = serde_json::from_str(&json).unwrap();
        assert_eq!(serde_json::to_string(&back).unwrap(), json);

        let close = ClientMessage::CloseWebTransferRoom {
            room_id,
            owner_epoch: 3,
        };
        let json = serde_json::to_string(&close).unwrap();
        let back: ClientMessage = serde_json::from_str(&json).unwrap();
        assert_eq!(serde_json::to_string(&back).unwrap(), json);

        for (msg, tag) in [
            (
                ServerMessage::WebTransferRoomCreated {
                    version: 2,
                    room_id,
                    base_url: "https://files.example.com".to_string(),
                    owner_epoch: 0,
                    relay_only: false,
                },
                "WebTransferRoomCreated",
            ),
            (
                ServerMessage::WebTransferRoomResumed {
                    version: 2,
                    room_id,
                    base_url: "https://files.example.com".to_string(),
                    owner_epoch: 1,
                },
                "WebTransferRoomResumed",
            ),
        ] {
            let json = serde_json::to_string(&msg).unwrap();
            assert!(json.starts_with(&format!(r#"{{"{tag}":{{"#)), "{json}");
            let back: ServerMessage = serde_json::from_str(&json).unwrap();
            assert_eq!(serde_json::to_string(&back).unwrap(), json);
        }
    }

    #[test]
    fn create_v2_round_trips_with_required_room_id() {
        let create = ClientMessage::CreateWebTransferRoom {
            ctrl_heartbeat_ms: 0,
            version: 2,
            room_id: crate::web_transfer::RoomId::from_bytes([0xabu8; 16]),
            member_token_hash: [1u8; 32],
            owner_token_hash: [2u8; 32],
            relay_only: false,
        };
        let json = serde_json::to_string(&create).unwrap();
        assert!(json.contains(&"ab".repeat(16)), "{json}");
        let decoded: ClientMessage = serde_json::from_str(&json).unwrap();
        assert_eq!(serde_json::to_string(&decoded).unwrap(), json);
    }

    #[test]
    fn owner_liveness_field_defaults_and_round_trips() {
        // An old CLI omits `ctrl_heartbeat_ms`: it must read as 0 (declares
        // nothing), on both owner open messages.
        let room = "ab".repeat(16);
        let create: ClientMessage = serde_json::from_str(&format!(
            r#"{{"CreateWebTransferRoom":{{"version":2,"room_id":"{room}","member_token_hash":{h},"owner_token_hash":{h}}}}}"#,
            h = serde_json::to_string(&[1u8; 32]).unwrap()
        ))
        .unwrap();
        assert!(matches!(
            create,
            ClientMessage::CreateWebTransferRoom {
                ctrl_heartbeat_ms: 0,
                ..
            }
        ));
        let resume: ClientMessage = serde_json::from_str(&format!(
            r#"{{"ResumeWebTransferRoom":{{"version":2,"room_id":"{room}","owner_token":"{}"}}}}"#,
            "cd".repeat(32)
        ))
        .unwrap();
        assert!(matches!(
            resume,
            ClientMessage::ResumeWebTransferRoom {
                ctrl_heartbeat_ms: 0,
                ..
            }
        ));
        // A declared value survives the round trip.
        for msg in [
            ClientMessage::CreateWebTransferRoom {
                version: 2,
                room_id: crate::web_transfer::RoomId::from_bytes([0xabu8; 16]),
                member_token_hash: [1u8; 32],
                owner_token_hash: [2u8; 32],
                relay_only: false,
                ctrl_heartbeat_ms: 2000,
            },
            ClientMessage::ResumeWebTransferRoom {
                version: 2,
                room_id: crate::web_transfer::RoomId::from_bytes([0xabu8; 16]),
                owner_token: crate::web_transfer::OwnerToken::from_bytes([0xcdu8; 32]),
                ctrl_heartbeat_ms: 2000,
            },
        ] {
            let json = serde_json::to_string(&msg).unwrap();
            assert!(json.contains(r#""ctrl_heartbeat_ms":2000"#), "{json}");
            let back: ClientMessage = serde_json::from_str(&json).unwrap();
            assert_eq!(serde_json::to_string(&back).unwrap(), json);
        }
    }

    #[test]
    fn missing_room_id_does_not_deserialize() {
        let mut value = serde_json::to_value(ClientMessage::CreateWebTransferRoom {
            ctrl_heartbeat_ms: 0,
            version: 2,
            room_id: crate::web_transfer::RoomId::from_bytes([0xabu8; 16]),
            member_token_hash: [1u8; 32],
            owner_token_hash: [2u8; 32],
            relay_only: false,
        })
        .unwrap();
        value
            .get_mut("CreateWebTransferRoom")
            .and_then(serde_json::Value::as_object_mut)
            .expect("create object")
            .remove("room_id");
        assert!(serde_json::from_value::<ClientMessage>(value).is_err());
    }

    #[test]
    fn hello_vhost_old_wire_defaults_backend_tls_off() {
        // I-2: a legacy HelloVhost that predates the backend-TLS fields must still
        // deserialize, with `backend_tls`/`backend_tls_sni` reading as their
        // defaults (off / none) rather than failing.
        let msg: ClientMessage = serde_json::from_str(
            r#"{"HelloVhost":{"subdomain":"app","client_id":"c","notes":null,"basic_auth":false}}"#,
        )
        .expect("legacy HelloVhost must still deserialize");
        match msg {
            ClientMessage::HelloVhost {
                subdomain,
                backend_tls,
                backend_tls_sni,
                ..
            } => {
                assert_eq!(subdomain, "app");
                assert!(!backend_tls, "missing backend_tls defaults to false");
                assert_eq!(backend_tls_sni, None);
            }
            other => panic!("unexpected message: {other:?}"),
        }
    }

    #[test]
    fn hello_vhost_backend_tls_serde_roundtrip() {
        // The new fields survive a full serialize/deserialize round-trip.
        let full = ClientMessage::HelloVhost {
            ctrl_heartbeat_ms: 0,
            client_version: String::new(),
            subdomain: "app".into(),
            client_id: "c".into(),
            notes: None,
            basic_auth: false,
            carriers: 0,
            udp: false,
            webserver_log: false,
            auto_reconnect: false,
            local_host: Some("localhost".into()),
            local_port: 3005,
            https_policy: None,
            backend_tls: true,
            backend_tls_sni: Some("app.internal".into()),
            ctrl_heartbeat: false,
            auto_carriers: false,
        };
        let back: ClientMessage =
            serde_json::from_str(&serde_json::to_string(&full).unwrap()).unwrap();
        match back {
            ClientMessage::HelloVhost {
                backend_tls,
                backend_tls_sni,
                ..
            } => {
                assert!(backend_tls, "backend_tls must round-trip on the wire");
                assert_eq!(backend_tls_sni.as_deref(), Some("app.internal"));
            }
            other => panic!("unexpected message: {other:?}"),
        }
    }

    #[test]
    fn hello_vhost_ctrl_heartbeat_roundtrips_and_defaults_false() {
        // DEC-VE2 wire contract. Two halves, and the FIRST is the one that
        // matters: a provider running an older binary omits `ctrl_heartbeat`, so
        // it must deserialize as `false` and the server must never reap it.
        // Reading a missing field as `true` would make every legacy vhost tunnel
        // reapable and kill healthy idle ones every `vhost_ctrl_timeout`.
        let legacy =
            r#"{"HelloVhost":{"subdomain":"app","client_id":"c","notes":null,"basic_auth":false}}"#;
        match serde_json::from_str::<ClientMessage>(legacy)
            .expect("a legacy HelloVhost must still deserialize")
        {
            ClientMessage::HelloVhost {
                ctrl_heartbeat,
                auto_carriers,
                subdomain,
                ..
            } => {
                assert_eq!(subdomain, "app");
                assert!(
                    !ctrl_heartbeat,
                    "a client that omits ctrl_heartbeat must read as false, or the \
                     server would reap a provider that cannot send heartbeats"
                );
                assert!(
                    !auto_carriers,
                    "a client that omits auto_carriers must read as false, or the \
                     server would send it a SetCarrierTarget it cannot deserialize"
                );
            }
            other => panic!("unexpected message: {other:?}"),
        }

        // And the capability survives a round-trip when it IS declared.
        let full = ClientMessage::HelloVhost {
            ctrl_heartbeat_ms: 0,
            client_version: String::new(),
            subdomain: "app".into(),
            client_id: "c".into(),
            notes: None,
            basic_auth: false,
            carriers: 0,
            udp: false,
            webserver_log: false,
            auto_reconnect: false,
            local_host: None,
            local_port: 0,
            https_policy: None,
            backend_tls: false,
            backend_tls_sni: None,
            ctrl_heartbeat: true,
            auto_carriers: true,
        };
        match serde_json::from_str::<ClientMessage>(&serde_json::to_string(&full).unwrap()).unwrap()
        {
            ClientMessage::HelloVhost {
                ctrl_heartbeat,
                auto_carriers,
                ..
            } => {
                assert!(ctrl_heartbeat, "ctrl_heartbeat must round-trip on the wire");
                assert!(
                    auto_carriers,
                    "auto_carriers must round-trip on the wire; it is what gates \
                     the server->client SetCarrierTarget message"
                );
            }
            other => panic!("unexpected message: {other:?}"),
        }
    }

    #[test]
    fn tunnelopts_compat_missing_new_fields_default() {
        // I-COMPAT (D4): an old client omits `carriers`/`udp`/`auto_reconnect`;
        // a new server must read them as their defaults rather than failing.
        let opts: TunnelOptions = serde_json::from_str(
            r#"{"https":true,"force_https":false,"basic_auth":null,"notes":null}"#,
        )
        .expect("legacy TunnelOptions must still deserialize");
        assert!(opts.https);
        assert_eq!(opts.carriers, 0);
        assert!(!opts.udp);
        assert!(
            !opts.auto_reconnect,
            "missing auto_reconnect defaults to false"
        );
        assert!(
            !opts.ctrl_heartbeat,
            "a legacy client that cannot beat must read as ctrl_heartbeat=false, \
             so the server never applies the public reap deadline to it (DEC-VE2)"
        );

        // Round-trip with the new field set survives.
        let full = TunnelOptions {
            ctrl_heartbeat_ms: 0,
            client_version: String::new(),
            preferred_port: None,
            https: true,
            force_https: true,
            basic_auth: None,
            notes: None,
            carriers: 4,
            udp: true,
            auto_reconnect: true,
            webserver_log: false,
            max_conns: 0,
            local_host: None,
            local_port: 0,
            https_policy: None,
            ctrl_heartbeat: true,
        };
        let json = serde_json::to_string(&full).unwrap();
        let back: TunnelOptions = serde_json::from_str(&json).unwrap();
        assert!(back.auto_reconnect);
        assert_eq!(back.carriers, 4);
        assert!(back.ctrl_heartbeat);
    }

    /// Plan 005 (D3/D7) wire contract: every new liveness field reads as
    /// "undeclared" when an older peer omits it, and survives a round trip.
    /// Reading a missing `ctrl_heartbeat_ms` as anything but 0 would make every
    /// legacy client transport-reapable, killing healthy idle tunnels.
    #[test]
    fn tunnel_options_new_fields_default_when_absent() {
        let legacy: TunnelOptions = serde_json::from_str(
            r#"{"https":false,"force_https":false,"basic_auth":null,"notes":null,"ctrl_heartbeat":true}"#,
        )
        .unwrap();
        assert_eq!(legacy.ctrl_heartbeat_ms, 0);
        assert_eq!(legacy.preferred_port, None);

        let full = TunnelOptions {
            ctrl_heartbeat_ms: 5_000,
            preferred_port: Some(40_123),
            ..TunnelOptions::default()
        };
        let back: TunnelOptions =
            serde_json::from_str(&serde_json::to_string(&full).unwrap()).unwrap();
        assert_eq!(back.ctrl_heartbeat_ms, 5_000);
        assert_eq!(back.preferred_port, Some(40_123));
    }

    /// Extract `ctrl_heartbeat_ms` from any registration that carries it.
    fn declared_ms(msg: &ClientMessage) -> u32 {
        match msg {
            ClientMessage::HelloVhost {
                ctrl_heartbeat_ms, ..
            }
            | ClientMessage::HelloSecret {
                quic_cert: None,
                ctrl_heartbeat_ms,
                ..
            }
            | ClientMessage::ConnectSecret {
                ctrl_heartbeat_ms, ..
            }
            | ClientMessage::HelloSshJump {
                ctrl_heartbeat_ms, ..
            } => *ctrl_heartbeat_ms,
            other => panic!("not a registration: {other:?}"),
        }
    }

    /// Legacy JSON (no `ctrl_heartbeat_ms`) for each registration, as an
    /// older client writes it.
    const LEGACY_REGISTRATIONS: &[&str] = &[
        r#"{"HelloVhost":{"subdomain":"app","client_id":"c","notes":null,"basic_auth":false}}"#,
        r#"{"HelloSecret":{"id":"db","notes":null,"basic_auth":false}}"#,
        r#"{"ConnectSecret":{"id":"db","notes":null}}"#,
        r#"{"HelloSshJump":{"alias":"box","ssh_port":22,"notes":null}}"#,
    ];

    #[test]
    fn hello_vhost_ctrl_heartbeat_ms_defaults_zero() {
        let msg: ClientMessage = serde_json::from_str(LEGACY_REGISTRATIONS[0]).unwrap();
        assert_eq!(declared_ms(&msg), 0);
    }

    #[test]
    fn hello_secret_ctrl_heartbeat_ms_defaults_zero() {
        let msg: ClientMessage = serde_json::from_str(LEGACY_REGISTRATIONS[1]).unwrap();
        assert_eq!(declared_ms(&msg), 0);
    }

    #[test]
    fn connect_secret_ctrl_heartbeat_ms_defaults_zero() {
        let msg: ClientMessage = serde_json::from_str(LEGACY_REGISTRATIONS[2]).unwrap();
        assert_eq!(declared_ms(&msg), 0);
    }

    #[test]
    fn hello_ssh_jump_ctrl_heartbeat_ms_defaults_zero() {
        let msg: ClientMessage = serde_json::from_str(LEGACY_REGISTRATIONS[3]).unwrap();
        assert_eq!(declared_ms(&msg), 0);
    }

    /// A declared interval survives the wire for every registration, and an
    /// OLD peer that ignores unknown fields still reads the rest (no
    /// `deny_unknown_fields` anywhere on these types).
    #[test]
    fn registration_ctrl_heartbeat_ms_roundtrips() {
        for legacy in LEGACY_REGISTRATIONS {
            let mut value: serde_json::Value = serde_json::from_str(legacy).unwrap();
            let body = value.as_object_mut().unwrap().values_mut().next().unwrap();
            body["ctrl_heartbeat_ms"] = serde_json::json!(5_000);
            let msg: ClientMessage = serde_json::from_value(value).unwrap();
            assert_eq!(declared_ms(&msg), 5_000, "{legacy}");
            let back: ClientMessage =
                serde_json::from_str(&serde_json::to_string(&msg).unwrap()).unwrap();
            assert_eq!(declared_ms(&back), 5_000, "{legacy}");
        }
    }

    #[test]
    fn udp_punch_defaults_missing_peer_selected_stun() {
        let msg: ServerMessage = serde_json::from_str(
            r#"{"UdpPunch":{"nonce":[0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0],"peer":["127.0.0.1:3478"]}}"#,
        )
        .unwrap();
        match msg {
            ServerMessage::UdpPunch {
                peer_cert: None,
                nonce,
                peer,
                peer_selected_stun,
                tuning,
                peer_id: _,
                v2,
                path_report,
            } => {
                // S-1 wire compatibility: an OLD server's frame carries no
                // `path_report`, so a new consumer must read `false` and stay
                // silent — sending `SecretPathReport` to a server that cannot
                // decode the variant is a hard control-loop error.
                assert!(
                    !path_report,
                    "a legacy UdpPunch frame must not enable path reporting"
                );
                assert_eq!(nonce, [0; UDP_NONCE_LEN]);
                assert_eq!(peer, vec!["127.0.0.1:3478".parse().unwrap()]);
                assert_eq!(peer_selected_stun, None);
                assert_eq!(tuning, UdpDirectTuning::default());
                assert!(v2.is_none(), "old frame must decode with v2 = None");
            }
            other => panic!("unexpected message: {other:?}"),
        }
    }

    /// Wire matrix old/new (Fase 1): an old-format offer (plain address list
    /// only) decodes with empty v2 fields; a v2 offer round-trips; and a v2
    /// offer serialized then read by an "old" decoder still exposes the legacy
    /// list (serde_json ignores unknown struct fields).
    #[test]
    fn udp_offer_v2_wire_matrix() {
        // old client → new server
        let old: UdpCandidateOffer = serde_json::from_str(
            r#"{"candidates":["198.51.100.1:4000"],"selected_stun":"s:3478","peer_id":0}"#,
        )
        .unwrap();
        assert_eq!(old.candidates.len(), 1);
        assert!(old.typed_candidates.is_empty());
        assert_eq!(old.generation, 0);
        assert!(old.capabilities.is_empty());
        assert!(old.profile_hint.is_none());
        assert!(old.profile.is_none());

        // new → new roundtrip
        let full = UdpCandidateOffer {
            candidates: vec!["198.51.100.1:4000".parse().unwrap()],
            selected_stun: Some("s:3478".into()),
            peer_id: 3,
            typed_candidates: vec![UdpTypedCandidate {
                addr: "198.51.100.1:4000".parse().unwrap(),
                kind: UdpCandidateKind::Reflexive,
                priority: 800,
            }],
            generation: 2,
            capabilities: vec![UDP_CAP_CANDIDATE_V2.to_string()],
            profile_hint: Some("cone".into()),
            profile: Some(UdpNatProfile {
                mapping: UdpNatMapping::Eim,
                filtering: UdpNatFiltering::Unknown,
                port_preserved: Some(true),
                observations: 2,
                filtering_probe: Some(UdpFilterProbe::AddressAndPortDependent),
            }),
        };
        let json = serde_json::to_string(&full).unwrap();
        let back: UdpCandidateOffer = serde_json::from_str(&json).unwrap();
        assert_eq!(back.typed_candidates, full.typed_candidates);
        assert_eq!(back.generation, 2);
        assert_eq!(back.capabilities, full.capabilities);
        assert_eq!(back.profile_hint.as_deref(), Some("cone"));
        assert_eq!(back.profile, full.profile);
        // The legacy list is intact inside the v2 frame (old server reads it).
        assert_eq!(back.candidates, full.candidates);

        // A profile-less offer must not even carry the `profile` key, so a
        // legacy pair's frame stays byte-identical (Fase 3 zero-regression).
        let no_profile = UdpCandidateOffer {
            profile: None,
            ..full.clone()
        };
        let json = serde_json::to_string(&no_profile).unwrap();
        assert!(
            !json.contains("\"profile\""),
            "profile key must be absent when None: {json}"
        );
    }

    /// The WORST-CASE control frame — an `UdpPunch` whose v2 rider carries the
    /// full 16-candidate list (legacy + typed), capabilities, and an adaptive
    /// plan — must fit `MAX_FRAME_LENGTH` with headroom. Fase-3 regression
    /// pin: the old 1024-byte cap silently broke UDP negotiation ("frame
    /// error, invalid byte length") once port prediction pushed the rider
    /// past it.
    #[test]
    fn udp_punch_worst_case_fits_frame_limit() {
        let addr =
            |i: u16| -> SocketAddr { format!("203.111.222.133:{}", 40_000 + i).parse().unwrap() };
        let peers: Vec<SocketAddr> = (0..16).map(addr).collect();
        let msg = ServerMessage::UdpPunch {
            peer_cert: None,
            nonce: [255; UDP_NONCE_LEN],
            peer: peers.clone(),
            peer_selected_stun: Some("stun.some-long-hostname.example.com:3478".into()),
            tuning: UdpDirectTuning::default(),
            peer_id: u32::MAX,
            path_report: true,
            v2: Some(UdpPunchV2 {
                generation: u32::MAX,
                peer_typed: peers
                    .iter()
                    .map(|&addr| UdpTypedCandidate {
                        addr,
                        kind: UdpCandidateKind::RouterMapped,
                        priority: u32::MAX,
                    })
                    .collect(),
                peer_capabilities: vec![
                    UDP_CAP_CANDIDATE_V2.to_string(),
                    UDP_CAP_CHECK_V1.to_string(),
                    UDP_CAP_SPRAY_V1.to_string(),
                ],
                plan: Some(UdpAdaptivePlan {
                    mode: UdpAdaptiveMode::DirectWithRetry,
                    candidate_order: vec![
                        UdpAdaptiveCandidateKind::Local,
                        UdpAdaptiveCandidateKind::Reflexive,
                        UdpAdaptiveCandidateKind::RouterMapped,
                        UdpAdaptiveCandidateKind::Predicted,
                        UdpAdaptiveCandidateKind::RelayFallback,
                    ],
                    retry_budget: u8::MAX,
                    read_timeout_ms: u64::MAX,
                    send_delay_ms: u64::MAX,
                    reason_code: Some("symmetric-strict-filtering".into()),
                    spray_role: Some("hard".into()),
                }),
            }),
        };
        let json = serde_json::to_string(&msg).unwrap();
        assert!(
            json.len() < MAX_FRAME_LENGTH - 1024,
            "worst-case UdpPunch is {} bytes; needs >1 KiB headroom under \
             MAX_FRAME_LENGTH ({MAX_FRAME_LENGTH})",
            json.len()
        );
    }

    /// Wire matrix old/new (Fase 1): `UdpPunch` with a v2 rider round-trips,
    /// and a v2-less legacy frame stays legacy. A legacy pair's frame must not
    /// even carry the `v2` key (skip_serializing_if).
    #[test]
    fn udp_punch_v2_wire_matrix() {
        let with_v2 = ServerMessage::UdpPunch {
            peer_cert: None,
            nonce: [1; UDP_NONCE_LEN],
            peer: vec!["198.51.100.1:4000".parse().unwrap()],
            peer_selected_stun: None,
            tuning: UdpDirectTuning::default(),
            peer_id: 0,
            path_report: true,
            v2: Some(UdpPunchV2 {
                generation: 5,
                peer_typed: vec![UdpTypedCandidate {
                    addr: "198.51.100.1:4000".parse().unwrap(),
                    kind: UdpCandidateKind::Reflexive,
                    priority: 800,
                }],
                peer_capabilities: vec![UDP_CAP_CANDIDATE_V2.to_string()],
                plan: None,
            }),
        };
        let json = serde_json::to_string(&with_v2).unwrap();
        let back: ServerMessage = serde_json::from_str(&json).unwrap();
        match back {
            ServerMessage::UdpPunch { v2: Some(v2), .. } => {
                assert_eq!(v2.generation, 5);
                assert_eq!(v2.peer_typed.len(), 1);
                assert!(v2.plan.is_none());
            }
            other => panic!("unexpected: {other:?}"),
        }

        // Rider WITH an adaptive plan (Fase 3) round-trips, and an old
        // (Fase 1/2) client deserializes it fine — plan is serde(default).
        let with_plan = ServerMessage::UdpPunch {
            peer_cert: None,
            nonce: [1; UDP_NONCE_LEN],
            peer: vec!["198.51.100.1:4000".parse().unwrap()],
            peer_selected_stun: None,
            tuning: UdpDirectTuning::default(),
            peer_id: 0,
            path_report: true,
            v2: Some(UdpPunchV2 {
                generation: 6,
                peer_typed: vec![],
                peer_capabilities: vec![UDP_CAP_CHECK_V1.to_string()],
                plan: Some(UdpAdaptivePlan {
                    mode: UdpAdaptiveMode::DirectWithRetry,
                    candidate_order: vec![
                        UdpAdaptiveCandidateKind::Local,
                        UdpAdaptiveCandidateKind::Reflexive,
                        UdpAdaptiveCandidateKind::RelayFallback,
                    ],
                    retry_budget: 2,
                    read_timeout_ms: 500,
                    send_delay_ms: 25,
                    reason_code: None,
                    spray_role: None,
                }),
            }),
        };
        let json = serde_json::to_string(&with_plan).unwrap();
        let back: ServerMessage = serde_json::from_str(&json).unwrap();
        match back {
            ServerMessage::UdpPunch { v2: Some(v2), .. } => {
                assert_eq!(v2.check_generation(), Some(6));
                let plan = v2.plan.expect("plan must round-trip");
                assert_eq!(plan.mode, UdpAdaptiveMode::DirectWithRetry);
                assert_eq!(plan.retry_budget, 2);
            }
            other => panic!("unexpected: {other:?}"),
        }

        let legacy = ServerMessage::UdpPunch {
            peer_cert: None,
            nonce: [1; UDP_NONCE_LEN],
            peer: vec![],
            peer_selected_stun: None,
            tuning: UdpDirectTuning::default(),
            peer_id: 0,
            path_report: true,
            v2: None,
        };
        let json = serde_json::to_string(&legacy).unwrap();
        assert!(
            !json.contains("\"v2\""),
            "legacy pair frames must stay byte-identical (no v2 key): {json}"
        );
    }

    #[test]
    fn test_udp_start_defaults_tuning() {
        let msg: ServerMessage = serde_json::from_str(
            r#"{"TestUdpStart":{"role":"Listener","nonce":[0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0],"peer_candidates":["127.0.0.1:3478"],"peer_summary":{"nat_class":"Open","local_udp":"127.0.0.1:12345","primary_local_ip":null,"reflexive":[],"bore_stun":null,"candidate_count":1,"port_preserved":null},"options":{"bandwidth":false,"transfer_quota":1024}}}"#,
        )
        .unwrap();
        match msg {
            ServerMessage::TestUdpStart {
                role,
                nonce,
                peer_candidates,
                peer_summary,
                options,
                tuning,
                adaptive_plan,
                recandidate,
                generation,
            } => {
                assert_eq!(role, UdpTestRole::Listener);
                assert_eq!(nonce, [0; UDP_NONCE_LEN]);
                assert_eq!(peer_candidates, vec!["127.0.0.1:3478".parse().unwrap()]);
                assert_eq!(peer_summary.nat_class, "Open");
                assert!(peer_summary.candidate_kinds.is_empty());
                assert_eq!(peer_summary.selected_stun, None);
                // Old-server frame: the retry-round capability fields default off.
                assert!(!recandidate);
                assert_eq!(generation, 0);
                assert!(!options.bandwidth);
                assert_eq!(options.transfer_quota, 1024);
                assert!(!options.udp_only);
                assert_eq!(tuning, UdpDirectTuning::default());
                assert!(adaptive_plan.is_none());
            }
            other => panic!("unexpected message: {other:?}"),
        }
    }

    #[test]
    fn hello_vhost_defaults_udp_false_for_old_wire_format() {
        let msg: ClientMessage = serde_json::from_str(
            r#"{"HelloVhost":{"subdomain":"myapp","client_id":"client-1","notes":null,"basic_auth":false,"carriers":2}}"#,
        )
        .unwrap();

        match msg {
            ClientMessage::HelloVhost {
                subdomain,
                client_id,
                notes,
                basic_auth,
                carriers,
                udp,
                webserver_log,
                auto_reconnect,
                ..
            } => {
                assert_eq!(subdomain, "myapp");
                assert_eq!(client_id, "client-1");
                assert_eq!(notes, None);
                assert!(!basic_auth);
                assert_eq!(carriers, 2);
                assert!(!udp);
                assert!(!webserver_log);
                // D6: old wire format without auto_reconnect ⇒ serde default false.
                assert!(!auto_reconnect);
            }
            other => panic!("unexpected message: {other:?}"),
        }
    }

    #[test]
    fn vhost_udp_round_trips() {
        let msg = ServerMessage::VhostUdp {
            cert: None,
            port: 443,
            nonce: [7; UDP_NONCE_LEN],
            tuning: UdpDirectTuning::default(),
        };

        let encoded = serde_json::to_string(&msg).unwrap();
        let decoded: ServerMessage = serde_json::from_str(&encoded).unwrap();
        match decoded {
            ServerMessage::VhostUdp {
                cert: None,
                port,
                nonce,
                tuning,
            } => {
                assert_eq!(port, 443);
                assert_eq!(nonce, [7; UDP_NONCE_LEN]);
                assert_eq!(tuning, UdpDirectTuning::default());
            }
            other => panic!("unexpected message: {other:?}"),
        }
    }
}

#[test]
fn control_frame_summary_redacts_sensitive_fields() {
    assert_eq!(
        ClientMessage::Authenticate("secret-tag".into()).control_frame_summary(),
        "Authenticate { tag=<redacted> }"
    );
    assert_eq!(
        ClientMessage::JoinCarrier {
            token: "carrier-token".into(),
        }
        .control_frame_summary(),
        "JoinCarrier { token=<redacted> }"
    );
    assert!(ServerMessage::CarrierToken {
        token: "server-token".into(),
        extra: 2,
    }
    .control_frame_summary()
    .contains("token=<redacted>"));
}

#[test]
fn control_frame_summary_includes_test_udp_plan() {
    let msg = ServerMessage::TestUdpStart {
        role: UdpTestRole::Dialer,
        nonce: [1; UDP_NONCE_LEN],
        peer_candidates: vec!["127.0.0.1:3478".parse().unwrap()],
        peer_summary: UdpTestPeerSummary {
            nat_class: "Cone".to_string(),
            local_udp: "127.0.0.1:12345".to_string(),
            primary_local_ip: Some("127.0.0.1".to_string()),
            reflexive: vec!["198.51.100.10:12345".to_string()],
            candidate_kinds: vec![UdpCandidateKind::Reflexive],
            selected_stun: Some("stun.cloudflare.com:3478".to_string()),
            bore_stun: Some(true),
            candidate_count: 1,
            port_preserved: Some(true),
            filtering: Some("apdf".to_string()),
            // Legacy shape on purpose: the capability defaults OFF.
            checks: false,
        },
        options: UdpTestOptions {
            bandwidth: true,
            transfer_quota: 1024,
            udp_only: true,
        },
        tuning: UdpDirectTuning::default(),
        adaptive_plan: Some(UdpAdaptivePlan {
            mode: UdpAdaptiveMode::DirectFirst,
            candidate_order: vec![UdpAdaptiveCandidateKind::Reflexive],
            retry_budget: 1,
            read_timeout_ms: 750,
            send_delay_ms: 0,
            reason_code: None,
            spray_role: None,
        }),
        recandidate: true,
        generation: 0,
    };

    let summary = msg.control_frame_summary();
    assert!(summary.contains("TestUdpStart"));
    assert!(summary.contains("adaptive_plan=direct-first"));
    assert!(summary.contains("nonce=01010101010101010101010101010101"));
}

#[test]
fn hello_vhost_round_trips_and_fits_frame() {
    let msg = ClientMessage::HelloVhost {
        ctrl_heartbeat_ms: 0,
        client_version: String::new(),
        subdomain: "myapp".to_string(),
        client_id: "client-a".to_string(),
        notes: Some("test note".to_string()),
        basic_auth: false,
        carriers: 1,
        udp: false,
        webserver_log: false,
        auto_reconnect: true,
        local_host: None,
        local_port: 0,
        https_policy: None,
        backend_tls: false,
        backend_tls_sni: None,
        ctrl_heartbeat: false,
        auto_carriers: false,
    };
    let json = serde_json::to_string(&msg).unwrap();
    assert!(
        json.len() < MAX_FRAME_LENGTH,
        "HelloVhost must fit in MAX_FRAME_LENGTH"
    );
    let round: ClientMessage = serde_json::from_str(&json).unwrap();
    match round {
        ClientMessage::HelloVhost {
            subdomain,
            client_id,
            notes,
            basic_auth,
            carriers,
            udp,
            webserver_log,
            auto_reconnect,
            ..
        } => {
            assert_eq!(subdomain, "myapp");
            assert_eq!(client_id, "client-a");
            assert_eq!(notes.as_deref(), Some("test note"));
            assert!(!basic_auth);
            assert_eq!(carriers, 1);
            assert!(!udp);
            assert!(!webserver_log);
            // D6: auto_reconnect round-trips on the wire.
            assert!(auto_reconnect);
        }
        other => panic!("unexpected: {other:?}"),
    }
}

#[test]
fn vhost_ready_round_trips() {
    let msg = ServerMessage::VhostReady {
        http_url: Some("http://myapp.bore.example.com".to_string()),
        https_url: Some("https://myapp.bore.example.com".to_string()),
    };
    let json = serde_json::to_string(&msg).unwrap();
    let round: ServerMessage = serde_json::from_str(&json).unwrap();
    match round {
        ServerMessage::VhostReady {
            http_url,
            https_url,
        } => {
            assert_eq!(http_url.as_deref(), Some("http://myapp.bore.example.com"));
            assert_eq!(https_url.as_deref(), Some("https://myapp.bore.example.com"));
        }
        other => panic!("unexpected: {other:?}"),
    }
}

#[test]
fn serde_roundtrip_vpn_messages() {
    let msg = ClientMessage::HelloVpn {
        options: None,
        quic_cert: None,
        id: "test".into(),
        advertised: vec![Ipv4Net {
            addr: "10.0.0.0".parse().unwrap(),
            prefix: 24,
        }],
        addr: VpnAddrRequest::Pool,
        notes: None,
        carriers: 1,
        max_clients: 0,
        relay_only: false,
        pin_mtu: false,
        mtu: None,
        forward_accept: false,
        nat_masquerade: false,
        route_policy: None,
        nat_udp_preferred_port: 0,
        ctrl_heartbeat_ms: 0,
        client_version: String::new(),
    };
    let json = serde_json::to_string(&msg).unwrap();
    let back: ClientMessage = serde_json::from_str(&json).unwrap();
    assert!(matches!(back, ClientMessage::HelloVpn { .. }));

    let msg = ServerMessage::VpnReady {
        assigned: "10.99.0.1".parse().unwrap(),
        prefix: 30,
        peer_overlay: "10.99.0.2".parse().unwrap(),
        peer_advertised: vec![],
        session_nonce: [0u8; 16],
        tuning: UdpDirectTuning::default(),
        admin_v2: true,
        carriers: 1,
        ctrl_heartbeat: false,
    };
    let json = serde_json::to_string(&msg).unwrap();
    let back: ServerMessage = serde_json::from_str(&json).unwrap();
    assert!(matches!(back, ServerMessage::VpnReady { .. }));

    let msg = ServerMessage::VpnError("test error".into());
    let json = serde_json::to_string(&msg).unwrap();
    let back: ServerMessage = serde_json::from_str(&json).unwrap();
    assert!(matches!(back, ServerMessage::VpnError(_)));
}

#[test]
fn forward_compat_unknown_fields_default() {
    let json = r#"{"HelloVpn":{"id":"x","advertised":[],"addr":"Pool","notes":null}}"#;
    let msg: ClientMessage = serde_json::from_str(json).unwrap();
    if let ClientMessage::HelloVpn { carriers, .. } = msg {
        assert_eq!(carriers, 0);
    } else {
        panic!("unexpected variant");
    }
}

#[test]
fn t_vpnwire_old_hello_deserializes_with_defaults() {
    // Old client sends HelloVpn without the new display fields; server deserializes with defaults.
    let json = r#"{"HelloVpn":{"id":"test","advertised":[],"addr":"Pool","notes":null,"carriers":1,"max_clients":0}}"#;
    let msg: ClientMessage = serde_json::from_str(json).unwrap();
    if let ClientMessage::HelloVpn {
        quic_cert: None,
        relay_only,
        pin_mtu,
        mtu,
        forward_accept,
        nat_masquerade,
        route_policy,
        ..
    } = msg
    {
        assert!(!relay_only);
        assert!(!pin_mtu);
        assert_eq!(mtu, None);
        assert!(!forward_accept);
        assert!(!nat_masquerade);
        assert_eq!(route_policy, None);
    } else {
        panic!("unexpected variant");
    }
}

#[test]
fn t_vpnwire_hello_roundtrip_with_flags() {
    // New client sends HelloVpn with all display flags set; roundtrip preserves them.
    let msg = ClientMessage::HelloVpn {
        options: None,
        quic_cert: None,
        id: "test".to_string(),
        advertised: vec![],
        addr: VpnAddrRequest::Pool,
        notes: None,
        carriers: 1,
        max_clients: 0,
        relay_only: true,
        pin_mtu: true,
        mtu: Some(1500),
        forward_accept: true,
        nat_masquerade: true,
        route_policy: Some("accept:2 refuse:1".to_string()),
        nat_udp_preferred_port: 8443,
        ctrl_heartbeat_ms: 0,
        client_version: String::new(),
    };
    let json = serde_json::to_string(&msg).unwrap();
    let back: ClientMessage = serde_json::from_str(&json).unwrap();
    if let ClientMessage::HelloVpn {
        quic_cert: None,
        relay_only,
        pin_mtu,
        mtu,
        forward_accept,
        nat_masquerade,
        route_policy,
        nat_udp_preferred_port,
        ..
    } = back
    {
        assert!(relay_only);
        assert!(pin_mtu);
        assert_eq!(mtu, Some(1500));
        assert!(forward_accept);
        assert!(nat_masquerade);
        assert_eq!(route_policy, Some("accept:2 refuse:1".to_string()));
        assert_eq!(nat_udp_preferred_port, 8443);
    } else {
        panic!("unexpected variant");
    }
}

#[test]
fn t_vpnwire_old_connect_deserializes_with_defaults() {
    // Old client sends ConnectVpn without the new display fields.
    let json =
        r#"{"ConnectVpn":{"id":"test","advertised":[],"addr":"Pool","notes":null,"carriers":1}}"#;
    let msg: ClientMessage = serde_json::from_str(json).unwrap();
    if let ClientMessage::ConnectVpn {
        relay_only,
        pin_mtu,
        mtu,
        forward_accept,
        nat_masquerade,
        route_policy,
        ..
    } = msg
    {
        assert!(!relay_only);
        assert!(!pin_mtu);
        assert_eq!(mtu, None);
        assert!(!forward_accept);
        assert!(!nat_masquerade);
        assert_eq!(route_policy, None);
    } else {
        panic!("unexpected variant");
    }
}

#[test]
fn ipv4net_overlaps() {
    let a: Ipv4Net = "10.0.0.0/24".parse().unwrap();
    let b: Ipv4Net = "10.0.0.0/25".parse().unwrap();
    let c: Ipv4Net = "10.0.1.0/24".parse().unwrap();
    assert!(a.overlaps(&b));
    assert!(b.overlaps(&a));
    assert!(!a.overlaps(&c));
    let d: Ipv4Net = "192.168.0.0/30".parse().unwrap();
    let e: Ipv4Net = "192.168.0.4/30".parse().unwrap();
    assert!(!d.overlaps(&e));
}

#[test]
fn advertise_parse_plain_no_at() {
    let e: AdvertiseEntry = "192.168.50.0/24".parse().unwrap();
    assert_eq!(e.real, e.exposed);
    assert!(!e.is_nat());
    assert_eq!(e.real, "192.168.50.0/24".parse::<Ipv4Net>().unwrap());
    assert_eq!(e.to_string(), "192.168.50.0/24");
}

#[test]
fn advertise_parse_nat_at() {
    let e: AdvertiseEntry = "192.168.1.0/24@10.50.1.0/24".parse().unwrap();
    assert_eq!(e.real, "192.168.1.0/24".parse::<Ipv4Net>().unwrap());
    assert_eq!(e.exposed, "10.50.1.0/24".parse::<Ipv4Net>().unwrap());
    assert!(e.is_nat());
    assert_eq!(e.to_string(), "192.168.1.0/24@10.50.1.0/24");
}

#[test]
fn advertise_parse_rejects_prefix_mismatch() {
    let r = "192.168.1.0/24@10.50.1.0/25".parse::<AdvertiseEntry>();
    assert!(r.is_err());
    assert!(r.unwrap_err().to_string().contains("equal prefix length"));
}

#[test]
fn advertise_parse_rejects_double_at() {
    assert!("192.168.1.0/24@10.50.1.0/24@x"
        .parse::<AdvertiseEntry>()
        .is_err());
}

#[test]
fn advertise_parse_rejects_bad_cidr() {
    assert!("not-a-cidr".parse::<AdvertiseEntry>().is_err());
    assert!("192.168.1.0/24@not-a-cidr"
        .parse::<AdvertiseEntry>()
        .is_err());
}

#[test]
fn advertise_parse_mixed_list() {
    let items = ["192.168.1.0/24@10.50.1.0/24", "172.16.0.0/24"];
    let entries: Vec<AdvertiseEntry> = items.iter().map(|s| s.parse().unwrap()).collect();
    assert_eq!(entries.len(), 2);
    assert!(entries[0].is_nat());
    assert!(!entries[1].is_nat());
    let exposed: Vec<Ipv4Net> = entries.iter().map(|e| e.exposed).collect();
    assert_eq!(exposed[0], "10.50.1.0/24".parse::<Ipv4Net>().unwrap());
    assert_eq!(exposed[1], "172.16.0.0/24".parse::<Ipv4Net>().unwrap());
}

/// Plan 005, D6: the VPN liveness fields are additive in both directions. A
/// legacy `HelloVpn`/`ConnectVpn` (no `ctrl_heartbeat_ms`) declares nothing,
/// a legacy `VpnReady` (no `ctrl_heartbeat`) never invites a beat, and both
/// survive a round trip.
#[test]
fn vpn_liveness_fields_default_and_roundtrip() {
    let legacy_hello = r#"{"HelloVpn":{"id":"l","advertised":[],"addr":"Pool","notes":null}}"#;
    match serde_json::from_str::<ClientMessage>(legacy_hello).unwrap() {
        ClientMessage::HelloVpn {
            quic_cert: None,
            ctrl_heartbeat_ms,
            ..
        } => assert_eq!(ctrl_heartbeat_ms, 0),
        other => panic!("unexpected {other:?}"),
    }
    let legacy_connect = r#"{"ConnectVpn":{"id":"l","advertised":[],"addr":"Pool","notes":null}}"#;
    match serde_json::from_str::<ClientMessage>(legacy_connect).unwrap() {
        ClientMessage::ConnectVpn {
            ctrl_heartbeat_ms, ..
        } => assert_eq!(ctrl_heartbeat_ms, 0),
        other => panic!("unexpected {other:?}"),
    }
    let ready = ServerMessage::VpnReady {
        assigned: "10.99.0.1".parse().unwrap(),
        prefix: 30,
        peer_overlay: "10.99.0.2".parse().unwrap(),
        peer_advertised: vec![],
        session_nonce: [0u8; 16],
        tuning: UdpDirectTuning::default(),
        admin_v2: true,
        carriers: 1,
        ctrl_heartbeat: true,
    };
    let mut json: serde_json::Value = serde_json::to_value(&ready).unwrap();
    match serde_json::from_value::<ServerMessage>(json.clone()).unwrap() {
        ServerMessage::VpnReady { ctrl_heartbeat, .. } => assert!(ctrl_heartbeat),
        other => panic!("unexpected {other:?}"),
    }
    json["VpnReady"]
        .as_object_mut()
        .unwrap()
        .remove("ctrl_heartbeat");
    match serde_json::from_value::<ServerMessage>(json).unwrap() {
        ServerMessage::VpnReady { ctrl_heartbeat, .. } => assert!(!ctrl_heartbeat),
        other => panic!("unexpected {other:?}"),
    }
    let hello = ClientMessage::ConnectVpn {
        options: None,
        id: "l".into(),
        advertised: vec![],
        addr: VpnAddrRequest::Pool,
        notes: None,
        carriers: 1,
        relay_only: false,
        pin_mtu: false,
        mtu: None,
        forward_accept: false,
        nat_masquerade: false,
        route_policy: None,
        nat_udp_preferred_port: 0,
        ctrl_heartbeat_ms: 2000,
        client_version: String::new(),
    };
    let back: ClientMessage =
        serde_json::from_str(&serde_json::to_string(&hello).unwrap()).unwrap();
    match back {
        ClientMessage::ConnectVpn {
            ctrl_heartbeat_ms, ..
        } => assert_eq!(ctrl_heartbeat_ms, 2000),
        other => panic!("unexpected {other:?}"),
    }
}

#[test]
fn hello_vpn_serde_roundtrip_with_and_without_max_clients() {
    // Test legacy payload without max_clients deserializes to 0
    let json =
        r#"{"HelloVpn":{"id":"test","advertised":[],"addr":"Pool","notes":null,"carriers":1}}"#;
    let msg: ClientMessage = serde_json::from_str(json).unwrap();
    if let ClientMessage::HelloVpn { max_clients, .. } = msg {
        assert_eq!(max_clients, 0);
    } else {
        panic!("unexpected variant");
    }

    // Test roundtrip with max_clients set
    let msg = ClientMessage::HelloVpn {
        options: None,
        quic_cert: None,
        id: "hub1".to_string(),
        advertised: vec!["192.168.0.0/24".parse().unwrap()],
        addr: VpnAddrRequest::Pool,
        notes: Some("test hub".to_string()),
        carriers: 2,
        max_clients: 4,
        relay_only: false,
        pin_mtu: false,
        mtu: None,
        forward_accept: false,
        nat_masquerade: false,
        route_policy: None,
        nat_udp_preferred_port: 0,
        ctrl_heartbeat_ms: 0,
        client_version: String::new(),
    };
    let json = serde_json::to_string(&msg).unwrap();
    let back: ClientMessage = serde_json::from_str(&json).unwrap();
    if let ClientMessage::HelloVpn { max_clients, .. } = back {
        assert_eq!(max_clients, 4);
    } else {
        panic!("unexpected variant");
    }
}

#[test]
fn t_wire_heartbeat_roundtrip() {
    // T-WIRE1: the appended `ClientMessage::Heartbeat` variant round-trips and
    // does not disturb the existing variants (it is the secret-tunnel liveness
    // ping the server's reaper relies on).
    let json = serde_json::to_string(&ClientMessage::Heartbeat).unwrap();
    let back: ClientMessage = serde_json::from_str(&json).unwrap();
    assert!(matches!(back, ClientMessage::Heartbeat));
    // A pre-existing variant still decodes unchanged alongside the new one.
    let auth: ClientMessage = serde_json::from_str(r#"{"Authenticate":"tok"}"#).unwrap();
    assert!(matches!(auth, ClientMessage::Authenticate(_)));
}

/// `client_version` is additive on every registering message: a client that
/// predates it (the key is simply absent) must decode as "not reported", and
/// what a current client sends must survive the round trip. The other
/// direction — a new client talking to an old server — rests on these types
/// having no `deny_unknown_fields`, which the unknown-key half asserts.
#[test]
fn client_version_is_additive_on_every_registering_message() {
    let current = client_version_for_wire();
    assert!(current.chars().count() <= crate::admin::CLIENT_VERSION_MAX_LEN);
    assert!(current.starts_with(env!("CARGO_PKG_VERSION")));

    let messages = [
        ClientMessage::Hello(
            0,
            TunnelOptions {
                client_version: current.clone(),
                ..TunnelOptions::default()
            },
        ),
        serde_json::from_value(serde_json::json!({"HelloSecret": {"id": "s", "basic_auth": false, "client_version": current}})).unwrap(),
        serde_json::from_value(serde_json::json!({"ConnectSecret": {"id": "s", "client_version": current}})).unwrap(),
        serde_json::from_value(serde_json::json!({"HelloVhost": {"subdomain": "app", "client_id": "c", "basic_auth": false, "client_version": current}})).unwrap(),
        serde_json::from_value(serde_json::json!({"HelloVpn": {"id": "v", "advertised": [], "addr": "Pool", "client_version": current}})).unwrap(),
        serde_json::from_value(serde_json::json!({"ConnectVpn": {"id": "v", "advertised": [], "addr": "Pool", "client_version": current}})).unwrap(),
        serde_json::from_value(serde_json::json!({"HelloSshJump": {
            "alias": "vm", "ssh_port": 22, "local_host": "127.0.0.1", "local_port": 22,
            "client_version": current,
        }})).unwrap(),
    ];

    /// The `client_version` object inside a serialized message, wherever the
    /// variant keeps it (`Hello` is a tuple: `[port, options]`).
    fn fields(value: &mut serde_json::Value) -> &mut serde_json::Map<String, serde_json::Value> {
        let (_variant, body) = value.as_object_mut().unwrap().iter_mut().next().unwrap();
        match body {
            serde_json::Value::Array(items) => items[1].as_object_mut().unwrap(),
            other => other.as_object_mut().unwrap(),
        }
    }
    fn version_of(message: &ClientMessage) -> String {
        let mut value = serde_json::to_value(message).unwrap();
        fields(&mut value)["client_version"]
            .as_str()
            .unwrap()
            .to_string()
    }

    for message in &messages {
        let mut value = serde_json::to_value(message).unwrap();
        assert_eq!(version_of(message), current, "{value}");

        // An old client: no such key.
        assert!(fields(&mut value).remove("client_version").is_some());
        let legacy: ClientMessage = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(
            version_of(&legacy),
            "",
            "absent key = not reported: {value}"
        );

        // A future client: a key this build has never heard of is ignored.
        fields(&mut value).insert("field_from_the_future".into(), serde_json::json!(1));
        serde_json::from_value::<ClientMessage>(value.clone())
            .unwrap_or_else(|e| panic!("unknown key must be ignored ({e}): {value}"));
    }
}

#[test]
fn ssh_jump_wire_roundtrip_bounds_and_redaction() {
    let notes = "🦀".repeat(MAX_NOTES_LEN);
    let local_host = "h".repeat(crate::ssh_jump::MAX_LOCAL_HOST_LEN);
    let hello = ClientMessage::HelloSshJump {
        ctrl_heartbeat_ms: 0,
        // Worst case: `client_version_for_wire` never sends more than this.
        client_version: "v".repeat(crate::admin::CLIENT_VERSION_MAX_LEN),
        alias: "a".repeat(crate::ssh_jump::MAX_ALIAS_LEN),
        ssh_port: 2222,
        notes: Some(notes.clone()),
        carriers: u16::MAX,
        udp: true,
        auto_reconnect: true,
        local_host: local_host.clone(),
        local_port: 2222,
    };
    let encoded = serde_json::to_vec(&hello).unwrap();
    assert!(
        encoded.len() < MAX_FRAME_LENGTH,
        "worst-case HelloSshJump is {} bytes (limit {MAX_FRAME_LENGTH})",
        encoded.len(),
    );
    let decoded: ClientMessage = serde_json::from_slice(&encoded).unwrap();
    let validated = crate::ssh_jump::SshJumpRegistration::try_from(&decoded).unwrap();
    assert_eq!(validated.ssh_port, 2222);
    assert_eq!(validated.local_port, 2222);
    let ClientMessage::HelloSshJump {
        ctrl_heartbeat_ms: _,
        client_version: _,
        alias,
        ssh_port,
        notes: decoded_notes,
        carriers,
        udp,
        auto_reconnect,
        local_host: decoded_host,
        local_port,
    } = decoded
    else {
        panic!("unexpected SSH jump client-message variant");
    };
    assert_eq!(alias.len(), crate::ssh_jump::MAX_ALIAS_LEN);
    assert_eq!(ssh_port, 2222);
    assert_eq!(decoded_notes.as_deref(), Some(notes.as_str()));
    assert_eq!(carriers, u16::MAX);
    assert!(udp);
    assert!(auto_reconnect);
    assert_eq!(decoded_host, local_host);
    assert_eq!(local_port, 2222);

    let summary = hello.control_frame_summary();
    assert!(summary.contains("notes=present"));
    assert!(!summary.contains(&notes));
    assert!(!summary.contains(&local_host));

    let ready = ServerMessage::SshJumpReady {
        hostname: "vm-test-01.ssh.bore.tld".to_string(),
        port: 22,
    };
    let back: ServerMessage =
        serde_json::from_str(&serde_json::to_string(&ready).unwrap()).unwrap();
    assert!(matches!(back, ServerMessage::SshJumpReady { port: 22, .. }));

    let udp = ServerMessage::SshJumpUdp {
        cert: None,
        port: 443,
        nonce: [0xabu8; UDP_NONCE_LEN],
        tuning: UdpDirectTuning::default(),
    };
    let summary = udp.control_frame_summary();
    assert!(summary.contains("nonce=<redacted>"));
    assert!(!summary.contains(&hex::encode([0xabu8; UDP_NONCE_LEN])));
    let back: ServerMessage = serde_json::from_str(&serde_json::to_string(&udp).unwrap()).unwrap();
    assert!(matches!(back, ServerMessage::SshJumpUdp { port: 443, .. }));
}

#[test]
fn ssh_jump_unknown_to_legacy_peer_never_falls_back_to_another_mode() {
    #[allow(dead_code)]
    #[derive(Debug, serde::Deserialize)]
    enum LegacyClientMessage {
        Authenticate(String),
        Hello(u16, TunnelOptions),
        Heartbeat,
    }

    let hello = ClientMessage::HelloSshJump {
        ctrl_heartbeat_ms: 0,
        client_version: String::new(),
        alias: "vm-test-01".to_string(),
        ssh_port: 22,
        notes: None,
        carriers: 1,
        udp: false,
        auto_reconnect: false,
        local_host: "localhost".to_string(),
        local_port: 22,
    };
    let json = serde_json::to_string(&hello).unwrap();
    let error = serde_json::from_str::<LegacyClientMessage>(&json)
        .expect_err("an old server must reject the unknown jump registration");
    assert!(error.to_string().contains("unknown variant"));
    assert!(json.contains("HelloSshJump"));
    assert!(!json.contains("HelloSecret"));
    assert!(!json.starts_with("{\"Hello\":"));
}

#[test]
fn vpn_peer_join_leave_serde_roundtrip() {
    let msg = ServerMessage::VpnPeerJoin {
        peer_id: 1,
        peer_overlay: "10.99.0.2".parse().unwrap(),
        peer_advertised: vec!["192.168.0.0/24".parse().unwrap()],
        session_nonce: [1u8; UDP_NONCE_LEN],
        carriers: 2,
    };
    let json = serde_json::to_string(&msg).unwrap();
    let back: ServerMessage = serde_json::from_str(&json).unwrap();
    if let ServerMessage::VpnPeerJoin { peer_id, .. } = back {
        assert_eq!(peer_id, 1);
    } else {
        panic!("unexpected variant");
    }

    let msg = ServerMessage::VpnPeerLeave { peer_id: 2 };
    let json = serde_json::to_string(&msg).unwrap();
    let back: ServerMessage = serde_json::from_str(&json).unwrap();
    if let ServerMessage::VpnPeerLeave { peer_id } = back {
        assert_eq!(peer_id, 2);
    } else {
        panic!("unexpected variant");
    }
}

#[test]
fn udp_punch_peer_id_default_zero() {
    // Test legacy UdpPunch JSON without peer_id deserializes to 0
    let json = r#"{"UdpPunch":{"nonce":[0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0],"peer":[],"peer_selected_stun":null,"tuning":{"stream_receive_window":0,"connection_receive_window":0,"send_window":0,"udp_socket_recv_buffer":0,"udp_socket_send_buffer":0,"max_direct_streams":0}}}"#;
    let msg: ServerMessage = serde_json::from_str(json).unwrap();
    if let ServerMessage::UdpPunch { peer_id, .. } = msg {
        assert_eq!(peer_id, 0);
    } else {
        panic!("unexpected variant");
    }
}

#[test]
fn udp_candidate_offer_peer_id_default_zero() {
    // Test legacy UdpCandidateOffer JSON without peer_id deserializes to 0
    let json = r#"{"candidates":[],"selected_stun":null}"#;
    let offer: UdpCandidateOffer = serde_json::from_str(json).unwrap();
    assert_eq!(offer.peer_id, 0);
}

#[test]
fn tunnel_options_serde_default_webserver_log() {
    // Deserialize TunnelOptions without webserver_log field → defaults to false
    let json = r#"{"https":false,"force_https":false,"basic_auth":null,"notes":null,"carriers":0,"udp":false,"auto_reconnect":false}"#;
    let opts: TunnelOptions = serde_json::from_str(json).unwrap();
    assert!(!opts.webserver_log);
}

#[test]
fn https_policy_serde_roundtrip() {
    assert_eq!(
        serde_json::to_string(&HttpsPolicy::Redirect).unwrap(),
        "\"redirect\""
    );
    assert_eq!(serde_json::to_string(&HttpsPolicy::On).unwrap(), "\"on\"");
    assert_eq!(serde_json::to_string(&HttpsPolicy::Off).unwrap(), "\"off\"");
    let redirect: HttpsPolicy = serde_json::from_str("\"redirect\"").unwrap();
    assert_eq!(redirect, HttpsPolicy::Redirect);
    let on: HttpsPolicy = serde_json::from_str("\"on\"").unwrap();
    assert_eq!(on, HttpsPolicy::On);
    let off: HttpsPolicy = serde_json::from_str("\"off\"").unwrap();
    assert_eq!(off, HttpsPolicy::Off);
}

#[test]
fn https_policy_valueenum_parse() {
    use clap::ValueEnum;
    let on = HttpsPolicy::from_str("on", false).unwrap();
    assert_eq!(on, HttpsPolicy::On);
    let off = HttpsPolicy::from_str("off", false).unwrap();
    assert_eq!(off, HttpsPolicy::Off);
    let redirect = HttpsPolicy::from_str("redirect", false).unwrap();
    assert_eq!(redirect, HttpsPolicy::Redirect);
    let invalid = HttpsPolicy::from_str("bogus", false);
    assert!(invalid.is_err());
}

#[test]
fn resolve_policy_off() {
    let (https, force_https, downgraded) = resolve_https_policy(HttpsPolicy::Off, false);
    assert!(!https);
    assert!(!force_https);
    assert!(!downgraded);
    let (https, force_https, downgraded) = resolve_https_policy(HttpsPolicy::Off, true);
    assert!(!https);
    assert!(!force_https);
    assert!(!downgraded);
}

#[test]
fn resolve_policy_on_capable() {
    let (https, force_https, downgraded) = resolve_https_policy(HttpsPolicy::On, true);
    assert!(https);
    assert!(!force_https);
    assert!(!downgraded);
}

#[test]
fn resolve_policy_on_incapable() {
    let (https, force_https, downgraded) = resolve_https_policy(HttpsPolicy::On, false);
    assert!(!https);
    assert!(!force_https);
    assert!(downgraded);
}

#[test]
fn resolve_policy_redirect_capable() {
    let (https, force_https, downgraded) = resolve_https_policy(HttpsPolicy::Redirect, true);
    assert!(https);
    assert!(force_https);
    assert!(!downgraded);
}

#[test]
fn resolve_policy_redirect_incapable() {
    let (https, force_https, downgraded) = resolve_https_policy(HttpsPolicy::Redirect, false);
    assert!(!https);
    assert!(!force_https);
    assert!(downgraded);
}

#[test]
fn server_message_warning_roundtrip() {
    let msg = ServerMessage::Warning("test warning".to_string());
    let json = serde_json::to_string(&msg).unwrap();
    let back: ServerMessage = serde_json::from_str(&json).unwrap();
    match back {
        ServerMessage::Warning(text) => assert_eq!(text, "test warning"),
        _ => panic!("unexpected variant"),
    }
}

#[test]
fn server_message_warning_is_last_variant() {
    let ok_msg = serde_json::from_str::<ServerMessage>(r#"{"Ok":null}"#).unwrap();
    match ok_msg {
        ServerMessage::Ok => {}
        _ => panic!("unexpected variant"),
    }
}

#[test]
fn tunnel_options_default_policy_none() {
    let opts = TunnelOptions::default();
    assert!(opts.https_policy.is_none());
}

#[test]
fn hello_vhost_serde_omits_default_policy() {
    let msg = ClientMessage::HelloVhost {
        ctrl_heartbeat_ms: 0,
        client_version: String::new(),
        subdomain: "test".to_string(),
        client_id: "id".to_string(),
        notes: None,
        basic_auth: false,
        carriers: 0,
        udp: false,
        webserver_log: false,
        auto_reconnect: false,
        local_host: None,
        local_port: 0,
        https_policy: None,
        backend_tls: false,
        backend_tls_sni: None,
        ctrl_heartbeat: false,
        auto_carriers: false,
    };
    let json = serde_json::to_string(&msg).unwrap();
    let round: ClientMessage = serde_json::from_str(&json).unwrap();
    match round {
        ClientMessage::HelloVhost { https_policy, .. } => {
            assert!(https_policy.is_none());
        }
        _ => panic!("unexpected variant"),
    }
    let legacy_json = r#"{"HelloVhost":{"subdomain":"test","client_id":"id","notes":null,"basic_auth":false,"carriers":0,"udp":false,"webserver_log":false,"auto_reconnect":false,"local_host":null,"local_port":0}}"#;
    let legacy: ClientMessage = serde_json::from_str(legacy_json).unwrap();
    match legacy {
        ClientMessage::HelloVhost { https_policy, .. } => {
            assert!(https_policy.is_none());
        }
        _ => panic!("unexpected variant"),
    }
}

#[cfg(test)]
mod cert_pin_wire_tests {
    use super::*;

    /// An older peer omits the field and ignores it: both directions decode.
    #[test]
    fn certificate_fingerprints_are_optional_on_the_wire() {
        let old = r#"{"PublicUdp":{"port":443,"nonce":[0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0]}}"#;
        let Ok(ServerMessage::PublicUdp { cert: None, .. }) = serde_json::from_str(old) else {
            panic!("an offer without a fingerprint must decode");
        };
        let new = ServerMessage::PublicUdp {
            port: 443,
            nonce: [0; UDP_NONCE_LEN],
            tuning: Default::default(),
            cert: Some("ab".repeat(32)),
        };
        let json = serde_json::to_string(&new).unwrap();
        assert!(json.contains("\"cert\""), "{json}");
        let without = serde_json::to_string(&ServerMessage::PublicUdp {
            port: 443,
            nonce: [0; UDP_NONCE_LEN],
            tuning: Default::default(),
            cert: None,
        })
        .unwrap();
        assert!(!without.contains("cert"), "{without}");
    }
}
