//! Vhost subdomain reverse-proxy: HTTP(S) frontend routed by Host header.

use std::collections::BTreeMap;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
#[cfg(feature = "udp")]
use std::sync::atomic::AtomicBool;
#[cfg(feature = "udp")]
use std::sync::atomic::Ordering;
use std::sync::atomic::{AtomicU64, AtomicUsize};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use dashmap::mapref::entry::Entry;
use dashmap::DashMap;
use serde::Deserialize;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio::time::{interval, Instant as TokioInstant, MissedTickBehavior};
use tokio_rustls::TlsAcceptor;
use tracing::{debug, info, warn};
use uuid::Uuid;

use crate::admin::{AdminRegistry, NewEntry, Role};
use crate::basicauth::{self, BasicAuth};
use crate::edge;
use crate::firewall::{self, Firewall, Kind, Target, Visit};
use crate::http_inject::ResponseInjector;
pub use crate::http_requests::Forwarding;
use crate::http_requests::{End, Exchange, RequestGate, RequestRules, Verdict};
use crate::mux;
use crate::pool::{CarrierPool, PendingCarriers, TokenGuard};
use crate::shared::{
    proxy_buffer_size, ClientMessage, Delimited, ServerMessage, UdpDirectTuning, NETWORK_TIMEOUT,
    UDP_NONCE_LEN,
};
use crate::transport;

// ─── Config data types ────────────────────────────────────────────────────────

fn default_http_port() -> u16 {
    80
}
fn default_https_port() -> u16 {
    443
}
fn default_mode() -> VhostModeCfg {
    VhostModeCfg::Auto
}

/// Top-level `vhost.yml` config.
#[derive(Clone, Debug, Deserialize)]
pub struct VhostConfig {
    /// Base domain, e.g. `bore.mydomain.com`.
    pub base_domain: String,
    /// Frontend mode. Defaults to `auto` (derive from cert presence).
    #[serde(default = "default_mode")]
    pub mode: VhostModeCfg,
    /// HTTP port (default 80).
    #[serde(default = "default_http_port")]
    pub http_port: u16,
    /// HTTPS port (default 443).
    #[serde(default = "default_https_port")]
    pub https_port: u16,
    /// TLS certificate chain (PEM).
    #[serde(default)]
    pub cert_file: Option<PathBuf>,
    /// TLS private key (PEM).
    #[serde(default)]
    pub key_file: Option<PathBuf>,
    /// Headers injected on every route (per-subdomain overrides these).
    #[serde(default)]
    pub default_headers: BTreeMap<String, String>,
    /// Response headers injected on every routed response.
    #[serde(default)]
    pub default_response_headers: BTreeMap<String, String>,
    /// Static subdomain → client-id reservations.
    #[serde(default)]
    pub reservations: Vec<Reservation>,
    /// Tell backends who the visitor is, with `X-Forwarded-*` and `X-Real-IP`.
    #[serde(default = "default_true")]
    pub forwarded_headers: bool,
    /// Proxies in front of this server, whose own `X-Forwarded-*` are believed.
    #[serde(default)]
    pub trusted_proxies: Vec<TrustedProxy>,
}

fn default_true() -> bool {
    true
}

impl VhostConfig {
    /// What backends are told about a visitor connecting from `peer`.
    pub fn forwarding(&self, peer: IpAddr, https: bool) -> Forwarding {
        Forwarding {
            https,
            trusted: self.trusts(peer),
            enabled: self.forwarded_headers,
        }
    }

    /// Whether `ip` is one of the `trusted_proxies`.
    pub(crate) fn trusts(&self, ip: IpAddr) -> bool {
        self.trusted_proxies.iter().any(|proxy| proxy.contains(ip))
    }
}

/// An address or a network (`10.0.0.0/8`) in `trusted_proxies`.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(try_from = "String")]
pub struct TrustedProxy {
    /// IPv4 is kept in its IPv6-mapped form.
    network: u128,
    prefix: u32,
}

impl TrustedProxy {
    fn contains(&self, ip: IpAddr) -> bool {
        let differing = mapped_bits(ip) ^ self.network;
        differing.checked_shr(128 - self.prefix).unwrap_or(0) == 0
    }
}

fn mapped_bits(ip: IpAddr) -> u128 {
    match ip {
        IpAddr::V4(ip) => ip.to_ipv6_mapped().to_bits(),
        IpAddr::V6(ip) => ip.to_bits(),
    }
}

impl TryFrom<String> for TrustedProxy {
    type Error = String;

    fn try_from(text: String) -> Result<Self, String> {
        let invalid = || format!("'{text}' is not an address or a network in CIDR notation");
        let (ip, prefix) = match text.split_once('/') {
            Some((ip, prefix)) => (ip, Some(prefix)),
            None => (text.as_str(), None),
        };
        let ip: IpAddr = ip.parse().map_err(|_| invalid())?;
        let width = if ip.is_ipv4() { 32 } else { 128 };
        let prefix = match prefix {
            Some(prefix) => prefix.parse().ok().filter(|p| *p <= width),
            None => Some(width),
        }
        .ok_or_else(invalid)?;
        Ok(TrustedProxy {
            network: mapped_bits(ip),
            prefix: prefix + 128 - width,
        })
    }
}

/// A static subdomain reservation in `vhost.yml`.
#[derive(Clone, Debug, Deserialize)]
pub struct Reservation {
    /// The client id allowed to register this subdomain.
    pub client_id: String,
    /// The subdomain label (single DNS label, e.g. `myapp`).
    pub subdomain: String,
    /// Extra headers injected for this subdomain (merged over `default_headers`).
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    /// Extra response headers injected for this subdomain.
    #[serde(default)]
    pub response_headers: BTreeMap<String, String>,
    /// Secret the client must also prove it holds (`--reservation-key`). Without
    /// it the reservation only checks `client_id`, which the client declares.
    #[serde(default)]
    pub key: Option<ReservationKey>,
}

/// A reservation's secret: never printed, never serialised.
#[derive(Clone, Deserialize)]
#[serde(transparent)]
pub struct ReservationKey(String);

impl ReservationKey {
    pub(crate) fn expose(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for ReservationKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ReservationKey(***)")
    }
}

/// The key `subdomain` is reserved with, if any.
pub(crate) fn reservation_key<'a>(
    cfg: &'a VhostConfig,
    subdomain: &str,
) -> Option<&'a ReservationKey> {
    reservation(cfg, subdomain).and_then(|r| r.key.as_ref())
}

/// The reservation of `subdomain`. Labels are case-insensitive, like the host
/// names they become: every decision about a label MUST go through here.
fn reservation<'a>(cfg: &'a VhostConfig, subdomain: &str) -> Option<&'a Reservation> {
    cfg.reservations
        .iter()
        .find(|r| r.subdomain.eq_ignore_ascii_case(subdomain))
}

/// A provider registering the server's own hostname (`--bind-domain`) would
/// receive the requests meant for the server, admin token included.
pub(crate) fn control_host_reason(
    label: &str,
    base_domain: &str,
    control_host: Option<&str>,
) -> Option<String> {
    control_host?
        .eq_ignore_ascii_case(&format!("{label}.{base_domain}"))
        .then(|| format!("subdomain '{label}' is this server's own hostname (--bind-domain)"))
}

/// Frontend mode as expressed in `vhost.yml` (or via CLI override).
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum VhostModeCfg {
    /// Serve HTTP only (port 80).
    Http,
    /// Serve HTTPS only (port 443). Requires a certificate.
    Https,
    /// Serve both HTTP and HTTPS. Requires a certificate.
    Both,
    /// Serve HTTPS (port 443) and redirect HTTP (port 80) → HTTPS. Requires cert.
    RedirectHttps,
    /// Derive from cert presence: `Http` if no cert, `Both` if cert present.
    #[default]
    Auto,
}

/// Resolved runtime frontend mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VhostMode {
    /// HTTP only.
    Http,
    /// HTTPS only.
    Https,
    /// Both HTTP and HTTPS.
    Both,
    /// HTTPS + HTTP redirect.
    RedirectHttps,
}

impl VhostMode {
    /// Whether this mode listens on the HTTP port.
    pub fn serves_http(self) -> bool {
        matches!(
            self,
            VhostMode::Http | VhostMode::Both | VhostMode::RedirectHttps
        )
    }

    /// Whether this mode listens on the HTTPS port.
    pub fn serves_https(self) -> bool {
        matches!(
            self,
            VhostMode::Https | VhostMode::Both | VhostMode::RedirectHttps
        )
    }

    /// Whether HTTP requests should be redirected to HTTPS.
    pub fn redirects_http(self) -> bool {
        matches!(self, VhostMode::RedirectHttps)
    }
}

/// Values given on the command line or in the environment. They win over the
/// config file, at startup and on every reload of it.
#[derive(Clone, Debug, Default)]
pub struct VhostOverrides {
    /// `--vhost-base-domain`.
    pub base_domain: Option<String>,
    /// `--vhost-mode`.
    pub mode: Option<VhostModeCfg>,
    /// `--vhost-http-port`.
    pub http_port: Option<u16>,
    /// `--vhost-https-port`.
    pub https_port: Option<u16>,
    /// `--vhost-cert-file`.
    pub cert_file: Option<PathBuf>,
    /// `--vhost-key-file`.
    pub key_file: Option<PathBuf>,
}

impl VhostOverrides {
    /// Apply the given values over `cfg`; absent ones leave the file's.
    pub fn apply(&self, cfg: &mut VhostConfig) {
        if let Some(domain) = &self.base_domain {
            cfg.base_domain.clone_from(domain);
        }
        if let Some(mode) = self.mode {
            cfg.mode = mode;
        }
        if let Some(port) = self.http_port {
            cfg.http_port = port;
        }
        if let Some(port) = self.https_port {
            cfg.https_port = port;
        }
        if let Some(cert) = &self.cert_file {
            cfg.cert_file = Some(cert.clone());
        }
        if let Some(key) = &self.key_file {
            cfg.key_file = Some(key.clone());
        }
    }
}

// ─── Pure functions ───────────────────────────────────────────────────────────

/// Parse a `vhost.yml` string into a [`VhostConfig`].
pub fn parse_config(yaml: &str) -> Result<VhostConfig> {
    // No source snippet in the error: it is logged, and the lines around the
    // mistake can hold a reservation key.
    let options = serde_saphyr::options! { with_snippet: false };
    let cfg: VhostConfig = serde_saphyr::from_str_with_options(yaml, options)?;
    for reservation in &cfg.reservations {
        match reservation.key.as_ref().map(|k| k.expose().len()) {
            Some(0) => anyhow::bail!(
                "reservation '{}' has an empty key; remove it or set one",
                reservation.subdomain
            ),
            Some(n) if n < 16 => warn!(
                subdomain = %reservation.subdomain,
                "reservation key shorter than 16 characters: use a longer random one"
            ),
            _ => {}
        }
    }
    Ok(cfg)
}

/// Extract the subdomain label from a Host header value against a base domain.
///
/// Strip optional `:port` suffix, lowercase, require the host to end with
/// `.<base_domain>`, and validate the remaining label as `[a-z0-9-]+` (no dot,
/// not starting or ending with `-`). Returns `None` for any violation.
pub fn extract_subdomain(host: &str, base_domain: &str) -> Option<String> {
    // Strip port suffix.
    let host = match host.rfind(':') {
        Some(i) => {
            // Only strip if what follows is numeric (port).
            if host[i + 1..].chars().all(|c| c.is_ascii_digit()) {
                &host[..i]
            } else {
                host
            }
        }
        None => host,
    };
    let host = host.to_lowercase();
    let base = base_domain.to_lowercase();

    // Must end with ".<base_domain>".
    let suffix = format!(".{base}");
    let label = host.strip_suffix(suffix.as_str())?;

    if !is_label(label) {
        return None;
    }
    Some(label.to_string())
}

