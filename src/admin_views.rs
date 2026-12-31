//! Serializable view structs for admin dashboard API sections.
//!
//! Each section of the dashboard has a corresponding view struct that snapshots
//! the server's live state into owned, serializable data. These are built
//! synchronously (mirroring [`crate::admin::AdminRegistry::snapshot`]) with no
//! DashMap guards held across `.await` boundaries (invariant I-7).

use serde::Serialize;
use std::collections::BTreeMap;

/// Summary section: version, control port, feature flags, server uptime, per-section counts.
#[derive(Serialize, Clone)]
pub struct SummaryView {
    /// Server version string (semver - branch - sha8).
    pub version: String,
    /// Control port the server listens on.
    pub control_port: u16,
    /// Whether control connection is TLS.
    pub tls: bool,
    /// Whether UDP direct-path brokering is enabled.
    pub udp: bool,
    /// Whether VPN brokering is enabled.
    pub vpn_enabled: bool,
    /// Whether vhost reverse-proxy is enabled, also while no client is connected.
    pub vhost_enabled: bool,
    /// Seconds since server started.
    pub uptime_secs: u64,
    /// Number of live public tunnels (Role::Public).
    pub public_tunnels: usize,
    /// Number of live secret tunnels: one for each id, whoever uses it.
    pub secret_tunnels: usize,
    /// Number of live vhost domains.
    pub vhost_domains: usize,
    /// Number of live SSH jump-host providers.
    pub ssh_jump_hosts: usize,
    /// Number of live VPN links (cfg vpn).
    #[cfg(feature = "vpn")]
    pub vpn_links: usize,
    /// Vhost HTTP listener port (when vhost enabled).
    pub vhost_http_port: Option<u16>,
    /// Vhost HTTPS listener port (when vhost enabled).
    pub vhost_https_port: Option<u16>,
    /// Vhost QUIC direct-path port (when vhost enabled).
    pub vhost_quic_port: Option<u16>,
    /// Port range forwarded.
    pub port_range: String,
    /// Bind address for tunnel listeners.
    pub bind_tunnels: String,
    /// SSH gateway enabled.
    pub ssh_gateway: bool,
    /// Number of tunnels of any kind opened through the SSH gateway.
    pub ssh_tunnels: usize,
    /// SSH gateway advertised address (if configured).
    pub ssh_advertise_address: Option<String>,
    /// SSH gateway advertised port (if configured).
    pub ssh_advertise_port: Option<u16>,
}

/// Public tunnel entry (role=Public).
#[derive(Serialize, Clone)]
pub struct TunnelView {
    /// Stable id.
    pub id: u64,
    /// Remote peer address (string).
    pub peer: String,
    /// Allocated public port.
    pub public_port: Option<u16>,
    /// Operator notes.
    pub notes: Option<String>,
    /// HTTP Basic auth enforced.
    pub basic_auth: bool,
    /// TLS termination.
    pub https: bool,
    /// Force HTTP→HTTPS redirect.
    pub force_https: bool,
    /// Number of parallel TCP carrier connections (1 = single-connection path).
    pub carriers: u16,
    /// Client runs with `--auto-reconnect`.
    pub auto_reconnect: bool,
    /// Client requested HTTP access logging (`--webserver-log`).
    pub webserver_log: bool,
    /// UDP direct-path enabled.
    pub udp: bool,
    /// Local target host the client forwards to (`-l/--local-host`).
    pub local_host: Option<String>,
    /// Local target port the client forwards to.
    pub local_port: Option<u16>,
    /// Client's `--max-conns` cap (None when unset).
    pub max_conns: Option<usize>,
    /// VPN overlay address (if applicable).
    pub overlay: Option<String>,
    /// Direct QUIC path active.
    pub vpn_direct: bool,
    /// Active proxied connections.
    pub active: usize,
    /// Seconds since connection registered.
    pub uptime_secs: u64,
    /// Relay tx bytes.
    pub relay_tx_bytes: u64,
    /// Relay rx bytes.
    pub relay_rx_bytes: u64,
    /// Proxied connections that successfully opened a direct QUIC stream
    /// (`--udp` tunnels only; 0 otherwise). Successful opens ONLY — as an
    /// attempt counter this climbs during a total UDP blackout and says the
    /// opposite of the truth.
    #[serde(default)]
    pub direct_stream_opens: u64,
    /// Proxied connections that asked for the direct path and were served on
    /// the warm TCP relay instead (`--udp` tunnels only; 0 otherwise).
    #[serde(default)]
    pub direct_fallbacks: u64,
    /// Live QUIC carriers in this tunnel's direct pool (`--udp` only).
    #[serde(default)]
    pub direct_pool: usize,
    /// Why there is no direct connection, when it is this server that refused it.
    #[serde(default)]
    pub path_reason: Option<String>,
    /// Transport the LAST proxied connection actually used: `unknown`, `relay`
    /// or `direct`. No counter can express this, and without it a tunnel that
    /// negotiated `--udp` and has since fallen back for every connection looks
    /// exactly like a healthy direct one.
    #[serde(default)]
    pub current_path: String,
    /// Which client implementation established this tunnel.
    pub transport: crate::admin::Transport,
    /// Identity presented at authentication (SSH) or `None` (native `bore`).
    pub identity: Option<String>,
    /// What the client says it is: `bore --version` of a native client, the SSH
    /// identification string of a gateway client, `None` when not reported (a
    /// `bore` older than the field). Client-declared, sanitized, display-only.
    pub client_version: Option<String>,
    /// How `client_version` compares with this server's build.
    pub client_version_status: crate::admin::ClientVersionStatus,
}

