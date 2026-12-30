/// mimalloc on the static musl builds, the system allocator elsewhere
/// (`crates/bore-alloc`).
#[cfg(feature = "mimalloc")]
#[global_allocator]
static GLOBAL: bore_alloc::Allocator = bore_alloc::Allocator;

use std::ffi::OsString;
use std::io::Write;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result};
#[cfg(all(
    feature = "vpn",
    any(
        target_os = "linux",
        target_os = "macos",
        target_os = "windows",
        target_os = "android"
    )
))]
use bore_cli::shared::{AdvertiseEntry, Ipv4Net, VpnAddrRequest};
#[cfg(feature = "ssh-gateway")]
use bore_cli::sshgw_auth;
#[cfg(unix)]
use bore_cli::transfer_link::prepare_exec;
#[cfg(all(
    feature = "vpn",
    any(
        target_os = "linux",
        target_os = "macos",
        target_os = "windows",
        target_os = "android"
    )
))]
use bore_cli::vpn;
use bore_cli::{
    client::{Client, ProviderMeta},
    reconnect,
    secret::Proxy,
    server::Server,
    shared::{
        HttpsPolicy, TunnelOptions, UdpBudgetPlan, UdpBudgetShortfall, UdpDirectTuning,
        UdpTestOptions, DIRECT_QUIC_CONNECTION_RECEIVE_WINDOW, DIRECT_QUIC_STREAM_RECEIVE_WINDOW,
        MAX_DIRECT_STREAMS, MAX_NOTES_LEN,
    },
    transfer::{
        CollisionPolicy, DeviceMode, ListenerOptions as TransferListenerOptions,
        SenderOptions as TransferSenderOptions, SymlinkMode,
    },
    transfer_link::{
        prepare_selection, prepare_stdin, LinkOptions, PreparedSource, DEFAULT_MAX_DOWNLOADS,
        DEFAULT_STATS_INTERVAL, MAX_STATS_INTERVAL_SECS, MIN_STATS_INTERVAL_SECS,
    },
    transfer_link_cli::{bind_source_supervisor, public_file_url, LinkSupervisorConfig},
    weblog::{AccessLogConfig, AccessLogger},
};
use clap::{error::ErrorKind, ArgAction, CommandFactory, Parser, Subcommand};
use std::sync::Arc;
use tokio::sync::{oneshot, watch};
use tokio::task::JoinHandle;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

/// Full version string: "bore 1.0.0 - <branch> - <sha8>".
///
/// Owned by the library so that the binary's `--version` and the admin API's
/// `server_version` can never disagree about which build is running.
use bore_cli::FULL_VERSION;

use bore_cli::firewall::cli::FirewallCommand;

/// The server every client subcommand points at when `--to` / `BORE_SERVER` is
/// omitted: `bore local`, `proxy`, `vhost`, `transfer listener`/`sender`,
/// `test-udp`, `vpn listen`/`connect` and `sshjhost` all take their
/// `default_value` from here.
///
/// THIS IS THE ONLY PLACE THE ADDRESS APPEARS IN THE CODE, and it must stay
/// that way: changing where the shipped binary points is one line, not nine
/// `default_value` attributes to keep in step. `default_server_address_is_not_duplicated`
/// enforces it — the literal must occur exactly once in this file, so a
/// tenth subcommand that spells the address inline fails the build's tests
/// instead of quietly pointing somewhere else than the other nine.
///
/// It is compiled into every published binary, so it is a PUBLIC value by
/// construction, not a coordinate: anyone running `bore local 8080` with no
/// `--to` opens a tunnel through this host.
const DEFAULT_SERVER: &str = "https://brp.0912345.xyz";

#[derive(Parser, Debug)]
#[clap(name = "bore", author, version = FULL_VERSION, about)]
struct Args {
    /// Increase log verbosity: -v for debug, -vv for trace (RUST_LOG overrides).
    #[clap(short, long, global = true, action = ArgAction::Count)]
    verbose: u8,

    #[clap(subcommand)]
    command: Command,
}