/// Whether `label` is a name a visitor can reach: one DNS label, `[a-z0-9-]`, no
/// hyphen at either end.
pub(crate) fn is_label(label: &str) -> bool {
    (1..=63).contains(&label.len())
        && !label.starts_with('-')
        && !label.ends_with('-')
        && label
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// A vhost subdomain label reserved for the fast link transfer service (D16),
/// set at most once (`OnceLock`) when `Server::set_fast_link` succeeds and
/// shared with [`crate::sshgw::SshGateway`]. `None`/unset means no label is
/// reserved.
pub type ReservedVhostLabel = std::sync::Arc<std::sync::OnceLock<String>>;

/// If `label` (case-insensitive) is the reserved fast link transfer label,
/// return the human-readable rejection reason; otherwise `None`.
pub fn reserved_label_reason(label: &str, reserved: &ReservedVhostLabel) -> Option<String> {
    let reserved_label = reserved.get()?;
    if reserved_label.eq_ignore_ascii_case(label) {
        Some(format!(
            "subdomain '{label}' is reserved for the fast link transfer service"
        ))
    } else {
        None
    }
}

/// Outcome of a route decision.
#[derive(Debug, PartialEq)]
pub enum RouteDecision {
    /// Accept; `headers` is the merged header list to inject (may be empty).
    Accept {
        /// Resolved headers to inject on the first request head.
        request_headers: Vec<(String, String)>,
        /// Resolved headers to inject on the first response head.
        response_headers: Vec<(String, String)>,
    },
    /// Reject with the given human-readable reason.
    Reject {
        /// Human-readable rejection reason sent back to the client.
        reason: String,
    },
}

/// Decide whether `(subdomain, client_id)` may register, and compute inject headers.
///
/// Only a name visitors can reach is accepted. The check is also what keeps the
/// keys of the shared QUIC endpoint apart: a "label" `port:<N>` would put its
/// provider in the carrier pool of the public tunnel on that port.
pub fn resolve_route(cfg: &VhostConfig, subdomain: &str, client_id: &str) -> RouteDecision {
    if !is_label(subdomain) {
        return RouteDecision::Reject {
            reason: format!(
                "invalid subdomain {subdomain:?}: use 1-63 of a-z, 0-9 and '-', \
                 with no '-' at either end"
            ),
        };
    }
    match reservation(cfg, subdomain) {
        Some(res) if res.client_id != client_id => RouteDecision::Reject {
            reason: format!("subdomain '{subdomain}' is reserved for a different client"),
        },
        Some(res) => {
            let request_headers = merge_headers(&cfg.default_headers, &res.headers);
            let response_headers =
                merge_headers(&cfg.default_response_headers, &res.response_headers);
            RouteDecision::Accept {
                request_headers,
                response_headers,
            }
        }
        None => {
            // Unreserved: accept with default headers only.
            let request_headers = merge_headers(&cfg.default_headers, &BTreeMap::new());
            let response_headers = merge_headers(&cfg.default_response_headers, &BTreeMap::new());
            RouteDecision::Accept {
                request_headers,
                response_headers,
            }
        }
    }
}

/// Merge default headers with per-subdomain headers; per-subdomain wins on conflict,
/// also between a header (`X-A`) and its default-only form (`?X-A`).
pub fn merge_headers(
    defaults: &BTreeMap<String, String>,
    per_sub: &BTreeMap<String, String>,
) -> Vec<(String, String)> {
    let mut merged: BTreeMap<String, String> = BTreeMap::new();
    for (k, v) in defaults {
        merged.insert(k.clone(), v.clone());
    }
    for (k, v) in per_sub {
        let name = |k: &str| k.trim_start_matches(ONLY_IF_MISSING).to_ascii_lowercase();
        merged.retain(|other, _| name(other) != name(k));
        merged.insert(k.clone(), v.clone());
    }
    merged.into_iter().collect()
}

/// Resolve the runtime frontend mode from config + cert presence.
///
/// Returns an error if the configured mode requires a cert but none is present.
pub fn resolve_mode(cfg: &VhostConfig, cert_present: bool) -> Result<VhostMode> {
    let mode = match cfg.mode {
        VhostModeCfg::Http => VhostMode::Http,
        VhostModeCfg::Https => {
            if !cert_present {
                bail!("vhost mode 'https' requires a certificate (--cert-file / key_file in vhost.yml)");
            }
            VhostMode::Https
        }
        VhostModeCfg::Both => {
            if !cert_present {
                bail!("vhost mode 'both' requires a certificate");
            }
            VhostMode::Both
        }
        VhostModeCfg::RedirectHttps => {
            if !cert_present {
                bail!("vhost mode 'redirect-https' requires a certificate");
            }
            VhostMode::RedirectHttps
        }
        VhostModeCfg::Auto => {
            if cert_present {
                VhostMode::Both
            } else {
                VhostMode::Http
            }
        }
    };
    Ok(mode)
}

/// Whether a usable TLS certificate is configured: both the chain and the key
/// must be present. Single source of truth for the cert-present predicate.
pub fn cert_present(cfg: &VhostConfig) -> bool {
    cfg.cert_file.is_some() && cfg.key_file.is_some()
}

/// Compute effective admin-display HTTPS flags for a vhost entry.
///
/// When the entry's policy is `None`, inherit the global mode. When `Some(p)`,
/// resolve the policy against vhost capability (can only serve HTTPS if mode
/// serves it AND cert is present).
pub fn vhost_display_flags(
    policy: Option<crate::shared::HttpsPolicy>,
    mode: VhostMode,
    vhost_capable: bool,
) -> (bool, bool) {
    match policy {
        None => (mode.serves_https(), mode.redirects_http()),
        Some(p) => {
            let (https, force_https, _downgraded) =
                crate::shared::resolve_https_policy(p, vhost_capable);
            (https, force_https)
        }
    }
}

/// Decide whether to 308-redirect a plain HTTP request to HTTPS for a vhost entry.
///
/// When the entry's policy is `None`, use global mode (byte-identical to today).
/// When `Some(Redirect)`, redirect only if vhost is capable. Other policies never redirect.
pub fn should_redirect(
    entry_policy: Option<crate::shared::HttpsPolicy>,
    global_mode: VhostMode,
    vhost_capable: bool,
) -> bool {
    match entry_policy {
        None => global_mode.redirects_http(),
        Some(p) => matches!(p, crate::shared::HttpsPolicy::Redirect) && vhost_capable,
    }
}

/// Compute the public URL(s) for a registered vhost subdomain.
///
/// Port is omitted from the URL when it matches the scheme default (80/443).
pub fn public_urls(
    subdomain: &str,
    base_domain: &str,
    mode: VhostMode,
    http_port: u16,
    https_port: u16,
) -> (Option<String>, Option<String>) {
    let http_url = if mode.serves_http() && !mode.redirects_http() {
        let port_str = if http_port == 80 {
            String::new()
        } else {
            format!(":{http_port}")
        };
        Some(format!("http://{subdomain}.{base_domain}{port_str}"))
    } else {
        None
    };

    let https_url = if mode.serves_https() {
        let port_str = if https_port == 443 {
            String::new()
        } else {
            format!(":{https_port}")
        };
        Some(format!("https://{subdomain}.{base_domain}{port_str}"))
    } else {
        None
    };

    (http_url, https_url)
}

// ─── Registry types ───────────────────────────────────────────────────────────

/// One registered vhost provider: its carrier pool + resolved inject headers.
pub struct VhostEntry {
    /// Carrier pool for this provider (may have >1 connection with `--carriers`).
    pub pool: Arc<CarrierPool>,
    /// Resolved header list to inject on the first request head (may be empty).
    pub request_headers: Vec<(String, String)>,
    /// Resolved header list to inject on the first response head (may be empty).
    pub response_headers: Vec<(String, String)>,
    /// Pool of live QUIC direct connections to the provider. Empty until at least
    /// one is established; a provider with `--carriers N --udp` fills it with up to
    /// `N` connections so proxied requests spread across them (per-connection
    /// crypto/congestion parallelism), exactly as the TCP carrier pool does.
    #[cfg(feature = "udp")]
    pub direct: DirectPool,
    /// Number of proxied requests that successfully opened a direct QUIC stream.
    ///
    /// SUCCESSFUL opens only, announcement included (phase 05.3): it used to
    /// count attempts, so it climbed from 1 to 12 during a measured 100 % UDP
    /// drop — a counter that rises while the path it names is entirely dead
    /// (F-14). Never make this an attempt counter again without renaming it.
    #[cfg(feature = "udp")]
    pub direct_stream_opens: AtomicU64,
    /// Number of proxied requests that wanted the direct path and were served
    /// by the warm TCP relay instead (phase 05.3).
    ///
    /// Counted only for a tunnel that actually asked for `--udp`; it stayed at
    /// 0 throughout the same measured blackout, which is what made the failure
    /// invisible from the admin API.
    #[cfg(feature = "udp")]
    pub direct_fallbacks: AtomicU64,
    /// The same count, of the whole server: it stays when this provider leaves.
    #[cfg(feature = "udp")]
    pub(crate) server_fallbacks: Arc<AtomicU64>,
    /// Which transport the most recent proxied connection actually used
    /// ([`VHOST_PATH_UNKNOWN`] / [`VHOST_PATH_RELAY`] / [`VHOST_PATH_DIRECT`]).
    pub last_path: std::sync::atomic::AtomicU8,
    /// Live count of connections currently proxied through this vhost subdomain.
    pub active: Arc<AtomicUsize>,
    /// Server caps on this vhost and on a visitor address.
    pub(crate) limits: Arc<crate::limits::ConnLimits>,
    /// The carrier count the server currently WANTS in this provider's pool
    /// (phase 03.3). Equals the operator's resolved `--carriers` for every
    /// non-auto tunnel and never moves; for an auto tunnel it is the live target
    /// the control loop last published with [`ServerMessage::SetCarrierTarget`].
    ///
    /// It is deliberately distinct from `pool.len()`: the target may drop below
    /// the pool size, because lowering it never closes a live carrier (DEC-VE9).
    pub carrier_target: Arc<AtomicUsize>,
    /// Nudge channel to this provider's control loop, asking it to consider
    /// growing the carrier pool (phase 03.3). `Some` only for a provider that
    /// declared `HelloVhost::auto_carriers`; every other tunnel keeps its
    /// operator-chosen pool and never receives a resize request.
    ///
    /// Unbounded and lossy by design: the sender is on the hot proxied-connection
    /// path, so it must never block, and a dropped nudge costs nothing — the
    /// control loop rate-limits growth anyway and the next crowded connection
    /// nudges again.
    pub carrier_nudge: Option<mpsc::UnboundedSender<()>>,
    /// Whether this provider requested access logging with real caller IP forwarding.
    /// Wired from `HelloVhost.webserver_log`.
    pub webserver_log: bool,
    /// Per-tunnel HTTPS policy. `None` = inherit the server default (global mode).
    pub https_policy: Option<crate::shared::HttpsPolicy>,
    /// Whether the server originates a TLS client session toward the provider's
    /// local backend (the backend is itself an HTTPS server). When `true`, the
    /// relay wraps the provider-facing `LinkStream` in a `tokio-rustls` client
    /// before splicing; certificate verification is skipped (accept-any). `false`
    /// keeps the plaintext backend path byte-identical to the pre-feature server.
    pub backend_tls: bool,
    /// SNI/server name for the backend TLS ClientHello. `None` ⇒ `localhost`.
    /// Ignored when `backend_tls` is `false`.
    pub backend_tls_sni: Option<String>,
    // ── Execution-info fields (parity with the public `TunnelView`) ───────────
    // These let the admin Vhost section present the same columns as Tunnels.
    // `VhostEntry` is self-sufficient here (no admin-registry join, see
    // docs/frontend/ADMIN_VHOST_PARITY_PLAN.md).
    /// Remote address of the provider's control connection.
    pub peer: SocketAddr,
    /// When this provider registered (for an uptime readout).
    pub since: Instant,
    /// Free-form operator note (`--notes`).
    pub notes: Option<String>,
    /// Whether the provider enforces HTTP Basic auth itself (display only).
    pub basic_auth: bool,
    /// Whether the provider requested the QUIC direct data path (`--udp`).
    pub udp: bool,
    /// Whether the provider runs with `--auto-reconnect` (display only).
    pub auto_reconnect: bool,
    /// Provider's local target host (`-l/--local-host` of the forwarded service).
    pub local_host: Option<String>,
    /// Provider's local target port (0 = unknown).
    pub local_port: u16,
    /// Relay bytes sent toward the provider (server→provider), summed off the hot
    /// path from the totals `copy_bidirectional_with_sizes` returns.
    pub relay_tx_bytes: Arc<AtomicU64>,
    /// Relay bytes received from the provider (provider→server).
    pub relay_rx_bytes: Arc<AtomicU64>,
    /// Server-side HTTP Basic auth enforced on the gateway's behalf (SSH
    /// ingress only — a native `bore vhost` provider enforces its own auth
    /// client-side before proxying, see [`VhostEntry::basic_auth`]; an SSH
    /// `-R` forward has no such client process, so the gateway must gate the
    /// inbound request itself before opening a link toward the peer).
    pub gateway_basic_auth: Option<BasicAuth>,
    /// Client implementation (Bore native or SSH gateway).
    pub transport: crate::admin::Transport,
    /// Identity presented by SSH client authentication (SSH only; None for native Bore).
    pub identity: Option<String>,
    /// What the client says it is (see [`crate::admin::Entry::client_version`]):
    /// already sanitized, display-only, `None` = not reported.
    pub client_version: Option<String>,
}

/// Upper bound on QUIC direct connections pooled per vhost subdomain. The provider
/// is authenticated (token derived from the tunnel secret), so this only guards
/// against an accidental connection storm, not an untrusted peer.
#[cfg(feature = "udp")]
pub const MAX_DIRECT_CARRIERS: usize = 32;

/// Resolve the number of QUIC direct carriers a provider should open, clamped to
/// `[1, MAX_DIRECT_CARRIERS]`.
///
/// The server installs at most [`MAX_DIRECT_CARRIERS`] connections per subdomain
/// and closes any surplus (VH-2). If the provider opened more than that, each
/// surplus connection would be closed by the server, trigger a renewal, and be
/// reopened — an endless open/close churn that never converges. Clamping the
/// provider's target to the same cap means every connection it opens is kept, so
/// the pool reaches a stable steady state.
#[cfg(feature = "udp")]
pub fn clamp_direct_carriers(requested: u16) -> u16 {
    requested.clamp(1, MAX_DIRECT_CARRIERS as u16)
}

/// Round-robin pool of live QUIC direct connections to one vhost provider.
///
/// The UDP analog of [`CarrierPool`]: each member is an independent QUIC
/// connection, and proxied requests are spread across them so per-connection AEAD
/// and congestion-control work parallelizes across cores instead of funneling
/// through a single connection. Members are added on connect and removed when
/// their QUIC connection closes (keyed by a monotonic id so a stale close-monitor
/// never evicts a newer member).
#[cfg(feature = "udp")]
#[derive(Default)]
pub struct DirectPool {
    conns: RwLock<Vec<DirectMember>>,
    next: AtomicU64,
    ids: AtomicU64,
    /// Set by [`DirectPool::close_all`], under the `conns` write lock. A pool
    /// is closed once, when its registry entry ends, and never reopened.
    closed: AtomicBool,
    /// The last connection offered to this pool found no place on the server.
    refused: AtomicBool,
}

/// What the dashboard says of a tunnel whose UDP connections were refused.
#[cfg(feature = "udp")]
const NO_PLACE_LEFT: &str = "the server has no place left for UDP: --udp-memory-budget is full";

#[cfg(feature = "udp")]
struct DirectMember {
    id: u64,
    conn: crate::holepunch::DirectConn,
}

#[cfg(feature = "udp")]
impl DirectPool {
    /// Install a connection, returning its id (used by [`DirectPool::remove`] when
    /// the connection closes). Returns `None` when the pool is already full or
    /// already closed, so the caller can close the excess connection.
    ///
    /// The closed check is what makes deregistration final: a QUIC carrier that
    /// authenticated against the entry just before it was dropped would
    /// otherwise be installed AFTER `close_all`, into a pool nobody will ever
    /// close again — a live connection (and its `--udp-memory-budget` permit)
    /// held until the peer goes away on its own.
    pub fn install(&self, conn: crate::holepunch::DirectConn) -> Option<u64> {
        let mut conns = self.conns.write().unwrap();
        if self.closed.load(Ordering::Relaxed) || conns.len() >= MAX_DIRECT_CARRIERS {
            return None;
        }
        let id = self.ids.fetch_add(1, Ordering::Relaxed);
        conns.push(DirectMember { id, conn });
        self.refused.store(false, Ordering::Relaxed);
        Some(id)
    }

    /// Remember that `--udp-memory-budget` had no place for a connection of this
    /// pool, until one enters.
    pub(crate) fn refuse(&self) {
        self.refused.store(true, Ordering::Relaxed);
    }

    /// Why there is no connection, when the server is the one that knows it.
    pub(crate) fn why_empty(&self) -> Option<&'static str> {
        (self.refused.load(Ordering::Relaxed) && self.is_empty()).then_some(NO_PLACE_LEFT)
    }

    /// Remove the connection with `id`, if still present.
    pub fn remove(&self, id: u64) {
        self.conns.write().unwrap().retain(|m| m.id != id);
    }

    /// Pick the next connection round-robin, or `None` when the pool is empty.
    pub fn pick(&self) -> Option<crate::holepunch::DirectConn> {
        let conns = self.conns.read().unwrap();
        if conns.is_empty() {
            return None;
        }
        let idx = (self.next.fetch_add(1, Ordering::Relaxed) % conns.len() as u64) as usize;
        Some(conns[idx].conn.clone())
    }

    /// Number of live pooled connections.
    pub fn len(&self) -> usize {
        self.conns.read().unwrap().len()
    }

    /// Whether the pool currently has no live connections.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Close and remove every pooled connection. Used when an owning registry
    /// entry ends so detached close monitors cannot keep QUIC carriers alive.
    pub fn close_all(&self) {
        let mut conns = self.conns.write().unwrap();
        self.closed.store(true, Ordering::Relaxed);
        for member in conns.iter() {
            member.conn.close();
        }
        conns.clear();
    }
}

/// Registry of live vhost providers, keyed by subdomain label.
pub type VhostRegistry = Arc<DashMap<String, Arc<VhostEntry>>>;

/// Pending vhost direct-path nonces keyed by subdomain.
pub type PendingVhostUdp = Arc<DashMap<String, [u8; UDP_NONCE_LEN]>>;

/// Shared hot-swappable vhost config behind a read-write lock.
pub type SharedVhostConfig = Arc<RwLock<Arc<VhostConfig>>>;

/// Removes a vhost provider registration when the provider connection ends.
///
/// It owns the `entry` it installed and CLOSES that entry's direct pool, the
/// way `SshJumpDeregister` always has (P-15). A registration that ends does
/// not end its QUIC carriers: the client's direct tasks outlive the control
/// session that spawned them, and both ends keep the connection alive with
/// keep-alives, so each carrier went on holding its `--udp-memory-budget`
/// admission permit for as long as the provider PROCESS lived. MEASURED on
/// staging 2026-10-10: 8 slots, 2 live pool members, 0 slots free for 8
/// days, 10 856 refusals — every one of them a provider that had
/// re-registered after a control-path reap and whose new carriers found the
/// budget held by its own previous registration.
struct Deregister {
    registry: VhostRegistry,
    pending_udp: Option<PendingVhostUdp>,
    subdomain: String,
    entry: Arc<VhostEntry>,
}

impl Drop for Deregister {
    fn drop(&mut self) {
        #[cfg(feature = "udp")]
        self.entry.direct.close_all();
        // Only OUR entry: never what the label resolves to now (P-14's rule).
        self.registry.remove_if(&self.subdomain, |_, current| {
            Arc::ptr_eq(current, &self.entry)
        });
        if let Some(pending) = &self.pending_udp {
            pending.remove(&self.subdomain);
        }
    }
}

const HEARTBEAT_INTERVAL: Duration = Duration::from_millis(500);

/// Upper bound on the server-originated TLS handshake to an HTTPS backend
/// (`entry.backend_tls`). A backend that is slow, non-TLS, or unreachable must
/// fail the proxied connection within this window rather than hang it.
const BACKEND_TLS_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// Deadline for opening (and announcing) one QUIC direct stream before the
/// request falls back to the warm TCP relay (phase 05.1, F-14).
///
/// `cfg(udp)`: without the feature there is no direct path to bound.
///
/// Three seconds because that is the direct path's own QUIC keepalive interval
/// and the idle timeout is 10 s (`transport_config`, byte-identical since
/// `3a5c87b`): a deadline above the idle timeout could never fire first, and a
/// direct open that has not completed within a keepalive interval is not going
/// to. Measured before this existed: a total UDP blackout destroyed the FIRST
/// request with `http=000` after 9.90 s while the aggregate fallback was
/// perfectly healthy — the worst combination for diagnosis.
#[cfg(feature = "udp")]
const DIRECT_OPEN_TIMEOUT: Duration = Duration::from_secs(3);

/// [`DIRECT_OPEN_TIMEOUT`] with a test-only override
/// (`BORE_DIRECT_OPEN_TIMEOUT_MS`), read per call. Same pattern as
/// `ssh_open_timeout`'s `BORE_SSH_OPEN_TIMEOUT_MS`, which is also what this
/// deadline is modelled on.
///
/// Shared with the PUBLIC tunnel accept loop (`Server::serve_tunnel`), which
/// bounds its own direct open with exactly this deadline: the two paths used to
/// differ, and the unbounded one lost its first connection for the whole QUIC
/// idle timeout.
#[cfg(feature = "udp")]
pub(crate) fn direct_open_timeout() -> Duration {
    match std::env::var("BORE_DIRECT_OPEN_TIMEOUT_MS") {
        Ok(ms) => match ms.parse::<u64>() {
            Ok(ms) if ms > 0 => Duration::from_millis(ms),
            _ => DIRECT_OPEN_TIMEOUT,
        },
        Err(_) => DIRECT_OPEN_TIMEOUT,
    }
}

/// Path a proxied connection has not been assigned yet.
pub const VHOST_PATH_UNKNOWN: u8 = 0;
/// The most recent proxied connection used the TCP carrier relay.
pub const VHOST_PATH_RELAY: u8 = 1;
/// The most recent proxied connection used a QUIC direct stream.
pub const VHOST_PATH_DIRECT: u8 = 2;

/// Render [`VhostEntry::last_path`] for the admin API (phase 05.3).
///
/// Exists because no counter can answer the question an operator actually asks
/// — "is this tunnel using `--udp` right now?" A tunnel that negotiated direct
/// and has since fallen back for every connection is otherwise indistinguishable
/// from a healthy direct one.
pub fn vhost_path_label(path: u8) -> &'static str {
    match path {
        VHOST_PATH_RELAY => "relay",
        VHOST_PATH_DIRECT => "direct",
        _ => "unknown",
    }
}

/// The synthesized response for a provider that could not reach its origin
/// (phase 05.2, F-12).
///
/// Built rather than written out so the declared `Content-Length` cannot drift
/// from the body — a mismatch here would desync a keep-alive connection, which
/// is a worse failure than the `http=000` this replaces.
fn origin_unreachable_response() -> Vec<u8> {
    const BODY: &str = "bore: the tunnelled origin is unreachable.\n";
    format!(
        "HTTP/1.1 502 Bad Gateway\r\n\
         Content-Type: text/plain; charset=utf-8\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\
         \r\n\
         {BODY}",
        BODY.len()
    )
    .into_bytes()
}

/// Send the 502 and FLUSH it.
///
/// The flush is not optional and not redundant: tokio-rustls `poll_write` can
/// return `Ok` with the record still buffered in the TLS session, and a
/// synthesized error page is exactly the small-write shape that sits there
/// unnoticed (the `36cd70d` bug). A 502 the client never receives is worse than
/// no 502 at all, because the connection then looks like a hang.
async fn send_origin_unreachable(public: &mut (impl AsyncWrite + Unpin)) {
    let response = origin_unreachable_response();
    if public.write_all(&response).await.is_ok() {
        let _ = public.flush().await;
    }
}

/// Ceiling on the carrier pool the server will grow to BY ITSELF when the
/// provider asked for `--carriers 0` (auto, phase 03.3).
///
/// Four, because §2.17.1 measured the carrier count as the lever that unlocks
/// extra cores (1.0 → 3.6 cores at c=4) while §2.15 A2 measured a median
/// `c=4/c=1` throughput ratio of 0.941 on a clean idle path — carriers pay for
/// themselves only under contention, so the auto ceiling matches the highest
/// count the campaign actually measured a win for and goes no further. The
/// operator's `--max-carriers` still bounds it.
pub const VHOST_AUTO_CARRIER_CEILING: u16 = 4;

/// Minimum wall time between two consecutive carrier target changes (phase
/// 03.3). A carrier is a TCP connection plus a yamux session; `CLAUDE.md`
/// records carrier churn (VH-2) as a known hazard, so the pool is allowed to
/// move at most one step per interval no matter how many connections crowd.
const CARRIER_TARGET_MIN_INTERVAL: Duration = Duration::from_secs(2);

/// Idle time (no crowded connection observed) after which the server lowers the
/// carrier target by one. See [`ServerMessage::SetCarrierTarget`] for what
/// lowering does and — importantly — does not do (DEC-VE9: it never closes a
/// live carrier).
const CARRIER_QUIET_PERIOD: Duration = Duration::from_secs(60);

/// [`CARRIER_QUIET_PERIOD`] with a test-only override
/// (`BORE_VHOST_CARRIER_QUIET_MS`), read per call so a harness can set it after
/// startup. Same pattern and same reason as `BORE_CTRL_HEARTBEAT_MS`: the
/// property worth gating — that a grown pool actually decays instead of
/// ratcheting up forever — otherwise costs a minute of wall clock per assertion.
fn carrier_quiet_period() -> Duration {
    match std::env::var("BORE_VHOST_CARRIER_QUIET_MS") {
        Ok(ms) => match ms.parse::<u64>() {
            Ok(ms) if ms > 0 => Duration::from_millis(ms),
            _ => CARRIER_QUIET_PERIOD,
        },
        Err(_) => CARRIER_QUIET_PERIOD,
    }
}

#[cfg(feature = "udp")]
fn new_nonce() -> [u8; UDP_NONCE_LEN] {
    use ring::rand::{SecureRandom, SystemRandom};

    let mut nonce = [0u8; UDP_NONCE_LEN];
    SystemRandom::new()
        .fill(&mut nonce)
        .expect("system CSPRNG must not fail");
    nonce
}

