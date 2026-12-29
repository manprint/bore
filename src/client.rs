//! Client implementation for the `bore` service.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};

use anyhow::{bail, Context, Result};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::sync::mpsc;
use tokio::{net::TcpStream, time::timeout};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tracing::trace;
use tracing::{debug, error, info, info_span, warn, Instrument};

use crate::auth::Authenticator;
use crate::basicauth::{self, BasicAuth, Gate};
use crate::mux;
use crate::shared::{
    proxy_buffer_size, tune_tcp, ClientMessage, Delimited, ServerMessage, TunnelOptions,
    NETWORK_TIMEOUT,
};
use crate::transport::{self, Endpoint};
use crate::weblog::{AccessLogger, PathLayout};

use std::net::SocketAddr;
use std::time::Duration;
#[cfg(feature = "udp")]
use tokio::net::UdpSocket;
#[cfg(feature = "udp")]
use tokio::sync::Semaphore;

/// Interval at which the client tops the carrier pool back up after a drop.
const CARRIER_REDIAL_INTERVAL: Duration = Duration::from_secs(15);

/// Optional operator-supplied metadata for a secret-tunnel provider.
#[derive(Clone, Default)]
pub struct ProviderMeta {
    /// Free-form note shown on the server's admin status page.
    pub notes: Option<String>,
    /// HTTP Basic auth credentials (`"user:pass"`) the provider enforces itself on
    /// each proxied HTTP connection (both relay and direct). `None` = no auth.
    pub basic_auth: Option<String>,
    /// Whether the provider runs with `--auto-reconnect`. Display-only; forwarded
    /// to the server's admin page (via `HelloVhost`) so the Vhost section can show
    /// it, matching the public-tunnel `TunnelOptions.auto_reconnect` field.
    pub auto_reconnect: bool,
    /// Per-tunnel HTTPS policy for a vhost provider. `None` = inherit the server's
    /// `--vhost-mode` default (byte-identical to the pre-policy behavior). Only
    /// meaningful for vhost providers; ignored by secret providers.
    pub https_policy: Option<crate::shared::HttpsPolicy>,
    /// Connect to the local backend over TLS (`--backend-tls`). When set, the
    /// server originates a TLS client session to the tunnelled backend (for a
    /// backend that is itself HTTPS). Backend cert verification is skipped. Only
    /// meaningful for vhost providers.
    pub backend_tls: bool,
    /// SNI/hostname sent to the TLS backend (`--backend-tls-sni`). `None` =
    /// `localhost`. Only meaningful with `backend_tls`.
    pub backend_tls_sni: Option<String>,
    /// Key of the reserved vhost subdomain (`--reservation-key`), proven to the
    /// server when it asks. Only meaningful for vhost providers.
    pub reservation_key: Option<String>,
}

/// URLs announced by the server for a vhost registration.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct VhostUrls {
    /// Public HTTP URL, when the server exposes one.
    pub http_url: Option<String>,
    /// Public HTTPS URL, when the server exposes one.
    pub https_url: Option<String>,
}

/// Typed outcome for a vhost registration attempt.  The Link supervisor uses
/// these markers for retry policy and never parses the server's free-form
/// `ServerMessage::Error` text.
#[derive(Debug, Clone, Copy)]
pub(crate) enum VhostAttemptError {
    /// Authentication was rejected or required credentials were absent.
    Authentication,
    /// The server rejected this registration before it became ready.
    RegistrationRejected,
    /// The peer sent an unexpected response or closed during the handshake.
    Protocol,
}

impl std::fmt::Display for VhostAttemptError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Authentication => f.write_str("vhost authentication failed"),
            Self::RegistrationRejected => f.write_str("vhost registration rejected"),
            Self::Protocol => f.write_str("vhost registration protocol error"),
        }
    }
}

impl std::error::Error for VhostAttemptError {}

/// The transport used between the public server and this client for one
/// forwarded backend connection.
#[cfg_attr(not(feature = "udp"), allow(dead_code))]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum BackendPath {
    /// The normal yamux/TCP relay.
    RelayTcp,
    /// A native QUIC direct connection.
    DirectQuic,
}

/// A synchronous callback invoked after the local backend socket is connected.
/// The returned value is kept alive until the corresponding splice ends. This
/// gives the transfer-link owner an RAII cleanup point without putting any
/// transfer-specific state on the normal vhost path.
pub(crate) type BackendPathHook =
    Arc<dyn Fn(SocketAddr, BackendPath) -> Option<Box<dyn Send + Sync>> + Send + Sync>;

/// Per-registration ownership for a transfer-link client.
///
/// The tracker only observes task lifetime. Cancellation is explicit and the
/// `closing` gate closes the race between a task registering and shutdown
/// beginning, so no task can escape the bounded drain.
pub(crate) struct ClientScope {
    cancel: CancellationToken,
    tracker: TaskTracker,
    closing: AtomicBool,
    /// Serializes the closing transition with task registration. The atomic
    /// flag is the fast read, while this mutex closes the check/register versus
    /// close/wait race: shutdown cannot observe an empty tracker and then have
    /// a task registered behind its back.
    registration: Mutex<()>,
    aborts: Mutex<HashMap<u64, tokio::task::AbortHandle>>,
    next_task_id: AtomicU64,
    backend_path_hook: Option<BackendPathHook>,
    transport_config: Option<transport::ClientTlsConfig>,
}

#[allow(dead_code)]
impl ClientScope {
    /// Create a scope before constructing the client/mux resources it owns.
    pub(crate) fn new(backend_path_hook: Option<BackendPathHook>) -> Arc<Self> {
        Self::new_with_transport(backend_path_hook, None)
    }

    /// Create a scope with an optional verified TLS configuration shared by
    /// the control connection and every carrier/redial connection.
    pub(crate) fn new_with_transport(
        backend_path_hook: Option<BackendPathHook>,
        transport_config: Option<transport::ClientTlsConfig>,
    ) -> Arc<Self> {
        Arc::new(Self {
            cancel: CancellationToken::new(),
            tracker: TaskTracker::new(),
            closing: AtomicBool::new(false),
            registration: Mutex::new(()),
            aborts: Mutex::new(HashMap::new()),
            next_task_id: AtomicU64::new(1),
            backend_path_hook,
            transport_config,
        })
    }

    pub(crate) fn token(&self) -> CancellationToken {
        self.cancel.clone()
    }

    pub(crate) fn backend_path_hook(&self) -> Option<BackendPathHook> {
        self.backend_path_hook.clone()
    }

    pub(crate) fn transport_config(&self) -> Option<transport::ClientTlsConfig> {
        self.transport_config.clone()
    }

    /// Spawn and register one owned task. `None` means shutdown won the race.
    pub(crate) fn spawn<F, T>(self: &Arc<Self>, task: F) -> Option<tokio::task::JoinHandle<T>>
    where
        F: std::future::Future<Output = T> + Send + 'static,
        T: Send + 'static,
    {
        let _registration = self
            .registration
            .lock()
            .expect("client scope registration mutex poisoned");
        if self.closing.load(Ordering::Acquire) {
            return None;
        }
        let task_id = self.next_task_id.fetch_add(1, Ordering::Relaxed);
        let weak_scope = Arc::downgrade(self);
        let handle = self.tracker.spawn(async move {
            let _guard = ScopedAbortGuard {
                scope: weak_scope,
                task_id,
            };
            task.await
        });
        let abort = handle.abort_handle();
        self.aborts
            .lock()
            .expect("client scope abort list poisoned")
            .insert(task_id, abort);
        Some(handle)
    }

    fn begin_shutdown(&self) {
        let _registration = self
            .registration
            .lock()
            .expect("client scope registration mutex poisoned");
        if !self.closing.swap(true, Ordering::AcqRel) {
            self.cancel.cancel();
            self.tracker.close();
        }
    }

    /// Cancel this scope, wait for cooperative tasks, then abort only its own
    /// remaining tasks if they ignored cancellation.
    pub(crate) async fn shutdown(&self) {
        self.begin_shutdown();
        if timeout(Duration::from_secs(5), self.tracker.wait())
            .await
            .is_err()
        {
            let aborts = self
                .aborts
                .lock()
                .expect("client scope abort list poisoned")
                .values()
                .cloned()
                .collect::<Vec<_>>();
            for abort in aborts {
                abort.abort();
            }
            let _ = timeout(Duration::from_secs(5), self.tracker.wait()).await;
        }
    }

    #[cfg(test)]
    fn task_count(&self) -> usize {
        self.tracker.len()
    }

    #[cfg(test)]
    fn abort_count(&self) -> usize {
        self.aborts
            .lock()
            .expect("client scope abort list poisoned")
            .len()
    }
}

struct ScopedAbortGuard {
    scope: Weak<ClientScope>,
    task_id: u64,
}

impl Drop for ScopedAbortGuard {
    fn drop(&mut self) {
        let Some(scope) = self.scope.upgrade() else {
            return;
        };
        let _registration = scope
            .registration
            .lock()
            .expect("client scope registration mutex poisoned");
        scope
            .aborts
            .lock()
            .expect("client scope abort list poisoned")
            .remove(&self.task_id);
    }
}

/// State structure for the client.
pub struct Client {
    /// Control substream to the server.
    control: Option<Delimited<mux::Stream>>,

    /// Accepts forwarded connections multiplexed by the server.
    acceptor: Option<mux::Acceptor>,

    /// Local host that is forwarded.
    local_host: String,

    /// Local port that is forwarded.
    local_port: u16,

    /// Port that is publicly available on the remote.
    remote_port: u16,

    /// Whether this client sends periodic [`ClientMessage::Heartbeat`] frames on
    /// its control substream, so the server's recv-deadline reaper can detect a
    /// wedged/abandoned control substream (a yamux substream hides a half-open
    /// peer from both `send` and `recv`).
    ///
    /// Set for secret-tunnel **providers** (`ClientMessage::HelloSecret`) and for
    /// **vhost** providers (`ClientMessage::HelloVhost`). PUBLIC tunnels keep the
    /// legacy heartbeat-free path — no reaper exists on that path and the wedged
    /// registration defect was never reproduced there.
    ///
    /// A vhost provider must also set `HelloVhost::ctrl_heartbeat` so the server
    /// knows it may reap; the two are set together at the same call site.
    sends_ctrl_heartbeat: bool,

    /// UDP socket reserved for a direct hole-punched path; `Some` only for a
    /// secret provider that opted into the `udp` direct-path mode.
    #[cfg(feature = "udp")]
    udp_socket: Option<UdpSocket>,
    /// Managed port-mapping lease (plan Fase 5): held for the tunnel's life
    /// so the router mapping keeps being renewed; watched in `listen` to
    /// re-offer candidates when the external endpoint changes.
    #[cfg(feature = "udp")]
    udp_lease: Option<std::sync::Arc<crate::portmap::LeaseHandle>>,

    /// Tunnel secret, retained to derive the direct-path token.
    #[cfg(feature = "udp")]
    secret: Option<String>,

    /// Provider-side direct-path config; `Some` only for a secret provider that
    /// requested `--udp`. Retained so [`Client::listen`] can re-offer UDP
    /// candidates if the initial offer failed, and bound direct substreams.
    #[cfg(feature = "udp")]
    udp_cfg: Option<UdpProviderCfg>,

    /// Whether this vhost provider requested the QUIC direct data path.
    #[cfg(feature = "udp")]
    vhost_udp: bool,

    /// Whether this native SSH jump provider requested the QUIC direct path.
    #[cfg(feature = "udp")]
    ssh_jump_udp: bool,

    /// Control endpoint used to resolve the server's public UDP address for the
    /// direct path (both vhost and public tunnels).
    #[cfg(feature = "udp")]
    direct_endpoint: Option<Endpoint>,

    /// Key for the direct path: for vhost providers it's the subdomain string,
    /// for public tunnels it's `format!("port:{remote_port}")`. `None` when
    /// direct UDP is not configured.
    #[cfg(feature = "udp")]
    direct_key: Option<String>,

    /// Target number of parallel QUIC direct connections (carriers) for the
    /// direct UDP data path. `0` outside the direct-udp case; otherwise the
    /// resolved/clamped `--carriers` count (min 1). The listen loop keeps this many direct
    /// connections established, topping up after a drop.
    #[cfg(feature = "udp")]
    direct_udp_carriers: u16,

    /// HTTP Basic auth enforced on each proxied connection. `Some` only for a
    /// secret-tunnel provider with `--basic-auth` (public tunnels are enforced on
    /// the server instead). Applies to both relay and direct paths.
    basic_auth: Option<BasicAuth>,

    /// Extra carrier connections opened for a public tunnel's pool (each a held-open
    /// control substream + its data acceptor). Empty unless `--carriers > 1`. The
    /// data acceptors are pumped into the listen loop alongside the main one.
    carrier_acceptors: Vec<(Delimited<mux::Stream>, mux::Acceptor)>,

    /// Parameters to re-dial a dropped carrier and keep the pool at full width.
    /// `Some` only for a public tunnel that established a pool.
    carrier_dialer: Option<CarrierDialer>,

    /// Whether this tunnel requests access logging with real caller IP forwarding.
    /// Used to correctly read the extended STREAM_READY header (Phase 3).
    webserver_log: bool,

    /// Access logger registry (Phase 4). `Some` when `--webserver-log` is set.
    access_logger: Option<Arc<AccessLogger>>,

    /// Counter for dropped access log records (when the channel is full).
    access_logger_dropped: Arc<std::sync::atomic::AtomicU64>,

    /// Subdomain label for vhost providers; `None` for public/secret tunnels.
    /// Used to determine the correct log filename (vhost: subdomain.log, public: port.log).
    vhost_subdomain: Option<String>,

    /// URLs returned by the vhost registration, retained for scoped callers.
    vhost_urls: Option<VhostUrls>,

    /// Optional lifecycle owner. Legacy clients keep the detached-task behavior.
    scope: Option<Arc<ClientScope>>,
}

/// Parameters retained to (re)open a carrier connection for a public tunnel's
/// pool: dial the same server endpoint and present the per-tunnel carrier token.
#[derive(Clone)]
struct CarrierDialer {
    endpoint: Endpoint,
    insecure: bool,
    secret: Option<String>,
    token: String,
    /// Target number of extra carriers (the pool is topped back up to this).
    ///
    /// Shared and mutable because the server may RAISE it at runtime with
    /// [`ServerMessage::SetCarrierTarget`] when it observes bulk transfers
    /// saturating the pool (phase 03.3). It is never lowered below what the
    /// operator asked for.
    target_extra: Arc<AtomicUsize>,
    scope: Option<Arc<ClientScope>>,
}