// The `Server` variant carries many CLI options and is larger than the others.
// This enum is parsed exactly once at startup and immediately destructured, so the
// per-variant size never matters (boxing would only obscure the dispatch).
#[allow(clippy::large_enum_variant)]
#[derive(Subcommand, Debug)]
enum Command {
    /// Starts a local proxy to the remote server.
    Local {
        /// The local port to expose. Also accepts `HOST:PORT` (or `[ipv6]:PORT`)
        /// to target a non-localhost service, same syntax as `bore vhost`'s
        /// TARGET — e.g. `10.10.16.138:5000`. A bare port uses --local-host.
        #[clap(value_name = "PORT", env = "BORE_LOCAL_PORT")]
        local_port: String,

        /// The local host to expose. Ignored if PORT embeds its own host
        /// (`HOST:PORT`).
        #[clap(short, long, value_name = "HOST")]
        local_host: Option<String>,

        /// Address of the remote server to expose local ports to.
        #[clap(short, long, value_name = "ADDR", env = "BORE_SERVER", default_value = DEFAULT_SERVER)]
        to: String,

        /// Optional port on the remote server to select.
        #[clap(short, long, value_name = "PORT", default_value_t = 0)]
        port: u16,

        /// Optional secret for authentication.
        #[clap(
            short,
            long,
            value_name = "SECRET",
            env = "BORE_SECRET",
            hide_env_values = true
        )]
        secret: Option<String>,

        /// Register as a named secret tunnel (reached via `bore proxy` with the same
        /// id) instead of allocating a public port; --port is then ignored.
        #[clap(long, value_name = "ID", env = "BORE_TCP_SECRET_ID")]
        tcp_secret_id: Option<String>,

        /// Skip TLS certificate verification (for self-signed https:// servers).
        #[clap(long, env = "BORE_INSECURE")]
        insecure: bool,

        /// Per-tunnel HTTPS policy: `off` | `on` | `redirect`. Bare `--https` = on.
        /// `off` = plain/raw only (no TLS, no redirect); `on` = terminate TLS and
        /// serve both HTTP and HTTPS (raw still works); `redirect` = terminate TLS
        /// and 308-redirect plain HTTP to https. Absent = inherit the server default.
        /// A client request overrides the server default but falls back to HTTP with
        /// a warning if the server has no certificate.
        #[clap(long, value_enum, num_args = 0..=1, require_equals = true,
               default_missing_value = "on", value_name = "off|on|redirect",
               env = "BORE_HTTPS")]
        https: Option<HttpsPolicy>,

        /// Deprecated: use `--https=redirect`. Kept as an alias that forces the
        /// redirect policy. Raw TCP and https:// keep working.
        #[clap(long, requires = "https", env = "BORE_FORCE_HTTPS")]
        force_https: bool,

        /// Prefer a direct UDP/QUIC data path; falls back to the server relay if
        /// unavailable. Public tunnels use a server→client QUIC path (server is
        /// public, no hole-punch; needs `bore server --udp`). Secret tunnels
        /// (`--tcp-secret-id`) use a peer-to-peer hole-punched path. `--carriers N`
        /// opens N independent QUIC connections.
        #[clap(long, env = "BORE_PREFER_UDP")]
        udp: bool,

        /// STUN server (host:port) for UDP candidate discovery. Overrides the
        /// default chain (Cloudflare, Google, then the bore server's UDP control
        /// endpoint).
        #[clap(long, value_name = "HOST:PORT", env = "BORE_STUN_SERVER")]
        stun_server: Option<String>,

        /// Try UPnP-IGD to map a port on the local router (helps strict home
        /// routers; no effect behind carrier-grade NAT). Direct UDP path only.
        #[clap(long, env = "BORE_UPNP")]
        upnp: bool,

        /// Also advertise predicted symmetric-NAT ports as hole-punch candidates.
        /// Opt-in, best-effort: it may look like a port scan to strict firewalls.
        #[clap(long, env = "BORE_TRY_PORT_PREDICTION")]
        try_port_prediction: bool,

        /// Manual UDP candidate (IP:PORT) to advertise to the peer — your own
        /// PUBLIC endpoint (a static port-forward, a public IP, or a known
        /// port-preserving mapping). Repeatable / comma-separated. Advertised
        /// first, alongside any discovered candidates (plan Fase 5).
        #[clap(
            long,
            value_name = "IP:PORT",
            env = "BORE_UDP_CANDIDATES",
            value_delimiter = ','
        )]
        udp_candidate: Vec<std::net::SocketAddr>,

        /// Skip STUN discovery entirely and rely on manual/local/port-mapped
        /// candidates only. With no --udp-candidate this almost certainly
        /// stays on the relay (a loud warning says so).
        #[clap(long, env = "BORE_UDP_NO_STUN")]
        udp_no_stun: bool,

        /// Bind the UDP hole-punch socket to this fixed port instead of a random
        /// one. Open it for egress in a strict firewall (and use the same value on
        /// the peer) to allow the direct path; on a port-preserving NAT it also
        /// makes the public mapping predictable. 0 = random. Direct path only.
        #[clap(
            long,
            value_name = "PORT",
            env = "BORE_NAT_UDP_PORT",
            default_value_t = 0
        )]
        nat_udp_preferred_port: u16,

        /// How long (seconds) to wait before re-checking the preferred UDP port
        /// after the NAT remapped it. During this window ephemeral ports are used
        /// so the NAT entry for the preferred port expires naturally. 0 = disable.
        #[clap(
            long,
            value_name = "SECS",
            env = "BORE_NAT_UDP_RELEASE_TIMEOUT",
            default_value_t = bore_cli::shared::NAT_UDP_RELEASE_TIMEOUT,
        )]
        nat_udp_release_timeout: u64,

        /// Maximum concurrent connections: for a secret-tunnel provider, those
        /// served over the direct UDP path (bounds this provider's resources);
        /// for a public tunnel, the cap the server applies to this tunnel's
        /// port, never above the server's own --max-conns.
        #[clap(long, value_name = "N", default_value_t = bore_cli::server::DEFAULT_MAX_CONNS, env = "BORE_MAX_CONNS")]
        max_conns: usize,

        /// Protect the tunnel with HTTP Basic auth ("user:pass"): HTTP requests
        /// without valid credentials get a 401. Public tunnels are enforced on the
        /// server; secret tunnels on this provider. Non-HTTP traffic is unaffected.
        #[clap(
            long,
            value_name = "USER:PASS",
            env = "BORE_BASIC_AUTH",
            hide_env_values = true
        )]
        basic_auth: Option<String>,

        /// Free-form note shown on the server's admin status page (no behaviour).
        #[clap(long, value_name = "TEXT", env = "BORE_NOTES")]
        notes: Option<String>,

        /// Number of parallel TCP carrier connections for the relay data path.
        /// Public tunnels spread inbound proxied connections across them; secret
        /// providers (`--tcp-secret-id`) spread relayed consumer substreams
        /// across them. 1 keeps the current single-connection behaviour. >1
        /// avoids head-of-line blocking under concurrency; server-managed pools
        /// are capped by `bore server --max-carriers`. With `--udp` it instead
        /// sizes the direct QUIC pool: N parallel QUIC connections (each with its
        /// own congestion controller), round-robined per proxied connection.
        #[clap(long, value_name = "N", default_value_t = 1, env = "BORE_CARRIERS")]
        carriers: u16,

        /// Reconnect automatically with backoff if the connection fails or drops.
        #[clap(long, env = "BORE_AUTO_RECONNECT")]
        auto_reconnect: bool,

        /// Directory to write access logs for HTTP requests (vhost + public tunnels).
        /// When set, enables logging to files under this directory.
        #[clap(long, value_name = "DIR", env = "BORE_WEBSERVER_LOG")]
        webserver_log: Option<PathBuf>,

        /// Maximum number of rotated log files to retain per tunnel.
        /// Only meaningful with --webserver-log; default 4.
        #[clap(
            long,
            value_name = "N",
            default_value_t = 4,
            env = "BORE_WEBSERVER_LOG_MAX_FILES"
        )]
        webserver_log_max_files: usize,

        /// Maximum size (in MiB) of a log file before rotation.
        /// Only meaningful with --webserver-log; default 100.
        #[clap(
            long,
            value_name = "MB",
            default_value_t = 100,
            env = "BORE_WEBSERVER_LOG_MAX_FILE_SIZE"
        )]
        webserver_log_max_file_size: u64,
    },

    /// Connects to a named secret tunnel and exposes it on a local port.
    Proxy {
        /// Local address to listen on for the proxied service, e.g. ":5555" (all
        /// interfaces) or "127.0.0.1:5555".
        #[clap(long, value_name = "ADDR", env = "BORE_LOCAL_PROXY_PORT")]
        local_proxy_port: String,

        /// Address of the remote server hosting the secret tunnel.
        #[clap(short, long, value_name = "ADDR", env = "BORE_SERVER", default_value = DEFAULT_SERVER)]
        to: String,

        /// Optional secret for authentication.
        #[clap(
            short,
            long,
            value_name = "SECRET",
            env = "BORE_SECRET",
            hide_env_values = true
        )]
        secret: Option<String>,

        /// Identifier of the secret tunnel to connect to (must match the provider).
        #[clap(long, value_name = "ID", env = "BORE_TCP_SECRET_ID")]
        tcp_secret_id: String,

        /// Skip TLS certificate verification (for self-signed https:// servers).
        #[clap(long, env = "BORE_INSECURE")]
        insecure: bool,

        /// Prefer a direct UDP hole-punched path; falls back to the server relay
        /// if unavailable.
        #[clap(long, env = "BORE_PREFER_UDP")]
        udp: bool,

        /// STUN server (host:port) for UDP candidate discovery. Overrides the
        /// provider-selected STUN hint and the default chain (Cloudflare, Google,
        /// then the bore server's UDP control endpoint).
        #[clap(long, value_name = "HOST:PORT", env = "BORE_STUN_SERVER")]
        stun_server: Option<String>,

        /// Try UPnP-IGD to map a port on the local router (helps strict home
        /// routers; no effect behind carrier-grade NAT). Direct UDP path only.
        #[clap(long, env = "BORE_UPNP")]
        upnp: bool,

        /// Also advertise predicted symmetric-NAT ports as hole-punch candidates.
        /// Opt-in, best-effort: it may look like a port scan to strict firewalls.
        #[clap(long, env = "BORE_TRY_PORT_PREDICTION")]
        try_port_prediction: bool,

        /// Manual UDP candidate (IP:PORT) to advertise to the peer — your own
        /// PUBLIC endpoint (a static port-forward, a public IP, or a known
        /// port-preserving mapping). Repeatable / comma-separated. Advertised
        /// first, alongside any discovered candidates (plan Fase 5).
        #[clap(
            long,
            value_name = "IP:PORT",
            env = "BORE_UDP_CANDIDATES",
            value_delimiter = ','
        )]
        udp_candidate: Vec<std::net::SocketAddr>,

        /// Skip STUN discovery entirely and rely on manual/local/port-mapped
        /// candidates only. With no --udp-candidate this almost certainly
        /// stays on the relay (a loud warning says so).
        #[clap(long, env = "BORE_UDP_NO_STUN")]
        udp_no_stun: bool,

        /// Bind the UDP hole-punch socket to this fixed port instead of a random
        /// one. Open it for egress in a strict firewall (and use the same value on
        /// the peer) to allow the direct path; on a port-preserving NAT it also
        /// makes the public mapping predictable. 0 = random. Direct path only.
        #[clap(
            long,
            value_name = "PORT",
            env = "BORE_NAT_UDP_PORT",
            default_value_t = 0
        )]
        nat_udp_preferred_port: u16,

        /// How long (seconds) to wait before re-checking the preferred UDP port
        /// after the NAT remapped it. During this window ephemeral ports are used
        /// so the NAT entry for the preferred port expires naturally. 0 = disable.
        #[clap(
            long,
            value_name = "SECS",
            env = "BORE_NAT_UDP_RELEASE_TIMEOUT",
            default_value_t = bore_cli::shared::NAT_UDP_RELEASE_TIMEOUT,
        )]
        nat_udp_release_timeout: u64,

        /// Free-form note shown on the server's admin status page (no behaviour).
        #[clap(long, value_name = "TEXT", env = "BORE_NOTES")]
        notes: Option<String>,

        /// Number of parallel TCP carrier connections for the relay data path
        /// (consumer→server). 1 = single connection. >1 spreads forwarded
        /// connections across several TCP streams to avoid head-of-line blocking
        /// under concurrency. Applies to the relay path; the direct UDP path
        /// (`--udp`) already uses independent QUIC streams.
        #[clap(long, value_name = "N", default_value_t = 1, env = "BORE_CARRIERS")]
        carriers: u16,

        /// Reconnect automatically with backoff if the connection fails or drops.
        #[clap(long, env = "BORE_AUTO_RECONNECT")]
        auto_reconnect: bool,
    },

    /// Expose a local service via HTTP(S) subdomain routing on the remote server.
    ///
    /// The server's public HTTP/HTTPS frontend routes requests by Host header to
    /// the registered subdomain and forwards them to the local target.
    ///
    /// Example: bore vhost 127.0.0.1:8080 --subdomain myapp --id my-client-id
    ///   → https://myapp.bore.mydomain.com
    Vhost {
        /// Local host:port to forward requests to.
        #[clap(value_name = "TARGET")]
        target: String,

        /// Subdomain label to register (e.g. `myapp` → `myapp.bore.mydomain.com`).
        #[clap(long, value_name = "LABEL", env = "BORE_VHOST_SUBDOMAIN")]
        subdomain: String,

        /// Client identifier for reservation matching in the server's vhost.yml.
        #[clap(long, value_name = "ID", env = "BORE_VHOST_ID")]
        id: String,

        /// Key of a subdomain the server reserves with one (`key:` in vhost.yml).
        #[clap(
            long,
            value_name = "KEY",
            env = "BORE_RESERVATION_KEY",
            hide_env_values = true
        )]
        reservation_key: Option<String>,

        /// Address of the remote bore server.
        #[clap(short, long, value_name = "ADDR", env = "BORE_SERVER", default_value = DEFAULT_SERVER)]
        to: String,

        /// Optional secret for authentication.
        #[clap(
            short,
            long,
            value_name = "SECRET",
            env = "BORE_SECRET",
            hide_env_values = true
        )]
        secret: Option<String>,

        /// Skip TLS certificate verification (for self-signed https:// servers).
        #[clap(long, env = "BORE_INSECURE")]
        insecure: bool,

        /// Connect to the local backend over TLS (accepts a self-signed cert).
        /// Use when the tunnelled service is itself HTTPS (e.g.
        /// `https://localhost:3005`). The server originates a TLS session to the
        /// backend; backend certificate verification is skipped.
        #[clap(long, env = "BORE_BACKEND_TLS")]
        backend_tls: bool,

        /// SNI/hostname sent to the TLS backend (default: localhost).
        /// Only meaningful with --backend-tls.
        #[clap(long, value_name = "NAME", env = "BORE_BACKEND_TLS_SNI")]
        backend_tls_sni: Option<String>,

        /// Per-subdomain HTTPS policy: `off` | `on` | `redirect`. Bare `--https` = on.
        /// `off` = served over HTTP, never force-redirect; `on` = served over HTTPS
        /// (via the server wildcard cert), no redirect; `redirect` = 308-redirect
        /// plain HTTP to https for this subdomain. Absent = inherit the server
        /// `--vhost-mode`. A request overrides the server default but falls back to
        /// HTTP with a warning if the server is not configured for HTTPS.
        #[clap(long, value_enum, num_args = 0..=1, require_equals = true,
               default_missing_value = "on", value_name = "off|on|redirect",
               env = "BORE_HTTPS")]
        https: Option<HttpsPolicy>,

        /// Free-form note shown on the server's admin status page (no behaviour).
        #[clap(long, value_name = "TEXT", env = "BORE_NOTES")]
        notes: Option<String>,

        /// Whether the provider enforces HTTP Basic auth itself (display-only flag).
        #[clap(
            long,
            value_name = "USER:PASS",
            env = "BORE_BASIC_AUTH",
            hide_env_values = true
        )]
        basic_auth: Option<String>,

        /// Number of parallel carrier connections for the data path. Spreads
        /// proxied connections across N transports so per-connection congestion
        /// (and yamux head-of-line) is isolated. Sizes the TCP relay carrier pool
        /// (capped by `bore server --max-carriers`); with `--udp` it ALSO sets how
        /// many parallel QUIC direct connections the provider opens. Only helps
        /// when many connections run concurrently — a single transfer rides one
        /// connection regardless.
        ///
        /// `0` = AUTO: start at one carrier and let the server add one (up to 4,
        /// and never past its `--max-carriers`) whenever it sees bulk transfers
        /// occupying every carrier while another connection arrives, then decay
        /// back after a quiet minute. Auto never closes a live carrier.
        #[clap(long, value_name = "N", default_value_t = 1, env = "BORE_CARRIERS")]
        carriers: u16,

        /// Prefer a direct QUIC data path for the server→provider vhost hop;
        /// falls back to the TCP carrier relay if UDP is unavailable. With
        /// `--carriers N` the provider opens N parallel QUIC connections and the
        /// server round-robins proxied requests across them.
        #[clap(long, env = "BORE_VHOST_UDP")]
        udp: bool,

        /// Reconnect automatically with backoff if the connection fails or drops.
        #[clap(long, env = "BORE_AUTO_RECONNECT")]
        auto_reconnect: bool,

        /// Directory to write access logs for HTTP requests (vhost + public tunnels).
        /// When set, enables logging to files under this directory.
        #[clap(long, value_name = "DIR", env = "BORE_WEBSERVER_LOG")]
        webserver_log: Option<PathBuf>,

        /// Maximum number of rotated log files to retain per tunnel.
        /// Only meaningful with --webserver-log; default 4.
        #[clap(
            long,
            value_name = "N",
            default_value_t = 4,
            env = "BORE_WEBSERVER_LOG_MAX_FILES"
        )]
        webserver_log_max_files: usize,

        /// Maximum size (in MiB) of a log file before rotation.
        /// Only meaningful with --webserver-log; default 100.
        #[clap(
            long,
            value_name = "MB",
            default_value_t = 100,
            env = "BORE_WEBSERVER_LOG_MAX_FILE_SIZE"
        )]
        webserver_log_max_file_size: u64,
    },

    /// Publish a local SSH daemon as a namespaced OpenSSH ProxyJump target.
    ///
    /// Example: bore sshjhost localhost:22 --subdomain vm-test-01
    #[command(name = "sshjhost")]
    SshJHost {
        /// Local SSH target in HOST:PORT or [IPv6]:PORT form.
        #[clap(value_name = "TARGET")]
        target: String,

        /// Single lowercase DNS label below the server's SSH jump base domain.
        #[clap(
            long,
            value_name = "LABEL",
            env = "BORE_SSH_JUMP_SUBDOMAIN",
            value_parser = parse_ssh_jump_alias
        )]
        subdomain: String,

        /// Address of the remote bore server.
        #[clap(short, long, value_name = "ADDR", env = "BORE_SERVER", default_value = DEFAULT_SERVER)]
        to: String,

        /// Existing bore shared secret used for native-provider authentication.
        #[clap(
            short,
            long,
            value_name = "SECRET",
            env = "BORE_SECRET",
            hide_env_values = true
        )]
        secret: Option<String>,

        /// Skip TLS certificate verification for a self-signed control server.
        #[clap(long, env = "BORE_INSECURE")]
        insecure: bool,

        /// Free-form note shown in server operational state.
        #[clap(long, value_name = "TEXT", env = "BORE_NOTES")]
        notes: Option<String>,

        /// Number of warm TCP carriers requested from the server.
        #[clap(long, value_name = "N", default_value_t = 1, env = "BORE_CARRIERS")]
        carriers: u16,

        /// Prefer server-direct QUIC through the shared direct endpoint.
        /// Warm TCP carriers remain available for per-connection fallback.
        #[clap(long, env = "BORE_PREFER_UDP")]
        udp: bool,

        /// Reconnect automatically with exponential backoff.
        #[clap(long, env = "BORE_AUTO_RECONNECT")]
        auto_reconnect: bool,
    },

    /// Secure file and directory transfer over secret tunnels.
    Transfer {
        #[clap(subcommand)]
        command: TransferCommand,
    },

    /// Linux point-to-point VPN overlay (requires --features vpn; needs root / CAP_NET_ADMIN).
    #[cfg(all(
        feature = "vpn",
        any(
            target_os = "linux",
            target_os = "macos",
            target_os = "windows",
            target_os = "android"
        )
    ))]
    Vpn {
        #[clap(subcommand)]
        command: VpnCommand,
    },

    /// Runs the remote proxy server.
    Server {
        /// Minimum accepted TCP port number.
        #[clap(
            long,
            value_name = "PORT",
            default_value_t = 1024,
            env = "BORE_MIN_PORT"
        )]
        min_port: u16,

        /// Maximum accepted TCP port number.
        #[clap(
            long,
            value_name = "PORT",
            default_value_t = 65535,
            env = "BORE_MAX_PORT"
        )]
        max_port: u16,

        /// Optional secret for authentication.
        #[clap(
            short,
            long,
            value_name = "SECRET",
            env = "BORE_SECRET",
            hide_env_values = true
        )]
        secret: Option<String>,

        /// Maximum number of concurrently proxied connections on this server
        /// (one budget shared by every tunnel).
        #[clap(long, value_name = "N", default_value_t = bore_cli::server::DEFAULT_MAX_CONNS, env = "BORE_MAX_CONNS")]
        max_conns: usize,

        /// Cap the concurrent connections of each vhost and public tunnel, so
        /// one of them cannot take all of --max-conns. 0 = no cap.
        #[clap(
            long,
            value_name = "N",
            default_value_t = 0,
            env = "BORE_MAX_CONNS_PER_TUNNEL"
        )]
        max_conns_per_tunnel: usize,

        /// Cap the concurrent visitor connections of one source address (IPv6:
        /// one /64) across vhosts and public tunnels. 0 = no cap.
        #[clap(
            long,
            value_name = "N",
            default_value_t = 0,
            env = "BORE_MAX_CONNS_PER_IP"
        )]
        max_conns_per_ip: usize,

        /// Maximum number of parallel TCP carrier connections the server grants
        /// to one server-managed carrier pool (public tunnels, secret providers,
        /// vhost providers). Does not cap `bore proxy`, whose relay carriers are
        /// client-side `ConnectSecret` connections. 1 disables server-managed
        /// carrier pools.
        #[clap(long, value_name = "N", default_value_t = bore_cli::server::DEFAULT_MAX_CARRIERS, env = "BORE_MAX_CARRIERS")]
        max_carriers: u16,

        /// TCP port the control connection listens on.
        #[clap(long, value_name = "PORT", default_value_t = bore_cli::shared::CONTROL_PORT, env = "BORE_CONTROL_PORT")]
        control_port: u16,

        /// Public domain advertised to clients (informational).
        #[clap(long, value_name = "DOMAIN", env = "BORE_BIND_DOMAIN")]
        bind_domain: Option<String>,

        /// Path to a TLS certificate chain (PEM). With --key-file, serves HTTPS.
        #[clap(long, value_name = "PATH", env = "BORE_CERT_FILE")]
        cert_file: Option<String>,

        /// Path to the TLS private key (PEM). With --cert-file, serves HTTPS.
        #[clap(long, value_name = "PATH", env = "BORE_KEY_FILE")]
        key_file: Option<String>,

        /// IP address to bind to, clients must reach this.
        #[clap(long, value_name = "IP", default_value = "0.0.0.0")]
        bind_addr: IpAddr,

        /// IP address where tunnels will listen on, defaults to --bind-addr.
        #[clap(long, value_name = "IP")]
        bind_tunnels: Option<IpAddr>,

        /// Broker UDP direct (hole-punched) paths for secret tunnels and run a
        /// STUN responder on the control port.
        #[clap(long, env = "BORE_UDP")]
        udp: bool,

        /// Kill switch: do NOT compute server-side adaptive traversal plans
        /// for pairs that report structured NAT profiles. Clients then run
        /// their default connectivity-check rounds (candidate exchange and
        /// checks stay active).
        #[clap(long, env = "BORE_NO_UDP_ADAPTIVE_PLAN")]
        no_udp_adaptive_plan: bool,

        /// QUIC receive window per direct-UDP stream on the server-brokered
        /// direct path. Accepts raw bytes or KB/MB/GB/KiB/MiB/GiB suffixes.
        #[clap(
            long,
            value_name = "SIZE",
            default_value = "16MiB",
            env = "BORE_UDP_STREAM_RECEIVE_WINDOW"
        )]
        udp_stream_receive_window: String,

        /// Aggregate QUIC receive window per direct-UDP connection. Accepts raw
        /// bytes or KB/MB/GB/KiB/MiB/GiB suffixes.
        #[clap(
            long,
            value_name = "SIZE",
            default_value = "256MiB",
            env = "BORE_UDP_CONNECTION_RECEIVE_WINDOW"
        )]
        udp_connection_receive_window: String,

        /// QUIC send window for the server-brokered direct UDP path. Accepts raw
        /// bytes or KB/MB/GB/KiB/MiB/GiB suffixes.
        #[clap(
            long,
            value_name = "SIZE",
            default_value = "256MiB",
            env = "BORE_UDP_SEND_WINDOW"
        )]
        udp_send_window: String,

        /// UDP socket receive buffer requested by the server for direct UDP.
        /// Accepts raw bytes or KB/MB/GB/KiB/MiB/GiB suffixes.
        #[clap(
            long,
            value_name = "SIZE",
            default_value = "16MiB",
            env = "BORE_UDP_SOCKET_RECV_BUFFER"
        )]
        udp_socket_recv_buffer: String,

        /// UDP socket send buffer requested by the server for direct UDP.
        /// Accepts raw bytes or KB/MB/GB/KiB/MiB/GiB suffixes.
        #[clap(
            long,
            value_name = "SIZE",
            default_value = "16MiB",
            env = "BORE_UDP_SOCKET_SEND_BUFFER"
        )]
        udp_socket_send_buffer: String,

        /// Max native QUIC bidi streams the server allows on a direct UDP
        /// connection. 4096 matches the current default.
        #[clap(long, value_name = "N", default_value_t = MAX_DIRECT_STREAMS, env = "BORE_UDP_MAX_STREAMS")]
        udp_max_streams: u32,

        /// Worst-case receive memory the whole server may commit to the direct
        /// UDP path. Derives the QUIC windows and a server-wide admission
        /// limit from one number instead of four that must stay in a fixed
        /// ratio; connections beyond the limit fall back to the warm TCP relay.
        /// Unset = today's behaviour (per-connection ceiling, no aggregate
        /// bound). Accepts raw bytes or KB/MB/GB/KiB/MiB/GiB suffixes.
        #[clap(
            long,
            value_name = "SIZE",
            env = "BORE_UDP_MEMORY_BUDGET",
            conflicts_with_all = [
                "udp_stream_receive_window",
                "udp_connection_receive_window",
                "udp_send_window",
            ]
        )]
        udp_memory_budget: Option<String>,

        /// Enable the admin status page at /admin/status on the control port,
        /// guarded by this token (min 32 chars). Unset = the page is disabled.
        #[clap(
            long,
            value_name = "TOKEN",
            env = "BORE_ADMIN_TOKEN",
            hide_env_values = true
        )]
        admin_token: Option<String>,

        /// HSTS value served on HTTPS control-port HTTP responses (admin page,
        /// vhost-miss 404 on the control port). Use `off` to disable.
        #[clap(
            long,
            value_name = "VALUE|off",
            default_value = bore_cli::server::DEFAULT_CONTROL_HSTS,
            env = "BORE_CONTROL_HSTS"
        )]
        control_hsts: String,

        /// Refuse plaintext HTTP and plaintext bore on the control port: HTTP is
        /// redirected to https:// and clients must use --to https://. Needs
        /// --cert-file/--key-file. SSH is unaffected. Only changes behaviour with
        /// --ssh-gateway; without it a TLS control port already refuses both.
        #[clap(long, env = "BORE_REQUIRE_TLS")]
        require_tls: bool,

        /// Path to a vhost.yml config file. Optional: the vhost frontend
        /// (subdomain-routed reverse proxy) is enabled by either this file or
        /// --vhost-base-domain. A file is only needed for reservations and
        /// default_headers/default_response_headers; everything else can be set
        /// via the flags below.
        #[clap(long, value_name = "PATH", env = "BORE_VHOST_CONFIG")]
        vhost_config: Option<PathBuf>,

        /// Base domain for the vhost frontend, e.g. `bore.mydomain.com`. Enables
        /// vhost without a config file, and overrides `base_domain` from the file
        /// when both are set.
        #[clap(long, value_name = "DOMAIN", env = "BORE_VHOST_BASE_DOMAIN")]
        vhost_base_domain: Option<String>,

        /// Override the HTTP frontend port from vhost.yml (yaml default 80).
        #[clap(long, value_name = "PORT", env = "BORE_VHOST_HTTP_PORT")]
        vhost_http_port: Option<u16>,

        /// Override the HTTPS frontend port from vhost.yml (yaml default 443).
        #[clap(long, value_name = "PORT", env = "BORE_VHOST_HTTPS_PORT")]
        vhost_https_port: Option<u16>,

        /// Shared UDP port for vhost/public/SSH-jump direct QUIC. Applies with
        /// or without a vhost configuration: `bore server --udp` binds this one
        /// endpoint for every direct path. Unset = the resolved vhost HTTPS
        /// port on UDP, or 443 when no vhost is configured (which needs root).
        #[clap(long, value_name = "PORT", env = "BORE_VHOST_QUIC_PORT")]
        vhost_quic_port: Option<u16>,

        /// UDP port for the ALTERNATE STUN socket (RFC 5780 behaviour
        /// discovery). With `--udp`, clients probe it to tell an
        /// address-dependent NAT filter from an address+port-dependent one —
        /// the axis that decides whether a direct path to a symmetric peer is
        /// possible at all. Unset/0 = an ephemeral port, which is correct
        /// unless the server's EGRESS firewall allow-lists source ports.
        #[clap(long, value_name = "PORT", env = "BORE_STUN_ALT_PORT")]
        stun_alt_port: Option<u16>,

        /// Override the frontend mode from vhost.yml.
        /// Values: http | https | both | redirect-https | auto
        #[clap(long, value_name = "MODE", env = "BORE_VHOST_MODE")]
        vhost_mode: Option<String>,

        /// TLS certificate chain (PEM) for the vhost HTTPS frontend. Overrides
        /// `cert_file` from vhost.yml. Use a wildcard cert for `*.<base-domain>`.
        #[clap(long, value_name = "PATH", env = "BORE_VHOST_CERT_FILE")]
        vhost_cert_file: Option<PathBuf>,

        /// TLS private key (PEM) for the vhost HTTPS frontend. Overrides
        /// `key_file` from vhost.yml.
        #[clap(long, value_name = "PATH", env = "BORE_VHOST_KEY_FILE")]
        vhost_key_file: Option<PathBuf>,

        /// Base domain for namespaced SSH ProxyJump targets, e.g.
        /// `ssh.bore.example.com`. Requires the embedded SSH gateway.
        #[clap(long, value_name = "DOMAIN", env = "BORE_SSH_JUMP_BASE_DOMAIN")]
        ssh_jump_base_domain: Option<String>,

        /// Enable VPN link brokering (requires --features vpn on the client).
        #[cfg(feature = "vpn")]
        #[clap(long, env = "BORE_VPN")]
        vpn: bool,

        /// Overlay address pool for VPN links (CIDR, e.g. 10.99.0.0/16).
        /// Required when clients use pool-mode addressing.
        #[cfg(feature = "vpn")]
        #[clap(long, value_name = "CIDR", env = "BORE_VPN_POOL")]
        vpn_pool: Option<String>,

        /// Maximum number of concurrent VPN links.
        #[cfg(feature = "vpn")]
        #[clap(
            long,
            value_name = "N",
            default_value_t = 32usize,
            env = "BORE_VPN_MAX_LINKS"
        )]
        vpn_max_links: usize,

        /// Overlay subnet prefix allocated per hub from --vpn-pool (default 24).
        #[cfg(feature = "vpn")]
        #[clap(
            long,
            value_name = "P",
            default_value_t = 24u8,
            env = "BORE_VPN_HUB_PREFIX"
        )]
        vpn_hub_prefix: u8,

        /// Directory to write access logs for HTTP requests (vhost + public tunnels).
        /// When set, enables logging to files under this directory.
        #[clap(long, value_name = "DIR", env = "BORE_WEBSERVER_LOG")]
        webserver_log: Option<PathBuf>,

        /// Maximum number of rotated log files to retain per tunnel.
        /// Only meaningful with --webserver-log; default 4.
        #[clap(
            long,
            value_name = "N",
            default_value_t = 4,
            env = "BORE_WEBSERVER_LOG_MAX_FILES"
        )]
        webserver_log_max_files: usize,

        /// Maximum size (in MiB) of a log file before rotation.
        /// Only meaningful with --webserver-log; default 100.
        #[clap(
            long,
            value_name = "MB",
            default_value_t = 100,
            env = "BORE_WEBSERVER_LOG_MAX_FILE_SIZE"
        )]
        webserver_log_max_file_size: u64,

        /// Directory with the firewall rules: one YAML file for each vhost,
        /// port, dashboard, ... to protect (docs/firewall/). Edits are taken
        /// without a restart. Not set: nothing is restricted.
        #[clap(long, value_name = "DIR", env = "BORE_FIREWALL_DIR")]
        firewall_dir: Option<PathBuf>,

        /// Directory for what the firewall remembers across a restart:
        /// firewall.log (what was refused, one JSON object a line), who came,
        /// who is banned and a year of daily totals.
        #[clap(
            long,
            value_name = "DIR",
            env = "BORE_FIREWALL_LOG",
            requires = "firewall_dir"
        )]
        firewall_log: Option<PathBuf>,

        /// Directory with the country database and the address lists to use
        /// when --firewall-dir has none. The Docker image sets it to its own.
        #[clap(long, value_name = "DIR", env = "BORE_FIREWALL_DATA")]
        firewall_data: Option<PathBuf>,

        /// Enable the embedded SSH ingress gateway (stock `ssh -R`/`-L`
        /// clients, no `bore` binary needed). Requires --ssh-authorized-keys-dir
        /// and/or --ssh-passwords-file.
        #[cfg(feature = "ssh-gateway")]
        #[clap(long, env = "BORE_SSH_GATEWAY")]
        ssh_gateway: bool,

        /// Bind a dedicated TCP listener for the SSH gateway on this port
        /// (requires --ssh-gateway). Control-port demux lands in a later phase.
        #[cfg(feature = "ssh-gateway")]
        #[clap(long, value_name = "PORT", env = "BORE_SSH_PORT")]
        ssh_port: Option<u16>,

        /// Path to the gateway's ed25519 host key (OpenSSH PEM). Generated on
        /// first use if it does not exist yet.
        #[cfg(feature = "ssh-gateway")]
        #[clap(
            long,
            value_name = "PATH",
            default_value = "bore_ssh_host_key.pem",
            env = "BORE_SSH_HOST_KEY_FILE"
        )]
        ssh_host_key_file: PathBuf,

        /// Directory of `authorized_keys`-format files granting SSH gateway
        /// public-key auth.
        #[cfg(feature = "ssh-gateway")]
        #[clap(long, value_name = "DIR", env = "BORE_SSH_AUTHORIZED_KEYS_DIR")]
        ssh_authorized_keys_dir: Option<PathBuf>,

        /// Argon2id password file granting SSH gateway password auth
        /// (generate with `bore hash-password`).
        #[cfg(feature = "ssh-gateway")]
        #[clap(long, value_name = "PATH", env = "BORE_SSH_PASSWORDS_FILE")]
        ssh_passwords_file: Option<PathBuf>,

        /// Banner text sent to SSH gateway clients before authentication.
        #[cfg(feature = "ssh-gateway")]
        #[clap(long, value_name = "TEXT", env = "BORE_SSH_BANNER")]
        ssh_banner: Option<String>,

        /// Externally-reachable hostname of the SSH gateway (e.g.
        /// bore.example.com behind a front proxy). Printed verbatim in
        /// informational banners such as the secret-provider consumer
        /// command; without it, a placeholder is shown instead.
        #[cfg(feature = "ssh-gateway")]
        #[clap(long, value_name = "HOST", env = "BORE_SSH_ADVERTISE_ADDRESS")]
        ssh_advertise_address: Option<String>,

        /// Externally-reachable port of the SSH gateway (e.g. 443 when a
        /// front proxy terminates 443 onto the control port). Printed in the
        /// same informational banners; without it, a placeholder is shown.
        #[cfg(feature = "ssh-gateway")]
        #[clap(long, value_name = "PORT", env = "BORE_SSH_ADVERTISE_PORT")]
        ssh_advertise_port: Option<u16>,

        /// Per-channel SSH flow-control window in bytes for the gateway. Each
        /// proxied connection is one SSH channel, throughput-capped at
        /// window/RTT; raise this to lift single-connection throughput on
        /// high-latency legs (costs memory per active connection). Default
        /// 16 MiB; russh's own default is 2 MiB.
        #[cfg(feature = "ssh-gateway")]
        #[clap(
            long,
            value_name = "BYTES",
            default_value_t = bore_cli::sshgw::SSH_DEFAULT_WINDOW_SIZE,
            env = "BORE_SSH_WINDOW_SIZE"
        )]
        ssh_window_size: u32,

        /// Same-origin root enabling the `bore transfer web` browser surface
        /// (e.g. https://files.example.com; loopback http for development).
        /// Alone it enables the service; every other --web-transfer-* flag
        /// without it is rejected rather than silently ignored.
        #[clap(long, value_name = "URL", env = "BORE_WEB_TRANSFER_BASE_URL")]
        web_transfer_base_url: Option<String>,

        /// Custom STUN server for browser ICE (`stun:HOST[:PORT]`).
        /// Repeatable / comma-separated; replaces the defaults. Conflicts
        /// with --web-transfer-no-stun. Never TURN.
        #[clap(
            long,
            value_name = "stun:HOST[:PORT]",
            env = "BORE_WEB_TRANSFER_STUN",
            value_delimiter = ','
        )]
        web_transfer_stun: Vec<String>,

        /// Offer host candidates only (no STUN). Conflicts with
        /// --web-transfer-stun.
        #[clap(
            long,
            env = "BORE_WEB_TRANSFER_NO_STUN",
            conflicts_with = "web_transfer_stun"
        )]
        web_transfer_no_stun: bool,

        /// Maximum live web-transfer rooms on this server.
        #[clap(long, value_name = "N", default_value_t = bore_cli::web_transfer::WebTransferLimits::default().max_rooms, env = "BORE_WEB_TRANSFER_MAX_ROOMS")]
        web_transfer_max_rooms: u64,

        /// Maximum web-transfer peers summed over all rooms.
        #[clap(long, value_name = "N", default_value_t = bore_cli::web_transfer::WebTransferLimits::default().max_peers_global, env = "BORE_WEB_TRANSFER_MAX_PEERS")]
        web_transfer_max_peers: u64,

        /// Maximum web-transfer peers in one room.
        #[clap(long, value_name = "N", default_value_t = bore_cli::web_transfer::WebTransferLimits::default().max_peers_per_room, env = "BORE_WEB_TRANSFER_MAX_PEERS_PER_ROOM")]
        web_transfer_max_peers_per_room: u64,

        /// Maximum offers published by one web-transfer peer.
        #[clap(long, value_name = "N", default_value_t = bore_cli::web_transfer::WebTransferLimits::default().max_offers_per_peer, env = "BORE_WEB_TRANSFER_MAX_OFFERS_PER_PEER")]
        web_transfer_max_offers_per_peer: u64,

        /// Maximum manifest entries in one web-transfer offer.
        #[clap(long, value_name = "N", default_value_t = bore_cli::web_transfer::WebTransferLimits::default().max_entries_per_offer, env = "BORE_WEB_TRANSFER_MAX_ENTRIES_PER_OFFER")]
        web_transfer_max_entries_per_offer: u64,

        /// Maximum logical bytes in one web-transfer offer.
        #[clap(long, value_name = "N", default_value_t = bore_cli::web_transfer::WebTransferLimits::default().max_offer_bytes, env = "BORE_WEB_TRANSFER_MAX_OFFER_BYTES")]
        web_transfer_max_offer_bytes: u64,

        /// Maximum control/catalog metadata held for one web-transfer room.
        #[clap(long, value_name = "N", default_value_t = bore_cli::web_transfer::WebTransferLimits::default().max_metadata_per_room_bytes, env = "BORE_WEB_TRANSFER_MAX_METADATA_PER_ROOM")]
        web_transfer_max_metadata_per_room: u64,

        /// Maximum control/catalog metadata held server-wide.
        #[clap(long, value_name = "N", default_value_t = bore_cli::web_transfer::WebTransferLimits::default().max_metadata_total_bytes, env = "BORE_WEB_TRANSFER_MAX_METADATA_TOTAL")]
        web_transfer_max_metadata_total: u64,

        /// Maximum concurrent web-transfers one peer takes part in.
        #[clap(long, value_name = "N", default_value_t = bore_cli::web_transfer::WebTransferLimits::default().max_transfers_per_peer, env = "BORE_WEB_TRANSFER_MAX_TRANSFERS_PER_PEER")]
        web_transfer_max_transfers_per_peer: u64,

        /// Maximum live opaque web-transfer relay pairs server-wide.
        #[clap(long, value_name = "N", default_value_t = bore_cli::web_transfer::WebTransferLimits::default().max_relays_global, env = "BORE_WEB_TRANSFER_MAX_RELAYS")]
        web_transfer_max_relays: u64,

        /// Web-transfer relay throttle per room (bytes/s); 0 disables it.
        #[clap(long, value_name = "N", default_value_t = bore_cli::web_transfer::WebTransferLimits::default().relay_rate_bytes_per_s, env = "BORE_WEB_TRANSFER_RELAY_RATE")]
        web_transfer_relay_rate: u64,

        /// Grace after abnormal web-transfer owner loss before the room dies.
        #[clap(long, value_name = "SECS", default_value_t = bore_cli::web_transfer::WebTransferLimits::default().owner_grace_secs, env = "BORE_WEB_TRANSFER_OWNER_GRACE")]
        web_transfer_owner_grace: u64,

        /// Parallel WebRTC connections one direct web-transfer uses (1..=8).
        #[clap(long, value_name = "N", default_value_t = bore_cli::web_transfer::WebTransferLimits::default().direct_carriers, env = "BORE_WEB_TRANSFER_DIRECT_CARRIERS")]
        web_transfer_direct_carriers: u64,

        /// Enable the fast link transfer service (`curl -T` one-shot upload/download).
        #[clap(long, env = "BORE_FAST_LINK_TRANSFER_ENABLED")]
        fast_link_transfer: bool,

        /// Dedicated vhost subdomain the fast link transfer service serves.
        #[clap(long, value_name = "HOST", env = "BORE_FAST_LINK_TRANSFER_VHOST")]
        fast_link_transfer_vhost: Option<String>,

        /// Upload-only HTTP Basic credential (`USER:PASS`) for fast link transfer.
        #[clap(
            long,
            value_name = "USER:PASS",
            env = "BORE_FAST_LINK_TRANSFER_AUTH",
            hide_env_values = true
        )]
        fast_link_transfer_auth: Option<String>,

        /// Seconds a fast link transfer upload waits for a downloader.
        #[clap(long, value_name = "SECS", default_value_t = bore_cli::fast_link::DEFAULT_WAIT_TIMEOUT_SECS, env = "BORE_FAST_LINK_TRANSFER_WAIT_TIMEOUT")]
        fast_link_transfer_wait_timeout: u64,

        /// Maximum concurrent fast link transfer uploads.
        #[clap(long, value_name = "N", default_value_t = bore_cli::fast_link::DEFAULT_MAX_ACTIVE, env = "BORE_FAST_LINK_TRANSFER_MAX_ACTIVE")]
        fast_link_transfer_max_active: usize,
    },

    /// Diagnose this host's UDP / NAT / firewall for hole-punching (opens no
    /// tunnel). Probes public STUN servers (and your --to server's STUN, if
    /// given), classifies the NAT, and prints advice.
    TestUdp {
        /// Optional bore server (host:port or http(s):// URL) to also test the
        /// reachability of its STUN responder. Required with --tcp-secret-id.
        #[clap(short, long, value_name = "ADDR", env = "BORE_SERVER", default_value = DEFAULT_SERVER)]
        to: Option<String>,

        /// Optional secret for server authentication and direct-path token derivation.
        #[clap(
            short,
            long,
            value_name = "SECRET",
            env = "BORE_SECRET",
            hide_env_values = true
        )]
        secret: Option<String>,

        /// Pair with another test-udp peer using this diagnostic id. When set,
        /// the command connects to --to, waits for the peer, tests UDP direct and
        /// TCP relay paths, and prints a paired report.
        #[clap(long, value_name = "ID", env = "BORE_TCP_SECRET_ID")]
        tcp_secret_id: Option<String>,

        /// Skip TLS certificate verification for https:// servers.
        #[clap(long, env = "BORE_INSECURE")]
        insecure: bool,

        /// STUN server (host:port). In standalone diagnostics it is probed in
        /// addition to the public list; in paired mode it overrides the live
        /// tunnel STUN chain for candidate discovery.
        #[clap(long, value_name = "HOST:PORT", env = "BORE_STUN_SERVER")]
        stun_server: Option<String>,

        /// Try UPnP-IGD to add a router-mapped UDP candidate in paired mode.
        #[clap(long, env = "BORE_UPNP")]
        upnp: bool,

        /// Also advertise predicted symmetric-NAT ports in paired mode.
        #[clap(long, env = "BORE_TRY_PORT_PREDICTION")]
        try_port_prediction: bool,

        /// Manual UDP candidate (IP:PORT) to advertise to the peer — your own
        /// PUBLIC endpoint (a static port-forward, a public IP, or a known
        /// port-preserving mapping). Repeatable / comma-separated. Advertised
        /// first, alongside any discovered candidates (plan Fase 5).
        #[clap(
            long,
            value_name = "IP:PORT",
            env = "BORE_UDP_CANDIDATES",
            value_delimiter = ','
        )]
        udp_candidate: Vec<std::net::SocketAddr>,

        /// Skip STUN discovery entirely and rely on manual/local/port-mapped
        /// candidates only. With no --udp-candidate this almost certainly
        /// stays on the relay (a loud warning says so).
        #[clap(long, env = "BORE_UDP_NO_STUN")]
        udp_no_stun: bool,

        /// Bind the probe to this fixed UDP port (mirrors --nat-udp-preferred-port)
        /// to test whether exactly that port works through a firewall. 0 = random.
        #[clap(
            long,
            value_name = "PORT",
            env = "BORE_NAT_UDP_PORT",
            default_value_t = 0
        )]
        nat_udp_preferred_port: u16,

        /// Also run bidirectional bandwidth tests. Alias: --test-bandwith.
        #[clap(long = "test-bandwidth", alias = "test-bandwith")]
        test_bandwidth: bool,

        /// Bytes to transfer per direction and per path for --test-bandwidth.
        /// Accepts raw bytes or KB/MB/GB/KiB/MiB/GiB suffixes.
        #[clap(long, value_name = "SIZE", default_value = "64MB")]
        test_transfer_quota: String,

        /// Skip the TCP relay benchmark and only test the direct UDP path.
        #[clap(long)]
        udp_only: bool,
    },

    /// Check the rules of the server's firewall, and update what they refer to.
    Firewall {
        #[clap(subcommand)]
        command: FirewallCommand,
    },

    /// Generate an argon2id hash line for --ssh-passwords-file; reads the password from stdin.
    #[cfg(feature = "ssh-gateway")]
    HashPassword,
}