#[cfg(feature = "udp")]
async fn send_vhost_udp_offer(
    control: &mut Delimited<mux::Stream>,
    subdomain: &str,
    port: u16,
    pending_vhost_udp: &PendingVhostUdp,
    tuning: UdpDirectTuning,
) -> Result<()> {
    let nonce = new_nonce();
    pending_vhost_udp.insert(subdomain.to_string(), nonce);
    control
        .send(ServerMessage::VhostUdp {
            cert: crate::holepunch::local_cert_fingerprint(),
            port,
            nonce,
            tuning,
        })
        .await?;
    info!(port, "offered vhost direct udp path");
    Ok(())
}

/// Server side: register this connection as the vhost provider for `subdomain`.
#[allow(clippy::too_many_arguments)]
#[cfg_attr(not(feature = "udp"), allow(unused_variables))]
pub async fn serve_vhost_provider(
    mut control: Delimited<mux::Stream>,
    opener: mux::Opener,
    registry: VhostRegistry,
    vhost_config: SharedVhostConfig,
    subdomain: String,
    client_id: String,
    admin: AdminRegistry,
    peer: SocketAddr,
    notes: Option<String>,
    basic_auth: bool,
    udp: bool,
    webserver_log: bool,
    auto_reconnect: bool,
    pending_carriers: PendingCarriers,
    max_carriers: u16,
    carriers: u16,
    server_udp_enabled: bool,
    vhost_quic_port: u16,
    pending_vhost_udp: PendingVhostUdp,
    _secret: Option<String>,
    udp_tuning: UdpDirectTuning,
    local_host: Option<String>,
    local_port: u16,
    https_policy: Option<crate::shared::HttpsPolicy>,
    backend_tls: bool,
    backend_tls_sni: Option<String>,
    ctrl_timeout: Option<Duration>,
    auto_carriers: bool,
    transport: Option<crate::liveness::TransportReaper>,
    client_version: Option<String>,
    limits: Arc<crate::limits::ConnLimits>,
) -> Result<()> {
    // Validate against live config (resolve_route checks reservations).
    let cfg = vhost_config.read().unwrap().clone();
    let (request_headers, response_headers) = match resolve_route(&cfg, &subdomain, &client_id) {
        RouteDecision::Accept {
            request_headers,
            response_headers,
        } => (request_headers, response_headers),
        RouteDecision::Reject { reason } => {
            warn!(%reason, "vhost registration rejected");
            control.send(ServerMessage::Error(reason)).await?;
            return Ok(());
        }
    };

    // Compute vhost capability: can serve HTTPS if mode allows it and cert is present.
    let mode = resolve_mode(&cfg, cert_present(&cfg)).unwrap_or(VhostMode::Http);
    let vhost_capable = mode.serves_https();

    // Phase 03.3 growth nudge. Created unconditionally so the receiver exists
    // for the `select!` below; the SENDER only reaches the registry entry (and
    // therefore the proxied-connection path) when the provider declared
    // `auto_carriers`, so a non-auto tunnel never nudges and this receiver just
    // pends forever. `nudge_tx` is held for the whole function, which is what
    // keeps `recv()` pending instead of resolving `None` in a tight loop.
    let (nudge_tx, mut nudge_rx) = mpsc::unbounded_channel::<()>();
    // Published copy of the live carrier target, so the target is observable
    // (and assertable) without inferring it from `pool.len()`, which by design
    // does not follow it downward.
    let carrier_target_pub = Arc::new(AtomicUsize::new(
        carriers.clamp(1, max_carriers.max(1)) as usize
    ));

    // Atomic insert: reject if subdomain already live.
    let (pool, entry) = match registry.entry(subdomain.clone()) {
        Entry::Occupied(_) => {
            warn!("vhost subdomain already in use");
            control
                .send(ServerMessage::Error(format!(
                    "subdomain '{subdomain}' in use"
                )))
                .await?;
            return Ok(());
        }
        Entry::Vacant(slot) => {
            let pool = Arc::new(CarrierPool::new(mux::LinkOpener::Mux(opener)));
            let entry = Arc::new(VhostEntry {
                limits,
                pool: Arc::clone(&pool),
                request_headers,
                response_headers,
                #[cfg(feature = "udp")]
                direct: DirectPool::default(),
                #[cfg(feature = "udp")]
                direct_stream_opens: AtomicU64::new(0),
                #[cfg(feature = "udp")]
                direct_fallbacks: AtomicU64::new(0),
                #[cfg(feature = "udp")]
                server_fallbacks: Arc::clone(&admin.totals().direct_fallbacks),
                last_path: std::sync::atomic::AtomicU8::new(VHOST_PATH_UNKNOWN),
                active: Arc::new(AtomicUsize::new(0)),
                carrier_target: Arc::clone(&carrier_target_pub),
                carrier_nudge: auto_carriers.then(|| nudge_tx.clone()),
                webserver_log,
                https_policy,
                backend_tls,
                backend_tls_sni,
                peer,
                since: Instant::now(),
                notes: notes.clone(),
                basic_auth,
                udp,
                auto_reconnect,
                local_host: local_host.clone(),
                local_port,
                relay_tx_bytes: Arc::new(AtomicU64::new(0)),
                relay_rx_bytes: Arc::new(AtomicU64::new(0)),
                gateway_basic_auth: None,
                transport: crate::admin::Transport::Bore,
                identity: None,
                client_version: client_version.clone(),
            });
            slot.insert(Arc::clone(&entry));
            (pool, entry)
        }
    };
    let _guard = Deregister {
        registry: registry.clone(),
        pending_udp: if udp {
            Some(pending_vhost_udp.clone())
        } else {
            None
        },
        subdomain: subdomain.clone(),
        entry,
    };

    // Compute effective admin display flags.
    let (adm_https, adm_force_https) = vhost_display_flags(https_policy, mode, vhost_capable);

    let _admin_reg = admin.register(NewEntry {
        role: Role::Vhost,
        peer,
        secret_id: Some(subdomain.clone()),
        public_port: None,
        notes,
        basic_auth,
        https: adm_https,
        force_https: adm_force_https,
        carriers: 0,
        auto_reconnect,
        webserver_log,
        udp,
        vpn_relay_only: false,
        vpn_pin_mtu: false,
        vpn_mtu: None,
        vpn_forward_accept: false,
        vpn_nat_masquerade: false,
        vpn_route_policy: None,
        vpn_advertised: vec![],
        vpn_nat_udp_port: None,
        local_proxy_port: None,
        local_host,
        local_port: (local_port != 0).then_some(local_port),
        nat_udp_preferred_port: None,
        nat_udp_release_timeout: None,
        stun_server: None,
        upnp: false,
        try_port_prediction: false,
        max_conns: None,
        transport: crate::admin::Transport::Bore,
        identity: None,
        client_version: client_version.clone(),
    });

    // Compute and send the public URLs based on current config.
    let (http_url, https_url) = public_urls(
        &subdomain,
        &cfg.base_domain,
        mode,
        cfg.http_port,
        cfg.https_port,
    );
    control
        .send(ServerMessage::VhostReady {
            http_url,
            https_url,
        })
        .await?;
    info!("vhost provider registered");

    // Carrier pool setup (same pattern as secret provider).
    let effective = carriers.clamp(1, max_carriers.max(1));
    // Phase 03.3: in auto mode (`--carriers 0`) the operator left the count to
    // the server, so the pool STARTS at 1 — the campaign measured carriers
    // slightly HURTING a clean idle path (median c4/c1 ratio 0.941, §2.15 A2) —
    // and grows only under observed bulk contention, never past this ceiling.
    // In explicit mode the ceiling IS the operator's own number and nothing in
    // this function ever moves the target off it.
    let auto_ceiling = auto_carrier_ceiling(auto_carriers, effective, max_carriers);
    let mut carrier_target = effective;
    // `None` = the target has never moved, so the FIRST growth is free. The rate
    // limit exists to stop churn between repeated steps, not to make the first
    // crowded connection wait out an interval it cannot benefit from.
    let mut last_target_change: Option<TokioInstant> = None;
    let mut last_crowded = TokioInstant::now();
    // A token is issued for an explicit `--carriers N>1` (the client dials the
    // shortfall immediately) and ALWAYS for an auto provider, which dials
    // nothing now but must HOLD the token so a later `SetCarrierTarget` has
    // something to dial with. "Always", not "only when the ceiling exceeds 1",
    // because the auto client waits for this message: a server with
    // `--max-carriers 1` must still answer it rather than leave the provider
    // hanging on a handshake read.
    let mut carrier_rx = if effective > 1 || auto_carriers {
        let extra = effective - 1;
        let token = Uuid::new_v4().to_string();
        let (tx, rx) = mpsc::unbounded_channel();
        pending_carriers.insert(token.clone(), tx);
        // Guard BEFORE the fallible send (as in `serve_tunnel`): a failed send
        // must not leave the token in `pending_carriers` for the process life.
        let guard = TokenGuard::new(pending_carriers.clone(), token.clone());
        control
            .send(ServerMessage::CarrierToken { token, extra })
            .await?;
        info!(
            extra,
            auto = auto_carriers,
            ceiling = auto_ceiling,
            "vhost carrier pool offered"
        );
        Some((rx, guard))
    } else {
        None
    };

    #[cfg(feature = "udp")]
    if udp && server_udp_enabled {
        send_vhost_udp_offer(
            &mut control,
            &subdomain,
            vhost_quic_port,
            &pending_vhost_udp,
            udp_tuning,
        )
        .await?;
    }
    #[cfg(feature = "udp")]
    if udp && !server_udp_enabled {
        debug!("vhost udp requested but server udp is disabled; using TCP relay");
    }
    #[cfg(not(feature = "udp"))]
    if udp {
        debug!("vhost udp requested but binary was built without udp support; using TCP relay");
    }

    // 2.3: Send the HTTPS downgrade warning LAST, after every one-shot handshake
    // message (VhostReady + CarrierToken). The client's one-shot vhost reads
    // (client.rs VhostReady/CarrierToken) BAIL on an unexpected Warning; only the
    // main control loop handles it non-fatally. The vhost UDP offer (if any) is
    // also consumed by the client's main loop, so ordering against it is moot.
    if let Some(p) = https_policy {
        if matches!(
            p,
            crate::shared::HttpsPolicy::On | crate::shared::HttpsPolicy::Redirect
        ) && !vhost_capable
        {
            let msg = format!(
                "vhost server not configured for HTTPS (mode={mode:?}, cert={}); serving this subdomain over HTTP",
                if cert_present(&cfg) { "present" } else { "missing" }
            );
            warn!("{msg}");
            let _ = control.send(ServerMessage::Warning(msg)).await;
        }
    }

    // Heartbeat loop until the provider disconnects.
    let mut hb = interval(HEARTBEAT_INTERVAL);
    hb.set_missed_tick_behavior(MissedTickBehavior::Delay);
    // Recv deadline for a wedged-but-TCP-alive provider (F-1): the control
    // channel is a yamux substream, so a half-open peer is invisible to BOTH
    // `send` (buffers into yamux) and `recv` (blocks forever) and the RAII
    // `Deregister` guard below never drops — the subdomain is held forever and
    // re-registration is rejected.
    //
    // Checked on every heartbeat tick (≤ HEARTBEAT_INTERVAL granularity) rather
    // than via `timeout(recv)` — the latter would reset every time the heartbeat
    // branch wins the `select!`, so it could never reach `ctrl_timeout`
    // (DEC-VE3, and the same trap the secret reaper documents).
    //
    // `ctrl_timeout` is `None` for a provider that did not declare
    // `HelloVhost::ctrl_heartbeat`: an old client cannot send heartbeats, so
    // reaping it would kill a healthy idle tunnel every deadline (DEC-VE2). The
    // `Option` encodes that in the type — there is no way to reap a provider
    // that never opted in.
    let mut last_recv = TokioInstant::now();
    loop {
        tokio::select! {
            _ = hb.tick() => {
                if control.send(ServerMessage::Heartbeat).await.is_err() {
                    return Ok(());
                }
                if let Some(deadline) = ctrl_timeout {
                    if last_recv.elapsed() >= deadline {
                        warn!(timeout = ?deadline,
                            "vhost provider control idle; reaping (peer wedged/abandoned)");
                        return Ok(());
                    }
                }
                // Transport liveness (plan 005, D3): no byte at all from a
                // provider that promised to beat — its path is dead. Free the
                // subdomain now so the provider's reconnect gets it back.
                if let Some(idle) = crate::liveness::reap_if_due(&transport) {
                    warn!(?idle,
                        "vhost provider connection silent; reaping (path dead) and releasing the subdomain");
                    return Ok(());
                }
                // Phase 03.3 shrink: nothing has crowded a carrier for a whole
                // quiet period, so stop asking the provider to keep this many.
                // This does NOT close a carrier (DEC-VE9) — it only stops the
                // provider replacing one that dies, so the pool decays instead
                // of being churned.
                let quiet = carrier_quiet_period();
                if carrier_target > 1
                    && last_crowded.elapsed() >= quiet
                    && last_target_change.is_some_and(|t| t.elapsed() >= quiet)
                {
                    carrier_target -= 1;
                    last_target_change = Some(TokioInstant::now());
                    carrier_target_pub
                        .store(carrier_target as usize, std::sync::atomic::Ordering::Relaxed);
                    info!(target = carrier_target,
                        "vhost carrier pool quiet; lowering target (live carriers are kept)");
                    if control
                        .send(ServerMessage::SetCarrierTarget { target: carrier_target })
                        .await
                        .is_err()
                    {
                        return Ok(());
                    }
                }
            }
            message = control.recv() => {
                last_recv = TokioInstant::now();
                match message? {
                    // Liveness ping; the deadline reset above is its only effect.
                    Some(ClientMessage::Heartbeat) => {}
                    Some(ClientMessage::HelloVhost { .. })
                    | Some(ClientMessage::HelloSecret { .. })
                    | Some(ClientMessage::ConnectSecret { .. })
                    | Some(ClientMessage::Authenticate(_)) => {
                        warn!("unexpected message from vhost provider");
                    }
                    Some(ClientMessage::VhostUdpRenew { subdomain: renew_subdomain }) => {
                        if renew_subdomain != subdomain {
                            warn!(requested = "<redacted>", "unexpected vhost udp renew request");
                        }
                        #[cfg(feature = "udp")]
                        if renew_subdomain == subdomain && udp && server_udp_enabled {
                            send_vhost_udp_offer(
                                &mut control,
                                &subdomain,
                                vhost_quic_port,
                                &pending_vhost_udp,
                                udp_tuning,
                            )
                            .await?;
                        }
                        #[cfg(any(not(feature = "udp"), feature = "udp"))]
                        if renew_subdomain == subdomain && (!udp || !server_udp_enabled) {
                            debug!("ignoring vhost udp renew request while udp is disabled");
                        }
                    }
                    Some(_) => warn!("unexpected message from vhost provider"),
                    None => return Ok(()),
                }
            }
            joined = crate::pool::recv_carrier(carrier_rx.as_mut()) => {
                if let Some(carrier) = joined {
                    // Bounded by the CEILING, not the current target: a carrier
                    // that already paid for its dial is never thrown away
                    // because the target moved down under it mid-flight.
                    if pool.push(carrier, auto_ceiling as usize) {
                        info!(size = pool.len(), "vhost carrier joined pool");
                    }
                }
            }
            // Phase 03.3 growth: a proxied connection landed on a carrier that
            // was ALREADY carrying bulk, i.e. every carrier is occupied. Only an
            // `auto_carriers` provider can reach this arm (it is the only one
            // whose registry entry holds the sender).
            _ = nudge_rx.recv() => {
                last_crowded = TokioInstant::now();
                if carrier_target < auto_ceiling
                    && last_target_change
                        .is_none_or(|t| t.elapsed() >= CARRIER_TARGET_MIN_INTERVAL)
                {
                    carrier_target += 1;
                    last_target_change = Some(TokioInstant::now());
                    carrier_target_pub
                        .store(carrier_target as usize, std::sync::atomic::Ordering::Relaxed);
                    info!(target = carrier_target, ceiling = auto_ceiling,
                        "vhost bulk contention on every carrier; raising carrier target");
                    if control
                        .send(ServerMessage::SetCarrierTarget { target: carrier_target })
                        .await
                        .is_err()
                    {
                        return Ok(());
                    }
                }
            }
        }
    }
}

/// Highest carrier count this provider's pool may ever reach.
///
/// Pure because it encodes the one invariant an operator cares about: adaptive
/// means *up to*, never beyond. With `auto` off it is exactly the resolved
/// `--carriers` value, so nothing in the growth path can move an explicitly
/// configured pool; with `auto` on it is the smaller of
/// [`VHOST_AUTO_CARRIER_CEILING`] and the server's own `--max-carriers`.
fn auto_carrier_ceiling(auto: bool, effective: u16, max_carriers: u16) -> u16 {
    if auto {
        VHOST_AUTO_CARRIER_CEILING.min(max_carriers.max(1))
    } else {
        effective
    }
}

/// Open a relayed link for one proxied connection on the least-loaded carrier
/// (phase 03.2), nudging the pool to grow when even that carrier is already
/// carrying bulk (phase 03.3).
///
/// One helper for all three call sites — the UDP fallback paths and the
/// no-UDP build — because "pick, observe, open" has to be the same three steps
/// everywhere or the growth trigger would silently not fire on a fallback.
async fn open_relay_carrier(
    entry: &VhostEntry,
    forward_ip: Option<&str>,
    addr: SocketAddr,
) -> Result<(mux::LinkStream, std::sync::Arc<AtomicUsize>)> {
    // One attempt per carrier: a carrier whose connection just died is still in
    // the pool until its owner marks it, and with a healthy sibling available
    // that must not cost the visitor a 502.
    let attempts = entry.pool.len().max(1);
    let mut last_err = None;
    for attempt in 0..attempts {
        let Some(pick) = entry.pool.pick_avoiding_bulk() else {
            break;
        };
        if attempt == 0 {
            request_carrier_growth(entry, &pick);
        }
        match pick.opener.open_ready(forward_ip, Some(addr)).await {
            Ok(stream) => return Ok((stream, pick.bulk)),
            Err(err) => {
                tracing::trace!(%err, "vhost carrier open failed; trying the next live carrier");
                last_err = Some(err);
            }
        }
    }
    match last_err {
        Some(err) => Err(err).context("vhost provider unavailable"),
        None => bail!("no live vhost carrier"),
    }
}

/// Nudge an auto-carrier provider's control loop when a new proxied connection
/// had to be placed on a carrier that is ALREADY carrying bulk (phase 03.3).
///
/// `pick.bulk_load > 0` on the *least*-loaded carrier is the whole trigger: it
/// can only happen when every live carrier is occupied by bulk, which is exactly
/// §2.16's measured head-of-line regime ("bulk occupies every carrier and
/// another connection arrives"). The ceiling and the rate limit are the control
/// loop's decision; this is only the observation, and it never blocks.
fn request_carrier_growth(entry: &VhostEntry, pick: &crate::pool::CarrierPick) {
    if pick.bulk_load == 0 {
        return;
    }
    if let Some(tx) = &entry.carrier_nudge {
        debug!(
            load = pick.bulk_load,
            carriers = pick.pool_len,
            "vhost carrier crowded by bulk; nudging pool growth"
        );
        let _ = tx.send(());
    }
}