/// Secret tunnel entry (role=SecretProvider or SecretConsumer).
#[derive(Serialize, Clone)]
pub struct SecretView {
    /// Stable id.
    pub id: u64,
    /// SecretProvider or SecretConsumer.
    pub role: String,
    /// Remote peer address (string).
    pub peer: String,
    /// Secret tunnel id.
    pub secret_id: Option<String>,
    /// Operator notes.
    pub notes: Option<String>,
    /// HTTP Basic auth enforced.
    pub basic_auth: bool,
    /// Number of parallel TCP carrier connections (1 = single-connection path).
    pub carriers: u16,
    /// UDP direct-path enabled.
    pub udp: bool,
    /// Client runs with `--auto-reconnect`.
    pub auto_reconnect: bool,
    /// Provider requested HTTP access logging (`--webserver-log`).
    pub webserver_log: bool,
    /// Consumer's local proxy listen port (`--local-proxy-port`).
    pub local_proxy_port: Option<u16>,
    /// Provider's local target host (`-l/--local-host`).
    pub local_host: Option<String>,
    /// Provider's local target port.
    pub local_port: Option<u16>,
    /// `--nat-udp-preferred-port` (None when unset).
    pub nat_udp_preferred_port: Option<u16>,
    /// `--nat-udp-release-timeout` seconds (None when unset).
    pub nat_udp_release_timeout: Option<u64>,
    /// `--stun-server`, if any.
    pub stun_server: Option<String>,
    /// `--upnp` enabled.
    pub upnp: bool,
    /// `--try-port-prediction` enabled.
    pub try_port_prediction: bool,
    /// Provider's `--max-conns` cap (None when unset).
    pub max_conns: Option<usize>,
    /// Active proxied connections.
    pub active: usize,
    /// Seconds since connection registered.
    pub uptime_secs: u64,
    /// Relay tx bytes.
    pub relay_tx_bytes: u64,
    /// Relay rx bytes.
    pub relay_rx_bytes: u64,
    /// Client implementation (Bore native or SSH gateway).
    pub transport: crate::admin::Transport,
    /// Identity presented by SSH client authentication (SSH only; None for native Bore).
    pub identity: Option<String>,
    /// What the client says it is: `bore --version` of a native client, the SSH
    /// identification string of a gateway client, `None` when not reported (a
    /// `bore` older than the field). Client-declared, sanitized, display-only.
    pub client_version: Option<String>,
    /// How `client_version` compares with this server's build.
    pub client_version_status: crate::admin::ClientVersionStatus,
    /// Which data path this tunnel's connections actually use: `"direct"`,
    /// `"relay"` or `"unknown"` (S-1).
    ///
    /// Derived the way [`TunnelView::current_path`] is (P-10): a consumer that
    /// never asked for `--udp` has exactly one possible path and reads
    /// `"relay"`, never `"unknown"`. It stays `"unknown"` only in the one case
    /// with no answer — a `--udp` consumer that was brokered a punch and has
    /// not reported its outcome yet.
    ///
    /// Unlike vhost/public/ssh-jump this cannot be observed by the server: a
    /// secret tunnel's direct path runs consumer↔provider and never reaches
    /// it, so the value comes from
    /// [`crate::shared::ClientMessage::SecretPathReport`].
    pub current_path: String,
    /// How many times this consumer reported falling back to the relay after
    /// asking for a direct path. Counted on the TRANSITION, so a permanently
    /// relayed tunnel reads 1, not one per reconnect.
    pub direct_fallbacks: u64,
    /// Why the direct path is not in use, as the consumer reported it (or as
    /// the server recorded when it refused the punch). `None` while direct.
    pub path_reason: Option<String>,
}

/// Vhost subdomain provider.
///
/// Mirrors [`TunnelView`]'s execution-info fields (peer/notes/flags/uptime/bytes)
/// so the dashboard's Vhost section can present the same columns as Tunnels, plus
/// the vhost-only fields (headers, direct pool). Built from a self-sufficient
/// [`crate::vhost::VhostEntry`] (no admin-registry join).
#[derive(Serialize, Clone)]
pub struct VhostView {
    /// Subdomain label.
    pub subdomain: String,
    /// Remote peer address of the provider's control connection (string).
    pub peer: String,
    /// Operator notes (`--notes`).
    pub notes: Option<String>,
    /// HTTP Basic auth enforced by the provider (display only).
    pub basic_auth: bool,
    /// Provider requested the QUIC direct data path (`--udp`).
    pub udp: bool,
    /// Provider runs with `--auto-reconnect`.
    pub auto_reconnect: bool,
    /// Provider requested HTTP access logging (`--webserver-log`).
    pub webserver_log: bool,
    /// Provider's local target host (`-l/--local-host`).
    pub local_host: Option<String>,
    /// Provider's local target port.
    pub local_port: Option<u16>,
    /// Seconds since the provider registered.
    pub uptime_secs: u64,
    /// Bytes sent to the visitors of this subdomain, on either path.
    pub relay_tx_bytes: u64,
    /// Bytes received from the visitors of this subdomain, on either path.
    pub relay_rx_bytes: u64,
    /// Active proxied connections.
    pub active: usize,
    /// Number of parallel carrier TCP streams.
    pub carriers: u16,
    /// Count of SUCCESSFUL direct QUIC stream opens (QUIC-only).
    ///
    /// Successful, not attempted (phase 05.3): the attempt counter climbed
    /// during a measured total UDP blackout, so it could not answer the one
    /// question it looked like it answered.
    pub direct_stream_opens: u64,
    /// Proxied requests that wanted the direct path and were served by the warm
    /// TCP relay instead (QUIC-only; `--udp` tunnels only).
    #[serde(default)]
    pub direct_fallbacks: u64,
    /// Transport the most recent proxied connection actually used:
    /// `"direct"`, `"relay"` or `"unknown"`.
    ///
    /// The counters above cannot express this — a tunnel that negotiated direct
    /// and has since fallen back for every connection looks identical to a
    /// healthy direct one — and it is what an operator actually asks.
    #[serde(default)]
    pub current_path: String,
    /// Carriers the server currently WANTS in this provider's pool.
    ///
    /// Distinct from `carriers` (the live pool size) on an adaptive
    /// (`--carriers 0`) tunnel, where lowering the target deliberately does not
    /// tear down established carriers.
    #[serde(default)]
    pub carrier_target: usize,
    /// Injected request-header names (sanitized, no sensitive values).
    pub request_headers: Vec<String>,
    /// Injected response-header names (sanitized, no sensitive values).
    pub response_headers: Vec<String>,
    /// Request header key-value pairs.
    pub request_header_pairs: Vec<(String, String)>,
    /// Response header key-value pairs.
    pub response_header_pairs: Vec<(String, String)>,
    /// Size of the direct QUIC connection pool.
    pub direct_pool: usize,
    /// Why there is no direct connection, when it is this server that refused it.
    #[serde(default)]
    pub path_reason: Option<String>,
    /// TLS termination.
    pub tls: bool,
    /// Client implementation (Bore native or SSH gateway).
    pub transport: crate::admin::Transport,
    /// Identity presented by SSH client authentication (SSH only; None for native Bore).
    pub identity: Option<String>,
    /// What the client says it is: `bore --version` of a native client, the SSH
    /// identification string of a gateway client, `None` when not reported (a
    /// `bore` older than the field). Client-declared, sanitized, display-only.
    pub client_version: Option<String>,
    /// How `client_version` compares with this server's build.
    pub client_version_status: crate::admin::ClientVersionStatus,
}