/// Provider-side direct-path configuration, retained on the [`Client`] so the
/// listen loop can (re)offer candidates and bound concurrent direct substreams.
#[cfg(feature = "udp")]
struct UdpProviderCfg {
    endpoint: Endpoint,
    stun_server: Option<String>,
    gather: crate::holepunch::GatherOptions,
    udp_port: u16,
    /// Bounds concurrently served direct-path substreams — the direct-path analog
    /// of the server's relay `--max-conns` (here it protects the provider host).
    permits: Arc<Semaphore>,
    /// Seconds before re-checking if the preferred UDP port was released by NAT.
    nat_udp_release_timeout: Duration,
    /// Set when this provider LOSES its server connection (a server-silence
    /// trip, never a clean exit). The direct listener then keeps serving the
    /// consumers already on it until their connections end, instead of closing
    /// them together with the control connection: those sessions run
    /// peer-to-peer, are already authenticated, and do not need the server.
    /// The reconnected provider registers afresh for NEW consumers.
    linger_direct: Arc<AtomicBool>,
}

impl Client {
    /// Create a new client.
    #[allow(clippy::too_many_arguments)]
    pub async fn new(
        local_host: &str,
        local_port: u16,
        to: &str,
        port: u16,
        secret: Option<&str>,
        insecure: bool,
        mut options: TunnelOptions,
        access_logger: Option<Arc<AccessLogger>>,
    ) -> Result<Self> {
        let endpoint = Endpoint::parse(to);
        let socket = transport::connect(&endpoint, insecure).await?;
        let (opener, acceptor) = mux::client(socket);

        // The control substream carries the handshake and heartbeats. It is the
        // only stream the client opens; the server opens one per forwarded
        // connection, which arrive through the acceptor.
        let mut control = Delimited::with_label(
            opener
                .open()
                .await
                .context("failed to open control stream")?,
            "client/public",
        );

        // Send Hello first: yamux opens substreams lazily, so this first write is
        // what announces the control substream (SYN) to the server. During
        // authentication the server speaks first, so without this the server would
        // never see the stream and both sides would deadlock.
        let carriers = options.carriers;
        #[cfg(feature = "udp")]
        let options_udp = options.udp;
        let webserver_log_opt = options.webserver_log;
        // Declare the control heartbeat (P-4). This is the ONLY thing that lets
        // the server apply its receive deadline to this tunnel (DEC-VE2), and it
        // must stay in lockstep with `sends_ctrl_heartbeat: true` below:
        // declaring without beating is the one combination that reaps a healthy
        // idle tunnel.
        options.ctrl_heartbeat = true;
        // ...and its interval, which is what lets a current server free the
        // port quickly once this connection dies (plan 005, D3).
        options.ctrl_heartbeat_ms = crate::liveness::ctrl_heartbeat_declared_ms();
        // Display-only: the admin UI's "Client Version" column.
        options.client_version = crate::shared::client_version_for_wire();
        control.send(ClientMessage::Hello(port, options)).await?;
        if let Some(secret) = secret {
            Authenticator::new(secret)
                .client_handshake(&mut control)
                .await
                .map_err(|error| {
                    anyhow::Error::new(VhostAttemptError::Authentication).context(error)
                })?;
        }
        let remote_port = match control.recv_timeout().await? {
            Some(ServerMessage::Hello(remote_port)) => remote_port,
            Some(ServerMessage::Error(message)) => bail!("server error: {message}"),
            Some(ServerMessage::Challenge(_)) => {
                bail!("server requires authentication, but no client secret was provided");
            }
            Some(_) => bail!("unexpected initial non-hello message"),
            None => bail!("unexpected EOF"),
        };
        info!(remote_port, "connected to server");
        info!("listening at {}:{remote_port}", endpoint.host);

        // Carrier pool: if more than one carrier was requested, the server replies
        // with a token and how many extra connections to open. Each extra dials the
        // same endpoint and joins the pool; failures are non-fatal (degrade to the
        // carriers that did connect, the re-dial timer tops up later).
        let mut carrier_acceptors = Vec::new();
        let mut carrier_dialer = None;
        if carriers > 1 {
            match control.recv_timeout().await? {
                Some(ServerMessage::CarrierToken { token, extra }) => {
                    for _ in 0..extra {
                        match open_carrier(&endpoint, insecure, secret, &token, None).await {
                            Ok(pair) => carrier_acceptors.push(pair),
                            Err(err) => warn!(%err, "failed to open carrier connection"),
                        }
                    }
                    info!(
                        opened = carrier_acceptors.len(),
                        requested = extra,
                        "carrier pool established"
                    );
                    if extra > 0 {
                        carrier_dialer = Some(CarrierDialer {
                            endpoint: endpoint.clone(),
                            insecure,
                            secret: secret.map(str::to_string),
                            token,
                            target_extra: Arc::new(AtomicUsize::new(extra as usize)),
                            scope: None,
                        });
                    }
                }
                Some(ServerMessage::Error(message)) => bail!("server error: {message}"),
                Some(ServerMessage::Warning(msg)) => {
                    tracing::warn!("{msg}");
                    bail!("unexpected warning during carrier setup")
                }
                other => bail!("expected carrier token, got {other:?}"),
            }
        }

        // For public tunnels with --udp, establish the direct path with:
        // - key = "port:{remote_port}" (the assigned public tunnel port)
        // - endpoint = for resolving server UDP address
        // - carriers = clamped to the direct-carrier limit
        #[cfg(feature = "udp")]
        let (direct_key, direct_endpoint, direct_udp_carriers) = if options_udp {
            // Never clamp silently: the vhost and SSH-jump constructors both
            // warn on exactly this condition, and a public tunnel that asked
            // for more direct carriers than the pool can hold used to get the
            // smaller number with no line in the log (I-2 / BUG-S5 precedent).
            if carriers as usize > crate::vhost::MAX_DIRECT_CARRIERS {
                warn!(
                    requested = carriers,
                    cap = crate::vhost::MAX_DIRECT_CARRIERS,
                    "public --carriers exceeds the QUIC direct-pool cap; clamping the DIRECT \
                     pool (the TCP relay carrier pool still uses the full count)"
                );
            }
            (
                Some(format!("port:{}", remote_port)),
                Some(endpoint.clone()),
                crate::vhost::clamp_direct_carriers(carriers),
            )
        } else {
            (None, None, 0)
        };

        Ok(Client {
            control: Some(control),
            acceptor: Some(acceptor),
            local_host: local_host.to_string(),
            local_port,
            remote_port,
            // Public tunnels beat on the control substream (P-4). A public
            // control substream is a yamux stream, so a half-open or abandoned
            // peer is invisible to `send`/`recv` exactly as it was for secret
            // and vhost providers: without a heartbeat the server can only
            // notice the death when the TCP connection itself dies, which a
            // wedged-but-alive peer never does — and the public PORT stays
            // bound in the meantime.
            sends_ctrl_heartbeat: true,
            #[cfg(feature = "udp")]
            udp_socket: None,
            #[cfg(feature = "udp")]
            secret: secret.map(str::to_string),
            #[cfg(feature = "udp")]
            udp_cfg: None,
            #[cfg(feature = "udp")]
            udp_lease: None,
            #[cfg(feature = "udp")]
            vhost_udp: false,
            #[cfg(feature = "udp")]
            ssh_jump_udp: false,
            #[cfg(feature = "udp")]
            direct_endpoint,
            #[cfg(feature = "udp")]
            direct_key,
            #[cfg(feature = "udp")]
            direct_udp_carriers,
            // Public tunnels are basic-auth-gated on the server, not the client.
            basic_auth: None,
            carrier_acceptors,
            carrier_dialer,
            webserver_log: webserver_log_opt,
            access_logger,
            access_logger_dropped: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            vhost_subdomain: None,
            vhost_urls: None,
            scope: None,
        })
    }

    /// Create a client that registers as the provider of a named secret tunnel.
    ///
    /// Unlike [`Client::new`], no public port is allocated on the server: the
    /// service is reached only through a `bore proxy` referencing the same
    /// `tcp-secret-id`. The forwarding behaviour ([`Client::listen`]) is shared.
    #[allow(clippy::too_many_arguments)]
    #[cfg_attr(not(feature = "udp"), allow(unused_variables))]
    pub async fn new_secret_provider(
        local_host: &str,
        local_port: u16,
        to: &str,
        tcp_secret_id: &str,
        secret: Option<&str>,
        insecure: bool,
        udp: bool,
        stun_server: Option<&str>,
        gather: crate::holepunch::GatherOptions,
        udp_port: u16,
        nat_udp_release_timeout: u64,
        max_conns: usize,
        carriers: u16,
        meta: ProviderMeta,
        access_logger: Option<Arc<AccessLogger>>,
    ) -> Result<Self> {
        let endpoint = Endpoint::parse(to);
        let socket = transport::connect(&endpoint, insecure).await?;
        let (opener, acceptor) = mux::client(socket);
        let mut control = Delimited::with_label(
            opener
                .open()
                .await
                .context("failed to open control stream")?,
            "client/provider",
        );

        // Send the registration first so the lazily-opened substream is announced
        // before the (server-initiated) auth handshake (see client `new`). The
        // note and a Basic-auth-enabled flag ride along for the admin page; the
        // credentials themselves never leave this provider.
        control
            .send(ClientMessage::HelloSecret {
                quic_cert: crate::holepunch::local_cert_fingerprint(),
                id: tcp_secret_id.to_string(),
                notes: meta.notes.clone(),
                basic_auth: meta.basic_auth.is_some(),
                carriers,
                udp,
                auto_reconnect: meta.auto_reconnect,
                webserver_log: access_logger.is_some(),
                nat_udp_preferred_port: udp_port,
                nat_udp_release_timeout,
                stun_server: stun_server.map(|s| s.to_string()),
                upnp: gather.port_map,
                try_port_prediction: gather.port_prediction,
                max_conns,
                local_host: Some(local_host.to_string()),
                local_port,
                // This provider beats (`sends_ctrl_heartbeat: true` below), so
                // the server may transport-reap it (plan 005, D3).
                ctrl_heartbeat_ms: crate::liveness::ctrl_heartbeat_declared_ms(),
                client_version: crate::shared::client_version_for_wire(),
            })
            .await?;
        if let Some(secret) = secret {
            Authenticator::new(secret)
                .client_handshake(&mut control)
                .await?;
        }
        match control.recv_timeout().await? {
            Some(ServerMessage::Ok) => {}
            Some(ServerMessage::Error(message)) => bail!("server error: {message}"),
            Some(ServerMessage::Warning(msg)) => {
                tracing::warn!("{msg}");
                bail!("unexpected warning during secret registration")
            }
            Some(ServerMessage::Challenge(_)) => {
                bail!("server requires authentication, but no client secret was provided");
            }
            Some(_) => bail!("unexpected response to secret registration"),
            None => bail!("unexpected EOF"),
        }
        info!(tcp_secret_id, "registered secret tunnel");

        // Carrier pool: like a public tunnel, if more than one carrier is requested
        // the server replies with a token and how many extra connections to open.
        // Each extra joins the pool; the server round-robins relayed substreams
        // across them. Failures are non-fatal (degrade to those that connected; the
        // re-dial timer tops up later).
        let mut carrier_acceptors = Vec::new();
        let mut carrier_dialer = None;
        if carriers > 1 {
            match control.recv_timeout().await? {
                Some(ServerMessage::CarrierToken { token, extra }) => {
                    for _ in 0..extra {
                        match open_carrier(&endpoint, insecure, secret, &token, None).await {
                            Ok(pair) => carrier_acceptors.push(pair),
                            Err(err) => warn!(%err, "failed to open carrier connection"),
                        }
                    }
                    info!(
                        opened = carrier_acceptors.len(),
                        requested = extra,
                        "provider carrier pool established"
                    );
                    if extra > 0 {
                        carrier_dialer = Some(CarrierDialer {
                            endpoint: endpoint.clone(),
                            insecure,
                            secret: secret.map(str::to_string),
                            token,
                            target_extra: Arc::new(AtomicUsize::new(extra as usize)),
                            scope: None,
                        });
                    }
                }
                Some(ServerMessage::Error(message)) => bail!("server error: {message}"),
                Some(ServerMessage::Warning(msg)) => {
                    tracing::warn!("{msg}");
                    bail!("unexpected warning during carrier setup")
                }
                other => bail!("expected carrier token, got {other:?}"),
            }
        }

        // When the direct-path mode is requested, gather UDP candidates and offer
        // them to the server now; the actual punch happens later in `listen` when
        // a consumer arrives and the server replies with `UdpPunch`.
        #[cfg(feature = "udp")]
        let udp_socket = if udp {
            if secret.is_none() {
                warn!(
                    "--udp without --secret: the direct-path token derives from an empty key, so \
                     its security rests only on the (random) server nonce and the control channel. \
                     Pass --secret for a strong token."
                );
            }
            match offer_provider_candidates(
                &mut control,
                &endpoint,
                stun_server,
                &gather,
                udp_port,
                0,
            )
            .await
            {
                Ok((socket, lease)) => Some((socket, lease)),
                Err(err) => {
                    warn!(%err, "udp candidate offer failed, relay only");
                    None
                }
            }
        } else {
            None
        };
        #[cfg(feature = "udp")]
        let (udp_socket, udp_lease) = match udp_socket {
            Some((socket, lease)) => (Some(socket), lease),
            None => (None, None),
        };
        #[cfg(not(feature = "udp"))]
        if udp {
            warn!("built without the `udp` feature; ignoring direct-path request");
        }

        #[cfg(feature = "udp")]
        let udp_cfg = udp.then(|| UdpProviderCfg {
            endpoint: endpoint.clone(),
            stun_server: stun_server.map(str::to_string),
            gather: gather.clone(),
            udp_port,
            permits: Arc::new(Semaphore::new(max_conns)),
            nat_udp_release_timeout: Duration::from_secs(nat_udp_release_timeout),
            linger_direct: Arc::new(AtomicBool::new(false)),
        });

        Ok(Client {
            control: Some(control),
            acceptor: Some(acceptor),
            local_host: local_host.to_string(),
            local_port,
            remote_port: 0,
            sends_ctrl_heartbeat: true,
            #[cfg(feature = "udp")]
            udp_socket,
            #[cfg(feature = "udp")]
            udp_lease,
            #[cfg(feature = "udp")]
            secret: secret.map(str::to_string),
            #[cfg(feature = "udp")]
            udp_cfg,
            #[cfg(feature = "udp")]
            vhost_udp: false,
            #[cfg(feature = "udp")]
            ssh_jump_udp: false,
            #[cfg(feature = "udp")]
            direct_endpoint: None,
            #[cfg(feature = "udp")]
            direct_key: None,
            #[cfg(feature = "udp")]
            direct_udp_carriers: 0,
            basic_auth: meta.basic_auth.as_deref().and_then(BasicAuth::parse),
            carrier_acceptors,
            carrier_dialer,
            webserver_log: access_logger.is_some(),
            access_logger,
            access_logger_dropped: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            vhost_subdomain: None,
            vhost_urls: None,
            scope: None,
        })
    }