/// Access-log key (and file stem) of a routed vhost request: the registered
/// label under the configured base domain.
///
/// NEVER derive it from the request's `Host`. The logger keeps one task and one
/// open file per key for the life of the process, so a visitor-chosen key let
/// anyone exhaust descriptors, memory and disk just by varying the port suffix
/// or the letter case.
fn access_log_key(subdomain: &str, base_domain: &str) -> String {
    format!("{subdomain}.{}", base_domain.to_ascii_lowercase())
}

/// Splice one inbound public HTTP(S) connection to a registered vhost provider.
///
/// `entry` is the already-resolved registry entry (carrier pool + inject headers),
/// cloned out by the caller so no DashMap guard is held across an await. `head` is
/// the already-read request head, forwarded (with header injection if the entry has
/// any configured) before the bidirectional splice begins. `addr` is the remote
/// caller's address (for logging); `subdomain` (the registered label) and
/// `base_domain` name the access log and are the only host requests may name;
/// `forwarding` says what the backend is told about the caller. `visit` is what
/// the firewall let in.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn relay_vhost(
    mut public: impl AsyncRead + AsyncWrite + Unpin + Send,
    addr: SocketAddr,
    entry: &VhostEntry,
    head: Vec<u8>,
    grx: std::sync::Arc<std::sync::atomic::AtomicU64>,
    gtx: std::sync::Arc<std::sync::atomic::AtomicU64>,
    active: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    subdomain: &str,
    base_domain: &str,
    log_ctx: LogContext,
    forwarding: Forwarding,
    visit: Option<Arc<Visit>>,
) -> Result<()> {
    let fqdn = access_log_key(subdomain, base_domain);
    // Server-side Basic auth (SSH ingress only, see `VhostEntry::gateway_basic_auth`).
    // Gate before opening any provider link so an unauthorized caller never
    // consumes a carrier.
    if let Some(auth) = &entry.gateway_basic_auth {
        if !auth.authorized(&head) {
            public.write_all(basicauth::UNAUTHORIZED.as_bytes()).await?;
            public.flush().await?;
            let _ = public.shutdown().await;
            return Ok(());
        }
    }

    // Every request is checked on its way to the backend; the first already
    // here, before a provider link is spent on it. (One that is not complete
    // yet is judged when it is.)
    let rules = RequestRules::new(
        fqdn.clone(),
        extract_host_from_head(&head).unwrap_or(&fqdn),
        &entry.request_headers,
        addr.ip(),
        forwarding,
    )
    .guarded_by(visit);
    if let Some(end) = head_len(&head) {
        if let Some(status) = rules.refusal(&head[..end]) {
            debug!(subdomain, %addr, status, "vhost request refused");
            return send_refusal(public, status).await;
        }
    }

    // `--max-conns-per-ip` and `--max-conns-per-tunnel`, before a provider link
    // is spent on the connection. Both guards live as long as the relay.
    let Some(_ip_slot) = entry.limits.try_ip(addr.ip()) else {
        entry.limits.refused();
        debug!(subdomain, %addr, "vhost 429: address at --max-conns-per-ip");
        return send_status(public, "429 Too Many Requests").await;
    };
    let Some(_guard) = crate::admin::ActiveGuard::try_new(active, entry.limits.per_tunnel()) else {
        entry.limits.refused();
        debug!(subdomain, "vhost 503: tunnel at --max-conns-per-tunnel");
        return send_status(public, "503 Service Unavailable").await;
    };

    // Caller IP forwarding (Phase 3), computed up front so every branch below
    // can announce readiness with it.
    let forward_ip = if entry.webserver_log {
        Some(addr.ip().to_string())
    } else {
        None
    };
    // Per-proxied-connection bulk classification (phase 03.1/03.2). Set to the
    // chosen carrier's occupancy counter on the relay path; left unaccounted on
    // the QUIC direct path, where contention is between streams inside one
    // connection and carriers were measured NOT to help (c=4 slightly worse
    // than c=1, §2.16) — that half is phase 03.4's problem, not this one.
    let (mut provider, bulk_carrier): (
        mux::LinkStream,
        Option<std::sync::Arc<std::sync::atomic::AtomicUsize>>,
    ) = {
        #[cfg(feature = "udp")]
        {
            // In vhost UDP the server opens the QUIC streams and the provider
            // accepts them. Pick a direct connection round-robin from the pool; if
            // none is live or opening a stream fails, fall back per-request to the
            // existing TCP carrier pool.
            // Phase 05.1: the open AND its readiness announcement are bounded
            // together. A half-open QUIC path can accept `open_bi` and then
            // never deliver the marker, so bounding only the open would leave
            // exactly the unbounded first request that F-14 measured.
            let direct_stream = match entry.direct.pick() {
                Some(direct) => {
                    let deadline = direct_open_timeout();
                    match tokio::time::timeout(deadline, async {
                        let mut stream = direct.open_stream().await?;
                        mux::write_stream_ready(&mut stream, forward_ip.as_deref()).await?;
                        anyhow::Ok(stream)
                    })
                    .await
                    {
                        Ok(Ok(stream)) => Some(stream),
                        // An ANSWERED failure is not a timeout and is not
                        // conflated with one (the I-SSH10 distinction): an
                        // origin that is merely restarting must not look like a
                        // wedged path.
                        Ok(Err(err)) => {
                            debug!(%err, "vhost QUIC open_stream failed; using TCP carrier");
                            None
                        }
                        Err(_) => {
                            warn!(
                                ?deadline,
                                "vhost QUIC direct open timed out; serving this request on the \
                                 warm TCP relay"
                            );
                            None
                        }
                    }
                }
                None => None,
            };
            match direct_stream {
                Some(stream) => {
                    // Counted here, AFTER the announcement landed: this counter
                    // used to count attempts and climbed during a total UDP
                    // blackout (F-14, phase 05.3).
                    entry
                        .direct_stream_opens
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    entry
                        .last_path
                        .store(VHOST_PATH_DIRECT, std::sync::atomic::Ordering::Relaxed);
                    // Bulk on the direct path is scheduled INSIDE the QUIC
                    // connection (phase 03.4), not across carriers: c=4 was
                    // measured slightly worse than c=1 there (§2.16), so the
                    // relay's carrier accounting deliberately does not apply.
                    (Box::new(stream) as mux::LinkStream, None)
                }
                None => {
                    // Only a tunnel that ASKED for the direct path can fall back
                    // from it; a plain relay tunnel is not "falling back".
                    if entry.udp {
                        for counter in [&entry.direct_fallbacks, &*entry.server_fallbacks] {
                            counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        }
                    }
                    let (stream, bulk) =
                        open_relay_carrier(entry, forward_ip.as_deref(), addr).await?;
                    entry
                        .last_path
                        .store(VHOST_PATH_RELAY, std::sync::atomic::Ordering::Relaxed);
                    (stream, Some(bulk))
                }
            }
        }
        #[cfg(not(feature = "udp"))]
        {
            let (stream, bulk) = open_relay_carrier(entry, forward_ip.as_deref(), addr).await?;
            entry
                .last_path
                .store(VHOST_PATH_RELAY, std::sync::atomic::Ordering::Relaxed);
            (stream, Some(bulk))
        }
    };
    // Held for the connection's life: `Drop` releases the carrier occupancy on
    // every exit path, including error and abort.
    let bulk_ticket = crate::pool::BulkTicket::new(bulk_carrier);

    // Backend TLS origination (I-1/D6): when the tunnelled backend is itself an
    // HTTPS/TLS listener, the server (the TLS client endpoint) wraps the provider
    // link in a client TLS session BEFORE any HTTP head is written, so the request
    // rides ciphertext to the backend and the response is decrypted here for
    // header injection. Gated on `entry.backend_tls`; with the flag off this block
    // is skipped and the path below is byte-identical to the plaintext relay.
    // `provider` stays spliced in ONE task (I-3): the wrap consumes it and rebinds
    // the same variable, never `tokio::io::split`.
    if entry.backend_tls {
        let connector = crate::transport::insecure_tls_connector()?;
        let sni = entry.backend_tls_sni.as_deref().unwrap_or("localhost");
        let server_name = crate::transport::backend_server_name(sni)?;
        let tls = tokio::time::timeout(
            BACKEND_TLS_HANDSHAKE_TIMEOUT,
            connector.connect(server_name, provider),
        )
        .await
        .map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "backend TLS handshake timed out",
            )
        })?
        .map_err(|e| std::io::Error::other(format!("backend TLS handshake failed: {e}")))?;
        provider = Box::new(tls) as mux::LinkStream;
    }

    // Count bytes LIVE as they flow (per-subdomain + global), not only on
    // close, so the admin Vhost TX/RX columns update for open connections.
    // Wrapping the public side captures both directions: request bytes are
    // read from it, response bytes are written to it.
    // The first head was read before there was where to count it.
    for received in [&entry.relay_rx_bytes, &grx] {
        received.fetch_add(head.len() as u64, std::sync::atomic::Ordering::Relaxed);
    }
    let counted = crate::shared::CountingStream::new(
        public,
        entry.relay_rx_bytes.clone(),
        entry.relay_tx_bytes.clone(),
        grx.clone(),
        gtx.clone(),
    )
    .watching_bulk(std::sync::Arc::clone(&bulk_ticket));

    // Both relay paths share the access-log tap (Phase 2.2 — I-WL1 guard), so
    // every request of a keep-alive connection is logged either way.
    let public: Box<dyn mux::Duplex + '_> = match log_ctx.logger {
        Some(ref logger) => {
            let tx = logger.sender_for(
                &fqdn,
                crate::weblog::PathLayout::SubdomainFolder {
                    subdomain: subdomain.to_string(),
                },
            );
            let mut tap = crate::weblog::HttpAccessTap::new(
                counted,
                Some(addr.ip().to_string()),
                tx,
                log_ctx.dropped.clone(),
            );
            tap.observe_consumed(&head);
            Box::new(tap)
        }
        None => Box::new(counted),
    };

    relay_exchange(public, provider, &rules, &entry.response_headers, head).await
}

/// Relay a visitor of a public port whose rules tell one path from another.
/// Requests pass as they are, whatever host they name; `strict`: what cannot be
/// told apart does not.
pub(crate) async fn relay_port(
    visitor: impl AsyncRead + AsyncWrite + Unpin,
    provider: impl AsyncRead + AsyncWrite + Unpin,
    visit: Arc<Visit>,
    strict: bool,
) -> Result<()> {
    let rules = RequestRules::of_port(visit, strict);
    relay_exchange(visitor, provider, &rules, &[], Vec::new()).await
}

/// How long the visitor may keep the connection waiting: without taking the
/// response it asked for, or without sending what comes next when nothing else
/// is due. A backend's silence is never timed, nor a WebSocket's.
const VISITOR_STALL: Duration = Duration::from_secs(300);

/// How long to wait for the visitor to close, once the backend has: long enough
/// for it to read the end of the response, which a reset would destroy.
const LINGER: Duration = Duration::from_secs(10);

/// How long the firewall holds the start of a request whose body it looks at.
/// Past that the visitor is slow, or waits for the backend, and is not kept
/// waiting: only the end of the body is.
const HOLD: Duration = Duration::from_millis(500);

/// Relay the HTTP exchanges of one connection. `head` is what was already read
/// from the visitor. Requests are held to `rules`; every final response gets
/// `response_headers`.
///
/// Both directions run in this one task (I-3): `tokio::io::split` halves of a
/// `mux::Stream` must never be polled from two.
async fn relay_exchange(
    public: impl AsyncRead + AsyncWrite + Unpin,
    provider: impl AsyncRead + AsyncWrite + Unpin,
    rules: &RequestRules,
    response_headers: &[(String, String)],
    head: Vec<u8>,
) -> Result<()> {
    let exchange = Exchange::new();
    let (mut public_read, mut public_write) = tokio::io::split(public);
    let (mut provider_read, mut provider_write) = tokio::io::split(provider);
    let requests = forward_requests(
        &mut public_read,
        &mut provider_write,
        RequestGate::new(rules, &exchange),
        &exchange,
        head,
    );
    let responses = forward_responses(
        &mut provider_read,
        &mut public_write,
        ResponseInjector::new(&exchange, response_headers),
        &exchange,
    );
    tokio::pin!(requests, responses);
    let result = tokio::select! {
        sent = &mut requests => match sent {
            Ok(()) => responses.await,
            Err(err) => Err(err),
        },
        answered = &mut responses => {
            if answered.is_ok() {
                let _ = tokio::time::timeout(LINGER, requests).await;
            }
            answered
        }
    };
    match result {
        Err(err) if err.kind() == std::io::ErrorKind::TimedOut => {
            debug!("vhost connection closed: the visitor stopped taking part in it");
            Ok(())
        }
        result => Ok(result?),
    }
}

/// Forward the visitor's requests until it closes, one is refused, or the
/// backend is gone.
async fn forward_requests(
    visitor: &mut (impl AsyncRead + Unpin),
    backend: &mut (impl AsyncWrite + Unpin),
    mut gate: RequestGate<'_>,
    exchange: &Exchange,
    head: Vec<u8>,
) -> std::io::Result<()> {
    let mut scratch = Vec::new();
    let mut read = head.len();
    let mut buf = head;
    loop {
        let mut rest = &buf[..read];
        loop {
            let (bytes, verdict) = gate.feed(&mut rest, &mut scratch);
            // Flush before parking on a read, always (see the I-VH flush
            // invariant).
            if !bytes.is_empty()
                && (backend.write_all(bytes).await.is_err() || backend.flush().await.is_err())
            {
                // It may have answered before it left: that answer is still on
                // its way, and a reset would destroy it.
                return discard(visitor).await;
            }
            match verdict {
                Verdict::Continue => {}
                Verdict::Await => exchange.progress().await,
                Verdict::Refuse(status) => {
                    debug!(status, "vhost request refused");
                    exchange.end(End::Refused(status));
                    if !exchange.followed() {
                        // Only the backend can tell where its response ends.
                        let _ = backend.shutdown().await;
                    }
                    return discard(visitor).await;
                }
            }
            if rest.is_empty() {
                break;
            }
        }
        let start_size = SPLICE_START_SIZE.min(proxy_buffer_size());
        if buf.len() < start_size {
            buf = vec![0; start_size];
        }
        let next = read_visitor(visitor, &mut buf, gate.mid_message(), exchange);
        read = if gate.is_holding() {
            match tokio::time::timeout(HOLD, next).await {
                Ok(read) => read?,
                Err(_) => {
                    // The gate takes nothing for a pause.
                    read = 0;
                    continue;
                }
            }
        } else {
            next.await?
        };
        if read == 0 {
            let _ = backend.shutdown().await;
            exchange.end(End::Finished);
            return Ok(());
        }
        grow_when_filled(&mut buf, read);
    }
}

/// Read and ignore what the visitor still sends.
async fn discard(visitor: &mut (impl AsyncRead + Unpin)) -> std::io::Result<()> {
    tokio::io::copy(visitor, &mut tokio::io::sink()).await?;
    Ok(())
}

/// Read from the visitor, giving up when it alone has kept the connection
/// waiting for [`VISITOR_STALL`].
async fn read_visitor(
    visitor: &mut (impl AsyncRead + Unpin),
    buf: &mut [u8],
    mid_message: bool,
    exchange: &Exchange,
) -> std::io::Result<usize> {
    let started = tokio::time::Instant::now();
    let mut deadline = started + VISITOR_STALL;
    let read = visitor.read(buf);
    tokio::pin!(read);
    loop {
        tokio::select! {
            biased;
            read = &mut read => return read,
            () = tokio::time::sleep_until(deadline) => {}
        }
        let now = tokio::time::Instant::now();
        deadline = match exchange.waits_for_visitor(mid_message) {
            Some(since) => since.max(started) + VISITOR_STALL,
            None => now + VISITOR_STALL,
        };
        if deadline <= now {
            return Err(std::io::ErrorKind::TimedOut.into());
        }
    }
}

/// Forward the backend's responses until it closes, or until every request has
/// been answered and no more will come.
async fn forward_responses(
    backend: &mut (impl AsyncRead + Unpin),
    visitor: &mut (impl AsyncWrite + Unpin),
    mut injector: ResponseInjector<'_>,
    exchange: &Exchange,
) -> std::io::Result<()> {
    let mut buf = vec![0u8; SPLICE_START_SIZE.min(proxy_buffer_size())];
    let mut scratch = Vec::new();
    let mut answered = false;
    loop {
        let read = tokio::select! {
            biased;
            end = exchange.finished() => {
                if let End::Refused(status) = end {
                    write_visitor(visitor, refusal(status).as_bytes()).await?;
                }
                break;
            }
            read = backend.read(&mut buf) => match read {
                // Lost before it answered: the same to the visitor as a
                // provider that never reached its origin.
                Err(_) if !answered => 0,
                read => read?,
            },
        };
        if read == 0 {
            write_visitor(visitor, &injector.finish()).await?;
            if !answered {
                // Phase 05.2: no response at all means the provider never
                // reached its origin.
                send_origin_unreachable(visitor).await;
            }
            break;
        }
        answered = true;
        write_visitor(visitor, injector.feed(&buf[..read], &mut scratch)).await?;
        grow_when_filled(&mut buf, read);
    }
    let _ = tokio::time::timeout(LINGER, visitor.shutdown()).await;
    Ok(())
}

/// Write and flush (before parking on the next read, always: see the I-VH flush
/// invariant), giving up when the visitor takes nothing for [`VISITOR_STALL`].
async fn write_visitor(
    visitor: &mut (impl AsyncWrite + Unpin),
    mut bytes: &[u8],
) -> std::io::Result<()> {
    while !bytes.is_empty() {
        let written = tokio::time::timeout(VISITOR_STALL, visitor.write(bytes)).await??;
        if written == 0 {
            return Err(std::io::ErrorKind::WriteZero.into());
        }
        bytes = &bytes[written..];
    }
    tokio::time::timeout(VISITOR_STALL, visitor.flush()).await?
}

/// First size of a splice buffer. Most exchanges are a few KiB, and zeroing two
/// full proxy buffers for each new connection is most of its CPU cost.
const SPLICE_START_SIZE: usize = 16 * 1024;

/// A read that filled the buffer is a bulk transfer: take the full proxy buffer.
fn grow_when_filled(buf: &mut Vec<u8>, read: usize) {
    let full = proxy_buffer_size();
    if read == buf.len() && read < full {
        buf.resize(full, 0);
    }
}

/// Rewrite one complete response head, whose lines may end with a bare LF.
pub(crate) fn rewrite_response_head(head: &[u8], inject: &[(String, String)]) -> Vec<u8> {
    let end = head.iter().rposition(|b| !matches!(b, b'\r' | b'\n'));
    rewrite_lines(&head[..end.map_or(0, |at| at + 1)], inject, |_| false)
}

/// Marks a configured header as a default: added only when the message does not
/// carry one of that name. Never valid in a header name.
pub(crate) const ONLY_IF_MISSING: char = '?';

/// Whether a header someone sent stands for the configured `name`. CGI and
/// WSGI backends read `X_Real_User` and `X-Real-User` as the same variable.
pub(crate) fn overrides(name: &str, sent: &[u8]) -> bool {
    let dash = |b: u8| {
        if b == b'_' {
            b'-'
        } else {
            b.to_ascii_lowercase()
        }
    };
    name.len() == sent.len() && name.bytes().map(dash).eq(sent.iter().map(|&b| dash(b)))
}