/// Sanitized SSH jump-host provider state.
#[derive(Serialize, Clone)]
pub struct SshJumpView {
    /// Stable admin-registry id.
    pub id: u64,
    /// Full hostname operators use as the ProxyJump destination.
    pub hostname: String,
    /// Exact target SSH port registered by the provider.
    pub ssh_port: u16,
    /// Remote address of the provider control connection.
    pub peer: String,
    /// Provider class (`native` or `ssh`); never an account name.
    pub provider_type: String,
    /// Operator notes.
    pub notes: Option<String>,
    /// Number of carriers requested by the native provider.
    pub requested_carriers: u16,
    /// Effective bounded carrier count.
    pub effective_carriers: u16,
    /// Whether the provider requested direct QUIC.
    pub udp_requested: bool,
    /// Whether at least one direct QUIC carrier is live.
    pub udp_active: bool,
    /// Number of live direct QUIC carriers.
    pub direct_carriers: usize,
    /// SSH channels successfully opened over direct QUIC.
    pub direct_stream_opens: u64,
    /// UDP-requesting SSH channels that fell back to warm TCP.
    pub direct_fallbacks: u64,
    /// Why there is no direct connection, when it is this server that refused it.
    pub path_reason: Option<String>,
    /// Provider auto-reconnect setting.
    pub auto_reconnect: bool,
    /// Per-provider concurrent connection cap.
    pub max_conns: Option<usize>,
    /// Live SSH channels using this provider.
    pub active_connections: usize,
    /// Seconds since registration.
    pub uptime_secs: u64,
    /// Relay bytes sent toward the SSH client.
    pub relay_tx_bytes: u64,
    /// Relay bytes received from the SSH client.
    pub relay_rx_bytes: u64,
    /// Direct bytes sent toward the SSH client.
    pub direct_tx_bytes: u64,
    /// Direct bytes received from the SSH client.
    pub direct_rx_bytes: u64,
    /// Provider-local target host intentionally supplied in registration metadata.
    pub local_host: String,
    /// Provider-local target port.
    pub local_port: u16,
    /// What the client says it is: `bore --version` of a native client, the SSH
    /// identification string of a gateway client, `None` when not reported (a
    /// `bore` older than the field). Client-declared, sanitized, display-only.
    pub client_version: Option<String>,
    /// How `client_version` compares with this server's build.
    pub client_version_status: crate::admin::ClientVersionStatus,
}

/// VPN link (listener or connector).
#[cfg(feature = "vpn")]
#[derive(Serialize, Clone)]
pub struct VpnLinkView {
    /// Stable per-connection id.
    pub id: u64,
    /// Shared VPN link identifier (the `--id`); listener and connector(s) of the
    /// same tunnel share it. Used by the UI to group the two sides together.
    pub link_id: String,
    /// VpnListener or VpnConnector.
    pub role: String,
    /// Real peer address.
    pub peer: String,
    /// Operator note supplied with `--notes` on this side.
    pub notes: Option<String>,
    /// Overlay CIDR (e.g., "10.99.0.1/32").
    pub overlay: Option<String>,
    /// Advertised routes (as strings).
    pub advertised: Vec<String>,
    /// Number of parallel carrier QUIC connections.
    pub carriers: u16,
    /// Direct QUIC path active.
    pub direct: bool,
    /// Active path ("direct" if direct, else "relay").
    pub path: String,
    /// Bytes sent to this side through the server. What goes over the direct path
    /// does not pass here and is not known.
    pub relay_tx_bytes: u64,
    /// Bytes received from this side through the server. Of a hub, both are those
    /// of the clients connected now.
    pub relay_rx_bytes: u64,
    /// Seconds since connection registered.
    pub uptime_secs: u64,
    /// Link mode (1:1 for single peer, hub for multi-peer).
    pub mode: String,
    /// Auto-reconnect enabled.
    pub auto_reconnect: bool,
    /// Display-only: relay-only mode (no direct QUIC).
    pub relay_only: bool,
    /// Display-only: MTU pinning enabled.
    pub pin_mtu: bool,
    /// Display-only: TUN interface MTU.
    pub mtu: Option<u16>,
    /// Display-only: forward-accept iptables rule inserted.
    pub forward_accept: bool,
    /// Display-only: NAT masquerade enabled.
    pub nat_masquerade: bool,
    /// Display-only: route accept/refuse policy summary.
    pub route_policy: Option<String>,
    /// Display-only: client's `--nat-udp-preferred-port` (None when unset).
    pub nat_udp_port: Option<u16>,
    /// Hub peers (if this is a hub listener).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hub_peers: Option<Vec<VpnPeerView>>,
    /// How many clients this hub takes. `null` when it is not one.
    #[serde(default)]
    pub max_clients: Option<u16>,
    /// What else this side was started with. `null` when the client is older than
    /// 2.2.0 and does not say: then `auto_reconnect` says nothing either.
    #[serde(default)]
    pub options: Option<crate::shared::VpnOptions>,
    /// What the client says it is: `bore --version` of a native client, the SSH
    /// identification string of a gateway client, `None` when not reported (a
    /// `bore` older than the field). Client-declared, sanitized, display-only.
    pub client_version: Option<String>,
    /// How `client_version` compares with this server's build.
    pub client_version_status: crate::admin::ClientVersionStatus,
}

/// VPN hub peer (member of a hub listener).
#[cfg(feature = "vpn")]
#[derive(Serialize, Clone)]
pub struct VpnPeerView {
    /// Monotonic peer id within the hub.
    pub peer_id: u32,
    /// Peer's overlay address.
    pub overlay: String,
    /// Real peer address.
    pub peer: String,
    /// Networks this client exposes: always none, a hub does not take any from
    /// its clients.
    pub advertised: Vec<String>,
    /// What the client says it is: `bore --version` of a native client, the SSH
    /// identification string of a gateway client, `None` when not reported (a
    /// `bore` older than the field). Client-declared, sanitized, display-only.
    pub client_version: Option<String>,
    /// How `client_version` compares with this server's build.
    pub client_version_status: crate::admin::ClientVersionStatus,
}