#[derive(Subcommand, Debug)]
enum TransferCommand {
    /// Receive a transfer into a destination directory.
    #[clap(visible_alias = "listner")]
    Listener {
        /// Destination directory where the transfer is committed.
        #[clap(long, value_name = "DIR")]
        dest_path: PathBuf,

        /// Address of the remote server hosting the transfer rendezvous.
        #[clap(short, long, value_name = "ADDR", env = "BORE_SERVER", default_value = DEFAULT_SERVER)]
        to: String,

        /// Optional secret for authentication.
        #[clap(
            short,
            long,
            value_name = "SECRET",
            env = "BORE_SECRET",
            hide_env_values = true
        )]
        secret: Option<String>,

        /// Transfer identifier; aliases the existing --tcp-secret-id flag.
        #[clap(long = "transfer-id", alias = "tcp-secret-id", value_name = "ID")]
        transfer_id: Option<String>,

        /// Skip TLS certificate verification (for self-signed https:// servers).
        #[clap(long, env = "BORE_INSECURE")]
        insecure: bool,

        /// Disable the default direct-UDP attempt and force the relay path.
        #[clap(long)]
        relay_only: bool,

        /// STUN server (host:port) for UDP candidate discovery.
        #[clap(long, value_name = "HOST:PORT", env = "BORE_STUN_SERVER")]
        stun_server: Option<String>,

        /// Try UPnP-IGD to map a port on the local router.
        #[clap(long, env = "BORE_UPNP")]
        upnp: bool,

        /// Also advertise predicted symmetric-NAT ports as hole-punch candidates.
        #[clap(long, env = "BORE_TRY_PORT_PREDICTION")]
        try_port_prediction: bool,

        /// Bind the UDP hole-punch socket to this fixed port.
        #[clap(
            long,
            value_name = "PORT",
            env = "BORE_NAT_UDP_PORT",
            default_value_t = 0
        )]
        nat_udp_preferred_port: u16,

        /// How long (seconds) to wait before re-checking the preferred UDP port.
        #[clap(
            long,
            value_name = "SECS",
            env = "BORE_NAT_UDP_RELEASE_TIMEOUT",
            default_value_t = bore_cli::shared::NAT_UDP_RELEASE_TIMEOUT,
        )]
        nat_udp_release_timeout: u64,

        /// Number of relay carrier connections, used only on the TCP fallback path.
        /// 0 = auto: match the local worker hint, capped at 16 so each relay
        /// stream can ride its own TCP connection — independent congestion
        /// window, no head-of-line blocking. The server may still clamp lower.
        /// 1 forces a single connection. Ignored on direct UDP.
        #[clap(long, value_name = "N", default_value_t = 0, env = "BORE_CARRIERS")]
        carriers: u16,

        /// Overwrite an existing destination root.
        #[clap(long, conflicts_with = "rename")]
        overwrite: bool,

        /// Rename the destination root if it already exists.
        #[clap(long, conflicts_with = "overwrite")]
        rename: bool,

        /// Do not exit after the transfer completes; keep waiting for more senders
        /// with the same transfer-id. Errors from a single transfer are logged but
        /// the listener stays up.
        #[clap(long)]
        persistent: bool,

        /// Show the incoming file list and ask for y/N before accepting the transfer.
        /// Ignored when the sender is streaming stdin.
        #[clap(long)]
        ask_confirm: bool,

        /// Seconds to wait for --ask-confirm input before rejecting automatically
        /// (0 = wait forever; default 120).
        #[clap(long, default_value_t = 120)]
        confirm_timeout: u64,

        /// Abort if no transfer data is received for this many seconds (0 = disabled; default 60).
        #[clap(long, default_value_t = 60)]
        stall_timeout: u64,

        /// Skip the fsync that makes staged bytes durable before the resume journal records
        /// them, and the journal's own. The two always move together: a durable record of
        /// non-durable bytes would claim chunks a crash never wrote. Integrity is unaffected
        /// either way: a chunk written by an earlier run is always re-hashed before commit,
        /// so bytes lost to a machine crash fail verification, the run errors and resets
        /// that file's resume state, and the next run re-sends it — nothing is accepted
        /// silently. This only trades crash-recovery cost for throughput, and only a kernel
        /// panic or power loss can reach the bytes at all: a Ctrl+C, a dropped link or a
        /// killed process leave both the data and the journal in the kernel, so resume
        /// works normally.
        #[clap(long)]
        no_fsync: bool,
    },

    /// Send a file, directory, or stdin stream.
    Sender {
        /// Source paths (files or directories) to transfer. May be specified multiple times
        /// or as a space-separated list. Use the literal "stdin" to read from standard input.
        #[clap(long = "sources", alias = "source", value_name = "PATH|stdin", num_args = 1..)]
        sources: Vec<PathBuf>,

        /// Text files containing source paths to transfer, one per line. Lines containing
        /// '#' are treated as comments and ignored.
        #[clap(long, value_name = "FILE", num_args = 1..)]
        source_files: Vec<PathBuf>,

        /// Print each source with its size and ask for confirmation before sending.
        #[clap(long)]
        ask_confirm: bool,

        /// Output file name when --sources stdin is used.
        #[clap(long, value_name = "NAME")]
        output: Option<PathBuf>,

        /// Address of the remote server hosting the transfer rendezvous.
        #[clap(short, long, value_name = "ADDR", env = "BORE_SERVER", default_value = DEFAULT_SERVER)]
        to: String,

        /// Optional secret for authentication.
        #[clap(
            short,
            long,
            value_name = "SECRET",
            env = "BORE_SECRET",
            hide_env_values = true
        )]
        secret: Option<String>,

        /// Transfer identifier; aliases the existing --tcp-secret-id flag.
        #[clap(long = "transfer-id", alias = "tcp-secret-id", value_name = "ID")]
        transfer_id: Option<String>,

        /// Skip TLS certificate verification (for self-signed https:// servers).
        #[clap(long, env = "BORE_INSECURE")]
        insecure: bool,

        /// Disable the default direct-UDP attempt and force the relay path.
        #[clap(long)]
        relay_only: bool,

        /// STUN server (host:port) for UDP candidate discovery.
        #[clap(long, value_name = "HOST:PORT", env = "BORE_STUN_SERVER")]
        stun_server: Option<String>,

        /// Try UPnP-IGD to map a port on the local router.
        #[clap(long, env = "BORE_UPNP")]
        upnp: bool,

        /// Also advertise predicted symmetric-NAT ports as hole-punch candidates.
        #[clap(long, env = "BORE_TRY_PORT_PREDICTION")]
        try_port_prediction: bool,

        /// Bind the UDP hole-punch socket to this fixed port.
        #[clap(
            long,
            value_name = "PORT",
            env = "BORE_NAT_UDP_PORT",
            default_value_t = 0
        )]
        nat_udp_preferred_port: u16,

        /// How long (seconds) to wait before re-checking the preferred UDP port.
        #[clap(
            long,
            value_name = "SECS",
            env = "BORE_NAT_UDP_RELEASE_TIMEOUT",
            default_value_t = bore_cli::shared::NAT_UDP_RELEASE_TIMEOUT,
        )]
        nat_udp_release_timeout: u64,

        /// Number of relay carrier connections, used only on the TCP fallback path.
        /// 0 = auto: match the resolved worker parallelism, capped at 16 so each
        /// relay stream can ride its own TCP connection — independent congestion
        /// window, no head-of-line blocking. The server may still clamp lower on
        /// provider-side pools. 1 forces a single connection. Ignored on direct UDP.
        #[clap(long, value_name = "N", default_value_t = 0, env = "BORE_CARRIERS")]
        carriers: u16,

        /// Number of parallel data streams for chunked filesystem transfers.
        /// Each stream maps to one QUIC bidi (direct path) or one yamux substream
        /// (relay). 0 = automatic (cpu-count, min 4). With --carriers 0 (auto) the relay
        /// carrier count tracks this value, so the relay path avoids HOL blocking out of
        /// the box. Stdin always uses one stream.
        #[clap(long, value_name = "N", default_value_t = 0)]
        parallel: u16,

        /// Include or exclude symlinks while scanning the source.
        #[clap(long, value_enum, default_value_t = SymlinkMode::Exclude)]
        symlinks: SymlinkMode,

        /// Include or exclude Unix device nodes while scanning the source.
        #[clap(long, value_enum, default_value_t = DeviceMode::Exclude)]
        devices: DeviceMode,

        /// Abort if no transfer data is sent for this many seconds (0 = disabled; default 60).
        #[clap(long, default_value_t = 60)]
        stall_timeout: u64,
    },

    /// Open a browser-to-browser transfer room and hold it until Ctrl+C.
    ///
    /// Selects no file: the room URL is a capability every browser peer uses
    /// to publish and download. The URL fragment holds the room key and the
    /// member token, so it never reaches the server, the logs or the admin API.
    Web {
        /// Address of the remote server hosting the room.
        #[clap(short, long, value_name = "ADDR", env = "BORE_SERVER", default_value = DEFAULT_SERVER)]
        to: String,

        /// Optional secret for authentication.
        #[clap(
            short,
            long,
            value_name = "SECRET",
            env = "BORE_SECRET",
            hide_env_values = true
        )]
        secret: Option<String>,

        /// Skip TLS certificate verification (for self-signed https:// servers).
        #[clap(long, env = "BORE_INSECURE")]
        insecure: bool,

        /// Open the room URL in the default browser once it is on stdout.
        #[clap(long)]
        open: bool,

        /// Force every transfer in this room onto the encrypted relay: no
        /// peer ever negotiates the direct WebRTC path. Needs a server that
        /// supports it — an older one is refused, never silently ignored.
        #[clap(long)]
        relay_only: bool,
    },

    /// Publish files, directories, or one producer stream through the existing HTTPS vhost.
    Link {
        /// Files/directories to publish. Multiple paths become one ZIP archive.
        #[clap(value_name = "PATH", num_args = 0..)]
        paths: Vec<PathBuf>,

        /// Read one binary stream from standard input. The first GET consumes it.
        #[clap(long, conflicts_with = "exec")]
        stdin: bool,

        /// Run one literal producer command after the first GET (Unix only).
        /// The command starts after a `--` separator and is never interpreted by a shell.
        #[clap(long, conflicts_with = "stdin")]
        exec: bool,

        /// Literal executable and arguments following the `--exec --` separator.
        #[clap(last = true, value_name = "COMMAND", num_args = 0..)]
        command: Vec<OsString>,

        /// Address of the remote server hosting the vhost rendezvous.
        #[clap(short, long, value_name = "ADDR", env = "BORE_SERVER", default_value = DEFAULT_SERVER)]
        to: String,

        /// Optional secret for authentication.
        #[clap(
            short,
            long,
            value_name = "SECRET",
            env = "BORE_SECRET",
            hide_env_values = true
        )]
        secret: Option<String>,

        /// Add PEM CA certificates while retaining hostname verification.
        #[clap(long, value_name = "PATH", env = "BORE_CA_CERT")]
        ca_cert: Option<PathBuf>,

        /// Force the encrypted TCP relay instead of requesting QUIC.
        #[clap(long)]
        relay_only: bool,

        /// Number of independent relay/direct carriers (0 = automatic, 1..=32 fixed).
        #[clap(long, value_name = "N", default_value_t = 1u16, value_parser = clap::value_parser!(u16).range(0..=32), env = "BORE_CARRIERS")]
        carriers: u16,

        /// Filename advertised to HTTP clients; defaults to the source basename.
        #[clap(long, value_name = "NAME")]
        filename: Option<String>,

        /// Maximum concurrent downloads (default 8).
        #[clap(long, value_name = "N", value_parser = clap::value_parser!(u16).range(1..=256), env = "BORE_TRANSFER_MAX_DOWNLOADS")]
        max_downloads: Option<u16>,

        /// Progress log interval in whole seconds (1..=60).
        #[clap(long, value_name = "SECS", default_value_t = DEFAULT_STATS_INTERVAL.as_secs(), value_parser = clap::value_parser!(u64).range(MIN_STATS_INTERVAL_SECS..=MAX_STATS_INTERVAL_SECS), env = "BORE_TRANSFER_STATS_INTERVAL")]
        stats_interval: u64,
    },
}

#[cfg(all(
    feature = "vpn",
    any(
        target_os = "linux",
        target_os = "macos",
        target_os = "windows",
        target_os = "android"
    )
))]
#[derive(Subcommand, Debug)]
enum VpnCommand {
    /// Register a VPN link id and wait for a connector.
    Listen(VpnListenArgs),
    /// Dial a VPN link id registered by a listener.
    Connect(VpnConnectArgs),
}

#[cfg(all(
    feature = "vpn",
    any(
        target_os = "linux",
        target_os = "macos",
        target_os = "windows",
        target_os = "android"
    )
))]
#[derive(clap::Args, Debug)]
struct VpnListenArgs {
    /// Server address (host or https://host).
    #[clap(short, long, value_name = "ADDR", env = "BORE_SERVER", default_value = DEFAULT_SERVER)]
    to: String,

    /// Shared secret for authentication (required).
    #[clap(
        short,
        long,
        value_name = "SECRET",
        env = "BORE_SECRET",
        hide_env_values = true,
        required = true
    )]
    secret: String,

    /// VPN link identifier.
    #[clap(long, value_name = "ID", env = "BORE_VPN_ID", required = true)]
    id: String,

    /// Skip TLS certificate verification for self-signed servers.
    #[clap(long, env = "BORE_INSECURE")]
    insecure: bool,

    /// Reconnect on disconnect (with exponential backoff).
    #[clap(long, env = "BORE_AUTO_RECONNECT")]
    auto_reconnect: bool,

    /// Subnets this side exposes (comma-separated CIDRs, e.g. 192.168.50.0/24).
    /// Omit for host-only mode; presence enables gateway mode.
    #[clap(
        long,
        value_name = "CIDR[,CIDR...]",
        env = "BORE_VPN_ADVERTISE",
        value_delimiter = ','
    )]
    advertise: Vec<String>,

    /// Static overlay IPv4 address with prefix (e.g. 172.31.0.1/30). Omit to use server pool.
    #[clap(long, value_name = "IP/PREFIX", env = "BORE_VPN_ADDR")]
    vpn_addr: Option<String>,

    /// Peer's overlay address for static mode (required with --vpn-addr).
    #[clap(
        long,
        value_name = "IP",
        env = "BORE_VPN_PEER_ADDR",
        requires = "vpn_addr"
    )]
    vpn_peer_addr: Option<String>,

    /// TUN interface name ("auto" = first free boreN, lets many instances share a host).
    #[clap(long, value_name = "NAME", default_value = "auto")]
    tun_name: String,

    /// Interface MTU.
    #[clap(long, value_name = "N", default_value_t = 1350u16)]
    mtu: u16,

    /// Pin --mtu: keep it fixed for the link lifetime (tests/benchmarks). The
    /// direct-path PMTU monitor then only WARNS when the path MTU is smaller,
    /// instead of resizing the TUN to follow it. Off by default (auto-tune).
    #[clap(long)]
    pin_mtu: bool,

    /// Print route/NAT commands instead of running them (interface is still created).
    #[clap(long)]
    no_route_manage: bool,

    /// Masquerade NAT'd (`real@exposed`) subnets toward the LAN so peers reach every
    /// host behind the gateway, not just the gateway itself (needed when the gateway
    /// is not the LAN's router). Off by default: preserves the peer's source IP for
    /// per-peer LAN ACLs / site↔site identical-LAN.
    #[clap(long)]
    nat_masquerade: bool,

    /// Insert an ACCEPT for the tun↔LAN pair into the iptables FORWARD chain so
    /// peers reach hosts BEHIND this gateway on a default-deny FORWARD host (the
    /// Docker daemon sets `-P FORWARD DROP`; ufw/hardened hosts too). Without it,
    /// bore only DETECTS a default-deny FORWARD and warns with the manual fix —
    /// only the gateway host itself would be reachable. Reverted on exit (RAII).
    #[clap(long)]
    forward_accept: bool,

    /// STUN server (host:port).
    #[clap(long, value_name = "HOST:PORT", env = "BORE_STUN_SERVER")]
    stun_server: Option<String>,

    /// Try UPnP-IGD to add a router-mapped UDP candidate.
    #[clap(long, env = "BORE_UPNP")]
    upnp: bool,

    /// Also advertise predicted symmetric-NAT ports.
    #[clap(long, env = "BORE_TRY_PORT_PREDICTION")]
    try_port_prediction: bool,

    /// Bind the UDP hole-punch socket to this fixed port.
    #[clap(
        long,
        value_name = "PORT",
        default_value_t = 0u16,
        env = "BORE_NAT_UDP_PREFERRED_PORT"
    )]
    nat_udp_preferred_port: u16,

    /// How long (seconds) to wait before re-checking the preferred UDP port.
    #[clap(
        long,
        value_name = "SECS",
        default_value_t = 0u64,
        env = "BORE_NAT_UDP_RELEASE_TIMEOUT"
    )]
    nat_udp_release_timeout: u64,

    /// Never attempt the direct UDP path; stay on the server relay.
    #[clap(long, env = "BORE_VPN_RELAY_ONLY")]
    relay_only: bool,

    /// Number of parallel relay carrier substream pairs (1-16). Both sides and
    /// the server's --max-carriers must agree; the minimum wins.
    #[clap(
        long,
        value_name = "N",
        default_value_t = 1u16,
        env = "BORE_VPN_CARRIERS"
    )]
    carriers: u16,

    /// Number of TUN queues (Linux IFF_MULTI_QUEUE, 1-8). One uplink pump per
    /// queue; useful on multi-Gbit links where a single pump is CPU-bound.
    #[clap(
        long,
        value_name = "N",
        default_value_t = 1u8,
        value_parser = clap::value_parser!(u8).range(1..=8),
        env = "BORE_VPN_TUN_QUEUES"
    )]
    tun_queues: u8,

    /// Optional operator note.
    #[clap(long, value_name = "TEXT", env = "BORE_NOTES")]
    notes: Option<String>,

    /// Max concurrent connectors (hub mode). 1 = legacy 1:1 path (byte-for-byte unchanged).
    #[clap(
        long,
        value_name = "N",
        default_value_t = 1u16,
        env = "BORE_VPN_MAX_CLIENTS"
    )]
    max_clients: u16,

    /// Install only the connector-advertised routes these CIDRs cover
    /// (exact-or-subset). Comma-separated CIDRs. Default: every advertised route.
    #[clap(
        long,
        value_name = "CIDR[,CIDR...]",
        env = "BORE_VPN_ACCEPT_ROUTES",
        value_delimiter = ','
    )]
    accept_routes: Vec<String>,

    /// Subtract these routes from the installed set. Comma-separated CIDRs.
    #[clap(
        long,
        value_name = "CIDR[,CIDR...]",
        env = "BORE_VPN_REFUSE_ROUTES",
        value_delimiter = ','
    )]
    refuse_routes: Vec<String>,

    /// Install no connector-advertised route.
    #[clap(long, env = "BORE_VPN_REFUSE_ALL_ROUTES")]
    refuse_all_routes: bool,
}

#[cfg(all(
    feature = "vpn",
    any(
        target_os = "linux",
        target_os = "macos",
        target_os = "windows",
        target_os = "android"
    )
))]
#[derive(clap::Args, Debug)]
struct VpnConnectArgs {
    /// Server address (host or https://host).
    #[clap(short, long, value_name = "ADDR", env = "BORE_SERVER", default_value = DEFAULT_SERVER)]
    to: String,

    /// Shared secret for authentication (required).
    #[clap(
        short,
        long,
        value_name = "SECRET",
        env = "BORE_SECRET",
        hide_env_values = true,
        required = true
    )]
    secret: String,

    /// VPN link identifier.
    #[clap(long, value_name = "ID", env = "BORE_VPN_ID", required = true)]
    id: String,

    /// Skip TLS certificate verification for self-signed servers.
    #[clap(long, env = "BORE_INSECURE")]
    insecure: bool,

    /// Reconnect on disconnect (with exponential backoff).
    #[clap(long, env = "BORE_AUTO_RECONNECT")]
    auto_reconnect: bool,

    /// Subnets this side exposes (comma-separated CIDRs, e.g. 192.168.50.0/24).
    /// Omit for host-only mode; presence enables gateway mode.
    #[clap(
        long,
        value_name = "CIDR[,CIDR...]",
        env = "BORE_VPN_ADVERTISE",
        value_delimiter = ','
    )]
    advertise: Vec<String>,

    /// Static overlay IPv4 address with prefix (e.g. 172.31.0.2/30). Omit to use server pool.
    #[clap(long, value_name = "IP/PREFIX", env = "BORE_VPN_ADDR")]
    vpn_addr: Option<String>,

    /// Peer's overlay address for static mode (required with --vpn-addr).
    #[clap(
        long,
        value_name = "IP",
        env = "BORE_VPN_PEER_ADDR",
        requires = "vpn_addr"
    )]
    vpn_peer_addr: Option<String>,

    /// TUN interface name ("auto" = first free boreN, lets many instances share a host).
    #[clap(long, value_name = "NAME", default_value = "auto")]
    tun_name: String,

    /// Interface MTU.
    #[clap(long, value_name = "N", default_value_t = 1350u16)]
    mtu: u16,

    /// Pin --mtu: keep it fixed for the link lifetime (tests/benchmarks). The
    /// direct-path PMTU monitor then only WARNS when the path MTU is smaller,
    /// instead of resizing the TUN to follow it. Off by default (auto-tune).
    #[clap(long)]
    pin_mtu: bool,

    /// Print route/NAT commands instead of running them (interface is still created).
    #[clap(long)]
    no_route_manage: bool,

    /// Masquerade NAT'd (`real@exposed`) subnets toward the LAN so peers reach every
    /// host behind the gateway, not just the gateway itself (needed when the gateway
    /// is not the LAN's router). Off by default: preserves the peer's source IP for
    /// per-peer LAN ACLs / site↔site identical-LAN.
    #[clap(long)]
    nat_masquerade: bool,

    /// Insert an ACCEPT for the tun↔LAN pair into the iptables FORWARD chain so
    /// peers reach hosts BEHIND this gateway on a default-deny FORWARD host (the
    /// Docker daemon sets `-P FORWARD DROP`; ufw/hardened hosts too). Without it,
    /// bore only DETECTS a default-deny FORWARD and warns with the manual fix —
    /// only the gateway host itself would be reachable. Reverted on exit (RAII).
    #[clap(long)]
    forward_accept: bool,

    /// STUN server (host:port).
    #[clap(long, value_name = "HOST:PORT", env = "BORE_STUN_SERVER")]
    stun_server: Option<String>,

    /// Try UPnP-IGD to add a router-mapped UDP candidate.
    #[clap(long, env = "BORE_UPNP")]
    upnp: bool,

    /// Also advertise predicted symmetric-NAT ports.
    #[clap(long, env = "BORE_TRY_PORT_PREDICTION")]
    try_port_prediction: bool,

    /// Bind the UDP hole-punch socket to this fixed port.
    #[clap(
        long,
        value_name = "PORT",
        default_value_t = 0u16,
        env = "BORE_NAT_UDP_PREFERRED_PORT"
    )]
    nat_udp_preferred_port: u16,

    /// How long (seconds) to wait before re-checking the preferred UDP port.
    #[clap(
        long,
        value_name = "SECS",
        default_value_t = 0u64,
        env = "BORE_NAT_UDP_RELEASE_TIMEOUT"
    )]
    nat_udp_release_timeout: u64,

    /// Never attempt the direct UDP path; stay on the server relay.
    #[clap(long, env = "BORE_VPN_RELAY_ONLY")]
    relay_only: bool,

    /// Number of parallel relay carrier substream pairs (1-16). Both sides and
    /// the server's --max-carriers must agree; the minimum wins.
    #[clap(
        long,
        value_name = "N",
        default_value_t = 1u16,
        env = "BORE_VPN_CARRIERS"
    )]
    carriers: u16,

    /// Number of TUN queues (Linux IFF_MULTI_QUEUE, 1-8). One uplink pump per
    /// queue; useful on multi-Gbit links where a single pump is CPU-bound.
    #[clap(
        long,
        value_name = "N",
        default_value_t = 1u8,
        value_parser = clap::value_parser!(u8).range(1..=8),
        env = "BORE_VPN_TUN_QUEUES"
    )]
    tun_queues: u8,

    /// Optional operator note.
    #[clap(long, value_name = "TEXT", env = "BORE_NOTES")]
    notes: Option<String>,

    /// Accept exactly these advertised routes (exact-or-subset). Comma-separated CIDRs.
    #[clap(
        long,
        value_name = "CIDR[,CIDR...]",
        env = "BORE_VPN_ACCEPT_ROUTES",
        value_delimiter = ','
    )]
    accept_routes: Vec<String>,

    /// Accept every route the listener advertises.
    #[clap(long, env = "BORE_VPN_ACCEPT_ALL_ROUTES")]
    accept_all_routes: bool,

    /// Subtract these routes from the accepted set. Comma-separated CIDRs.
    #[clap(
        long,
        value_name = "CIDR[,CIDR...]",
        env = "BORE_VPN_REFUSE_ROUTES",
        value_delimiter = ','
    )]
    refuse_routes: Vec<String>,

    /// Accept nothing (== default; for explicit, self-documenting scripts).
    #[clap(long, env = "BORE_VPN_REFUSE_ALL_ROUTES")]
    refuse_all_routes: bool,
}