/// Rewrite an HTTP head, given without its final empty line: insert or override
/// the `inject` headers, leave out those named by `dropped`, keep the rest and
/// the first line. Operates on raw bytes (no lossy UTF-8 conversion), so values
/// with non-ASCII bytes survive intact.
pub(crate) fn rewrite_lines(
    region: &[u8],
    inject: &[(String, String)],
    dropped: impl Fn(&[u8]) -> bool,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(region.len() + 256);
    // A CR inside a line ends it for some backends, which would then see a
    // header this function did not. RFC 9112 §2.2: replace it with a space.
    let push_line = |out: &mut Vec<u8>, line: &[u8]| {
        let start = out.len();
        out.extend_from_slice(line);
        if memchr::memchr(b'\r', line).is_some() {
            for byte in &mut out[start..] {
                if *byte == b'\r' {
                    *byte = b' ';
                }
            }
        }
        out.extend_from_slice(b"\r\n");
    };
    // Split on LF and strip a trailing CR, so each piece is one header (or the
    // request line) with its line ending removed.
    let mut start = 0;
    let mut lines = memchr::memchr_iter(b'\n', region)
        .chain(std::iter::once(region.len()))
        .map(|end| {
            let line = &region[start..end];
            start = end + 1;
            trim_cr(line)
        });

    // Keep the request line intact.
    if let Some(request_line) = lines.next() {
        push_line(&mut out, request_line);
    }

    // Keep existing headers that are NOT overridden, and leave out the defaults
    // that the message already carries.
    let mut wanted = vec![true; inject.len()];
    for line in lines {
        if line.is_empty() {
            continue;
        }
        let mut keep = true;
        if let Some(colon) = memchr::memchr(b':', line) {
            let name = trim_ascii(&line[..colon]);
            if dropped(name) {
                continue;
            }
            for ((configured, _), wanted) in inject.iter().zip(&mut wanted) {
                match configured.strip_prefix(ONLY_IF_MISSING) {
                    Some(default) if default.as_bytes().eq_ignore_ascii_case(name) => {
                        *wanted = false
                    }
                    Some(_) => {}
                    None => keep &= !overrides(configured, name),
                }
            }
        }
        if keep {
            push_line(&mut out, line);
        }
    }

    // Append the injected headers, then close the header block.
    for ((name, value), _) in inject.iter().zip(wanted).filter(|(_, wanted)| *wanted) {
        out.extend_from_slice(name.trim_start_matches(ONLY_IF_MISSING).as_bytes());
        out.extend_from_slice(b": ");
        out.extend_from_slice(value.as_bytes());
        out.extend_from_slice(b"\r\n");
    }
    out.extend_from_slice(b"\r\n");
    out
}

/// Strip a single trailing `\r` from a line (the LF was already split off).
fn trim_cr(line: &[u8]) -> &[u8] {
    match line.split_last() {
        Some((b'\r', rest)) => rest,
        _ => line,
    }
}

/// Trim leading/trailing ASCII whitespace from a byte slice.
fn trim_ascii(mut s: &[u8]) -> &[u8] {
    while let [first, rest @ ..] = s {
        if first.is_ascii_whitespace() {
            s = rest;
        } else {
            break;
        }
    }
    while let [rest @ .., last] = s {
        if last.is_ascii_whitespace() {
            s = rest;
        } else {
            break;
        }
    }
    s
}

// ─── Logging context ──────────────────────────────────────────────────────────

/// Context for access logging (Phase 2).
pub struct LogContext {
    /// Optional access logger for HTTP request/response logging.
    pub logger: Option<Arc<crate::weblog::AccessLogger>>,
    /// Shared dropped-record counter for all loggers.
    pub dropped: Arc<std::sync::atomic::AtomicU64>,
}

// ─── Frontend handlers ────────────────────────────────────────────────────────

/// Handle one inbound HTTP connection on the vhost frontend port.
///
/// Reads the request head, extracts the subdomain from the Host header, and
/// relays the connection to the registered provider (with header injection if
/// configured). Returns a clean 502 when no provider is registered.
#[allow(clippy::too_many_arguments)]
pub async fn handle_http(
    mut stream: TcpStream,
    addr: SocketAddr,
    registry: &VhostRegistry,
    vhost_config: &Option<SharedVhostConfig>,
    mode: VhostMode,
    grx: std::sync::Arc<std::sync::atomic::AtomicU64>,
    gtx: std::sync::Arc<std::sync::atomic::AtomicU64>,
    log_ctx: LogContext,
    fast_link: Option<Arc<crate::fast_link::FastLink>>,
    admission: crate::limits::Admission,
    firewall: Option<Arc<Firewall>>,
) -> Result<()> {
    use tokio::time::timeout;

    let head = timeout(NETWORK_TIMEOUT, edge::read_request_head(&mut stream))
        .await
        .context("timed out reading HTTP request head")??;

    let host = extract_host_from_head(&head);
    let cfg = vhost_config.as_ref().map(|c| c.read().unwrap().clone());
    let ask = |kind, name: &str| {
        let target = Target::new(kind, name);
        firewall::admit(firewall.as_ref(), target, addr, cfg.as_ref(), &head)
    };
    // Fast link transfer (D17): only when enabled, on the head already read.
    // Plain HTTP: `serve` answers 308/403 itself (D9, HTTPS only).
    if let (Some(fast), Some(h)) = (fast_link.as_ref(), host) {
        if fast.matches_host(h) {
            let visit = match ask(Kind::FastLink, "") {
                Ok(visit) => visit,
                Err(status) => return send_refusal(stream, status).await,
            };
            let Some(permit) = admission.admit() else {
                return send_service_unavailable(stream).await;
            };
            serve_fast_link(fast, stream, head, addr, false, permit, visit).await;
            return Ok(());
        }
    }

    let base_domain = cfg.as_deref().map(|c| c.base_domain.as_str()).unwrap_or("");
    let sub = match host.and_then(|h| extract_subdomain(h, base_domain)) {
        Some(s) => s,
        None => {
            debug!(
                host = host.unwrap_or(""),
                "vhost http 502: no routable subdomain"
            );
            return send_bad_gateway(stream).await;
        }
    };

    // Single registry lookup: clone the entry out (pool + inject headers) so no
    // DashMap guard is held across the await in `relay_vhost`.
    let Some(entry) = registry.get(&sub).map(|e| Arc::clone(e.value())) else {
        // Unknown subdomain: use global mode for redirect decision (byte-identical to today).
        if mode.redirects_http() {
            let https_port = cfg.as_deref().map(|c| c.https_port).unwrap_or(443);
            // Reuse the head already read above; re-reading would block a real
            // (non-half-closing) client until the network timeout.
            edge::write_https_redirect(stream, &head, https_port, None).await?;
            return Ok(());
        }
        debug!(%sub, "vhost http 502: no provider registered");
        return send_bad_gateway(stream).await;
    };

    // Per-subdomain redirect decision: compute vhost capability and check entry policy.
    let vhost_capable = mode.serves_https();
    if should_redirect(entry.https_policy, mode, vhost_capable) {
        let https_port = cfg.as_deref().map(|c| c.https_port).unwrap_or(443);
        // Reuse the head already read above; re-reading would block a real
        // (non-half-closing) client until the network timeout.
        edge::write_https_redirect(stream, &head, https_port, None).await?;
        return Ok(());
    }

    let visit = match ask(Kind::Vhost, &sub) {
        Ok(visit) => visit,
        Err(status) => return send_refusal(stream, status).await,
    };
    let Some(_permit) = admission.admit() else {
        debug!(%sub, "vhost 503: max-conns reached");
        return send_service_unavailable(stream).await;
    };
    let forwarding = cfg.as_deref().map_or(
        Forwarding {
            https: false,
            trusted: false,
            enabled: true,
        },
        |cfg| cfg.forwarding(addr.ip(), false),
    );
    let relay = firewall::during(
        visit.clone().map(Visit::revoked),
        relay_vhost(
            stream,
            addr,
            &entry,
            head,
            grx,
            gtx,
            Arc::clone(&entry.active),
            &sub,
            base_domain,
            log_ctx,
            forwarding,
            visit,
        ),
    );
    relay.await.unwrap_or(Ok(()))
}

/// Hand a connection to the fast link service, which may pass it on to the task
/// of an upload: the firewall follows it there.
pub(crate) async fn serve_fast_link(
    fast: &Arc<crate::fast_link::FastLink>,
    stream: impl mux::Transport,
    head: Vec<u8>,
    peer: SocketAddr,
    secure: bool,
    permit: tokio::sync::OwnedSemaphorePermit,
    visit: Option<Arc<Visit>>,
) {
    let (peer, permit) = (Some(peer), Some(permit));
    match visit {
        Some(visit) => {
            let stream = visit.guard(stream);
            fast.serve(stream, head, peer, secure, permit).await
        }
        None => fast.serve(stream, head, peer, secure, permit).await,
    }
}

/// Handle one inbound HTTPS connection on the vhost frontend port.
///
/// Terminates TLS with the wildcard acceptor, then routes identically to
/// [`handle_http`] on the decrypted stream — same `Host`-header → subdomain
/// extraction against the configured base domain, same single registry lookup.
#[allow(clippy::too_many_arguments)]
pub async fn handle_https(
    stream: TcpStream,
    addr: SocketAddr,
    registry: &VhostRegistry,
    vhost_config: &Option<SharedVhostConfig>,
    vhost_tls: &Arc<RwLock<Option<Arc<TlsAcceptor>>>>,
    grx: std::sync::Arc<std::sync::atomic::AtomicU64>,
    gtx: std::sync::Arc<std::sync::atomic::AtomicU64>,
    log_ctx: LogContext,
    fast_link: Option<Arc<crate::fast_link::FastLink>>,
    admission: crate::limits::Admission,
    firewall: Option<Arc<Firewall>>,
) -> Result<()> {
    use tokio::time::timeout;

    let acceptor = vhost_tls.read().unwrap().clone();
    let acceptor = match acceptor {
        Some(a) => a,
        None => {
            warn!("HTTPS vhost connection but no TLS acceptor configured");
            return Ok(());
        }
    };

    // Bounded like the public edge (`edge.rs`): a peer that opens the connection
    // and never finishes the handshake would otherwise pin a descriptor forever.
    let mut tls_stream = timeout(
        crate::shared::TLS_HANDSHAKE_TIMEOUT,
        acceptor.accept(stream),
    )
    .await
    .context("TLS handshake timed out")?
    .context("TLS handshake failed")?;

    let head = timeout(NETWORK_TIMEOUT, read_head_async(&mut tls_stream))
        .await
        .context("timed out reading HTTPS request head")??;

    let host = extract_host_from_head(&head);
    let cfg = vhost_config.as_ref().map(|c| c.read().unwrap().clone());
    let ask = |kind, name: &str| {
        let target = Target::new(kind, name);
        firewall::admit(firewall.as_ref(), target, addr, cfg.as_ref(), &head)
    };
    // Fast link transfer (D17): only when enabled, on the head already read.
    if let (Some(fast), Some(h)) = (fast_link.as_ref(), host) {
        if fast.matches_host(h) {
            let visit = match ask(Kind::FastLink, "") {
                Ok(visit) => visit,
                Err(status) => return send_refusal(tls_stream, status).await,
            };
            let Some(permit) = admission.admit() else {
                return send_service_unavailable(tls_stream).await;
            };
            serve_fast_link(fast, tls_stream, head, addr, true, permit, visit).await;
            return Ok(());
        }
    }

    let base_domain = cfg.as_deref().map(|c| c.base_domain.as_str()).unwrap_or("");
    let sub = match host.and_then(|h| extract_subdomain(h, base_domain)) {
        Some(s) => s,
        None => {
            debug!(
                host = host.unwrap_or(""),
                "vhost https 502: no routable subdomain"
            );
            return send_bad_gateway(tls_stream).await;
        }
    };

    let Some(entry) = registry.get(&sub).map(|e| Arc::clone(e.value())) else {
        debug!(%sub, "vhost https 502: no provider registered");
        return send_bad_gateway(tls_stream).await;
    };

    let visit = match ask(Kind::Vhost, &sub) {
        Ok(visit) => visit,
        Err(status) => return send_refusal(tls_stream, status).await,
    };
    let Some(_permit) = admission.admit() else {
        debug!(%sub, "vhost 503: max-conns reached");
        return send_service_unavailable(tls_stream).await;
    };
    let forwarding = cfg.as_deref().map_or(
        Forwarding {
            https: true,
            trusted: false,
            enabled: true,
        },
        |cfg| cfg.forwarding(addr.ip(), true),
    );
    let relay = firewall::during(
        visit.clone().map(Visit::revoked),
        relay_vhost(
            tls_stream,
            addr,
            &entry,
            head,
            grx,
            gtx,
            Arc::clone(&entry.active),
            &sub,
            base_domain,
            log_ctx,
            forwarding,
            visit,
        ),
    );
    relay.await.unwrap_or(Ok(()))
}

/// Read up to `\r\n\r\n` from any `AsyncRead + Unpin` stream, capped at 16 KiB.
pub(crate) async fn read_head_async<S: AsyncRead + Unpin>(stream: &mut S) -> Result<Vec<u8>> {
    use tokio::io::AsyncReadExt;
    const MAX: usize = 16 * 1024;
    let mut buf = Vec::with_capacity(512);
    let mut chunk = [0u8; 512];
    loop {
        let n = stream.read(&mut chunk).await?;
        if n == 0 {
            break;
        }
        // Scan only the newly-read region (plus 3 bytes of overlap) for the
        // terminator instead of re-scanning the whole buffer each iteration.
        let scan_from = buf.len().saturating_sub(3);
        buf.extend_from_slice(&chunk[..n]);
        if head_len(&buf[scan_from..]).is_some() || buf.len() >= MAX {
            break;
        }
    }
    Ok(buf)
}

/// Length of the first head in `buf`, terminator included, if it is complete.
pub(crate) fn head_len(buf: &[u8]) -> Option<usize> {
    buf.windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|at| at + 4)
}

/// Refuse a request with `status` and close. The peer may still be sending its
/// body, so close with a FIN and drain: a reset would discard the answer.
pub(crate) async fn send_refusal<S: AsyncRead + AsyncWrite + Unpin>(
    mut stream: S,
    status: &str,
) -> Result<()> {
    let _ = stream.write_all(refusal(status).as_bytes()).await;
    let _ = stream.shutdown().await;
    let _ = tokio::time::timeout(NETWORK_TIMEOUT, discard(&mut stream)).await;
    Ok(())
}

/// An empty response with `status` that ends the connection.
fn refusal(status: &str) -> String {
    format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
}

/// Send an empty response with `status` and close.
async fn send_status<S: AsyncWrite + Unpin>(mut stream: S, status: &str) -> Result<()> {
    let _ = stream.write_all(refusal(status).as_bytes()).await;
    let _ = stream.shutdown().await;
    Ok(())
}

/// Send a minimal 502 Bad Gateway response and close. Generic over the stream so
/// both the plain HTTP and TLS-terminated HTTPS paths share one implementation.
async fn send_bad_gateway<S: AsyncWrite + Unpin>(mut stream: S) -> Result<()> {
    let _ = stream
        .write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
        .await;
    let _ = stream.shutdown().await;
    Ok(())
}

/// Send a minimal 503 Service Unavailable response and close. Used when the
/// `--max-conns` bound is hit, so the client gets a clean signal instead of a
/// silent reset.
pub(crate) async fn send_service_unavailable<S: AsyncWrite + Unpin>(mut stream: S) -> Result<()> {
    let _ = stream
        .write_all(
            b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        )
        .await;
    let _ = stream.shutdown().await;
    Ok(())
}

/// Extract the Host header value from a raw HTTP request head.
///
/// `head` is whatever the head reader returned, which routinely carries the
/// first body bytes read together with the headers; only the bytes before
/// the blank line are parsed. Decoding the whole buffer made any binary body
/// in the same read (a small `curl -T`, a multipart upload) fail UTF-8 and
/// the request 502 as "no routable subdomain"; scanning past the blank line
/// would also let a body line pose as a `Host` header.
pub(crate) fn extract_host_from_head(head: &[u8]) -> Option<&str> {
    let end = head
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .unwrap_or(head.len());
    let text = std::str::from_utf8(&head[..end]).ok()?;
    for line in text.lines().skip(1) {
        if line.is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            if name.trim().eq_ignore_ascii_case("host") {
                return Some(value.trim());
            }
        }
    }
    None
}

// ─── Hot-reload task ──────────────────────────────────────────────────────────

/// Poll the vhost config + cert/key files every 2 s.
///
/// On a `vhost.yml` change the config is re-parsed, `overrides` are applied over
/// it again, and the result is hot-swapped. On a cert/key
/// change — whether the file *contents* changed (mtime) or the config repointed to
/// a different file (path) — the TLS acceptor is atomically swapped so in-flight
/// connections are unaffected.
///
/// The frontend listener set (mode + ports) is bound once at startup and cannot be
/// changed without a restart; a reload that implies a different set is applied to
/// the config but logged as a warning so the operator knows a restart is needed.
pub async fn run_reload_task(
    vhost_config: Option<SharedVhostConfig>,
    vhost_tls: Arc<RwLock<Option<Arc<TlsAcceptor>>>>,
    config_path: Option<PathBuf>,
    overrides: VhostOverrides,
) {
    let Some(cfg_lock) = vhost_config else {
        return;
    };

    // Snapshot the startup config. The bound listener set (mode + ports) is fixed
    // for the life of the process, so a reload that changes it needs a restart.
    let (mut cert_path, mut key_path, bound_mode, bound_http_port, bound_https_port) = {
        let cfg = cfg_lock.read().unwrap().clone();
        (
            cfg.cert_file.clone(),
            cfg.key_file.clone(),
            resolve_mode(&cfg, cert_present(&cfg)).unwrap_or(VhostMode::Http),
            cfg.http_port,
            cfg.https_port,
        )
    };
    let mut cert_mtime = mtime_of(cert_path.as_deref());
    let mut key_mtime = mtime_of(key_path.as_deref());
    let mut cfg_mtime = mtime_of(config_path.as_deref());

    let mut ticker = interval(Duration::from_secs(2));
    ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
    ticker.tick().await; // skip first immediate tick

    loop {
        ticker.tick().await;

        // Reload vhost.yml if it changed.
        if let Some(ref path) = config_path {
            let new_cfg_mtime = mtime_of(Some(path.as_path()));
            if new_cfg_mtime != cfg_mtime {
                cfg_mtime = new_cfg_mtime;
                match std::fs::read_to_string(path) {
                    Ok(yaml) => match parse_config(&yaml) {
                        Ok(mut new_cfg) => {
                            overrides.apply(&mut new_cfg);
                            if new_cfg.base_domain.trim().is_empty() {
                                warn!("vhost config reload has no base domain; keeping old config");
                                continue;
                            }
                            let new_cert = new_cfg.cert_file.clone();
                            let new_key = new_cfg.key_file.clone();
                            let paths_changed = new_cert != cert_path || new_key != key_path;

                            // Warn (don't fail) when the reload implies a listener set
                            // the running process can't honor without a restart.
                            let new_mode = resolve_mode(&new_cfg, cert_present(&new_cfg))
                                .unwrap_or(VhostMode::Http);
                            if new_mode != bound_mode {
                                warn!(
                                    ?bound_mode, ?new_mode,
                                    "vhost mode changed in config; restart required to (un)bind frontend listeners"
                                );
                            }
                            if new_cfg.http_port != bound_http_port
                                || new_cfg.https_port != bound_https_port
                            {
                                warn!(
                                    "vhost frontend port changed in config; restart required to rebind listeners"
                                );
                            }

                            cert_path = new_cert;
                            key_path = new_key;
                            *cfg_lock.write().unwrap() = Arc::new(new_cfg);
                            info!("vhost config reloaded");

                            // When the cert/key *paths* changed, force a TLS reload:
                            // resetting the tracked mtimes makes the block below fire
                            // even if the new file's own mtime happens to match.
                            if paths_changed {
                                cert_mtime = None;
                                key_mtime = None;
                            }
                        }
                        Err(err) => warn!(%err, "vhost config reload failed; keeping old config"),
                    },
                    Err(err) => warn!(%err, "vhost config read failed; keeping old config"),
                }
            }
        }

        // Reload TLS cert/key if either changed (content mtime, or forced above).
        let new_cert_mtime = mtime_of(cert_path.as_deref());
        let new_key_mtime = mtime_of(key_path.as_deref());
        if new_cert_mtime != cert_mtime || new_key_mtime != key_mtime {
            let cfg = cfg_lock.read().unwrap().clone();
            if let (Some(cert), Some(key)) = (cfg.cert_file.as_ref(), cfg.key_file.as_ref()) {
                match transport::load_server_tls(
                    cert.to_str().unwrap_or_default(),
                    key.to_str().unwrap_or_default(),
                ) {
                    Ok(new_acceptor) => {
                        *vhost_tls.write().unwrap() = Some(Arc::new(new_acceptor));
                        cert_mtime = new_cert_mtime;
                        key_mtime = new_key_mtime;
                        info!("vhost TLS certificate reloaded");
                    }
                    Err(err) => warn!(%err, "vhost TLS reload failed; keeping old cert"),
                }
            } else {
                // No cert/key in the current config: record the mtimes so we don't
                // retry the (impossible) reload on every tick.
                cert_mtime = new_cert_mtime;
                key_mtime = new_key_mtime;
            }
        }
    }
}