/// TLS certificate expiry.
#[derive(Serialize, Clone)]
pub struct CertView {
    /// Label (e.g., "control", "vhost:example.com").
    pub label: String,
    /// Path to cert file.
    pub path: Option<String>,
    /// X.509 subject CN.
    pub subject: Option<String>,
    /// Subject Alt Names.
    pub sans: Vec<String>,
    /// not_before (RFC3339).
    pub not_before: Option<String>,
    /// not_after (RFC3339).
    pub not_after: Option<String>,
    /// Signed integer days remaining (negative = expired).
    pub days_remaining: i64,
    /// True if days_remaining <= 30.
    pub expiring: bool,
    /// Error message if parsing failed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// One static subdomain reservation as read from the live merged vhost
/// configuration (F-6).
///
/// Header values are carried, not just names, because the per-tunnel
/// [`VhostView`] already exposes the resolved pairs and the SSH gateway prints
/// them to the connecting client; withholding them only here would make the
/// endpoint an operator reads the least truthful view of the same data. The
/// admin API is token-gated.
#[derive(Serialize, Clone, PartialEq, Eq, Debug)]
pub struct VhostReservationView {
    /// Client id allowed to register this subdomain.
    pub client_id: String,
    /// Reserved subdomain label.
    pub subdomain: String,
    /// Request headers merged over the defaults for this subdomain.
    pub headers: BTreeMap<String, String>,
    /// Response headers merged over the defaults for this subdomain.
    pub response_headers: BTreeMap<String, String>,
    /// Whether registering it also needs a key. The key itself is never sent.
    pub keyed: bool,
}

/// Server startup configuration (sanitized, D11).
#[derive(Serialize, Clone)]
pub struct ConfigView {
    /// Version string of the running server binary: `"<semver> - <branch> - <sha8>"`.
    ///
    /// Reported so that an operator — or a measurement campaign — can name the
    /// build without shell access to the host. Same constant the binary's
    /// `--version` prints, so the two can never disagree.
    pub server_version: String,
    /// Port range forwarded.
    pub port_range: String,
    /// Control port.
    pub control_port: u16,
    /// Max concurrent proxied connections on the whole server.
    pub max_conns: u32,
    /// Server cap on one vhost or public tunnel (`0` = none).
    pub max_conns_per_tunnel: u32,
    /// Server cap on one visitor address (`0` = none).
    pub max_conns_per_ip: u32,
    /// Max parallel carriers per tunnel.
    pub max_carriers: u16,
    /// Bind address for control/tunnels.
    pub bind_addr: String,
    /// Bind address for tunnel listeners.
    pub bind_tunnels: String,
    /// UDP direct path enabled.
    pub udp: bool,
    /// UDP socket buffer tuning (informational).
    pub udp_socket_send_buffer: Option<usize>,
    /// UDP socket receive buffer size.
    pub udp_socket_recv_buffer: Option<usize>,
    /// UDP stream receive window (human string, e.g., "16MiB").
    pub udp_stream_receive_window: String,
    /// UDP connection receive window (human string, e.g., "16MiB").
    pub udp_connection_receive_window: String,
    /// UDP send window (human string, e.g., "64MiB").
    pub udp_send_window: String,
    /// Max native QUIC bidi streams the server allows.
    pub udp_max_streams: u32,
    /// Per-direction relay buffer size (human string, e.g. "256KiB").
    ///
    /// Reported because `BORE_PROXY_BUFFER_SIZE` is read once into a
    /// `OnceLock` inside `shared::proxy_buffer_size()` and logged only at
    /// `trace`, so an operator who set it had no way to confirm it took
    /// effect — the same shape as the F-6 gap phase 06 closed for the vhost
    /// headers. Derived on every read, never a startup literal.
    pub proxy_buffer_size: String,
    /// Keep-alive interval on a direct-path QUIC connection, in milliseconds.
    ///
    /// `None` when the `udp` feature is not compiled in (there is no direct
    /// path to describe). Reported for the same reason as
    /// `proxy_buffer_size`: `BORE_DIRECT_QUIC_KEEPALIVE_MS` and
    /// `BORE_DIRECT_QUIC_IDLE_MS` are resolved deep inside the QUIC transport
    /// config and the resolver may *tighten* the requested keep-alive, so an
    /// operator has no other way to see what actually took effect. Derived on
    /// every read, never a startup literal.
    pub direct_quic_keepalive_ms: Option<u64>,
    /// Idle timeout on a direct-path QUIC connection, in milliseconds.
    ///
    /// This is also the width of the window in which requests committed to a
    /// direct stream are lost after UDP disappears (the residual F-14 gap), so
    /// it is the one number an operator tuning fallback behaviour needs to see.
    pub direct_quic_idle_ms: Option<u64>,
    /// Aggregate direct-UDP admission slots, when `--udp-memory-budget` is set.
    ///
    /// `None` is the historical unbounded path (per-connection ceiling, no
    /// server-wide bound) and is what an unconfigured server reports. A number
    /// is the exact count of concurrent direct connections admitted before the
    /// rest fall back to the warm TCP relay, so it is the one value that says
    /// whether the budget is doing anything.
    pub udp_direct_slots: Option<u32>,
    /// Web-transfer browser surface enabled via `--web-transfer-base-url`.
    pub web_transfer_enabled: bool,
    /// Same-origin root enabling it; `None` (JSON null) means disabled.
    pub web_transfer_base_origin: Option<String>,
    /// Configured web-transfer TOTALS. Every one of them is immutable
    /// configuration, never a live gauge (P-11): the matching gauges live on
    /// `MetricsView` and a `null` here means the service is disabled, never
    /// "saturated". `web_transfer_stun_count` is a COUNT on purpose — the
    /// STUN list itself is never published.
    #[serde(default)]
    pub web_transfer_max_rooms: Option<u64>,
    /// Global peer cap.
    #[serde(default)]
    pub web_transfer_max_peers: Option<u64>,
    /// Per-room peer cap.
    #[serde(default)]
    pub web_transfer_max_peers_per_room: Option<u64>,
    /// Per-peer offer cap.
    #[serde(default)]
    pub web_transfer_max_offers_per_peer: Option<u64>,
    /// Per-offer manifest entry cap.
    #[serde(default)]
    pub web_transfer_max_entries_per_offer: Option<u64>,
    /// Per-offer logical byte cap.
    #[serde(default)]
    pub web_transfer_max_offer_bytes: Option<u64>,
    /// Per-room metadata cap in bytes.
    #[serde(default)]
    pub web_transfer_max_metadata_per_room: Option<u64>,
    /// Server-wide metadata cap in bytes.
    #[serde(default)]
    pub web_transfer_max_metadata_total: Option<u64>,
    /// Per-peer concurrent transfer cap.
    #[serde(default)]
    pub web_transfer_max_transfers_per_peer: Option<u64>,
    /// Server-wide relay-pair cap.
    #[serde(default)]
    pub web_transfer_max_relays: Option<u64>,
    /// Per-room relay rate in bytes per second (0 disables throttling).
    #[serde(default)]
    pub web_transfer_relay_rate_bytes_per_second: Option<u64>,
    /// Grace after an abnormal owner loss, in seconds.
    #[serde(default)]
    pub web_transfer_owner_grace_seconds: Option<u64>,
    /// How many STUN servers are brokered to browsers. The list itself is
    /// deliberately absent: a count answers "is ICE configured", a list
    /// publishes infrastructure the admin view has no reason to expose.
    #[serde(default)]
    pub web_transfer_stun_count: Option<u64>,
    /// Fast link transfer configuration, or `null` when the service is
    /// disabled (D6). Never includes the upload credential.
    #[serde(default)]
    pub fast_link: Option<crate::fast_link::FastLinkConfigView>,
    /// Bind domain for control/tunnel endpoints.
    pub bind_domain: Option<String>,
    /// HSTS header value for HTTPS control port.
    pub control_hsts: String,
    /// VPN enabled.
    #[cfg(feature = "vpn")]
    pub vpn_enabled: bool,
    /// VPN overlay pool CIDR.
    #[cfg(feature = "vpn")]
    pub vpn_pool: Option<String>,
    /// Max concurrent VPN links.
    #[cfg(feature = "vpn")]
    pub vpn_max_links: u32,
    /// Overlay subnet prefix per hub.
    #[cfg(feature = "vpn")]
    pub vpn_hub_prefix: u8,
    /// VPN UDP hole-punch timeout in seconds.
    #[cfg(feature = "vpn")]
    pub vpn_punch_timeout: Option<u64>,
    /// Vhost reverse-proxy enabled.
    pub vhost_enabled: bool,
    /// Vhost base domain.
    pub vhost_base_domain: Option<String>,
    /// Vhost HTTP port.
    pub vhost_http_port: Option<u16>,
    /// Vhost HTTPS port.
    pub vhost_https_port: Option<u16>,
    /// Vhost QUIC port (UDP direct path).
    pub vhost_quic_port: Option<u16>,
    /// Configured UDP port of the RFC 5780 ALTERNATE STUN socket, or `0` when
    /// it takes an ephemeral one (the default).
    ///
    /// The CONFIGURED value, never the port the socket ended up on: those
    /// differ exactly when the operator did NOT pin it, and in that case there
    /// is nothing to pin a firewall rule to either — the socket only ever
    /// sends. `None` = a server too old to have the field, which is also a
    /// server whose clients cannot measure their NAT filtering.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stun_alt_port: Option<u16>,
    /// Vhost frontend mode (http, https, both, redirect-https, auto).
    pub vhost_mode: Option<String>,
    /// Vhost configuration file path.
    pub vhost_config: Option<String>,
    /// Vhost certificate file path.
    pub vhost_cert_file: Option<String>,
    /// Request headers injected on every vhost route (`default_headers` in
    /// `vhost.yml`), from the LIVE merged configuration — never a startup
    /// snapshot (F-6, phase 06.4).
    pub vhost_default_request_headers: BTreeMap<String, String>,
    /// Response headers injected on every routed vhost response
    /// (`default_response_headers`), from the live merged configuration.
    pub vhost_default_response_headers: BTreeMap<String, String>,
    /// Static subdomain reservations from the live merged configuration.
    pub vhost_reservations: Vec<VhostReservationView>,
    /// TLS enabled on control port.
    pub tls: bool,
    /// SSH gateway enabled.
    pub ssh_gateway: bool,
    /// SSH jump-host routing enabled.
    pub ssh_jump_enabled: bool,
    /// SSH jump base domain.
    pub ssh_jump_base_domain: Option<String>,
    /// Jump routing requires username-bound classic gateway authentication.
    pub ssh_jump_classic_auth_required: bool,
    /// Shared server-direct QUIC UDP port reserved for jump providers.
    pub ssh_jump_direct_quic_port: Option<u16>,
    /// SSH gateway listen port (if enabled).
    pub ssh_port: Option<u16>,
    /// SSH advertised address (if configured).
    pub ssh_advertise_address: Option<String>,
    /// SSH advertised port (if configured).
    pub ssh_advertise_port: Option<u16>,
    /// SSH public-key auth enabled.
    pub ssh_auth_pubkey: bool,
    /// SSH password auth enabled.
    pub ssh_auth_password: bool,
    /// SSH banner text enabled.
    pub ssh_banner: bool,
    /// SSH host key file path (no secret material).
    pub ssh_host_key_file: Option<String>,
}

/// Server metrics: uptime, memory, bandwidth, live counts.
#[derive(Serialize, Clone)]
pub struct MetricsView {
    /// Seconds since server started.
    pub uptime_secs: u64,
    /// Process RSS in bytes (Option: Linux only, None on other platforms).
    pub mem_rss_bytes: Option<u64>,
    /// Bytes sent to visitors by all tunnels since the server started.
    pub bandwidth_tx_bytes: u64,
    /// Bytes received from visitors by all tunnels since the server started.
    pub bandwidth_rx_bytes: u64,
    /// Number of live public tunnels (Role::Public).
    pub public_tunnels: usize,
    /// Number of live secret tunnels: one for each id, whoever uses it.
    pub secret_tunnels: usize,
    /// Number of live vhost domains.
    pub vhost_domains: usize,
    /// Number of live SSH jump-host providers.
    pub ssh_jump_hosts: usize,
    /// Number of live VPN links (cfg vpn).
    #[cfg(feature = "vpn")]
    pub vpn_links: usize,
    /// Connections open now in all tunnels and vhosts.
    pub active_connections: usize,
    /// Places of `--max-conns` taken now. More than `active_connections` when SSH
    /// or VPN clients are connected: each of them takes one too.
    pub conn_slots_used: usize,
    /// All the places of `--max-conns`.
    pub conn_slots_total: usize,
    /// Native clients with a wrong secret or reservation key.
    pub auth_failures: u64,
    /// Connections turned away because a limit was reached.
    pub conn_rejections: u64,
    /// Tunnels that asked for the direct UDP path.
    pub udp_tunnels: usize,
    /// Those of them that are on it now, by the last connection they served.
    pub udp_tunnels_direct: usize,
    /// Connections that wanted the direct UDP path and were served over TCP, in
    /// public tunnels, vhosts and jump hosts.
    pub direct_fallbacks: u64,
    /// Direct admissions refused because the server-wide direct-path memory
    /// budget (`--udp-memory-budget`) was full. Each one is a carrier that took
    /// the warm TCP relay instead; no request fails. Always 0 when no budget is
    /// configured.
    pub direct_budget_refusals: u64,
    /// Direct-path admission slots still FREE right now, when
    /// `--udp-memory-budget` is configured (`None` when it is not, which is
    /// the unbounded historical behaviour). The CONFIGURED total lives in
    /// `ConfigView::udp_direct_slots`; this is the live gauge, and the pair
    /// answers "is the budget saturated?" — a question `direct_budget_refusals`
    /// can only answer after the fact.
    #[serde(default)]
    pub udp_direct_slots_available: Option<u32>,
    /// Server-side transmitted bytes per second (1s EWMA; 0 if sampler disabled).
    pub rate_tx_bps: u64,
    /// Server-side received bytes per second (1s EWMA; 0 if sampler disabled).
    pub rate_rx_bps: u64,
    /// Unix epoch seconds when metrics were sampled.
    pub ts: u64,
    /// Live web-transfer gauges and totals. All `None` when the service is
    /// disabled; a live gauge that is genuinely zero must read `0`, never
    /// `null` (P-11: zero available is the alarming value, and a truthiness
    /// check in the panel would hide exactly it).
    #[serde(default)]
    pub web_transfer_rooms_current: Option<u64>,
    /// Live peers across all rooms.
    #[serde(default)]
    pub web_transfer_peers_current: Option<u64>,
    /// Live offers across all rooms.
    #[serde(default)]
    pub web_transfer_offers_current: Option<u64>,
    /// Live catalog metadata bytes across all rooms.
    #[serde(default)]
    pub web_transfer_metadata_bytes_current: Option<u64>,
    /// Live (non-terminal) transfers.
    #[serde(default)]
    pub web_transfer_transfers_active: Option<u64>,
    /// Live relay pairs.
    #[serde(default)]
    pub web_transfer_relays_active: Option<u64>,
    /// Relay slots still free; the configured total is
    /// `ConfigView::web_transfer_max_relays`.
    #[serde(default)]
    pub web_transfer_relay_slots_available: Option<u64>,
    /// Cumulative ciphertext bytes forwarded by the relay.
    #[serde(default)]
    pub web_transfer_relay_ciphertext_bytes_total: Option<u64>,
    /// Cumulative attempts that carried verified bytes on the DIRECT path.
    #[serde(default)]
    pub web_transfer_direct_commits_total: Option<u64>,
    /// Cumulative attempts that carried verified bytes on the RELAY path.
    #[serde(default)]
    pub web_transfer_relay_commits_total: Option<u64>,
    /// Cumulative transfers that completed.
    #[serde(default)]
    pub web_transfer_completed_total: Option<u64>,
    /// Cumulative transfers that were cancelled.
    #[serde(default)]
    pub web_transfer_cancelled_total: Option<u64>,
    /// Cumulative admissions refused because a cap or rate was reached.
    #[serde(default)]
    pub web_transfer_rejected_total: Option<u64>,
    /// Live fast link transfer gauges and totals, or `null` when the service
    /// is disabled (D6). Never includes the upload credential.
    #[serde(default)]
    pub fast_link: Option<crate::fast_link::FastLinkMetricsView>,
    /// Number of tunnels of any kind opened through the SSH gateway.
    pub ssh_tunnels: usize,
    /// Count of native Bore transport tunnels.
    pub transport_bore: usize,
    /// Count of SSH gateway transport tunnels: the same as `ssh_tunnels`.
    pub transport_ssh: usize,
    /// The last 24 hours, a quarter of an hour at a time, the oldest first.
    #[serde(default)]
    pub last_day: Vec<crate::last_day::Quarter>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn t_ovrports() {
        // Phase 0.1: SummaryView serializes the 5 new port fields.
        let summary = SummaryView {
            version: "1.0.0 - main - abc1234".into(),
            control_port: 7835,
            tls: true,
            udp: false,
            vpn_enabled: false,
            vhost_enabled: true,
            uptime_secs: 42,
            public_tunnels: 1,
            secret_tunnels: 2,
            vhost_domains: 2,
            ssh_jump_hosts: 0,
            #[cfg(feature = "vpn")]
            vpn_links: 0,
            vhost_http_port: Some(80),
            vhost_https_port: Some(443),
            vhost_quic_port: Some(443),
            port_range: "5000-6000".into(),
            bind_tunnels: "0.0.0.0".into(),
            ssh_gateway: false,
            ssh_tunnels: 0,
            ssh_advertise_address: None,
            ssh_advertise_port: None,
        };
        let json = serde_json::to_value(&summary).unwrap();
        assert_eq!(json["vhost_http_port"], 80);
        assert_eq!(json["vhost_https_port"], 443);
        assert_eq!(json["vhost_quic_port"], 443);
        assert_eq!(json["port_range"], "5000-6000");
        assert_eq!(json["bind_tunnels"], "0.0.0.0");
    }

