//! Named "secret" tunnels: a provider and a consumer rendezvous on the server by
//! a shared `tcp-secret-id`, with no public port allocated.
//!
//! - The **provider** (`bore local --tcp-secret-id <id>`) is an ordinary client
//!   ([`crate::client::Client::new_secret_provider`]) that registers under `id`
//!   instead of requesting a public port.
//! - The **consumer** ([`Proxy`], `bore proxy`) binds a local listener and opens
//!   one substream per accepted connection to the server.
//! - The **server** relays each consumer substream to the registered provider
//!   over a freshly opened substream, splicing the two together. No port is bound.

use std::future::pending;
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::task::{Context as TaskContext, Poll};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use dashmap::mapref::entry::Entry;
use dashmap::DashMap;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot, Semaphore};
use tokio::time::{interval, Instant as TokioInstant, MissedTickBehavior};
use tracing::{debug, error, info, info_span, trace, warn, Instrument};

use crate::admin::{ActiveGuard, AdminRegistry, NewEntry, Registration, Role};
use crate::auth::Authenticator;
use crate::mux;
use crate::pool::{self, Carrier, CarrierPool, PendingCarriers, TokenGuard};
use crate::reconnect;
use crate::shared::{
    proxy_buffer_size, tune_tcp, ClientMessage, Delimited, ServerMessage, UdpCandidateOffer,
    UdpDirectTuning, UDP_NONCE_LEN,
};
use crate::transport::{self, Endpoint};
use uuid::Uuid;

/// Heartbeat interval on secret-tunnel control substreams.
const HEARTBEAT_INTERVAL: Duration = Duration::from_millis(500);

/// How long the server waits for *any* control frame from a secret
/// provider/consumer before reaping the connection (and its admin entry). The
/// control channel is a yamux substream, so a half-open/abandoned peer is
/// invisible to `send`/`recv`; without this deadline the loop blocks forever on
/// `recv` and the RAII admin `Registration` never drops — a zombie entry. The
/// client sends [`ClientMessage::Heartbeat`] every
/// [`crate::liveness::CTRL_CLIENT_HEARTBEAT`] so a healthy idle tunnel always
/// beats this. A client that declares its heartbeat interval is also reaped by
/// the shorter transport deadline ([`crate::liveness::TransportReaper`]).
/// Overridable per-server (see [`crate::server::Server::secret_ctrl_timeout`])
/// so tests can reap fast.
pub(crate) const SECRET_CTRL_TIMEOUT: Duration = Duration::from_secs(60);

/// How often a secret/vhost provider (or secret consumer) *client* sends
/// [`ClientMessage::Heartbeat`] up the control substream: owned by
/// [`crate::liveness`] since plan 005 (2 s, was 20 s), kept here under its old
/// name for existing callers.
pub(crate) fn ctrl_client_heartbeat() -> Duration {
    crate::liveness::ctrl_client_heartbeat()
}

/// How long a control heartbeat write may block before the client concludes the
/// peer is not READING the control substream, and stops beating.
///
/// Measured, not assumed (staging, 2026-09-11): a client that beats against a
/// server whose loop never reads the control substream fills the yamux stream
/// credit and then blocks forever inside `send`. Because that `send` lives in a
/// `select!` arm, the whole listen loop stops — a public tunnel stopped serving
/// after roughly 256 KiB of unread heartbeat frames, which at the 20 s
/// production interval is days of uptime and at a compressed 2 ms interval was
/// 30 seconds. Exactly the mixed-version case: a NEW client against a server
/// predating the public read arm.
///
/// Standing down is correct against BOTH kinds of peer. Against such an old
/// server there is no reaper, so the tunnel simply returns to the legacy
/// heartbeat-free behaviour. Against a current server the write is only
/// blocked if the control path is genuinely broken, and the server's own
/// deadline then reaps the registration — which is what should happen.
///
/// Comfortably below [`SECRET_CTRL_TIMEOUT`] and below the transport reap floor
/// ([`crate::liveness::TRANSPORT_REAP_FLOOR`]) so a stand-down is always visible
/// to the server as a missed deadline rather than as an ambiguous stall. Beats
/// cannot queue up behind one another even though it exceeds
/// [`crate::liveness::CTRL_CLIENT_HEARTBEAT`]: the write is awaited in place,
/// and a write that times out stops the beating for the session.
/// `BORE_CTRL_HEARTBEAT_SEND_TIMEOUT_MS` overrides it, read per call for the
/// same reason [`ctrl_client_heartbeat`] is.
const CTRL_HEARTBEAT_SEND_TIMEOUT: Duration = Duration::from_secs(10);

/// [`CTRL_HEARTBEAT_SEND_TIMEOUT`] with its test-only override.
pub(crate) fn ctrl_heartbeat_send_timeout() -> Duration {
    match std::env::var("BORE_CTRL_HEARTBEAT_SEND_TIMEOUT_MS") {
        Ok(ms) => match ms.parse::<u64>() {
            Ok(ms) if ms > 0 => Duration::from_millis(ms),
            _ => CTRL_HEARTBEAT_SEND_TIMEOUT,
        },
        Err(_) => CTRL_HEARTBEAT_SEND_TIMEOUT,
    }
}

/// How long a consumer waits for the server to broker a UDP direct path before
/// falling back to the relay.
#[cfg(feature = "udp")]
const UDP_NEGOTIATE_TIMEOUT: Duration = Duration::from_secs(5);

/// Payload of a successful relay→direct upgrade: the authenticated direct QUIC
/// connection. Without the `udp` feature there is no direct path, so it is the
/// uninhabited [`std::convert::Infallible`] — the upgrade channels are still
/// declared (so `tokio::select!`, which forbids `#[cfg]` on arms, type-checks) but
/// nothing ever sends on them.
#[cfg(feature = "udp")]
type DirectUpgrade = crate::holepunch::DirectConn;
#[cfg(not(feature = "udp"))]
type DirectUpgrade = std::convert::Infallible;

/// Registry mapping each `tcp-secret-id` to the provider's carrier pool. The pool
/// holds one substream opener per parallel provider connection (`--carriers`);
/// [`relay`] round-robins across the live ones. With the default single connection
/// the pool simply has one member.
pub type Registry = Arc<DashMap<String, Arc<CarrierPool>>>;

/// Registry of UDP-capable providers, keyed by `tcp-secret-id`, used to broker a
/// direct hole-punched path. Independent of [`Registry`] (which always carries
/// the relay path) and free of any QUIC dependency, so the server brokers UDP
/// regardless of whether it was built with the `udp` feature.
pub type UdpRegistry = Arc<DashMap<String, UdpReg>>;

/// A UDP-capable provider's registration: its candidate addresses, a stable
/// per-provider session nonce, and a channel to deliver a consumer's offer to
/// the provider's control task.
pub struct UdpReg {
    /// The provider's hole-punch candidate addresses.
    pub candidates: Vec<SocketAddr>,
    /// STUN server selected by the provider, if known.
    pub selected_stun: Option<String>,
    /// Candidate model v2 rider from the provider's offer (None for legacy
    /// providers). Forwarded to consumers; the broker attaches an adaptive
    /// plan (Fase 3) when both peers reported a structured profile.
    pub v2: Option<crate::shared::UdpPunchV2>,
    /// Structured NAT self-profile from the provider's offer (plan Fase 3);
    /// `None` for legacy/Fase-2 providers ⇒ no plan is ever computed.
    pub profile: Option<crate::shared::UdpNatProfile>,
    /// The provider's full sanitized offer, kept so the plan builder can read
    /// typed candidates without re-deriving them from the punch rider.
    pub offer: crate::shared::UdpCandidateOffer,
    /// Stable session nonce for this provider; every consumer derives the same
    /// QUIC token from it, so the provider's persistent QUIC listener can
    /// authenticate any of them (and reconnecting consumers).
    pub nonce: [u8; UDP_NONCE_LEN],
    /// The provider's QUIC certificate fingerprint, for the consumer to pin.
    pub quic_cert: Option<String>,
    /// Delivers a consumer offer to the provider's control task.
    pub to_provider: mpsc::Sender<UdpOffer>,
}

/// A consumer's offer relayed to a provider so it can punch back and accept a
/// direct connection.
pub struct UdpOffer {
    /// The provider's stable session nonce (so the relayed `UdpPunch` carries it).
    pub nonce: [u8; UDP_NONCE_LEN],
    /// The consumer's candidate addresses to punch toward.
    pub peer_candidates: Vec<SocketAddr>,
    /// STUN server selected by the consumer, if known.
    pub peer_selected_stun: Option<String>,
    /// Candidate model v2 rider from the consumer's offer (None for legacy
    /// consumers). Passed through verbatim; observe-only in Fase 1.
    pub v2: Option<crate::shared::UdpPunchV2>,
}

fn udp_offer_from_legacy(candidates: Vec<SocketAddr>) -> UdpCandidateOffer {
    UdpCandidateOffer {
        candidates,
        ..Default::default()
    }
}

/// Build the `UdpPunch` v2 rider from a peer's offer (shared impl on the wire
/// type so the VPN server can never drift). `None` for legacy peers keeps the
/// relayed frame byte-identical.
fn punch_v2_from_offer(offer: &UdpCandidateOffer) -> Option<crate::shared::UdpPunchV2> {
    crate::shared::UdpPunchV2::from_offer(offer)
}

/// Attach the server-computed adaptive plan (Fase 3) to a punch rider when
/// BOTH sides reported a structured NAT profile and the kill switch is on.
/// `receiver_offer`/`receiver_profile` describe the peer the punch is SENT
/// to (the plan's owner); `peer_offer`/`peer_profile` the other side. Any
/// missing piece ⇒ rider unchanged (legacy behaviour, never RelayOnly).
pub(crate) fn attach_adaptive_plan(
    rider: &mut Option<crate::shared::UdpPunchV2>,
    receiver: (&UdpCandidateOffer, Option<&crate::shared::UdpNatProfile>),
    peer: (&UdpCandidateOffer, Option<&crate::shared::UdpNatProfile>),
    enabled: bool,
    context: &str,
) {
    if !enabled {
        return;
    }
    let (Some(rider), (r_offer, Some(r_profile)), (p_offer, Some(p_profile))) =
        (rider.as_mut(), receiver, peer)
    else {
        return;
    };
    let local = crate::adaptive_nat::NatProfile::from_wire(r_profile, r_offer);
    let remote = crate::adaptive_nat::NatProfile::from_wire(p_profile, p_offer);
    let plan = crate::adaptive_nat::plan_for_pair(&local, &remote);
    let mut wire = plan.to_wire();
    // Fase 7: the sprayed escape is a RENDEZVOUS — one side sprays
    // destination ports, the other opens sockets to buy tickets in the same
    // draw — so a role handed to a peer whose partner cannot play it is worse
    // than no role at all: that peer would spend its entire fallback budget
    // spraying at a side that is not listening for it. The broker is the only
    // party that sees both capability lists, so the gate lives here.
    if !both_advertise(r_offer, p_offer, crate::shared::UDP_CAP_SPRAY_V1) {
        wire.spray_role = None;
    }
    info!(
        context,
        receiver_profile = %r_profile.summary(),
        peer_profile = %p_profile.summary(),
        plan = %plan.summary_with_reason(),
        spray_role = ?wire.spray_role,
        "computed adaptive traversal plan"
    );
    rider.plan = Some(wire);
}

/// Whether BOTH offers advertise `cap`. Absence on either side keeps the
/// legacy behaviour, which is the standing rule for every traversal
/// capability on this wire.
fn both_advertise(a: &UdpCandidateOffer, b: &UdpCandidateOffer, cap: &str) -> bool {
    a.capabilities.iter().any(|c| c == cap) && b.capabilities.iter().any(|c| c == cap)
}

fn register_provider_udp_offer(
    udp_registry: &UdpRegistry,
    id: &str,
    admin_reg: &Registration,
    offers: &mut Option<mpsc::Receiver<UdpOffer>>,
    mut offer: UdpCandidateOffer,
    quic_cert: Option<&str>,
) {
    // Peer-controlled list: validate/dedup/cap before storing (I-11).
    crate::holepunch::sanitize_offer(&mut offer, "secret-provider-offer");
    info!(
        %id,
        candidates = ?offer.candidates,
        selected_stun = ?offer.selected_stun,
        v2_typed = offer.typed_candidates.len(),
        v2_generation = offer.generation,
        v2_capabilities = ?offer.capabilities,
        "provider offered udp candidates"
    );
    admin_reg.mark_udp();

    let (to_provider, rx) = match udp_registry.get(id) {
        Some(existing) => (existing.to_provider.clone(), None),
        None => {
            let (tx, rx) = mpsc::channel(4);
            (tx, Some(rx))
        }
    };
    let nonce = udp_registry
        .get(id)
        .map(|existing| existing.nonce)
        .unwrap_or_else(new_nonce);

    let v2 = punch_v2_from_offer(&offer);
    udp_registry.insert(
        id.to_string(),
        UdpReg {
            candidates: offer.candidates.clone(),
            selected_stun: offer.selected_stun.clone(),
            v2,
            profile: offer.profile,
            offer,
            nonce,
            quic_cert: quic_cert.map(str::to_string),
            to_provider,
        },
    );
    if let Some(rx) = rx {
        *offers = Some(rx);
    }
}

fn provider_stun_hint(udp_registry: &UdpRegistry, id: &str) -> Option<String> {
    udp_registry
        .get(id)
        .and_then(|provider| provider.selected_stun.clone())
}

/// Generate a fresh random session nonce from the system CSPRNG. The nonce keys
/// the direct-path token; with no `--secret` it is the *only* entropy, so it must
/// be cryptographically unpredictable (not a fast PRNG).
fn new_nonce() -> [u8; UDP_NONCE_LEN] {
    use ring::rand::{SecureRandom, SystemRandom};
    let mut nonce = [0u8; UDP_NONCE_LEN];
    SystemRandom::new()
        .fill(&mut nonce)
        .expect("system CSPRNG must not fail");
    nonce
}

/// Removes a provider registration when the provider connection ends.
struct Deregister {
    registry: Registry,
    udp_registry: UdpRegistry,
    id: String,
}

impl Drop for Deregister {
    fn drop(&mut self) {
        self.registry.remove(&self.id);
        self.udp_registry.remove(&self.id);
    }
}