fn mtime_of(path: Option<&std::path::Path>) -> Option<std::time::SystemTime> {
    path.and_then(|p| std::fs::metadata(p).and_then(|m| m.modified()).ok())
}

// ─── Tests ────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    // ── extract_subdomain ──────────────────────────────────────────────────

    #[test]
    fn an_empty_reservation_key_is_rejected() {
        let yaml =
            "base_domain: a.b\nreservations:\n  - client_id: c\n    subdomain: s\n    key: \"\"\n";
        let error = parse_config(yaml).unwrap_err();
        assert!(error.to_string().contains("empty key"), "{error}");
    }

    /// Whoever the label is reserved for and whether it needs a key are the same
    /// question, so they must agree on the spelling of the label.
    #[test]
    fn a_keyed_reservation_is_found_in_any_letter_case() {
        let cfg = parse_config(
            "base_domain: a.b\nreservations:\n  - client_id: c\n    subdomain: MyApp\n    key: a-long-enough-test-key\n",
        )
        .unwrap();
        for label in ["myapp", "MyApp", "MYAPP"] {
            assert!(reservation_key(&cfg, label).is_some(), "{label}");
            assert!(matches!(
                resolve_route(&cfg, label, "someone-else"),
                RouteDecision::Reject { .. }
            ));
        }
        assert!(reservation_key(&cfg, "other").is_none());
    }

    #[test]
    fn extract_subdomain_basic() {
        assert_eq!(
            extract_subdomain("mysub.bore.example.com", "bore.example.com"),
            Some("mysub".to_string())
        );
    }

    #[test]
    fn extract_subdomain_strips_port() {
        assert_eq!(
            extract_subdomain("mysub.bore.example.com:443", "bore.example.com"),
            Some("mysub".to_string())
        );
    }

    #[test]
    fn extract_subdomain_case_insensitive() {
        assert_eq!(
            extract_subdomain("MySub.Bore.Example.Com", "bore.example.com"),
            Some("mysub".to_string())
        );
    }

    // ── extract_host_from_head ─────────────────────────────────────────────

    #[test]
    fn extract_host_ignores_the_body_read_with_the_head() {
        // A binary body prefix read together with the head (not UTF-8).
        let mut req =
            b"PUT /f.bin HTTP/1.1\r\nHost: fast.bore.tld\r\nContent-Length: 4\r\n\r\n".to_vec();
        req.extend_from_slice(&[0xff, 0xfe, 0x00, 0x80]);
        assert_eq!(extract_host_from_head(&req), Some("fast.bore.tld"));

        // A body line never poses as the Host header.
        let req = b"POST / HTTP/1.1\r\nContent-Length: 20\r\n\r\nHost: evil.bore.tld\r\n";
        assert_eq!(extract_host_from_head(req), None);

        // A head still arriving (no blank line yet) parses what is there.
        let req = b"GET / HTTP/1.1\r\nHost: app.bore.tld\r\n";
        assert_eq!(extract_host_from_head(req), Some("app.bore.tld"));
    }

    // ── reserved_label_reason ──────────────────────────────────────────────

    #[test]
    fn reserved_label_reason_is_case_insensitive_and_empty_when_unset() {
        let reserved: ReservedVhostLabel = Arc::new(std::sync::OnceLock::new());
        // Unset: never reserved, whatever the label.
        assert_eq!(reserved_label_reason("fast", &reserved), None);

        reserved.set("Fast".to_string()).unwrap();
        assert_eq!(
            reserved_label_reason("fast", &reserved),
            Some("subdomain 'fast' is reserved for the fast link transfer service".to_string())
        );
        assert_eq!(
            reserved_label_reason("FAST", &reserved),
            Some("subdomain 'FAST' is reserved for the fast link transfer service".to_string())
        );
        assert_eq!(reserved_label_reason("other", &reserved), None);
    }

    #[test]
    fn extract_subdomain_wrong_base_domain() {
        assert_eq!(
            extract_subdomain("mysub.other.example.com", "bore.example.com"),
            None
        );
    }

    #[test]
    fn extract_subdomain_nested_label_rejected() {
        assert_eq!(
            extract_subdomain("a.b.bore.example.com", "bore.example.com"),
            None
        );
    }

    #[test]
    fn extract_subdomain_empty_label() {
        assert_eq!(
            extract_subdomain(".bore.example.com", "bore.example.com"),
            None
        );
    }

    #[test]
    fn extract_subdomain_illegal_underscore() {
        assert_eq!(
            extract_subdomain("my_sub.bore.example.com", "bore.example.com"),
            None
        );
    }

    #[test]
    fn extract_subdomain_leading_hyphen() {
        assert_eq!(
            extract_subdomain("-sub.bore.example.com", "bore.example.com"),
            None
        );
    }

    #[test]
    fn extract_subdomain_trailing_hyphen() {
        assert_eq!(
            extract_subdomain("sub-.bore.example.com", "bore.example.com"),
            None
        );
    }

    // ── parse_config ──────────────────────────────────────────────────────

    #[test]
    fn parse_config_full() {
        let yaml = r#"
base_domain: bore.example.com
mode: both
http_port: 8080
https_port: 8443
cert_file: /etc/ssl/cert.pem
key_file: /etc/ssl/key.pem
default_headers:
  X-Forwarded-By: bore
reservations:
  - client_id: client-a
    subdomain: myapp
    headers:
      X-App: myapp
"#;
        let cfg = parse_config(yaml).unwrap();
        assert_eq!(cfg.base_domain, "bore.example.com");
        assert_eq!(cfg.mode, VhostModeCfg::Both);
        assert_eq!(cfg.http_port, 8080);
        assert_eq!(cfg.https_port, 8443);
        assert_eq!(cfg.reservations.len(), 1);
        assert_eq!(cfg.reservations[0].client_id, "client-a");
        assert_eq!(cfg.default_headers.get("X-Forwarded-By").unwrap(), "bore");
    }

    #[test]
    fn parse_config_minimal_defaults() {
        let yaml = "base_domain: bore.example.com\n";
        let cfg = parse_config(yaml).unwrap();
        assert_eq!(cfg.http_port, 80);
        assert_eq!(cfg.https_port, 443);
        assert!(cfg.cert_file.is_none());
        assert!(cfg.reservations.is_empty());
        assert_eq!(cfg.mode, VhostModeCfg::Auto);
    }

    #[test]
    fn parse_config_unknown_mode_errors() {
        let yaml = "base_domain: x.com\nmode: foobar\n";
        assert!(parse_config(yaml).is_err());
    }

    // ── resolve_route ─────────────────────────────────────────────────────

    fn cfg_with_reservation(client_id: &str, subdomain: &str) -> VhostConfig {
        let yaml = format!(
            "base_domain: bore.example.com\nreservations:\n  - client_id: {client_id}\n    subdomain: {subdomain}\n"
        );
        parse_config(&yaml).unwrap()
    }

    #[test]
    fn resolve_route_reserved_matching_accepts() {
        let cfg = cfg_with_reservation("client-a", "myapp");
        assert!(matches!(
            resolve_route(&cfg, "myapp", "client-a"),
            RouteDecision::Accept { .. }
        ));
    }

    #[test]
    fn resolve_route_reserved_other_id_rejects() {
        let cfg = cfg_with_reservation("client-a", "myapp");
        assert!(matches!(
            resolve_route(&cfg, "myapp", "client-b"),
            RouteDecision::Reject { .. }
        ));
    }

    #[test]
    fn resolve_route_unreserved_accepts() {
        let cfg = parse_config("base_domain: bore.example.com\n").unwrap();
        assert!(matches!(
            resolve_route(&cfg, "anysub", "anyone"),
            RouteDecision::Accept { .. }
        ));
    }

    // ── merge_headers ─────────────────────────────────────────────────────

    #[test]
    fn merge_headers_per_sub_overrides_default() {
        let defaults: BTreeMap<String, String> = [("X-A".to_string(), "default".to_string())]
            .into_iter()
            .collect();
        let per_sub: BTreeMap<String, String> = [("X-A".to_string(), "override".to_string())]
            .into_iter()
            .collect();
        let merged = merge_headers(&defaults, &per_sub);
        assert_eq!(merged, vec![("X-A".to_string(), "override".to_string())]);
    }

    #[test]
    fn merge_headers_disjoint_union() {
        let defaults: BTreeMap<String, String> =
            [("X-A".to_string(), "a".to_string())].into_iter().collect();
        let per_sub: BTreeMap<String, String> =
            [("X-B".to_string(), "b".to_string())].into_iter().collect();
        let merged = merge_headers(&defaults, &per_sub);
        assert_eq!(merged.len(), 2);
    }

    // ── resolve_mode ──────────────────────────────────────────────────────

    fn cfg_mode(mode: VhostModeCfg) -> VhostConfig {
        VhostConfig {
            base_domain: "bore.example.com".to_string(),
            mode,
            http_port: 80,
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

    #[test]
    fn resolve_mode_no_cert_forces_http() {
        let cfg = cfg_mode(VhostModeCfg::Auto);
        assert_eq!(resolve_mode(&cfg, false).unwrap(), VhostMode::Http);
    }

    #[test]
    fn resolve_mode_https_no_cert_errors() {
        let cfg = cfg_mode(VhostModeCfg::Https);
        assert!(resolve_mode(&cfg, false).is_err());
    }

    #[test]
    fn resolve_mode_both_no_cert_errors() {
        let cfg = cfg_mode(VhostModeCfg::Both);
        assert!(resolve_mode(&cfg, false).is_err());
    }

    #[test]
    fn resolve_mode_redirect_https_no_cert_errors() {
        let cfg = cfg_mode(VhostModeCfg::RedirectHttps);
        assert!(resolve_mode(&cfg, false).is_err());
    }

    #[test]
    fn resolve_mode_https_with_cert() {
        let cfg = cfg_mode(VhostModeCfg::Https);
        assert_eq!(resolve_mode(&cfg, true).unwrap(), VhostMode::Https);
    }

    #[test]
    fn resolve_mode_auto_with_cert_returns_both() {
        let cfg = cfg_mode(VhostModeCfg::Auto);
        assert_eq!(resolve_mode(&cfg, true).unwrap(), VhostMode::Both);
    }

    // ── public_urls ───────────────────────────────────────────────────────

    #[test]
    fn public_urls_http_default_port_no_suffix() {
        let (http, https) = public_urls("myapp", "bore.example.com", VhostMode::Http, 80, 443);
        assert_eq!(http, Some("http://myapp.bore.example.com".to_string()));
        assert_eq!(https, None);
    }

    #[test]
    fn public_urls_https_default_port_no_suffix() {
        let (http, https) = public_urls("myapp", "bore.example.com", VhostMode::Https, 80, 443);
        assert_eq!(http, None);
        assert_eq!(https, Some("https://myapp.bore.example.com".to_string()));
    }

    #[test]
    fn public_urls_non_default_ports_include_port() {
        let (http, https) = public_urls("myapp", "bore.example.com", VhostMode::Both, 8080, 8443);
        assert_eq!(http, Some("http://myapp.bore.example.com:8080".to_string()));
        assert_eq!(
            https,
            Some("https://myapp.bore.example.com:8443".to_string())
        );
    }

    #[test]
    fn public_urls_redirect_mode_no_http_url() {
        let (http, https) = public_urls(
            "myapp",
            "bore.example.com",
            VhostMode::RedirectHttps,
            80,
            443,
        );
        assert_eq!(http, None);
        assert_eq!(https, Some("https://myapp.bore.example.com".to_string()));
    }

    // ── rewrite_head ──────────────────────────────────────────────────────

    fn inject(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    /// How a visitor connected, in tests that do not care.
    const DIRECT: Forwarding = Forwarding {
        https: false,
        trusted: false,
        enabled: false,
    };

    const TEST_HEAD: &[u8] = b"GET / HTTP/1.1\r\nHost: sub.example.com\r\n\r\n";

    fn test_rules() -> RequestRules {
        let visitor = IpAddr::from([127, 0, 0, 1]);
        RequestRules::new(
            "sub.example.com".into(),
            "sub.example.com",
            &[],
            visitor,
            DIRECT,
        )
    }

    /// Relay a connection whose first head is `head` in the background: the
    /// visitor's end, the backend's end and the task.
    fn relayed(
        head: &[u8],
        buffer: usize,
    ) -> (
        tokio::io::DuplexStream,
        tokio::io::DuplexStream,
        tokio::task::JoinHandle<Result<()>>,
    ) {
        let (visitor, public) = tokio::io::duplex(buffer);
        let (provider, backend) = tokio::io::duplex(buffer);
        let head = head.to_vec();
        let task = tokio::spawn(async move {
            relay_exchange(public, provider, &test_rules(), &[], head).await
        });
        (visitor, backend, task)
    }

    async fn expect(stream: &mut (impl AsyncRead + Unpin), expected: &[u8]) {
        let mut got = vec![0; expected.len()];
        stream.read_exact(&mut got).await.unwrap();
        assert_eq!(
            String::from_utf8_lossy(&got),
            String::from_utf8_lossy(expected)
        );
    }

    async fn rest(stream: &mut (impl AsyncRead + Unpin)) -> String {
        let mut got = Vec::new();
        stream.read_to_end(&mut got).await.unwrap();
        String::from_utf8_lossy(&got).into_owned()
    }

    const OK: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok";

    /// The splice buffers start small and grow on a bulk transfer: nothing may
    /// be lost or reordered across the change of size, in either direction.
    #[tokio::test]
    async fn bulk_bodies_cross_the_relay_intact() {
        let payload: Vec<u8> = (0..3 * 1024 * 1024u32).map(|i| (i % 251) as u8).collect();
        let length = payload.len();
        let head =
            format!("POST / HTTP/1.1\r\nHost: sub.example.com\r\nContent-Length: {length}\r\n\r\n");
        let (visitor, backend, _task) = relayed(head.as_bytes(), 1 << 20);
        let (mut visitor_read, mut visitor_write) = tokio::io::split(visitor);
        let (mut backend_read, mut backend_write) = tokio::io::split(backend);
        let upload = payload.clone();
        tokio::spawn(async move { visitor_write.write_all(&upload).await });
        expect(&mut backend_read, head.as_bytes()).await;
        let mut got = vec![0; length];
        backend_read.read_exact(&mut got).await.unwrap();
        assert!(got == payload, "upload altered");

        let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {length}\r\n\r\n");
        let download = [head.as_bytes(), &payload].concat();
        tokio::spawn(async move { backend_write.write_all(&download).await });
        expect(&mut visitor_read, head.as_bytes()).await;
        visitor_read.read_exact(&mut got).await.unwrap();
        assert!(got == payload, "download altered");
    }

    /// A refused request gets its own answer, after the answer to the one before
    /// it, and the backend never learns about it.
    #[tokio::test(start_paused = true)]
    async fn a_refused_request_is_answered_in_turn() {
        let (mut visitor, mut backend, task) = relayed(TEST_HEAD, 4096);
        visitor
            .write_all(b"GET /x HTTP/1.1\r\nHost: evil.test\r\n\r\n")
            .await
            .unwrap();
        expect(&mut backend, TEST_HEAD).await;
        tokio::time::sleep(Duration::from_secs(30)).await;
        backend.write_all(OK).await.unwrap();
        expect(&mut visitor, OK).await;
        assert_eq!(
            rest(&mut visitor).await,
            "HTTP/1.1 421 Misdirected Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        );
        task.await.unwrap().unwrap();
        assert_eq!(rest(&mut backend).await, "");
    }

    /// Once the backend is done, a visitor that never closes is let go: it used
    /// to keep its `--max-conns` slot for as long as it liked.
    #[tokio::test(start_paused = true)]
    async fn a_visitor_that_does_not_close_is_let_go() {
        let (mut visitor, mut backend, task) = relayed(TEST_HEAD, 4096);
        expect(&mut backend, TEST_HEAD).await;
        backend.write_all(OK).await.unwrap();
        drop(backend);
        expect(&mut visitor, OK).await;
        let started = TokioInstant::now();
        task.await.unwrap().unwrap();
        assert_eq!(started.elapsed(), LINGER);
    }

    #[tokio::test(start_paused = true)]
    async fn a_visitor_that_takes_nothing_is_let_go() {
        let (visitor, mut backend, task) = relayed(TEST_HEAD, 256);
        expect(&mut backend, TEST_HEAD).await;
        let started = TokioInstant::now();
        let sent = tokio::spawn(async move {
            let head = b"HTTP/1.1 200 OK\r\nContent-Length: 1000000\r\n\r\n";
            backend.write_all(head).await?;
            backend.write_all(&vec![0; 1_000_000]).await
        });
        task.await.unwrap().unwrap();
        assert_eq!(started.elapsed(), VISITOR_STALL);
        assert!(sent.await.unwrap().is_err());
        drop(visitor);
    }

    /// Between requests, or in the middle of one.
    #[tokio::test(start_paused = true)]
    async fn a_visitor_that_goes_silent_is_let_go() {
        for next in [
            "",
            "GET /",
            "POST / HTTP/1.1\r\nHost: sub.example.com\r\nContent-Length: 9\r\n\r\nabc",
        ] {
            let (mut visitor, mut backend, task) = relayed(TEST_HEAD, 4096);
            expect(&mut backend, TEST_HEAD).await;
            // The clock starts when the last response ends, not when the last
            // request did.
            tokio::time::sleep(VISITOR_STALL * 2).await;
            backend.write_all(OK).await.unwrap();
            expect(&mut visitor, OK).await;
            visitor.write_all(next.as_bytes()).await.unwrap();
            let started = TokioInstant::now();
            task.await.unwrap().unwrap();
            assert_eq!(started.elapsed(), VISITOR_STALL, "{next:?}");
        }
    }

    /// A slow answer, a stream of events and a WebSocket may all be silent for
    /// much longer than a visitor may be.
    #[tokio::test(start_paused = true)]
    async fn a_silent_backend_is_waited_for() {
        const UPGRADE: &[u8] =
            b"GET /ws HTTP/1.1\r\nHost: sub.example.com\r\nUpgrade: websocket\r\n\r\n";
        const EVENTS: &[u8] = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n1\r\na\r\n";
        const SWITCH: &[u8] = b"HTTP/1.1 101 Switching Protocols\r\n\r\n";
        for (request, response) in [(TEST_HEAD, OK), (TEST_HEAD, EVENTS), (UPGRADE, SWITCH)] {
            let (mut visitor, mut backend, task) = relayed(request, 4096);
            expect(&mut backend, request).await;
            tokio::time::sleep(VISITOR_STALL * 3).await;
            backend.write_all(response).await.unwrap();
            expect(&mut visitor, response).await;
            if response == OK {
                continue;
            }
            tokio::time::sleep(VISITOR_STALL * 3).await;
            assert!(!task.is_finished());
            backend.write_all(b"1\r\nb\r\n").await.unwrap();
            expect(&mut visitor, b"1\r\nb\r\n").await;
            if response == SWITCH {
                visitor.write_all(b"\x81\x00not http").await.unwrap();
                expect(&mut backend, b"\x81\x00not http").await;
            }
        }
    }

    /// A visitor that half-closes after its request still gets the answer, and
    /// the connection ends with it even if the backend would keep it open.
    #[tokio::test(start_paused = true)]
    async fn a_half_closed_visitor_gets_its_answer() {
        let (mut visitor, mut backend, task) = relayed(TEST_HEAD, 4096);
        visitor.shutdown().await.unwrap();
        assert_eq!(rest(&mut backend).await.as_bytes(), TEST_HEAD);
        backend.write_all(OK).await.unwrap();
        assert_eq!(rest(&mut visitor).await.as_bytes(), OK);
        task.await.unwrap().unwrap();
    }

    /// A backend that answers without reading the whole upload, and leaves: the
    /// answer is delivered.
    #[tokio::test(start_paused = true)]
    async fn an_early_answer_to_an_upload_is_delivered() {
        let head = b"POST / HTTP/1.1\r\nHost: sub.example.com\r\nContent-Length: 999999\r\n\r\n";
        let (visitor, mut backend, task) = relayed(head, 1024);
        let (mut read, mut write) = tokio::io::split(visitor);
        tokio::spawn(async move { write.write_all(&vec![0; 999_999]).await });
        expect(&mut backend, head).await;
        backend.write_all(OK).await.unwrap();
        drop(backend);
        assert_eq!(rest(&mut read).await.as_bytes(), OK);
        task.await.unwrap().unwrap();
    }

    #[test]
    fn trusted_proxies_are_addresses_or_networks() {
        let cfg = parse_config(
            "base_domain: a.b\ntrusted_proxies: [10.1.0.0/16, '2001:db8::/32', 192.0.2.9, '::/0']\n",
        )
        .unwrap();
        let trusts = |proxies: &[TrustedProxy], ip: &str| {
            let ip = ip.parse().unwrap();
            proxies.iter().any(|proxy| proxy.contains(ip))
        };
        let listed = &cfg.trusted_proxies[..3];
        for ip in [
            "10.1.255.1",
            "::ffff:10.1.0.1",
            "2001:db8:1::1",
            "192.0.2.9",
        ] {
            assert!(trusts(listed, ip), "{ip}");
        }
        for ip in ["10.2.0.1", "2001:db9::1", "192.0.2.8", "::1"] {
            assert!(!trusts(listed, ip), "{ip}");
        }
        assert!(trusts(&cfg.trusted_proxies[3..], "203.0.113.1"));
        for bad in ["10.0.0.0/33", "10.0.0.0/", "host", "::/129"] {
            let yaml = format!("base_domain: a.b\ntrusted_proxies: ['{bad}']\n");
            assert!(parse_config(&yaml).is_err(), "{bad}");
        }
    }

    /// Rewrite one complete head, in tests that only set headers.
    fn rewrite_head(head: &[u8], inject: &[(String, String)]) -> Vec<u8> {
        rewrite_lines(head.strip_suffix(b"\r\n\r\n").unwrap(), inject, |_| false)
    }

    /// Every spelling some backend reads as the injected header is dropped, or
    /// the visitor's own value would win.
    #[test]
    fn rewrite_head_drops_every_spelling_of_an_injected_header() {
        for sent in [
            "x-real-user: root",
            "X_Real_User: root",
            "X-Real-User : root",
            " X-Real-User: root",
        ] {
            let head = format!("GET / HTTP/1.1\r\nHost: sub.example.com\r\n{sent}\r\n\r\n");
            assert_eq!(
                String::from_utf8(rewrite_head(
                    head.as_bytes(),
                    &inject(&[("X-Real-User", "me")])
                ))
                .unwrap(),
                "GET / HTTP/1.1\r\nHost: sub.example.com\r\nX-Real-User: me\r\n\r\n",
                "{sent:?}"
            );
        }
        // A lone CR ends the line for some parsers: it must not reach them.
        let head = b"GET / HTTP/1.1\r\nA: b\rX-Real-User: root\r\n\r\n";
        assert_eq!(
            rewrite_head(head, &inject(&[("X-Real-User", "me")])),
            b"GET / HTTP/1.1\r\nA: b X-Real-User: root\r\nX-Real-User: me\r\n\r\n"
        );
    }

    /// `?Name` fills a gap; it never replaces what the application chose.
    #[test]
    fn a_default_header_is_added_only_when_missing() {
        let csp = inject(&[
            ("?Content-Security-Policy", "object-src 'none'"),
            ("X-T", "1"),
        ]);
        assert_eq!(
            rewrite_response_head(b"HTTP/1.1 200 OK\r\nX-T: 0\r\n\r\n", &csp),
            b"HTTP/1.1 200 OK\r\nContent-Security-Policy: object-src 'none'\r\nX-T: 1\r\n\r\n"
        );
        let own = b"HTTP/1.1 200 OK\r\ncontent-security-policy: default-src 'none'\r\n\r\n";
        assert_eq!(
            rewrite_response_head(own, &csp),
            b"HTTP/1.1 200 OK\r\ncontent-security-policy: default-src 'none'\r\nX-T: 1\r\n\r\n"
        );
    }

    /// One reservation may turn a default into an override, or back.
    #[test]
    fn a_default_and_an_override_of_one_header_are_merged() {
        let map = |pairs: &[(&str, &str)]| -> BTreeMap<String, String> {
            inject(pairs).into_iter().collect()
        };
        assert_eq!(
            merge_headers(&map(&[("?X-A", "1"), ("X-B", "1")]), &map(&[("x-a", "2")])),
            inject(&[("X-B", "1"), ("x-a", "2")])
        );
        assert_eq!(
            merge_headers(&map(&[("X-A", "1")]), &map(&[("?X-A", "2")])),
            inject(&[("?X-A", "2")])
        );
    }

    /// The error is logged on every failed reload, and the lines around the
    /// mistake can hold a key.
    #[test]
    fn a_config_error_does_not_quote_the_file() {
        let error = parse_config(
            "base_domain: a.b\nreservations:\n  - client_id: [x]\n    subdomain: s\n    key: top-secret-key-0123\n",
        )
        .unwrap_err();
        let text = format!("{error:?} {error:#}");
        assert!(!text.contains("top-secret"), "{text}");
        assert!(text.contains("line 3"), "{text}");
    }

    #[test]
    fn rewrite_head_overrides_named_header_case_insensitively() {
        let head = b"GET / HTTP/1.1\r\nHost: a\r\nX-A: old\r\n\r\n";
        let out = rewrite_head(head, &inject(&[("x-a", "new")]));
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.contains("x-a: new\r\n"),
            "override must be injected: {text}"
        );
        assert!(
            !text.contains("X-A: old"),
            "old value must be dropped: {text}"
        );
        assert!(text.contains("Host: a\r\n"), "unrelated header kept");
    }

    #[test]
    fn rewrite_head_preserves_non_ascii_header_bytes() {
        // Raw-byte processing must not mangle non-ASCII header values.
        let head = b"GET / HTTP/1.1\r\nX-Name: caf\xC3\xA9\r\n\r\n";
        let out = rewrite_head(head, &inject(&[("X-Inj", "1")]));
        // The café bytes (0xC3 0xA9) must appear untouched.
        assert!(
            out.windows(2).any(|w| w == [0xC3, 0xA9]),
            "non-ascii bytes survive"
        );
    }

    // ── clamp_direct_carriers (VH-2) ──────────────────────────────────────

    #[cfg(feature = "udp")]
    #[test]
    fn clamp_direct_carriers_caps_at_max() {
        let max = MAX_DIRECT_CARRIERS as u16;
        assert_eq!(clamp_direct_carriers(0), 1, "zero floors to one");
        assert_eq!(clamp_direct_carriers(1), 1);
        assert_eq!(clamp_direct_carriers(16), 16, "under cap is unchanged");
        assert_eq!(clamp_direct_carriers(max), max);
        // Above the server's per-subdomain cap: must clamp so surplus carriers
        // don't churn (open → server-close → renew → reopen → …).
        assert_eq!(clamp_direct_carriers(max + 8), max, "above cap is clamped");
        assert_eq!(clamp_direct_carriers(u16::MAX), max);
    }

    // ── gateway_basic_auth (SSH ingress server-side gate) ───────────────────

    fn test_entry(gateway_basic_auth: Option<BasicAuth>) -> VhostEntry {
        let (a, _b) = tokio::io::duplex(4096);
        let (opener, _acceptor) = mux::client(a);
        VhostEntry {
            limits: Default::default(),
            pool: Arc::new(CarrierPool::new(mux::LinkOpener::Mux(opener))),
            request_headers: vec![],
            response_headers: vec![],
            #[cfg(feature = "udp")]
            direct: DirectPool::default(),
            #[cfg(feature = "udp")]
            direct_stream_opens: AtomicU64::new(0),
            #[cfg(feature = "udp")]
            direct_fallbacks: AtomicU64::new(0),
            #[cfg(feature = "udp")]
            server_fallbacks: Arc::default(),
            last_path: std::sync::atomic::AtomicU8::new(crate::vhost::VHOST_PATH_UNKNOWN),
            active: Arc::new(AtomicUsize::new(0)),
            carrier_target: Arc::new(AtomicUsize::new(1)),
            carrier_nudge: None,
            webserver_log: false,
            https_policy: None,
            backend_tls: false,
            backend_tls_sni: None,
            peer: "127.0.0.1:1".parse().unwrap(),
            since: Instant::now(),
            notes: None,
            basic_auth: gateway_basic_auth.is_some(),
            udp: false,
            auto_reconnect: false,
            local_host: None,
            local_port: 0,
            relay_tx_bytes: Arc::new(AtomicU64::new(0)),
            relay_rx_bytes: Arc::new(AtomicU64::new(0)),
            gateway_basic_auth,
            transport: crate::admin::Transport::Bore,
            identity: None,
            client_version: None,
        }
    }

    #[tokio::test]
    async fn gateway_basic_auth_none_is_noop() {
        // No `gateway_basic_auth` configured: relay_vhost must not touch the
        // head at all for auth purposes (native `bore vhost` gates client-side).
        let entry = test_entry(None);
        assert!(entry.gateway_basic_auth.is_none());
    }

    #[tokio::test]
    async fn vhost_entry_backend_tls_defaults_off() {
        // Scaffolding phase: the entry carries the backend-TLS fields, defaulting
        // to off / none so the plaintext backend path is unchanged.
        let entry = test_entry(None);
        assert!(!entry.backend_tls);
        assert!(entry.backend_tls_sni.is_none());
    }

    #[tokio::test]
    async fn gateway_basic_auth_rejects_unauthorized_before_opening_provider() {
        let auth = BasicAuth::parse("user:pass").unwrap();
        let entry = test_entry(Some(auth));
        let (public, mut peer) = tokio::io::duplex(4096);
        let head = b"GET / HTTP/1.1\r\nHost: sub.example.com\r\n\r\n".to_vec();

        let result = relay_vhost(
            public,
            "127.0.0.1:2".parse().unwrap(),
            &entry,
            head,
            Arc::new(AtomicU64::new(0)),
            Arc::new(AtomicU64::new(0)),
            Arc::clone(&entry.active),
            "sub",
            "example.com",
            LogContext {
                logger: None,
                dropped: Arc::new(AtomicU64::new(0)),
            },
            DIRECT,
            None,
        )
        .await;

        assert!(result.is_ok());
        let mut buf = vec![0u8; 12];
        peer.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"HTTP/1.1 401");
    }

    #[tokio::test]
    async fn gateway_basic_auth_accepts_authorized_then_falls_through_to_relay() {
        // A correctly authorized request must NOT hit the 401 short-circuit;
        // it proceeds to the normal relay path (which then fails opening a
        // provider link, since the mock pool has no live carrier — proving
        // the auth gate itself let it through rather than rejecting it).
        let auth = BasicAuth::parse("user:pass").unwrap();
        let entry = test_entry(Some(auth));
        let (public, _peer) = tokio::io::duplex(4096);
        let head =
            b"GET / HTTP/1.1\r\nHost: sub.example.com\r\nAuthorization: Basic dXNlcjpwYXNz\r\n\r\n"
                .to_vec();

        let result = relay_vhost(
            public,
            "127.0.0.1:2".parse().unwrap(),
            &entry,
            head,
            Arc::new(AtomicU64::new(0)),
            Arc::new(AtomicU64::new(0)),
            Arc::clone(&entry.active),
            "sub",
            "example.com",
            LogContext {
                logger: None,
                dropped: Arc::new(AtomicU64::new(0)),
            },
            DIRECT,
            None,
        )
        .await;

        // No live carrier ⇒ opening the provider link errors out; that error
        // (not an early Ok(())) proves the auth gate was passed.
        assert!(result.is_err());
    }

    // ── backend TLS origination (Phase 1: server-side wrap) ────────────────
    //
    // These drive `relay_vhost` directly with a `VhostEntry` whose carrier pool
    // is an in-memory mux link, and stand up a tunnelled backend on the peer
    // half. When `backend_tls` is set the server wraps the provider link in a
    // client TLS session; the backend here runs a real `tokio-rustls` server so
    // the handshake and the decrypted HTTP round-trip are exercised end to end.

    /// Build a `VhostEntry` backed by an in-memory mux carrier and return the
    /// provider-side transport half for the test to drive as the backend.
    fn backend_entry(
        backend_tls: bool,
        backend_tls_sni: Option<String>,
    ) -> (VhostEntry, tokio::io::DuplexStream) {
        let (a, b) = tokio::io::duplex(64 * 1024);
        let (opener, _acc) = mux::client(a);
        let mut entry = test_entry(None);
        entry.pool = Arc::new(CarrierPool::new(mux::LinkOpener::Mux(opener)));
        entry.backend_tls = backend_tls;
        entry.backend_tls_sni = backend_tls_sni;
        (entry, b)
    }

    /// Read one HTTP request head (up to CRLFCRLF) then reply a fixed 200.
    async fn serve_one_http<S: AsyncRead + AsyncWrite + Unpin>(s: &mut S, body: &str) {
        let mut buf = vec![0u8; 4096];
        let mut total = 0;
        loop {
            let Ok(n) = s.read(&mut buf[total..]).await else {
                return;
            };
            if n == 0 {
                break;
            }
            total += n;
            if buf[..total].windows(4).any(|w| w == b"\r\n\r\n") {
                break;
            }
            if total >= buf.len() {
                break;
            }
        }
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        let _ = s.write_all(response.as_bytes()).await;
        let _ = s.flush().await;
        // Clean TLS teardown: send close_notify so the server's read side sees a
        // graceful EOF rather than an unexpected-EOF error.
        let _ = s.shutdown().await;
    }

    /// Accept the server's mux stream, strip the STREAM_READY marker, then serve
    /// one HTTP request. If `tls` is set, wrap the stream in a TLS server first
    /// (simulating an HTTPS backend behind the tunnel).
    fn spawn_mux_backend(
        b: tokio::io::DuplexStream,
        tls: Option<(String, String)>,
        body: &'static str,
    ) {
        tokio::spawn(async move {
            let (_op, mut acceptor) = mux::server(b);
            let Some(mut stream) = acceptor.accept().await else {
                return;
            };
            if mux::read_stream_ready(&mut stream, false).await.is_err() {
                return;
            }
            match tls {
                Some((cert, key)) => {
                    let acceptor =
                        crate::transport::server_tls_from_pem(cert.as_bytes(), key.as_bytes())
                            .unwrap();
                    let Ok(mut tls_stream) = acceptor.accept(stream).await else {
                        return;
                    };
                    serve_one_http(&mut tls_stream, body).await;
                }
                None => serve_one_http(&mut stream, body).await,
            }
        });
    }

    /// Accept the mux stream, strip the marker, then drop it immediately. A
    /// server attempting a TLS handshake against this sees EOF and fails fast
    /// (used to prove backend_tls against a non-TLS backend does not hang).
    fn spawn_mux_close_after_marker(b: tokio::io::DuplexStream) {
        tokio::spawn(async move {
            let (_op, mut acceptor) = mux::server(b);
            let Some(mut stream) = acceptor.accept().await else {
                return;
            };
            let _ = mux::read_stream_ready(&mut stream, false).await;
            // Drop `stream` → the server's handshake read gets EOF.
        });
    }

    /// Drive `relay_vhost` with a fixed GET, half-closing the browser side so
    /// the relay completes, and return `(relay_result, response_bytes)`.
    async fn drive_relay(entry: &VhostEntry) -> (Result<()>, Vec<u8>) {
        let (public, mut peer) = tokio::io::duplex(64 * 1024);
        let head = b"GET / HTTP/1.1\r\nHost: sub.example.com\r\nConnection: close\r\n\r\n".to_vec();
        let relay = relay_vhost(
            public,
            "127.0.0.1:2".parse().unwrap(),
            entry,
            head,
            Arc::new(AtomicU64::new(0)),
            Arc::new(AtomicU64::new(0)),
            Arc::clone(&entry.active),
            "sub",
            "example.com",
            LogContext {
                logger: None,
                dropped: Arc::new(AtomicU64::new(0)),
            },
            DIRECT,
            None,
        );
        let read = async {
            // Signal no browser body so the relay's public→provider half EOFs.
            let _ = peer.shutdown().await;
            let mut resp = Vec::new();
            let _ = peer.read_to_end(&mut resp).await;
            resp
        };
        tokio::join!(relay, read)
    }

    #[tokio::test]
    async fn backend_tls_wrap_handshakes_with_self_signed() {
        let cert = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
        let cert_pem = cert.cert.pem();
        let key_pem = cert.signing_key.serialize_pem();

        let (entry, b) = backend_entry(true, Some("localhost".to_string()));
        spawn_mux_backend(b, Some((cert_pem, key_pem)), "backend-tls-ok");

        let (res, resp) = tokio::time::timeout(Duration::from_secs(8), drive_relay(&entry))
            .await
            .expect("relay must not hang");
        assert!(res.is_ok(), "relay over TLS backend failed: {res:?}");
        let text = String::from_utf8_lossy(&resp);
        assert!(text.contains("200 OK"), "expected 200 from backend: {text}");
        assert!(
            text.contains("backend-tls-ok"),
            "expected backend body: {text}"
        );
    }

    #[tokio::test]
    async fn backend_tls_off_path_unchanged() {
        // backend_tls == false against a plaintext backend still serves 200
        // (guards I-1: the pre-feature relay path is untouched).
        let (entry, b) = backend_entry(false, None);
        spawn_mux_backend(b, None, "plaintext-ok");

        let (res, resp) = tokio::time::timeout(Duration::from_secs(8), drive_relay(&entry))
            .await
            .expect("relay must not hang");
        assert!(res.is_ok(), "plaintext relay failed: {res:?}");
        let text = String::from_utf8_lossy(&resp);
        assert!(text.contains("200 OK"), "expected 200: {text}");
        assert!(text.contains("plaintext-ok"), "expected body: {text}");
    }

    #[tokio::test]
    async fn backend_tls_bad_sni_fails_gracefully() {
        // An empty SNI is rejected by rustls' ServerName parse before any
        // handshake; the relay must return an error (never panic, never hang).
        let cert = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
        let (entry, b) = backend_entry(true, Some(String::new()));
        spawn_mux_backend(
            b,
            Some((cert.cert.pem(), cert.signing_key.serialize_pem())),
            "unused",
        );

        let (res, _resp) = tokio::time::timeout(Duration::from_secs(3), drive_relay(&entry))
            .await
            .expect("bad SNI must fail fast, not hang");
        assert!(res.is_err(), "empty SNI must error, got: {res:?}");
    }

    #[tokio::test]
    async fn backend_tls_against_plaintext_backend_times_out_or_errors() {
        // backend_tls == true pointed at a non-TLS backend: the handshake must
        // fail (here the backend closes after the marker → EOF) within the
        // timeout, never hanging.
        let (entry, b) = backend_entry(true, Some("localhost".to_string()));
        spawn_mux_close_after_marker(b);

        let (res, _resp) = tokio::time::timeout(
            Duration::from_secs(BACKEND_TLS_HANDSHAKE_TIMEOUT.as_secs() + 2),
            drive_relay(&entry),
        )
        .await
        .expect("non-TLS backend must not hang past the handshake timeout");
        assert!(res.is_err(), "TLS against plaintext backend must error");
    }

    #[test]
    fn vhost_display_flags_none_inherits_mode() {
        // policy=None with mode=RedirectHttps → (true, true)
        let (https, force_https) = vhost_display_flags(None, VhostMode::RedirectHttps, true);
        assert_eq!((https, force_https), (true, true));

        // policy=None with mode=Http → (false, false)
        let (https, force_https) = vhost_display_flags(None, VhostMode::Http, false);
        assert_eq!((https, force_https), (false, false));

        // policy=None with mode=Both → (true, false)
        let (https, force_https) = vhost_display_flags(None, VhostMode::Both, true);
        assert_eq!((https, force_https), (true, false));
    }

    #[test]
    fn vhost_display_flags_off_never_redirect() {
        let (https, force_https) = vhost_display_flags(
            Some(crate::shared::HttpsPolicy::Off),
            VhostMode::RedirectHttps,
            true,
        );
        assert_eq!((https, force_https), (false, false));
    }

    #[test]
    fn vhost_display_flags_on_capable() {
        let (https, force_https) =
            vhost_display_flags(Some(crate::shared::HttpsPolicy::On), VhostMode::Both, true);
        assert_eq!((https, force_https), (true, false));
    }

    #[test]
    fn vhost_display_flags_on_incapable() {
        let (https, force_https) =
            vhost_display_flags(Some(crate::shared::HttpsPolicy::On), VhostMode::Both, false);
        assert_eq!((https, force_https), (false, false));
    }

    #[test]
    fn vhost_display_flags_redirect_capable() {
        let (https, force_https) = vhost_display_flags(
            Some(crate::shared::HttpsPolicy::Redirect),
            VhostMode::Both,
            true,
        );
        assert_eq!((https, force_https), (true, true));
    }

    #[test]
    fn vhost_display_flags_redirect_incapable() {
        let (https, force_https) = vhost_display_flags(
            Some(crate::shared::HttpsPolicy::Redirect),
            VhostMode::Both,
            false,
        );
        assert_eq!((https, force_https), (false, false));
    }

    #[test]
    fn should_redirect_none_respects_global_mode() {
        // None with RedirectHttps → true (global decision)
        assert!(should_redirect(None, VhostMode::RedirectHttps, true));

        // None with Both → false (no global redirect)
        assert!(!should_redirect(None, VhostMode::Both, true));

        // None with Http → false (no global redirect)
        assert!(!should_redirect(None, VhostMode::Http, false));
    }

    #[test]
    fn should_redirect_off_never_redirects() {
        assert!(!should_redirect(
            Some(crate::shared::HttpsPolicy::Off),
            VhostMode::RedirectHttps,
            true
        ));
    }

    #[test]
    fn should_redirect_on_never_redirects() {
        assert!(!should_redirect(
            Some(crate::shared::HttpsPolicy::On),
            VhostMode::RedirectHttps,
            true
        ));
    }

    #[test]
    fn should_redirect_redirect_capable() {
        assert!(should_redirect(
            Some(crate::shared::HttpsPolicy::Redirect),
            VhostMode::Both,
            true
        ));
    }

    #[test]
    fn should_redirect_redirect_incapable() {
        assert!(!should_redirect(
            Some(crate::shared::HttpsPolicy::Redirect),
            VhostMode::Both,
            false
        ));
    }

    // ── flush-before-park (36cd70d — docs/vhost/VHOST_INJECTED_FLUSH_FIX.md) ───────
    //
    // These mocks encode the tokio-rustls write contract directly, so the tests
    // are deterministic (plain `#[test]`, single poll, no runtime/timing): a
    // TLS-backed splice loop that parks on read without flushing leaves bytes
    // invisible in `pending` exactly like encrypted records parked in the
    // rustls session buffer. The TLS integration tests can go green on
    // loopback (kernel buffers absorb everything); these cannot.

    use std::collections::VecDeque;
    use std::pin::Pin;
    use std::sync::Mutex as StdMutex;
    use std::task::{Context as TaskContext, Poll};

    #[derive(Default)]
    struct FlushGateState {
        /// Written but not yet flushed — "parked in the rustls session".
        pending: Vec<u8>,
        /// Flushed — actually on the wire.
        visible: Vec<u8>,
        shutdown: bool,
    }

    /// `poll_write` accepts bytes into `pending` and returns `Ok` (like
    /// tokio-rustls under socket backpressure); only `poll_flush` /
    /// `poll_shutdown` publishes them to `visible`.
    struct FlushGatedWriter(Arc<StdMutex<FlushGateState>>);

    impl AsyncWrite for FlushGatedWriter {
        fn poll_write(
            self: Pin<&mut Self>,
            _cx: &mut TaskContext<'_>,
            buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            self.0.lock().unwrap().pending.extend_from_slice(buf);
            Poll::Ready(Ok(buf.len()))
        }

        fn poll_flush(
            self: Pin<&mut Self>,
            _cx: &mut TaskContext<'_>,
        ) -> Poll<std::io::Result<()>> {
            let mut st = self.0.lock().unwrap();
            let parked = std::mem::take(&mut st.pending);
            st.visible.extend_from_slice(&parked);
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(
            self: Pin<&mut Self>,
            _cx: &mut TaskContext<'_>,
        ) -> Poll<std::io::Result<()>> {
            let mut st = self.0.lock().unwrap();
            let parked = std::mem::take(&mut st.pending);
            st.visible.extend_from_slice(&parked);
            st.shutdown = true;
            Poll::Ready(Ok(()))
        }
    }

    /// Yields queued chunks, then EOF or `Pending` forever. `Pending` is the
    /// keep-alive shape: the peer stays open but has nothing more to say. It
    /// intentionally never wakes — tests observe state through the shared
    /// `FlushGateState` instead of awaiting completion.
    struct ChunksThenPark {
        chunks: VecDeque<Vec<u8>>,
        eof_when_empty: bool,
    }

    impl AsyncRead for ChunksThenPark {
        fn poll_read(
            mut self: Pin<&mut Self>,
            _cx: &mut TaskContext<'_>,
            buf: &mut tokio::io::ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            match self.chunks.pop_front() {
                Some(chunk) => {
                    buf.put_slice(&chunk);
                    Poll::Ready(Ok(()))
                }
                None if self.eof_when_empty => Poll::Ready(Ok(())),
                None => Poll::Pending,
            }
        }
    }

    /// Combined duplex mock for APIs that take one `AsyncRead + AsyncWrite`.
    struct MockDuplex {
        read: ChunksThenPark,
        write: FlushGatedWriter,
    }

    impl AsyncRead for MockDuplex {
        fn poll_read(
            mut self: Pin<&mut Self>,
            cx: &mut TaskContext<'_>,
            buf: &mut tokio::io::ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            Pin::new(&mut self.read).poll_read(cx, buf)
        }
    }

    impl AsyncWrite for MockDuplex {
        fn poll_write(
            mut self: Pin<&mut Self>,
            cx: &mut TaskContext<'_>,
            buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            Pin::new(&mut self.write).poll_write(cx, buf)
        }

        fn poll_flush(
            mut self: Pin<&mut Self>,
            cx: &mut TaskContext<'_>,
        ) -> Poll<std::io::Result<()>> {
            Pin::new(&mut self.write).poll_flush(cx)
        }

        fn poll_shutdown(
            mut self: Pin<&mut Self>,
            cx: &mut TaskContext<'_>,
        ) -> Poll<std::io::Result<()>> {
            Pin::new(&mut self.write).poll_shutdown(cx)
        }
    }

    /// One poll drives an async fn to its first genuine park — deterministic,
    /// no spawn, no yield loops, no timing.
    fn poll_once<F: std::future::Future>(fut: &mut Pin<Box<F>>) -> Poll<F::Output> {
        let waker = futures_util::task::noop_waker();
        let mut cx = TaskContext::from_waker(&waker);
        fut.as_mut().poll(&mut cx)
    }

    #[tokio::test]
    async fn injected_response_head_and_body_flushed_before_keepalive_park() {
        let public_state = Arc::new(StdMutex::new(FlushGateState::default()));
        let provider_state = Arc::new(StdMutex::new(FlushGateState::default()));
        let public = MockDuplex {
            // Request head was already consumed upstream; the connection stays
            // open (keep-alive) with nothing more to read.
            read: ChunksThenPark {
                chunks: VecDeque::new(),
                eof_when_empty: false,
            },
            write: FlushGatedWriter(public_state.clone()),
        };
        let provider = MockDuplex {
            read: ChunksThenPark {
                chunks: [
                    b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\n".to_vec(),
                    b"hello".to_vec(),
                ]
                .into(),
                // Keep-alive: the provider substream stays open after the body.
                eof_when_empty: false,
            },
            write: FlushGatedWriter(provider_state),
        };
        let inject = vec![("X-Injected".to_string(), "yes".to_string())];
        let rules = test_rules();
        let mut fut = Box::pin(relay_exchange(
            public,
            provider,
            &rules,
            &inject,
            TEST_HEAD.to_vec(),
        ));
        assert!(
            poll_once(&mut fut).is_pending(),
            "keep-alive relay must park, not complete"
        );
        drop(fut);

        let st = public_state.lock().unwrap();
        let text = String::from_utf8_lossy(&st.visible);
        assert!(
            text.contains("X-Injected: yes"),
            "rewritten response head must be flushed to the wire: {text:?}"
        );
        assert!(
            text.ends_with("hello"),
            "body bytes must be flushed before parking on the provider read: {text:?}"
        );
        assert!(
            st.pending.is_empty(),
            "no bytes may stay parked unflushed while the relay waits for more data"
        );
    }
    #[test]
    fn auto_carrier_ceiling_never_exceeds_the_operator_bound() {
        // Auto: capped by the server's --max-carriers on the way down...
        assert_eq!(
            auto_carrier_ceiling(true, 1, 16),
            VHOST_AUTO_CARRIER_CEILING
        );
        assert_eq!(auto_carrier_ceiling(true, 1, 2), 2);
        assert_eq!(auto_carrier_ceiling(true, 1, 1), 1);
        // ...and by its own ceiling on the way up, whatever --max-carriers is.
        assert_eq!(
            auto_carrier_ceiling(true, 1, 64),
            VHOST_AUTO_CARRIER_CEILING
        );
        // A server that somehow reports 0 still has to leave one usable carrier.
        assert_eq!(auto_carrier_ceiling(true, 1, 0), 1);
        // Not auto: the operator's resolved count, and NOTHING moves it — this
        // is what keeps an explicit `--carriers N` byte-identical to before
        // phase 03.3 existed.
        for n in [1u16, 2, 8, 32] {
            assert_eq!(auto_carrier_ceiling(false, n, 64), n);
            assert_eq!(auto_carrier_ceiling(false, n, 1), n);
        }
    }
    /// Phase 05.2. A synthesized 502 whose `Content-Length` disagreed with its
    /// body would desync a keep-alive connection — a worse failure than the
    /// `http=000` it replaces — so the header and the body are checked against
    /// each other rather than against a hand-copied literal.
    #[test]
    fn origin_unreachable_response_is_a_well_formed_502() {
        let bytes = origin_unreachable_response();
        let mut headers = [httparse::EMPTY_HEADER; 16];
        let mut resp = httparse::Response::new(&mut headers);
        let parsed = resp.parse(&bytes).expect("the 502 must be parseable HTTP");
        let head_len = match parsed {
            httparse::Status::Complete(n) => n,
            httparse::Status::Partial => panic!("the 502 head must be complete"),
        };
        assert_eq!(resp.code, Some(502));
        let declared: usize = resp
            .headers
            .iter()
            .find(|h| h.name.eq_ignore_ascii_case("content-length"))
            .map(|h| std::str::from_utf8(h.value).unwrap().parse().unwrap())
            .expect("the 502 must declare a Content-Length");
        assert_eq!(
            declared,
            bytes.len() - head_len,
            "Content-Length must equal the body actually sent, or a keep-alive \
             connection desyncs on the next request"
        );
    }

    /// Phase 05.2, gated where it can actually fail. A dead origin closes the
    /// provider substream without a single response byte; the 502 that replaces
    /// the resulting `http=000` is a SMALL write, which is exactly the shape
    /// that sits unflushed in a TLS session buffer (the `36cd70d` bug). Every
    /// in-process TLS integration test of that class false-passes on loopback,
    /// so this asserts at the writer-mock level: the bytes must be VISIBLE, not
    /// merely written.
    #[tokio::test]
    async fn origin_unreachable_502_is_flushed_on_the_injected_path() {
        let public_state = Arc::new(StdMutex::new(FlushGateState::default()));
        let provider_state = Arc::new(StdMutex::new(FlushGateState::default()));
        let public = MockDuplex {
            read: ChunksThenPark {
                chunks: VecDeque::new(),
                eof_when_empty: false,
            },
            write: FlushGatedWriter(public_state.clone()),
        };
        let provider = MockDuplex {
            // The origin was unreachable: the provider closes with no response.
            read: ChunksThenPark {
                chunks: VecDeque::new(),
                eof_when_empty: true,
            },
            write: FlushGatedWriter(provider_state),
        };
        let inject = vec![("X-Injected".to_string(), "yes".to_string())];
        let rules = test_rules();
        let mut fut = Box::pin(relay_exchange(
            public,
            provider,
            &rules,
            &inject,
            TEST_HEAD.to_vec(),
        ));
        // The public side is a keep-alive park, so the request half never
        // finishes; polling until the response half has done its work is enough.
        let _ = poll_once(&mut fut);
        drop(fut);

        let st = public_state.lock().unwrap();
        let text = String::from_utf8_lossy(&st.visible);
        assert!(
            text.starts_with("HTTP/1.1 502 Bad Gateway"),
            "a provider that sent no response head must yield a 502, not a bare \
             connection close (http=000 is indistinguishable from a dead tunnel): {text:?}"
        );
        assert!(
            text.contains("bore: the tunnelled origin is unreachable."),
            "the explanatory body must arrive too: {text:?}"
        );
        assert!(
            st.pending.is_empty(),
            "the 502 must reach the wire, not stay in the session buffer: {text:?}"
        );
    }

    /// A direct UDP path that goes dark takes the request with it: the read fails
    /// ten seconds later, and the visitor got a closed connection and no word.
    #[tokio::test]
    async fn a_provider_lost_before_it_answers_is_a_502_too() {
        /// Gives what it has, then fails as a lost QUIC connection does.
        struct Lost(&'static [u8]);
        impl AsyncRead for Lost {
            fn poll_read(
                mut self: Pin<&mut Self>,
                _: &mut std::task::Context<'_>,
                buf: &mut tokio::io::ReadBuf<'_>,
            ) -> std::task::Poll<std::io::Result<()>> {
                let left = std::mem::take(&mut self.0);
                std::task::Poll::Ready(if left.is_empty() {
                    Err(std::io::ErrorKind::ConnectionReset.into())
                } else {
                    buf.put_slice(left);
                    Ok(())
                })
            }
        }
        let head = b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\nhalf";
        for (answer, is_502) in [(&b""[..], true), (head, false)] {
            let exchange = Exchange::new();
            let mut visitor = Vec::new();
            let result = forward_responses(
                &mut Lost(answer),
                &mut visitor,
                ResponseInjector::new(&exchange, &[]),
                &exchange,
            )
            .await;
            let told = String::from_utf8(visitor).unwrap();
            assert_eq!(result.is_ok(), is_502, "{told}");
            assert_eq!(told.starts_with("HTTP/1.1 502 "), is_502, "{told}");
            // Nothing is added to an answer that had begun.
            assert!(is_502 || told.as_bytes() == head, "{told}");
        }
    }

    /// The flush half of phase 05.2, gated where it is actually load-bearing.
    ///
    /// On the injected path the provider has EOF'd by definition (that is how
    /// the failure is detected), so the shutdown that follows would make the
    /// bytes visible anyway. On the PURE-SPLICE path nothing shuts the public
    /// side down afterwards, so the explicit flush is the only thing that puts
    /// a synthesized 502 on the wire — and a small write parked in a
    /// tokio-rustls session buffer is exactly the `36cd70d` bug. Asserting on
    /// the sender itself is what makes this gate fail when the flush is removed.
    #[test]
    fn origin_unreachable_502_sender_flushes_before_returning() {
        let state = Arc::new(StdMutex::new(FlushGateState::default()));
        let mut writer = FlushGatedWriter(state.clone());
        let mut fut = Box::pin(send_origin_unreachable(&mut writer));
        assert!(
            poll_once(&mut fut).is_ready(),
            "sending a small synthesized response must not park"
        );
        drop(fut);
        let st = state.lock().unwrap();
        assert!(
            st.pending.is_empty(),
            "the 502 must be FLUSHED before returning — an unflushed error page \
             hangs the client instead of informing it"
        );
        assert!(
            String::from_utf8_lossy(&st.visible).starts_with("HTTP/1.1 502 Bad Gateway"),
            "and the visible bytes must be the 502 itself"
        );
    }
}