/// Stack size of every tokio worker thread. The default (2 MiB) is what a
/// spawned per-connection task runs on; recursive parsers of peer-controlled
/// input (the SSH gateway's certificate/key decoder) overflow it long before
/// the 8 MiB main thread. Defence in depth only: the parsers carry their own
/// depth bounds, this just keeps one more class of deep input from aborting
/// the process.
const WORKER_THREAD_STACK_SIZE: usize = 8 * 1024 * 1024;

fn run(command: Command) -> Result<()> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_stack_size(WORKER_THREAD_STACK_SIZE)
        .build()
        .context("failed to build tokio runtime")?
        .block_on(run_async(command))
}

async fn run_async(command: Command) -> Result<()> {
    // Race the command against a shutdown signal so Ctrl-C / SIGTERM / SIGHUP (e.g.
    // `docker stop`, systemd) exit cleanly with a log line instead of an abrupt
    // kill mid-transfer.
    // `bore transfer web` owns its own signal lifecycle: the first signal
    // must DESTROY the room (bounded close) and only a second may force the
    // process out. The generic race below just returns, which would leave the
    // room alive on the server for the whole owner grace.
    if matches!(
        &command,
        Command::Transfer {
            command: TransferCommand::Web { .. } | TransferCommand::Link { .. }
        }
    ) {
        return dispatch(command).await;
    }
    tokio::select! {
        res = dispatch(command) => res,
        _ = shutdown_signal() => {
            info!("shutdown signal received, exiting");
            Ok(())
        }
    }
}

/// True when SIGHUP is ignored for this process, per the `SigIgn:` mask of
/// `/proc/self/status` (bit 0 = signal 1). That is how `nohup` asks a program
/// to survive a hangup, and installing a handler would silently undo it.
#[cfg(any(target_os = "linux", test))]
fn sighup_ignored(proc_status: &str) -> bool {
    proc_status
        .lines()
        .find_map(|line| line.strip_prefix("SigIgn:"))
        .and_then(|mask| u64::from_str_radix(mask.trim(), 16).ok())
        .is_some_and(|mask| mask & 1 != 0)
}