    #[test]
    fn t_vpnview() {
        // Phase 0.2: VpnLinkView has uptime_secs, path, mode, auto_reconnect; no relay field.
        #[cfg(feature = "vpn")]
        {
            let vpn = VpnLinkView {
                max_clients: None,
                options: None,
                id: 1,
                link_id: "site-a".into(),
                role: "vpnlistener".into(),
                peer: "10.0.0.1:1234".into(),
                notes: Some("edge".into()),
                overlay: Some("10.99.0.1/32".into()),
                advertised: vec!["10.0.0.0/24".into()],
                carriers: 4,
                direct: false,
                path: "relay".into(),
                relay_tx_bytes: 1024,
                relay_rx_bytes: 2048,
                uptime_secs: 600,
                mode: "1:1".into(),
                auto_reconnect: true,
                relay_only: false,
                pin_mtu: false,
                mtu: Some(1350),
                forward_accept: true,
                nat_masquerade: false,
                route_policy: None,
                nat_udp_port: Some(443),
                hub_peers: None,
                client_version: None,
                client_version_status: crate::admin::ClientVersionStatus::Unknown,
            };
            let json = serde_json::to_value(&vpn).unwrap();
            assert_eq!(json["path"], "relay");
            assert_eq!(json["uptime_secs"], 600);
            assert_eq!(json["mode"], "1:1");
            assert_eq!(json["auto_reconnect"], true);
            assert_eq!(json["link_id"], "site-a");
            assert_eq!(json["carriers"], 4);
            assert_eq!(json["nat_udp_port"], 443);
            assert_eq!(json["notes"], "edge");
            assert_eq!(json["forward_accept"], true);
            assert!(json["relay"].is_null(), "relay field must not exist");
        }
    }