/// Display-only flag/parameter bundle carried by `HelloSecret`/`ConnectSecret`
/// for the admin status page. None of these affect the data path; they are
/// captured into the admin [`crate::admin::Entry`] so the dashboard can show
/// every flag a secret provider/consumer was launched with (flag-parity).
pub struct SecretDisplay {
    /// `--udp` (direct path requested).
    pub udp: bool,
    /// `--auto-reconnect`.
    pub auto_reconnect: bool,
    /// `--webserver-log` enabled (provider only).
    pub webserver_log: bool,
    /// `--nat-udp-preferred-port` (0 = unset).
    pub nat_udp_preferred_port: u16,
    /// `--nat-udp-release-timeout` seconds.
    pub nat_udp_release_timeout: u64,
    /// `--stun-server`, if any.
    pub stun_server: Option<String>,
    /// `--upnp`.
    pub upnp: bool,
    /// `--try-port-prediction`.
    pub try_port_prediction: bool,
    /// `--max-conns` (provider only; 0 = unset/default).
    pub max_conns: usize,
    /// `-l/--local-host` (provider local target).
    pub local_host: Option<String>,
    /// Provider local target port (0 = unknown).
    pub local_port: u16,
    /// Consumer `--local-proxy-port` (0 = unset).
    pub local_proxy_port: u16,
    /// `--carriers` requested.
    pub carriers: u16,
    /// The client's reported build, straight off the wire (empty = not
    /// reported); sanitized by [`SecretDisplay::fill`].
    pub client_version: String,
}

impl SecretDisplay {
    /// Apply the display-only fields onto a [`NewEntry`] under construction.
    fn fill(self, mut new: NewEntry) -> NewEntry {
        new.udp = self.udp;
        new.auto_reconnect = self.auto_reconnect;
        new.webserver_log = self.webserver_log;
        new.carriers = self.carriers;
        new.nat_udp_preferred_port =
            (self.nat_udp_preferred_port != 0).then_some(self.nat_udp_preferred_port);
        new.nat_udp_release_timeout =
            (self.nat_udp_release_timeout != 0).then_some(self.nat_udp_release_timeout);
        new.stun_server = self.stun_server;
        new.upnp = self.upnp;
        new.try_port_prediction = self.try_port_prediction;
        new.max_conns = (self.max_conns != 0).then_some(self.max_conns);
        new.local_host = self.local_host;
        new.local_port = (self.local_port != 0).then_some(self.local_port);
        new.local_proxy_port = (self.local_proxy_port != 0).then_some(self.local_proxy_port);
        new.client_version = crate::admin::sanitize_client_version(&self.client_version);
        new
    }
}

/// Server side: register this connection as the provider for `id`, then keep it
/// alive with heartbeats until it disconnects (which deregisters it).
#[allow(clippy::too_many_arguments)]
pub async fn serve_provider(
    mut control: Delimited<mux::Stream>,
    opener: mux::Opener,
    registry: Registry,
    udp_registry: UdpRegistry,
    id: String,
    admin: AdminRegistry,
    peer: SocketAddr,
    notes: Option<String>,
    basic_auth: bool,
    pending_carriers: PendingCarriers,
    max_carriers: u16,
    carriers: u16,
    udp_tuning: UdpDirectTuning,
    display: SecretDisplay,
    ctrl_timeout: Duration,
    transport: Option<crate::liveness::TransportReaper>,
    quic_cert: Option<String>,
) -> Result<()> {
    // Register atomically, rejecting a duplicate id rather than hijacking it. The
    // registration is a carrier pool seeded with this connection's opener; extra
    // provider connections (`--carriers`) join the pool via `JoinCarrier`.
    let pool = match registry.entry(id.clone()) {
        Entry::Occupied(_) => {
            warn!(%id, "secret tunnel id already in use");
            let msg = format!("tcp-secret-id '{id}' already in use");
            control.send(ServerMessage::Error(msg)).await?;
            return Ok(());
        }
        Entry::Vacant(slot) => {
            let pool = Arc::new(CarrierPool::new(mux::LinkOpener::Mux(opener)));
            slot.insert(Arc::clone(&pool));
            pool
        }
    };
    let _guard = Deregister {
        registry: registry.clone(),
        udp_registry: udp_registry.clone(),
        id: id.clone(),
    };
    // Live admin entry for this provider; dropped (removed) when it disconnects.
    let served = pool.served.clone();
    let row = display.fill(NewEntry {
        role: Role::SecretProvider,
        peer,
        secret_id: Some(id.clone()),
        public_port: None,
        notes,
        basic_auth,
        https: false,
        force_https: false,
        carriers,
        auto_reconnect: false,
        webserver_log: false,
        udp: false,
        vpn_relay_only: false,
        vpn_pin_mtu: false,
        vpn_mtu: None,
        vpn_forward_accept: false,
        vpn_nat_masquerade: false,
        vpn_route_policy: None,
        vpn_advertised: vec![],
        vpn_nat_udp_port: None,
        local_proxy_port: None,
        local_host: None,
        local_port: None,
        nat_udp_preferred_port: None,
        nat_udp_release_timeout: None,
        stun_server: None,
        upnp: false,
        try_port_prediction: false,
        max_conns: None,
        transport: crate::admin::Transport::Bore,
        identity: None,
        client_version: None,
    });
    let admin_reg =
        admin.register_with_counters(row, served.active, served.tx_bytes, served.rx_bytes);
    info!(%id, "secret provider registered");
    control.send(ServerMessage::Ok).await?;

    // Carrier pool: if the provider requested more than one carrier, issue a token
    // and tell it how many extra connections to open. They arrive as `JoinCarrier`
    // handshakes and their openers are delivered here (via `carrier_rx`) and added
    // to the pool, so `relay` round-robins relayed substreams across them.
    let effective = carriers.clamp(1, max_carriers.max(1));
    let mut carrier_rx = if carriers > 1 {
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
        info!(%id, extra, "provider carrier pool offered");
        Some((rx, guard))
    } else {
        None
    };

    // After registering, the provider only sends a `UdpCandidates` message if it
    // opted into the direct-path mode; otherwise it sends nothing. We heartbeat
    // to detect a dead provider, watch for its candidates, forward any consumer
    // offer to it as a `UdpPunch`, and add joined carrier connections to the pool.
    let mut offers: Option<mpsc::Receiver<UdpOffer>> = None;
    let mut heartbeat = interval(HEARTBEAT_INTERVAL);
    heartbeat.set_missed_tick_behavior(MissedTickBehavior::Delay);
    // Liveness deadline: reaped if no client frame arrives within `ctrl_timeout`.
    // Checked on every heartbeat tick (≤ HEARTBEAT_INTERVAL granularity) rather
    // than via `timeout(recv)` — the latter would reset every time the heartbeat
    // branch wins the `select!`, so it could never reach `ctrl_timeout`.
    let mut last_recv = TokioInstant::now();
    loop {
        tokio::select! {
            _ = heartbeat.tick() => {
                if control.send(ServerMessage::Heartbeat).await.is_err() {
                    return Ok(());
                }
                if last_recv.elapsed() >= ctrl_timeout {
                    warn!(%id, timeout = ?ctrl_timeout,
                        "secret provider control idle; reaping (peer wedged/abandoned)");
                    return Ok(());
                }
                // Transport liveness (plan 005, D3): a provider that promised
                // to beat has delivered no byte at all — free its id now.
                if let Some(idle) = crate::liveness::reap_if_due(&transport) {
                    warn!(%id, ?idle,
                        "secret provider connection silent; reaping (path dead)");
                    return Ok(());
                }
            }
            message = control.recv() => {
                last_recv = TokioInstant::now();
                match message? {
                    // Liveness ping; the deadline reset above is its only effect.
                    Some(ClientMessage::Heartbeat) => {}
                    Some(ClientMessage::UdpCandidates(candidates)) => {
                        register_provider_udp_offer(
                            &udp_registry,
                            &id,
                            &admin_reg,
                            &mut offers,
                            udp_offer_from_legacy(candidates),
                            quic_cert.as_deref(),
                        );
                    }
                    Some(ClientMessage::UdpCandidateOffer(offer)) => {
                        register_provider_udp_offer(
                            &udp_registry,
                            &id,
                            &admin_reg,
                            &mut offers,
                            offer,
                            quic_cert.as_deref(),
                        );
                    }
                    Some(ClientMessage::UdpStunHintRequest) => {
                        warn!(%id, "unexpected udp stun hint request from provider")
                    }
                    Some(_) => warn!(%id, "unexpected message from provider"),
                    None => return Ok(()),
                }
            }
            offer = recv_offer(&mut offers) => {
                let msg = ServerMessage::UdpPunch {
                    nonce: offer.nonce,
                    peer: offer.peer_candidates,
                    peer_selected_stun: offer.peer_selected_stun,
                    tuning: udp_tuning,
                    peer_id: 0,
                    v2: offer.v2,
                    peer_cert: None,
                    // The PROVIDER is the QUIC server and does not decide the
                    // fallback; the consumer does, and reports for the pair.
                    // Asking both would double-count every fallback.
                    path_report: false,
                };
                if control.send(msg).await.is_err() {
                    return Ok(());
                }
            }
            joined = pool::recv_carrier(carrier_rx.as_mut()) => {
                if let Some(carrier) = joined {
                    if pool.push(carrier, effective as usize) {
                        info!(%id, size = pool.len(), "provider carrier joined pool");
                    }
                }
            }
        }
    }
}

/// Await the next consumer offer, or stay pending when no UDP channel exists yet
/// (so it never resolves and the `select!` waits on the other branches).
async fn recv_offer(offers: &mut Option<mpsc::Receiver<UdpOffer>>) -> UdpOffer {
    match offers {
        Some(rx) => match rx.recv().await {
            Some(offer) => offer,
            None => pending().await,
        },
        None => pending().await,
    }
}

/// Server side: relay every substream the consumer opens to the provider
/// registered under `id`. No port is bound; the server is a pure substream relay.
#[allow(clippy::too_many_arguments)]
pub async fn serve_consumer(
    mut control: Delimited<mux::Stream>,
    mut acceptor: mux::Acceptor,
    registry: Registry,
    udp_registry: UdpRegistry,
    permits: Arc<Semaphore>,
    id: String,
    admin: AdminRegistry,
    peer: SocketAddr,
    notes: Option<String>,
    udp_tuning: UdpDirectTuning,
    udp_adaptive_plan: bool,
    grx: Arc<std::sync::atomic::AtomicU64>,
    gtx: Arc<std::sync::atomic::AtomicU64>,
    display: SecretDisplay,
    ctrl_timeout: Duration,
    carrier: bool,
    transport: Option<crate::liveness::TransportReaper>,
) -> Result<()> {
    if carrier {
        debug!(%id, %peer, "secret consumer relay carrier connected (no admin entry, not reaped — liveness is owned by the consumer's main control connection)");
    } else {
        info!(%id, %peer, "secret consumer connected");
    }
    control.send(ServerMessage::Ok).await?;

    let local_proxy_port = display.local_proxy_port;
    // A primary consumer registers a live admin entry (removed when it disconnects).
    // An extra relay *carrier* (`--carriers N` opens N-1 of these) registers NOTHING
    // and is never reaped (I-2/I-3): its data substreams are still accepted and
    // relayed below, but it owns no admin row and its liveness is the main control
    // connection's responsibility. The `carrier == false` path stays byte-identical
    // to the previous behaviour (I-1).
    let admin_reg = if carrier {
        None
    } else {
        Some(admin.register(display.fill(NewEntry {
            role: Role::SecretConsumer,
            peer,
            secret_id: Some(id.clone()),
            public_port: None,
            notes,
            basic_auth: false,
            https: false,
            force_https: false,
            carriers: 0,
            auto_reconnect: false,
            webserver_log: false,
            udp: false,
            vpn_relay_only: false,
            vpn_pin_mtu: false,
            vpn_mtu: None,
            vpn_forward_accept: false,
            vpn_nat_masquerade: false,
            vpn_route_policy: None,
            vpn_advertised: vec![],
            vpn_nat_udp_port: None,
            local_proxy_port: None,
            local_host: None,
            local_port: None,
            nat_udp_preferred_port: None,
            nat_udp_release_timeout: None,
            stun_server: None,
            upnp: false,
            try_port_prediction: false,
            max_conns: None,
            transport: crate::admin::Transport::Bore,
            identity: None,
            client_version: None,
        })))
    };
    // What this consumer uses (shown on the admin page). A carrier owns no entry: it
    // counts in the one of the consumer it belongs to. That is not known for a
    // client older than 2.2.0, whose carriers are counted only in the provider's
    // row and in the totals of the server.
    let (active, relay_tx, relay_rx) = match &admin_reg {
        Some(reg) => {
            let (relay_tx, relay_rx) = reg.relay_bytes();
            (reg.active(), relay_tx, relay_rx)
        }
        None => admin
            .consumer_counters(&id, peer.ip(), local_proxy_port)
            .unwrap_or_default(),
    };

    let mut heartbeat = interval(HEARTBEAT_INTERVAL);
    heartbeat.set_missed_tick_behavior(MissedTickBehavior::Delay);
    // Liveness deadline: reaped if no client frame arrives within `ctrl_timeout`.
    // Checked on the heartbeat tick, not via `timeout(recv)` (which the heartbeat
    // branch would reset every iteration so it never reaches `ctrl_timeout`).
    let mut last_recv = TokioInstant::now();
    loop {
        tokio::select! {
            _ = heartbeat.tick() => {
                if control.send(ServerMessage::Heartbeat).await.is_err() {
                    return Ok(());
                }
                // Carriers are never reaped (they send no heartbeats by design —
                // their liveness is the main control connection's job, I-2).
                if !carrier && last_recv.elapsed() >= ctrl_timeout {
                    warn!(%id, %peer, timeout = ?ctrl_timeout,
                        "secret consumer control idle; reaping (peer wedged/abandoned)");
                    return Ok(());
                }
                // Transport liveness (plan 005, D3). The caller never builds a
                // reaper for a carrier; the guard repeats that rule here.
                if !carrier {
                    if let Some(idle) = crate::liveness::reap_if_due(&transport) {
                        warn!(%id, %peer, ?idle,
                            "secret consumer connection silent; reaping (path dead)");
                        return Ok(());
                    }
                }
            }
            // A direct-path consumer offers its candidates here; broker them to
            // the registered provider (if it is UDP-capable) and reply with the
            // provider's candidates + a shared nonce, else say it is unavailable.
            message = control.recv() => {
                last_recv = TokioInstant::now();
                match message? {
                    // Liveness ping; the deadline reset above is its only effect.
                    Some(ClientMessage::Heartbeat) => {}
                    Some(ClientMessage::UdpCandidates(consumer_cands)) => {
                        // Flag for the admin page that this consumer attempted a
                        // direct path (success is established peer-to-peer, off the
                        // server, so the relay can only record the attempt).
                        if let Some(reg) = &admin_reg {
                            reg.mark_udp();
                        }
                        broker_udp(
                            &mut control,
                            &udp_registry,
                            &id,
                            udp_offer_from_legacy(consumer_cands),
                            udp_tuning,
                            udp_adaptive_plan,
                            admin_reg.as_ref(),
                        )
                        .await?;
                    }
                    Some(ClientMessage::UdpCandidateOffer(consumer_offer)) => {
                        if let Some(reg) = &admin_reg {
                            reg.mark_udp();
                        }
                        broker_udp(
                            &mut control,
                            &udp_registry,
                            &id,
                            consumer_offer,
                            udp_tuning,
                            udp_adaptive_plan,
                            admin_reg.as_ref(),
                        )
                        .await?;
                    }
                    // S-1: the consumer is the only party that knows how the
                    // data actually travelled — the direct path runs
                    // consumer↔provider and never reaches this server — so the
                    // admin API's `current_path` for a secret tunnel is this
                    // message and nothing else.
                    Some(ClientMessage::SecretPathReport { path, reason }) => {
                        info!(%id, %peer, %path, reason = ?reason, "secret consumer reported its data path");
                        if let Some(reg) = &admin_reg {
                            reg.set_secret_path(&path, reason);
                        }
                    }
                    Some(ClientMessage::UdpStunHintRequest) => {
                        let stun_server = provider_stun_hint(&udp_registry, &id);
                        info!(
                            %id,
                            provider_selected_stun = ?stun_server,
                            "consumer requested provider stun hint"
                        );
                        control.send(ServerMessage::UdpStunHint { stun_server }).await?;
                    }
                    Some(_) => warn!(%id, "unexpected message from consumer"),
                    None => return Ok(()),
                }
            }
            inbound = acceptor.accept() => {
                let Some(consumer_stream) = inbound else {
                    return Ok(());
                };
                // Bound concurrently relayed connections; drop excess under a flood.
                let permit = match Arc::clone(&permits).try_acquire_owned() {
                    Ok(permit) => permit,
                    Err(_) => {
                        admin.totals().conn_rejections.fetch_add(1, Ordering::Relaxed);
                        warn!(%id, "too many active connections, dropping");
                        continue;
                    }
                };
                let registry = registry.clone();
                let id = id.clone();
                let active = Arc::clone(&active);
                let grx = Arc::clone(&grx);
                let gtx = Arc::clone(&gtx);
                let erx = Arc::clone(&relay_rx);
                let etx = Arc::clone(&relay_tx);
                tokio::spawn(
                    async move {
                        let _permit = permit;
                        let _active = ActiveGuard::new(active);
                        if let Err(err) = relay(consumer_stream, registry, &id, peer, grx, gtx, erx, etx).await {
                            trace!(%err, "secret relay closed");
                        }
                    }
                    .instrument(info_span!("relay")),
                );
            }
        }
    }
}