/// Wait for Ctrl-C, or SIGTERM on Unix (what `docker stop` / systemd send), or
/// SIGHUP on Linux (a closed terminal or a dropped SSH session).
///
/// SIGHUP's default action kills the process without unwinding, so nothing
/// reverted the host state a command had set up — `bore vpn` left its routes,
/// nft table and `ip_forward` behind (F-SIG). It is handled only when not
/// already ignored: under `nohup` the process must keep running.
async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        use tokio::signal::unix::{signal, SignalKind};
        match signal(SignalKind::terminate()) {
            Ok(mut s) => {
                s.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    #[cfg(target_os = "linux")]
    let hangup = async {
        use tokio::signal::unix::{signal, SignalKind};
        // Unreadable status: leave SIGHUP alone rather than risk undoing nohup.
        let ignored = std::fs::read_to_string("/proc/self/status")
            .map(|status| sighup_ignored(&status))
            .unwrap_or(true);
        if ignored {
            return std::future::pending::<()>().await;
        }
        match signal(SignalKind::hangup()) {
            Ok(mut s) => {
                s.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    #[cfg(not(target_os = "linux"))]
    let hangup = std::future::pending::<()>();
    tokio::select! {
        _ = ctrl_c => {}
        _ = terminate => {}
        _ = hangup => {}
    }
}

/// Run the transfer-link command.  The function owns the link
/// cancellation token and joins the supervisor on every exit path, including
/// a signal received while registration is still in progress.
#[allow(clippy::too_many_arguments)]
async fn run_transfer_link(
    paths: Vec<PathBuf>,
    stdin: bool,
    exec: bool,
    command: Vec<OsString>,
    to: String,
    secret: Option<String>,
    ca_cert: Option<PathBuf>,
    relay_only: bool,
    carriers: u16,
    filename: Option<String>,
    max_downloads: Option<u16>,
    stats_interval: u64,
) -> Result<()> {
    if stdin && exec {
        anyhow::bail!("--stdin and --exec are mutually exclusive");
    }
    if (stdin || exec) && !paths.is_empty() {
        anyhow::bail!("source paths cannot be combined with --stdin or --exec");
    }
    if !stdin && !exec && paths.is_empty() {
        anyhow::bail!("provide at least one PATH, or use --stdin/--exec");
    }
    if !exec && !command.is_empty() {
        anyhow::bail!("a producer command requires --exec");
    }
    if exec && command.is_empty() {
        anyhow::bail!("--exec requires a command after the `--` separator");
    }
    let prepared = if stdin {
        let filename = filename
            .as_deref()
            .context("--filename is required with --stdin")?;
        PreparedSource::OneShot(
            prepare_stdin(filename.to_owned()).context("invalid --stdin filename")?,
        )
    } else if exec {
        #[cfg(not(unix))]
        anyhow::bail!("--exec is supported only on Unix platforms");
        #[cfg(unix)]
        {
            let filename = filename
                .as_deref()
                .context("--filename is required with --exec")?;
            PreparedSource::OneShot(
                prepare_exec(filename.to_owned(), command).context("invalid --exec source")?,
            )
        }
    } else {
        prepare_selection(paths, filename.as_deref())
            .await
            .context("cannot prepare transfer-link source")?
    };
    let one_shot = stdin || exec;
    if one_shot && max_downloads.unwrap_or(1) != 1 {
        anyhow::bail!("--stdin and --exec require exactly one download");
    }
    let advertised_filename = prepared.filename().to_owned();
    let one_shot_failure = match &prepared {
        PreparedSource::OneShot(stream) => Some(stream.failure_receiver()),
        PreparedSource::File(_) | PreparedSource::Archive(_) => None,
    };
    let options = LinkOptions::new(
        advertised_filename.clone(),
        usize::from(if one_shot {
            1
        } else {
            max_downloads.unwrap_or(DEFAULT_MAX_DOWNLOADS as u16)
        }),
        Duration::from_secs(stats_interval),
    )
    .context("invalid transfer-link limits")?;
    let effective_max_downloads = if one_shot {
        1
    } else {
        max_downloads.unwrap_or(DEFAULT_MAX_DOWNLOADS as u16)
    };
    let supervisor = bind_source_supervisor(
        prepared.clone(),
        options,
        LinkSupervisorConfig {
            to,
            secret,
            ca_cert,
            relay_only,
            carriers,
        },
    )
    .await
    .context("cannot start transfer-link listener")?;

    let session_id = supervisor.session_id();
    let shutdown = CancellationToken::new();
    let (ready_tx, mut ready_rx) = oneshot::channel();
    let mut task: JoinHandle<Result<()>> = tokio::spawn(supervisor.run(shutdown.clone(), ready_tx));

    let base_url = tokio::select! {
        announced = &mut ready_rx => match announced {
            Ok(url) => url,
            Err(_) => {
                // The one-shot sender is owned by the supervisor.  If it is
                // dropped before publication, wait for that task here so the
                // actual typed TLS/registration error is preserved instead
                // of reporting only the generic `channel closed` message.
                let result = task
                    .await
                    .context("transfer-link supervisor task failed")?;
                result.context("transfer-link stopped before announcing a URL")?;
                anyhow::bail!("transfer-link stopped before announcing a URL")
            }
        },
        result = &mut task => {
            let result = result.context("transfer-link supervisor task failed")?;
            result.context("transfer-link stopped before announcing a URL")?;
            anyhow::bail!("transfer-link stopped before announcing a URL")
        }
        _ = shutdown_signal() => {
            shutdown.cancel();
            finish_transfer_link_task(&mut task).await?;
            return Ok(());
        }
    };
    let public_url = public_file_url(&base_url, &advertised_filename)
        .context("server announced an invalid transfer-link URL")?;
    println!("{public_url}");
    std::io::stdout()
        .flush()
        .context("failed to flush transfer-link URL")?;
    info!(
        session_id,
        size = ?prepared.known_size(),
        max_downloads = effective_max_downloads,
        relay_only,
        carriers,
        "transfer-link session ready"
    );

    let one_shot_failure = wait_for_one_shot_failure(one_shot_failure);
    tokio::pin!(one_shot_failure);
    tokio::select! {
        result = &mut task => {
            result.context("transfer-link supervisor task failed")??;
        }
        _ = &mut one_shot_failure => {
            shutdown.cancel();
            finish_transfer_link_task(&mut task).await?;
            anyhow::bail!("transfer-link one-shot producer failed; restart the producer and download")
        }
        _ = shutdown_signal() => {
            shutdown.cancel();
            finish_transfer_link_task(&mut task).await?;
        }
    }
    Ok(())
}

async fn wait_for_one_shot_failure(receiver: Option<watch::Receiver<bool>>) {
    let Some(mut receiver) = receiver else {
        std::future::pending::<()>().await;
        return;
    };
    loop {
        if *receiver.borrow() {
            return;
        }
        if receiver.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

async fn finish_transfer_link_task(task: &mut JoinHandle<Result<()>>) -> Result<()> {
    match timeout(Duration::from_secs(10), task).await {
        Ok(result) => result.context("transfer-link supervisor task failed")?,
        Err(_) => anyhow::bail!("transfer-link supervisor did not stop within 10 seconds"),
    }
}

async fn dispatch(command: Command) -> Result<()> {
    match command {
        Command::Local {
            udp_candidate,
            udp_no_stun,
            local_host: local_host_flag,
            local_port: local_target,
            to,
            port,
            secret,
            tcp_secret_id,
            insecure,
            https,
            force_https,
            udp,
            stun_server,
            upnp,
            try_port_prediction,
            nat_udp_preferred_port,
            nat_udp_release_timeout,
            max_conns,
            basic_auth,
            notes,
            carriers,
            auto_reconnect,
            webserver_log,
            webserver_log_max_files,
            webserver_log_max_file_size,
        } => {
            let (local_host, local_port) =
                resolve_local_target(&local_target, local_host_flag.as_deref())?;
            let notes = clamp_notes(notes);
            if let Some(creds) = &basic_auth {
                if !creds.contains(':') {
                    Args::command()
                        .error(
                            ErrorKind::InvalidValue,
                            "--basic-auth must be in the form \"user:pass\"",
                        )
                        .exit();
                }
            }

            // Build access logger for public tunnels.
            let access_logger = AccessLogConfig::from_flags(
                webserver_log.clone(),
                webserver_log_max_files,
                webserver_log_max_file_size,
            )?
            .map(|cfg| Arc::new(AccessLogger::new(cfg)));

            // The direct-UDP path (hole-punched QUIC) exists only for secret
            // tunnels: a public tunnel always relays through the server, which owns
            // the public port, so there is no peer to punch to. These flags are
            // inert on the public path — warn loudly rather than dropping them
            // silently, and only emit the "resolved UDP settings" line when it is
            // actually a secret tunnel.
            match tcp_secret_id {
                Some(id) => {
                    if udp {
                        info!(
                            mode = "local",
                            udp,
                            stun_server = ?stun_server.as_deref(),
                            upnp,
                            try_port_prediction,
                            nat_udp_preferred_port,
                            nat_udp_release_timeout,
                            max_conns,
                            carriers,
                            "resolved UDP optimization settings",
                        );
                    }
                    let meta = ProviderMeta {
                        notes,
                        basic_auth,
                        auto_reconnect,
                        // Secret providers have no HTTPS policy (secret has no vhost
                        // frontend). Vhost providers set this from the CLI in phase 3.
                        https_policy: None,
                        // Backend TLS is a vhost-only concern; secret providers
                        // never originate TLS to the local backend.
                        backend_tls: false,
                        backend_tls_sni: None,
                        reservation_key: None,
                    };
                    let gather = bore_cli::holepunch::GatherOptions {
                        port_map: upnp,
                        port_prediction: try_port_prediction,
                        manual_candidates: udp_candidate.clone(),
                        no_stun: udp_no_stun,
                        ..Default::default()
                    };
                    let connect = move || {
                        let (local_host, to, id, secret, stun_server, meta, access_logger, gather) = (
                            local_host.clone(),
                            to.clone(),
                            id.clone(),
                            secret.clone(),
                            stun_server.clone(),
                            meta.clone(),
                            access_logger.clone(),
                            gather.clone(),
                        );
                        async move {
                            Client::new_secret_provider(
                                &local_host,
                                local_port,
                                &to,
                                &id,
                                secret.as_deref(),
                                insecure,
                                udp,
                                stun_server.as_deref(),
                                gather,
                                nat_udp_preferred_port,
                                nat_udp_release_timeout,
                                max_conns,
                                carriers,
                                meta,
                                access_logger,
                            )
                            .await
                        }
                    };
                    reconnect::run(auto_reconnect, connect, serve_client).await?;
                }
                None => {
                    if upnp
                        || try_port_prediction
                        || stun_server.is_some()
                        || nat_udp_preferred_port != 0
                        || !udp_candidate.is_empty()
                        || udp_no_stun
                    {
                        warn!(
                            upnp,
                            try_port_prediction,
                            stun_server = ?stun_server.as_deref(),
                            nat_udp_preferred_port,
                            "ignoring secret-tunnel-only UDP options on a public tunnel: \
                             --upnp / --stun-server / --try-port-prediction / \
                             --nat-udp-preferred-port apply to secret tunnels only \
                             (pass --tcp-secret-id). Use --udp on public tunnels for \
                             QUIC direct path.",
                        );
                    }
                    // Resolve the per-tunnel HTTPS policy. `--force-https` is a
                    // deprecated alias that forces `redirect`.
                    if force_https {
                        warn!("--force-https is deprecated; use `--https=redirect`");
                    }
                    let https_policy = resolve_cli_https_policy(https, force_https);
                    // Derive the legacy bool fields so an OLD server (which ignores
                    // https_policy) still sees the request; a NEW server prefers
                    // https_policy when present (see server.rs resolve).
                    let (https_bool, force_https_bool) = legacy_https_bools(https_policy);
                    let options = TunnelOptions {
                        https: https_bool,
                        force_https: force_https_bool,
                        basic_auth,
                        notes,
                        carriers,
                        udp,
                        auto_reconnect,
                        webserver_log: webserver_log.is_some(),
                        max_conns,
                        local_host: Some(local_host.clone()),
                        local_port,
                        https_policy,
                        // Declared by `Client::new`, which is also what actually
                        // starts the heartbeat task: the two must never diverge,
                        // so the CLI does not get a say (DEC-VE2).
                        ctrl_heartbeat: false,
                        ctrl_heartbeat_ms: 0,
                        // Filled by `Client::new`, like the heartbeat fields.
                        client_version: String::new(),
                        // Filled per attempt by the connect closure (D7).
                        preferred_port: None,
                    };
                    // Sticky public port (plan 005, D7): a `--port 0` tunnel
                    // that reconnects asks for the port it held, so an outage
                    // does not move its public address. The server falls back
                    // to a random port when that one is gone.
                    let last_port = Arc::new(std::sync::atomic::AtomicU16::new(0));
                    let connect = move || {
                        let (local_host, to, secret, mut options, access_logger, last_port) = (
                            local_host.clone(),
                            to.clone(),
                            secret.clone(),
                            options.clone(),
                            access_logger.clone(),
                            Arc::clone(&last_port),
                        );
                        async move {
                            options.preferred_port = sticky_preferred_port(
                                port,
                                last_port.load(std::sync::atomic::Ordering::Relaxed),
                            );
                            let client = Client::new(
                                &local_host,
                                local_port,
                                &to,
                                port,
                                secret.as_deref(),
                                insecure,
                                options,
                                access_logger,
                            )
                            .await?;
                            last_port
                                .store(client.remote_port(), std::sync::atomic::Ordering::Relaxed);
                            Ok(client)
                        }
                    };
                    reconnect::run(auto_reconnect, connect, serve_client).await?;
                }
            }
        }
        Command::Proxy {
            udp_candidate,
            udp_no_stun,
            local_proxy_port,
            to,
            secret,
            tcp_secret_id,
            insecure,
            udp,
            stun_server,
            upnp,
            try_port_prediction,
            nat_udp_preferred_port,
            nat_udp_release_timeout,
            notes,
            carriers,
            auto_reconnect,
        } => {
            let bind_addr = parse_proxy_addr(&local_proxy_port)?;
            let notes = clamp_notes(notes);
            if udp {
                info!(
                    mode = "proxy",
                    udp,
                    stun_server = ?stun_server.as_deref(),
                    upnp,
                    try_port_prediction,
                    nat_udp_preferred_port,
                    nat_udp_release_timeout,
                    carriers,
                    "resolved UDP optimization settings",
                );
            }
            let gather = bore_cli::holepunch::GatherOptions {
                port_map: upnp,
                port_prediction: try_port_prediction,
                manual_candidates: udp_candidate.clone(),
                no_stun: udp_no_stun,
                ..Default::default()
            };
            let connect = move || {
                let (to, tcp_secret_id, secret, stun_server, notes, gather) = (
                    to.clone(),
                    tcp_secret_id.clone(),
                    secret.clone(),
                    stun_server.clone(),
                    notes.clone(),
                    gather.clone(),
                );
                async move {
                    Proxy::new(
                        &to,
                        bind_addr,
                        &tcp_secret_id,
                        secret.as_deref(),
                        insecure,
                        udp,
                        stun_server.as_deref(),
                        gather,
                        nat_udp_preferred_port,
                        nat_udp_release_timeout,
                        carriers,
                        notes,
                        auto_reconnect,
                    )
                    .await
                }
            };
            reconnect::run(auto_reconnect, connect, serve_proxy).await?;
        }
        Command::Transfer { command } => match command {
            TransferCommand::Listener {
                dest_path,
                to,
                secret,
                transfer_id,
                insecure,
                relay_only,
                stun_server,
                upnp,
                try_port_prediction,
                nat_udp_preferred_port,
                nat_udp_release_timeout,
                carriers,
                overwrite,
                rename,
                persistent,
                ask_confirm,
                confirm_timeout,
                stall_timeout,
                no_fsync,
            } => {
                let collision = match (overwrite, rename) {
                    (true, false) => CollisionPolicy::Overwrite,
                    (false, true) => CollisionPolicy::Rename,
                    _ => CollisionPolicy::Fail,
                };
                if !relay_only {
                    info!(
                        mode = "transfer-listener",
                        stun_server = ?stun_server.as_deref(),
                        upnp,
                        try_port_prediction,
                        nat_udp_preferred_port,
                        nat_udp_release_timeout,
                        carriers,
                        "resolved transfer UDP settings"
                    );
                }
                bore_cli::transfer::run_listener(TransferListenerOptions {
                    to,
                    secret,
                    insecure,
                    transfer_id,
                    dest_path,
                    relay_only,
                    stun_server,
                    upnp,
                    try_port_prediction,
                    nat_udp_preferred_port,
                    nat_udp_release_timeout,
                    carriers,
                    collision,
                    persistent,
                    ask_confirm,
                    confirm_timeout,
                    stall_timeout,
                    no_fsync,
                })
                .await?;
            }
            TransferCommand::Sender {
                sources,
                source_files,
                ask_confirm,
                output,
                to,
                secret,
                transfer_id,
                insecure,
                relay_only,
                stun_server,
                upnp,
                try_port_prediction,
                nat_udp_preferred_port,
                nat_udp_release_timeout,
                carriers,
                parallel,
                symlinks,
                devices,
                stall_timeout,
            } => {
                if !relay_only {
                    info!(
                        mode = "transfer-sender",
                        stun_server = ?stun_server.as_deref(),
                        upnp,
                        try_port_prediction,
                        nat_udp_preferred_port,
                        nat_udp_release_timeout,
                        carriers,
                        "resolved transfer UDP settings"
                    );
                }
                bore_cli::transfer::run_sender(TransferSenderOptions {
                    to,
                    secret,
                    insecure,
                    transfer_id,
                    sources,
                    source_files,
                    ask_confirm,
                    output,
                    relay_only,
                    stun_server,
                    upnp,
                    try_port_prediction,
                    nat_udp_preferred_port,
                    nat_udp_release_timeout,
                    carriers,
                    parallel,
                    symlinks,
                    devices,
                    stall_timeout,
                })
                .await?;
            }
            TransferCommand::Web {
                to,
                secret,
                insecure,
                open,
                relay_only,
            } => {
                bore_cli::web_transfer_cli::run_web_transfer(
                    bore_cli::web_transfer_cli::OwnerClientConfig {
                        endpoint: to,
                        secret,
                        insecure,
                        open_browser: open,
                        relay_only,
                        ..Default::default()
                    },
                )
                .await?;
            }
            TransferCommand::Link {
                paths,
                stdin,
                exec,
                command,
                to,
                secret,
                ca_cert,
                relay_only,
                carriers,
                filename,
                max_downloads,
                stats_interval,
            } => {
                run_transfer_link(
                    paths,
                    stdin,
                    exec,
                    command,
                    to,
                    secret,
                    ca_cert,
                    relay_only,
                    carriers,
                    filename,
                    max_downloads,
                    stats_interval,
                )
                .await?;
            }
        },
        #[cfg(all(
            feature = "vpn",
            any(
                target_os = "linux",
                target_os = "macos",
                target_os = "windows",
                target_os = "android"
            )
        ))]
        Command::Vpn { command } => match command {
            VpnCommand::Listen(args) => {
                let advertise_entries: Result<Vec<_>> = args
                    .advertise
                    .iter()
                    .map(|s| s.parse::<AdvertiseEntry>())
                    .collect();
                let advertise_entries =
                    advertise_entries.context("failed to parse --advertise CIDRs")?;

                let addr_request = match (&args.vpn_addr, &args.vpn_peer_addr) {
                    (None, None) => VpnAddrRequest::Pool,
                    (Some(addr_str), Some(peer_str)) => {
                        let (addr_s, prefix_s) = addr_str
                            .split_once('/')
                            .context("missing '/' in --vpn-addr (format: 172.31.0.1/30)")?;
                        let addr = addr_s.parse().context("invalid IP in --vpn-addr")?;
                        let prefix = prefix_s.parse().context("invalid prefix in --vpn-addr")?;
                        let peer = peer_str.parse().context("invalid IP in --vpn-peer-addr")?;
                        VpnAddrRequest::Static { addr, prefix, peer }
                    }
                    (Some(_), None) => anyhow::bail!("--vpn-addr requires --vpn-peer-addr"),
                    (None, Some(_)) => anyhow::bail!("--vpn-peer-addr requires --vpn-addr"),
                };

                let accept_routes = args
                    .accept_routes
                    .iter()
                    .map(|s| s.parse::<Ipv4Net>())
                    .collect::<Result<Vec<_>>>()
                    .context("failed to parse --accept-routes CIDRs")?;
                let refuse_routes = args
                    .refuse_routes
                    .iter()
                    .map(|s| s.parse::<Ipv4Net>())
                    .collect::<Result<Vec<_>>>()
                    .context("failed to parse --refuse-routes CIDRs")?;
                let vpn_args = vpn::VpnListenArgs {
                    to: args.to,
                    secret: args.secret,
                    id: args.id,
                    insecure: args.insecure,
                    advertise_entries,
                    addr_request,
                    tun_name: args.tun_name,
                    mtu: args.mtu,
                    pin_mtu: args.pin_mtu,
                    no_route_manage: args.no_route_manage,
                    nat_masquerade: args.nat_masquerade,
                    forward_accept: args.forward_accept,
                    stun_server: args.stun_server,
                    upnp: args.upnp,
                    try_port_prediction: args.try_port_prediction,
                    nat_udp_preferred_port: args.nat_udp_preferred_port,
                    nat_udp_release_timeout: args.nat_udp_release_timeout,
                    relay_only: args.relay_only,
                    auto_reconnect: args.auto_reconnect,
                    carriers: args.carriers,
                    tun_queues: args.tun_queues as usize,
                    notes: args.notes,
                    max_clients: args.max_clients,
                    accept_routes,
                    refuse_routes,
                    refuse_all_routes: args.refuse_all_routes,
                };

                vpn::run_listen(vpn_args).await?;
            }
            VpnCommand::Connect(args) => {
                let advertise_entries: Result<Vec<_>> = args
                    .advertise
                    .iter()
                    .map(|s| s.parse::<AdvertiseEntry>())
                    .collect();
                let advertise_entries =
                    advertise_entries.context("failed to parse --advertise CIDRs")?;

                let accept_routes: Result<Vec<_>> = args
                    .accept_routes
                    .iter()
                    .map(|s| s.parse::<Ipv4Net>())
                    .collect();
                let accept_routes =
                    accept_routes.context("failed to parse --accept-routes CIDRs")?;

                let refuse_routes: Result<Vec<_>> = args
                    .refuse_routes
                    .iter()
                    .map(|s| s.parse::<Ipv4Net>())
                    .collect();
                let refuse_routes =
                    refuse_routes.context("failed to parse --refuse-routes CIDRs")?;

                let addr_request = match (&args.vpn_addr, &args.vpn_peer_addr) {
                    (None, None) => VpnAddrRequest::Pool,
                    (Some(addr_str), Some(peer_str)) => {
                        let (addr_s, prefix_s) = addr_str
                            .split_once('/')
                            .context("missing '/' in --vpn-addr (format: 172.31.0.2/30)")?;
                        let addr = addr_s.parse().context("invalid IP in --vpn-addr")?;
                        let prefix = prefix_s.parse().context("invalid prefix in --vpn-addr")?;
                        let peer = peer_str.parse().context("invalid IP in --vpn-peer-addr")?;
                        VpnAddrRequest::Static { addr, prefix, peer }
                    }
                    (Some(_), None) => anyhow::bail!("--vpn-addr requires --vpn-peer-addr"),
                    (None, Some(_)) => anyhow::bail!("--vpn-peer-addr requires --vpn-addr"),
                };

                let vpn_args = vpn::VpnConnectArgs {
                    to: args.to,
                    secret: args.secret,
                    id: args.id,
                    insecure: args.insecure,
                    advertise_entries,
                    addr_request,
                    tun_name: args.tun_name,
                    mtu: args.mtu,
                    pin_mtu: args.pin_mtu,
                    no_route_manage: args.no_route_manage,
                    nat_masquerade: args.nat_masquerade,
                    forward_accept: args.forward_accept,
                    stun_server: args.stun_server,
                    upnp: args.upnp,
                    try_port_prediction: args.try_port_prediction,
                    nat_udp_preferred_port: args.nat_udp_preferred_port,
                    nat_udp_release_timeout: args.nat_udp_release_timeout,
                    relay_only: args.relay_only,
                    auto_reconnect: args.auto_reconnect,
                    carriers: args.carriers,
                    tun_queues: args.tun_queues as usize,
                    notes: args.notes,
                    accept_routes,
                    accept_all_routes: args.accept_all_routes,
                    refuse_routes,
                    refuse_all_routes: args.refuse_all_routes,
                };

                vpn::run_connect(vpn_args).await?;
            }
        },
        Command::Server {
            min_port,
            max_port,
            secret,
            max_conns,
            max_conns_per_tunnel,
            max_conns_per_ip,
            max_carriers,
            control_port,
            bind_domain,
            cert_file,
            key_file,
            bind_addr,
            bind_tunnels,
            udp,
            no_udp_adaptive_plan,
            udp_stream_receive_window,
            udp_connection_receive_window,
            udp_send_window,
            udp_socket_recv_buffer,
            udp_socket_send_buffer,
            udp_max_streams,
            udp_memory_budget,
            admin_token,
            control_hsts,
            require_tls,
            vhost_config,
            vhost_base_domain,
            vhost_http_port,
            vhost_https_port,
            vhost_quic_port,
            stun_alt_port,
            vhost_mode,
            vhost_cert_file,
            vhost_key_file,
            ssh_jump_base_domain,
            #[cfg(feature = "vpn")]
            vpn,
            #[cfg(feature = "vpn")]
            vpn_pool,
            #[cfg(feature = "vpn")]
            vpn_max_links,
            #[cfg(feature = "vpn")]
            vpn_hub_prefix,
            webserver_log,
            webserver_log_max_files,
            webserver_log_max_file_size,
            firewall_dir,
            firewall_log,
            firewall_data,
            #[cfg(feature = "ssh-gateway")]
            ssh_gateway,
            #[cfg(feature = "ssh-gateway")]
            ssh_port,
            #[cfg(feature = "ssh-gateway")]
            ssh_host_key_file,
            #[cfg(feature = "ssh-gateway")]
            ssh_authorized_keys_dir,
            #[cfg(feature = "ssh-gateway")]
            ssh_passwords_file,
            #[cfg(feature = "ssh-gateway")]
            ssh_banner,
            #[cfg(feature = "ssh-gateway")]
            ssh_advertise_address,
            #[cfg(feature = "ssh-gateway")]
            ssh_advertise_port,
            #[cfg(feature = "ssh-gateway")]
            ssh_window_size,
            web_transfer_base_url,
            web_transfer_stun,
            web_transfer_no_stun,
            web_transfer_max_rooms,
            web_transfer_max_peers,
            web_transfer_max_peers_per_room,
            web_transfer_max_offers_per_peer,
            web_transfer_max_entries_per_offer,
            web_transfer_max_offer_bytes,
            web_transfer_max_metadata_per_room,
            web_transfer_max_metadata_total,
            web_transfer_max_transfers_per_peer,
            web_transfer_max_relays,
            web_transfer_relay_rate,
            web_transfer_owner_grace,
            web_transfer_direct_carriers,
            fast_link_transfer,
            fast_link_transfer_vhost,
            fast_link_transfer_auth,
            fast_link_transfer_wait_timeout,
            fast_link_transfer_max_active,
        } => {
            let port_range = min_port..=max_port;
            if port_range.is_empty() {
                Args::command()
                    .error(ErrorKind::InvalidValue, "port range is empty")
                    .exit();
            }
            // The admin token must be hard to guess; enforce a minimum length.
            if let Some(token) = &admin_token {
                if token.chars().count() < 32 {
                    Args::command()
                        .error(
                            ErrorKind::InvalidValue,
                            "--admin-token must be at least 32 characters",
                        )
                        .exit();
                }
            }
            let mut server = Server::new(port_range, secret.as_deref());
            // Web-transfer flags resolve before the first listener binds: a
            // bad relation exits here, never after half the ports are open.
            let web_transfer_config = bore_cli::web_transfer::resolve_server_config(
                &bore_cli::web_transfer::WebTransferServerArgs {
                    base_url: web_transfer_base_url,
                    stun: web_transfer_stun,
                    no_stun: web_transfer_no_stun,
                    max_rooms: web_transfer_max_rooms,
                    max_peers_global: web_transfer_max_peers,
                    max_peers_per_room: web_transfer_max_peers_per_room,
                    max_offers_per_peer: web_transfer_max_offers_per_peer,
                    max_entries_per_offer: web_transfer_max_entries_per_offer,
                    max_offer_bytes: web_transfer_max_offer_bytes,
                    max_metadata_per_room_bytes: web_transfer_max_metadata_per_room,
                    max_metadata_total_bytes: web_transfer_max_metadata_total,
                    max_transfers_per_peer: web_transfer_max_transfers_per_peer,
                    max_relays_global: web_transfer_max_relays,
                    relay_rate_bytes_per_s: web_transfer_relay_rate,
                    owner_grace_secs: web_transfer_owner_grace,
                    direct_carriers: web_transfer_direct_carriers,
                },
                udp,
                control_port,
            )?;
            // The browser surface holds descriptors of its own — one per room
            // lease, one per peer control socket and TWO per relay pair — and
            // they are admitted by their own semaphores, so `--max-conns` does
            // not see them. Computed here, while the resolved config is still
            // in hand, and applied to the descriptor reconciliation below.
            let web_fds = web_transfer_config.as_ref().map(|config| {
                bore_cli::fdlimit::web_transfer_fds(
                    config.limits.max_rooms,
                    config.limits.max_peers_global,
                    config.limits.max_relays_global,
                )
            });
            if let Some(config) = web_transfer_config {
                server.set_web_transfer(config)?;
            }
            #[cfg(feature = "ssh-gateway")]
            let ssh_gateway_enabled = ssh_gateway;
            #[cfg(not(feature = "ssh-gateway"))]
            let ssh_gateway_enabled = false;
            if let Some(message) = ssh_jump_server_config_error(
                ssh_jump_base_domain.is_some(),
                cfg!(feature = "ssh-gateway"),
                ssh_gateway_enabled,
            ) {
                Args::command()
                    .error(ErrorKind::ArgumentConflict, message)
                    .exit();
            }
            let ssh_jump_base_domain = ssh_jump_base_domain
                .map(|domain| bore_cli::ssh_jump::validate_base_domain(&domain))
                .transpose()?;
            server.set_ssh_jump_base_domain(ssh_jump_base_domain.clone())?;
            server.set_webserver_log(
                webserver_log,
                webserver_log_max_files,
                webserver_log_max_file_size,
            )?;
            server.set_admin_token(admin_token);
            server.set_control_hsts(&control_hsts);
            server.set_require_tls(require_tls);
            // The `--max-conns` semaphore can only refuse gracefully while the
            // process can still open a descriptor per admitted connection. Above
            // the descriptor limit the kernel refuses first, with EMFILE, on
            // EVERY listener — admin API included. Reconcile the two before the
            // first listener is bound (campaign §11 measured the unreconciled
            // case in the field).
            bore_cli::fdlimit::reconcile_fd_limit_with_web(
                bore_cli::fdlimit::conn_bound_with_web(max_conns, web_fds),
                web_fds.unwrap_or(0),
            );
            server.set_max_conns(max_conns);
            server.set_max_conns_per_tunnel(max_conns_per_tunnel);
            server.set_max_conns_per_ip(max_conns_per_ip);
            server.set_max_carriers(max_carriers);
            let mut udp_tuning = parse_udp_tuning(
                &udp_stream_receive_window,
                &udp_connection_receive_window,
                &udp_send_window,
                &udp_socket_recv_buffer,
                &udp_socket_send_buffer,
                udp_max_streams,
            )?;
            let udp_budget = udp_memory_budget
                .as_deref()
                .map(parse_transfer_quota)
                .transpose()
                .context("--udp-memory-budget")?;
            if let Some(budget) = udp_budget {
                let plan = UdpDirectTuning::from_memory_budget(budget, max_carriers as u32);
                // The budget governs the three flow-control windows only; the
                // socket buffers and stream cap stay whatever the operator set.
                udp_tuning.stream_receive_window = plan.tuning.stream_receive_window;
                udp_tuning.connection_receive_window = plan.tuning.connection_receive_window;
                udp_tuning.send_window = plan.tuning.send_window;
                server.set_udp_direct_slots(Some(plan.direct_slots));
                report_udp_budget(budget, max_carriers as u32, &plan);
            }
            warn_direct_memory_shape(udp, &udp_tuning, max_carriers as u32, udp_budget);
            server.set_udp_tuning(udp_tuning);
            server.set_udp_adaptive_plan(!no_udp_adaptive_plan);
            server.set_control_port(control_port);
            if let Some(ref domain) = bind_domain {
                server.set_bind_domain(domain.clone());
            }
            // Store config values before they might be moved/consumed.
            #[cfg(feature = "vpn")]
            let config_vpn_pool = vpn_pool.clone();
            let config_vhost_base_domain = vhost_base_domain.clone();
            let config_tls = cert_file.is_some() && key_file.is_some();

            match (cert_file, key_file) {
                (Some(cert), Some(key)) => {
                    server.set_tls_files(cert.into(), key.into())?;
                }
                (None, None) => {}
                _ => {
                    Args::command()
                        .error(
                            ErrorKind::ArgumentConflict,
                            "--cert-file and --key-file must be provided together",
                        )
                        .exit();
                }
            }
            server.set_bind_addr(bind_addr);
            server.set_bind_tunnels(bind_tunnels.unwrap_or(bind_addr));
            server.set_udp(udp);
            // VPN brokering (only available when compiled with --features vpn).

            #[cfg(feature = "vpn")]
            {
                if vpn {
                    server.set_vpn(true);
                    server.set_vpn_max_links(vpn_max_links);
                    server.set_vpn_hub_prefix(vpn_hub_prefix);
                    if let Some(pool_cidr) = vpn_pool {
                        let net: bore_cli::shared::Ipv4Net = pool_cidr
                            .parse()
                            .with_context(|| format!("invalid --vpn-pool CIDR: {pool_cidr}"))?;
                        server.set_vpn_pool(net).context("invalid --vpn-pool")?;
                    }
                }
            }
            // Build the vhost config from a yaml file and/or env/CLI flags. vhost
            // is enabled when either a config file or a base domain is provided, so
            // a simple deployment needs no file (env-only), matching the rest of
            // bore's env-driven configuration. A file is only required for
            // reservations and default_headers.
            let vhost_cfg = if let Some(ref config_path) = vhost_config {
                let yaml = std::fs::read_to_string(config_path).with_context(|| {
                    format!("failed to read vhost config: {}", config_path.display())
                })?;
                Some(bore_cli::vhost::parse_config(&yaml)?)
            } else if vhost_base_domain.is_some() {
                Some(bore_cli::vhost::VhostConfig {
                    base_domain: String::new(), // filled from the flag below
                    mode: bore_cli::vhost::VhostModeCfg::Auto,
                    http_port: 80,
                    https_port: 443,
                    cert_file: None,
                    key_file: None,
                    default_headers: Default::default(),
                    default_response_headers: Default::default(),
                    reservations: Vec::new(),
                    forwarded_headers: true,
                    trusted_proxies: Vec::new(),
                })
            } else {
                None
            };

            // The direct QUIC endpoint is ONE shared UDP socket serving vhost
            // subdomains, PUBLIC tunnels (`port:N`) and SSH jump hosts
            // (`jump:<alias>`) alike, and it is bound whenever `--udp` is on —
            // never gated on the vhost configuration. So this flag must be
            // applied unconditionally too: applied only inside the vhost block,
            // a public-tunnels-only server silently ignored it and stayed on
            // the 443 default, which needs root and collides with any real
            // HTTPS service on the host. Must stay BEFORE `set_vhost`, which
            // derives the port from the vhost config when it was not set here.
            if let Some(port) = vhost_quic_port {
                server.set_vhost_quic_port(port);
            }
            if let Some(port) = stun_alt_port {
                server.set_stun_alt_port(port);
            }
            if let Some(mut cfg) = vhost_cfg {
                let mode = vhost_mode.as_ref().map(|mode| match mode.as_str() {
                    "http" => bore_cli::vhost::VhostModeCfg::Http,
                    "https" => bore_cli::vhost::VhostModeCfg::Https,
                    "both" => bore_cli::vhost::VhostModeCfg::Both,
                    "redirect-https" => bore_cli::vhost::VhostModeCfg::RedirectHttps,
                    "auto" => bore_cli::vhost::VhostModeCfg::Auto,
                    other => {
                        Args::command()
                            .error(
                                ErrorKind::InvalidValue,
                                format!("unknown --vhost-mode '{other}'; expected: http, https, both, redirect-https, auto"),
                            )
                            .exit();
                    }
                });
                // Kept with the server: a reload of the file applies them again.
                let overrides = bore_cli::vhost::VhostOverrides {
                    base_domain: vhost_base_domain,
                    mode,
                    http_port: vhost_http_port,
                    https_port: vhost_https_port,
                    cert_file: vhost_cert_file.clone(),
                    key_file: vhost_key_file,
                };
                overrides.apply(&mut cfg);
                if cfg.base_domain.trim().is_empty() {
                    Args::command()
                        .error(
                            ErrorKind::InvalidValue,
                            "vhost requires a base domain (set `base_domain` in --vhost-config or pass --vhost-base-domain / BORE_VHOST_BASE_DOMAIN)",
                        )
                        .exit();
                }
                server.set_vhost(cfg)?;
                if let Some(ref config_path) = vhost_config {
                    server.set_vhost_config_path(config_path.clone(), overrides);
                }
            }
            // Fast link transfer (D4/D19/D20): every input is validated in
            // `resolve_server_config`, never duplicated in clap. Must follow
            // `set_vhost`/`set_tls` (needs the live vhost base domain and
            // HTTPS state) and precede `set_ssh_gateway`/`listen` (reserves
            // the vhost label against SSH registrations too).
            let fast_link_args = bore_cli::fast_link::FastLinkServerArgs {
                enabled: fast_link_transfer,
                vhost: fast_link_transfer_vhost,
                auth: fast_link_transfer_auth,
                wait_timeout_secs: fast_link_transfer_wait_timeout,
                max_active: fast_link_transfer_max_active,
            };
            let resolution = bore_cli::fast_link::resolve_server_config(
                &fast_link_args,
                server.vhost_base_domain().as_deref(),
            )?;
            for flag in &resolution.ignored {
                warn!(
                    flag,
                    "fast link transfer is disabled (--fast-link-transfer / BORE_FAST_LINK_TRANSFER_ENABLED=true); ignoring this setting"
                );
            }
            if let Some(config) = resolution.config {
                let host = config.host.clone();
                server.set_fast_link(config)?;
                info!(%host, "fast link transfer enabled");
            }
            // Build and store the server configuration snapshot (D11: sanitized, no secrets).
            let udp_socket_send_buffer =
                bore_cli::shared::parse_size_bytes(&udp_socket_send_buffer).map(|b| b as usize);
            let udp_socket_recv_buffer =
                bore_cli::shared::parse_size_bytes(&udp_socket_recv_buffer).map(|b| b as usize);

            let config_view = bore_cli::admin_views::ConfigView {
                server_version: bore_cli::FULL_VERSION.to_string(),
                port_range: format!("{}-{}", min_port, max_port),
                control_port,
                max_conns: max_conns as u32,
                max_conns_per_tunnel: max_conns_per_tunnel as u32,
                max_conns_per_ip: max_conns_per_ip as u32,
                max_carriers,
                bind_addr: bind_addr.to_string(),
                bind_tunnels: bind_tunnels.unwrap_or(bind_addr).to_string(),
                udp,
                udp_socket_send_buffer,
                udp_socket_recv_buffer,
                udp_stream_receive_window,
                udp_connection_receive_window,
                udp_send_window,
                udp_max_streams,
                // Placeholder: `admin_api::config` derives the live value on
                // every read (see the field's doc comment).
                proxy_buffer_size: String::new(),
                direct_quic_keepalive_ms: None,
                direct_quic_idle_ms: None,
                udp_direct_slots: None,
                web_transfer_enabled: false,
                web_transfer_base_origin: None,
                // `set_web_transfer` fills every total when the service is
                // enabled; a disabled server publishes null, never a zero.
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
                // Always None in the snapshot: `admin_api::config` overlays
                // the live `Server::fast_link()` view on every read, so a
                // disabled server publishes null, never an object (D6).
                fast_link: None,
                bind_domain: bind_domain.clone(),
                control_hsts,
                #[cfg(feature = "vpn")]
                vpn_enabled: vpn,
                #[cfg(feature = "vpn")]
                vpn_pool: config_vpn_pool,
                #[cfg(feature = "vpn")]
                vpn_max_links: vpn_max_links as u32,
                #[cfg(feature = "vpn")]
                vpn_hub_prefix,
                #[cfg(feature = "vpn")]
                vpn_punch_timeout: Some(bore_cli::vpn_server::DEFAULT_VPN_PUNCH_TIMEOUT.as_secs()),
                vhost_enabled: !server.vhost_registry().is_empty()
                    || config_vhost_base_domain.is_some(),
                vhost_base_domain: config_vhost_base_domain,
                vhost_http_port,
                vhost_https_port,
                vhost_quic_port,
                // The CONFIGURED value: `0`/unset means an ephemeral port,
                // and an ephemeral port is precisely the case where there is
                // nothing for an operator to pin a rule to.
                stun_alt_port: Some(stun_alt_port.unwrap_or(0)),
                vhost_mode: vhost_mode.clone(),
                vhost_config: vhost_config
                    .as_ref()
                    .map(|p| p.to_string_lossy().to_string()),
                vhost_cert_file: vhost_cert_file
                    .as_ref()
                    .map(|p| p.to_string_lossy().to_string()),
                // Overlaid from the live merged vhost config on every read of
                // /admin/api/v1/config (admin_api::overlay_vhost_config), so the
                // startup value is only a placeholder for a server with no vhost.
                vhost_default_request_headers: Default::default(),
                vhost_default_response_headers: Default::default(),
                vhost_reservations: Vec::new(),
                tls: config_tls,
                ssh_gateway: false,
                ssh_jump_enabled: ssh_jump_base_domain.is_some(),
                ssh_jump_base_domain: ssh_jump_base_domain.clone(),
                ssh_jump_classic_auth_required: ssh_jump_base_domain.is_some(),
                ssh_jump_direct_quic_port: ssh_jump_base_domain.as_ref().and(vhost_quic_port),
                ssh_port: None,
                ssh_advertise_address: None,
                ssh_advertise_port: None,
                ssh_auth_pubkey: false,
                ssh_auth_password: false,
                ssh_banner: false,
                ssh_host_key_file: None,
            };
            server.set_config_view(config_view);

            // Before the first listener: nobody gets in ahead of the rules.
            if let Some(dir) = firewall_dir {
                let config = bore_cli::firewall::FirewallConfig {
                    dir,
                    data: firewall_data,
                    log: firewall_log,
                };
                server.set_firewall(bore_cli::firewall::Firewall::start(config).await?);
            }

            #[cfg(feature = "ssh-gateway")]
            {
                if ssh_port.is_some() && !ssh_gateway {
                    Args::command()
                        .error(
                            ErrorKind::ArgumentConflict,
                            "--ssh-port requires --ssh-gateway",
                        )
                        .exit();
                }
                if ssh_gateway {
                    let ssh_cfg = bore_cli::sshgw::SshGatewayConfig {
                        port: ssh_port,
                        host_key_file: ssh_host_key_file,
                        authorized_keys_dir: ssh_authorized_keys_dir,
                        passwords_file: ssh_passwords_file,
                        banner: ssh_banner,
                        window_size: ssh_window_size,
                        advertise_address: ssh_advertise_address,
                        advertise_port: ssh_advertise_port,
                    };
                    server.set_ssh_gateway(ssh_cfg)?;
                }
            }

            server.listen().await?;
        }
        Command::SshJHost {
            target,
            subdomain,
            to,
            secret,
            insecure,
            notes,
            carriers,
            udp,
            auto_reconnect,
        } => {
            let (local_host, local_port) = resolve_local_target(&target, None)?;
            let notes = clamp_notes(notes);
            let connect = move || {
                let (local_host, subdomain, to, secret, notes) = (
                    local_host.clone(),
                    subdomain.clone(),
                    to.clone(),
                    secret.clone(),
                    notes.clone(),
                );
                async move {
                    Client::new_ssh_jump_provider(
                        &local_host,
                        local_port,
                        &to,
                        &subdomain,
                        secret.as_deref(),
                        insecure,
                        carriers,
                        udp,
                        auto_reconnect,
                        notes,
                    )
                    .await
                }
            };
            reconnect::run(auto_reconnect, connect, serve_client).await?;
        }
        Command::Vhost {
            target,
            subdomain,
            id,
            reservation_key,
            to,
            secret,
            insecure,
            backend_tls,
            backend_tls_sni,
            https,
            notes,
            basic_auth,
            carriers,
            udp,
            auto_reconnect,
            webserver_log,
            webserver_log_max_files,
            webserver_log_max_file_size,
        } => {
            let (local_host, local_port) = parse_vhost_target(&target)?;
            let notes = clamp_notes(notes);
            let meta = bore_cli::client::ProviderMeta {
                notes,
                basic_auth: basic_auth.clone(),
                auto_reconnect,
                // Per-subdomain HTTPS policy from `--https`. None = inherit --vhost-mode.
                https_policy: https,
                // Backend TLS origination (`--backend-tls` / `--backend-tls-sni`):
                // tunnel to a local HTTPS backend, server-side TLS client.
                backend_tls,
                backend_tls_sni,
                reservation_key,
            };

            // Build access logger for vhost provider.
            let access_logger = AccessLogConfig::from_flags(
                webserver_log.clone(),
                webserver_log_max_files,
                webserver_log_max_file_size,
            )?
            .map(|cfg| Arc::new(AccessLogger::new(cfg)));

            let connect = move || {
                let (local_host, to, subdomain, id, secret, meta, access_logger) = (
                    local_host.clone(),
                    to.clone(),
                    subdomain.clone(),
                    id.clone(),
                    secret.clone(),
                    meta.clone(),
                    access_logger.clone(),
                );
                async move {
                    bore_cli::client::Client::new_vhost_provider_with_udp(
                        &local_host,
                        local_port,
                        &to,
                        &subdomain,
                        &id,
                        secret.as_deref(),
                        insecure,
                        carriers,
                        udp,
                        meta,
                        access_logger,
                    )
                    .await
                }
            };
            reconnect::run(auto_reconnect, connect, serve_client).await?;
        }
        Command::TestUdp {
            udp_candidate,
            udp_no_stun,
            to,
            secret,
            tcp_secret_id,
            insecure,
            stun_server,
            upnp,
            try_port_prediction,
            nat_udp_preferred_port,
            test_bandwidth,
            test_transfer_quota,
            udp_only,
        } => {
            if let Some(id) = tcp_secret_id {
                let Some(to) = to else {
                    Args::command()
                        .error(
                            ErrorKind::MissingRequiredArgument,
                            "--to is required with --tcp-secret-id",
                        )
                        .exit();
                };
                let transfer_quota = parse_transfer_quota(&test_transfer_quota)?;
                info!(
                    mode = "test-udp",
                    paired = true,
                    stun_server = ?stun_server.as_deref(),
                    upnp,
                    try_port_prediction,
                    udp_only,
                    nat_udp_preferred_port,
                    "resolved UDP optimization settings",
                );
                bore_cli::udp_diagnostic::run_peer_test(
                    &to,
                    &id,
                    secret.as_deref(),
                    insecure,
                    stun_server.as_deref(),
                    bore_cli::holepunch::GatherOptions {
                        port_map: upnp,
                        port_prediction: try_port_prediction,
                        manual_candidates: udp_candidate.clone(),
                        no_stun: udp_no_stun,
                        ..Default::default()
                    },
                    nat_udp_preferred_port,
                    UdpTestOptions {
                        bandwidth: test_bandwidth,
                        transfer_quota,
                        udp_only,
                    },
                )
                .await?;
            } else {
                if test_bandwidth {
                    Args::command()
                        .error(
                            ErrorKind::ArgumentConflict,
                            "--test-bandwidth requires --tcp-secret-id so two peers can be paired",
                        )
                        .exit();
                }
                // Manual-candidate flags apply to PAIRED candidate exchange;
                // the standalone diagnostic probes NAT behaviour and has no
                // peer to advertise to — warn, never silently ignore (I-2).
                if !udp_candidate.is_empty() || udp_no_stun {
                    warn!(
                        manual_candidates = udp_candidate.len(),
                        udp_no_stun,
                        "--udp-candidate/--udp-no-stun apply to the PAIRED diagnostic \
                         (--tcp-secret-id) and live tunnels; the standalone NAT probe \
                         ignores them"
                    );
                }
                info!(
                    mode = "test-udp",
                    paired = false,
                    stun_server = ?stun_server.as_deref(),
                    upnp,
                    try_port_prediction,
                    udp_only,
                    nat_udp_preferred_port,
                    "resolved UDP optimization settings",
                );
                let bore_target = to.map(|t| {
                    let ep = bore_cli::transport::Endpoint::parse(&t);
                    (ep.host, ep.port)
                });
                bore_cli::holepunch::diagnose(
                    bore_target,
                    stun_server.as_deref(),
                    nat_udp_preferred_port,
                )
                .await?;
            }
        }

        Command::Firewall { command } => {
            if !bore_cli::firewall::cli::run(command).await? {
                std::process::exit(1);
            }
        }

        #[cfg(feature = "ssh-gateway")]
        Command::HashPassword => {
            let mut line = String::new();
            std::io::stdin().read_line(&mut line)?;
            let password = line.trim_end_matches(['\n', '\r']);
            let hash = sshgw_auth::hash_password(password)?;
            println!("{hash}");
            eprintln!("add to the passwords file as: <label>:{hash}");
        }
    }

    Ok(())
}

fn parse_ssh_jump_alias(value: &str) -> std::result::Result<String, String> {
    bore_cli::ssh_jump::validate_alias(value).map_err(|err| err.to_string())
}

fn ssh_jump_server_config_error(
    domain_configured: bool,
    ssh_gateway_available: bool,
    ssh_gateway_enabled: bool,
) -> Option<&'static str> {
    if !domain_configured {
        None
    } else if !ssh_gateway_available {
        Some("--ssh-jump-base-domain requires a server built with the ssh-gateway feature")
    } else if !ssh_gateway_enabled {
        Some("--ssh-jump-base-domain requires --ssh-gateway")
    } else {
        None
    }
}

/// Truncate an operator note to [`MAX_NOTES_LEN`] characters (on a char boundary)
/// so it always fits the control-channel frame.
fn clamp_notes(notes: Option<String>) -> Option<String> {
    notes.map(|mut n| {
        if n.chars().count() > MAX_NOTES_LEN {
            n = n.chars().take(MAX_NOTES_LEN).collect();
        }
        n
    })
}

/// The port a reconnecting public tunnel asks to get back: the one it held
/// last, only when the operator asked for "any port" (`--port 0`) and a
/// previous attempt actually got one. A fixed `--port` already says which.
fn sticky_preferred_port(requested: u16, last_held: u16) -> Option<u16> {
    (requested == 0 && last_held != 0).then_some(last_held)
}

/// Run a connected client until its connection ends.
async fn serve_client(client: Client) -> Result<()> {
    client.listen().await
}

/// Run a connected proxy until its connection ends.
async fn serve_proxy(proxy: Proxy) -> Result<()> {
    proxy.listen().await
}

/// Parse a vhost forward target `host:port`. A leading ":" (e.g. ":8080") means
/// `localhost`. The host may be an IP literal or a hostname (resolved at connect
/// time), matching the local/proxy/transfer subcommands.
/// Resolve the CLI HTTPS policy, honoring the deprecated `--force-https` alias
/// (which forces `redirect`). Pure so it is unit-testable without logging.
fn resolve_cli_https_policy(https: Option<HttpsPolicy>, force_https: bool) -> Option<HttpsPolicy> {
    if force_https {
        Some(HttpsPolicy::Redirect)
    } else {
        https
    }
}

/// Derive the legacy `(https, force_https)` bool wire fields from a resolved
/// policy, for backward compatibility with an old server that ignores
/// `https_policy`. A new server prefers `https_policy` when present.
fn legacy_https_bools(policy: Option<HttpsPolicy>) -> (bool, bool) {
    match policy {
        Some(HttpsPolicy::On) => (true, false),
        Some(HttpsPolicy::Redirect) => (true, true),
        Some(HttpsPolicy::Off) | None => (false, false),
    }
}

fn parse_vhost_target(target: &str) -> Result<(String, u16)> {
    let normalized = match target.strip_prefix(':') {
        Some(port) => format!("localhost:{port}"),
        None => target.to_string(),
    };
    // Prefer a full socket address (handles IPv4 and bracketed IPv6 literals).
    if let Ok(addr) = normalized.parse::<SocketAddr>() {
        return Ok((addr.ip().to_string(), addr.port()));
    }
    // Otherwise accept host:port where host is a name resolved at connect time.
    let (host, port) = normalized
        .rsplit_once(':')
        .with_context(|| format!("invalid vhost target '{target}'; expected host:port"))?;
    if host.is_empty() {
        anyhow::bail!("invalid vhost target '{target}'; expected host:port");
    }
    let port: u16 = port
        .parse()
        .with_context(|| format!("invalid port in vhost target '{target}'; expected host:port"))?;
    Ok((host.to_string(), port))
}

/// Resolve `bore local`'s positional PORT argument. Accepts either a bare port
/// (host comes from `--local-host`, default `localhost` — the historical
/// syntax) or a `HOST:PORT`/`:PORT`/`[ipv6]:PORT` target using the same
/// `parse_vhost_target` grammar as `bore vhost`, to reach a non-localhost
/// service without `--local-host` (e.g. `bore local 10.10.16.138:5000`).
fn resolve_local_target(target: &str, local_host_flag: Option<&str>) -> Result<(String, u16)> {
    if let Ok(port) = target.parse::<u16>() {
        return Ok((local_host_flag.unwrap_or("localhost").to_string(), port));
    }
    let (host, port) = parse_vhost_target(target)
        .with_context(|| format!("invalid PORT '{target}'; expected a port number or host:port"))?;
    match local_host_flag {
        Some(explicit) if explicit != host => anyhow::bail!(
            "conflicting host: PORT '{target}' specifies host '{host}' but \
             --local-host is '{explicit}'; specify the host in only one place"
        ),
        _ => Ok((host, port)),
    }
}

fn parse_proxy_addr(value: &str) -> Result<SocketAddr> {
    let normalized = match value.strip_prefix(':') {
        Some(port) => format!("0.0.0.0:{port}"),
        None => value.to_string(),
    };
    normalized
        .parse()
        .with_context(|| format!("invalid --local-proxy-port: {value}"))
}

fn parse_transfer_quota(value: &str) -> Result<u64> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        anyhow::bail!("--test-transfer-quota cannot be empty");
    }
    let split_at = trimmed
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(trimmed.len());
    let (number, suffix) = trimmed.split_at(split_at);
    let bytes: u64 = number
        .parse()
        .with_context(|| format!("invalid --test-transfer-quota: {value}"))?;
    let multiplier = match suffix.trim().to_ascii_lowercase().as_str() {
        "" | "b" => 1,
        "k" | "kb" => 1_000,
        "m" | "mb" => 1_000_000,
        "g" | "gb" => 1_000_000_000,
        "ki" | "kib" => 1024,
        "mi" | "mib" => 1024 * 1024,
        "gi" | "gib" => 1024 * 1024 * 1024,
        other => anyhow::bail!("unsupported --test-transfer-quota suffix: {other}"),
    };
    bytes
        .checked_mul(multiplier)
        .context("--test-transfer-quota is too large")
}