    #[test]
    fn t_cfgpaths() {
        // Phase 0.3: ConfigView has vhost_config and vhost_cert_file paths.
        let config = ConfigView {
            server_version: crate::FULL_VERSION.to_string(),
            port_range: "5000-6000".into(),
            control_port: 7835,
            stun_alt_port: Some(0),
            max_conns: 100,
            max_conns_per_tunnel: 0,
            max_conns_per_ip: 0,
            max_carriers: 4,
            bind_addr: "0.0.0.0".into(),
            bind_tunnels: "0.0.0.0".into(),
            udp: false,
            udp_socket_send_buffer: None,
            udp_socket_recv_buffer: None,
            udp_stream_receive_window: "16MiB".into(),
            udp_connection_receive_window: "16MiB".into(),
            udp_send_window: "64MiB".into(),
            udp_max_streams: 4096,
            proxy_buffer_size: "256KiB".into(),
            direct_quic_keepalive_ms: Some(3_000),
            direct_quic_idle_ms: Some(10_000),
            udp_direct_slots: None,
            web_transfer_enabled: false,
            web_transfer_base_origin: None,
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
            fast_link: None,
            bind_domain: None,
            control_hsts: "max-age=31536000".into(),
            #[cfg(feature = "vpn")]
            vpn_enabled: false,
            #[cfg(feature = "vpn")]
            vpn_pool: None,
            #[cfg(feature = "vpn")]
            vpn_max_links: 100,
            #[cfg(feature = "vpn")]
            vpn_hub_prefix: 24,
            #[cfg(feature = "vpn")]
            vpn_punch_timeout: Some(10),
            vhost_enabled: true,
            vhost_base_domain: Some("example.com".into()),
            vhost_http_port: Some(80),
            vhost_https_port: Some(443),
            vhost_quic_port: Some(443),
            vhost_mode: Some("https".into()),
            vhost_config: Some("/etc/bore/vhost.toml".into()),
            vhost_cert_file: Some("/certs/fullchain.pem".into()),
            vhost_default_request_headers: Default::default(),
            vhost_default_response_headers: Default::default(),
            vhost_reservations: Vec::new(),
            tls: true,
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
        };
        let json = serde_json::to_value(&config).unwrap();
        assert_eq!(json["vhost_config"], "/etc/bore/vhost.toml");
        assert_eq!(json["vhost_cert_file"], "/certs/fullchain.pem");
        // Verify no secrets leaked
        assert!(json.get("key").is_none());
        assert!(json.get("password").is_none());
    }