/// Why a consumer is on the relay when the other end offers no direct path.
const NO_UDP_PROVIDER: &str = "no udp-capable provider registered";

/// Broker a UDP direct path: look up the provider, mint a shared nonce, tell the
/// provider to punch toward the consumer, and reply to the consumer with the
/// provider's candidates. Replies `UdpUnavailable` if no UDP-capable provider is
/// registered, so the consumer falls back to the relay.
async fn broker_udp(
    control: &mut Delimited<mux::Stream>,
    udp_registry: &UdpRegistry,
    id: &str,
    mut consumer_offer: UdpCandidateOffer,
    tuning: UdpDirectTuning,
    adaptive_plan: bool,
    admin_reg: Option<&crate::admin::Registration>,
) -> Result<()> {
    // Peer-controlled list: validate/dedup/cap before forwarding (I-11).
    crate::holepunch::sanitize_offer(&mut consumer_offer, "secret-consumer-offer");
    // Clone out so no DashMap guard is held across an await point.
    let provider = udp_registry.get(id).map(|e| {
        (
            e.candidates.clone(),
            e.selected_stun.clone(),
            e.nonce,
            e.to_provider.clone(),
            e.v2.clone(),
            e.profile,
            e.offer.clone(),
            e.quic_cert.clone(),
        )
    });
    let Some((
        provider_cands,
        provider_selected_stun,
        nonce,
        to_provider,
        mut provider_v2,
        provider_profile,
        provider_offer,
        provider_cert,
    )) = provider
    else {
        info!(%id, "no udp-capable provider; consumer will use relay");
        // Recorded HERE, not by the consumer: `path_report` rides on UdpPunch,
        // which this branch never sends, so a consumer told "unavailable" has
        // no way to know the server would accept a report. The server knows the
        // answer anyway — it is the one refusing.
        //
        // This verdict is PROVISIONAL. The consumer keeps retrying the upgrade
        // on a backoff, and when one succeeds it learns the capability from
        // that punch and reports `direct`, which overwrites this row (see
        // `Proxy::path_report`). Before that existed this line was the LAST
        // word for the whole session, so a tunnel that upgraded itself thirty
        // seconds later still read `relay — no udp-capable provider
        // registered`, which is the ordinary order of events for a pair that
        // comes up together.
        if let Some(reg) = admin_reg {
            reg.set_secret_path("relay", Some(NO_UDP_PROVIDER.into()));
        }
        control.send(ServerMessage::UdpUnavailable).await?;
        return Ok(());
    };

    let stun_aligned =
        provider_selected_stun.is_some() && provider_selected_stun == consumer_offer.selected_stun;
    info!(
        %id,
        provider_candidates = ?provider_cands,
        provider_selected_stun = ?provider_selected_stun,
        consumer_candidates = ?consumer_offer.candidates,
        consumer_selected_stun = ?consumer_offer.selected_stun,
        stun_aligned,
        "brokering udp direct path"
    );
    // Tell the provider first so its QUIC listener is up before the consumer dials.
    let mut consumer_v2 = punch_v2_from_offer(&consumer_offer);
    // Adaptive plan (Fase 3): computed ONLY when both peers reported a
    // structured profile and the kill switch is on. The rider sent TO the
    // provider carries the PROVIDER's plan (its profile first), and the one
    // sent to the consumer carries the CONSUMER's — same pair, each side's
    // own perspective.
    attach_adaptive_plan(
        &mut consumer_v2,
        (&provider_offer, provider_profile.as_ref()),
        (&consumer_offer, consumer_offer.profile.as_ref()),
        adaptive_plan,
        "secret-provider-punch",
    );
    attach_adaptive_plan(
        &mut provider_v2,
        (&consumer_offer, consumer_offer.profile.as_ref()),
        (&provider_offer, provider_profile.as_ref()),
        adaptive_plan,
        "secret-consumer-punch",
    );
    // Normalize the traversal-round generation across BOTH riders (Fase 3):
    // check frames carry it and a mismatch means silent mutual rejection, so
    // the broker — the only party that sees both offers — makes them agree.
    // Old clients always offer generation 0, where max() degenerates to the
    // legacy pass-through.
    let round_gen = consumer_offer.generation.max(provider_offer.generation);
    if let Some(rider) = consumer_v2.as_mut() {
        rider.generation = round_gen;
    }
    if let Some(rider) = provider_v2.as_mut() {
        rider.generation = round_gen;
    }
    let offer = UdpOffer {
        nonce,
        peer_candidates: consumer_offer.candidates.clone(),
        peer_selected_stun: consumer_offer.selected_stun.clone(),
        v2: consumer_v2,
    };
    // Bounded: this runs in the consumer's control loop, which also accepts its
    // relayed substreams. A provider whose own loop is busy must cost the
    // consumer this one direct attempt, not every connection it has queued.
    let delivered = matches!(
        tokio::time::timeout(crate::shared::NETWORK_TIMEOUT, to_provider.send(offer)).await,
        Ok(Ok(()))
    );
    if !delivered {
        warn!(
            %id,
            "provider task vanished during UDP brokering — provider connection \
             closed between candidate offer and punch; consumer falls back to relay"
        );
        if let Some(reg) = admin_reg {
            reg.set_secret_path("relay", Some("provider vanished during brokering".into()));
        }
        control.send(ServerMessage::UdpUnavailable).await?;
        return Ok(());
    }
    info!(%id, "brokered udp direct path (consumer told to punch)");
    if let Some(reg) = admin_reg {
        reg.correct_path_reason(NO_UDP_PROVIDER, "no direct path yet: bore keeps trying");
    }
    control
        .send(ServerMessage::UdpPunch {
            nonce,
            peer: provider_cands,
            peer_selected_stun: provider_selected_stun,
            tuning,
            peer_id: 0,
            v2: provider_v2,
            peer_cert: provider_cert,
            // S-1: this server records what the consumer reports back. The
            // direct path runs consumer↔provider and never reaches the
            // server, so this flag is the only way the admin API can answer
            // "which path is this tunnel on?" with anything but a guess.
            path_report: true,
        })
        .await?;
    Ok(())
}

/// Open a fresh substream toward a provider's pool, failing over across live
/// carriers (D5): a carrier can die between `pick` (which prunes dead ones
/// under the lock) and `open` (the connection breaking is observed
/// asynchronously), so this tries up to the pool size before giving up.
/// `pick` round-robins, so successive attempts hit different carriers.
/// Shared by the native consumer relay ([`relay`]) and the SSH-gateway
/// secret-consumer `direct-tcpip` path (`src/sshgw.rs`), so a dying provider
/// carrier degrades identically on both transports (BUG-S4 guarantee).
///
/// `caller`, when known, is the consumer-side source address; it is threaded
/// into an SSH provider's `forwarded-tcpip` originator fields and is a no-op
/// (never on the wire) for a native mux provider.
pub(crate) async fn open_with_failover(
    pool: &CarrierPool,
    id: &str,
    caller: Option<SocketAddr>,
) -> io::Result<mux::LinkStream> {
    let attempts = pool.len().max(1);
    let mut last_err = None;
    for _ in 0..attempts {
        let Some(opener) = pool.pick() else { break };
        match opener.open_ready(None, caller).await {
            Ok(stream) => return Ok(stream),
            Err(err) => {
                trace!(%id, %err, "provider carrier open failed; trying next live carrier");
                last_err = Some(err);
            }
        }
    }
    Err(last_err.unwrap_or_else(|| io::Error::other("no live provider carrier")))
}

/// Splice one consumer substream to a freshly opened provider substream.
/// `peer` is the consumer's control-connection address, threaded to an SSH
/// provider as the channel-open originator (native providers never see it).
#[allow(clippy::too_many_arguments)]
async fn relay(
    mut consumer: mux::Stream,
    registry: Registry,
    id: &str,
    peer: SocketAddr,
    grx: Arc<std::sync::atomic::AtomicU64>,
    gtx: Arc<std::sync::atomic::AtomicU64>,
    erx: Arc<std::sync::atomic::AtomicU64>,
    etx: Arc<std::sync::atomic::AtomicU64>,
) -> Result<()> {
    // Consume the consumer's readiness marker (it announced the substream).
    let mut marker = [0u8; 1];
    consumer.read_exact(&mut marker).await?;

    // Clone the pool handle out so no DashMap guard is held across an await point,
    // then round-robin to a live provider carrier.
    let pool = match registry.get(id).map(|entry| Arc::clone(entry.value())) {
        Some(pool) => pool,
        None => bail!("no provider registered for '{id}'"),
    };
    let mut provider = open_with_failover(&pool, id, Some(peer))
        .await
        .context("all provider carriers unavailable")?;

    let _served = ActiveGuard::new(Arc::clone(&pool.served.active));
    let buf = proxy_buffer_size();
    // Count bytes LIVE as they flow (not only on close) so the admin secret-tunnel
    // TX/RX columns update while the connection is open. `rx`/`tx` map to the
    // (consumer→provider, provider→consumer) directions `copy_bidirectional`
    // would have returned.
    let mut counted =
        crate::shared::CountingStream::new(consumer, erx, etx, grx, gtx).served_by(&pool.served);
    tokio::io::copy_bidirectional_with_sizes(&mut counted, &mut provider, buf, buf).await?;
    Ok(())
}

/// The consumer's data path for forwarding a proxied connection: either the server
/// relay (a pool of one or more connections, round-robined to avoid single-TCP
/// head-of-line blocking) or a direct UDP path (native QUIC streams, one per
/// proxied connection).
enum DataPath {
    /// Server relay: round-robin a substream opener from the carrier pool.
    Relay(Arc<CarrierPool>),
    /// Direct UDP path: open a native QUIC stream per proxied connection.
    #[cfg(feature = "udp")]
    Direct(crate::holepunch::DirectConn),
}

impl DataPath {
    /// A per-connection handle used to open one forwarded stream. Cloned out so the
    /// open + splice can run in a spawned task without borrowing the path.
    fn opener(&self) -> Result<StreamOpener> {
        match self {
            DataPath::Relay(pool) => Ok(StreamOpener::Mux(
                pool.pick().context("no live relay carrier")?,
            )),
            #[cfg(feature = "udp")]
            DataPath::Direct(conn) => Ok(StreamOpener::Direct(conn.clone())),
        }
    }
}

/// A per-connection handle to open one forwarded stream (relay substream or direct
/// QUIC stream).
#[derive(Clone)]
enum StreamOpener {
    Mux(mux::LinkOpener),
    #[cfg(feature = "udp")]
    Direct(crate::holepunch::DirectConn),
}

impl StreamOpener {
    async fn open(self) -> Result<DataStream> {
        match self {
            StreamOpener::Mux(opener) => Ok(DataStream::Mux(
                opener
                    .open()
                    .await
                    .context("failed to open stream to server")?,
            )),
            #[cfg(feature = "udp")]
            StreamOpener::Direct(conn) => Ok(DataStream::Quic(conn.open_stream().await?)),
        }
    }
}

/// One forwarded stream — a yamux substream (relay) or a native QUIC bidi (direct).
/// Both are `Unpin`, so the trait impls delegate by matching on `&mut self`.
enum DataStream {
    Mux(mux::LinkStream),
    #[cfg(feature = "udp")]
    Quic(crate::holepunch::QuicTransport),
}