/// Report the direct-path profile a budget produced, and any shortfall.
///
/// A budget that cannot be honoured exactly is still honoured — never widened
/// behind the operator's back — but it is always said out loud, with the number
/// and the flag that changes it.
fn report_udp_budget(budget: u64, max_carriers: u32, plan: &UdpBudgetPlan) {
    let mib = |b: u64| b / (1024 * 1024);
    info!(
        budget_mib = mib(budget),
        slots = plan.direct_slots,
        connection_window_mib = mib(plan.tuning.connection_receive_window as u64),
        stream_window_mib = mib(plan.tuning.stream_receive_window as u64),
        "direct UDP memory budget applied"
    );
    match plan.shortfall {
        Some(UdpBudgetShortfall::BelowCarrierCount {
            max_carriers: carriers,
            slots,
        }) => warn!(
            budget_mib = mib(budget),
            max_carriers = carriers,
            slots,
            "--udp-memory-budget cannot hold every carrier at the smallest usable window: a --udp --carriers {carriers} tunnel will get {slots} direct carriers and relay the rest; raise the budget to {} MiB to hold them all",
            mib(carriers as u64 * plan.tuning.connection_receive_window as u64)
        ),
        Some(UdpBudgetShortfall::BelowOneConnection { per_connection }) => warn!(
            budget_mib = mib(budget),
            per_connection_mib = mib(per_connection),
            "--udp-memory-budget is smaller than one direct connection's smallest usable window; one connection is still admitted and may exceed the budget"
        ),
        None => {}
    }
    // Separate from the shortfall above ON PURPOSE: that one is about how many
    // carriers FIT, this one is about how fast ONE stream can go. An operator
    // told "32 of 1024 carriers" has not been told that a single direct stream
    // is now capped at stream_window/RTT, and that is the consequence that
    // shows up as "the direct path is slower than the relay" (measured:
    // 376.79 Mbit/s direct against 657.25 relay at 19.13 ms RTT on a 1 MiB
    // stream window, with quinn reporting `loss 0 pkts` and a cwnd ten times
    // the window — flow control, not the network).
    //
    // The remedy ORDER is deliberate and the budget figure is deliberately not
    // presented as the recommendation: at --max-carriers 1024 it computes to
    // 262144 MiB (256 GiB), and an advisory that opens with an absurd number
    // teaches the operator to stop reading it. The carrier cap is the half of
    // the inequality that is usually wrong, exactly as the existing shortfall
    // warning already notes for the same reason.
    //
    // The condition is "below the tested default", NOT "on the floor": with
    // the shipped --max-carriers 16 a 512 MiB budget yields a 2 MiB stream
    // window, which is off the floor and still an eighth of the default. The
    // floor is only the sharpest case, and it changes the CAUSE sentence
    // rather than whether the operator needs telling.
    if plan.tuning.stream_receive_window < DIRECT_QUIC_STREAM_RECEIVE_WINDOW {
        let cause = if plan.window_at_floor {
            "--udp-memory-budget divided by --max-carriers is below the smallest usable window, so the FLOOR chose the windows and not the budget"
        } else {
            "--udp-memory-budget divided by --max-carriers is below the tested default window"
        };
        warn!(
            budget_mib = mib(budget),
            max_carriers,
            stream_window_mib = mib(plan.tuning.stream_receive_window as u64),
            default_stream_window_mib = mib(DIRECT_QUIC_STREAM_RECEIVE_WINDOW as u64),
            window_at_floor = plan.window_at_floor,
            "{cause}: ONE direct stream is limited to about {} MB/s at 20 ms RTT and {} MB/s at 100 ms (window/RTT), against {} and {} MB/s on the {} MiB default. Concurrent streams each get their own window, so this bounds a single large transfer, not the tunnel's aggregate. Lower --max-carriers to the carrier count tunnels actually use — the windows come from the CEILING, not from what tunnels open; the same windows through the budget would need {} MiB, which is the other side of the same inequality; or drop --udp-memory-budget and set the three --udp-*-window flags directly",
            stream_bandwidth_mb_s(plan.tuning.stream_receive_window, 20),
            stream_bandwidth_mb_s(plan.tuning.stream_receive_window, 100),
            stream_bandwidth_mb_s(DIRECT_QUIC_STREAM_RECEIVE_WINDOW, 20),
            stream_bandwidth_mb_s(DIRECT_QUIC_STREAM_RECEIVE_WINDOW, 100),
            mib(DIRECT_QUIC_STREAM_RECEIVE_WINDOW as u64),
            mib(max_carriers.max(1) as u64 * DIRECT_QUIC_CONNECTION_RECEIVE_WINDOW as u64)
        );
    }
}

/// Throughput ceiling of ONE flow limited by a receive window, in MB/s.
///
/// The window/RTT bound is the same arithmetic P-13 applies to socket buffers,
/// one layer up: a congestion-controlled flow cannot have more than one window
/// in flight, so it cannot exceed `window / RTT` however much capacity the path
/// has. Pure, so the advisory's numbers are unit-tested rather than trusted.
fn stream_bandwidth_mb_s(window_bytes: u32, rtt_ms: u64) -> u64 {
    if rtt_ms == 0 {
        return 0;
    }
    (window_bytes as u64 * 1000) / (rtt_ms * 1024 * 1024)
}

/// What to tell the operator about the direct path's memory shape, if
/// anything. Pure so the decision can be tested without a host of a given size.
///
/// The per-connection QUIC receive window is a ceiling, not a reservation, so a
/// healthy server never approaches these figures — but F-13 measured one client
/// with slow readers reaching 536.8 MiB on a 903 MiB host, timing out unrelated
/// requests. Without a budget there is no aggregate bound at all, so the number
/// worth stating is what a SINGLE tunnel at full carriers can ask for.
///
/// The quarter-of-RAM threshold is a judgement, not a measurement: it is low
/// enough to catch both hosts the campaign covered (a 903 MiB staging box, and
/// the announced 2 GiB VPS whose single-tunnel worst case is 1 GiB) and high
/// enough to stay quiet on a well-provisioned server.
fn direct_memory_advice(
    udp: bool,
    tuning: &UdpDirectTuning,
    max_carriers: u32,
    budget: Option<u64>,
    host_total: Option<u64>,
) -> Option<String> {
    if !udp {
        return None;
    }
    let total = host_total?;
    let mib = |b: u64| b / (1024 * 1024);
    match budget {
        Some(budget) if budget > total / 2 => Some(format!(
            "--udp-memory-budget is {} MiB, more than half of this host's {} MiB; \
             the direct path can commit that much before falling back to the relay",
            mib(budget),
            mib(total)
        )),
        Some(_) => None,
        None => {
            let worst = tuning.worst_case_per_tunnel(max_carriers);
            (worst > total / 4).then(|| {
                format!(
                    "the direct UDP path has no aggregate memory bound: ONE --udp tunnel at \
                 {max_carriers} carriers can ask this server to buffer {} MiB of {} MiB total, \
                 and several tunnels are unbounded. Set --udp-memory-budget <SIZE> to bound it \
                 (refused connections fall back to the warm TCP relay)",
                    mib(worst),
                    mib(total)
                )
            })
        }
    }
}

/// Emit [`direct_memory_advice`] against the real host.
fn warn_direct_memory_shape(
    udp: bool,
    tuning: &UdpDirectTuning,
    max_carriers: u32,
    budget: Option<u64>,
) {
    if let Some(advice) = direct_memory_advice(
        udp,
        tuning,
        max_carriers,
        budget,
        bore_cli::shared::host_total_memory(),
    ) {
        warn!("{advice}");
    }
}

fn parse_udp_tuning(
    stream_receive_window: &str,
    connection_receive_window: &str,
    send_window: &str,
    udp_socket_recv_buffer: &str,
    udp_socket_send_buffer: &str,
    max_direct_streams: u32,
) -> Result<UdpDirectTuning> {
    Ok(UdpDirectTuning {
        stream_receive_window: parse_transfer_quota(stream_receive_window)?
            .try_into()
            .context("--udp-stream-receive-window is too large")?,
        connection_receive_window: parse_transfer_quota(connection_receive_window)?
            .try_into()
            .context("--udp-connection-receive-window is too large")?,
        send_window: parse_transfer_quota(send_window)?,
        udp_socket_recv_buffer: parse_transfer_quota(udp_socket_recv_buffer)?
            .try_into()
            .context("--udp-socket-recv-buffer is too large")?,
        udp_socket_send_buffer: parse_transfer_quota(udp_socket_send_buffer)?
            .try_into()
            .context("--udp-socket-send-buffer is too large")?,
        max_direct_streams,
    })
}

/// Best-effort: turn on ANSI/VT escape-sequence processing for stderr on
/// Windows. The legacy Windows console (conhost, incl. the default
/// PowerShell/cmd host) does NOT interpret `\x1b[...m` sequences unless
/// `ENABLE_VIRTUAL_TERMINAL_PROCESSING` is explicitly set on the console
/// mode — unlike Linux/macOS terminals, which always understand ANSI. Without
/// this, `stderr().is_terminal()` is still true, so tracing_subscriber's
/// `with_ansi` emits raw escape codes that print as literal `←[2m...` noise
/// instead of colors. Returns false (forcing ansi off) if the mode can't be
/// queried/set, e.g. output is redirected to a file/pipe or an old console.
#[cfg(windows)]
fn enable_windows_ansi() -> bool {
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::System::Console::{
        GetConsoleMode, GetStdHandle, SetConsoleMode, ENABLE_VIRTUAL_TERMINAL_PROCESSING,
        STD_ERROR_HANDLE,
    };
    unsafe {
        let handle = GetStdHandle(STD_ERROR_HANDLE);
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            return false;
        }
        let mut mode: u32 = 0;
        if GetConsoleMode(handle, &mut mode) == 0 {
            return false;
        }
        if mode & ENABLE_VIRTUAL_TERMINAL_PROCESSING != 0 {
            return true;
        }
        SetConsoleMode(handle, mode | ENABLE_VIRTUAL_TERMINAL_PROCESSING) != 0
    }
}

/// Initialize logging: `RUST_LOG` wins if set; otherwise default to `info`, or
/// `debug`/`trace` with `-v`/`-vv`. Logs go to stderr (keeping stdout clean), and
/// ANSI colors are enabled only on a terminal so redirected/Docker/journald logs
/// stay plain.
fn init_logging(verbose: u8) {
    use std::io::IsTerminal;
    use tracing_subscriber::EnvFilter;
    let filter = if std::env::var_os("RUST_LOG").is_some() {
        EnvFilter::from_default_env()
    } else {
        let level = match verbose {
            0 => "info",
            1 => "debug",
            _ => "trace",
        };
        EnvFilter::new(format!("bore_cli={level},bore={level}"))
    };
    let is_terminal = std::io::stderr().is_terminal();
    #[cfg(windows)]
    let ansi = is_terminal && enable_windows_ansi();
    #[cfg(not(windows))]
    let ansi = is_terminal;
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .with_ansi(ansi)
        .init();
}

fn main() -> Result<()> {
    // Before any other thread exists: the allocator's option store is not
    // thread safe.
    #[cfg(feature = "mimalloc")]
    bore_alloc::configure();
    // Windows' default main-thread stack is 1 MiB, versus ~8 MiB on Linux/macOS.
    // `run` drives the entire application (via #[tokio::main]'s block_on) on
    // whichever thread calls it; some paths (found via the windows-vpn-build CI
    // job: `bore transfer sender --stdin`) hold enough state across a deep async
    // call chain to overflow 1 MiB but not 8 MiB, crashing with
    // STATUS_STACK_OVERFLOW on Windows only. Running on an explicitly-sized
    // thread is a no-op on Linux/macOS (already ~8 MiB) and fixes Windows
    // without needing to hunt down and shrink the exact stack-heavy call chain.
    std::thread::Builder::new()
        .stack_size(8 * 1024 * 1024)
        .spawn(|| -> Result<()> {
            let args = Args::parse();
            init_logging(args.verbose);
            run(args.command)
        })
        .context("failed to spawn main worker thread")?
        .join()
        .map_err(|panic| anyhow::anyhow!("main worker thread panicked: {panic:?}"))?
}

#[cfg(test)]
mod tests {
    /// F-SIG: SIGHUP is handled unless `nohup` (or a parent) had it ignored.
    #[test]
    fn sighup_ignored_reads_the_sigign_mask() {
        use super::sighup_ignored;
        // `nohup`: bit 0 (signal 1) set, alongside others.
        assert!(sighup_ignored("Name:\tbore\nSigIgn:\t0000000000001001\n"));
        assert!(sighup_ignored("SigIgn:\t0000000000000001\n"));
        // A plain shell child: SIGHUP keeps its default action.
        assert!(!sighup_ignored(
            "SigBlk:\t0000000000000001\nSigIgn:\t0000000000001000\n"
        ));
        assert!(!sighup_ignored("SigIgn:\t0000000000000000\n"));
        // No mask to read: not reported as ignored (the caller decides).
        assert!(!sighup_ignored("Name:\tbore\n"));
        assert!(!sighup_ignored("SigIgn:\tnot-hex\n"));
    }

    /// The advisory quotes MB/s, so the arithmetic behind those numbers is
    /// pinned rather than trusted. `window / RTT` is the same bound P-13
    /// applies to socket buffers: one window in flight, one RTT to get it
    /// acknowledged.
    #[test]
    fn a_receive_window_bounds_one_flow_at_window_over_rtt() {
        // The staging floor: 1 MiB at 20 ms is ~50 MB/s, which is why a single
        // direct stream there measured 376.79 Mbit/s (47 MB/s).
        assert_eq!(super::stream_bandwidth_mb_s(1024 * 1024, 20), 50);
        // ... and the same window across an intercontinental leg is a tenth of
        // that, which is the number that makes the advisory worth printing.
        assert_eq!(super::stream_bandwidth_mb_s(1024 * 1024, 100), 10);
        // The shipped default at the same RTT is 16x better, by construction.
        assert_eq!(super::stream_bandwidth_mb_s(16 * 1024 * 1024, 100), 160);
        // A zero RTT is not a division by zero.
        assert_eq!(super::stream_bandwidth_mb_s(1024 * 1024, 0), 0);
    }

    /// Plan 005, D7: only a `--port 0` tunnel that already held a port asks
    /// for it back; a fixed `--port` already names its port.
    #[test]
    fn sticky_preferred_port_table() {
        assert_eq!(super::sticky_preferred_port(0, 0), None, "first attempt");
        assert_eq!(super::sticky_preferred_port(0, 41_234), Some(41_234));
        assert_eq!(
            super::sticky_preferred_port(5000, 41_234),
            None,
            "fixed port"
        );
        assert_eq!(super::sticky_preferred_port(5000, 0), None);
    }
    use super::*;
    use bore_cli::shared::HttpsPolicy;

    use lazy_static::lazy_static;
    use std::sync::Mutex;

    lazy_static! {
        static ref ENV_GUARD: Mutex<()> = Mutex::new(());
    }

    const MIB: u64 = 1024 * 1024;

    /// Production builds and parses the CLI on `main`'s explicitly sized
    /// 8 MiB thread; the test harness runs each test on a 2 MiB thread. The
    /// derive-generated builders are stack-heavy in a debug build, and
    /// clap_derive 4.6.8 pushed building the command tree past 2 MiB. Tests
    /// touch the CLI on a thread sized like production instead of the
    /// harness default.
    const CLI_STACK: usize = 8 * 1024 * 1024;

    fn on_cli_stack<R: Send>(build: impl FnOnce() -> R + Send) -> R {
        std::thread::scope(|scope| {
            std::thread::Builder::new()
                .stack_size(CLI_STACK)
                .spawn_scoped(scope, build)
                .expect("spawn CLI thread")
                .join()
                .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
        })
    }

    fn try_parse_args<I, T>(argv: I) -> std::result::Result<Args, clap::Error>
    where
        I: IntoIterator<Item = T> + Send,
        T: Into<std::ffi::OsString> + Clone,
    {
        on_cli_stack(|| Args::try_parse_from(argv))
    }

    fn parse_args<I, T>(argv: I) -> Args
    where
        I: IntoIterator<Item = T> + Send,
        T: Into<std::ffi::OsString> + Clone,
    {
        try_parse_args(argv).unwrap_or_else(|error| error.exit())
    }

    /// The two hosts the campaign actually covered must both be warned, and a
    /// well-provisioned host must stay quiet — otherwise the warning is either
    /// useless or noise.
    #[test]
    fn direct_memory_advice_warns_the_hosts_that_cannot_hold_the_worst_case() {
        let t = UdpDirectTuning::default();

        // Staging: 903 MiB, one 4-carrier tunnel can ask for 1 GiB.
        let staging = direct_memory_advice(true, &t, 4, None, Some(903 * MIB));
        assert!(staging.is_some(), "the host F-13 degraded must be warned");
        let staging = staging.unwrap();
        assert!(staging.contains("1024 MiB"), "{staging}");
        assert!(staging.contains("--udp-memory-budget"), "{staging}");

        // The announced 2 GiB VPS: same 1 GiB worst case, still over a quarter.
        assert!(direct_memory_advice(true, &t, 4, None, Some(2048 * MIB)).is_some());

        // A well-provisioned host: quiet.
        assert_eq!(
            direct_memory_advice(true, &t, 4, None, Some(16384 * MIB)),
            None
        );
    }

    /// `--udp` off means the direct path does not exist; an unknown host size
    /// means no basis to judge. Neither may produce a warning.
    #[test]
    fn direct_memory_advice_is_silent_without_udp_or_a_known_host_size() {
        let t = UdpDirectTuning::default();
        assert_eq!(
            direct_memory_advice(false, &t, 4, None, Some(512 * MIB)),
            None
        );
        assert_eq!(direct_memory_advice(true, &t, 4, None, None), None);
    }

    /// A budget bounds the worst case, so the no-bound warning must stop — but
    /// a budget larger than half the host is itself worth saying.
    #[test]
    fn direct_memory_advice_switches_to_judging_the_budget() {
        let t = UdpDirectTuning::default();
        assert_eq!(
            direct_memory_advice(true, &t, 4, Some(256 * MIB), Some(903 * MIB)),
            None,
            "a budget the host can hold needs no warning"
        );
        let big = direct_memory_advice(true, &t, 4, Some(800 * MIB), Some(903 * MIB));
        assert!(big.is_some());
        assert!(big.unwrap().contains("more than half"));
    }