    #[allow(clippy::too_many_arguments)]
    /// Connect to a bore server as a vhost subdomain provider.
    ///
    /// Sends `HelloVhost`, authenticates if a secret is provided, receives
    /// `VhostReady` with the public URL(s), then returns a ready `Client` whose
    /// `listen` loop accepts forwarded yamux substreams and splices them to
    /// `local_host:local_port`.
    pub async fn new_vhost_provider(
        local_host: &str,
        local_port: u16,
        to: &str,
        subdomain: &str,
        client_id: &str,
        secret: Option<&str>,
        insecure: bool,
        carriers: u16,
        meta: ProviderMeta,
        access_logger: Option<Arc<AccessLogger>>,
    ) -> Result<Self> {
        Self::new_vhost_provider_with_udp(
            local_host,
            local_port,
            to,
            subdomain,
            client_id,
            secret,
            insecure,
            carriers,
            false,
            meta,
            access_logger,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    /// Connect to a bore server as a vhost subdomain provider, optionally
    /// requesting the vhost QUIC direct data path.
    pub async fn new_vhost_provider_with_udp(
        local_host: &str,
        local_port: u16,
        to: &str,
        subdomain: &str,
        client_id: &str,
        secret: Option<&str>,
        insecure: bool,
        carriers: u16,
        udp: bool,
        meta: ProviderMeta,
        access_logger: Option<Arc<AccessLogger>>,
    ) -> Result<Self> {
        Self::new_vhost_provider_with_udp_inner(
            local_host,
            local_port,
            to,
            subdomain,
            client_id,
            secret,
            insecure,
            carriers,
            udp,
            meta,
            access_logger,
            None,
        )
        .await
    }

    /// Scoped vhost constructor used by transfer links. The scope must be
    /// created before this call so the yamux driver and every child task are
    /// owned from their first poll.
    #[allow(clippy::too_many_arguments)]
    #[allow(dead_code)]
    pub(crate) async fn new_vhost_provider_with_udp_scoped(
        local_host: &str,
        local_port: u16,
        to: &str,
        subdomain: &str,
        client_id: &str,
        secret: Option<&str>,
        insecure: bool,
        carriers: u16,
        udp: bool,
        meta: ProviderMeta,
        access_logger: Option<Arc<AccessLogger>>,
        scope: Arc<ClientScope>,
    ) -> Result<Self> {
        Self::new_vhost_provider_with_udp_inner(
            local_host,
            local_port,
            to,
            subdomain,
            client_id,
            secret,
            insecure,
            carriers,
            udp,
            meta,
            access_logger,
            Some(scope),
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn new_vhost_provider_with_udp_inner(
        local_host: &str,
        local_port: u16,
        to: &str,
        subdomain: &str,
        client_id: &str,
        secret: Option<&str>,
        insecure: bool,
        carriers: u16,
        udp: bool,
        meta: ProviderMeta,
        access_logger: Option<Arc<AccessLogger>>,
        scope: Option<Arc<ClientScope>>,
    ) -> Result<Self> {
        #[cfg(not(feature = "udp"))]
        if udp {
            warn!("built without udp support; ignoring --udp");
        }

        #[cfg(feature = "udp")]
        if udp && carriers as usize > crate::vhost::MAX_DIRECT_CARRIERS {
            warn!(
                requested = carriers,
                cap = crate::vhost::MAX_DIRECT_CARRIERS,
                "vhost --carriers exceeds the QUIC direct-pool cap; clamping (extra carriers would churn against the server cap)"
            );
        }

        let endpoint = Endpoint::parse(to);
        let transport_config = scope.as_ref().and_then(|scope| scope.transport_config());
        let socket = transport::connect_with_config(&endpoint, insecure, transport_config).await?;
        let (opener, acceptor) = match &scope {
            Some(scope) => mux::client_scoped(socket, Arc::clone(scope)),
            None => mux::client(socket),
        };
        let mut control = Delimited::with_label(
            opener
                .open()
                .await
                .context("failed to open control stream")?,
            "client/vhost",
        );

        control
            .send(ClientMessage::HelloVhost {
                subdomain: subdomain.to_string(),
                client_id: client_id.to_string(),
                notes: meta.notes.clone(),
                basic_auth: meta.basic_auth.is_some(),
                carriers,
                udp,
                webserver_log: access_logger.is_some(),
                auto_reconnect: meta.auto_reconnect,
                local_host: Some(local_host.to_string()),
                local_port,
                https_policy: meta.https_policy,
                backend_tls: meta.backend_tls,
                backend_tls_sni: meta.backend_tls_sni.clone(),
                // This client DOES send periodic heartbeats (see the Client
                // construction below), so the server may apply its recv-deadline
                // reaper to this registration. An older client omits the field
                // ⇒ `false` ⇒ the server keeps the legacy un-reaped path
                // (DEC-VE2).
                ctrl_heartbeat: true,
                // `--carriers auto` (0): the operator did not pick a count, so
                // the server may grow the pool when it sees bulk transfers
                // saturating it (phase 03.3). An explicit count is honoured
                // exactly and this stays `false`, so the server never sends a
                // message this client would not expect.
                auto_carriers: carriers == 0,
                // Same lockstep as `ctrl_heartbeat` (plan 005, D3).
                ctrl_heartbeat_ms: crate::liveness::ctrl_heartbeat_declared_ms(),
                client_version: crate::shared::client_version_for_wire(),
            })
            .await?;

        if let Some(secret) = secret {
            Authenticator::new(secret)
                .client_handshake(&mut control)
                .await?;
        }

        // A subdomain reserved with a key is challenged a second time.
        let mut reply = control.recv_timeout().await?;
        if let (Some(ServerMessage::Challenge(challenge)), Some(key)) =
            (&reply, meta.reservation_key.as_deref())
        {
            let tag = Authenticator::new(key).answer(challenge);
            control.send(ClientMessage::Authenticate(tag)).await?;
            reply = control.recv_timeout().await?;
        }
        let vhost_urls = match reply {
            Some(ServerMessage::VhostReady {
                http_url,
                https_url,
            }) => {
                if scope.is_none() {
                    if let Some(url) = &http_url {
                        info!(url, "vhost HTTP endpoint");
                    }
                    if let Some(url) = &https_url {
                        info!(url, "vhost HTTPS endpoint");
                    }
                }
                VhostUrls {
                    http_url,
                    https_url,
                }
            }
            Some(ServerMessage::Error(message)) => {
                return Err(anyhow::Error::new(VhostAttemptError::RegistrationRejected)
                    .context(format!("server error: {message}")));
            }
            Some(ServerMessage::Warning(msg)) => {
                tracing::warn!("{msg}");
                return Err(anyhow::Error::new(VhostAttemptError::Protocol)
                    .context("unexpected warning during vhost registration"));
            }
            Some(ServerMessage::Challenge(_)) => {
                return Err(
                    anyhow::Error::new(VhostAttemptError::Authentication).context(
                        "server requires authentication: pass --secret, or --reservation-key \
                         if this subdomain is reserved with a key",
                    ),
                );
            }
            Some(_) => {
                return Err(anyhow::Error::new(VhostAttemptError::Protocol)
                    .context("unexpected response to vhost registration"));
            }
            None => bail!("unexpected EOF"),
        };
        // A scoped transfer-link subdomain is a bearer credential.  Keep the
        // legacy vhost diagnostic for ordinary providers, but never emit the
        // scoped label because it would reconstruct the public URL in logs.
        if scope.is_none() {
            info!(%subdomain, "vhost provider ready");
        }

        let auto_carriers = carriers == 0;
        let mut carrier_acceptors = Vec::new();
        let mut carrier_dialer = None;
        // In auto mode the server issues a token with `extra: 0` — nothing is
        // dialed now, but the token has to be held so a later `SetCarrierTarget`
        // can be satisfied without a second handshake.
        if carriers > 1 || auto_carriers {
            match control.recv_timeout().await? {
                Some(ServerMessage::CarrierToken { token, extra }) => {
                    for _ in 0..extra {
                        match open_carrier(&endpoint, insecure, secret, &token, scope.clone()).await
                        {
                            Ok(pair) => carrier_acceptors.push(pair),
                            Err(err) => warn!(%err, "failed to open vhost carrier connection"),
                        }
                    }
                    info!(
                        opened = carrier_acceptors.len(),
                        requested = extra,
                        auto = auto_carriers,
                        "vhost carrier pool established"
                    );
                    if extra > 0 || auto_carriers {
                        carrier_dialer = Some(CarrierDialer {
                            endpoint: endpoint.clone(),
                            insecure,
                            secret: secret.map(str::to_string),
                            token,
                            target_extra: Arc::new(AtomicUsize::new(extra as usize)),
                            scope: scope.clone(),
                        });
                    }
                }
                Some(ServerMessage::Error(message)) => bail!("server error: {message}"),
                Some(ServerMessage::Warning(msg)) => {
                    tracing::warn!("{msg}");
                    bail!("unexpected warning during carrier setup")
                }
                other => {
                    if auto_carriers {
                        // `--carriers 0` needs a server that knows how to offer
                        // an auto token (phase 03.3). An older server ignores
                        // the additive `HelloVhost::auto_carriers` field and
                        // sends nothing here, so say exactly that instead of
                        // reporting a confusing protocol mismatch.
                        bail!(
                            "server did not offer a carrier token for --carriers 0 (auto); \
                             it does not support adaptive vhost carriers — use --carriers N \
                             (N >= 1) or upgrade the server (got {other:?})"
                        )
                    }
                    bail!("expected carrier token, got {other:?}")
                }
            }
        }

        #[cfg(feature = "udp")]
        let (direct_key, direct_endpoint_val, direct_udp_carriers) = if udp {
            (
                Some(subdomain.to_string()),
                Some(endpoint.clone()),
                crate::vhost::clamp_direct_carriers(carriers),
            )
        } else {
            (None, None, 0)
        };

        Ok(Client {
            control: Some(control),
            acceptor: Some(acceptor),
            local_host: local_host.to_string(),
            local_port,
            remote_port: 0,
            // Vhost providers ping the server every `CTRL_CLIENT_HEARTBEAT` so its
            // recv-deadline reaper never trips on a healthy idle tunnel. Must stay
            // in step with `ctrl_heartbeat: true` on the wire above: declaring the
            // capability without sending the frames converts a healthy tunnel into
            // a reaped one.
            sends_ctrl_heartbeat: true,
            #[cfg(feature = "udp")]
            udp_socket: None,
            #[cfg(feature = "udp")]
            secret: secret.map(str::to_string),
            #[cfg(feature = "udp")]
            udp_cfg: None,
            #[cfg(feature = "udp")]
            udp_lease: None,
            #[cfg(feature = "udp")]
            vhost_udp: udp,
            #[cfg(feature = "udp")]
            ssh_jump_udp: false,
            #[cfg(feature = "udp")]
            direct_endpoint: direct_endpoint_val,
            #[cfg(feature = "udp")]
            direct_key,
            #[cfg(feature = "udp")]
            direct_udp_carriers,
            basic_auth: meta.basic_auth.as_deref().and_then(BasicAuth::parse),
            carrier_acceptors,
            carrier_dialer,
            webserver_log: access_logger.is_some(),
            access_logger,
            access_logger_dropped: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            vhost_subdomain: Some(subdomain.to_string()),
            vhost_urls: Some(vhost_urls),
            scope,
        })
    }

    /// Returns the port publicly available on the remote.
    pub fn remote_port(&self) -> u16 {
        self.remote_port
    }

    /// Return the URLs received during vhost registration, if this is a vhost
    /// client. The returned reference is read-only and remains valid for the
    /// lifetime of the client.
    pub fn vhost_urls(&self) -> Option<&VhostUrls> {
        self.vhost_urls.as_ref()
    }

    #[cfg(test)]
    fn test_stub(vhost_urls: Option<VhostUrls>) -> Self {
        Self {
            control: None,
            acceptor: None,
            local_host: String::new(),
            local_port: 0,
            remote_port: 0,
            sends_ctrl_heartbeat: false,
            #[cfg(feature = "udp")]
            udp_socket: None,
            #[cfg(feature = "udp")]
            udp_lease: None,
            #[cfg(feature = "udp")]
            secret: None,
            #[cfg(feature = "udp")]
            udp_cfg: None,
            #[cfg(feature = "udp")]
            vhost_udp: false,
            #[cfg(feature = "udp")]
            ssh_jump_udp: false,
            #[cfg(feature = "udp")]
            direct_endpoint: None,
            #[cfg(feature = "udp")]
            direct_key: None,
            #[cfg(feature = "udp")]
            direct_udp_carriers: 0,
            basic_auth: None,
            carrier_acceptors: Vec::new(),
            carrier_dialer: None,
            webserver_log: false,
            access_logger: None,
            access_logger_dropped: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            vhost_subdomain: None,
            vhost_urls,
            scope: None,
        }
    }

    /// Spawn a task owned by this client when it has a scoped lifecycle. Legacy
    /// clients deliberately retain the historical detached-task semantics.
    fn spawn_task<F, T>(&self, task: F) -> Option<tokio::task::JoinHandle<T>>
    where
        F: std::future::Future<Output = T> + Send + 'static,
        T: Send + 'static,
    {
        match &self.scope {
            Some(scope) => scope.spawn(task),
            None => Some(tokio::spawn(task)),
        }
    }

    /// Register a native SSH jump-host provider over the normal bore control
    /// transport. Optional QUIC carriers use the server's shared direct endpoint;
    /// warm TCP carriers remain available for per-connection fallback.
    #[allow(clippy::too_many_arguments)]
    pub async fn new_ssh_jump_provider(
        local_host: &str,
        local_port: u16,
        to: &str,
        alias: &str,
        secret: Option<&str>,
        insecure: bool,
        carriers: u16,
        udp: bool,
        auto_reconnect: bool,
        notes: Option<String>,
    ) -> Result<Self> {
        let registration = crate::ssh_jump::SshJumpRegistration::new(
            alias,
            local_port,
            notes.as_deref(),
            carriers,
            udp,
            auto_reconnect,
            local_host,
            local_port,
        )?;
        #[cfg(not(feature = "udp"))]
        if udp {
            warn!("built without udp support; ignoring SSH jump --udp");
        }
        #[cfg(feature = "udp")]
        if udp && carriers as usize > crate::vhost::MAX_DIRECT_CARRIERS {
            warn!(
                requested = carriers,
                cap = crate::vhost::MAX_DIRECT_CARRIERS,
                "SSH jump --carriers exceeds the QUIC direct-pool cap; clamping"
            );
        }
        let endpoint = Endpoint::parse(to);
        let socket = transport::connect(&endpoint, insecure).await?;
        let (opener, acceptor) = mux::client(socket);
        let mut control = Delimited::with_label(
            opener
                .open()
                .await
                .context("failed to open SSH jump control stream")?,
            "client/ssh-jump-provider",
        );

        control
            .send(ClientMessage::HelloSshJump {
                alias: registration.alias.clone(),
                ssh_port: registration.ssh_port,
                notes: registration.notes.clone(),
                carriers: registration.carriers,
                udp: registration.udp,
                auto_reconnect: registration.auto_reconnect,
                local_host: registration.local_host.clone(),
                local_port: registration.local_port,
                // This provider beats (`sends_ctrl_heartbeat: true` below), so
                // the server may transport-reap it (plan 005, D3).
                ctrl_heartbeat_ms: crate::liveness::ctrl_heartbeat_declared_ms(),
                client_version: crate::shared::client_version_for_wire(),
            })
            .await?;
        if let Some(secret) = secret {
            Authenticator::new(secret)
                .client_handshake(&mut control)
                .await?;
        }
        let (hostname, remote_port) = match control.recv_timeout().await? {
            Some(ServerMessage::SshJumpReady { hostname, port }) => (hostname, port),
            Some(ServerMessage::Error(message)) => bail!("server error: {message}"),
            Some(ServerMessage::Challenge(_)) => {
                bail!("server requires authentication, but no client secret was provided")
            }
            Some(other) => bail!("unexpected SSH jump registration response: {other:?}"),
            None => bail!("unexpected EOF during SSH jump registration"),
        };
        if remote_port != registration.ssh_port {
            bail!(
                "server returned SSH jump port {remote_port}, expected {}",
                registration.ssh_port
            );
        }

        let mut carrier_acceptors = Vec::new();
        let mut carrier_dialer = None;
        if carriers > 1 {
            match control.recv_timeout().await? {
                Some(ServerMessage::CarrierToken { token, extra }) => {
                    for _ in 0..extra {
                        match open_carrier(&endpoint, insecure, secret, &token, None).await {
                            Ok(pair) => carrier_acceptors.push(pair),
                            Err(err) => warn!(%err, "failed to open SSH jump carrier"),
                        }
                    }
                    if extra > 0 {
                        carrier_dialer = Some(CarrierDialer {
                            endpoint: endpoint.clone(),
                            insecure,
                            secret: secret.map(str::to_string),
                            token,
                            target_extra: Arc::new(AtomicUsize::new(extra as usize)),
                            scope: None,
                        });
                    }
                }
                Some(ServerMessage::Error(message)) => bail!("server error: {message}"),
                other => bail!("expected SSH jump carrier token, got {other:?}"),
            }
        }

        #[cfg(feature = "udp")]
        let (direct_key, direct_endpoint, direct_udp_carriers) = if udp {
            (
                Some(crate::ssh_jump::direct_key(&registration.alias)),
                Some(endpoint.clone()),
                crate::vhost::clamp_direct_carriers(carriers),
            )
        } else {
            (None, None, 0)
        };
        let proxy_jump_host = if endpoint.host.contains(':') {
            format!("[{}]:{}", endpoint.host, endpoint.port)
        } else {
            format!("{}:{}", endpoint.host, endpoint.port)
        };
        info!(%hostname, port = remote_port, "SSH jump host ready");
        if remote_port == 22 {
            info!("connect with: ssh -J {proxy_jump_host} {hostname}");
        } else {
            info!("connect with: ssh -J {proxy_jump_host} -p {remote_port} {hostname}");
        }

        Ok(Self {
            control: Some(control),
            acceptor: Some(acceptor),
            local_host: local_host.to_string(),
            local_port,
            remote_port,
            sends_ctrl_heartbeat: true,
            #[cfg(feature = "udp")]
            udp_socket: None,
            #[cfg(feature = "udp")]
            udp_lease: None,
            #[cfg(feature = "udp")]
            secret: secret.map(str::to_string),
            #[cfg(feature = "udp")]
            udp_cfg: None,
            #[cfg(feature = "udp")]
            vhost_udp: false,
            #[cfg(feature = "udp")]
            ssh_jump_udp: udp,
            #[cfg(feature = "udp")]
            direct_endpoint,
            #[cfg(feature = "udp")]
            direct_key,
            #[cfg(feature = "udp")]
            direct_udp_carriers,
            basic_auth: None,
            carrier_acceptors,
            carrier_dialer,
            webserver_log: false,
            access_logger: None,
            access_logger_dropped: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            vhost_subdomain: None,
            vhost_urls: None,
            scope: None,
        })
    }

    /// Start the client, listening for new connections.
    pub async fn listen(mut self) -> Result<()> {
        let mut control = self.control.take().unwrap();
        let mut acceptor = self.acceptor.take().unwrap();
        let carrier_acceptors = std::mem::take(&mut self.carrier_acceptors);
        let carrier_dialer = self.carrier_dialer.take();
        #[cfg(feature = "udp")]
        let mut udp_socket = self.udp_socket.take();
        #[cfg(feature = "udp")]
        let mut udp_lease = self.udp_lease.take();
        #[cfg(feature = "udp")]
        let mut lease_changed_rx = udp_lease.as_ref().map(|l| l.changed());
        #[cfg(not(feature = "udp"))]
        let mut lease_changed_rx: Option<
            tokio::sync::watch::Receiver<std::net::SocketAddr>,
        > = None;
        // Fresh generation per re-offer round (broker normalizes across peers).
        #[cfg(feature = "udp")]
        let mut offer_generation: u32 = 0;
        #[cfg(feature = "udp")]
        let secret = self.secret.clone();
        #[cfg(feature = "udp")]
        let vhost_udp = self.vhost_udp;
        #[cfg(not(feature = "udp"))]
        let vhost_udp = false;
        #[cfg(feature = "udp")]
        let ssh_jump_udp = self.ssh_jump_udp;
        #[cfg(not(feature = "udp"))]
        let ssh_jump_udp = false;
        #[cfg(feature = "udp")]
        let direct_endpoint = self.direct_endpoint.clone();
        #[cfg(not(feature = "udp"))]
        let _direct_endpoint: Option<Endpoint> = None;
        #[cfg(feature = "udp")]
        let direct_key = self.direct_key.clone();
        #[cfg(not(feature = "udp"))]
        let direct_key: Option<String> = None;
        // Target width of the QUIC direct carrier pool, and a counter of
        // established-or-establishing carriers so each offer only opens the
        // shortfall (no double-provisioning, no exceeding the target).
        #[cfg(feature = "udp")]
        let direct_udp_target = self.direct_udp_carriers.max(1) as usize;
        #[cfg(feature = "udp")]
        let direct_live = Arc::new(AtomicUsize::new(0));
        // A direct carrier signals here once it is established, so the loop can
        // reset the renewal backoff (success path moved off the listen task).
        #[cfg(feature = "udp")]
        let (direct_up_tx, mut direct_up_rx) = mpsc::unbounded_channel::<()>();
        #[cfg(not(feature = "udp"))]
        let (_direct_up_tx, mut direct_up_rx) = mpsc::unbounded_channel::<()>();
        #[cfg(feature = "udp")]
        let (direct_renew_tx, mut direct_renew_rx) = mpsc::unbounded_channel::<()>();
        #[cfg(not(feature = "udp"))]
        let (_direct_renew_tx, mut direct_renew_rx) = mpsc::unbounded_channel::<()>();
        #[cfg(feature = "udp")]
        let mut direct_renew_backoff = crate::reconnect::Backoff::new_with(2, 32);
        #[cfg(feature = "udp")]
        let mut direct_renew_sleep: Option<std::pin::Pin<Box<tokio::time::Sleep>>> = None;
        #[cfg(not(feature = "udp"))]
        let mut direct_renew_sleep: Option<std::pin::Pin<Box<tokio::time::Sleep>>> = None;
        // Once the direct path is up, later `UdpPunch` messages (a new or
        // reconnecting consumer) are forwarded here to re-punch the NAT.
        #[cfg(feature = "udp")]
        let mut punch_tx: Option<mpsc::UnboundedSender<Vec<SocketAddr>>> = None;
        #[cfg(feature = "udp")]
        let mut udp_reoffer_failures: u32 = 0;
        // Port-release detection state for the preferred UDP port.
        #[cfg(feature = "udp")]
        let mut preferred_port_remapped = false;
        #[cfg(feature = "udp")]
        let mut next_preferred_port_check = tokio::time::Instant::now();
        // Mutable: a peer that stops READING the control substream makes the
        // client stand its heartbeat down for the rest of the session rather
        // than wedge the whole listen loop. See `beat_once`.
        let mut sends_ctrl_heartbeat = self.sends_ctrl_heartbeat;
        let scope_token = self.scope.as_ref().map(|scope| scope.token());
        // Server-silence deadline (D2). The server heartbeats this connection
        // every 500 ms, so ANY inbound byte going missing for the deadline means
        // the path is dead even though TCP still says ESTABLISHED — the kernel
        // would take ≈15 min to agree, because our own heartbeats keep data
        // unacknowledged and SO_KEEPALIVE only probes an idle socket. Checked on
        // its own tick, never as `timeout(recv)` (DEC-VE3).
        let silence = crate::liveness::client_silence_deadline();
        let mut liveness_tick = crate::liveness::LivenessTicker::new(silence);
        let main_activity = acceptor.activity();
        let this = Arc::new(self);

        // Carrier pool: pump each extra carrier's accepted data substreams into a
        // shared channel the listen loop drains exactly like the main acceptor. A
        // liveness counter drives the re-dial timer that keeps the pool full.
        let (carrier_tx, mut carrier_rx) = mpsc::unbounded_channel::<mux::Stream>();
        let carrier_live = Arc::new(AtomicUsize::new(0));
        let carriers = crate::liveness::ConnActivities::default();
        for (control_keepalive, acc) in carrier_acceptors {
            spawn_carrier_pump(
                &this,
                control_keepalive,
                acc,
                carrier_tx.clone(),
                Arc::clone(&carrier_live),
                &carriers,
            );
        }
        let carrier_redial_inflight = Arc::new(AtomicBool::new(false));
        let mut carrier_redial = tokio::time::interval(CARRIER_REDIAL_INTERVAL);
        // Retry the provider's UDP candidate offer if the initial one failed, so a
        // transient bootstrap problem does not leave the provider relay-only for
        // the whole session (the consumer already retries; the provider did not).
        // The first tick fires immediately, re-offering at once if needed.
        let mut udp_retry = tokio::time::interval(Duration::from_secs(15));
        // Every tunnel kind that the server reaps on a receive deadline pings it
        // periodically, so the reaper never trips on a healthy idle peer (a yamux
        // substream hides a half-open one). Secret providers, vhost providers,
        // SSH-jump providers and — since P-4 — public tunnels all set
        // `sends_ctrl_heartbeat`; the branch below is disabled for anything that
        // does not, and the server correspondingly never applies a deadline to
        // it (DEC-VE2).
        let mut ctrl_heartbeat = {
            let mut t = tokio::time::interval(crate::secret::ctrl_client_heartbeat());
            t.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            t
        };
        loop {
            tokio::select! {
                _ = wait_for_scope_cancel(scope_token.clone()) => return Ok(()),
                _ = liveness_tick.tick() => {
                    if let Some(deadline) = silence {
                        let idle = main_activity.inbound_idle();
                        if idle >= deadline {
                            // Terminate rather than close: a graceful close
                            // would queue behind data the dead path never
                            // drains. Every substream ends now, so the
                            // proxied connections fail fast instead of
                            // hanging, and `--auto-reconnect` takes over.
                            main_activity.terminate();
                            let carriers = carriers.terminate_all();
                            // Ordered before `punch_tx` drops with this frame.
                            #[cfg(feature = "udp")]
                            if let Some(cfg) = &this.udp_cfg {
                                cfg.linger_direct.store(true, Ordering::SeqCst);
                            }
                            warn!(
                                ?idle,
                                ?deadline,
                                carriers,
                                "server silent; the connection is lost, dropping it"
                            );
                            bail!("server silent for {idle:?} (connection lost)");
                        }
                    }
                }
                _ = ctrl_heartbeat.tick(), if sends_ctrl_heartbeat => {
                    match beat_once(&mut control).await {
                        CtrlBeat::Sent => {}
                        CtrlBeat::Closed => return Ok(()),
                        CtrlBeat::PeerNotReading => {
                            warn!(
                                timeout = ?crate::secret::ctrl_heartbeat_send_timeout(),
                                "control heartbeat write blocked: the server is not reading \
                                 this tunnel's control substream. Standing the heartbeat down \
                                 for this session — continuing to beat would fill the stream's \
                                 flow-control credit and stall the whole tunnel. A server that \
                                 predates the public-tunnel control read arm behaves exactly \
                                 like this; upgrade the server."
                            );
                            sends_ctrl_heartbeat = false;
                        }
                    }
                }
                // Drain the control substream so the server's heartbeats are read;
                // this also surfaces server errors and connection teardown.
                message = control.recv() => {
                    match message? {
                        Some(ServerMessage::Heartbeat) => (),
                        Some(ServerMessage::Error(err)) => error!(%err, "server error"),
                        Some(ServerMessage::Hello(_)) => warn!("unexpected hello"),
                        Some(ServerMessage::CarrierToken { .. }) => warn!("unexpected carrier token"),
                        Some(ServerMessage::Challenge(_)) => warn!("unexpected challenge"),
                        Some(ServerMessage::Ok) => warn!("unexpected ok"),
                        // Web-transfer owner replies; a local/vhost/secret
                        // client never opens an owner session, so these cannot
                        // arrive here.
                        Some(ServerMessage::WebTransferRoomCreated { .. })
                        | Some(ServerMessage::WebTransferRoomResumed { .. }) => {
                            warn!("unexpected web-transfer room reply")
                        }
                        // Phase 03.3: the server is telling us how many carriers
                        // it currently wants. Raising the target tops the pool up
                        // NOW rather than at the next re-dial tick — the request
                        // is already rate-limited server-side and the point is to
                        // help the small request that triggered it. Lowering it
                        // only stops future top-ups: an established carrier is
                        // never closed here, because a proxied connection is
                        // pinned to its carrier for its whole life (N-5).
                        Some(ServerMessage::SetCarrierTarget { target }) => {
                            match &carrier_dialer {
                                Some(dialer) => {
                                    let extra = target.saturating_sub(1) as usize;
                                    let previous =
                                        dialer.target_extra.swap(extra, Ordering::Relaxed);
                                    if extra > previous {
                                        info!(target, "server raised the carrier target");
                                        maybe_redial_carriers(
                                            &this,
                                            dialer,
                                            &carrier_tx,
                                            &carrier_live,
                                            &carrier_redial_inflight,
                                            &carriers,
                                        );
                                    } else if extra < previous {
                                        info!(
                                            target,
                                            "server lowered the carrier target; keeping live carriers"
                                        );
                                    }
                                }
                                // Only an `auto_carriers` provider is sent this,
                                // and such a provider always holds a dialer, so
                                // this is a server-side bug rather than a
                                // condition to handle.
                                None => warn!("carrier target set without a carrier token"),
                            }
                        }
                        Some(ServerMessage::UdpPunch {
                            nonce,
                            peer,
                            peer_selected_stun,
                            tuning,
                            peer_id: _,
                            v2,
                            // Provider role: the consumer reports the pair's
                            // path (S-1), so this side ignores the capability.
                            path_report: _,
                            // The listener has no certificate to check.
                            peer_cert: _,
                        }) => {
                            #[cfg(feature = "udp")]
                            {
                                info!(
                                    role = "provider",
                                    peer_candidates = ?peer,
                                    peer_selected_stun = ?peer_selected_stun,
                                    v2_generation = v2.as_ref().map(|v| v.generation),
                                    v2_typed = v2.as_ref().map(|v| v.peer_typed.len()),
                                    "provider received udp punch request"
                                );
                                if let Some(tx) = &punch_tx {
                                    // Direct path already up: re-punch toward the
                                    // new/reconnecting consumer (the nonce is stable).
                                    // Unbounded so a burst of consumers never drops a
                                    // re-punch (payloads are tiny, peers bounded).
                                    let _ = tx.send(peer);
                                } else if let Some(socket) = udp_socket.take() {
                                    let token =
                                        crate::holepunch::derive_token(secret.as_deref(), &nonce);
                                    let (tx, rx) = mpsc::unbounded_channel();
                                    punch_tx = Some(tx);
                                    let permits = this
                                        .udp_cfg
                                        .as_ref()
                                        .map(|c| Arc::clone(&c.permits))
                                        .expect("provider udp cfg present when a socket exists");
                                    let owner = Arc::clone(&this);
                                    let task_client = Arc::clone(&this);
                                    owner.spawn_task(async move {
                                        if let Err(err) =
                                            provider_direct(
                                                socket,
                                                peer,
                                                token,
                                                tuning,
                                                task_client,
                                                rx,
                                                permits,
                                                v2,
                                            )
                                            .await
                                        {
                                            warn!(%err, "direct provider path ended");
                                        }
                                    });
                                } else {
                                    warn!("unexpected udp punch");
                                }
                            }
                            #[cfg(not(feature = "udp"))]
                            {
                                let _ = tuning;
                                let _ = (nonce, peer, peer_selected_stun, v2);
                                warn!("unexpected udp punch");
                            }
                        }
                        Some(ServerMessage::UdpStunHint { stun_server }) => {
                            warn!(?stun_server, "unexpected udp stun hint")
                        }
                        Some(ServerMessage::UdpUnavailable) => warn!("unexpected udp unavailable"),
                        Some(ServerMessage::TestUdpWaiting) => warn!("unexpected udp diagnostic wait"),
                        Some(ServerMessage::TestUdpStart { .. }) => warn!("unexpected udp diagnostic start"),
                        Some(ServerMessage::VhostReady { .. }) => warn!("unexpected vhost ready"),
                        Some(ServerMessage::VhostUdp { port, nonce, tuning, cert }) => {
                            #[cfg(feature = "udp")]
                            if vhost_udp {
                                let Some(endpoint) = direct_endpoint.as_ref() else {
                                    warn!("vhost udp offer received without an endpoint context");
                                    continue;
                                };
                                let Some(key) = direct_key.as_deref() else {
                                    warn!("vhost udp offer received without a subdomain context");
                                    continue;
                                };

                                let server_addr = match resolve_direct_server_addr(endpoint, port).await {
                                    Ok(addr) => addr,
                                    Err(err) => {
                                        warn!(%err, "failed to resolve direct udp endpoint; using TCP relay");
                                        let _ = direct_renew_tx.send(());
                                        continue;
                                    }
                                };
                                let token = crate::holepunch::derive_token(secret.as_deref(), &nonce);
                                let pin = match crate::holepunch::decode_cert_pin(cert.as_deref()) {
                                    Ok(pin) => pin,
                                    Err(err) => {
                                        warn!(%err, "invalid direct udp offer; using TCP relay");
                                        continue;
                                    }
                                };

                                let current = direct_live.load(Ordering::Relaxed);
                                let need = direct_udp_target.saturating_sub(current);
                                if need == 0 {
                                    continue;
                                }
                                info!(need, target = direct_udp_target, "establishing direct udp carriers");
                                for _ in 0..need {
                                    direct_live.fetch_add(1, Ordering::Relaxed);
                                    spawn_direct(
                                        Arc::clone(&this),
                                        server_addr,
                                        key.to_string(),
                                        token,
                                        tuning,
                                        pin,
                                        Arc::clone(&direct_live),
                                        direct_renew_tx.clone(),
                                        direct_up_tx.clone(),
                                    );
                                }
                            } else {
                                warn!("unexpected vhost udp offer");
                            }
                            #[cfg(not(feature = "udp"))]
                            {
                                let _ = (port, nonce, tuning, cert);
                                warn!("unexpected vhost udp offer");
                            }
                        }
                        Some(ServerMessage::PublicUdp { port, nonce, tuning, cert }) => {
                            #[cfg(feature = "udp")]
                            if let Some(key) = direct_key.as_deref() {
                                let Some(endpoint) = direct_endpoint.as_ref() else {
                                    warn!("public udp offer received without an endpoint context");
                                    continue;
                                };

                                let server_addr = match resolve_direct_server_addr(endpoint, port).await {
                                    Ok(addr) => addr,
                                    Err(err) => {
                                        warn!(%err, port, "failed to resolve public udp endpoint; using TCP relay");
                                        let _ = direct_renew_tx.send(());
                                        continue;
                                    }
                                };
                                let token = crate::holepunch::derive_token(secret.as_deref(), &nonce);
                                let pin = match crate::holepunch::decode_cert_pin(cert.as_deref()) {
                                    Ok(pin) => pin,
                                    Err(err) => {
                                        warn!(%err, "invalid direct udp offer; using TCP relay");
                                        continue;
                                    }
                                };

                                let current = direct_live.load(Ordering::Relaxed);
                                let need = direct_udp_target.saturating_sub(current);
                                if need == 0 {
                                    continue;
                                }
                                info!(port, need, target = direct_udp_target, "establishing public direct udp carriers");
                                for _ in 0..need {
                                    direct_live.fetch_add(1, Ordering::Relaxed);
                                    spawn_direct(
                                        Arc::clone(&this),
                                        server_addr,
                                        key.to_string(),
                                        token,
                                        tuning,
                                        pin,
                                        Arc::clone(&direct_live),
                                        direct_renew_tx.clone(),
                                        direct_up_tx.clone(),
                                    );
                                }
                            } else {
                                warn!("unexpected public udp offer (not a public tunnel with --udp)");
                            }
                            #[cfg(not(feature = "udp"))]
                            {
                                let _ = (port, nonce, tuning, cert);
                                warn!("unexpected public udp offer");
                            }
                        }
                        Some(ServerMessage::SshJumpReady { .. }) => {
                            warn!("unexpected ssh jump ready")
                        }
                        Some(ServerMessage::SshJumpUdp { port, nonce, tuning, cert }) => {
                            #[cfg(feature = "udp")]
                            if ssh_jump_udp {
                                let Some(endpoint) = direct_endpoint.as_ref() else {
                                    warn!("SSH jump udp offer received without endpoint context");
                                    continue;
                                };
                                let Some(key) = direct_key.as_deref() else {
                                    warn!("SSH jump udp offer received without alias context");
                                    continue;
                                };
                                let server_addr = match resolve_direct_server_addr(endpoint, port).await {
                                    Ok(addr) => addr,
                                    Err(err) => {
                                        warn!(%err, key, "failed to resolve SSH jump direct udp endpoint; using TCP relay");
                                        let _ = direct_renew_tx.send(());
                                        continue;
                                    }
                                };
                                let token = crate::holepunch::derive_token(secret.as_deref(), &nonce);
                                let pin = match crate::holepunch::decode_cert_pin(cert.as_deref()) {
                                    Ok(pin) => pin,
                                    Err(err) => {
                                        warn!(%err, "invalid direct udp offer; using TCP relay");
                                        continue;
                                    }
                                };
                                let current = direct_live.load(Ordering::Relaxed);
                                let need = direct_udp_target.saturating_sub(current);
                                if need == 0 {
                                    continue;
                                }
                                info!(key, need, target = direct_udp_target,
                                    "establishing SSH jump direct udp carriers");
                                for _ in 0..need {
                                    direct_live.fetch_add(1, Ordering::Relaxed);
                                    spawn_direct(
                                        Arc::clone(&this),
                                        server_addr,
                                        key.to_string(),
                                        token,
                                        tuning,
                                        pin,
                                        Arc::clone(&direct_live),
                                        direct_renew_tx.clone(),
                                        direct_up_tx.clone(),
                                    );
                                }
                            } else {
                                warn!("unexpected SSH jump udp offer");
                            }
                            #[cfg(not(feature = "udp"))]
                            {
                                let _ = (port, nonce, tuning, cert);
                                warn!("unexpected SSH jump udp offer");
                            }
                        }
                        Some(ServerMessage::VpnReady { .. }) => warn!("unexpected vpn ready"),
                        Some(ServerMessage::VpnError(err)) => error!(%err, "vpn error"),
                        Some(ServerMessage::VpnPeerJoin { .. }) => warn!("unexpected vpn peer join in 1:1 mode"),
                        Some(ServerMessage::VpnPeerLeave { .. }) => warn!("unexpected vpn peer leave in 1:1 mode"),
                        Some(ServerMessage::Warning(msg)) => tracing::warn!("{msg}"),
                        None => return Ok(()),
                    }
                }
                _ = async {
                    if let Some(sleep) = &mut direct_renew_sleep {
                        sleep.as_mut().await;
                    }
                }, if direct_renew_sleep.is_some() => {
                    direct_renew_sleep = None;
                    if let Some(key) = direct_key.as_deref() {
                        if ssh_jump_udp {
                            let Some(alias) = key.strip_prefix("jump:") else {
                                warn!(key, "invalid SSH jump direct key during renewal");
                                continue;
                            };
                            info!(%alias, "requesting SSH jump udp renewal");
                            if control
                                .send(ClientMessage::SshJumpUdpRenew {
                                    alias: alias.to_string(),
                                })
                                .await
                                .is_err()
                            {
                                return Ok(());
                            }
                        } else if vhost_udp {
                            info!("requesting vhost udp renewal");
                            if control
                                .send(ClientMessage::VhostUdpRenew {
                                    subdomain: key.to_string(),
                                })
                                .await
                                .is_err()
                            {
                                return Ok(());
                            }
                        } else {
                            // Public tunnel: extract port from "port:N" key
                            if let Some(port_str) = key.strip_prefix("port:") {
                                if let Ok(port) = port_str.parse::<u16>() {
                                    info!(port, "requesting public udp renewal");
                                    if control
                                        .send(ClientMessage::PublicUdpRenew { port })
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
                renew = direct_renew_rx.recv() => {
                    #[cfg(not(feature = "udp"))]
                    let _ = renew;
                    #[cfg(feature = "udp")]
                    if renew.is_some() && direct_key.is_some() && direct_renew_sleep.is_none() {
                        let delay = direct_renew_backoff.next_delay();
                        if vhost_udp {
                            info!(next_retry_s = delay.as_secs(), "scheduling direct udp renewal");
                        } else {
                            info!(
                                key = direct_key.as_deref().unwrap_or_default(),
                                next_retry_s = delay.as_secs(),
                                "scheduling direct udp renewal"
                            );
                        }
                        direct_renew_sleep = Some(Box::pin(tokio::time::sleep(delay)));
                    }
                }
                // A direct carrier came up: the path works, so clear the
                // renewal backoff — a later drop must retry promptly.
                up = direct_up_rx.recv() => {
                    #[cfg(not(feature = "udp"))]
                    let _ = up;
                    #[cfg(feature = "udp")]
                    if up.is_some() {
                        direct_renew_backoff.reset();
                        // Stand the renewal itself down ONLY once the pool has
                        // actually reached its target. Cancelling it
                        // unconditionally lost the shortfall in the ordinary
                        // mixed outcome — one carrier fails fast (renewal
                        // scheduled), another succeeds a moment later (renewal
                        // cancelled, queue drained) — and NOTHING else tops the
                        // direct pool up: unlike the TCP carrier pool, which has
                        // `carrier_redial.tick()`, the direct pool is renewed
                        // only by this signal. The tunnel then stayed below
                        // target for the whole life of the control connection.
                        if direct_renewal_stands_down(
                            direct_live.load(Ordering::Relaxed),
                            direct_udp_target,
                        ) {
                            direct_renew_sleep = None;
                            while direct_renew_rx.try_recv().is_ok() {}
                        }
                    }
                }
                // Managed port-mapping lease changed (Fase 5): the gateway
                // reassigned our external endpoint (renew answered a different
                // address, or it rebooted). The advertised router-mapped
                // candidate is stale — drop the idle punch socket so the
                // re-offer tick below announces fresh candidates with a new
                // generation. A LIVE direct path is left alone: its 5-tuple
                // still works, and the next negotiation re-gathers anyway.
                changed = lease_changed(&mut lease_changed_rx) => {
                    #[cfg(not(feature = "udp"))]
                    let _ = changed;
                    #[cfg(feature = "udp")]
                    if punch_tx.is_none() {
                        warn!(
                            external = %changed,
                            "managed port mapping changed; re-offering candidates with a fresh generation"
                        );
                        udp_socket = None;
                        udp_retry.reset_immediately();
                    } else {
                        info!(
                            external = %changed,
                            "managed port mapping changed while the direct path is up; \
                             new consumers will get the fresh candidate on the next offer"
                        );
                    }
                }
                // Periodically re-offer UDP candidates if the provider requested
                // `--udp` but has no active socket yet (initial offer failed and no
                // direct path is up). Bounded by STUN's own short timeouts.
                _ = udp_retry.tick() => {
                    #[cfg(feature = "udp")]
                    if punch_tx.is_none() && udp_socket.is_none() {
                        if let Some(cfg) = this.udp_cfg.as_ref() {
                            // Decide which port to use for this offer attempt.
                            let now = tokio::time::Instant::now();
                            let use_preferred = !preferred_port_remapped
                                || now >= next_preferred_port_check;
                            let effective_port = if use_preferred {
                                cfg.udp_port
                            } else {
                                0u16
                            };
                            if use_preferred && preferred_port_remapped {
                                next_preferred_port_check = now + cfg.nat_udp_release_timeout;
                            }
                            let was_checking_preferred = use_preferred && cfg.udp_port != 0
                                && preferred_port_remapped;
                            offer_generation = offer_generation.wrapping_add(1);
                            match offer_provider_candidates(
                                &mut control,
                                &cfg.endpoint,
                                cfg.stun_server.as_deref(),
                                &cfg.gather,
                                effective_port,
                                offer_generation,
                            )
                            .await
                            {
                                Ok((socket, lease)) => {
                                    udp_socket = Some(socket);
                                    // A fresh gather may carry a fresh managed
                                    // lease (Fase 5): hold it and re-arm the
                                    // change watcher.
                                    if let Some(lease) = lease {
                                        lease_changed_rx = Some(lease.changed());
                                        // Keep-alive slot: holding the Arc is the
                                        // point (renewal task lives while it does).
                                        #[allow(unused_assignments)]
                                        {
                                            udp_lease = Some(lease);
                                        }
                                    }
                                    udp_reoffer_failures = 0;
                                    // When checking the preferred port, verify preservation.
                                    if was_checking_preferred {
                                        resolve_stun_and_check(
                                            &cfg.endpoint, cfg.stun_server.as_deref(),
                                            cfg.udp_port, cfg.nat_udp_release_timeout,
                                            &mut preferred_port_remapped,
                                        ).await;
                                    } else if effective_port != 0 && !preferred_port_remapped {
                                        let was_remapped = resolve_stun_and_check(
                                            &cfg.endpoint, cfg.stun_server.as_deref(),
                                            cfg.udp_port, cfg.nat_udp_release_timeout,
                                            &mut preferred_port_remapped,
                                        ).await;
                                        if !was_remapped {
                                            info!("provider udp candidate offer succeeded on retry");
                                        }
                                    } else {
                                        info!("provider udp candidate offer succeeded on retry");
                                    }
                                }
                                Err(err) => {
                                    udp_reoffer_failures += 1;
                                    if udp_reoffer_failures == 1 {
                                        warn!(%err, "provider udp re-offer failed; will retry in 15s");
                                    } else {
                                        debug!(%err, "provider udp re-offer failed (attempt {})", udp_reoffer_failures);
                                    }
                                }
                            }
                        }
                    }
                }
                // A data substream from one of the extra carrier connections. We
                // hold `carrier_tx`, so `recv` never yields `None` spuriously; a
                // dead carrier just stops feeding (and is re-dialed below).
                stream = carrier_rx.recv() => {
                    if let Some(stream) = stream {
                        spawn_handle(&this, stream, BackendPath::RelayTcp);
                    }
                }
                // Keep the carrier pool topped up: if any carrier dropped, re-dial
                // the shortfall off the loop so accept/forward never stalls.
                _ = carrier_redial.tick() => {
                    if let Some(dialer) = &carrier_dialer {
                        maybe_redial_carriers(
                            &this,
                            dialer,
                            &carrier_tx,
                            &carrier_live,
                            &carrier_redial_inflight,
                            &carriers,
                        );
                    }
                }
                stream = acceptor.accept() => {
                    let Some(stream) = stream else {
                        return Ok(());
                    };
                    spawn_handle(&this, stream, BackendPath::RelayTcp);
                }
            }
        }
    }

    /// Splice one forwarded stream (a yamux substream on the relay path, or a
    /// native QUIC bidi on the direct path) to a fresh local connection. Generic
    /// over the carrier stream so both data paths share the same logic.
    async fn handle_connection<S: AsyncRead + AsyncWrite + Unpin>(
        &self,
        mut stream: S,
        path: BackendPath,
    ) -> Result<()> {
        // Read the server's readiness marker with optional caller IP forwarding (Phase 3).
        let real_ip = mux::read_stream_ready(&mut stream, self.webserver_log).await?;

        // Enforce HTTP Basic auth (secret-tunnel providers only). The gate reads
        // the request head off the substream; on success that head is replayed to
        // the local service, on failure a 401 was already returned to the visitor.
        let prefix = if let Some(auth) = &self.basic_auth {
            match basicauth::gate(&mut stream, auth, self.vhost_subdomain.is_some()).await? {
                Gate::Forward(prefix) => prefix,
                Gate::Reject => return Ok(()),
            }
        } else {
            Vec::new()
        };

        let mut local_conn = if let Some(scope) = &self.scope {
            tokio::select! {
                _ = scope.cancel.cancelled() => return Ok(()),
                result = connect_with_timeout(&self.local_host, self.local_port) => result?,
            }
        } else {
            connect_with_timeout(&self.local_host, self.local_port).await?
        };
        // Register the backend before forwarding any request bytes. The lease is
        // deliberately kept in this stack frame until the splice returns, and
        // therefore also covers half-close flushing.
        let _backend_path_lease = self
            .scope
            .as_ref()
            .and_then(|scope| scope.backend_path_hook())
            .and_then(|hook| match local_conn.local_addr() {
                Ok(peer) => hook(peer, path),
                Err(err) => {
                    debug!(%err, "could not observe local backend socket address");
                    None
                }
            });
        if !prefix.is_empty() {
            local_conn.write_all(&prefix).await?;
        }
        let buf = proxy_buffer_size();

        // Wrap with access tap if logging is enabled.
        if let Some(logger) = &self.access_logger {
            // Determine the log key and layout based on tunnel type.
            let (key, layout) = match &self.vhost_subdomain {
                Some(sub) => (sub.clone(), PathLayout::Flat),
                None => (self.remote_port.to_string(), PathLayout::Flat),
            };

            let tx = logger.sender_for(&key, layout);
            let mut tap = crate::weblog::HttpAccessTap::new(
                stream,
                real_ip.filter(|s| !s.is_empty()),
                tx,
                Arc::clone(&self.access_logger_dropped),
            );
            // The head the authentication gate consumed is part of the stream.
            tap.observe_consumed(&prefix);
            if let Some(scope) = &self.scope {
                tokio::select! {
                    result = tokio::io::copy_bidirectional_with_sizes(&mut local_conn, &mut tap, buf, buf) => { result?; }
                    _ = scope.cancel.cancelled() => {}
                }
            } else {
                tokio::io::copy_bidirectional_with_sizes(&mut local_conn, &mut tap, buf, buf)
                    .await?;
            }
        } else {
            // No logging: use stream directly.
            if let Some(scope) = &self.scope {
                tokio::select! {
                    result = tokio::io::copy_bidirectional_with_sizes(&mut local_conn, &mut stream, buf, buf) => { result?; }
                    _ = scope.cancel.cancelled() => {}
                }
            } else {
                tokio::io::copy_bidirectional_with_sizes(&mut local_conn, &mut stream, buf, buf)
                    .await?;
            }
        }

        Ok(())
    }
}

/// Spawn a task that dials the local service for a forwarded substream and splices
/// the two together. Shared by the main acceptor and every carrier-pool acceptor
/// so they handle a forwarded connection identically.
fn spawn_handle(this: &Arc<Client>, stream: mux::Stream, path: BackendPath) {
    let owner = Arc::clone(this);
    let task_client = Arc::clone(this);
    owner.spawn_task(
        async move {
            debug!("new connection");
            match task_client.handle_connection(stream, path).await {
                // Per-connection success is high-frequency, low-value: log it at
                // trace, matching the server and secret-relay paths (which trace
                // their per-connection closes). The arrival above stays at info.
                Ok(_) => trace!("connection exited"),
                Err(err) => warn!(%err, "connection exited with error"),
            }
        }
        .instrument(info_span!("proxy")),
    );
}

/// Resolve the public UDP address to dial for the server's direct QUIC endpoint.
/// Used by both vhost providers and public tunnels. The direct path currently
/// uses the IPv4 UDP stack, so prefer IPv4 answers and fail fast if none are available.
#[cfg(feature = "udp")]
async fn resolve_direct_server_addr(endpoint: &Endpoint, port: u16) -> Result<SocketAddr> {
    // Bounded: the caller is the control loop, which also beats and answers the
    // server. A resolver that drops queries must cost this one direct attempt
    // (the caller falls back to the warm TCP relay), not the tunnel's liveness.
    let lookup = tokio::net::lookup_host((endpoint.host.as_str(), port));
    timeout(crate::holepunch::STUN_RESOLVE_TIMEOUT, lookup)
        .await
        .with_context(|| {
            format!(
                "resolving direct udp endpoint {}:{port} timed out",
                endpoint.host
            )
        })?
        .with_context(|| {
            format!(
                "failed to resolve direct udp endpoint {}:{port}",
                endpoint.host
            )
        })?
        .find(SocketAddr::is_ipv4)
        .context("resolved no IPv4 address for the direct udp endpoint")
}

/// Whether a direct carrier coming up should stand the pending renewal down.
///
/// The policy, and the reason it is a named function rather than an inline
/// comparison: a carrier coming up proves the PATH works, which is why the
/// backoff is always reset — but it does not prove the POOL is whole. The
/// renewal used to be cancelled unconditionally, which lost the shortfall in
/// the ordinary mixed outcome where one carrier fails fast (a connect error is
/// immediate) and another succeeds a round trip later: the failure schedules a
/// renewal, the success then cancels it and drains the queue. Nothing else
/// tops the direct pool up — unlike the TCP carrier pool, which has a periodic
/// `carrier_redial` tick — so the tunnel stayed below target for the whole life
/// of the control connection.
///
/// The wiring is exercised end to end by `scripts/perf/public_idle_window.sh`;
/// this function is what pins the policy.
#[cfg(feature = "udp")]
pub(crate) fn direct_renewal_stands_down(live: usize, target: usize) -> bool {
    live >= target
}

async fn wait_for_scope_cancel(token: Option<CancellationToken>) {
    match token {
        Some(token) => token.cancelled().await,
        None => std::future::pending::<()>().await,
    }
}

/// Establish one QUIC direct carrier toward the server and serve its
/// accepted streams to the local service. Works for both vhost providers and
/// public tunnels (server opens streams; client accepts them).
///
/// One of these runs per pooled carrier. The caller has already reserved the slot
/// in `live` (incremented before spawning); this task releases it (`live -= 1`)
/// and signals `renew_tx` whenever the carrier fails to establish or later closes,
/// so the listen loop re-requests an offer and tops the pool back up. On a
/// successful connect it signals `up_tx` so the loop resets its renewal backoff.
#[cfg(feature = "udp")]
#[allow(clippy::too_many_arguments)]
fn spawn_direct(
    client: Arc<Client>,
    server_addr: SocketAddr,
    key: String,
    token: [u8; crate::holepunch::TOKEN_LEN],
    tuning: crate::shared::UdpDirectTuning,
    pin: Option<crate::holepunch::CertPin>,
    live: Arc<AtomicUsize>,
    renew_tx: mpsc::UnboundedSender<()>,
    up_tx: mpsc::UnboundedSender<()>,
) {
    let scope_token = client.scope.as_ref().map(|scope| scope.token());
    let scoped_vhost = client.scope.is_some() && client.vhost_udp;
    let owner = Arc::clone(&client);
    // Reserve the slot before the task is submitted. If shutdown won the
    // registration race, `spawn_task` returns `None` and the reservation must
    // be released synchronously because the task body will never run.
    let reserved_live = Arc::clone(&live);
    let spawned = owner.spawn_task(async move {
        // Release the reserved slot and ask for a renewal. Used on every exit
        // path (bind/connect failure or a later carrier close).
        let release = |live: &AtomicUsize, renew_tx: &mpsc::UnboundedSender<()>| {
            live.fetch_sub(1, Ordering::Relaxed);
            let _ = renew_tx.send(());
        };

        let socket = match crate::holepunch::bind_socket(0).await {
            Ok(socket) => socket,
            Err(err) => {
                if scoped_vhost {
                    warn!(%err, "failed to bind direct udp socket; using TCP relay");
                } else {
                    warn!(%err, key, "failed to bind direct udp socket; using TCP relay");
                }
                release(&live, &renew_tx);
                return;
            }
        };
        let direct =
            match crate::holepunch::vhost_connect(socket, server_addr, &key, token, tuning, pin)
                .await
            {
                Ok(direct) => direct,
                Err(err) => {
                    if scoped_vhost {
                        warn!(%err, "direct udp carrier unavailable; using TCP relay");
                    } else {
                        warn!(%err, key, "direct udp carrier unavailable; using TCP relay");
                    }
                    release(&live, &renew_tx);
                    return;
                }
            };

        let _ = up_tx.send(());
        if scoped_vhost {
            info!("direct udp carrier ready, accepting streams");
        } else {
            info!(key, "direct udp carrier ready, accepting streams");
        }
        loop {
            let stream = match tokio::select! {
                _ = wait_for_scope_cancel(scope_token.clone()) => break,
                result = direct.accept_stream() => result,
            } {
                Ok(stream) => stream,
                Err(err) => {
                    if scoped_vhost {
                        debug!(%err, "direct udp carrier closed");
                    } else {
                        debug!(%err, key, "direct udp carrier closed");
                    }
                    break;
                }
            };

            let owner = Arc::clone(&client);
            let task_client = Arc::clone(&client);
            owner.spawn_task(async move {
                debug!("serving local connection over direct udp path");
                if let Err(err) = task_client
                    .handle_connection(stream, BackendPath::DirectQuic)
                    .await
                {
                    warn!(%err, "direct connection closed with error");
                }
            });
        }
        release(&live, &renew_tx);
    });
    if spawned.is_none() {
        reserved_live.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Open one extra carrier connection for a public tunnel's pool: dial the server,
/// present the carrier `token`, and authenticate (if a secret is set), mirroring
/// the order [`Client::new`] uses. Returns the held-open control substream (kept
/// alive so the server keeps this carrier in the pool) and the data acceptor.
async fn open_carrier(
    endpoint: &Endpoint,
    insecure: bool,
    secret: Option<&str>,
    token: &str,
    scope: Option<Arc<ClientScope>>,
) -> Result<(Delimited<mux::Stream>, mux::Acceptor)> {
    let transport_config = scope.as_ref().and_then(|scope| scope.transport_config());
    let socket = transport::connect_with_config(endpoint, insecure, transport_config).await?;
    let (opener, acceptor) = match scope {
        Some(scope) => mux::client_scoped(socket, scope),
        None => mux::client(socket),
    };
    let mut control = Delimited::with_label(
        opener
            .open()
            .await
            .context("failed to open carrier control stream")?,
        "client/relay-carrier",
    );
    // Send JoinCarrier first to announce the lazily-opened substream (see `new`),
    // then complete the auth challenge if the server requires a secret.
    control
        .send(ClientMessage::JoinCarrier {
            token: token.to_string(),
        })
        .await?;
    if let Some(secret) = secret {
        Authenticator::new(secret)
            .client_handshake(&mut control)
            .await?;
    }
    Ok((control, acceptor))
}

/// Pump a carrier connection's accepted data substreams into the shared channel
/// until the connection drops. Holds the control substream open for the carrier's
/// lifetime (the server uses it to keep the carrier in the pool) and maintains the
/// liveness counter so [`maybe_redial_carriers`] can top the pool back up.
fn spawn_carrier_pump(
    client: &Arc<Client>,
    control: Delimited<mux::Stream>,
    mut acceptor: mux::Acceptor,
    tx: mpsc::UnboundedSender<mux::Stream>,
    live: Arc<AtomicUsize>,
    carriers: &crate::liveness::ConnActivities,
) {
    live.fetch_add(1, Ordering::Relaxed);
    let activity = acceptor.activity();
    carriers.track(activity.clone());
    let scope_token = client.scope.as_ref().map(|scope| scope.token());
    let owner = Arc::clone(client);
    let task_live = Arc::clone(&live);
    let task_carriers = carriers.clone();
    let task_activity = activity.clone();
    let spawned = owner.spawn_task(async move {
        // Held only to keep the substream (and thus the carrier) open; never read.
        let _control = control;
        loop {
            tokio::select! {
                _ = wait_for_scope_cancel(scope_token.clone()) => break,
                stream = acceptor.accept() => {
                    let Some(stream) = stream else { break; };
                    if tx.send(stream).is_err() { break; }
                }
            }
        }
        task_carriers.forget(&task_activity);
        task_live.fetch_sub(1, Ordering::Relaxed);
    });
    if spawned.is_none() {
        carriers.forget(&activity);
        live.fetch_sub(1, Ordering::Relaxed);
    }
}

fn spawn_carrier_pump_scoped(
    scope: Option<Arc<ClientScope>>,
    control: Delimited<mux::Stream>,
    mut acceptor: mux::Acceptor,
    tx: mpsc::UnboundedSender<mux::Stream>,
    live: Arc<AtomicUsize>,
    carriers: &crate::liveness::ConnActivities,
) {
    live.fetch_add(1, Ordering::Relaxed);
    let activity = acceptor.activity();
    carriers.track(activity.clone());
    let scope_token = scope.as_ref().map(|scope| scope.token());
    let task_live = Arc::clone(&live);
    let task_carriers = carriers.clone();
    let task_activity = activity.clone();
    let task = async move {
        let _control = control;
        loop {
            tokio::select! {
                _ = wait_for_scope_cancel(scope_token.clone()) => break,
                stream = acceptor.accept() => {
                    let Some(stream) = stream else { break; };
                    if tx.send(stream).is_err() { break; }
                }
            }
        }
        task_carriers.forget(&task_activity);
        task_live.fetch_sub(1, Ordering::Relaxed);
    };
    match scope {
        Some(scope) => {
            if scope.spawn(task).is_none() {
                carriers.forget(&activity);
                live.fetch_sub(1, Ordering::Relaxed);
            }
        }
        None => {
            tokio::spawn(task);
        }
    }
}

/// If the carrier pool has dropped below its target width, re-dial the shortfall in
/// a spawned task so the listen loop never blocks on the dial. `inflight` prevents
/// stacking re-dial batches when a carrier stays unreachable.
fn maybe_redial_carriers(
    client: &Arc<Client>,
    dialer: &CarrierDialer,
    tx: &mpsc::UnboundedSender<mux::Stream>,
    live: &Arc<AtomicUsize>,
    inflight: &Arc<AtomicBool>,
    carriers: &crate::liveness::ConnActivities,
) {
    let target = dialer.target_extra.load(Ordering::Relaxed);
    let current = live.load(Ordering::Relaxed);
    if current >= target {
        return;
    }
    // Skip if a previous re-dial batch is still running.
    if inflight.swap(true, Ordering::AcqRel) {
        return;
    }
    let need = target - current;
    let dialer = dialer.clone();
    let tx = tx.clone();
    let live = Arc::clone(live);
    let inflight = Arc::clone(inflight);
    let carriers = carriers.clone();
    let scope = dialer.scope.clone();
    let scope_token = scope.as_ref().map(|scope| scope.token());
    client.spawn_task(async move {
        for _ in 0..need {
            let opening = open_carrier(
                &dialer.endpoint,
                dialer.insecure,
                dialer.secret.as_deref(),
                &dialer.token,
                scope.clone(),
            );
            let result = match &scope_token {
                Some(token) => {
                    tokio::select! {
                        _ = token.cancelled() => break,
                        result = opening => result,
                    }
                }
                None => opening.await,
            };
            match result {
                Ok((control, acceptor)) => {
                    // The client is not available inside this detached redial
                    // future, but the dialer carries the same scoped mux owner.
                    // The pump is registered by the scope directly below.
                    spawn_carrier_pump_scoped(
                        scope.clone(),
                        control,
                        acceptor,
                        tx.clone(),
                        Arc::clone(&live),
                        &carriers,
                    );
                    info!("re-dialed a carrier connection");
                }
                Err(err) => {
                    debug!(%err, "carrier re-dial failed; will retry");
                    break;
                }
            }
        }
        inflight.store(false, Ordering::Release);
    });
}

/// Await the next external-endpoint change on a managed port-mapping lease;
/// pends forever when there is no lease (so the `select!` arm stays dormant).
async fn lease_changed(
    rx: &mut Option<tokio::sync::watch::Receiver<std::net::SocketAddr>>,
) -> std::net::SocketAddr {
    match rx {
        Some(rx) => match rx.changed().await {
            Ok(()) => *rx.borrow(),
            // Lease dropped: never fires again.
            Err(_) => std::future::pending().await,
        },
        None => std::future::pending().await,
    }
}

/// Provider side: bind a UDP socket, discover candidates via STUN, and offer
/// them to the server. The socket is held for the later punch in [`Client::listen`].
#[cfg(feature = "udp")]
async fn offer_provider_candidates(
    control: &mut Delimited<mux::Stream>,
    endpoint: &Endpoint,
    stun_server: Option<&str>,
    gather: &crate::holepunch::GatherOptions,
    udp_port: u16,
    generation: u32,
) -> Result<(
    UdpSocket,
    Option<std::sync::Arc<crate::portmap::LeaseHandle>>,
)> {
    use crate::holepunch;
    // Single-owner traversal socket: the STUN chain runs demuxed under one
    // global budget; the raw socket is handed to punch/QUIC afterwards.
    let tsock = holepunch::UdpTraversalSocket::bind(udp_port).await?;
    let local_addr = tsock.local_addr();
    let stun_chain = holepunch::live_stun_target_names(&endpoint.host, endpoint.port, stun_server);
    info!(
        role = "provider",
        udp_local_addr = ?local_addr,
        requested_udp_port = udp_port,
        stun_override = stun_server.is_some(),
        stun_chain = ?stun_chain,
        "provider UDP candidate discovery configured"
    );
    // `--udp-no-stun` skips the chain, so its names must not be resolved either:
    // the flag exists for networks where neither STUN nor its DNS is reachable.
    let stun_targets = if gather.no_stun {
        Vec::new()
    } else {
        match holepunch::resolve_live_stun_targets(&endpoint.host, endpoint.port, stun_server).await
        {
            Ok(targets) => targets,
            Err(err) => {
                warn!(%err, "no STUN targets resolved for provider; offering non-STUN candidates only");
                Vec::new()
            }
        }
    };
    let discovery = holepunch::gather_candidates_traversal(&tsock, &stun_targets, gather).await;
    let selected_stun = discovery.selected_stun.as_ref();
    let selected_stun_name = selected_stun.map(|s| s.requested.as_str());
    let selected_stun_addr = selected_stun.map(|s| s.addr);
    let stun_source = selected_stun.map(|s| s.source.as_str());
    let reflexive = selected_stun.map(|s| s.reflexive);
    let attempted_stun = discovery.attempted_stun;
    if discovery.candidates.is_empty() {
        let stun_info = if attempted_stun == 0 {
            "no STUN targets resolved".to_string()
        } else if selected_stun.is_none() {
            format!("all {attempted_stun} STUN probes failed")
        } else {
            "STUN returned no candidate addresses".to_string()
        };
        bail!(
            "no UDP candidates for provider: {stun_info} \
             (port_map={}, port_prediction={}, \
             local_addr={}); direct path unavailable, using relay",
            gather.port_map,
            gather.port_prediction,
            discovery
                .local_addr
                .map(|a| a.to_string())
                .unwrap_or_default(),
        );
    }
    info!(
        role = "provider",
        udp_local_addr = ?discovery.local_addr,
        selected_stun = selected_stun_name,
        selected_stun_addr = ?selected_stun_addr,
        stun_source,
        reflexive = ?reflexive,
        attempted_stun,
        candidates = ?discovery.candidates,
        "provider offering udp candidates"
    );
    let offer = discovery.to_offer(0, generation);
    control
        .send(ClientMessage::UdpCandidateOffer(offer))
        .await?;
    let socket = tsock.into_socket().await?;
    Ok((socket, discovery.lease))
}

/// Provider side: punch toward the consumer, run a QUIC server endpoint, and
/// serve each accepted connection's substreams to the local service — reusing
/// [`Client::handle_connection`] exactly as the relay path does. `punch_rx`
/// delivers later consumers' candidates so the endpoint re-punches its NAT (the
/// raw socket is owned by `quinn` after setup), supporting reconnecting and
/// additional consumers without tearing the direct path down.
#[cfg(feature = "udp")]
#[allow(clippy::too_many_arguments)]
async fn provider_direct(
    socket: UdpSocket,
    peers: Vec<SocketAddr>,
    token: [u8; crate::holepunch::TOKEN_LEN],
    tuning: crate::shared::UdpDirectTuning,
    client: Arc<Client>,
    mut punch_rx: mpsc::UnboundedReceiver<Vec<SocketAddr>>,
    permits: Arc<Semaphore>,
    v2: Option<crate::shared::UdpPunchV2>,
) -> Result<()> {
    let scope_token = client.scope.as_ref().map(|scope| scope.token());
    let check_generation = v2.as_ref().and_then(|v| v.check_generation());
    let listener = match check_generation {
        // Fase 2: the authenticated check round doubles as the punch, opens
        // the filter toward the consumer's REAL source (peer-reflexive
        // learning), then the QUIC listener starts on the same socket. With
        // an adaptive plan (Fase 3) the round gains kind-group ordering and
        // its window/retry budget; RelayOnly skips the direct path cleanly.
        Some(generation) => {
            let v2 = v2.as_ref().expect("check_generation implies v2");
            let plan_wire = v2.plan.as_ref();
            if let Some(plan) = plan_wire {
                info!(plan = %plan.summary(), "provider received adaptive traversal plan");
                // A relay-leaning plan is the moment the operator can still
                // act, and the only machine where acting is possible is this
                // one. Print the code even when this build knows no remedy for
                // it: a newer server may name a cell this binary predates.
                if matches!(
                    plan.mode,
                    crate::shared::UdpAdaptiveMode::RelayFirst
                        | crate::shared::UdpAdaptiveMode::RelayOnly
                ) {
                    if let Some(code) = plan.reason_code.as_deref() {
                        match crate::adaptive_nat::plan_remedy(code) {
                            Some(remedy) => warn!(reason = code, "{remedy}"),
                            None => warn!(
                                reason = code,
                                "the server planned a relay-leaning path for this pair"
                            ),
                        }
                    }
                }
                if plan.mode == crate::shared::UdpAdaptiveMode::RelayOnly {
                    bail!(
                        "adaptive plan is relay-only for this pair; skipping the direct \
                         attempt (fallback_reason=plan-relay-only)"
                    );
                }
            }
            let cfg = crate::holepunch::CheckConfig {
                key: crate::holepunch::derive_check_key(&token),
                generation,
                role: crate::holepunch::CheckRole::Listener,
                window: plan_wire
                    .map(crate::holepunch::plan_check_window)
                    .unwrap_or(crate::holepunch::CHECK_WINDOW),
                plan: (!v2.peer_typed.is_empty()).then(|| crate::holepunch::CheckPlan {
                    groups: crate::holepunch::plan_check_groups(
                        &v2.peer_typed,
                        &peers,
                        plan_wire.map(|p| p.candidate_order.as_slice()),
                    ),
                    retry_budget: plan_wire.map(|p| p.retry_budget).unwrap_or(0),
                    initial_delay: std::time::Duration::from_millis(
                        plan_wire.map(|p| p.send_delay_ms).unwrap_or(0),
                    ),
                }),
                // Fase 7: the broker names the half of the sprayed escape this
                // side plays, and only for the one cell that needs one. An
                // unknown or absent value is `None`, which is the legacy round.
                spray: crate::holepunch::spray::role_from_wire(
                    plan_wire.and_then(|p| p.spray_role.as_deref()),
                ),
            };
            let (listener, outcome) =
                crate::holepunch::listener_checks_then_quic(socket, &peers, &cfg, tuning).await?;
            info!(
                nominated = ?outcome.nominated,
                learned_prflx = outcome.learned_prflx,
                checks_ms = outcome.checks_ms,
                "provider check round finished; QUIC listener up"
            );
            listener
        }
        // Legacy consumer: blind punch + listener, byte-identical to before.
        None => crate::holepunch::DirectListener::new(socket, peers, tuning).await?,
    };
    info!("direct udp path ready, accepting connections");
    // Direct connections currently being served, so a provider that lost its
    // server can keep them until they end (`linger_direct`).
    let live = Arc::new(AtomicUsize::new(0));
    loop {
        tokio::select! {
            _ = wait_for_scope_cancel(scope_token.clone()) => {
                listener.close();
                return Ok(());
            }
            res = listener.accept(token) => {
                match res {
                    Ok(conn) => {
                        // Each proxied connection rides its own native QUIC stream
                        // (no yamux): accept them and dial the local service per
                        // stream. The consumer opens the streams.
                        let owner = Arc::clone(&client);
                        let task_client = Arc::clone(&client);
                        let permits = Arc::clone(&permits);
                        let live_guard = LiveGuard::new(&live);
                        owner.spawn_task(async move {
                            let _live = live_guard;
                            let scope_token = task_client.scope.as_ref().map(|scope| scope.token());
                            loop {
                                let stream = match tokio::select! {
                                    _ = wait_for_scope_cancel(scope_token.clone()) => break,
                                    result = conn.accept_stream() => result,
                                } {
                                    Ok(stream) => stream,
                                    // Connection closed (consumer gone): stop.
                                    Err(err) => {
                                        trace!(%err, "direct connection closed");
                                        break;
                                    }
                                };
                                // Bound concurrently served direct streams, the
                                // direct-path analog of the relay's `--max-conns`;
                                // over the cap, drop the stream (as the relay does).
                                let permit = match Arc::clone(&permits).try_acquire_owned() {
                                    Ok(permit) => permit,
                                    Err(_) => {
                                        warn!("direct path at max-conns, dropping connection");
                                        continue;
                                    }
                                };
                                let stream_owner = Arc::clone(&task_client);
                                let stream_client = Arc::clone(&task_client);
                                stream_owner.spawn_task(
                                    async move {
                                        let _permit = permit;
                                        debug!("serving local connection over direct udp path");
                                        if let Err(err) = stream_client
                                            .handle_connection(stream, BackendPath::DirectQuic)
                                            .await
                                        {
                                            warn!(%err, "direct connection closed with error");
                                        }
                                    }
                                    .instrument(info_span!("direct")),
                                );
                            }
                        });
                    }
                    // `accept()` now swallows benign hole-punch strays internally
                    // (BUG-S3), so reaching here means an endpoint-level problem
                    // (the QUIC endpoint closed). Back off briefly before retrying;
                    // intentional teardown is handled by the `punch_rx` `None` arm.
                    // Logged at debug — a closed endpoint during teardown is normal.
                    Err(err) => {
                        debug!(%err, "direct udp endpoint accept error; retrying in 100ms");
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                }
            }
            msg = punch_rx.recv() => match msg {
                Some(peers) => {
                    info!(?peers, "re-punching direct udp path toward consumer");
                    listener.punch_via_endpoint(&peers);
                }
                // Control connection gone: close the endpoint gracefully so the
                // consumer detects the teardown at once, then stop. Unless the
                // server was LOST rather than left: then the consumers already
                // on this path keep it until their own connections end.
                None => {
                    let lost_server = client
                        .udp_cfg
                        .as_ref()
                        .is_some_and(|cfg| cfg.linger_direct.load(Ordering::SeqCst));
                    if lost_server && live.load(Ordering::SeqCst) > 0 {
                        info!(
                            live = live.load(Ordering::SeqCst),
                            "server connection lost; the direct path keeps serving the \
                             consumers already on it until they disconnect"
                        );
                        while live.load(Ordering::SeqCst) > 0 {
                            tokio::select! {
                                _ = wait_for_scope_cancel(scope_token.clone()) => break,
                                _ = tokio::time::sleep(DIRECT_LINGER_POLL) => {}
                            }
                        }
                        debug!("lingering direct path drained; closing it");
                    }
                    listener.close();
                    return Ok(());
                }
            }
        }
    }
}

/// How often a lingering direct path checks whether its last consumer left.
#[cfg(feature = "udp")]
const DIRECT_LINGER_POLL: Duration = Duration::from_millis(250);

/// Counts one live direct connection for as long as it is held.
#[cfg(feature = "udp")]
struct LiveGuard(Arc<AtomicUsize>);

#[cfg(feature = "udp")]
impl LiveGuard {
    fn new(live: &Arc<AtomicUsize>) -> Self {
        live.fetch_add(1, Ordering::SeqCst);
        Self(Arc::clone(live))
    }
}

#[cfg(feature = "udp")]
impl Drop for LiveGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Resolve one STUN target, probe the preferred port, and update the remap
/// flag. Returns true if the port was found to be remapped.
#[cfg(feature = "udp")]
async fn resolve_stun_and_check(
    endpoint: &Endpoint,
    stun_server: Option<&str>,
    preferred_port: u16,
    release_timeout: Duration,
    preferred_port_remapped: &mut bool,
) -> bool {
    let stun_chain =
        crate::holepunch::live_stun_target_names(&endpoint.host, endpoint.port, stun_server);
    let Some(first) = stun_chain.into_iter().next() else {
        return false;
    };
    let Ok(mut addrs) = tokio::net::lookup_host(&first).await else {
        return false;
    };
    let Some(addr) = addrs.find(|a| a.is_ipv4()) else {
        return false;
    };
    let probe = crate::holepunch::check_reflexive_port(preferred_port, addr).await;
    match probe {
        Some(true) => info!(
            port = preferred_port,
            "preferred port :{preferred_port} is now PRESERVED on NAT",
        ),
        Some(false) => info!(
            port = preferred_port,
            recheck_s = release_timeout.as_secs(),
            "port :{preferred_port} REMAPPED by NAT; \
             switching to ephemeral, will re-check in {:?}",
            release_timeout,
        ),
        None => debug!(
            port = preferred_port,
            "STUN check for preferred port :{preferred_port} failed (unreachable)",
        ),
    }
    // ONE decision point: the flag and the return value are the same fact, and
    // an unreachable probe leaves both where they were.
    *preferred_port_remapped =
        crate::holepunch::preferred_port_verdict(probe, *preferred_port_remapped);
    *preferred_port_remapped
}

pub(crate) async fn connect_with_timeout(to: &str, port: u16) -> Result<TcpStream> {
    let stream = match timeout(NETWORK_TIMEOUT, TcpStream::connect((to, port))).await {
        Ok(res) => res,
        Err(err) => Err(err.into()),
    }
    .with_context(|| format!("could not connect to {to}:{port}"))?;
    // TCP_NODELAY (latency) + keepalive (stability on long, quiet transfers).
    tune_tcp(&stream);
    Ok(stream)
}

/// Outcome of one control-heartbeat write.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum CtrlBeat {
    /// The frame reached the peer's socket.
    Sent,
    /// The control substream is gone; the tunnel is over.
    Closed,
    /// The write did not complete inside
    /// [`crate::secret::ctrl_heartbeat_send_timeout`]. The peer is alive at the
    /// transport level but is not READING this substream, so its flow-control
    /// credit is exhausted and every further beat would block too.
    PeerNotReading,
}

/// Send one control heartbeat, bounded.
///
/// The bound is the whole point. This call lives in a `select!` arm, so a write
/// that blocks forever stops the listen loop from accepting proxied
/// connections — the tunnel goes on existing and stops working. That is not
/// hypothetical: a client that beats at a server whose loop never reads the
/// public control substream fills the yamux credit and wedges (measured on
/// staging, 2026-09-11).
///
/// Cancelling `SinkExt::send` at the timeout is safe here. `Framed` advances its
/// write buffer only by the bytes the socket actually accepted, so a partial
/// flush resumes exactly where it stopped on the next write, and an item that
/// was never encoded is simply lost — which is the correct outcome for a
/// heartbeat that is being abandoned anyway.
pub(crate) async fn beat_once<U>(control: &mut Delimited<U>) -> CtrlBeat
where
    U: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    match tokio::time::timeout(
        crate::secret::ctrl_heartbeat_send_timeout(),
        control.send(ClientMessage::Heartbeat),
    )
    .await
    {
        Ok(Ok(())) => CtrlBeat::Sent,
        Ok(Err(_)) => CtrlBeat::Closed,
        Err(_) => CtrlBeat::PeerNotReading,
    }
}

#[cfg(test)]
mod tests {
    #[cfg(feature = "udp")]
    use super::direct_renewal_stands_down;
    use super::{beat_once, lease_changed, Client, ClientScope, CtrlBeat, Delimited, VhostUrls};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    #[test]
    fn vhost_ready_urls_are_retained() {
        let urls = VhostUrls {
            http_url: Some("http://transfer.example.test/file".to_string()),
            https_url: Some("https://transfer.example.test/file".to_string()),
        };
        let client = Client::test_stub(Some(urls.clone()));
        assert_eq!(client.vhost_urls(), Some(&urls));
    }

    #[test]
    fn non_vhost_client_has_no_urls() {
        let client = Client::test_stub(None);
        assert_eq!(client.vhost_urls(), None);
    }

    #[tokio::test]
    async fn scope_cancel_joins_nested_tasks() {
        let scope = ClientScope::new(None);
        let child_ready = Arc::new(tokio::sync::Notify::new());
        let completed = Arc::new(AtomicUsize::new(0));
        let outer_token = scope.token();
        let outer_scope = Arc::clone(&scope);
        let outer_ready = Arc::clone(&child_ready);
        let outer_completed = Arc::clone(&completed);

        assert!(scope
            .spawn(async move {
                let child_token = outer_scope.token();
                let child_completed = Arc::clone(&outer_completed);
                assert!(outer_scope
                    .spawn(async move {
                        child_token.cancelled().await;
                        child_completed.fetch_add(1, Ordering::Relaxed);
                    })
                    .is_some());
                outer_ready.notify_one();
                outer_token.cancelled().await;
                outer_completed.fetch_add(1, Ordering::Relaxed);
            })
            .is_some());

        child_ready.notified().await;
        scope.shutdown().await;
        assert_eq!(scope.task_count(), 0, "all nested tasks must be joined");
        assert_eq!(completed.load(Ordering::Relaxed), 2);
        assert!(
            scope.spawn(async {}).is_none(),
            "closed scopes reject new tasks"
        );
    }

    #[tokio::test]
    async fn completed_scoped_tasks_release_abort_handles() {
        let scope = ClientScope::new(None);
        for _ in 0..128 {
            let handle = scope.spawn(async {}).expect("scope is open");
            handle.await.expect("task completes");
            assert_eq!(
                scope.abort_count(),
                0,
                "completed task handle must be removed"
            );
        }
        scope.shutdown().await;
        assert_eq!(scope.abort_count(), 0);
    }

    #[tokio::test]
    async fn legacy_scope_none_keeps_stream_bytes_identical() {
        let client = Client::test_stub(None);
        let handle = client
            .spawn_task(async { b"legacy-payload".to_vec() })
            .expect("legacy clients still spawn detached tasks");
        assert_eq!(handle.await.unwrap(), b"legacy-payload");
    }

    /// `lease_changed` is the DORMANT half of a `select!` arm, and a `select!`
    /// arm that returns when it has nothing to say is a busy loop, not a
    /// no-op: the loop re-polls it immediately, forever, burning the core the
    /// control connection shares. Both of its quiet cases must therefore
    /// PEND — no lease at all, and a lease whose sender has been dropped.
    ///
    /// RED-CHECK: replacing the `Err(_)` arm with `Default::default()` (the
    /// obvious "there is nothing to report" answer) makes the third case
    /// return 0.0.0.0:0 instead of timing out, which is precisely the spin.
    #[tokio::test(start_paused = true)]
    async fn lease_changed_pends_unless_there_is_a_real_change() {
        // 1. No lease: the arm must never fire.
        let mut none: Option<tokio::sync::watch::Receiver<std::net::SocketAddr>> = None;
        assert!(
            tokio::time::timeout(Duration::from_secs(3600), lease_changed(&mut none))
                .await
                .is_err(),
            "with no lease the arm must stay dormant"
        );

        // 2. A real reassignment is reported, once.
        let first: std::net::SocketAddr = "203.0.113.7:41000".parse().unwrap();
        let second: std::net::SocketAddr = "203.0.113.7:41001".parse().unwrap();
        let (tx, rx) = tokio::sync::watch::channel(first);
        let mut rx = Some(rx);
        tx.send(second).unwrap();
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(5), lease_changed(&mut rx))
                .await
                .expect("a published change must wake the arm"),
            second
        );
        // …and not again for the same value.
        assert!(
            tokio::time::timeout(Duration::from_secs(3600), lease_changed(&mut rx))
                .await
                .is_err(),
            "one change must not fire twice"
        );

        // 3. The lease is gone (handle dropped): still dormant, never a spin.
        drop(tx);
        assert!(
            tokio::time::timeout(Duration::from_secs(3600), lease_changed(&mut rx))
                .await
                .is_err(),
            "a dropped lease must pend forever, not resolve on every poll"
        );
    }

    /// A carrier coming up must NOT stand the renewal down while the direct
    /// pool is still short of its target.
    ///
    /// RED-CHECK: replacing the body with `true` (the behaviour before this
    /// policy existed) fails the first two cases, which is exactly the bug —
    /// a fast failure schedules a renewal, a slower success cancels it, and
    /// the pool never returns to target because nothing else redials it.
    #[cfg(feature = "udp")]
    #[test]
    fn direct_renewal_only_stands_down_once_the_pool_is_whole() {
        assert!(
            !direct_renewal_stands_down(1, 4),
            "one live carrier out of four is a shortfall, not a healthy pool"
        );
        assert!(
            !direct_renewal_stands_down(3, 4),
            "a pool one carrier short must keep its scheduled renewal"
        );
        assert!(
            direct_renewal_stands_down(4, 4),
            "a whole pool stands the renewal down"
        );
        assert!(
            direct_renewal_stands_down(5, 4),
            "more carriers than asked for is still whole (the server may cap us lower)"
        );
    }

    /// The single-carrier default, which is what almost every public tunnel
    /// runs: one carrier up IS the whole pool, so the renewal stands down
    /// exactly as it did before this change (zero behaviour delta).
    #[cfg(feature = "udp")]
    #[test]
    fn direct_renewal_single_carrier_default_is_unchanged() {
        assert!(!direct_renewal_stands_down(0, 1));
        assert!(direct_renewal_stands_down(1, 1));
    }

    /// A writer that accepts nothing, ever: the io-level shape of a peer that
    /// has stopped reading the substream and whose flow-control credit is
    /// exhausted. Reads park forever too, exactly as a live-but-silent peer's
    /// would.
    struct NeverWritable;

    impl tokio::io::AsyncWrite for NeverWritable {
        fn poll_write(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
            _: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            std::task::Poll::Pending
        }
        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Pending
        }
        fn poll_shutdown(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Pending
        }
    }

    impl tokio::io::AsyncRead for NeverWritable {
        fn poll_read(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
            _: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Pending
        }
    }

    /// RED-CHECK: removing the `timeout` in `beat_once` makes this test hang
    /// forever instead of failing, which is precisely the production symptom —
    /// the listen loop never comes back and the tunnel stops serving while
    /// still looking registered. Verified by reverting the bound.
    ///
    /// Gated at the io-trait level rather than end to end on purpose: the real
    /// wedge needs roughly 256 KiB of unread frames, which is days of uptime at
    /// the production 20 s interval and 30 s even at a compressed 2 ms one.
    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn beat_once_stands_down_when_the_peer_stops_reading() {
        let mut control = Delimited::new(NeverWritable);
        let t0 = tokio::time::Instant::now();
        assert_eq!(beat_once(&mut control).await, CtrlBeat::PeerNotReading);
        assert!(
            t0.elapsed() >= crate::secret::ctrl_heartbeat_send_timeout(),
            "the write must be given the full deadline before standing down"
        );
    }

    /// The ordinary path must be untouched: a peer that reads gets the frame,
    /// and nothing waits for the deadline.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn beat_once_sends_immediately_to_a_reading_peer() {
        let (client, mut server) = tokio::io::duplex(4096);
        let reader = tokio::spawn(async move {
            let mut buf = vec![0u8; 64];
            tokio::io::AsyncReadExt::read(&mut server, &mut buf)
                .await
                .unwrap()
        });
        let mut control = Delimited::new(client);
        let t0 = std::time::Instant::now();
        assert_eq!(beat_once(&mut control).await, CtrlBeat::Sent);
        assert!(t0.elapsed() < Duration::from_secs(1));
        assert!(reader.await.unwrap() > 0, "the peer received the heartbeat");
    }
}