    #[test]
    fn t_metactive() {
        // Phase 0.4: MetricsView has active_connections field.
        let metrics = MetricsView {
            uptime_secs: 100,
            mem_rss_bytes: Some(100000),
            bandwidth_tx_bytes: 1000,
            bandwidth_rx_bytes: 2000,
            public_tunnels: 2,
            secret_tunnels: 1,
            vhost_domains: 1,
            ssh_jump_hosts: 0,
            #[cfg(feature = "vpn")]
            vpn_links: 0,
            active_connections: 42,
            conn_slots_used: 0,
            conn_slots_total: 0,
            auth_failures: 0,
            conn_rejections: 0,
            udp_tunnels: 0,
            udp_tunnels_direct: 0,
            direct_fallbacks: 0,
            direct_budget_refusals: 0,
            udp_direct_slots_available: None,
            rate_tx_bps: 0,
            rate_rx_bps: 0,
            ts: 0,
            web_transfer_rooms_current: None,
            web_transfer_peers_current: None,
            web_transfer_offers_current: None,
            web_transfer_metadata_bytes_current: None,
            web_transfer_transfers_active: None,
            web_transfer_relays_active: None,
            web_transfer_relay_slots_available: None,
            web_transfer_relay_ciphertext_bytes_total: None,
            web_transfer_direct_commits_total: None,
            web_transfer_relay_commits_total: None,
            web_transfer_completed_total: None,
            web_transfer_cancelled_total: None,
            web_transfer_rejected_total: None,
            fast_link: None,
            ssh_tunnels: 0,
            transport_bore: 0,
            transport_ssh: 0,
            last_day: Vec::new(),
        };
        let json = serde_json::to_value(&metrics).unwrap();
        assert_eq!(json["active_connections"], 42);
    }