impl AsyncRead for DataStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match self.get_mut() {
            DataStream::Mux(s) => Pin::new(s).poll_read(cx, buf),
            #[cfg(feature = "udp")]
            DataStream::Quic(s) => Pin::new(s).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for DataStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            DataStream::Mux(s) => Pin::new(s).poll_write(cx, buf),
            #[cfg(feature = "udp")]
            DataStream::Quic(s) => Pin::new(s).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            DataStream::Mux(s) => Pin::new(s).poll_flush(cx),
            #[cfg(feature = "udp")]
            DataStream::Quic(s) => Pin::new(s).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            DataStream::Mux(s) => Pin::new(s).poll_shutdown(cx),
            #[cfg(feature = "udp")]
            DataStream::Quic(s) => Pin::new(s).poll_shutdown(cx),
        }
    }
}

/// Client side of a secret tunnel consumer (`bore proxy`): binds a local listener
/// and forwards each accepted connection to the provider through the server.
pub struct Proxy {
    /// `None` exactly while [`Proxy::initial`] still owns the control stream.
    control: Option<Delimited<mux::Stream>>,
    /// The first direct negotiation, when it outlived the grace of [`Proxy::new`].
    initial: Option<InitialNegotiation>,
    /// Liveness of the main (control) connection, captured before its opener
    /// moved into the carrier pool (plan 005, D2).
    ctrl_activity: mux::ConnActivity,
    /// Liveness of the extra relay carriers, terminated with the main
    /// connection on a server-silence trip.
    carrier_activities: crate::liveness::ConnActivities,
    /// Current data path: the server relay (a carrier pool of one or more
    /// connections) or, after a successful negotiation, the direct UDP path.
    data_path: DataPath,
    listener: TcpListener,
    /// Whether data flows over a direct UDP path rather than the server relay.
    direct: bool,
    /// Resolves once when the direct QUIC connection closes (provider restart /
    /// QUIC idle timeout), tearing the proxy down so it re-negotiates. `None` on
    /// the relay path; set when the direct path comes up (at startup or on upgrade).
    direct_closed_rx: Option<oneshot::Receiver<()>>,
    /// Whether the direct UDP path was requested (`--udp`). When set and we are
    /// currently on the relay, `listen` periodically retries the direct path and
    /// upgrades to it without dropping the session.
    #[cfg(feature = "udp")]
    udp: bool,
    /// Control endpoint, retained to re-negotiate a direct path for the upgrade.
    #[cfg(feature = "udp")]
    endpoint: Endpoint,
    /// Tunnel secret, retained to derive the direct-path token on upgrade.
    #[cfg(feature = "udp")]
    secret: Option<String>,
    /// Tunnel id, retained as the winning-pair cache key on upgrade (Fase 3).
    #[cfg(feature = "udp")]
    tcp_secret_id: String,
    /// Explicit STUN server, retained for the upgrade negotiation.
    #[cfg(feature = "udp")]
    stun_server: Option<String>,
    /// Whether to attempt UPnP-IGD router port mapping during (re)negotiation.
    #[cfg(feature = "udp")]
    gather: crate::holepunch::GatherOptions,
    /// Fixed UDP source port for hole-punching (0 = ephemeral), retained so the
    /// upgrade re-negotiation binds the same port.
    #[cfg(feature = "udp")]
    udp_port: u16,
    /// Seconds before re-checking if the preferred UDP port was released by NAT.
    /// 0 = disable port-release detection.
    #[cfg(feature = "udp")]
    nat_udp_release_timeout: Duration,
    /// Capped exponential backoff for relay→direct upgrade retries.
    /// Sequence: 2, 4, 8, 16, … up to 256 s, then every ~4.3 min.
    #[cfg(feature = "udp")]
    upgrade_backoff: reconnect::Backoff,
    /// Monotonically increasing attempt counter for upgrade retry logs.
    #[cfg(feature = "udp")]
    upgrade_attempt: u64,
    /// Whether the server declared that it accepts
    /// [`ClientMessage::SecretPathReport`], retained past registration.
    ///
    /// The report is the ONLY way a secret tunnel's transport reaches the admin
    /// API (S-1: the direct path runs consumer↔provider and the server is not
    /// on it), and the first report is sent while still on the relay whenever
    /// the initial negotiation loses the race with the provider's offer. The
    /// upgrade below then moves every subsequent connection onto the direct
    /// path WITHOUT telling anyone, so `current_path` read `relay` — with a
    /// `path_reason` explaining a failure that no longer applied — for the rest
    /// of the session. Measured on this repository: the consumer logged
    /// `path=direct-udp` on 200 consecutive connections while the admin API
    /// answered `relay`. Same class as P-10 and the vhost `last_path` fix:
    /// a path field that cannot express what is happening is worse than absent,
    /// because an operator reads it as the truth.
    #[cfg(feature = "udp")]
    path_report: bool,
}

/// How long [`Proxy::new`] waits for a SIGN that UDP leaves this network (the
/// first STUN reflexive answer, `GatherOptions::reflexive_seen`) before it
/// returns on the relay and lets [`Proxy::listen`] adopt the verdict.
///
/// The negotiation used to be awaited to the end before the local listener
/// existed. On a network that drops UDP that is the STUN budget plus the check
/// round plus the QUIC connect budget: MEASURED 7.7 s of a consumer that looks
/// started and accepts nothing, at every start and every reconnect, against
/// 0.3 s without `--udp`.
///
/// The deadline is on the sign, not on the verdict, because a HEALTHY
/// negotiation is not short: the filtering probe alone waits 900 ms and the
/// check round follows (2.9–4.1 s measured in the NAT harness). A flat 1 s
/// deadline sent working direct paths to the relay, and `bore transfer --udp`
/// with them, since it reads `is_direct()` right after `new`. The sign itself
/// costs one STUN round trip, so this window only has to cover the provider
/// hint, the name lookups and that round trip.
const INITIAL_DIRECT_PROBE_GRACE: Duration = Duration::from_millis(1500);

/// Once the sign arrived, how much longer [`Proxy::new`] waits for the verdict.
/// Covers a healthy filtering probe + punch + check round + QUIC connect; a
/// negotiation that needs more is one that is failing, and it finishes in the
/// background like the no-sign case.
const INITIAL_DIRECT_VERDICT_GRACE: Duration = Duration::from_secs(4);

/// What the first direct negotiation hands back: the control stream it
/// borrowed, its verdict, and whether the server accepts a path report (S-1).
type InitialOutcome = (Delimited<mux::Stream>, Result<Option<DirectUpgrade>>, bool);

/// A first direct negotiation still in flight when [`Proxy::new`] returned. The
/// task owns the control stream until it ends; dropping this aborts it, so an
/// abandoned `Proxy` releases its connection at once.
struct InitialNegotiation {
    task: tokio_util::task::AbortOnDropHandle<InitialOutcome>,
    tcp_secret_id: String,
    carriers: u16,
}

/// Applies the verdict of the consumer's first direct negotiation: switch the
/// data path when it produced a connection, and report the path to the server
/// when the server declared it listens (S-1). Shared by the two places the
/// verdict can arrive — [`Proxy::new`] inside the grace window, and
/// [`Proxy::listen`] after it.
#[allow(clippy::too_many_arguments)]
#[cfg_attr(not(feature = "udp"), allow(unused_variables, clippy::ptr_arg))]
async fn adopt_initial_outcome(
    control: &mut Delimited<mux::Stream>,
    outcome: Result<Option<DirectUpgrade>>,
    path_report: bool,
    tcp_secret_id: &str,
    carriers: u16,
    data_path: &mut DataPath,
    direct: &mut bool,
    direct_closed_rx: &mut Option<oneshot::Receiver<()>>,
) {
    // The reason is captured BEFORE the match consumes the outcome, so the
    // report carries the same text the log line does rather than a second,
    // drifting description of the same failure.
    let path_reason: Option<String> = match &outcome {
        Ok(Some(_)) => None,
        Ok(None) => Some("server reported the direct path unavailable".into()),
        Err(err) => Some(format!("{err:#}")),
    };
    match outcome {
        #[cfg(feature = "udp")]
        Ok(Some(conn)) => {
            info!(%tcp_secret_id, "using direct udp path");
            // The direct path uses a single QUIC connection (one stream per
            // proxied connection); `--carriers` only governs the relay
            // fallback. Warn rather than silently ignore the flag (D8).
            if carriers > 1 {
                warn!(
                    %tcp_secret_id, carriers,
                    "secret --udp direct path uses a single QUIC connection; \
                     --carriers applies only to the relay fallback \
                     (multi-connection direct is not supported)"
                );
            }
            *direct_closed_rx = Some(spawn_closed_monitor(conn.clone()));
            *data_path = DataPath::Direct(conn);
            *direct = true;
        }
        // Unreachable without the `udp` feature (no direct path exists).
        #[cfg(not(feature = "udp"))]
        Ok(Some(_)) => {}
        Ok(None) => info!(%tcp_secret_id, "udp unavailable, using relay"),
        Err(err) => warn!(%err, "udp negotiation failed, using relay"),
    }
    if path_report {
        let path = if *direct { "direct" } else { "relay" };
        let send = control.send(ClientMessage::SecretPathReport {
            path: path.into(),
            reason: path_reason,
        });
        // Never fatal and always bounded (P-9): the report is observability,
        // and a tunnel that works must not die or stall because the admin page
        // cannot be updated.
        match tokio::time::timeout(ctrl_heartbeat_send_timeout(), send).await {
            Ok(Ok(())) => {}
            Ok(Err(err)) => {
                debug!(%err, "could not report the secret data path to the server")
            }
            Err(_) => debug!("reporting the secret data path timed out"),
        }
    }
}

/// Initial delay (s) for the UDP upgrade exponential backoff: 2, 4, 8, 16, …
#[cfg(feature = "udp")]
const UDP_UPGRADE_INITIAL_SECS: u64 = 2;

/// Maximum delay (s) for the UDP upgrade backoff (S-8).
///
/// This is the WORST-CASE time a tunnel stays on the relay after the thing
/// that was blocking the direct path goes away — a firewall rule withdrawn, a
/// captive portal cleared, a peer that was still booting. It used to be 256 s,
/// which is four and a half minutes of relay for a network that has been fine
/// for four of them.
///
/// 60 s is chosen for consistency with the mechanism this project already
/// ships: the VPN's direct upgrade retries on a FIXED 30 s grid
/// (`DIRECT_RETRY_INTERVAL`), and has done so in production. A secret tunnel
/// retrying at half that rate is the more conservative of the two, not a new
/// risk. The politeness argument against a short cap — a permanently-relay
/// tunnel repeats a STUN gather and a bounded check round forever — is the
/// same argument the VPN already answered, and the round is bounded by
/// `CHECK_TOTAL_CAP` (3 s) either way.
///
/// The backoff still GROWS (2, 4, 8, …): a path that is merely slow to settle
/// is not hammered, and the cap only decides how long the worst case lasts.
#[cfg(feature = "udp")]
const UDP_UPGRADE_MAX_SECS: u64 = 60;

/// S-8, asserted at COMPILE time rather than in a test: the worst-case relay
/// dwell after the direct path becomes possible again IS this cap, and the
/// relationship — not the number — is what must survive a future "let's back
/// off harder" change. A unit test would only report the regression after the
/// build; this refuses to produce the build.
#[cfg(feature = "udp")]
const _: () = assert!(
    UDP_UPGRADE_MAX_SECS <= 60,
    "a tunnel must not sit on the relay for more than a minute after the direct path becomes possible again"
);
#[cfg(feature = "udp")]
const _: () = assert!(
    UDP_UPGRADE_INITIAL_SECS < UDP_UPGRADE_MAX_SECS,
    "the upgrade backoff must still GROW from its initial delay"
);