    #[test]
    fn server_udp_memory_budget_flag_derives_windows_and_slots() {
        let _guard = ENV_GUARD.lock().unwrap();
        let args = parse_args(["bore", "server", "--udp-memory-budget", "512MiB"]);
        let Command::Server {
            udp_memory_budget,
            max_carriers,
            ..
        } = args.command
        else {
            panic!("expected server command");
        };
        let budget = parse_transfer_quota(&udp_memory_budget.expect("flag parsed")).unwrap();
        assert_eq!(budget, 512 * MIB);
        // The window is budget / max_carriers, so one tunnel at the maximum
        // carrier count the server allows fits inside the budget. With the
        // default `--max-carriers` that is a small window and many slots;
        // an operator wanting bigger windows lowers --max-carriers or raises
        // the budget.
        let plan = UdpDirectTuning::from_memory_budget(budget, max_carriers as u32);
        assert_eq!(
            plan.tuning.connection_receive_window as u64,
            512 * MIB / max_carriers as u64
        );
        assert_eq!(plan.direct_slots, max_carriers as usize);
        assert_eq!(
            plan.tuning.connection_receive_window / bore_cli::shared::DIRECT_WINDOW_RATIO,
            plan.tuning.stream_receive_window
        );

        // A lower carrier cap spends the same budget on bigger windows.
        let plan4 = UdpDirectTuning::from_memory_budget(budget, 4);
        assert_eq!(plan4.tuning.connection_receive_window as u64, 128 * MIB);
        assert_eq!(plan4.direct_slots, 4);
    }

    /// `parse_transfer_quota` is the parser behind SEVEN flags -- the five
    /// QUIC window/buffer sizes, `--udp-memory-budget` and
    /// `--test-transfer-quota` -- and it had no test at all. A misparse here
    /// does not fail: it silently reconfigures every direct-path window, which
    /// is the single most expensive kind of quiet wrong answer this binary can
    /// give.
    ///
    /// The load-bearing assertion is the SI/binary split: `k`/`m`/`g` are
    /// powers of ten and `ki`/`mi`/`gi` are powers of two. That is a
    /// convention, not a fact, so it is pinned -- "fixing" `m` to 1048576
    /// would move every shipped default by 4.9 % without changing a single
    /// documented number.
    #[test]
    fn transfer_quota_suffixes_are_si_or_binary_exactly_as_documented() {
        let ok = |v: &str| parse_transfer_quota(v).expect(v);
        assert_eq!(ok("1"), 1, "no suffix is bytes");
        assert_eq!(ok("1B"), 1);
        // SI: powers of ten.
        assert_eq!(ok("1k"), 1_000);
        assert_eq!(ok("1kb"), 1_000);
        assert_eq!(ok("2MB"), 2_000_000);
        assert_eq!(ok("3g"), 3_000_000_000);
        // Binary: powers of two. NEVER the same as the SI pair above.
        assert_eq!(ok("1ki"), 1024);
        assert_eq!(ok("1KiB"), 1024);
        assert_eq!(ok("16MiB"), 16 * 1024 * 1024);
        assert_eq!(ok("1GiB"), 1024 * 1024 * 1024);
        assert_ne!(ok("1m"), ok("1mi"), "SI and binary must not collapse");
        // Case and surrounding whitespace are not part of the value.
        assert_eq!(ok(" 256 MiB "), 256 * 1024 * 1024);
        assert_eq!(ok("256mib"), ok("256MIB"));

        // Every rejection is an ERROR, never a silent default: a value the
        // parser cannot read must stop the process, because the alternative is
        // a server running windows the operator never chose.
        for bad in ["", "   ", "MiB", "-1", "1tb", "1 mb extra", "1.5MiB"] {
            assert!(
                parse_transfer_quota(bad).is_err(),
                "{bad:?} must be rejected, not silently reinterpreted"
            );
        }
        // Overflow is caught rather than wrapped -- a wrap would produce a
        // small window from an absurd request, the opposite of the intent.
        assert!(parse_transfer_quota("99999999999999999999GiB").is_err());
        assert!(parse_transfer_quota(&format!("{}GiB", u64::MAX)).is_err());
    }

    /// The budget and the hand-set windows are mutually exclusive: honouring
    /// both would mean silently discarding one, and the operator would have no
    /// way to tell which.
    #[test]
    fn server_udp_memory_budget_conflicts_with_explicit_windows() {
        let _guard = ENV_GUARD.lock().unwrap();
        for flag in [
            "--udp-connection-receive-window",
            "--udp-stream-receive-window",
            "--udp-send-window",
        ] {
            let err = try_parse_args([
                "bore",
                "server",
                "--udp-memory-budget",
                "512MiB",
                flag,
                "64MiB",
            ])
            .expect_err("must be rejected");
            assert_eq!(err.kind(), ErrorKind::ArgumentConflict, "{flag}");
        }
        // And the defaults are not "explicit", so the budget alone is fine.
        assert!(try_parse_args(["bore", "server", "--udp-memory-budget", "512MiB"]).is_ok());
    }

    #[test]
    fn server_udp_tuning_defaults_match_current_values() {
        let _guard = ENV_GUARD.lock().unwrap();
        let args = parse_args(["bore", "server"]);
        let Command::Server {
            udp_stream_receive_window,
            udp_connection_receive_window,
            udp_send_window,
            udp_socket_recv_buffer,
            udp_socket_send_buffer,
            udp_max_streams,
            ..
        } = args.command
        else {
            panic!("expected server command");
        };
        let tuning = parse_udp_tuning(
            &udp_stream_receive_window,
            &udp_connection_receive_window,
            &udp_send_window,
            &udp_socket_recv_buffer,
            &udp_socket_send_buffer,
            udp_max_streams,
        )
        .unwrap();
        assert_eq!(tuning, UdpDirectTuning::default());
    }

    #[test]
    fn server_udp_tuning_flags_override_defaults() {
        let _guard = ENV_GUARD.lock().unwrap();
        let args = parse_args([
            "bore",
            "server",
            "--udp-stream-receive-window",
            "32MiB",
            "--udp-connection-receive-window",
            "96MiB",
            "--udp-send-window",
            "128MiB",
            "--udp-socket-recv-buffer",
            "8MiB",
            "--udp-socket-send-buffer",
            "12MiB",
            "--udp-max-streams",
            "512",
        ]);
        let Command::Server {
            udp_stream_receive_window,
            udp_connection_receive_window,
            udp_send_window,
            udp_socket_recv_buffer,
            udp_socket_send_buffer,
            udp_max_streams,
            ..
        } = args.command
        else {
            panic!("expected server command");
        };
        let tuning = parse_udp_tuning(
            &udp_stream_receive_window,
            &udp_connection_receive_window,
            &udp_send_window,
            &udp_socket_recv_buffer,
            &udp_socket_send_buffer,
            udp_max_streams,
        )
        .unwrap();
        assert_eq!(
            tuning,
            UdpDirectTuning {
                stream_receive_window: 32 * 1024 * 1024,
                connection_receive_window: 96 * 1024 * 1024,
                send_window: 128 * 1024 * 1024,
                udp_socket_recv_buffer: 8 * 1024 * 1024,
                udp_socket_send_buffer: 12 * 1024 * 1024,
                max_direct_streams: 512,
            }
        );
    }

    #[test]
    fn vhost_backend_tls_flags_parse() {
        let _guard = ENV_GUARD.lock().unwrap();
        let args = parse_args([
            "bore",
            "vhost",
            "localhost:3005",
            "--subdomain",
            "app",
            "--id",
            "c1",
            "--backend-tls",
            "--backend-tls-sni",
            "app.internal",
        ]);
        let Command::Vhost {
            backend_tls,
            backend_tls_sni,
            ..
        } = args.command
        else {
            panic!("expected vhost command");
        };
        assert!(backend_tls);
        assert_eq!(backend_tls_sni.as_deref(), Some("app.internal"));
    }

    #[test]
    fn vhost_backend_tls_defaults_off() {
        let _guard = ENV_GUARD.lock().unwrap();
        let args = parse_args([
            "bore",
            "vhost",
            "localhost:3000",
            "--subdomain",
            "app",
            "--id",
            "c1",
        ]);
        let Command::Vhost {
            backend_tls,
            backend_tls_sni,
            ..
        } = args.command
        else {
            panic!("expected vhost command");
        };
        assert!(!backend_tls);
        assert!(backend_tls_sni.is_none());
    }

    #[test]
    fn server_udp_tuning_env_overrides_defaults() {
        let _guard = ENV_GUARD.lock().unwrap();
        let saved = [
            (
                "BORE_UDP_STREAM_RECEIVE_WINDOW",
                std::env::var_os("BORE_UDP_STREAM_RECEIVE_WINDOW"),
            ),
            (
                "BORE_UDP_CONNECTION_RECEIVE_WINDOW",
                std::env::var_os("BORE_UDP_CONNECTION_RECEIVE_WINDOW"),
            ),
            (
                "BORE_UDP_SEND_WINDOW",
                std::env::var_os("BORE_UDP_SEND_WINDOW"),
            ),
            (
                "BORE_UDP_SOCKET_RECV_BUFFER",
                std::env::var_os("BORE_UDP_SOCKET_RECV_BUFFER"),
            ),
            (
                "BORE_UDP_SOCKET_SEND_BUFFER",
                std::env::var_os("BORE_UDP_SOCKET_SEND_BUFFER"),
            ),
            (
                "BORE_UDP_MAX_STREAMS",
                std::env::var_os("BORE_UDP_MAX_STREAMS"),
            ),
        ];

        std::env::set_var("BORE_UDP_STREAM_RECEIVE_WINDOW", "48MiB");
        std::env::set_var("BORE_UDP_CONNECTION_RECEIVE_WINDOW", "112MiB");
        std::env::set_var("BORE_UDP_SEND_WINDOW", "80MiB");
        std::env::set_var("BORE_UDP_SOCKET_RECV_BUFFER", "24MiB");
        std::env::set_var("BORE_UDP_SOCKET_SEND_BUFFER", "20MiB");
        std::env::set_var("BORE_UDP_MAX_STREAMS", "2048");

        let args = parse_args(["bore", "server"]);
        let Command::Server {
            udp_stream_receive_window,
            udp_connection_receive_window,
            udp_send_window,
            udp_socket_recv_buffer,
            udp_socket_send_buffer,
            udp_max_streams,
            ..
        } = args.command
        else {
            panic!("expected server command");
        };
        let tuning = parse_udp_tuning(
            &udp_stream_receive_window,
            &udp_connection_receive_window,
            &udp_send_window,
            &udp_socket_recv_buffer,
            &udp_socket_send_buffer,
            udp_max_streams,
        )
        .unwrap();
        assert_eq!(
            tuning,
            UdpDirectTuning {
                stream_receive_window: 48 * 1024 * 1024,
                connection_receive_window: 112 * 1024 * 1024,
                send_window: 80 * 1024 * 1024,
                udp_socket_recv_buffer: 24 * 1024 * 1024,
                udp_socket_send_buffer: 20 * 1024 * 1024,
                max_direct_streams: 2048,
            }
        );

        for (key, value) in saved {
            match value {
                Some(value) => std::env::set_var(key, value),
                None => std::env::remove_var(key),
            }
        }
    }

    #[test]
    fn test_udp_accepts_udp_only_flag() {
        let _guard = ENV_GUARD.lock().unwrap();
        let saved = std::env::var_os("BORE_SERVER");
        std::env::remove_var("BORE_SERVER");

        let args = parse_args(["bore", "test-udp", "--udp-only"]);
        let Command::TestUdp { to, udp_only, .. } = args.command else {
            panic!("expected test-udp command");
        };
        assert_eq!(to.as_deref(), Some(DEFAULT_SERVER));
        assert!(udp_only);

        match saved {
            Some(value) => std::env::set_var("BORE_SERVER", value),
            None => std::env::remove_var("BORE_SERVER"),
        }
    }

    /// The shipped default must be changeable in ONE line.
    ///
    /// Nine subcommands take their `--to` default from `DEFAULT_SERVER`, and the
    /// cost of a tenth spelling the address inline is not a compile error:
    /// it is a binary where the nine point one way and the tenth points
    /// another, which nobody notices until a tunnel lands on the wrong host.
    /// So the invariant is checked mechanically against the source itself —
    /// the address may appear exactly once in this file, in the constant.
    ///
    /// `include_str!` reads the file at COMPILE time, so this costs nothing at
    /// runtime and cannot be fooled by the working directory a test runs from.
    #[test]
    fn default_server_address_is_not_duplicated() {
        let source = include_str!("main.rs");
        let occurrences = source.matches(DEFAULT_SERVER).count();
        assert_eq!(
            occurrences, 1,
            "the default server address appears {occurrences} times in src/main.rs; \
             it must appear exactly once, in DEFAULT_SERVER, so that changing where \
             the shipped binary points stays a one-line edit"
        );
    }

    #[test]
    fn local_uses_default_server_when_to_omitted() {
        let _guard = ENV_GUARD.lock().unwrap();
        let saved = std::env::var_os("BORE_SERVER");
        std::env::remove_var("BORE_SERVER");

        let args = parse_args(["bore", "local", "8080"]);
        let Command::Local { to, .. } = args.command else {
            panic!("expected local command");
        };
        assert_eq!(to, DEFAULT_SERVER);

        match saved {
            Some(value) => std::env::set_var("BORE_SERVER", value),
            None => std::env::remove_var("BORE_SERVER"),
        }
    }

    #[test]
    fn proxy_uses_default_server_when_to_omitted() {
        let _guard = ENV_GUARD.lock().unwrap();
        let saved = std::env::var_os("BORE_SERVER");
        std::env::remove_var("BORE_SERVER");

        let args = parse_args([
            "bore",
            "proxy",
            "--local-proxy-port",
            ":5555",
            "--tcp-secret-id",
            "svc",
        ]);
        let Command::Proxy { to, .. } = args.command else {
            panic!("expected proxy command");
        };
        assert_eq!(to, DEFAULT_SERVER);

        match saved {
            Some(value) => std::env::set_var("BORE_SERVER", value),
            None => std::env::remove_var("BORE_SERVER"),
        }
    }

    #[test]
    fn local_udp_without_secret_id_is_a_public_tunnel() {
        // `bore local --udp` with no --tcp-secret-id parses as a PUBLIC tunnel
        // (tcp_secret_id == None). The dispatch warns that the direct-UDP options
        // are inert on the public path and runs the relay; the behavioural
        // assertion (no UDP attempt, warn emitted) lives in the netns e2e harness.
        // This guards that the combo stays parseable and that --udp does not
        // implicitly imply a secret tunnel (BUG-LP1 regression guard).
        let _guard = ENV_GUARD.lock().unwrap();
        let saved_udp = std::env::var_os("BORE_PREFER_UDP");
        let saved_id = std::env::var_os("BORE_TCP_SECRET_ID");
        std::env::remove_var("BORE_PREFER_UDP");
        std::env::remove_var("BORE_TCP_SECRET_ID");

        let args = parse_args(["bore", "local", "8080", "--udp"]);
        let Command::Local {
            udp, tcp_secret_id, ..
        } = args.command
        else {
            panic!("expected local command");
        };
        assert!(udp, "--udp must parse as true");
        assert!(
            tcp_secret_id.is_none(),
            "--udp alone must NOT imply a secret tunnel; it stays a public tunnel"
        );

        match saved_udp {
            Some(value) => std::env::set_var("BORE_PREFER_UDP", value),
            None => std::env::remove_var("BORE_PREFER_UDP"),
        }
        match saved_id {
            Some(value) => std::env::set_var("BORE_TCP_SECRET_ID", value),
            None => std::env::remove_var("BORE_TCP_SECRET_ID"),
        }
    }

    /// Clear the HTTPS env vars so `--https`/`--force-https` parse tests are not
    /// perturbed by an ambient `BORE_HTTPS`/`BORE_FORCE_HTTPS`.
    fn with_https_env_cleared<T>(f: impl FnOnce() -> T) -> T {
        let _guard = ENV_GUARD.lock().unwrap();
        let saved_https = std::env::var_os("BORE_HTTPS");
        let saved_force = std::env::var_os("BORE_FORCE_HTTPS");
        std::env::remove_var("BORE_HTTPS");
        std::env::remove_var("BORE_FORCE_HTTPS");
        let out = f();
        match saved_https {
            Some(v) => std::env::set_var("BORE_HTTPS", v),
            None => std::env::remove_var("BORE_HTTPS"),
        }
        match saved_force {
            Some(v) => std::env::set_var("BORE_FORCE_HTTPS", v),
            None => std::env::remove_var("BORE_FORCE_HTTPS"),
        }
        out
    }

    fn local_https(argv: &[&str]) -> Option<HttpsPolicy> {
        let args = parse_args(argv);
        let Command::Local { https, .. } = args.command else {
            panic!("expected local command");
        };
        https
    }

    #[test]
    fn parse_local_https_bare_is_on() {
        with_https_env_cleared(|| {
            assert_eq!(
                local_https(&["bore", "local", "5000", "--https"]),
                Some(HttpsPolicy::On)
            );
        });
    }

    #[test]
    fn parse_local_https_explicit_values() {
        with_https_env_cleared(|| {
            assert_eq!(
                local_https(&["bore", "local", "5000", "--https=off"]),
                Some(HttpsPolicy::Off)
            );
            assert_eq!(
                local_https(&["bore", "local", "5000", "--https=on"]),
                Some(HttpsPolicy::On)
            );
            assert_eq!(
                local_https(&["bore", "local", "5000", "--https=redirect"]),
                Some(HttpsPolicy::Redirect)
            );
        });
    }

    #[test]
    fn parse_local_https_absent_is_none() {
        with_https_env_cleared(|| {
            assert_eq!(local_https(&["bore", "local", "5000"]), None);
        });
    }

    #[test]
    fn parse_vhost_https_redirect() {
        with_https_env_cleared(|| {
            let args = parse_args([
                "bore",
                "vhost",
                "localhost:5000",
                "--subdomain",
                "app",
                "--id",
                "app",
                "--https=redirect",
            ]);
            let Command::Vhost { https, .. } = args.command else {
                panic!("expected vhost command");
            };
            assert_eq!(https, Some(HttpsPolicy::Redirect));
        });
    }

    #[test]
    fn resolve_cli_https_policy_force_https_maps_to_redirect() {
        // Deprecated --force-https forces redirect regardless of --https value.
        assert_eq!(
            resolve_cli_https_policy(None, true),
            Some(HttpsPolicy::Redirect)
        );
        assert_eq!(
            resolve_cli_https_policy(Some(HttpsPolicy::On), true),
            Some(HttpsPolicy::Redirect)
        );
        // Without force-https, the policy passes through unchanged.
        assert_eq!(
            resolve_cli_https_policy(Some(HttpsPolicy::Off), false),
            Some(HttpsPolicy::Off)
        );
        assert_eq!(resolve_cli_https_policy(None, false), None);
    }

    #[test]
    fn legacy_https_bools_mapping() {
        assert_eq!(legacy_https_bools(None), (false, false));
        assert_eq!(legacy_https_bools(Some(HttpsPolicy::Off)), (false, false));
        assert_eq!(legacy_https_bools(Some(HttpsPolicy::On)), (true, false));
        assert_eq!(
            legacy_https_bools(Some(HttpsPolicy::Redirect)),
            (true, true)
        );
    }

    #[test]
    fn local_server_env_overrides_default_server() {
        let _guard = ENV_GUARD.lock().unwrap();
        let saved = std::env::var_os("BORE_SERVER");
        std::env::set_var("BORE_SERVER", "https://env.example.test");

        let args = parse_args(["bore", "local", "8080"]);
        let Command::Local { to, .. } = args.command else {
            panic!("expected local command");
        };
        assert_eq!(to, "https://env.example.test");

        match saved {
            Some(value) => std::env::set_var("BORE_SERVER", value),
            None => std::env::remove_var("BORE_SERVER"),
        }
    }

    /// Every flag `bore transfer web` documents parses with the documented
    /// default, and nothing undocumented does: this command selects no file
    /// and carries no transport TUNING, so an accidentally inherited flag
    /// would be a promise the browser path cannot keep. `--relay-only` is the
    /// exception the room owner asked for — a policy the SERVER enforces by
    /// never opening a direct attempt, not a knob the browser has to honour.
    #[test]
    fn transfer_web_cli_accepts_only_documented_flags() {
        let _guard = ENV_GUARD.lock().unwrap();
        let saved = std::env::var_os("BORE_SERVER");
        std::env::remove_var("BORE_SERVER");

        // Bare command: valid, with the project's public default endpoint.
        let args = parse_args(["bore", "transfer", "web"]);
        let Command::Transfer {
            command:
                TransferCommand::Web {
                    to,
                    secret,
                    insecure,
                    open,
                    relay_only,
                },
        } = args.command
        else {
            panic!("expected transfer web command");
        };
        assert_eq!(to, DEFAULT_SERVER);
        assert_eq!(secret, None);
        assert!(!insecure);
        assert!(!open);
        // The default is OFF: the direct path is the one worth having, and a
        // room that quietly forced the relay would cost the server's
        // bandwidth for every transfer nobody asked it to carry.
        assert!(!relay_only);

        // All five documented flags together.
        let args = parse_args([
            "bore",
            "transfer",
            "web",
            "--to",
            "https://rooms.example.test",
            "--secret",
            "s3cr3t",
            "--insecure",
            "--open",
            "--relay-only",
        ]);
        let Command::Transfer {
            command:
                TransferCommand::Web {
                    to,
                    secret,
                    insecure,
                    open,
                    relay_only,
                },
        } = args.command
        else {
            panic!("expected transfer web command");
        };
        assert_eq!(to, "https://rooms.example.test");
        assert_eq!(secret.as_deref(), Some("s3cr3t"));
        assert!(insecure);
        assert!(open);
        assert!(relay_only);

        // Everything else is refused, including a file selection, a transport
        // knob and a positional argument. `--relay-only` is the ONE policy
        // this command shares with `bore transfer`, and it is not a transport
        // knob in the same sense: it selects which of the two paths the room
        // may use, it is enforced by the server, and it carries no tuning.
        for bad in [
            vec!["--dest-path", "/tmp/inbox"],
            vec!["--sources", "/etc/hosts"],
            vec!["--carriers", "4"],
            vec!["--parallel", "8"],
            vec!["--transfer-id", "room"],
            vec!["--room", "name"],
            vec!["/etc/hosts"],
        ] {
            let mut argv = vec!["bore", "transfer", "web"];
            argv.extend(bad.iter().copied());
            assert!(
                try_parse_args(&argv).is_err(),
                "`bore transfer web` must refuse {bad:?}"
            );
        }

        match saved {
            Some(value) => std::env::set_var("BORE_SERVER", value),
            None => std::env::remove_var("BORE_SERVER"),
        }
    }

    /// The two pre-existing transfer modes keep their exact flag set and
    /// their exact order. A third mode must be additive on the wire AND on
    /// the command line: a moved or renamed flag breaks somebody's script.
    #[test]
    fn transfer_listener_sender_cli_snapshots_unchanged() {
        let command = on_cli_stack(Args::command);
        let transfer = command
            .get_subcommands()
            .find(|sub| sub.get_name() == "transfer")
            .expect("transfer subcommand");
        let flags = |name: &str| -> Vec<String> {
            transfer
                .get_subcommands()
                .find(|sub| sub.get_name() == name)
                .unwrap_or_else(|| panic!("{name} subcommand"))
                .get_arguments()
                .filter_map(|arg| arg.get_long())
                .filter(|long| *long != "help" && *long != "verbose")
                .map(String::from)
                .collect()
        };
        assert_eq!(
            flags("listener"),
            [
                "dest-path",
                "to",
                "secret",
                "transfer-id",
                "insecure",
                "relay-only",
                "stun-server",
                "upnp",
                "try-port-prediction",
                "nat-udp-preferred-port",
                "nat-udp-release-timeout",
                "carriers",
                "overwrite",
                "rename",
                "persistent",
                "ask-confirm",
                "confirm-timeout",
                "stall-timeout",
                "no-fsync",
            ]
        );
        assert_eq!(
            flags("sender"),
            [
                "sources",
                "source-files",
                "ask-confirm",
                "output",
                "to",
                "secret",
                "transfer-id",
                "insecure",
                "relay-only",
                "stun-server",
                "upnp",
                "try-port-prediction",
                "nat-udp-preferred-port",
                "nat-udp-release-timeout",
                "carriers",
                "parallel",
                "symlinks",
                "devices",
                "stall-timeout",
            ]
        );
        assert_eq!(
            flags("link"),
            [
                "stdin",
                "exec",
                "to",
                "secret",
                "ca-cert",
                "relay-only",
                "carriers",
                "filename",
                "max-downloads",
                "stats-interval",
            ]
        );
        // Help ordering: the new mode comes last, so no existing entry moved.
        let modes: Vec<&str> = transfer
            .get_subcommands()
            .map(|sub| sub.get_name())
            .filter(|name| *name != "help")
            .collect();
        assert_eq!(modes, ["listener", "sender", "web", "link"]);
    }