    #[test]
    fn t_metcount() {
        // Phase 1.1: MetricsView has auth_failures, conn_rejections, direct_fallbacks.
        let metrics = MetricsView {
            uptime_secs: 100,
            mem_rss_bytes: Some(100000),
            bandwidth_tx_bytes: 1000,
            bandwidth_rx_bytes: 2000,
            public_tunnels: 2,
            secret_tunnels: 1,
            vhost_domains: 1,
            ssh_jump_hosts: 0,
            #[cfg(feature = "vpn")]
            vpn_links: 0,
            active_connections: 10,
            conn_slots_used: 0,
            conn_slots_total: 0,
            auth_failures: 5,
            conn_rejections: 3,
            udp_tunnels: 0,
            udp_tunnels_direct: 0,
            direct_fallbacks: 2,
            direct_budget_refusals: 5,
            udp_direct_slots_available: Some(30),
            rate_tx_bps: 0,
            rate_rx_bps: 0,
            ts: 0,
            web_transfer_rooms_current: None,
            web_transfer_peers_current: None,
            web_transfer_offers_current: None,
            web_transfer_metadata_bytes_current: None,
            web_transfer_transfers_active: None,
            web_transfer_relays_active: None,
            web_transfer_relay_slots_available: None,
            web_transfer_relay_ciphertext_bytes_total: None,
            web_transfer_direct_commits_total: None,
            web_transfer_relay_commits_total: None,
            web_transfer_completed_total: None,
            web_transfer_cancelled_total: None,
            web_transfer_rejected_total: None,
            fast_link: None,
            ssh_tunnels: 0,
            transport_bore: 0,
            transport_ssh: 0,
            last_day: Vec::new(),
        };
        let json = serde_json::to_value(&metrics).unwrap();
        assert_eq!(json["auth_failures"], 5);
        assert_eq!(json["conn_rejections"], 3);
        assert_eq!(json["direct_fallbacks"], 2);
        assert_eq!(json["direct_budget_refusals"], 5);
        assert_eq!(json["udp_direct_slots_available"], 30);
    }

    #[test]
    fn t_views_serialize_stable() {
        // Test that each struct serializes with expected snake_case keys.
        let summary = SummaryView {
            version: "1.0.0 - main - abc1234".into(),
            control_port: 7835,
            tls: true,
            udp: false,
            vpn_enabled: false,
            vhost_enabled: true,
            uptime_secs: 42,
            public_tunnels: 1,
            secret_tunnels: 2,
            vhost_domains: 2,
            ssh_jump_hosts: 0,
            #[cfg(feature = "vpn")]
            vpn_links: 0,
            vhost_http_port: None,
            vhost_https_port: None,
            vhost_quic_port: None,
            port_range: "5000-6000".into(),
            bind_tunnels: "0.0.0.0".into(),
            ssh_gateway: false,
            ssh_tunnels: 0,
            ssh_advertise_address: None,
            ssh_advertise_port: None,
        };
        let json = serde_json::to_value(&summary).unwrap();
        assert!(json["version"].is_string());
        assert!(json["control_port"].is_number());
        assert!(json["tls"].is_boolean());
        assert!(json["uptime_secs"].is_number());
        assert!(json["public_tunnels"].is_number());
        assert!(json["secret_tunnels"].is_number());
        assert!(json["vhost_domains"].is_number());
        // Verify no legacy live_* fields
        assert!(json["live_tunnels"].is_null());
        assert!(json["live_vhost"].is_null());
        #[cfg(feature = "vpn")]
        assert!(json["live_vpn_links"].is_null());

        let tunnel = TunnelView {
            id: 1,
            peer: "10.0.0.1:54321".into(),
            public_port: Some(9000),
            notes: Some("test".into()),
            basic_auth: false,
            https: true,
            force_https: true,
            carriers: 4,
            auto_reconnect: true,
            webserver_log: true,
            udp: false,
            local_host: Some("127.0.0.1".into()),
            local_port: Some(8080),
            max_conns: Some(50),
            overlay: None,
            vpn_direct: false,
            active: 0,
            uptime_secs: 10,
            relay_tx_bytes: 1024,
            relay_rx_bytes: 2048,
            direct_stream_opens: 7,
            direct_fallbacks: 2,
            direct_pool: 3,
            path_reason: None,
            current_path: "direct".into(),
            transport: crate::admin::Transport::Bore,
            identity: None,
            client_version: None,
            client_version_status: crate::admin::ClientVersionStatus::Unknown,
        };
        let json = serde_json::to_value(&tunnel).unwrap();
        assert!(json["public_port"].is_number());
        assert!(json["relay_tx_bytes"].is_number());
        // BUG-3: carriers + auto_reconnect + force_https must reach the JSON.
        assert_eq!(json["carriers"], 4);
        assert_eq!(json["auto_reconnect"], true);
        assert_eq!(json["force_https"], true);
        // The public-tunnel direct-path fields must reach the JSON: without
        // them a `--udp` tunnel that has silently fallen back to the relay for
        // every connection is indistinguishable from a healthy direct one.
        assert_eq!(json["direct_stream_opens"], 7);
        assert_eq!(json["direct_fallbacks"], 2);
        assert_eq!(json["direct_pool"], 3);
        assert_eq!(json["current_path"], "direct");
        // webserver_log must reach the JSON (flag-visibility parity).
        assert_eq!(json["webserver_log"], true);

        let config = ConfigView {
            server_version: crate::FULL_VERSION.to_string(),
            port_range: "5000-6000".into(),
            control_port: 7835,
            max_conns: 100,
            max_conns_per_tunnel: 0,
            max_conns_per_ip: 0,
            max_carriers: 4,
            bind_addr: "0.0.0.0".into(),
            bind_tunnels: "0.0.0.0".into(),
            udp: false,
            udp_socket_send_buffer: None,
            udp_socket_recv_buffer: None,
            udp_stream_receive_window: "16MiB".into(),
            udp_connection_receive_window: "16MiB".into(),
            udp_send_window: "64MiB".into(),
            udp_max_streams: 4096,
            proxy_buffer_size: "256KiB".into(),
            direct_quic_keepalive_ms: Some(3_000),
            direct_quic_idle_ms: Some(10_000),
            udp_direct_slots: None,
            web_transfer_enabled: false,
            web_transfer_base_origin: None,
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
            fast_link: None,
            bind_domain: None,
            control_hsts: "max-age=31536000".into(),
            #[cfg(feature = "vpn")]
            vpn_enabled: false,
            #[cfg(feature = "vpn")]
            vpn_pool: None,
            #[cfg(feature = "vpn")]
            vpn_max_links: 100,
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
        };
        let json = serde_json::to_value(&config).unwrap();
        assert!(json["control_port"].is_number());
        // Never serializes admin_token, key material, passwords (tested separately in 0.3)
        assert!(json.get("admin_token").is_none());
        assert!(
            json.get("secret").is_none(),
            "secret must not be serialized"
        );
        assert!(json.get("key").is_none(), "key must not be serialized");
        assert!(
            json.get("password").is_none(),
            "password must not be serialized"
        );
        assert!(json.get("token").is_none(), "token must not be serialized");
    }
}