impl Proxy {
    /// Connect to the server, register as a consumer of `tcp_secret_id`, and bind
    /// the local proxy listener.
    #[allow(clippy::too_many_arguments)]
    // Without the `udp` feature the data path never upgrades, so these stay `Relay`.
    #[cfg_attr(not(feature = "udp"), allow(unused_mut))]
    pub async fn new(
        to: &str,
        bind_addr: SocketAddr,
        tcp_secret_id: &str,
        secret: Option<&str>,
        insecure: bool,
        udp: bool,
        stun_server: Option<&str>,
        gather: crate::holepunch::GatherOptions,
        udp_port: u16,
        nat_udp_release_timeout: u64,
        carriers: u16,
        notes: Option<String>,
        auto_reconnect: bool,
    ) -> Result<Self> {
        #[cfg(not(feature = "udp"))]
        let _ = nat_udp_release_timeout;
        let endpoint = Endpoint::parse(to);
        let socket = transport::connect(&endpoint, insecure).await?;
        let (opener, _acceptor) = mux::client(socket);
        let ctrl_activity = opener.activity();
        let carrier_activities = crate::liveness::ConnActivities::default();
        let mut control = Delimited::with_label(
            opener
                .open()
                .await
                .context("failed to open control stream")?,
            "proxy/consumer",
        );

        // Send the registration first so the lazily-opened substream is announced
        // before the (server-initiated) auth handshake. The note rides along for
        // the admin status page.
        control
            .send(ClientMessage::ConnectSecret {
                id: tcp_secret_id.to_string(),
                notes,
                carriers,
                auto_reconnect,
                udp,
                local_proxy_port: bind_addr.port(),
                nat_udp_preferred_port: udp_port,
                nat_udp_release_timeout,
                stun_server: stun_server.map(|s| s.to_string()),
                upnp: gather.port_map,
                try_port_prediction: gather.port_prediction,
                carrier: false,
                // The consumer's main connection beats (plan 005, D3, D10).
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
            Some(ServerMessage::Challenge(_)) => {
                bail!("server requires authentication, but no client secret was provided");
            }
            Some(_) => bail!("unexpected response to secret connect"),
            None => bail!("unexpected EOF"),
        }

        // The relay carrier pool seeded with this (main) connection's opener.
        let pool = Arc::new(CarrierPool::new(mux::LinkOpener::Mux(opener)));
        let mut data_path = DataPath::Relay(Arc::clone(&pool));
        let mut direct = false;
        let mut direct_closed_rx = None;
        // Declared HERE and not inside the negotiation below, because the
        // answer outlives registration: a relay→direct upgrade happens minutes
        // later and has to report itself too (see `path_report` on `Proxy`).
        #[cfg(feature = "udp")]
        let mut path_report = false;

        // Optionally negotiate a direct UDP path; on any failure keep the relay so
        // the tunnel still works through the server.
        let (control, initial) = if udp {
            #[cfg(feature = "udp")]
            if secret.is_none() {
                warn!(
                    "--udp without --secret: the direct-path token derives from an empty key, so \
                     its security rests only on the (random) server nonce and the control channel. \
                     Pass --secret for a strong token."
                );
            }
            // S-1: `path_report` is set by the negotiation when the server's
            // UdpPunch declared it accepts a path report. Stays false against an
            // old server, and the report is then never sent — an old server
            // cannot decode the variant and would fail its control loop.
            //
            // The negotiation runs in its own task, which owns the control
            // stream until it ends, so that a slow one (UDP dropped on this
            // network) cannot keep the local listener closed: past the grace
            // window `new` returns on the relay and `listen` adopts the verdict.
            let reflexive_seen = Arc::new(tokio::sync::Notify::new());
            let mut task = tokio_util::task::AbortOnDropHandle::new(tokio::spawn({
                let endpoint = endpoint.clone();
                let secret = secret.map(str::to_string);
                let id = tcp_secret_id.to_string();
                let stun_server = stun_server.map(str::to_string);
                let mut gather = gather.clone();
                gather.reflexive_seen = Some(Arc::clone(&reflexive_seen));
                async move {
                    let mut accepts_report = false;
                    let outcome = negotiate_direct_consumer(
                        &mut control,
                        &endpoint,
                        secret.as_deref(),
                        &id,
                        stun_server.as_deref(),
                        &gather,
                        udp_port,
                        &mut accepts_report,
                    )
                    .await;
                    (control, outcome, accepts_report)
                }
            }));
            let early = tokio::time::timeout(INITIAL_DIRECT_PROBE_GRACE, async {
                tokio::select! {
                    joined = &mut task => Some(joined),
                    _ = reflexive_seen.notified() => None,
                }
            })
            .await;
            let joined = match early {
                Ok(Some(joined)) => Some(joined),
                Ok(None) => tokio::time::timeout(INITIAL_DIRECT_VERDICT_GRACE, &mut task)
                    .await
                    .ok(),
                Err(_) => None,
            };
            match joined {
                Some(joined) => {
                    let (mut control, outcome, accepts_report) =
                        joined.context("initial direct negotiation task failed")?;
                    #[cfg(feature = "udp")]
                    {
                        path_report = accepts_report;
                    }
                    adopt_initial_outcome(
                        &mut control,
                        outcome,
                        accepts_report,
                        tcp_secret_id,
                        carriers,
                        &mut data_path,
                        &mut direct,
                        &mut direct_closed_rx,
                    )
                    .await;
                    (Some(control), None)
                }
                None => {
                    info!(
                        %tcp_secret_id,
                        "direct udp negotiation still running; serving on the relay meanwhile"
                    );
                    let initial = InitialNegotiation {
                        task,
                        tcp_secret_id: tcp_secret_id.to_string(),
                        carriers,
                    };
                    (None, Some(initial))
                }
            }
        } else {
            (Some(control), None)
        };

        // On the relay path with `--carriers > 1`, open extra connections and add
        // their openers to the pool so the consumer's forwarded substreams spread
        // across several TCP connections (avoiding single-connection HOL). Each
        // extra is drained of heartbeats and pruned when it drops.
        if matches!(data_path, DataPath::Relay(_)) && carriers > 1 {
            for _ in 1..carriers {
                if let Err(err) = open_consumer_carrier(
                    &endpoint,
                    insecure,
                    secret,
                    tcp_secret_id,
                    bind_addr.port(),
                    &pool,
                    carriers,
                    &carrier_activities,
                )
                .await
                {
                    warn!(%err, "failed to open extra relay carrier");
                }
            }
            let opened = pool.len();
            if (opened as u16) < carriers {
                warn!(
                    %tcp_secret_id, requested = carriers, opened,
                    "consumer relay carrier pool degraded: fewer carriers connected than requested"
                );
            } else {
                info!(
                    %tcp_secret_id, requested = carriers, opened,
                    "consumer relay carrier pool established"
                );
            }
        }

        let listener = TcpListener::bind(bind_addr)
            .await
            .with_context(|| format!("failed to bind {bind_addr}"))?;
        info!(%tcp_secret_id, "proxying {bind_addr} to secret tunnel");

        Ok(Proxy {
            control,
            initial,
            ctrl_activity,
            carrier_activities,
            data_path,
            listener,
            direct,
            direct_closed_rx,
            #[cfg(feature = "udp")]
            udp,
            #[cfg(feature = "udp")]
            endpoint,
            #[cfg(feature = "udp")]
            secret: secret.map(str::to_string),
            #[cfg(feature = "udp")]
            tcp_secret_id: tcp_secret_id.to_string(),
            #[cfg(feature = "udp")]
            stun_server: stun_server.map(str::to_string),
            #[cfg(feature = "udp")]
            gather,
            #[cfg(feature = "udp")]
            udp_port,
            #[cfg(feature = "udp")]
            nat_udp_release_timeout: Duration::from_secs(nat_udp_release_timeout),
            #[cfg(feature = "udp")]
            upgrade_backoff: reconnect::Backoff::new_with(
                UDP_UPGRADE_INITIAL_SECS,
                UDP_UPGRADE_MAX_SECS,
            ),
            #[cfg(feature = "udp")]
            upgrade_attempt: 0,
            #[cfg(feature = "udp")]
            path_report,
        })
    }

    /// Returns the local address the proxy is listening on.
    pub fn local_addr(&self) -> Result<SocketAddr> {
        Ok(self.listener.local_addr()?)
    }

    /// Whether the proxy negotiated a direct UDP path (vs. the server relay).
    pub fn is_direct(&self) -> bool {
        self.direct
    }

    /// Waits for a first direct negotiation that outlived the grace window of
    /// [`Proxy::new`] (N-4) and adopts its verdict, so [`Proxy::is_direct`] is
    /// final. A no-op when `new` already had the verdict. Nothing is accepted
    /// on the local listener meanwhile; a caller that must serve during the
    /// wait calls [`Proxy::listen`], which adopts the same verdict itself.
    /// Bounded by the negotiation's own budgets. Cancel-safe: the pending
    /// negotiation stays in place until its verdict is in hand.
    pub async fn settle_initial(&mut self) -> Result<()> {
        let Some(initial) = self.initial.as_mut() else {
            return Ok(());
        };
        let joined = (&mut initial.task).await;
        let Some(initial) = self.initial.take() else {
            return Ok(());
        };
        let (mut control, outcome, accepts_report) =
            joined.context("initial direct negotiation task failed")?;
        #[cfg(feature = "udp")]
        {
            self.path_report = accepts_report;
        }
        adopt_initial_outcome(
            &mut control,
            outcome,
            accepts_report,
            &initial.tcp_secret_id,
            initial.carriers,
            &mut self.data_path,
            &mut self.direct,
            &mut self.direct_closed_rx,
        )
        .await;
        self.control = Some(control);
        Ok(())
    }

    /// Start forwarding: accept local connections, relay each to the provider.
    #[cfg_attr(not(feature = "udp"), allow(unused_mut))]
    pub async fn listen(self) -> Result<()> {
        let Proxy {
            control,
            initial,
            ctrl_activity,
            carrier_activities,
            mut data_path,
            listener,
            mut direct,
            mut direct_closed_rx,
            #[cfg(feature = "udp")]
            udp,
            #[cfg(feature = "udp")]
            endpoint,
            #[cfg(feature = "udp")]
            secret,
            #[cfg(feature = "udp")]
            tcp_secret_id,
            #[cfg(feature = "udp")]
            stun_server,
            #[cfg(feature = "udp")]
            gather,
            #[cfg(feature = "udp")]
            udp_port,
            #[cfg(feature = "udp")]
            mut upgrade_backoff,
            #[cfg(feature = "udp")]
            mut upgrade_attempt,
            #[cfg(feature = "udp")]
            nat_udp_release_timeout,
            #[cfg(feature = "udp")]
            mut path_report,
        } = self;
        let mut control = match (control, initial) {
            (Some(control), _) => control,
            // The first direct negotiation outlived the grace window: serve on
            // the relay until it ends, then adopt its verdict. Bounded by the
            // negotiation's own budgets (STUN, check round, QUIC connect).
            (None, Some(initial)) => {
                let InitialNegotiation {
                    mut task,
                    tcp_secret_id: id,
                    carriers,
                } = initial;
                let joined = loop {
                    tokio::select! {
                        joined = &mut task => break joined,
                        accepted = listener.accept() => {
                            forward_accepted(accepted, &data_path, "relay");
                        }
                    }
                };
                let (mut control, outcome, accepts_report) =
                    joined.context("initial direct negotiation task failed")?;
                #[cfg(feature = "udp")]
                {
                    path_report = accepts_report;
                }
                adopt_initial_outcome(
                    &mut control,
                    outcome,
                    accepts_report,
                    &id,
                    carriers,
                    &mut data_path,
                    &mut direct,
                    &mut direct_closed_rx,
                )
                .await;
                control
            }
            (None, None) => bail!("secret consumer has no control stream"),
        };
        let mut path = if direct { "direct-udp" } else { "relay" };
        #[cfg(feature = "udp")]
        let mut last_upgrade = tokio::time::Instant::now();
        #[cfg(not(feature = "udp"))]
        let _last_upgrade = tokio::time::Instant::now();
        // Port-release detection: when the preferred port was remapped by NAT,
        // switch to ephemeral probes and periodically re-check the preferred port.
        #[cfg(feature = "udp")]
        let mut preferred_port_remapped = false;
        #[cfg(not(feature = "udp"))]
        let mut preferred_port_remapped = false;
        // Pre-resolve one STUN target for the lightweight port-release check.
        #[cfg(feature = "udp")]
        let check_stun_addr = if gather.no_stun {
            None
        } else {
            crate::holepunch::resolve_live_stun_targets(
                &endpoint.host,
                endpoint.port,
                stun_server.as_deref(),
            )
            .await
            .ok()
            .and_then(|t| t.into_iter().next().map(|t| t.addr))
        };
        #[cfg(not(feature = "udp"))]
        let _check_stun_addr: Option<SocketAddr> = None;
        // Relay → direct upgrade state. The slow work (STUN gather, punch, QUIC
        // dial) runs in a spawned `upgrade_task` so the accept/forward loop never
        // stalls; this loop only does the quick control I/O. The receivers are
        // separate locals (not one struct) so the `select!` arms borrow disjoint
        // fields, and are declared unconditionally because `tokio::select!` does
        // not allow `#[cfg]` on its branches. An attempt is "in flight" exactly
        // while `nego_done_rx` is `Some`. Without the `udp` feature nothing ever
        // sets them, so the arms stay dormant.
        #[cfg(feature = "udp")]
        let mut waiting_for_stun_hint = false;
        #[cfg(not(feature = "udp"))]
        let _waiting_for_stun_hint = false;
        #[cfg(feature = "udp")]
        let mut effective_udp_port = udp_port;
        #[cfg(not(feature = "udp"))]
        let _effective_udp_port = 0u16;
        let mut nego_cand_rx: Option<oneshot::Receiver<UdpCandidateOffer>> = None;
        #[allow(clippy::type_complexity)]
        let mut nego_punch_tx: Option<oneshot::Sender<UdpPunchResult>> = None;
        let mut nego_done_rx: Option<oneshot::Receiver<DirectUpgrade>> = None;
        // Periodic timer that fires every nat_udp_release_timeout to re-check
        // whether the preferred port has been released by the NAT.
        #[cfg(feature = "udp")]
        let mut release_check = {
            let mut t = tokio::time::interval(nat_udp_release_timeout.max(Duration::from_secs(1)));
            t.set_missed_tick_behavior(MissedTickBehavior::Delay);
            t
        };
        #[cfg(not(feature = "udp"))]
        let mut release_check = {
            let mut t = tokio::time::interval(Duration::from_secs(3600));
            t.set_missed_tick_behavior(MissedTickBehavior::Delay);
            t
        };
        #[cfg(not(feature = "udp"))]
        let udp_port = 0u16;
        #[cfg(not(feature = "udp"))]
        let nat_udp_release_timeout = Duration::ZERO;
        #[cfg(not(feature = "udp"))]
        let mut upgrade_backoff = reconnect::Backoff::new_with(1, 1);
        #[cfg(not(feature = "udp"))]
        let mut upgrade_attempt = 0;
        // Periodic liveness ping so the server's recv-deadline reaper never trips
        // on a healthy idle consumer (a yamux substream hides a half-open peer).
        let mut ctrl_heartbeat = {
            let mut t = tokio::time::interval(ctrl_client_heartbeat());
            t.set_missed_tick_behavior(MissedTickBehavior::Delay);
            t
        };
        // Mutable for the same reason as in `Client::listen`: a server that
        // stops READING the control substream makes the heartbeat stand down
        // instead of wedging the loop (P-9, `beat_once`).
        let mut sends_ctrl_heartbeat = true;
        // Server-silence deadline (plan 005, D2): the server heartbeats every
        // 500 ms, so ANY inbound byte going missing for the deadline means the
        // path is dead although TCP still says ESTABLISHED.
        let silence = crate::liveness::client_silence_deadline();
        let mut liveness_tick = crate::liveness::LivenessTicker::new(silence);
        // Set while the server is silent but the direct path still serves.
        let mut silent_on_direct = false;
        loop {
            // Kick off an upgrade attempt on the timer. Non-blocking: the attempt
            // runs in `upgrade_task`; this loop keeps accepting and forwarding.
            #[cfg(feature = "udp")]
            if udp
                && !direct
                && nego_done_rx.is_none()
                && !waiting_for_stun_hint
                && last_upgrade.elapsed() >= upgrade_backoff.peek()
            {
                last_upgrade = tokio::time::Instant::now();
                upgrade_attempt += 1;
                let backoff_delay = upgrade_backoff.next_delay();
                // When the preferred port was remapped, use ephemeral so the
                // NAT entry for the preferred port expires naturally.
                effective_udp_port = if preferred_port_remapped { 0 } else { udp_port };
                if effective_udp_port != udp_port {
                    info!(
                        attempt = upgrade_attempt,
                        next_retry_s = backoff_delay.as_secs(),
                        "udp upgrade attempt #{upgrade_attempt}: preferred port :{udp_port} \
                         still REMAPPED on NAT, using ephemeral port to avoid refreshing \
                         the NAT entry; will re-check in {:?}",
                        nat_udp_release_timeout,
                    );
                } else {
                    info!(
                        attempt = upgrade_attempt,
                        next_retry_s = backoff_delay.as_secs(),
                        "starting udp upgrade attempt #{upgrade_attempt}; \
                         will retry in {}s on failure",
                        backoff_delay.as_secs(),
                    );
                }
                if control
                    .send(ClientMessage::UdpStunHintRequest)
                    .await
                    .is_err()
                {
                    return Ok(());
                }
                waiting_for_stun_hint = true;
            }
            tokio::select! {
                // Drain control so server heartbeats are read; surfaces teardown.
                message = control.recv() => {
                    match message? {
                        Some(ServerMessage::Heartbeat) | Some(ServerMessage::Ok) => (),
                        Some(ServerMessage::Error(err)) => error!(%err, "server error"),
                        Some(ServerMessage::Hello(_)) => warn!("unexpected hello"),
                        Some(ServerMessage::CarrierToken { .. }) => warn!("unexpected carrier token"),
                        Some(ServerMessage::Challenge(_)) => warn!("unexpected challenge"),
                        Some(ServerMessage::VhostUdp { .. }) => warn!("unexpected vhost udp offer"),
                        // Web-transfer owner replies; a secret tunnel never
                        // opens an owner session, so these cannot arrive here.
                        Some(ServerMessage::WebTransferRoomCreated { .. })
                        | Some(ServerMessage::WebTransferRoomResumed { .. }) => {
                            warn!("unexpected web-transfer room reply")
                        }
                        // Vhost-only (phase 03.3); a secret provider never
                        // declares `auto_carriers`, so this cannot arrive.
                        Some(ServerMessage::SetCarrierTarget { .. }) => {
                            warn!("unexpected carrier growth request")
                        }
                        // Deliver the brokered candidates to the in-flight upgrade
                        // task (which then punches + dials QUIC); else it is stray.
                        Some(ServerMessage::UdpPunch { nonce, peer, peer_selected_stun, tuning, peer_id: _, v2, path_report: accepts_report, peer_cert }) => match nego_punch_tx.take() {
                            Some(tx) => {
                                // S-1: the capability rides on `UdpPunch` and on
                                // nothing else, so a consumer whose FIRST
                                // negotiation was answered `UdpUnavailable` — no
                                // provider registered yet, the ordinary order of
                                // events for a pair that comes up together —
                                // never learned it at registration and could not
                                // report the upgrade it is about to complete.
                                // Learn it here, from the punch that is about to
                                // make the upgrade possible. Monotonic on
                                // purpose: capability, once declared by a server,
                                // is a property of that server for the life of
                                // the control connection.
                                #[cfg(feature = "udp")]
                                {
                                    path_report = path_report || accepts_report;
                                }
                                #[cfg(not(feature = "udp"))]
                                let _ = accepts_report;
                                if let Some(v2) = &v2 {
                                    debug!(
                                        generation = v2.generation,
                                        typed = v2.peer_typed.len(),
                                        capabilities = ?v2.peer_capabilities,
                                        "peer offered candidate model v2"
                                    );
                                }
                                let _ = tx.send(Some((
                                    nonce,
                                    peer,
                                    peer_selected_stun,
                                    tuning,
                                    v2,
                                    peer_cert,
                                )));
                            }
                            None => warn!("unexpected udp punch"),
                        },
                        Some(ServerMessage::UdpStunHint { stun_server: provider_stun_hint }) => {
                            #[cfg(feature = "udp")]
                            if waiting_for_stun_hint {
                                waiting_for_stun_hint = false;
                                info!(
                                    provider_selected_stun = ?provider_stun_hint,
                                    "consumer received provider stun hint for udp upgrade"
                                );
                                let (cand_rx, punch_tx, done_rx) = spawn_upgrade_attempt(
                                    endpoint.clone(),
                                    secret.clone(),
                                    tcp_secret_id.clone(),
                                    stun_server.clone(),
                                    provider_stun_hint,
                                    gather.clone(),
                                    effective_udp_port,
                                    upgrade_attempt as u32,
                                );
                                nego_cand_rx = Some(cand_rx);
                                nego_punch_tx = Some(punch_tx);
                                nego_done_rx = Some(done_rx);
                            } else {
                                warn!(?provider_stun_hint, "unexpected udp stun hint");
                            }
                            #[cfg(not(feature = "udp"))]
                            warn!(?provider_stun_hint, "unexpected udp stun hint");
                        }
                        Some(ServerMessage::UdpUnavailable) => match nego_punch_tx.take() {
                            // Provider not UDP-capable right now; tell the task to
                            // give up so it stops and we stay on the relay.
                            Some(tx) => {
                                let _ = tx.send(None);
                            }
                            None => warn!("unexpected udp unavailable"),
                        },
                        Some(ServerMessage::TestUdpWaiting) => warn!("unexpected udp diagnostic wait"),
                        Some(ServerMessage::TestUdpStart { .. }) => warn!("unexpected udp diagnostic start"),
                        Some(ServerMessage::PublicUdp { .. }) => warn!("unexpected public udp offer"),
                        Some(ServerMessage::SshJumpReady { .. }) => warn!("unexpected ssh jump ready"),
                        Some(ServerMessage::SshJumpUdp { .. }) => warn!("unexpected ssh jump udp offer"),
                        Some(ServerMessage::VhostReady { .. }) => warn!("unexpected vhost ready"),
                        Some(ServerMessage::VpnReady { .. }) => warn!("unexpected vpn ready"),
                        Some(ServerMessage::VpnError(err)) => error!(%err, "vpn error"),
                        Some(ServerMessage::VpnPeerJoin { .. }) => warn!("unexpected vpn peer join in 1:1 mode"),
                        Some(ServerMessage::VpnPeerLeave { .. }) => warn!("unexpected vpn peer leave in 1:1 mode"),
                        Some(ServerMessage::Warning(msg)) => tracing::warn!("{msg}"),
                        None => return Ok(()),
                    }
                }
                // The upgrade task gathered its candidates: send them on control
                // (this loop owns `control`, so no shared-mutable conflict).
                offer = recv_opt(&mut nego_cand_rx) => {
                    match offer {
                        Some(offer) => {
                            // Detect NAT remap of the preferred port so we stop
                            // refreshing it and let the entry expire.
                            if !preferred_port_remapped
                                && udp_port != 0
                                && nat_udp_release_timeout.as_secs() > 0
                            {
                                if let Some(first) = offer.candidates.first() {
                                    if first.port() != udp_port {
                                        preferred_port_remapped = true;
                                        info!(
                                            port = udp_port,
                                            reflexive_port = first.port(),
                                            recheck_s = nat_udp_release_timeout.as_secs(),
                                            "port :{udp_port} was REMAPPED to :{reflexive_port} \
                                             by NAT; switching to ephemeral probes. \
                                             Will re-check in {:?}",
                                            nat_udp_release_timeout,
                                            reflexive_port = first.port(),
                                        );
                                    }
                                }
                            }
                            if control.send(ClientMessage::UdpCandidateOffer(offer)).await.is_err() {
                                return Ok(());
                            }
                        }
                        // Gather failed (task dropped the sender): abort this attempt.
                        None => {
                            let next_s = upgrade_backoff.peek().as_secs();
                            info!(
                                attempt = upgrade_attempt,
                                next_retry_s = next_s,
                                "udp upgrade candidate gathering failed; \
                                 will retry in {next_s}s"
                            );
                            nego_punch_tx = None;
                            nego_done_rx = None;
                        }
                    }
                }
                // The upgrade task established a direct path: swap to it in place.
                done = recv_opt(&mut nego_done_rx) => {
                    nego_cand_rx = None;
                    nego_punch_tx = None;
                    if done.is_none() {
                        let next_s = upgrade_backoff.peek().as_secs();
                        info!(
                            attempt = upgrade_attempt,
                            next_retry_s = next_s,
                            "udp upgrade attempt failed; will retry in {next_s}s"
                        );
                    }
                    if let Some(_conn) = done {
                        #[cfg(feature = "udp")]
                        {
                            info!("upgraded relay → direct udp path");
                            upgrade_backoff.reset();
                            upgrade_attempt = 0;
                            direct_closed_rx = Some(spawn_closed_monitor(_conn.clone()));
                            data_path = DataPath::Direct(_conn);
                            direct = true;
                            path = "direct-udp";
                            // Tell the server, or the admin API keeps answering
                            // with the verdict from registration for the rest of
                            // the session (see `Proxy::path_report`). The
                            // `reason` is cleared on purpose: the field explains
                            // why the path is what it IS, and the failure that
                            // sent us to the relay no longer applies.
                            //
                            // BOUNDED, because this write lives in a `select!`
                            // arm — the exact shape of P-9, where an unbounded
                            // `send` against a peer that has stopped reading its
                            // half of the substream parks forever and the
                            // consumer stops accepting connections while still
                            // looking registered. Observability must never cost
                            // the data path, so a timeout here is a `debug!` and
                            // nothing more.
                            if path_report {
                                let send = control.send(ClientMessage::SecretPathReport {
                                    path: "direct".into(),
                                    reason: None,
                                });
                                match tokio::time::timeout(
                                    ctrl_heartbeat_send_timeout(),
                                    send,
                                )
                                .await
                                {
                                    Ok(Ok(())) => {}
                                    Ok(Err(err)) => debug!(
                                        %err,
                                        "could not report the upgraded secret data path"
                                    ),
                                    Err(_) => debug!(
                                        "reporting the upgraded secret data path timed out;                                          the server is not reading its control substream"
                                    ),
                                }
                            }
                        }
                    }
                }
                // Detect the direct UDP path dying (provider restart / QUIC close)
                // even while the server control channel stays up: tear down so
                // auto-reconnect re-negotiates a fresh path (direct or relay).
                _ = recv_opt(&mut direct_closed_rx) => {
                    warn!("direct udp path closed; reconnecting");
                    return Ok(());
                }
                // Periodic check: when the preferred port was remapped, try
                // to bind it again to see if the NAT has released it.
                _ = release_check.tick() => {
                    #[cfg(feature = "udp")]
                    if preferred_port_remapped && udp_port != 0
                        && nat_udp_release_timeout.as_secs() > 0
                    {
                        if let Some(ref stun_addr) = check_stun_addr {
                            let probe = crate::holepunch::check_reflexive_port(
                                udp_port, *stun_addr,
                            ).await;
                            // ONE decision point, shared with the public
                            // client: an unreachable probe measured nothing
                            // and must leave the flag exactly as it was.
                            preferred_port_remapped =
                                crate::holepunch::preferred_port_verdict(
                                    probe, preferred_port_remapped,
                                );
                            match probe {
                                Some(true) => {
                                    info!(
                                        port = udp_port,
                                        "port :{udp_port} is now PRESERVED on NAT! \
                                         Scheduling immediate direct path upgrade",
                                    );
                                    upgrade_backoff.reset();
                                    effective_udp_port = udp_port;
                                    // Force an immediate upgrade attempt.
                                    last_upgrade = tokio::time::Instant::now()
                                        .checked_sub(
                                            upgrade_backoff.peek()
                                                + Duration::from_millis(100),
                                        )
                                        .unwrap_or(tokio::time::Instant::now());
                                }
                                Some(false) => {
                                    info!(
                                        port = udp_port,
                                        recheck_s = nat_udp_release_timeout.as_secs(),
                                        "port :{udp_port} still REMAPPED on NAT; \
                                         will re-check in {:?}",
                                        nat_udp_release_timeout,
                                    );
                                }
                                None => {
                                    debug!(
                                        port = udp_port,
                                        "STUN probe for preferred port :{udp_port} \
                                         failed (server unreachable); will retry",
                                    );
                                }
                            }
                        }
                    }
                }
                _ = liveness_tick.tick() => {
                    if let Some(deadline) = silence {
                        let idle = ctrl_activity.inbound_idle();
                        if idle < deadline {
                            if silent_on_direct {
                                info!(%path, "server reachable again");
                                silent_on_direct = false;
                            }
                        } else if direct {
                            // The direct path runs consumer<->provider and
                            // does not need the server, so a server outage
                            // must not cost a working tunnel. Keep serving;
                            // the direct-closed arm reconnects the moment the
                            // direct path itself dies.
                            if !silent_on_direct {
                                warn!(?idle,
                                    "server silent; keeping the live direct path and \
                                     reconnecting only if it closes");
                                silent_on_direct = true;
                            }
                        } else {
                            // Terminate rather than close: a graceful close
                            // would queue behind data the dead path never
                            // drains (D2).
                            ctrl_activity.terminate();
                            let carriers = carrier_activities.terminate_all();
                            warn!(?idle, ?deadline, carriers,
                                "server silent; the connection is lost, dropping it");
                            bail!("server silent for {idle:?} (connection lost)");
                        }
                    }
                }
                _ = ctrl_heartbeat.tick(), if sends_ctrl_heartbeat => {
                    match crate::client::beat_once(&mut control).await {
                        crate::client::CtrlBeat::Sent => {}
                        crate::client::CtrlBeat::Closed => return Ok(()),
                        crate::client::CtrlBeat::PeerNotReading => {
                            warn!(
                                timeout = ?ctrl_heartbeat_send_timeout(),
                                "control heartbeat write blocked: the server is not reading \
                                 this consumer's control substream. Standing the heartbeat \
                                 down for this session rather than stalling the tunnel."
                            );
                            sends_ctrl_heartbeat = false;
                        }
                    }
                }
                accepted = listener.accept() => {
                    forward_accepted(accepted, &data_path, path);
                }
            }
        }
    }
}

/// Hands one accepted local connection to its own forwarding task on the
/// current data path. Never waits: the caller is an accept loop.
fn forward_accepted(
    accepted: io::Result<(TcpStream, SocketAddr)>,
    data_path: &DataPath,
    path: &'static str,
) {
    let (local, addr) = match accepted {
        Ok(pair) => pair,
        Err(err) => {
            warn!(%err, "failed to accept local connection");
            return;
        }
    };
    tune_tcp(&local);
    let opener = match data_path.opener() {
        Ok(opener) => opener,
        Err(err) => {
            warn!(%err, "no data path available, dropping connection");
            return;
        }
    };
    debug!(?addr, %path, "forwarding local connection over secret tunnel");
    tokio::spawn(
        async move {
            if let Err(err) = forward(local, opener).await {
                warn!(%err, "proxy connection closed with error");
            }
        }
        .instrument(info_span!("proxy", ?addr, %path)),
    );
}

/// Spawn a task that resolves the returned receiver once the direct QUIC
/// connection closes (provider restart / idle timeout / graceful close), so the
/// listen loop can tear down and re-negotiate.
#[cfg(feature = "udp")]
fn spawn_closed_monitor(conn: crate::holepunch::DirectConn) -> oneshot::Receiver<()> {
    let (tx, rx) = oneshot::channel();
    tokio::spawn(async move {
        conn.closed().await;
        let _ = tx.send(());
    });
    rx
}

/// Open one extra relay connection for the consumer's carrier pool: dial the
/// server, register as a consumer of `id`, and add its substream opener to `pool`.
/// A drain task reads (and discards) the server heartbeats so the connection stays
/// alive, and marks the carrier dead when it drops (so the pool prunes it).
#[allow(clippy::too_many_arguments)]
async fn open_consumer_carrier(
    endpoint: &Endpoint,
    insecure: bool,
    secret: Option<&str>,
    id: &str,
    local_proxy_port: u16,
    pool: &Arc<CarrierPool>,
    max: u16,
    activities: &crate::liveness::ConnActivities,
) -> Result<()> {
    let socket = transport::connect(endpoint, insecure).await?;
    let (opener, _acceptor) = mux::client(socket);
    let activity = opener.activity();
    let mut control = Delimited::with_label(
        opener
            .open()
            .await
            .context("failed to open carrier control stream")?,
        "server/secret/provider",
    );
    control
        .send(ClientMessage::ConnectSecret {
            id: id.to_string(),
            notes: None,
            carriers: 0,
            auto_reconnect: false,
            udp: false,
            // By this, and by the address, the server knows whose carrier it is.
            local_proxy_port,
            nat_udp_preferred_port: 0,
            nat_udp_release_timeout: 0,
            stun_server: None,
            upnp: false,
            try_port_prediction: false,
            // This is an extra relay carrier of an existing consumer: the server
            // must NOT register an admin entry for it and must NOT reap it (I-2).
            carrier: true,
            // Carriers send no heartbeat, so they declare none.
            ctrl_heartbeat_ms: 0,
            // A carrier owns no admin row, so there is nowhere to show it.
            client_version: String::new(),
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
        _ => bail!("unexpected response to carrier connect"),
    }
    let carrier = Carrier::new(mux::LinkOpener::Mux(opener));
    let alive = Arc::clone(&carrier.alive);
    if !pool.push(carrier, max as usize) {
        return Ok(()); // pool already at capacity
    }
    activities.track(activity.clone());
    let activities = activities.clone();
    tokio::spawn(async move {
        // The server heartbeats every carrier every 500 ms. Drain them so flow
        // control does not stall, and WATCH them: a carrier whose path died
        // leaves the pool within the deadline instead of hanging every
        // connection routed to it until the kernel gives up (≈15 min). The
        // check rides its own tick, never `timeout(recv)` (DEC-VE3).
        let silence = crate::liveness::client_silence_deadline();
        let mut liveness_tick = crate::liveness::LivenessTicker::new(silence);
        loop {
            tokio::select! {
                message = control.recv::<ServerMessage>() => {
                    if !matches!(message, Ok(Some(_))) {
                        break;
                    }
                }
                _ = liveness_tick.tick() => {
                    if activity.reap_due(silence) {
                        warn!(idle = ?activity.inbound_idle(),
                            "secret relay carrier silent; dropping it from the pool");
                        activity.terminate();
                        break;
                    }
                }
            }
        }
        alive.store(false, Ordering::Relaxed);
        activities.forget(&activity);
    });
    Ok(())
}

/// Resolve when an optional one-shot receiver completes, consuming it. Yields the
/// value (or `None` if the sender was dropped) and clears the slot; stays pending
/// forever when the slot is empty, so an idle `select!` arm never fires.
async fn recv_opt<T>(slot: &mut Option<oneshot::Receiver<T>>) -> Option<T> {
    use std::future::{poll_fn, Future};
    use std::pin::Pin;
    match slot {
        Some(rx) => {
            let res = poll_fn(|cx| Pin::new(&mut *rx).poll(cx)).await;
            *slot = None;
            res.ok()
        }
        None => pending().await,
    }
}

/// Bind a UDP socket and gather this consumer's candidates via STUN (no control
/// channel needed). Shared by the synchronous initial negotiation and the
/// background upgrade task.
#[cfg(feature = "udp")]
async fn gather_consumer_candidates(
    endpoint: &Endpoint,
    stun_server: Option<&str>,
    provider_stun_hint: Option<&str>,
    gather: &crate::holepunch::GatherOptions,
    udp_port: u16,
    generation: u32,
) -> Result<(
    tokio::net::UdpSocket,
    UdpCandidateOffer,
    Option<std::sync::Arc<crate::portmap::LeaseHandle>>,
)> {
    use crate::holepunch;
    // Single-owner traversal socket: the STUN chain runs demuxed under one
    // global budget; the raw socket is handed to punch/QUIC afterwards.
    let tsock = holepunch::UdpTraversalSocket::bind(udp_port).await?;
    let local_addr = tsock.local_addr();
    let stun_chain = holepunch::live_stun_target_names_with_hint(
        &endpoint.host,
        endpoint.port,
        stun_server,
        provider_stun_hint,
    );
    info!(
        role = "consumer",
        udp_local_addr = ?local_addr,
        requested_udp_port = udp_port,
        stun_override = stun_server.is_some(),
        provider_stun_hint,
        stun_chain = ?stun_chain,
        "consumer UDP candidate discovery configured"
    );
    // `--udp-no-stun`: no chain, so no lookups either (see the provider side).
    let stun_targets = if gather.no_stun {
        Vec::new()
    } else {
        match holepunch::resolve_live_stun_targets_with_hint(
            &endpoint.host,
            endpoint.port,
            stun_server,
            provider_stun_hint,
        )
        .await
        {
            Ok(targets) => targets,
            Err(err) => {
                warn!(%err, "no STUN targets resolved for consumer; offering non-STUN candidates only");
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
            "STUN returned no addresses".to_string()
        };
        bail!(
            "no UDP candidates for consumer: {stun_info} \
             (port_map={}, port_prediction={}, \
             local_addr={}); direct path unavailable",
            gather.port_map,
            gather.port_prediction,
            discovery
                .local_addr
                .map(|a| a.to_string())
                .unwrap_or_default(),
        );
    }
    info!(
        role = "consumer",
        udp_local_addr = ?discovery.local_addr,
        provider_stun_hint,
        selected_stun = selected_stun_name,
        selected_stun_addr = ?selected_stun_addr,
        stun_source,
        reflexive = ?reflexive,
        attempted_stun,
        stun_aligned = provider_stun_hint.is_some() && provider_stun_hint == selected_stun_name,
        candidates = ?discovery.candidates,
        "consumer offering udp candidates"
    );
    let offer = discovery.to_offer(0, generation);
    let socket = tsock.into_socket().await?;
    let lease = discovery.lease.clone();
    Ok((socket, offer, lease))
}

#[cfg(feature = "udp")]
async fn request_provider_stun_hint(
    control: &mut Delimited<mux::Stream>,
) -> Result<Option<String>> {
    control.send(ClientMessage::UdpStunHintRequest).await?;
    let hint = tokio::time::timeout(UDP_NEGOTIATE_TIMEOUT, async {
        loop {
            match control.recv().await? {
                Some(ServerMessage::UdpStunHint { stun_server }) => {
                    return Ok::<_, anyhow::Error>(stun_server);
                }
                Some(ServerMessage::Heartbeat) | Some(ServerMessage::Ok) => continue,
                Some(ServerMessage::Error(err)) => bail!("server error: {err}"),
                Some(other) => warn!(
                    ?other,
                    "unexpected response while waiting for udp stun hint"
                ),
                None => bail!("server closed during udp stun hint request"),
            }
        }
    })
    .await
    .context("timed out waiting for provider STUN hint")??;
    info!(provider_selected_stun = ?hint, "consumer received provider stun hint");
    Ok(hint)
}

/// Punch toward the brokered peer candidates and bring up the direct QUIC mux (no
/// control channel needed). Shared by the initial negotiation and the upgrade task.
#[cfg(feature = "udp")]
#[allow(clippy::too_many_arguments)]
async fn finish_direct_consumer(
    socket: tokio::net::UdpSocket,
    secret: Option<&str>,
    nonce: [u8; UDP_NONCE_LEN],
    peer: Vec<SocketAddr>,
    tuning: UdpDirectTuning,
    v2: Option<crate::shared::UdpPunchV2>,
    cache_key: Option<&str>,
    peer_cert: Option<String>,
) -> Result<crate::holepunch::DirectConn> {
    use crate::holepunch;
    let token = holepunch::derive_token(secret, &nonce);
    let pin = holepunch::decode_cert_pin(peer_cert.as_deref())?;
    let check_generation = v2.as_ref().and_then(|v| v.check_generation());
    match check_generation {
        // Fase 2: both peers support authenticated connectivity checks — the
        // check round replaces the blind punch, learns peer-reflexive
        // sources, and nominates the pair QUIC dials first. With a server-
        // computed adaptive plan (Fase 3) the round also gets kind-group
        // ordering, its window/retry budget, and RelayOnly short-circuits.
        Some(generation) => {
            let v2 = v2.as_ref().expect("check_generation implies v2");
            let plan_wire = v2.plan.as_ref();
            if let Some(plan) = plan_wire {
                info!(plan = %plan.summary(), "consumer received adaptive traversal plan");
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
            info!(peer_candidates = ?peer, generation, "consumer running connectivity checks before QUIC");
            let cfg = holepunch::CheckConfig {
                key: holepunch::derive_check_key(&token),
                generation,
                role: holepunch::CheckRole::Dialer,
                window: plan_wire
                    .map(holepunch::plan_check_window)
                    .unwrap_or(holepunch::CHECK_WINDOW),
                plan: (!v2.peer_typed.is_empty()).then(|| holepunch::CheckPlan {
                    groups: holepunch::plan_check_groups(
                        &v2.peer_typed,
                        &peer,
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
            let (conn, outcome) = holepunch::dialer_checks_then_quic(
                socket, peer, &cfg, token, tuning, cache_key, pin,
            )
            .await?;
            info!(
                nominated = ?outcome.nominated,
                learned_prflx = outcome.learned_prflx,
                checks_ms = outcome.checks_ms,
                "consumer direct path established after check round"
            );
            Ok(conn)
        }
        // Legacy peer: blind punch + dial-all, byte-identical to before.
        None => {
            info!(peer_candidates = ?peer, "consumer received peer candidates, punching + connecting QUIC");
            holepunch::connect_direct(socket, peer, token, tuning, pin).await
        }
    }
}

/// Negotiate a direct UDP path as the consumer (QUIC client), synchronously.
/// Used at startup in [`Proxy::new`] (blocking is fine there: no service is live
/// yet). Returns the authenticated direct connection on success, or `None` for the
/// relay. The relay→direct upgrade uses [`upgrade_task`] instead so it never blocks
/// the forwarding loop.
#[cfg(feature = "udp")]
#[allow(clippy::too_many_arguments)]
async fn negotiate_direct_consumer(
    control: &mut Delimited<mux::Stream>,
    endpoint: &Endpoint,
    secret: Option<&str>,
    tcp_secret_id: &str,
    stun_server: Option<&str>,
    gather: &crate::holepunch::GatherOptions,
    udp_port: u16,
    // S-1: set when the server declared, on its UdpPunch, that it accepts
    // `ClientMessage::SecretPathReport`. An out-param rather than a richer
    // return type because this function is cfg-split in two and the stub must
    // stay trivially equivalent; the caller needs the flag on EVERY exit path,
    // including the ones that return `None` after the punch arrived.
    server_accepts_path_report: &mut bool,
) -> Result<Option<crate::holepunch::DirectConn>> {
    let provider_stun_hint = request_provider_stun_hint(control).await?;
    // `_lease` keeps a managed port mapping renewed for the whole
    // negotiation (Fase 5); the consumer dials once, so its lifetime ends
    // with this attempt — the next retry re-gathers (and re-acquires).
    let (socket, offer, _lease) = gather_consumer_candidates(
        endpoint,
        stun_server,
        provider_stun_hint.as_deref(),
        gather,
        udp_port,
        0,
    )
    .await?;
    control
        .send(ClientMessage::UdpCandidateOffer(offer))
        .await?;

    // Await the server's brokering decision, draining heartbeats meanwhile.
    let outcome = tokio::time::timeout(UDP_NEGOTIATE_TIMEOUT, async {
        loop {
            match control.recv().await? {
                Some(ServerMessage::UdpPunch {
                    nonce,
                    peer,
                    peer_selected_stun,
                    tuning,
                    peer_id: _,
                    v2,
                    path_report,
                    peer_cert,
                }) => {
                    if let Some(v2) = &v2 {
                        debug!(
                            generation = v2.generation,
                            typed = v2.peer_typed.len(),
                            capabilities = ?v2.peer_capabilities,
                            "peer offered candidate model v2"
                        );
                    }
                    return Ok::<_, anyhow::Error>(Some((
                        nonce,
                        peer,
                        peer_selected_stun,
                        tuning,
                        v2,
                        path_report,
                        peer_cert,
                    )));
                }
                Some(ServerMessage::UdpUnavailable) => return Ok(None),
                Some(ServerMessage::Heartbeat) | Some(ServerMessage::Ok) => continue,
                Some(ServerMessage::Error(err)) => bail!("server error: {err}"),
                Some(_) => continue,
                None => bail!("unexpected EOF during udp negotiation"),
            }
        }
    })
    .await;
    let (nonce, peer, peer_selected_stun, tuning, v2, path_report, peer_cert) = match outcome {
        Ok(Ok(Some(value))) => value,
        Ok(Ok(None)) => return Ok(None),
        Ok(Err(err)) => return Err(err),
        Err(_) => {
            warn!(
                timeout = ?UDP_NEGOTIATE_TIMEOUT,
                "direct udp negotiation timed out after {UDP_NEGOTIATE_TIMEOUT:?}; \
                 falling back to relay — no UdpPunch received within timeout. \
                 Check STUN server reachability and provider connectivity"
            );
            return Ok(None);
        }
    };
    // S-1: hand the capability back as soon as it is known, so the caller can
    // report the RELAY fallback too — the report matters most exactly when the
    // direct path did not happen.
    *server_accepts_path_report = path_report;
    info!(
        provider_selected_stun = ?peer_selected_stun,
        "consumer received provider metadata for udp negotiation"
    );
    let cache_key = format!("secret:{tcp_secret_id}");
    Ok(Some(
        finish_direct_consumer(
            socket,
            secret,
            nonce,
            peer,
            tuning,
            v2,
            Some(&cache_key),
            peer_cert,
        )
        .await?,
    ))
}

/// Background relay→direct upgrade attempt. Runs the slow work (STUN gather,
/// punch, QUIC dial) off the forwarding loop. The control I/O is split with the
/// loop, which owns `control`: this task gathers candidates and hands them to the
/// loop via `cand_tx` (the loop sends them on control); the loop forwards the
/// brokered reply back via `punch_rx`; on success this task returns the direct
/// mux over `done_tx`. Dropping any sender signals "give up, stay on relay".
/// `(nonce, peer candidates, peer's STUN, tuning, v2 rider)` — the rider
/// (when present) carries the peer's typed candidates + capabilities (the
/// Fase-2 check gate via `check_generation()`) and the server-computed
/// adaptive plan (Fase 3). `None` rider keeps the legacy blind punch +
/// dial-all path byte-identical.
#[cfg(feature = "udp")]
type UdpPunchResult = Option<(
    [u8; UDP_NONCE_LEN],
    Vec<SocketAddr>,
    Option<String>,
    UdpDirectTuning,
    Option<crate::shared::UdpPunchV2>,
    Option<String>,
)>;

#[cfg(not(feature = "udp"))]
type UdpPunchResult = Option<(
    [u8; UDP_NONCE_LEN],
    Vec<SocketAddr>,
    Option<String>,
    UdpDirectTuning,
    Option<crate::shared::UdpPunchV2>,
    Option<String>,
)>;

#[cfg(feature = "udp")]
#[allow(clippy::too_many_arguments)]
fn spawn_upgrade_attempt(
    endpoint: Endpoint,
    secret: Option<String>,
    tcp_secret_id: String,
    stun_server: Option<String>,
    provider_stun_hint: Option<String>,
    gather: crate::holepunch::GatherOptions,
    udp_port: u16,
    generation: u32,
) -> (
    oneshot::Receiver<UdpCandidateOffer>,
    oneshot::Sender<UdpPunchResult>,
    oneshot::Receiver<crate::holepunch::DirectConn>,
) {
    let (cand_tx, cand_rx) = oneshot::channel();
    let (punch_tx, punch_rx) = oneshot::channel();
    let (done_tx, done_rx) = oneshot::channel();
    tokio::spawn(upgrade_task(
        endpoint,
        secret,
        tcp_secret_id,
        stun_server,
        provider_stun_hint,
        gather,
        udp_port,
        generation,
        cand_tx,
        punch_rx,
        done_tx,
    ));
    (cand_rx, punch_tx, done_rx)
}

/// Background relay→direct upgrade attempt. Runs the slow work (STUN gather,
/// punch, QUIC dial) off the forwarding loop. The control I/O is split with the
/// loop, which owns `control`: this task gathers candidates and hands them to the
/// loop via `cand_tx` (the loop sends them on control); the loop forwards the
/// brokered reply back via `punch_rx`; on success this task returns the direct
/// mux over `done_tx`. Dropping any sender signals "give up, stay on relay".
#[cfg(feature = "udp")]
#[allow(clippy::too_many_arguments)]
async fn upgrade_task(
    endpoint: Endpoint,
    secret: Option<String>,
    tcp_secret_id: String,
    stun_server: Option<String>,
    provider_stun_hint: Option<String>,
    gather: crate::holepunch::GatherOptions,
    udp_port: u16,
    generation: u32,
    cand_tx: oneshot::Sender<UdpCandidateOffer>,
    punch_rx: oneshot::Receiver<UdpPunchResult>,
    done_tx: oneshot::Sender<crate::holepunch::DirectConn>,
) {
    let (socket, candidates, _lease) = match gather_consumer_candidates(
        &endpoint,
        stun_server.as_deref(),
        provider_stun_hint.as_deref(),
        &gather,
        udp_port,
        generation,
    )
    .await
    {
        Ok(v) => v,
        Err(err) => {
            warn!(
                %err,
                "udp upgrade attempt failed at candidate gathering phase; \
                 staying on relay, will retry on next backoff tick"
            );
            return;
        }
    };
    if cand_tx.send(candidates).is_err() {
        return; // loop gone
    }
    let (nonce, peer, peer_selected_stun, tuning, v2, peer_cert) = match punch_rx.await {
        Ok(Some(v)) => v,
        _ => return, // unavailable / loop dropped the sender
    };
    info!(
        provider_selected_stun = ?peer_selected_stun,
        "consumer received provider metadata for udp upgrade"
    );
    let cache_key = format!("secret:{tcp_secret_id}");
    match finish_direct_consumer(
        socket,
        secret.as_deref(),
        nonce,
        peer,
        tuning,
        v2,
        Some(&cache_key),
        peer_cert,
    )
    .await
    {
        Ok(pair) => {
            let _ = done_tx.send(pair);
        }
        Err(err) => warn!(%err, "udp upgrade punch/connect phase failed; staying on relay"),
    }
}

#[cfg(not(feature = "udp"))]
#[allow(clippy::too_many_arguments)]
async fn negotiate_direct_consumer(
    _control: &mut Delimited<mux::Stream>,
    _endpoint: &Endpoint,
    _secret: Option<&str>,
    _tcp_secret_id: &str,
    _stun_server: Option<&str>,
    _gather: &crate::holepunch::GatherOptions,
    _udp_port: u16,
    _server_accepts_path_report: &mut bool,
) -> Result<Option<DirectUpgrade>> {
    warn!("built without the `udp` feature; ignoring direct-path request");
    Ok(None)
}

/// Forward one accepted local connection over a freshly opened data stream — a
/// relay substream or a direct native QUIC stream, depending on the path.
async fn forward(mut local: TcpStream, opener: StreamOpener) -> Result<()> {
    let mut stream = opener.open().await?;
    // Announce the stream so the peer routes it even if the local service waits
    // to speak first; the marker is consumed on the other end. Flush it so the
    // peer sees the stream promptly (a fresh QUIC stream is silent until flushed).
    mux::write_stream_ready(&mut stream, None).await?;
    stream.flush().await?;
    let buf = proxy_buffer_size();
    tokio::io::copy_bidirectional_with_sizes(&mut local, &mut stream, buf, buf).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nonce_is_random_and_nonzero() {
        // CSPRNG-backed: successive nonces differ and are not all-zero.
        let a = new_nonce();
        let b = new_nonce();
        assert_ne!(a, b, "two nonces must differ");
        assert_ne!(a, [0u8; UDP_NONCE_LEN], "nonce must not be all-zero");
    }

    #[test]
    fn provider_stun_hint_reads_registered_metadata() {
        let udp_registry = UdpRegistry::default();
        let (to_provider, _rx) = mpsc::channel(1);
        udp_registry.insert(
            "svc".to_string(),
            UdpReg {
                candidates: vec!["127.0.0.1:3478".parse().unwrap()],
                selected_stun: Some("stun.cloudflare.com:3478".to_string()),
                v2: None,
                profile: None,
                offer: Default::default(),
                nonce: [1u8; UDP_NONCE_LEN],
                quic_cert: None,
                to_provider,
            },
        );

        assert_eq!(
            provider_stun_hint(&udp_registry, "svc"),
            Some("stun.cloudflare.com:3478".to_string())
        );
        assert_eq!(provider_stun_hint(&udp_registry, "missing"), None);
    }

    /// Fase 7: the broker hands out a sprayed-escape role ONLY when both
    /// peers said they can play it.
    ///
    /// The escape is a rendezvous, so a role given to a peer whose partner
    /// cannot answer is worse than no role: that peer spends its entire
    /// fallback budget spraying at a side that is not drawing. The broker is
    /// the only party that sees both capability lists, which is why the gate
    /// lives here and not in the pure planner.
    #[test]
    fn the_spray_role_reaches_the_wire_only_when_both_peers_can_play_it() {
        use crate::shared::{
            UdpCandidateOffer, UdpFilterProbe, UdpNatMapping, UdpNatProfile, UDP_CAP_CHECK_V1,
            UDP_CAP_SPRAY_V1,
        };

        let offer = |caps: &[&str]| UdpCandidateOffer {
            candidates: vec!["203.0.113.4:41641".parse().unwrap()],
            capabilities: caps.iter().map(|c| c.to_string()).collect(),
            ..Default::default()
        };
        // The one cell the escape exists for: exactly one symmetric side, the
        // other filtering per address+port.
        let symmetric = UdpNatProfile {
            mapping: UdpNatMapping::Symmetric,
            observations: 2,
            ..Default::default()
        };
        let port_restricted = UdpNatProfile {
            mapping: UdpNatMapping::Eim,
            observations: 2,
            filtering_probe: Some(UdpFilterProbe::AddressAndPortDependent),
            ..Default::default()
        };

        let role_for = |r_caps: &[&str], p_caps: &[&str]| {
            let r_offer = offer(r_caps);
            let p_offer = offer(p_caps);
            let mut rider = crate::shared::UdpPunchV2::from_offer(&r_offer);
            attach_adaptive_plan(
                &mut rider,
                (&r_offer, Some(&port_restricted)),
                (&p_offer, Some(&symmetric)),
                true,
                "test",
            );
            rider.and_then(|r| r.plan).and_then(|p| p.spray_role)
        };

        let both = [UDP_CAP_CHECK_V1, UDP_CAP_SPRAY_V1];
        assert_eq!(role_for(&both, &both).as_deref(), Some("easy"));
        // Either side missing the capability ⇒ no role for EITHER rider.
        assert_eq!(role_for(&both, &[UDP_CAP_CHECK_V1]), None);
        assert_eq!(role_for(&[UDP_CAP_CHECK_V1], &both), None);
        assert_eq!(role_for(&[], &[]), None);
    }

    /// `bore server --no-udp-adaptive-plan` is the documented kill switch for
    /// the whole Fase 3 planner, and before this test nothing anywhere pulled
    /// it: not a unit test, not `vpn_netns_test.sh`, not `udp_nat_netns_test.sh`.
    /// The one existing caller in these tests passes `enabled: true`.
    ///
    /// A kill switch nobody tests is a kill switch that may not kill, and this
    /// one is the operator's only escape if the planner ever misroutes a pair.
    /// So the inputs here are deliberately the BEST case for computing a plan —
    /// both profiles present, both peers advertising every capability, the exact
    /// pairing that `the_spray_role_reaches_the_wire_only_when_both_peers_can_
    /// play_it` above proves yields `Some("easy")` — and the only difference is
    /// the flag. Anything less would pass for the wrong reason.
    ///
    /// The rider itself must SURVIVE: disabling the planner must fall back to
    /// the legacy blind punch, not suppress the punch. A rider that came back
    /// `None` would be a different and much worse bug than a missing plan.
    #[test]
    fn the_adaptive_plan_kill_switch_actually_kills_the_plan() {
        use crate::shared::{
            UdpCandidateKind, UdpCandidateOffer, UdpFilterProbe, UdpNatMapping, UdpNatProfile,
            UdpTypedCandidate, UDP_CAP_CHECK_V1, UDP_CAP_SPRAY_V1,
        };

        // The rider carries `typed_candidates`, NOT the legacy `candidates`
        // list -- `UdpPunchV2` has no field for the latter at all. An offer
        // that fills only the legacy list therefore produces a rider with an
        // empty `peer_typed`, which is the product behaving correctly and a
        // test asserting the wrong thing. Both lists are populated here
        // because a real offer carries both.
        let offer = || UdpCandidateOffer {
            candidates: vec!["203.0.113.4:41641".parse().unwrap()],
            typed_candidates: vec![UdpTypedCandidate {
                addr: "203.0.113.4:41641".parse().unwrap(),
                kind: UdpCandidateKind::Reflexive,
                priority: 100,
            }],
            capabilities: [UDP_CAP_CHECK_V1, UDP_CAP_SPRAY_V1]
                .iter()
                .map(|c| c.to_string())
                .collect(),
            ..Default::default()
        };
        let symmetric = UdpNatProfile {
            mapping: UdpNatMapping::Symmetric,
            observations: 2,
            ..Default::default()
        };
        let port_restricted = UdpNatProfile {
            mapping: UdpNatMapping::Eim,
            observations: 2,
            filtering_probe: Some(UdpFilterProbe::AddressAndPortDependent),
            ..Default::default()
        };

        let plan_with = |enabled: bool| {
            let r_offer = offer();
            let p_offer = offer();
            let mut rider = crate::shared::UdpPunchV2::from_offer(&r_offer);
            attach_adaptive_plan(
                &mut rider,
                (&r_offer, Some(&port_restricted)),
                (&p_offer, Some(&symmetric)),
                enabled,
                "test",
            );
            rider
        };

        // Control: with the switch ON these exact inputs produce a plan.
        // Without this half, the assertion below could pass because the inputs
        // were wrong rather than because the flag worked.
        let on = plan_with(true).expect("rider must exist with the planner on");
        assert!(
            on.plan.is_some(),
            "control arm produced no plan, so the kill-switch assertion would be vacuous"
        );

        // The switch itself.
        let off = plan_with(false).expect("disabling the PLANNER must not remove the PUNCH");
        assert!(
            off.plan.is_none(),
            "--no-udp-adaptive-plan must leave the rider with no plan, got {:?}",
            off.plan
        );
        // And the candidates still ride on BOTH arms, or the peer has nothing
        // to punch to. An `||` here would pass on the control arm alone, which
        // is precisely the arm the kill switch does not touch -- the assertion
        // has to bind the arm under test.
        assert!(
            !on.peer_typed.is_empty(),
            "control arm carries no candidates, so the assertion below is vacuous"
        );
        assert!(
            !off.peer_typed.is_empty(),
            "disabling the planner must leave the candidates for the legacy blind punch"
        );
    }
}