    #[test]
    fn transfer_link_cli_defaults_and_single_path_shape() {
        let _guard = ENV_GUARD.lock().unwrap();
        let saved = std::env::var_os("BORE_SERVER");
        std::env::remove_var("BORE_SERVER");

        let args = parse_args(["bore", "transfer", "link", "backup.bin"]);
        let Command::Transfer { command } = args.command else {
            panic!("expected transfer command");
        };
        let TransferCommand::Link {
            paths,
            stdin,
            exec,
            command,
            to,
            secret,
            ca_cert,
            relay_only,
            carriers,
            filename,
            max_downloads,
            stats_interval,
        } = command
        else {
            panic!("expected transfer link command");
        };
        assert_eq!(paths, vec![PathBuf::from("backup.bin")]);
        assert!(!stdin);
        assert!(!exec);
        assert!(command.is_empty());
        assert_eq!(to, DEFAULT_SERVER);
        assert!(secret.is_none());
        assert!(ca_cert.is_none());
        assert!(!relay_only);
        assert_eq!(carriers, 1);
        assert!(filename.is_none());
        assert!(max_downloads.is_none());
        assert_eq!(stats_interval, DEFAULT_STATS_INTERVAL.as_secs());

        match saved {
            Some(value) => std::env::set_var("BORE_SERVER", value),
            None => std::env::remove_var("BORE_SERVER"),
        }
    }

    #[test]
    fn transfer_link_accepts_adaptive_carriers() {
        let args = parse_args(["bore", "transfer", "link", "--carriers", "0", "backup.bin"]);
        let Command::Transfer { command } = args.command else {
            panic!("expected transfer command");
        };
        let TransferCommand::Link { carriers, .. } = command else {
            panic!("expected transfer link command");
        };
        assert_eq!(carriers, 0);
    }

    #[test]
    fn transfer_listener_accepts_rename_policy() {
        let _guard = ENV_GUARD.lock().unwrap();
        let saved = std::env::var_os("BORE_SERVER");
        std::env::remove_var("BORE_SERVER");

        let args = parse_args([
            "bore",
            "transfer",
            "listener",
            "--dest-path",
            "/tmp/inbox",
            "--rename",
        ]);
        let Command::Transfer { command } = args.command else {
            panic!("expected transfer command");
        };
        let TransferCommand::Listener {
            to,
            rename,
            overwrite,
            ..
        } = command
        else {
            panic!("expected transfer listener command");
        };
        assert_eq!(to, DEFAULT_SERVER);
        assert!(rename);
        assert!(!overwrite);

        match saved {
            Some(value) => std::env::set_var("BORE_SERVER", value),
            None => std::env::remove_var("BORE_SERVER"),
        }
    }

    #[test]
    fn transfer_sender_accepts_stdin_and_output() {
        let _guard = ENV_GUARD.lock().unwrap();
        let saved = std::env::var_os("BORE_SERVER");
        std::env::remove_var("BORE_SERVER");

        let args = parse_args([
            "bore",
            "transfer",
            "sender",
            "--source",
            "stdin",
            "--output",
            "archive.tar.gz",
        ]);
        let Command::Transfer { command } = args.command else {
            panic!("expected transfer command");
        };
        let TransferCommand::Sender {
            to,
            sources,
            output,
            ..
        } = command
        else {
            panic!("expected transfer sender command");
        };
        assert_eq!(to, DEFAULT_SERVER);
        assert_eq!(sources, vec![PathBuf::from("stdin")]);
        assert_eq!(
            output.as_deref(),
            Some(PathBuf::from("archive.tar.gz").as_path())
        );

        match saved {
            Some(value) => std::env::set_var("BORE_SERVER", value),
            None => std::env::remove_var("BORE_SERVER"),
        }
    }

    #[test]
    fn parse_vhost_target_accepts_ip_hostname_and_shorthand() {
        // IPv4 literal.
        assert_eq!(
            parse_vhost_target("127.0.0.1:8080").unwrap(),
            ("127.0.0.1".to_string(), 8080)
        );
        // Hostname (resolved at connect time) — must NOT require an IP literal.
        assert_eq!(
            parse_vhost_target("localhost:8080").unwrap(),
            ("localhost".to_string(), 8080)
        );
        // `:port` shorthand → localhost.
        assert_eq!(
            parse_vhost_target(":8080").unwrap(),
            ("localhost".to_string(), 8080)
        );
        // IPv6 literal.
        assert_eq!(
            parse_vhost_target("[::1]:8080").unwrap(),
            ("::1".to_string(), 8080)
        );
    }

    #[test]
    fn parse_vhost_target_rejects_malformed() {
        assert!(parse_vhost_target("no-port").is_err());
        assert!(parse_vhost_target("localhost:not-a-port").is_err());
        assert!(parse_vhost_target(":99999").is_err()); // port out of u16 range
    }

    // Regression: `bore local`'s PORT positional used to be a bare `u16`, so the
    // HOST:PORT syntax `bore vhost`/`bore proxy` both accept failed with a
    // confusing clap error ("invalid digit found in string") instead of
    // targeting the remote host.
    #[test]
    fn resolve_local_target_bare_port_defaults_to_localhost() {
        assert_eq!(
            resolve_local_target("8080", None).unwrap(),
            ("localhost".to_string(), 8080)
        );
    }

    #[test]
    fn resolve_local_target_bare_port_honors_local_host_flag() {
        assert_eq!(
            resolve_local_target("8080", Some("10.10.16.138")).unwrap(),
            ("10.10.16.138".to_string(), 8080)
        );
    }

    #[test]
    fn resolve_local_target_accepts_host_colon_port() {
        assert_eq!(
            resolve_local_target("10.10.16.138:5000", None).unwrap(),
            ("10.10.16.138".to_string(), 5000)
        );
    }

    #[test]
    fn resolve_local_target_accepts_hostname_colon_port() {
        assert_eq!(
            resolve_local_target("my-nas.local:5000", None).unwrap(),
            ("my-nas.local".to_string(), 5000)
        );
    }

    #[test]
    fn resolve_local_target_accepts_ipv6_colon_port() {
        assert_eq!(
            resolve_local_target("[::1]:5000", None).unwrap(),
            ("::1".to_string(), 5000)
        );
    }

    #[test]
    fn resolve_local_target_embedded_host_matching_local_host_flag_ok() {
        assert_eq!(
            resolve_local_target("10.10.16.138:5000", Some("10.10.16.138")).unwrap(),
            ("10.10.16.138".to_string(), 5000)
        );
    }

    #[test]
    fn resolve_local_target_rejects_conflicting_hosts() {
        let err = resolve_local_target("10.10.16.138:5000", Some("192.168.1.1")).unwrap_err();
        assert!(err.to_string().contains("conflicting host"));
    }

    #[test]
    fn resolve_local_target_rejects_malformed() {
        assert!(resolve_local_target("not-a-port-or-target", None).is_err());
        assert!(resolve_local_target("host:not-a-port", None).is_err());
    }

    #[test]
    fn ssh_jump_target_contract_reuses_local_target_resolution() {
        for (target, expected_host, expected_port) in [
            ("localhost:22", "localhost", 22),
            ("localhost:2222", "localhost", 2222),
            ("[::1]:22", "::1", 22),
        ] {
            let (host, port) = resolve_local_target(target, None).unwrap();
            assert_eq!(host, expected_host);
            assert_eq!(port, expected_port);
            assert!(bore_cli::ssh_jump::SshJumpRegistration::new(
                "vm-test-01",
                port,
                None,
                1,
                false,
                false,
                &host,
                port,
            )
            .is_ok());
        }

        assert!(resolve_local_target("localhost:22", Some("127.0.0.1")).is_err());
    }

    #[test]
    fn ssh_jump_cli_standard_and_nonstandard_ports_parse() {
        for (target, expected_port) in [("localhost:22", 22), ("localhost:2222", 2222)] {
            let args = try_parse_args([
                "bore",
                "sshjhost",
                target,
                "--subdomain",
                "vm-test-01",
                "--to",
                "https://bore.tld",
                "--secret",
                "test-secret",
                "--notes",
                "test VM",
                "--carriers",
                "2",
                "--auto-reconnect",
                "--udp",
            ])
            .unwrap();
            let Command::SshJHost {
                target,
                subdomain,
                to,
                secret,
                carriers,
                auto_reconnect,
                udp,
                ..
            } = args.command
            else {
                panic!("expected sshjhost command");
            };
            assert_eq!(
                resolve_local_target(&target, None).unwrap().1,
                expected_port
            );
            assert_eq!(subdomain, "vm-test-01");
            assert_eq!(to, "https://bore.tld");
            assert_eq!(secret.as_deref(), Some("test-secret"));
            assert_eq!(carriers, 2);
            assert!(auto_reconnect);
            assert!(udp);
        }
    }

    #[test]
    fn ssh_jump_cli_rejects_invalid_alias() {
        assert!(try_parse_args([
            "bore",
            "sshjhost",
            "localhost:22",
            "--subdomain",
            "Bad.Alias",
        ])
        .is_err());
    }

    #[test]
    fn ssh_jump_server_feature_combinations_fail_closed() {
        assert_eq!(ssh_jump_server_config_error(false, false, false), None);
        assert_eq!(ssh_jump_server_config_error(false, true, false), None);
        assert_eq!(
            ssh_jump_server_config_error(true, false, false),
            Some("--ssh-jump-base-domain requires a server built with the ssh-gateway feature")
        );
        assert_eq!(
            ssh_jump_server_config_error(true, true, false),
            Some("--ssh-jump-base-domain requires --ssh-gateway")
        );
        assert_eq!(ssh_jump_server_config_error(true, true, true), None);
    }

    #[test]
    fn ssh_jump_cli_and_server_env_parity() {
        let _guard = ENV_GUARD.lock().unwrap();
        let keys = [
            "BORE_SSH_JUMP_SUBDOMAIN",
            "BORE_SSH_JUMP_BASE_DOMAIN",
            "BORE_SERVER",
            "BORE_SECRET",
            "BORE_NOTES",
            "BORE_CARRIERS",
            "BORE_PREFER_UDP",
            "BORE_AUTO_RECONNECT",
            "BORE_INSECURE",
            #[cfg(feature = "ssh-gateway")]
            "BORE_SSH_GATEWAY",
        ];
        let saved: Vec<_> = keys
            .iter()
            .map(|key| (*key, std::env::var_os(key)))
            .collect();

        std::env::set_var("BORE_SSH_JUMP_SUBDOMAIN", "env-vm");
        std::env::set_var("BORE_SERVER", "https://env-bore.test");
        std::env::set_var("BORE_SECRET", "env-secret");
        std::env::set_var("BORE_NOTES", "env notes");
        std::env::set_var("BORE_CARRIERS", "3");
        std::env::set_var("BORE_PREFER_UDP", "true");
        std::env::set_var("BORE_AUTO_RECONNECT", "true");
        std::env::set_var("BORE_INSECURE", "true");
        let args = parse_args(["bore", "sshjhost", "localhost:2222"]);
        let Command::SshJHost {
            subdomain,
            to,
            secret,
            notes,
            carriers,
            udp,
            auto_reconnect,
            insecure,
            ..
        } = args.command
        else {
            panic!("expected sshjhost command");
        };
        assert_eq!(subdomain, "env-vm");
        assert_eq!(to, "https://env-bore.test");
        assert_eq!(secret.as_deref(), Some("env-secret"));
        assert_eq!(notes.as_deref(), Some("env notes"));
        assert_eq!(carriers, 3);
        assert!(udp && auto_reconnect && insecure);

        std::env::set_var("BORE_SSH_JUMP_BASE_DOMAIN", "SSH.Env.Test.");
        #[cfg(feature = "ssh-gateway")]
        std::env::set_var("BORE_SSH_GATEWAY", "true");
        let args = parse_args(["bore", "server"]);
        let Command::Server {
            ssh_jump_base_domain,
            #[cfg(feature = "ssh-gateway")]
            ssh_gateway,
            ..
        } = args.command
        else {
            panic!("expected server command");
        };
        assert_eq!(ssh_jump_base_domain.as_deref(), Some("SSH.Env.Test."));
        #[cfg(feature = "ssh-gateway")]
        assert!(ssh_gateway);

        for (key, value) in saved {
            match value {
                Some(value) => std::env::set_var(key, value),
                None => std::env::remove_var(key),
            }
        }
    }

    #[test]
    fn local_cli_accepts_host_colon_port_positional() {
        // The exact reported repro: `bore local -p 9005 --https 10.10.16.138:5000
        // --udp --auto-reconnect -s mysecret` must parse (clap-level), not fail
        // with "invalid digit found in string" on the PORT positional.
        let args = parse_args([
            "bore",
            "local",
            "-p",
            "9005",
            "--https",
            "10.10.16.138:5000",
            "--udp",
            "--auto-reconnect",
            "-s",
            "mysecret",
        ]);
        match args.command {
            Command::Local {
                local_port,
                local_host,
                port,
                https,
                ..
            } => {
                assert_eq!(local_port, "10.10.16.138:5000");
                assert_eq!(local_host, None);
                assert_eq!(port, 9005);
                // `require_equals` on --https means the bare flag takes its
                // default (on) and does NOT consume the positional target.
                assert_eq!(https, Some(HttpsPolicy::On));
                let (host, port) =
                    resolve_local_target(&local_port, local_host.as_deref()).unwrap();
                assert_eq!(host, "10.10.16.138");
                assert_eq!(port, 5000);
            }
            _ => panic!("expected Local command"),
        }
    }

    #[test]
    fn server_vhost_port_flags_default_to_none() {
        let _guard = ENV_GUARD.lock().unwrap();
        // With no --vhost-http-port/--vhost-https-port flags, the options are None
        // so the dispatch leaves the vhost.yml ports untouched (regression: the old
        // u16 defaults of 80/443 silently clobbered the config).
        let args = parse_args(["bore", "server"]);
        let Command::Server {
            vhost_http_port,
            vhost_https_port,
            ..
        } = args.command
        else {
            panic!("expected server command");
        };
        assert_eq!(vhost_http_port, None);
        assert_eq!(vhost_https_port, None);
    }

    #[test]
    fn server_require_tls_is_off_unless_asked() {
        let _guard = ENV_GUARD.lock().unwrap();
        for (argv, expected) in [
            (vec!["bore", "server"], false),
            (vec!["bore", "server", "--require-tls"], true),
        ] {
            let Command::Server { require_tls, .. } = parse_args(argv).command else {
                panic!("expected server command");
            };
            assert_eq!(require_tls, expected);
        }
    }

    #[test]
    fn server_vhost_port_flags_parse_when_present() {
        let _guard = ENV_GUARD.lock().unwrap();
        let saved_http = std::env::var_os("BORE_VHOST_HTTP_PORT");
        let saved_https = std::env::var_os("BORE_VHOST_HTTPS_PORT");
        let saved_quic = std::env::var_os("BORE_VHOST_QUIC_PORT");
        std::env::remove_var("BORE_VHOST_HTTP_PORT");
        std::env::remove_var("BORE_VHOST_HTTPS_PORT");
        std::env::remove_var("BORE_VHOST_QUIC_PORT");

        let args = parse_args([
            "bore",
            "server",
            "--vhost-http-port",
            "8080",
            "--vhost-https-port",
            "8443",
            "--vhost-quic-port",
            "9443",
        ]);
        let Command::Server {
            vhost_http_port,
            vhost_https_port,
            vhost_quic_port,
            ..
        } = args.command
        else {
            panic!("expected server command");
        };
        assert_eq!(vhost_http_port, Some(8080));
        assert_eq!(vhost_https_port, Some(8443));
        assert_eq!(vhost_quic_port, Some(9443));

        match saved_quic {
            Some(value) => std::env::set_var("BORE_VHOST_QUIC_PORT", value),
            None => std::env::remove_var("BORE_VHOST_QUIC_PORT"),
        }

        match saved_http {
            Some(v) => std::env::set_var("BORE_VHOST_HTTP_PORT", v),
            None => std::env::remove_var("BORE_VHOST_HTTP_PORT"),
        }
        match saved_https {
            Some(v) => std::env::set_var("BORE_VHOST_HTTPS_PORT", v),
            None => std::env::remove_var("BORE_VHOST_HTTPS_PORT"),
        }
    }

    #[test]
    fn vhost_udp_flag_parses() {
        let _guard = ENV_GUARD.lock().unwrap();
        let saved = std::env::var_os("BORE_VHOST_UDP");
        std::env::remove_var("BORE_VHOST_UDP");

        let args = parse_args([
            "bore",
            "vhost",
            "127.0.0.1:8080",
            "--subdomain",
            "myapp",
            "--id",
            "client1",
            "--udp",
        ]);
        let Command::Vhost { udp, .. } = args.command else {
            panic!("expected vhost command");
        };
        assert!(udp);

        match saved {
            Some(value) => std::env::set_var("BORE_VHOST_UDP", value),
            None => std::env::remove_var("BORE_VHOST_UDP"),
        }
    }

    #[test]
    fn server_vhost_config_via_cli_flags() {
        let _guard = ENV_GUARD.lock().unwrap();
        // The vhost frontend is fully configurable without a yaml file: base domain,
        // cert and key all come from flags (env-backed), so a Docker/compose
        // deployment needs no mounted config file for the common case.
        let args = parse_args([
            "bore",
            "server",
            "--vhost-base-domain",
            "bore.example.com",
            "--vhost-cert-file",
            "/certs/fullchain.pem",
            "--vhost-key-file",
            "/certs/privkey.pem",
            "--vhost-mode",
            "both",
        ]);
        let Command::Server {
            vhost_config,
            vhost_base_domain,
            vhost_cert_file,
            vhost_key_file,
            vhost_mode,
            ..
        } = args.command
        else {
            panic!("expected server command");
        };
        assert_eq!(vhost_config, None);
        assert_eq!(vhost_base_domain.as_deref(), Some("bore.example.com"));
        assert_eq!(vhost_cert_file, Some(PathBuf::from("/certs/fullchain.pem")));
        assert_eq!(vhost_key_file, Some(PathBuf::from("/certs/privkey.pem")));
        assert_eq!(vhost_mode.as_deref(), Some("both"));
    }

    #[test]
    fn server_vhost_base_domain_via_env() {
        let _guard = ENV_GUARD.lock().unwrap();
        let saved = std::env::var_os("BORE_VHOST_BASE_DOMAIN");
        std::env::set_var("BORE_VHOST_BASE_DOMAIN", "env.example.com");

        let args = parse_args(["bore", "server"]);
        let Command::Server {
            vhost_base_domain, ..
        } = args.command
        else {
            panic!("expected server command");
        };
        assert_eq!(vhost_base_domain.as_deref(), Some("env.example.com"));

        match saved {
            Some(v) => std::env::set_var("BORE_VHOST_BASE_DOMAIN", v),
            None => std::env::remove_var("BORE_VHOST_BASE_DOMAIN"),
        }
    }

    // ─── VPN CLI tests ────────────────────────────────────────────────────────

    #[cfg(all(
        feature = "vpn",
        any(
            target_os = "linux",
            target_os = "macos",
            target_os = "windows",
            target_os = "android"
        )
    ))]
    #[test]
    fn cli_vpn_help_renders() {
        // --help exits with a non-zero code; clap returns Err(DisplayHelp).
        let result = try_parse_args(["bore", "vpn", "--help"]);
        assert!(result.is_err(), "vpn --help should exit (clap Err)");
    }

    #[cfg(all(
        feature = "vpn",
        any(
            target_os = "linux",
            target_os = "macos",
            target_os = "windows",
            target_os = "android"
        )
    ))]
    #[test]
    fn cli_vpn_requires_secret() {
        let result = try_parse_args([
            "bore",
            "vpn",
            "listen",
            "--id",
            "x",
            "--to",
            "server.example.com",
        ]);
        assert!(result.is_err(), "listen without --secret must fail");
    }

    #[cfg(all(
        feature = "vpn",
        any(
            target_os = "linux",
            target_os = "macos",
            target_os = "windows",
            target_os = "android"
        )
    ))]
    #[test]
    fn cli_vpn_static_requires_peer_addr() {
        // --vpn-peer-addr requires --vpn-addr (clap `requires` constraint).
        let result = try_parse_args([
            "bore",
            "vpn",
            "connect",
            "--to",
            "server.example.com",
            "--secret",
            "s",
            "--id",
            "x",
            "--vpn-peer-addr",
            "10.0.0.2",
        ]);
        assert!(
            result.is_err(),
            "--vpn-peer-addr without --vpn-addr must fail"
        );
    }

    #[cfg(all(
        feature = "vpn",
        any(
            target_os = "linux",
            target_os = "macos",
            target_os = "windows",
            target_os = "android"
        )
    ))]
    #[test]
    fn cli_vpn_parses_advertise_list() {
        let args = parse_args([
            "bore",
            "vpn",
            "listen",
            "--to",
            "s",
            "--secret",
            "sec",
            "--id",
            "mylink",
            "--advertise",
            "192.168.1.0/24,192.168.2.0/24",
        ]);
        let Command::Vpn {
            command: VpnCommand::Listen(la),
        } = args.command
        else {
            panic!("expected vpn listen");
        };
        assert_eq!(la.advertise.len(), 2);
        assert_eq!(la.advertise[0], "192.168.1.0/24");
        assert_eq!(la.advertise[1], "192.168.2.0/24");
    }

    #[test]
    fn web_transfer_server_flags_default_to_disabled() {
        let _guard = ENV_GUARD.lock().unwrap();
        for var in [
            "BORE_WEB_TRANSFER_BASE_URL",
            "BORE_WEB_TRANSFER_STUN",
            "BORE_WEB_TRANSFER_NO_STUN",
            "BORE_WEB_TRANSFER_MAX_ROOMS",
            "BORE_WEB_TRANSFER_OWNER_GRACE",
        ] {
            std::env::remove_var(var);
        }
        let args = parse_args(["bore", "server"]);
        let Command::Server {
            web_transfer_base_url,
            web_transfer_stun,
            web_transfer_no_stun,
            web_transfer_max_rooms,
            web_transfer_owner_grace,
            ..
        } = args.command
        else {
            panic!("expected server command");
        };
        assert_eq!(web_transfer_base_url, None);
        assert!(web_transfer_stun.is_empty());
        assert!(!web_transfer_no_stun);
        let defaults = bore_cli::web_transfer::WebTransferLimits::default();
        assert_eq!(web_transfer_max_rooms, defaults.max_rooms);
        assert_eq!(web_transfer_owner_grace, defaults.owner_grace_secs);
    }

    #[test]
    fn web_transfer_no_stun_conflicts_with_stun_at_parse_time() {
        let _guard = ENV_GUARD.lock().unwrap();
        let result = try_parse_args([
            "bore",
            "server",
            "--web-transfer-no-stun",
            "--web-transfer-stun",
            "stun:stun.example.com:3478",
        ]);
        assert!(result.is_err(), "clap must reject the conflicting pair");
    }

    #[test]
    fn server_fast_link_flags_parse_and_default() {
        let _guard = ENV_GUARD.lock().unwrap();
        for var in [
            "BORE_FAST_LINK_TRANSFER_ENABLED",
            "BORE_FAST_LINK_TRANSFER_VHOST",
            "BORE_FAST_LINK_TRANSFER_AUTH",
            "BORE_FAST_LINK_TRANSFER_WAIT_TIMEOUT",
            "BORE_FAST_LINK_TRANSFER_MAX_ACTIVE",
        ] {
            std::env::remove_var(var);
        }

        // No flags: every value at its default, feature off.
        let args = parse_args(["bore", "server"]);
        let Command::Server {
            fast_link_transfer,
            fast_link_transfer_vhost,
            fast_link_transfer_auth,
            fast_link_transfer_wait_timeout,
            fast_link_transfer_max_active,
            ..
        } = args.command
        else {
            panic!("expected server command");
        };
        assert!(!fast_link_transfer);
        assert_eq!(fast_link_transfer_vhost, None);
        assert_eq!(fast_link_transfer_auth, None);
        assert_eq!(
            fast_link_transfer_wait_timeout,
            bore_cli::fast_link::DEFAULT_WAIT_TIMEOUT_SECS
        );
        assert_eq!(
            fast_link_transfer_max_active,
            bore_cli::fast_link::DEFAULT_MAX_ACTIVE
        );

        // All 5 flags: parsed values, and `BORE_FAST_LINK_TRANSFER_AUTH` must
        // never leak into a `--help`/error message (`hide_env_values = true`).
        let args = parse_args([
            "bore",
            "server",
            "--fast-link-transfer",
            "--fast-link-transfer-vhost",
            "fast.bore.tld",
            "--fast-link-transfer-auth",
            "u:supersecretpassword",
            "--fast-link-transfer-wait-timeout",
            "120",
            "--fast-link-transfer-max-active",
            "7",
        ]);
        let Command::Server {
            fast_link_transfer,
            fast_link_transfer_vhost,
            fast_link_transfer_auth,
            fast_link_transfer_wait_timeout,
            fast_link_transfer_max_active,
            ..
        } = args.command
        else {
            panic!("expected server command");
        };
        assert!(fast_link_transfer);
        assert_eq!(fast_link_transfer_vhost.as_deref(), Some("fast.bore.tld"));
        assert_eq!(
            fast_link_transfer_auth.as_deref(),
            Some("u:supersecretpassword")
        );
        assert_eq!(fast_link_transfer_wait_timeout, 120);
        assert_eq!(fast_link_transfer_max_active, 7);

        // `hide_env_values = true`: with the credential set via env, `--help`
        // must never echo it.
        std::env::set_var("BORE_FAST_LINK_TRANSFER_AUTH", "u:supersecretpassword");
        let err = try_parse_args(["bore", "server", "--help"]).unwrap_err();
        assert!(!err.to_string().contains("supersecretpassword"));
        std::env::remove_var("BORE_FAST_LINK_TRANSFER_AUTH");
    }
}
