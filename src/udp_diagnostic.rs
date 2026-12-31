//! Coordinated two-peer diagnostics for `bore test-udp --tcp-secret-id`.
//!
//! The ordinary `holepunch::diagnose` command inspects one host. This module adds
//! a paired mode: two peers register with the server under the same id, exchange
//! UDP candidates, try the real direct QUIC path, and then run the same latency
//! and throughput probes over the TCP relay fallback.

use std::collections::BTreeSet;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context as TaskContext, Poll};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use dashmap::DashMap;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::sync::oneshot;
use tokio::time::timeout;
use tracing::{info, trace, warn};
use uuid::Uuid;

#[cfg(target_os = "linux")]
use procfs::process::Process;
#[cfg(target_os = "linux")]
use procfs::{
    page_size, ticks_per_second, CpuInfo, CpuTime, Current, CurrentSI, KernelStats, LoadAverage,
    Meminfo,
};

use crate::adaptive_nat;
use crate::auth::Authenticator;
use crate::holepunch::{self, NatClass, StunObservation};
use crate::mux;
#[cfg(feature = "udp")]
use crate::shared::UdpAdaptiveMode;
use crate::shared::{
    proxy_buffer_size, ClientMessage, Delimited, ServerMessage, UdpAdaptiveCandidateKind,
    UdpAdaptivePlan, UdpCandidateKind, UdpDirectTuning, UdpTestOptions, UdpTestPeerSummary,
    UdpTestRole, UDP_NONCE_LEN,
};
use crate::transport::{self, Endpoint};
const LATENCY_SAMPLES: u16 = 8;
const OP_LATENCY: u8 = 1;
const OP_BANDWIDTH: u8 = 2;
const OP_METRICS: u8 = 3;
const METRICS_MAX_JSON: usize = 16 * 1024;
/// How long to wait for the peer to have read the metrics sent to it.
const METRICS_READ_WITHIN: Duration = Duration::from_secs(5);
const DEFAULT_CHUNK: usize = 64 * 1024;

/// Pending `test-udp` sessions, keyed by `tcp-secret-id`.
pub type Registry = Arc<DashMap<String, PendingPeer>>;

/// Server-side state for the first diagnostic peer waiting for its counterpart.
pub struct PendingPeer {
    token: Uuid,
    peer: SocketAddr,
    opener: mux::Opener,
    candidates: Vec<SocketAddr>,
    summary: UdpTestPeerSummary,
    options: UdpTestOptions,
    start_tx: oneshot::Sender<PeerStart>,
}

struct PeerStart {
    role: UdpTestRole,
    nonce: [u8; UDP_NONCE_LEN],
    peer_opener: mux::Opener,
    peer_candidates: Vec<SocketAddr>,
    peer_summary: UdpTestPeerSummary,
    adaptive_plan: UdpAdaptivePlan,
    options: UdpTestOptions,
    tuning: UdpDirectTuning,
    round: RoundCtx,
}

/// A re-brokered retry round delivered to one side's relay loop: fresh nonce,
/// the OTHER peer's fresh candidates/summary, and the recomputed plan.
struct RoundStart {
    generation: u32,
    nonce: [u8; UDP_NONCE_LEN],
    peer_candidates: Vec<SocketAddr>,
    peer_summary: UdpTestPeerSummary,
    adaptive_plan: UdpAdaptivePlan,
}

/// Per-side handle to the paired session's retry-round broker.
struct RoundCtx {
    broker: Arc<RoundBroker>,
    restarts: tokio::sync::mpsc::Receiver<RoundStart>,
    side: usize,
    role: UdpTestRole,
    options: UdpTestOptions,
    tuning: UdpDirectTuning,
}

/// Retry-round broker shared by the two server tasks of one paired session.
///
/// P1 fix (stale-candidate retries): a diagnostic retry used to bind a NEW
/// socket while both peers kept punching the OLD round's candidates, so a NAT
/// that allocates per-socket mappings made every retry a guaranteed miss. Now
/// each side re-runs discovery and re-offers via a fresh `TestUdpJoin`; when
/// BOTH re-offers are in, the broker mints a fresh nonce, recomputes the
/// adaptive plan, bumps the generation, and hands both sides a [`RoundStart`].
struct RoundBroker {
    inner: std::sync::Mutex<RoundInner>,
}

struct RoundInner {
    generation: u32,
    offers: [Option<(Vec<SocketAddr>, UdpTestPeerSummary)>; 2],
    to_side: [Option<tokio::sync::mpsc::Sender<RoundStart>>; 2],
}

impl RoundBroker {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: std::sync::Mutex::new(RoundInner {
                generation: 0,
                offers: [None, None],
                to_side: [None, None],
            }),
        })
    }

    /// Register one side's restart queue. Called once per side at pairing.
    fn register(self: &Arc<Self>, side: usize) -> tokio::sync::mpsc::Receiver<RoundStart> {
        let (tx, rx) = tokio::sync::mpsc::channel(4);
        self.inner.lock().unwrap_or_else(|p| p.into_inner()).to_side[side] = Some(tx);
        rx
    }

    /// Record one side's fresh re-offer. When both sides of the next round have
    /// re-offered, fire the round: fresh nonce + recomputed plan + generation+1,
    /// delivered to BOTH sides' restart queues. Returns the fired generation.
    fn offer(
        &self,
        side: usize,
        candidates: Vec<SocketAddr>,
        summary: UdpTestPeerSummary,
    ) -> Option<u32> {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        inner.offers[side] = Some((candidates, summary));
        if !inner.offers.iter().all(Option::is_some) {
            return None;
        }
        let (c0, s0) = inner.offers[0].take().expect("checked above");
        let (c1, s1) = inner.offers[1].take().expect("checked above");
        inner.generation += 1;
        let generation = inner.generation;
        let nonce = new_nonce();
        let plan = adaptive_nat::plan_for_pair(
            &adaptive_nat::NatProfile::from_summary(&s0),
            &adaptive_nat::NatProfile::from_summary(&s1),
        )
        .to_wire();
        // Each side receives the OTHER side's fresh candidates/summary.
        let starts = [
            RoundStart {
                generation,
                nonce,
                peer_candidates: c1,
                peer_summary: s1,
                adaptive_plan: plan.clone(),
            },
            RoundStart {
                generation,
                nonce,
                peer_candidates: c0,
                peer_summary: s0,
                adaptive_plan: plan,
            },
        ];
        for (idx, start) in starts.into_iter().enumerate() {
            if let Some(tx) = &inner.to_side[idx] {
                if tx.try_send(start).is_err() {
                    warn!(
                        side = idx,
                        "test-udp retry round dropped (restart queue full/closed)"
                    );
                }
            }
        }
        info!(
            generation,
            "test-udp re-brokered retry round (fresh nonce + candidates + plan)"
        );
        Some(generation)
    }
}

struct PendingGuard {
    registry: Registry,
    id: String,
    token: Uuid,
}

impl Drop for PendingGuard {
    fn drop(&mut self) {
        let token = self.token;
        let _ = self
            .registry
            .remove_if(&self.id, |_, pending| pending.token == token);
    }
}

/// Serve one server-side paired `bore test-udp` peer.
#[allow(clippy::too_many_arguments)]
pub async fn serve_peer(
    mut control: Delimited<mux::Stream>,
    opener: mux::Opener,
    acceptor: mux::Acceptor,
    registry: Registry,
    id: String,
    peer: SocketAddr,
    mut candidates: Vec<SocketAddr>,
    summary: UdpTestPeerSummary,
    options: UdpTestOptions,
    tuning: UdpDirectTuning,
) -> Result<()> {
    // Peer-controlled list: validate/dedup/cap before storing/forwarding (I-11).
    let san = holepunch::sanitize_candidates(&mut candidates);
    holepunch::log_dropped_candidates("test-udp-join", candidates.len(), &san);
    if let Some((_key, pending)) = registry.remove(&id) {
        let nonce = new_nonce();
        let effective = merge_options(pending.options, options);
        let adaptive_plan = adaptive_nat::plan_for_pair(
            &adaptive_nat::NatProfile::from_summary(&pending.summary),
            &adaptive_nat::NatProfile::from_summary(&summary),
        )
        .to_wire();
        // Retry-round broker: side 0 = first peer (Listener), side 1 = this
        // peer (Dialer). Roles stay stable across retry rounds.
        let broker = RoundBroker::new();
        let first_round = RoundCtx {
            broker: Arc::clone(&broker),
            restarts: broker.register(0),
            side: 0,
            role: UdpTestRole::Listener,
            options: effective,
            tuning,
        };
        let second_round = RoundCtx {
            broker: Arc::clone(&broker),
            restarts: broker.register(1),
            side: 1,
            role: UdpTestRole::Dialer,
            options: effective,
            tuning,
        };
        let first = PeerStart {
            role: UdpTestRole::Listener,
            nonce,
            peer_opener: opener.clone(),
            peer_candidates: candidates.clone(),
            peer_summary: summary.clone(),
            adaptive_plan: adaptive_plan.clone(),
            options: effective,
            tuning,
            round: first_round,
        };
        if pending.start_tx.send(first).is_ok() {
            info!(%id, first = %pending.peer, second = %peer, "paired udp diagnostic peers");
            control
                .send(ServerMessage::TestUdpStart {
                    role: UdpTestRole::Dialer,
                    nonce,
                    peer_candidates: pending.candidates,
                    peer_summary: pending.summary,
                    adaptive_plan: Some(adaptive_plan),
                    options: effective,
                    tuning,
                    recandidate: true,
                    generation: 0,
                })
                .await?;
            return relay_loop(control, acceptor, pending.opener, second_round).await;
        }
        warn!(%id, "waiting udp diagnostic peer disappeared before pairing");
    }

    wait_for_peer(
        control, opener, acceptor, registry, id, peer, candidates, summary, options,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn wait_for_peer(
    mut control: Delimited<mux::Stream>,
    opener: mux::Opener,
    acceptor: mux::Acceptor,
    registry: Registry,
    id: String,
    peer: SocketAddr,
    candidates: Vec<SocketAddr>,
    summary: UdpTestPeerSummary,
    options: UdpTestOptions,
) -> Result<()> {
    let (start_tx, start_rx) = oneshot::channel();
    let token = Uuid::new_v4();
    registry.insert(
        id.clone(),
        PendingPeer {
            token,
            peer,
            opener,
            candidates,
            summary,
            options,
            start_tx,
        },
    );
    let guard = PendingGuard {
        registry,
        id: id.clone(),
        token,
    };
    control.send(ServerMessage::TestUdpWaiting).await?;
    info!(%id, %peer, "udp diagnostic peer waiting");

    let start = tokio::select! {
        start = start_rx => start.context("diagnostic pairing cancelled")?,
        message = control.recv::<ClientMessage>() => {
            match message? {
                Some(_) => bail!("unexpected diagnostic control message while waiting"),
                None => return Ok(()),
            }
        }
    };
    drop(guard);

    control
        .send(ServerMessage::TestUdpStart {
            role: start.role,
            nonce: start.nonce,
            peer_candidates: start.peer_candidates,
            peer_summary: start.peer_summary,
            adaptive_plan: Some(start.adaptive_plan),
            options: start.options,
            tuning: start.tuning,
            recandidate: true,
            generation: 0,
        })
        .await?;
    relay_loop(control, acceptor, start.peer_opener, start.round).await
}

async fn relay_loop(
    mut control: Delimited<mux::Stream>,
    mut acceptor: mux::Acceptor,
    peer_opener: mux::Opener,
    mut round: RoundCtx,
) -> Result<()> {
    loop {
        tokio::select! {
            message = control.recv::<ClientMessage>() => {
                match message? {
                    // Retry re-offer (P1 fix): this side failed its direct
                    // attempt, bound a fresh socket and re-ran discovery. Feed
                    // the broker; when the peer re-offers too, both restart
                    // queues get a fresh round.
                    Some(ClientMessage::TestUdpJoin { candidates: mut cands, summary, .. }) => {
                        let san = holepunch::sanitize_candidates(&mut cands);
                        holepunch::log_dropped_candidates("test-udp-rejoin", cands.len(), &san);
                        round.broker.offer(round.side, cands, summary);
                    }
                    Some(_) => warn!("unexpected diagnostic control message after pairing"),
                    None => return Ok(()),
                }
            }
            restart = round.restarts.recv() => {
                if let Some(rs) = restart {
                    control
                        .send(ServerMessage::TestUdpStart {
                            role: round.role,
                            nonce: rs.nonce,
                            peer_candidates: rs.peer_candidates,
                            peer_summary: rs.peer_summary,
                            adaptive_plan: Some(rs.adaptive_plan),
                            options: round.options,
                            tuning: round.tuning,
                            recandidate: true,
                            generation: rs.generation,
                        })
                        .await?;
                }
            }
            inbound = acceptor.accept() => {
                let Some(mut source) = inbound else {
                    return Ok(());
                };
                let peer_opener = peer_opener.clone();
                tokio::spawn(async move {
                    let mut target = match peer_opener.open().await {
                        Ok(target) => target,
                        Err(err) => {
                            trace!(%err, "failed to open diagnostic peer stream");
                            return;
                        }
                    };
                    if target.write_all(&[mux::STREAM_READY]).await.is_err() {
                        return;
                    }
                    let buf = proxy_buffer_size();
                    let _ =
                        tokio::io::copy_bidirectional_with_sizes(&mut source, &mut target, buf, buf)
                            .await;
                });
            }
        }
    }
}

/// Run the paired `bore test-udp` diagnostic client.
#[allow(clippy::too_many_arguments)]
pub async fn run_peer_test(
    to: &str,
    tcp_secret_id: &str,
    secret: Option<&str>,
    insecure: bool,
    stun_server: Option<&str>,
    gather: holepunch::GatherOptions,
    preferred_port: u16,
    options: UdpTestOptions,
) -> Result<()> {
    println!("bore paired UDP / NAT diagnostic");
    println!("================================");
    println!("Session id        : {tcp_secret_id}");
    let host_start = capture_host_sample();
    let run_started = Instant::now();

    let endpoint = Endpoint::parse(to);
    let socket = holepunch::bind_socket(preferred_port).await?;
    let mut local =
        inspect_local_nat(&socket, Some((&endpoint.host, endpoint.port)), stun_server).await;
    let stun_chain = holepunch::live_stun_target_names(&endpoint.host, endpoint.port, stun_server);
    println!();
    println!("Live tunnel STUN chain : {}", stun_chain.join(", "));
    let stun_targets = match holepunch::resolve_live_stun_targets(
        &endpoint.host,
        endpoint.port,
        stun_server,
    )
    .await
    {
        Ok(targets) => targets,
        Err(err) => {
            println!("Live tunnel STUN resolve: FAILED ({err}); using non-STUN candidates only");
            Vec::new()
        }
    };
    // Single-owner traversal socket: demuxed STUN chain under one budget.
    // (inspect_local_nat above used the raw socket serially, which is safe:
    // one reader at a time — the actor starts only now.)
    let tsock = holepunch::UdpTraversalSocket::from_socket(socket);
    let discovery = holepunch::gather_candidates_traversal(&tsock, &stun_targets, &gather).await;
    let socket = tsock
        .into_socket()
        .await
        .context("traversal socket handoff failed")?;
    match &discovery.selected_stun {
        Some(stun) => println!(
            "Live tunnel STUN used  : {} ({}, {}) -> {}",
            stun.requested,
            stun.addr,
            stun.source.as_str(),
            stun.reflexive
        ),
        None => println!("Live tunnel STUN used  : <none>"),
    }
    let candidates = discovery.candidates;
    local.summary.candidate_kinds = discovery.candidate_kinds.clone();
    local.summary.candidate_count = candidates.len();
    print_local_nat_report(&local, &candidates);

    let socket_tcp = transport::connect(&endpoint, insecure).await?;
    let (opener, acceptor) = mux::client(socket_tcp);
    let mut control = Delimited::with_label(
        opener
            .open()
            .await
            .context("failed to open diagnostic control stream")?,
        "test-udp/peer",
    );
    control
        .send(ClientMessage::TestUdpJoin {
            id: tcp_secret_id.to_string(),
            candidates: candidates.clone(),
            summary: local.summary.clone(),
            options,
        })
        .await?;
    if let Some(secret) = secret {
        Authenticator::new(secret)
            .client_handshake(&mut control)
            .await?;
    }

    let local_profile = adaptive_nat::NatProfile::from_summary(&local.summary);
    let start = wait_for_start(&mut control).await?;
    let peer_profile = adaptive_nat::NatProfile::from_summary(&start.peer_summary);
    let local_plan = adaptive_nat::plan_for_pair(&local_profile, &peer_profile);
    // Recorded BEFORE the plan is consumed, because it is a different fact: it
    // says the plan came from the SERVER, which is what makes the two spray
    // roles complementary. A locally derived plan carries no spray role at all.
    let server_brokered = start.adaptive_plan.is_some();
    let adaptive_plan = start.adaptive_plan.unwrap_or_else(|| local_plan.to_wire());
    trace!(
        ?local_profile,
        ?peer_profile,
        local_plan = %local_plan.summary(),
        adaptive_plan = %adaptive_plan.summary(),
        "adaptive NAT preview"
    );

    let ordered_peer_candidates =
        order_peer_candidates(&start.peer_candidates, &start.peer_summary, &adaptive_plan);

    print_pairing_report(
        &start.peer_summary,
        &start.peer_candidates,
        start.role,
        start.options,
        &adaptive_plan,
    );
    // Honest-output note. Until V-2 the candidate ORDER was advisory here and
    // nowhere else — the diagnostic dialled every candidate concurrently while
    // the real tunnel paths ran the authenticated round in planned kind
    // groups. It now runs the same round the tunnel does, but ONLY when the
    // peer can answer one, so the line has to say which of the two happened
    // rather than describe a fixed behaviour.
    if start.peer_summary.checks {
        println!(
            "Candidate order    : enforced (authenticated check round, planned kind groups \
             — the same path a real tunnel takes)"
        );
    } else {
        // `checks` arrives FALSE for two different reasons and this line used to
        // assert the first one. The peer's summary travels to the SERVER
        // (`ClientMessage::TestUdpJoin`) and comes back to the other peer inside
        // `peer_summary`, so the server deserializes it into ITS OWN definition
        // of the struct and re-serializes it: a server older than the field
        // drops it, both peers read the `#[serde(default)]` false, and each
        // blames the other. MEASURED 2026-09-13: two peers running the SAME,
        // newest binary each reported the other as legacy through a server at
        // `main - ed50a40f`, a revision whose `UdpTestPeerSummary` has no
        // `checks` field at all. An additive `#[serde(default)]` field is safe
        // on a POINT-TO-POINT wire; it is not safe across a party that rewrites
        // the message. The adjacent "Traversal round" line carries an
        // independent read on the server's vintage, so it is named here rather
        // than guessed at.
        println!(
            "Candidate order    : advisory only (the peer's check-round capability did \
             not arrive — either the peer predates it, or the SERVER does: the summary \
             is re-serialized by the server, so one older than the field drops it \
             silently. See the Traversal round line below for an independent read on \
             the server's vintage.) This run uses the legacy blind punch, and a real \
             tunnel through this server would too."
        );
    }
    println!(
        "Traversal round    : generation {} (server retry re-candidating: {})",
        start.generation,
        if start.recandidate {
            "supported"
        } else {
            "unsupported (old server)"
        }
    );

    let token = holepunch::derive_token(secret, &start.nonce);
    let mut tcp_path = TestPath::Tcp { opener, acceptor };

    let retry = RetryRegather {
        id: tcp_secret_id,
        endpoint: &endpoint,
        stun_server,
        gather: gather.clone(),
        secret,
        base_summary: local.summary.clone(),
        options: start.options,
        recandidate: start.recandidate,
    };
    let udp = run_udp_path(
        socket,
        start.role,
        ordered_peer_candidates,
        &start.peer_candidates,
        &start.peer_summary,
        start.generation,
        server_brokered,
        token,
        start.tuning,
        start.options,
        &adaptive_plan,
        preferred_port,
        &mut control,
        &retry,
    )
    .await;

    let tcp = if start.options.udp_only {
        println!();
        println!("TCP relay fallback : skipped (--udp-only)");
        None
    } else {
        match run_path_suite(
            "TCP relay fallback",
            &mut tcp_path,
            start.role,
            start.options,
            None,
        )
        .await
        {
            Ok(metrics) => Some(metrics),
            Err(err) => {
                println!();
                println!("TCP relay fallback : FAILED ({err})");
                None
            }
        }
    };

    let host_end = capture_host_sample();
    let host_metrics = build_host_metrics(
        host_start.as_ref(),
        host_end.as_ref(),
        run_started.elapsed(),
    );
    let local_metrics = PeerMetrics {
        host: host_metrics,
        udp,
        tcp,
    };
    let peer_metrics = match timeout(
        Duration::from_secs(30),
        exchange_metrics(&mut tcp_path, start.role, &local_metrics),
    )
    .await
    {
        Ok(Ok(metrics)) => Some(metrics),
        Ok(Err(err)) => {
            println!();
            println!("Peer metrics       : unavailable ({err})");
            None
        }
        Err(_) => {
            println!();
            println!("Peer metrics       : unavailable (timed out)");
            None
        }
    };
    print_final_report(
        &local.summary,
        &start.peer_summary,
        &local_metrics,
        peer_metrics.as_ref(),
        start.options.udp_only,
    );
    Ok(())
}

async fn wait_for_start(control: &mut Delimited<mux::Stream>) -> Result<StartInfo> {
    loop {
        match control.recv().await? {
            Some(ServerMessage::TestUdpWaiting) => {
                println!();
                println!("Server pairing     : waiting for the peer with the same id...");
            }
            Some(ServerMessage::TestUdpStart {
                role,
                nonce,
                peer_candidates,
                peer_summary,
                adaptive_plan,
                options,
                tuning,
                recandidate,
                generation,
            }) => {
                return Ok(StartInfo {
                    role,
                    nonce,
                    peer_candidates,
                    peer_summary,
                    adaptive_plan,
                    options,
                    tuning,
                    recandidate,
                    generation,
                });
            }
            Some(ServerMessage::Error(message)) => bail!("server error: {message}"),
            Some(ServerMessage::Challenge(_)) => {
                bail!("server requires authentication, but no --secret was provided")
            }
            Some(ServerMessage::Heartbeat) | Some(ServerMessage::Ok) => continue,
            Some(other) => bail!("unexpected diagnostic response: {other:?}"),
            None => bail!("server closed the diagnostic control channel"),
        }
    }
}

struct StartInfo {
    role: UdpTestRole,
    nonce: [u8; UDP_NONCE_LEN],
    peer_candidates: Vec<SocketAddr>,
    peer_summary: UdpTestPeerSummary,
    adaptive_plan: Option<UdpAdaptivePlan>,
    options: UdpTestOptions,
    tuning: UdpDirectTuning,
    /// Server supports retry re-candidating (fresh round per retry).
    recandidate: bool,
    /// Traversal round number assigned by the server (0 = initial pairing).
    generation: u32,
}

/// Context needed to re-run discovery + candidate exchange for a retry round
/// (P1 fix: a retry binds a NEW socket, so the previous round's candidates are
/// dead by construction on any per-socket-mapping NAT).
#[cfg_attr(not(feature = "udp"), allow(dead_code))]
struct RetryRegather<'a> {
    id: &'a str,
    endpoint: &'a Endpoint,
    stun_server: Option<&'a str>,
    gather: holepunch::GatherOptions,
    secret: Option<&'a str>,
    base_summary: UdpTestPeerSummary,
    options: UdpTestOptions,
    /// Server supports the re-candidate round (from `TestUdpStart`).
    recandidate: bool,
}

/// A fresh retry round received from the server after both peers re-offered.
#[cfg(feature = "udp")]
struct FreshRound {
    generation: u32,
    nonce: [u8; UDP_NONCE_LEN],
    peer_candidates: Vec<SocketAddr>,
    peer_summary: UdpTestPeerSummary,
    adaptive_plan: UdpAdaptivePlan,
}

/// How long a retrying peer waits for the server to re-broker the next round.
/// Must exceed the OTHER peer's worst-case failed attempt + re-discovery
/// (its own STUN chain can take several seconds before it re-offers).
#[cfg(feature = "udp")]
const RETRY_ROUND_WAIT: Duration = Duration::from_secs(30);

/// Bind a fresh socket, re-run discovery, re-offer via `TestUdpJoin`, and wait
/// for the re-brokered round (fresh nonce + peer candidates + plan).
#[cfg(feature = "udp")]
async fn regather_and_rejoin(
    control: &mut Delimited<mux::Stream>,
    retry: &RetryRegather<'_>,
    preferred_port: u16,
) -> Result<(tokio::net::UdpSocket, FreshRound)> {
    let tsock = holepunch::UdpTraversalSocket::bind(preferred_port).await?;
    let stun_targets = holepunch::resolve_live_stun_targets(
        &retry.endpoint.host,
        retry.endpoint.port,
        retry.stun_server,
    )
    .await
    .unwrap_or_default();
    let discovery =
        holepunch::gather_candidates_traversal(&tsock, &stun_targets, &retry.gather).await;
    if discovery.candidates.is_empty() {
        bail!("no fresh UDP candidates for the retry round");
    }
    let socket = tsock
        .into_socket()
        .await
        .context("traversal socket handoff failed")?;
    let mut summary = retry.base_summary.clone();
    summary.candidate_kinds = discovery.candidate_kinds.clone();
    summary.candidate_count = discovery.candidates.len();
    summary.selected_stun = discovery
        .selected_stun
        .as_ref()
        .map(|s| s.requested.clone());
    println!(
        "UDP direct path    : re-offering {} fresh candidates (discovery {}ms)",
        discovery.candidates.len(),
        discovery.discovery_ms
    );
    control
        .send(ClientMessage::TestUdpJoin {
            id: retry.id.to_string(),
            candidates: discovery.candidates,
            summary,
            options: retry.options,
        })
        .await?;
    let fresh = timeout(RETRY_ROUND_WAIT, async {
        loop {
            match control.recv().await? {
                Some(ServerMessage::TestUdpStart {
                    nonce,
                    peer_candidates,
                    peer_summary,
                    adaptive_plan,
                    generation,
                    ..
                }) => {
                    return Ok::<_, anyhow::Error>(FreshRound {
                        generation,
                        nonce,
                        peer_candidates,
                        peer_summary,
                        adaptive_plan: adaptive_plan
                            .context("retry round carried no adaptive plan")?,
                    });
                }
                Some(ServerMessage::Heartbeat) | Some(ServerMessage::Ok) => continue,
                Some(ServerMessage::Error(err)) => bail!("server error: {err}"),
                Some(_) => continue,
                None => bail!("server closed during retry round"),
            }
        }
    })
    .await
    .context(
        "timed out waiting for the peer's retry round (peer may have succeeded or given up)",
    )??;
    Ok((socket, fresh))
}

#[cfg(feature = "udp")]
#[allow(clippy::too_many_arguments)]
async fn run_udp_path(
    socket: tokio::net::UdpSocket,
    role: UdpTestRole,
    peer_candidates: Vec<SocketAddr>,
    // The candidates in the order the PEER offered them, which is the order
    // `peer_summary.candidate_kinds` labels. `peer_candidates` above is the
    // plan-ORDERED list, and zipping that one against the kinds would attach
    // every label to the wrong address.
    peer_candidates_as_offered: &[SocketAddr],
    peer_summary: &UdpTestPeerSummary,
    generation: u32,
    // Whether `adaptive_plan` came from the SERVER. Only a server-brokered
    // plan may carry a sprayed-escape role (see `check_config_for`).
    server_brokered: bool,
    token: [u8; holepunch::TOKEN_LEN],
    tuning: UdpDirectTuning,
    options: UdpTestOptions,
    adaptive_plan: &UdpAdaptivePlan,
    preferred_port: u16,
    control: &mut Delimited<mux::Stream>,
    retry: &RetryRegather<'_>,
) -> Option<PathMetrics> {
    println!();
    if adaptive_plan.mode == UdpAdaptiveMode::RelayOnly || peer_candidates.is_empty() {
        println!("UDP direct path    : skipped (adaptive plan prefers relay)");
        return None;
    }
    println!("UDP direct path    : trying QUIC hole punching");
    let attempts = adaptive_plan.retry_budget.max(1);
    // Per-attempt state; every retry replaces ALL of it with a fresh round.
    let mut socket = Some(socket);
    let mut token = token;
    let mut peers = peer_candidates;
    let mut read_timeout_ms = adaptive_plan.read_timeout_ms;
    // Everything the authenticated round needs is per-ROUND, not per-run: a
    // retry re-offers, so the server brokers a fresh generation with fresh
    // candidates and a fresh plan, and a round configured from the previous
    // one's metadata would be rejected by the peer for the generation alone.
    let mut typed = typed_peer_candidates(peer_candidates_as_offered, peer_summary);
    let mut generation = generation;
    let mut plan = adaptive_plan.clone();
    let mut summary_checks = peer_summary.checks;
    let mut brokered = server_brokered;
    for attempt in 0..attempts {
        if attempt > 0 {
            if !retry.recandidate {
                println!(
                    "UDP direct path    : retries skipped — this server predates retry \
                     re-candidating (candidates from a dead socket would only produce \
                     false negatives). Upgrade the server to re-test retries."
                );
                break;
            }
            if adaptive_plan.send_delay_ms > 0 {
                println!(
                    "UDP direct path    : retry {}/{} after {}ms",
                    attempt + 1,
                    attempts,
                    adaptive_plan.send_delay_ms
                );
                tokio::time::sleep(Duration::from_millis(adaptive_plan.send_delay_ms)).await;
            } else {
                println!("UDP direct path    : retry {}/{}", attempt + 1, attempts);
            }
        }

        let attempt_socket = match socket.take() {
            Some(socket) => socket,
            // Retry: full re-round — fresh socket, fresh discovery, fresh
            // candidate exchange, fresh nonce/token and plan (P1 fix).
            None => match regather_and_rejoin(control, retry, preferred_port).await {
                Ok((socket, fresh)) => {
                    token = holepunch::derive_token(retry.secret, &fresh.nonce);
                    peers = order_peer_candidates(
                        &fresh.peer_candidates,
                        &fresh.peer_summary,
                        &fresh.adaptive_plan,
                    );
                    read_timeout_ms = fresh.adaptive_plan.read_timeout_ms;
                    typed = typed_peer_candidates(&fresh.peer_candidates, &fresh.peer_summary);
                    generation = fresh.generation;
                    summary_checks = fresh.peer_summary.checks;
                    plan = fresh.adaptive_plan.clone();
                    // A retry round only exists because the SERVER re-brokered
                    // it (`regather_and_rejoin` fails without a plan), so from
                    // here on the plan is always the broker's.
                    brokered = true;
                    println!(
                        "UDP direct path    : retry round generation {} ({} fresh peer candidates)",
                        fresh.generation,
                        peers.len()
                    );
                    socket
                }
                Err(err) => {
                    println!("UDP direct path    : retry round failed ({err})");
                    continue;
                }
            },
        };

        let mut round_summary = peer_summary.clone();
        round_summary.checks = summary_checks;
        let check = check_config_for(
            role,
            generation,
            &token,
            &peers,
            &typed,
            &round_summary,
            &plan,
            brokered,
        );
        if check.is_none() {
            // Same two causes as the "Candidate order" line above: say both.
            println!(
                "UDP direct path    : the authenticated check round is not in use — the \
                 capability did not arrive from the peer, which means the peer predates \
                 it OR the server between them dropped it; using the legacy blind punch \
                 (this is NOT what a current tunnel on a current server does)"
            );
        }
        let conn = match establish_direct(
            attempt_socket,
            role,
            peers.clone(),
            token,
            tuning,
            read_timeout_ms,
            check.as_ref(),
        )
        .await
        {
            Ok(conn) => conn,
            Err(err) => {
                if attempt + 1 < attempts {
                    println!("UDP direct path    : failed ({err}); retrying");
                    continue;
                }
                println!("UDP direct path    : FAILED ({err})");
                println!("                    TCP relay fallback will still be tested.");
                return None;
            }
        };

        let mut path = TestPath::Direct(conn);
        return match run_path_suite("UDP direct path", &mut path, role, options, Some(tuning)).await
        {
            Ok(metrics) => Some(metrics),
            Err(err) => {
                println!("UDP direct tests   : FAILED ({err})");
                None
            }
        };
    }
    None
}

#[cfg(not(feature = "udp"))]
#[allow(clippy::too_many_arguments)]
async fn run_udp_path(
    _socket: tokio::net::UdpSocket,
    _role: UdpTestRole,
    _peer_candidates: Vec<SocketAddr>,
    _peer_candidates_as_offered: &[SocketAddr],
    _peer_summary: &UdpTestPeerSummary,
    _generation: u32,
    _server_brokered: bool,
    _token: [u8; holepunch::TOKEN_LEN],
    _tuning: UdpDirectTuning,
    _options: UdpTestOptions,
    _adaptive_plan: &UdpAdaptivePlan,
    _preferred_port: u16,
    _control: &mut Delimited<mux::Stream>,
    _retry: &RetryRegather<'_>,
) -> Option<PathMetrics> {
    println!();
    println!("UDP direct path    : skipped (binary built without the `udp` feature)");
    None
}

/// Zip a peer's candidate addresses with the kinds it reported for them.
///
/// A length mismatch yields an EMPTY list, which is exactly what
/// [`holepunch::plan_check_groups`] reads as "legacy peer, one flat group". A
/// kind list that does not line up with the addresses would mislabel every
/// candidate, and a confidently mislabelled plan is worse than no plan: it
/// would order the round by fiction and then report the resulting failure as a
/// property of the network.
#[cfg(feature = "udp")]
fn typed_peer_candidates(
    addrs: &[SocketAddr],
    summary: &UdpTestPeerSummary,
) -> Vec<crate::shared::UdpTypedCandidate> {
    if addrs.is_empty() || addrs.len() != summary.candidate_kinds.len() {
        return Vec::new();
    }
    addrs
        .iter()
        .zip(summary.candidate_kinds.iter())
        .map(|(addr, kind)| crate::shared::UdpTypedCandidate {
            addr: *addr,
            kind: *kind,
            priority: 0,
        })
        .collect()
}

/// Configuration for the authenticated check round, or `None` when this pair
/// must stay on the legacy blind punch.
///
/// WHY THIS EXISTS AT ALL (V-2). `bore test-udp` is the tool an operator
/// reaches for when the real tunnel will not go direct, so a diagnostic that
/// traverses differently from the tunnel answers a question nobody asked. Until
/// this function, it did: the real secret and VPN 1:1 paths gate on
/// `UdpPunchV2`'s check generation and run the authenticated round, while the
/// diagnostic went straight to `DirectListener::new`/`connect_direct` — the
/// blind punch, with no check round, no plan ordering, no peer-reflexive
/// learning and no sprayed escape. On the cells where the round is what makes
/// the pair work, the diagnostic would report RELAY for a pair the product
/// connects directly; on the cells where the blind punch happens to work it
/// would report DIRECT without exercising any of the machinery the tunnel
/// actually uses. Both directions of that error are bad, and the second is
/// worse, because it is silent.
///
/// The gate is the PEER's `checks` capability, never this build's own: a round
/// is only useful if the other end answers it, and an unanswered round is
/// indistinguishable from a network that ate the frames — the exact false
/// negative this tool exists not to produce.
// Eight inputs, and they are eight because the round's configuration is
// assembled from four independent sources: this side's role, the wire
// generation, the token, and the peer's own summary and plan. Bundling them
// into a struct would only move the same list one line up.
#[allow(clippy::too_many_arguments)]
#[cfg(feature = "udp")]
fn check_config_for(
    role: UdpTestRole,
    generation: u32,
    token: &[u8; holepunch::TOKEN_LEN],
    ordered_peers: &[SocketAddr],
    typed: &[crate::shared::UdpTypedCandidate],
    peer_summary: &UdpTestPeerSummary,
    plan: &UdpAdaptivePlan,
    server_brokered: bool,
) -> Option<holepunch::CheckConfig> {
    if !peer_summary.checks {
        return None;
    }
    Some(holepunch::CheckConfig {
        key: holepunch::derive_check_key(token),
        generation,
        role: match role {
            UdpTestRole::Listener => holepunch::CheckRole::Listener,
            UdpTestRole::Dialer => holepunch::CheckRole::Dialer,
        },
        window: holepunch::plan_check_window(plan),
        plan: (!typed.is_empty()).then(|| holepunch::CheckPlan {
            groups: holepunch::plan_check_groups(
                typed,
                ordered_peers,
                Some(plan.candidate_order.as_slice()),
            ),
            retry_budget: plan.retry_budget,
            initial_delay: Duration::from_millis(plan.send_delay_ms),
        }),
        // The sprayed escape's two halves must be COMPLEMENTARY, and the only
        // party that can make them so is the one holding both NAT profiles:
        // the broker. When the server sent no plan each side computes
        // `plan_for_pair` from its own point of view, and two independently
        // computed roles are not guaranteed to be opposite — two "easy" sides
        // spray at each other and neither opens a filter. A locally derived
        // plan therefore carries NO spray role, which is the legacy round.
        spray: server_brokered
            .then(|| holepunch::spray::role_from_wire(plan.spray_role.as_deref()))
            .flatten(),
    })
}

#[cfg(feature = "udp")]
#[allow(clippy::too_many_arguments)]
async fn establish_direct(
    socket: tokio::net::UdpSocket,
    role: UdpTestRole,
    peer_candidates: Vec<SocketAddr>,
    token: [u8; holepunch::TOKEN_LEN],
    tuning: UdpDirectTuning,
    read_timeout_ms: u64,
    check: Option<&holepunch::CheckConfig>,
) -> Result<holepunch::DirectConn> {
    match (role, check) {
        // The authenticated round, the same orchestration the secret and VPN
        // 1:1 paths run — same entry points, not a reimplementation of them.
        (UdpTestRole::Listener, Some(cfg)) => {
            let (listener, outcome) =
                holepunch::listener_checks_then_quic(socket, &peer_candidates, cfg, tuning)
                    .await
                    .context("diagnostic listener check round")?;
            report_check_round(&outcome);
            Ok(timeout(
                Duration::from_millis(read_timeout_ms.max(1)),
                listener.accept(token),
            )
            .await
            .context("timed out waiting for direct QUIC peer")??)
        }
        (UdpTestRole::Dialer, Some(cfg)) => {
            // `cache_key` is None ON PURPOSE. The winning-pair cache makes the
            // SECOND connection between a pair fast by recalling the address
            // that worked; a diagnostic that used it would report the speed and
            // the success of a pair it did not actually have to find, which is
            // the one number an operator running this tool must not be given.
            // Every `bore test-udp` run measures a cold pair.
            let (conn, outcome) = holepunch::dialer_checks_then_quic(
                socket,
                peer_candidates,
                cfg,
                token,
                tuning,
                None,
                // No user data crosses a diagnostic connection: nothing to pin.
                None,
            )
            .await
            .context("diagnostic dialer check round")?;
            report_check_round(&outcome);
            Ok(conn)
        }
        // Legacy peer (or a peer that cannot answer a round): byte-identical
        // to the path this tool has always taken.
        (UdpTestRole::Listener, None) => {
            let listener = holepunch::DirectListener::new(socket, peer_candidates, tuning)
                .await
                .context("start diagnostic QUIC listener")?;
            Ok(timeout(
                Duration::from_millis(read_timeout_ms.max(1)),
                listener.accept(token),
            )
            .await
            .context("timed out waiting for direct QUIC peer")??)
        }
        (UdpTestRole::Dialer, None) => {
            holepunch::connect_direct(socket, peer_candidates, token, tuning, None).await
        }
    }
}

/// Print what the round actually did. A dry round that still reaches direct
/// through the fallback is a materially different result from a round that
/// nominated a pair, and only this line separates them.
#[cfg(feature = "udp")]
fn report_check_round(outcome: &holepunch::CheckOutcome) {
    match outcome.nominated {
        Some(addr) => println!(
            "UDP direct path    : authenticated check round nominated {addr} in {} ms{}",
            outcome.checks_ms,
            if outcome.learned_prflx {
                " (peer-reflexive address learned)"
            } else {
                ""
            }
        ),
        None => println!(
            "UDP direct path    : authenticated check round came back DRY after {} ms \
             (falling through to dialing every candidate)",
            outcome.checks_ms
        ),
    }
}

async fn run_path_suite(
    label: &str,
    path: &mut TestPath,
    role: UdpTestRole,
    options: UdpTestOptions,
    tuning: Option<UdpDirectTuning>,
) -> Result<PathMetrics> {
    println!();
    println!("{label} : running bidirectional latency");
    let mut metrics = PathMetrics::default();
    match role {
        UdpTestRole::Dialer => {
            metrics.latency_send = Some(
                run_latency_sender(path)
                    .await
                    .context("send latency probe")?,
            );
            run_latency_receiver(path)
                .await
                .context("receive latency probe")?;
        }
        UdpTestRole::Listener => {
            run_latency_receiver(path)
                .await
                .context("receive latency probe")?;
            metrics.latency_send = Some(
                run_latency_sender(path)
                    .await
                    .context("send latency probe")?,
            );
        }
    }

    if options.bandwidth {
        println!(
            "{label} : running bidirectional bandwidth ({})",
            format_bytes(options.transfer_quota)
        );
        match role {
            UdpTestRole::Dialer => {
                metrics.bandwidth_send = Some(
                    run_bandwidth_sender(path, options.transfer_quota)
                        .await
                        .context("send bandwidth probe")?,
                );
                metrics.bandwidth_recv = Some(
                    run_bandwidth_receiver(path)
                        .await
                        .context("receive bandwidth probe")?,
                );
            }
            UdpTestRole::Listener => {
                metrics.bandwidth_recv = Some(
                    run_bandwidth_receiver(path)
                        .await
                        .context("receive bandwidth probe")?,
                );
                metrics.bandwidth_send = Some(
                    run_bandwidth_sender(path, options.transfer_quota)
                        .await
                        .context("send bandwidth probe")?,
                );
            }
        }
    }

    metrics.tuning = tuning;
    metrics.transport = path.transport_snapshot();

    print_path_metrics(label, &metrics);
    Ok(metrics)
}

async fn run_latency_sender(path: &mut TestPath) -> Result<LatencyMetrics> {
    let mut stream = path.open_stream().await?;
    stream.write_all(&[OP_LATENCY]).await?;
    stream.write_all(&LATENCY_SAMPLES.to_be_bytes()).await?;
    stream.flush().await?;
    let mut samples = Vec::with_capacity(LATENCY_SAMPLES as usize);
    for seq in 0..LATENCY_SAMPLES {
        let payload = u64::from(seq).to_be_bytes();
        let started = Instant::now();
        stream.write_all(&payload).await?;
        stream.flush().await?;
        let mut echoed = [0u8; 8];
        stream.read_exact(&mut echoed).await?;
        if echoed != payload {
            bail!("latency echo mismatch");
        }
        samples.push(started.elapsed());
    }
    let _ = stream.shutdown().await;
    Ok(LatencyMetrics::from_samples(&samples))
}

async fn run_latency_receiver(path: &mut TestPath) -> Result<()> {
    let mut stream = path.accept_stream().await?;
    let op = read_u8(&mut stream).await?;
    if op != OP_LATENCY {
        bail!("expected latency stream, got op {op}");
    }
    let count = read_u16(&mut stream).await?;
    for _ in 0..count {
        let mut payload = [0u8; 8];
        stream.read_exact(&mut payload).await?;
        stream.write_all(&payload).await?;
        stream.flush().await?;
    }
    let _ = stream.shutdown().await;
    Ok(())
}

async fn run_bandwidth_sender(path: &mut TestPath, quota: u64) -> Result<BandwidthMetrics> {
    let mut stream = path.open_stream().await?;
    stream.write_all(&[OP_BANDWIDTH]).await?;
    stream.write_all(&quota.to_be_bytes()).await?;
    stream.flush().await?;
    let buf = pattern_buffer();
    let mut remaining = quota;
    let started = Instant::now();
    while remaining > 0 {
        let n = remaining.min(buf.len() as u64) as usize;
        stream.write_all(&buf[..n]).await?;
        remaining -= n as u64;
    }
    stream.flush().await?;
    let elapsed = started.elapsed();
    let ack_observed = match timeout(Duration::from_secs(10), read_u8(&mut stream)).await {
        Ok(Ok(1)) => true,
        Ok(Ok(_)) => false,
        Ok(Err(err)) => {
            trace!(%err, "bandwidth ack not observed before stream closed");
            false
        }
        Err(_) => false,
    };
    let _ = stream.shutdown().await;
    Ok(BandwidthMetrics::new(quota, elapsed, ack_observed))
}

async fn run_bandwidth_receiver(path: &mut TestPath) -> Result<BandwidthMetrics> {
    let mut stream = path.accept_stream().await?;
    let op = read_u8(&mut stream).await?;
    if op != OP_BANDWIDTH {
        bail!("expected bandwidth stream, got op {op}");
    }
    let quota = read_u64(&mut stream).await?;
    let mut buf = vec![0u8; DEFAULT_CHUNK];
    let mut remaining = quota;
    let started = Instant::now();
    while remaining > 0 {
        let n = remaining.min(buf.len() as u64) as usize;
        stream.read_exact(&mut buf[..n]).await?;
        remaining -= n as u64;
    }
    let elapsed = started.elapsed();
    stream.write_all(&[1]).await?;
    let _ = stream.flush().await;
    let _ = stream.shutdown().await;
    Ok(BandwidthMetrics::new(quota, elapsed, true))
}

async fn exchange_metrics(
    path: &mut TestPath,
    role: UdpTestRole,
    local: &PeerMetrics,
) -> Result<PeerMetrics> {
    match role {
        UdpTestRole::Dialer => {
            send_metrics(path, local).await?;
            recv_metrics(path).await
        }
        UdpTestRole::Listener => {
            let peer = recv_metrics(path).await?;
            send_metrics(path, local).await?;
            Ok(peer)
        }
    }
}

async fn send_metrics(path: &mut TestPath, local: &PeerMetrics) -> Result<()> {
    let mut stream = path.open_stream().await?;
    let json = serde_json::to_vec(local)?;
    if json.len() > METRICS_MAX_JSON {
        bail!("metrics payload too large");
    }
    stream.write_all(&[OP_METRICS]).await?;
    stream.write_all(&(json.len() as u32).to_be_bytes()).await?;
    stream.write_all(&json).await?;
    stream.flush().await?;
    let _ = stream.shutdown().await;
    // The peer closes its half once it has read them. Without waiting for that,
    // the one that speaks last ends its program with them still on their way.
    let _ = timeout(METRICS_READ_WITHIN, read_u8(&mut stream)).await;
    Ok(())
}

async fn recv_metrics(path: &mut TestPath) -> Result<PeerMetrics> {
    let mut stream = path.accept_stream().await?;
    let op = read_u8(&mut stream).await?;
    if op != OP_METRICS {
        bail!("expected metrics stream, got op {op}");
    }
    let len = read_u32(&mut stream).await? as usize;
    if len > METRICS_MAX_JSON {
        bail!("metrics payload too large");
    }
    let mut json = vec![0u8; len];
    stream.read_exact(&mut json).await?;
    let metrics = serde_json::from_slice(&json)?;
    let _ = stream.shutdown().await;
    Ok(metrics)
}

enum TestPath {
    Tcp {
        opener: mux::Opener,
        acceptor: mux::Acceptor,
    },
    #[cfg(feature = "udp")]
    Direct(holepunch::DirectConn),
}

impl TestPath {
    async fn open_stream(&mut self) -> Result<TestStream> {
        match self {
            TestPath::Tcp { opener, .. } => Ok(TestStream::Mux(
                opener
                    .open()
                    .await
                    .context("open diagnostic TCP relay stream")?,
            )),
            #[cfg(feature = "udp")]
            TestPath::Direct(conn) => Ok(TestStream::Quic(conn.open_stream().await?)),
        }
    }

    async fn accept_stream(&mut self) -> Result<TestStream> {
        match self {
            TestPath::Tcp { acceptor, .. } => {
                let mut stream = acceptor
                    .accept()
                    .await
                    .context("diagnostic TCP relay closed")?;
                let mut marker = [0u8; 1];
                stream.read_exact(&mut marker).await?;
                if marker[0] != mux::STREAM_READY {
                    bail!("invalid diagnostic relay marker");
                }
                Ok(TestStream::Mux(stream))
            }
            #[cfg(feature = "udp")]
            TestPath::Direct(conn) => Ok(TestStream::Quic(conn.accept_stream().await?)),
        }
    }

    fn transport_snapshot(&self) -> Option<DirectTransportMetrics> {
        match self {
            TestPath::Tcp { .. } => None,
            #[cfg(feature = "udp")]
            TestPath::Direct(conn) => Some(DirectTransportMetrics::from_direct(conn)),
        }
    }
}

enum TestStream {
    Mux(mux::Stream),
    #[cfg(feature = "udp")]
    Quic(holepunch::QuicTransport),
}

impl AsyncRead for TestStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            TestStream::Mux(stream) => Pin::new(stream).poll_read(cx, buf),
            #[cfg(feature = "udp")]
            TestStream::Quic(stream) => Pin::new(stream).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for TestStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        match self.get_mut() {
            TestStream::Mux(stream) => Pin::new(stream).poll_write(cx, buf),
            #[cfg(feature = "udp")]
            TestStream::Quic(stream) => Pin::new(stream).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            TestStream::Mux(stream) => Pin::new(stream).poll_flush(cx),
            #[cfg(feature = "udp")]
            TestStream::Quic(stream) => Pin::new(stream).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            TestStream::Mux(stream) => Pin::new(stream).poll_shutdown(cx),
            #[cfg(feature = "udp")]
            TestStream::Quic(stream) => Pin::new(stream).poll_shutdown(cx),
        }
    }
}

#[derive(Debug, Clone)]
struct LocalNatReport {
    summary: UdpTestPeerSummary,
    probes: Vec<ProbeLine>,
    class: NatClass,
}

#[derive(Debug, Clone)]
struct ProbeLine {
    server: String,
    ok: bool,
    reflexive: Option<SocketAddr>,
    error: Option<String>,
}

async fn inspect_local_nat(
    socket: &tokio::net::UdpSocket,
    bore_target: Option<(&str, u16)>,
    stun_override: Option<&str>,
) -> LocalNatReport {
    let local_udp = socket
        .local_addr()
        .map(|addr| addr.to_string())
        .unwrap_or_else(|_| "0.0.0.0:0".to_string());
    let local_port = socket.local_addr().map(|addr| addr.port()).unwrap_or(0);
    let primary = holepunch::primary_local_ip();
    let mut probes = Vec::new();
    let mut observations = Vec::new();

    for server in holepunch::PUBLIC_STUN {
        let line = probe_stun(socket, server).await;
        if let Some(reflexive) = line.reflexive {
            observations.push(StunObservation {
                server: (*server).to_string(),
                reflexive,
            });
        }
        probes.push(line);
    }
    if let Some(server) = stun_override {
        probes.push(probe_stun(socket, server).await);
    }

    let mut bore_stun = None;
    if let Some((host, port)) = bore_target {
        match holepunch::resolve_stun(host, port, None).await {
            Ok(addr) => match holepunch::discover_reflexive(socket, addr).await {
                Ok(refl) => {
                    bore_stun = Some(true);
                    probes.push(ProbeLine {
                        server: format!("bore server {addr}"),
                        ok: true,
                        reflexive: Some(refl),
                        error: None,
                    });
                }
                Err(err) => {
                    bore_stun = Some(false);
                    probes.push(ProbeLine {
                        server: format!("bore server {addr}"),
                        ok: false,
                        reflexive: None,
                        error: Some(err.to_string()),
                    });
                }
            },
            Err(err) => {
                bore_stun = Some(false);
                probes.push(ProbeLine {
                    server: "bore server resolve".to_string(),
                    ok: false,
                    reflexive: None,
                    error: Some(err.to_string()),
                });
            }
        }
    }

    // FILTERING (plan Fase 6). This is the axis §13 used to list as a known
    // gap, and it is not a cosmetic one: a real-kernel matrix
    // (`scripts/udp_nat_netns_test.sh`) shows `eim:adf` and `eim:apdf`
    // differing ONLY here, and only the first reaching a symmetric peer. The
    // MAPPING this function already reports cannot distinguish them.
    //
    // The bore server is tried FIRST and, in practice, alone: RFC 5780
    // behaviour discovery needs the server to answer from a second port, which
    // the public STUN servers on the default chain no longer do (the ones that
    // did have been shut down for years). A server that cannot answer yields
    // `Unsupported` -> `None`, which is reported as "unknown" and never as a
    // restrictive filter.
    let mut filtering = holepunch::FilterProbe::Unsupported;
    let mut filter_targets: Vec<SocketAddr> = Vec::new();
    if let Some((host, port)) = bore_target {
        if let Ok(addr) = holepunch::resolve_stun(host, port, None).await {
            filter_targets.push(addr);
        }
    }
    for probe in probes.iter().filter(|p| p.ok) {
        if let Ok(addr) = probe.server.parse::<SocketAddr>() {
            if !filter_targets.contains(&addr) {
                filter_targets.push(addr);
            }
        }
    }
    for target in &filter_targets {
        let outcome = holepunch::probe_filtering(socket, *target).await;
        if outcome != holepunch::FilterProbe::Unsupported {
            filtering = outcome;
            break;
        }
    }

    let local_ips: Vec<IpAddr> = primary.into_iter().collect();
    let class = holepunch::classify_nat(&local_ips, &observations);
    let reflexive: Vec<String> = observations
        .iter()
        .map(|obs| obs.reflexive.to_string())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let port_preserved = observations
        .first()
        .map(|obs| obs.reflexive.port() == local_port);
    let summary = UdpTestPeerSummary {
        nat_class: nat_class_label(&class).to_string(),
        local_udp,
        primary_local_ip: local_ips.first().map(ToString::to_string),
        reflexive,
        candidate_kinds: Vec::new(),
        selected_stun: probes
            .iter()
            .find(|probe| probe.ok)
            .map(|probe| probe.server.clone()),
        bore_stun,
        candidate_count: 0,
        port_preserved,
        filtering: Some(filtering.as_str().to_string()),
        // Asserted from the feature gate, not from the version: a binary built
        // without `udp` has no check round to run, and telling the peer
        // otherwise would strand it waiting for frames that can never arrive.
        checks: cfg!(feature = "udp"),
    };

    LocalNatReport {
        summary,
        probes,
        class,
    }
}

async fn probe_stun(socket: &tokio::net::UdpSocket, server: &str) -> ProbeLine {
    let result = async {
        let addr = tokio::net::lookup_host(server)
            .await
            .with_context(|| format!("resolve {server}"))?
            .find(SocketAddr::is_ipv4)
            .with_context(|| format!("no IPv4 addresses for {server}"))?;
        holepunch::discover_reflexive(socket, addr).await
    }
    .await;
    match result {
        Ok(reflexive) => ProbeLine {
            server: server.to_string(),
            ok: true,
            reflexive: Some(reflexive),
            error: None,
        },
        Err(err) => ProbeLine {
            server: server.to_string(),
            ok: false,
            reflexive: None,
            error: Some(err.to_string()),
        },
    }
}

fn new_nonce() -> [u8; UDP_NONCE_LEN] {
    use ring::rand::{SecureRandom, SystemRandom};
    let mut nonce = [0u8; UDP_NONCE_LEN];
    SystemRandom::new()
        .fill(&mut nonce)
        .expect("system CSPRNG must not fail");
    nonce
}

fn merge_options(a: UdpTestOptions, b: UdpTestOptions) -> UdpTestOptions {
    let transfer_quota = if a.transfer_quota == 0 {
        b.transfer_quota
    } else if b.transfer_quota == 0 {
        a.transfer_quota
    } else {
        a.transfer_quota.min(b.transfer_quota)
    };
    UdpTestOptions {
        bandwidth: a.bandwidth || b.bandwidth,
        transfer_quota,
        udp_only: a.udp_only || b.udp_only,
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
struct PeerMetrics {
    host: HostMetrics,
    udp: Option<PathMetrics>,
    tcp: Option<PathMetrics>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
struct PathMetrics {
    latency_send: Option<LatencyMetrics>,
    bandwidth_send: Option<BandwidthMetrics>,
    bandwidth_recv: Option<BandwidthMetrics>,
    transport: Option<DirectTransportMetrics>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tuning: Option<UdpDirectTuning>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
struct HostMetrics {
    duration_secs: f64,
    process_cpu_seconds: Option<f64>,
    process_cpu_pct: Option<f64>,
    process_rss_bytes: Option<u64>,
    process_vsize_bytes: Option<u64>,
    process_threads: Option<u64>,
    process_minor_faults: Option<u64>,
    process_major_faults: Option<u64>,
    system_cpu_busy_pct: Option<f64>,
    system_cpu_idle_pct: Option<f64>,
    system_load: Option<LoadAverageMetrics>,
    memory: Option<MemoryMetrics>,
    cpu_cores: Option<usize>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
struct LoadAverageMetrics {
    one: f32,
    five: f32,
    fifteen: f32,
    cur: u32,
    max: u32,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
struct MemoryMetrics {
    mem_total_bytes: u64,
    mem_free_bytes: u64,
    mem_available_bytes: Option<u64>,
    swap_total_bytes: u64,
    swap_free_bytes: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
struct DirectTransportMetrics {
    udp_tx: UdpStatsMetrics,
    udp_rx: UdpStatsMetrics,
    frame_tx: FrameStatsMetrics,
    frame_rx: FrameStatsMetrics,
    path: PathStatsMetrics,
    max_datagram_size_bytes: Option<u64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
struct UdpStatsMetrics {
    datagrams: u64,
    bytes: u64,
    ios: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
struct FrameStatsMetrics {
    acks: u64,
    ack_frequency: u64,
    crypto: u64,
    connection_close: u64,
    data_blocked: u64,
    datagram: u64,
    handshake_done: u64,
    immediate_ack: u64,
    max_data: u64,
    max_stream_data: u64,
    max_streams_bidi: u64,
    max_streams_uni: u64,
    new_connection_id: u64,
    new_token: u64,
    path_challenge: u64,
    path_response: u64,
    ping: u64,
    reset_stream: u64,
    retire_connection_id: u64,
    stream_data_blocked: u64,
    streams_blocked_bidi: u64,
    streams_blocked_uni: u64,
    stop_sending: u64,
    stream: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
struct PathStatsMetrics {
    rtt_ms: f64,
    cwnd_bytes: u64,
    congestion_events: u64,
    lost_packets: u64,
    lost_bytes: u64,
    sent_packets: u64,
    sent_plpmtud_probes: u64,
    lost_plpmtud_probes: u64,
    black_holes_detected: u64,
    current_mtu_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
struct LatencyMetrics {
    samples: u16,
    min_ms: f64,
    median_ms: f64,
    avg_ms: f64,
    stdev_ms: f64,
    max_ms: f64,
}

impl LatencyMetrics {
    fn from_samples(samples: &[Duration]) -> Self {
        let mut values: Vec<f64> = samples
            .iter()
            .map(|sample| sample.as_secs_f64() * 1000.0)
            .collect();
        values.sort_by(|a, b| a.total_cmp(b));
        let min = *values.first().unwrap_or(&0.0);
        let max = *values.last().unwrap_or(&0.0);
        let sum: f64 = values.iter().sum();
        let avg = sum / values.len().max(1) as f64;
        let median = match values.len() {
            0 => 0.0,
            len if len % 2 == 0 => {
                let upper = len / 2;
                (values[upper - 1] + values[upper]) / 2.0
            }
            len => values[len / 2],
        };
        let variance = if values.is_empty() {
            0.0
        } else {
            values
                .iter()
                .map(|value| {
                    let diff = *value - avg;
                    diff * diff
                })
                .sum::<f64>()
                / values.len() as f64
        };
        Self {
            samples: values.len() as u16,
            min_ms: min,
            median_ms: median,
            avg_ms: avg,
            stdev_ms: variance.sqrt(),
            max_ms: max,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
struct BandwidthMetrics {
    bytes: u64,
    seconds: f64,
    mbps: f64,
    ack_observed: bool,
}

impl BandwidthMetrics {
    fn new(bytes: u64, elapsed: Duration, ack_observed: bool) -> Self {
        let seconds = elapsed.as_secs_f64().max(0.000_001);
        let mbps = (bytes as f64 * 8.0) / seconds / 1_000_000.0;
        Self {
            bytes,
            seconds,
            mbps,
            ack_observed,
        }
    }
}

#[cfg(target_os = "linux")]
#[derive(Clone)]
struct HostSample {
    process: Option<ProcessSample>,
    kernel_stats: Option<KernelStats>,
    load: Option<LoadAverage>,
    memory: Option<Meminfo>,
    cpu_cores: Option<usize>,
}

#[cfg(not(target_os = "linux"))]
#[derive(Clone)]
struct HostSample;

#[cfg(target_os = "linux")]
#[derive(Clone)]
struct ProcessSample {
    cpu_ticks: u64,
    rss_bytes: u64,
    vsize_bytes: u64,
    threads: u64,
    minor_faults: u64,
    major_faults: u64,
}

#[cfg(target_os = "linux")]
fn capture_host_sample() -> Option<HostSample> {
    let process = Process::myself()
        .ok()
        .and_then(|process| process.stat().ok())
        .map(|stat| {
            let page_size = page_size();
            ProcessSample {
                cpu_ticks: stat.utime + stat.stime,
                rss_bytes: stat.rss.saturating_mul(page_size),
                vsize_bytes: stat.vsize,
                threads: stat.num_threads.max(0) as u64,
                minor_faults: stat.minflt,
                major_faults: stat.majflt,
            }
        });
    Some(HostSample {
        process,
        kernel_stats: KernelStats::current().ok(),
        load: LoadAverage::current().ok(),
        memory: Meminfo::current().ok(),
        cpu_cores: CpuInfo::current().ok().map(|info| info.num_cores()),
    })
}

#[cfg(not(target_os = "linux"))]
fn capture_host_sample() -> Option<HostSample> {
    None
}

#[cfg(target_os = "linux")]
fn build_host_metrics(
    start: Option<&HostSample>,
    end: Option<&HostSample>,
    elapsed: Duration,
) -> HostMetrics {
    let duration_secs = elapsed.as_secs_f64().max(0.000_001);
    let mut metrics = HostMetrics {
        duration_secs,
        ..HostMetrics::default()
    };

    let Some(end) = end else {
        return metrics;
    };

    if let Some(process) = &end.process {
        metrics.process_rss_bytes = Some(process.rss_bytes);
        metrics.process_vsize_bytes = Some(process.vsize_bytes);
        metrics.process_threads = Some(process.threads);
        metrics.process_minor_faults = Some(process.minor_faults);
        metrics.process_major_faults = Some(process.major_faults);
    }
    metrics.cpu_cores = end.cpu_cores.or(start.and_then(|sample| sample.cpu_cores));
    metrics.memory = end.memory.as_ref().map(|memory| MemoryMetrics {
        mem_total_bytes: memory.mem_total,
        mem_free_bytes: memory.mem_free,
        mem_available_bytes: memory.mem_available,
        swap_total_bytes: memory.swap_total,
        swap_free_bytes: memory.swap_free,
    });
    metrics.system_load = end.load.as_ref().map(|load| LoadAverageMetrics {
        one: load.one,
        five: load.five,
        fifteen: load.fifteen,
        cur: load.cur,
        max: load.max,
    });

    if let (Some(start), Some(end_process)) = (
        start.and_then(|sample| sample.process.as_ref()),
        end.process.as_ref(),
    ) {
        let ticks = ticks_per_second() as f64;
        let cpu_ticks = end_process.cpu_ticks.saturating_sub(start.cpu_ticks);
        let process_cpu_seconds = cpu_ticks as f64 / ticks;
        metrics.process_cpu_seconds = Some(process_cpu_seconds);
        metrics.process_cpu_pct = Some(process_cpu_seconds / duration_secs * 100.0);
    }

    if let (Some(start), Some(end_stats)) = (
        start.and_then(|sample| sample.kernel_stats.as_ref()),
        end.kernel_stats.as_ref(),
    ) {
        let start_cpu = &start.total;
        let end_cpu = &end_stats.total;
        let start_busy = cpu_busy_ticks(start_cpu);
        let end_busy = cpu_busy_ticks(end_cpu);
        let start_total = cpu_total_ticks(start_cpu);
        let end_total = cpu_total_ticks(end_cpu);
        let busy_delta = end_busy.saturating_sub(start_busy) as f64;
        let total_delta = end_total.saturating_sub(start_total) as f64;
        if total_delta > 0.0 {
            metrics.system_cpu_busy_pct = Some(busy_delta / total_delta * 100.0);
            metrics.system_cpu_idle_pct = Some(100.0 - metrics.system_cpu_busy_pct.unwrap_or(0.0));
        }
    }

    metrics
}

#[cfg(not(target_os = "linux"))]
fn build_host_metrics(
    _start: Option<&HostSample>,
    _end: Option<&HostSample>,
    elapsed: Duration,
) -> HostMetrics {
    HostMetrics {
        duration_secs: elapsed.as_secs_f64().max(0.000_001),
        ..HostMetrics::default()
    }
}

#[cfg(target_os = "linux")]
fn cpu_busy_ticks(cpu: &CpuTime) -> u64 {
    cpu.user
        + cpu.nice
        + cpu.system
        + cpu.irq.unwrap_or(0)
        + cpu.softirq.unwrap_or(0)
        + cpu.steal.unwrap_or(0)
        + cpu.guest.unwrap_or(0)
        + cpu.guest_nice.unwrap_or(0)
}

#[cfg(target_os = "linux")]
fn cpu_total_ticks(cpu: &CpuTime) -> u64 {
    cpu_busy_ticks(cpu) + cpu.idle + cpu.iowait.unwrap_or(0)
}

#[cfg(feature = "udp")]
impl DirectTransportMetrics {
    fn from_direct(conn: &crate::holepunch::DirectConn) -> Self {
        let stats = conn.stats();
        Self {
            udp_tx: UdpStatsMetrics::from(stats.udp_tx),
            udp_rx: UdpStatsMetrics::from(stats.udp_rx),
            frame_tx: FrameStatsMetrics::from(stats.frame_tx),
            frame_rx: FrameStatsMetrics::from(stats.frame_rx),
            path: PathStatsMetrics::from(stats.path),
            max_datagram_size_bytes: conn.max_datagram_size().map(|size| size as u64),
        }
    }
}

#[cfg(feature = "udp")]
impl From<quinn::UdpStats> for UdpStatsMetrics {
    fn from(stats: quinn::UdpStats) -> Self {
        Self {
            datagrams: stats.datagrams,
            bytes: stats.bytes,
            ios: stats.ios,
        }
    }
}

#[cfg(feature = "udp")]
impl From<quinn::PathStats> for PathStatsMetrics {
    fn from(stats: quinn::PathStats) -> Self {
        Self {
            rtt_ms: stats.rtt.as_secs_f64() * 1000.0,
            cwnd_bytes: stats.cwnd,
            congestion_events: stats.congestion_events,
            lost_packets: stats.lost_packets,
            lost_bytes: stats.lost_bytes,
            sent_packets: stats.sent_packets,
            sent_plpmtud_probes: stats.sent_plpmtud_probes,
            lost_plpmtud_probes: stats.lost_plpmtud_probes,
            black_holes_detected: stats.black_holes_detected,
            current_mtu_bytes: stats.current_mtu as u64,
        }
    }
}

#[cfg(feature = "udp")]
impl FrameStatsMetrics {
    fn from(stats: quinn::FrameStats) -> Self {
        Self {
            acks: stats.acks,
            ack_frequency: stats.ack_frequency,
            crypto: stats.crypto,
            connection_close: stats.connection_close,
            data_blocked: stats.data_blocked,
            datagram: stats.datagram,
            handshake_done: stats.handshake_done as u64,
            immediate_ack: stats.immediate_ack,
            max_data: stats.max_data,
            max_stream_data: stats.max_stream_data,
            max_streams_bidi: stats.max_streams_bidi,
            max_streams_uni: stats.max_streams_uni,
            new_connection_id: stats.new_connection_id,
            new_token: stats.new_token,
            path_challenge: stats.path_challenge,
            path_response: stats.path_response,
            ping: stats.ping,
            reset_stream: stats.reset_stream,
            retire_connection_id: stats.retire_connection_id,
            stream_data_blocked: stats.stream_data_blocked,
            streams_blocked_bidi: stats.streams_blocked_bidi,
            streams_blocked_uni: stats.streams_blocked_uni,
            stop_sending: stats.stop_sending,
            stream: stats.stream,
        }
    }
}

async fn read_u8(stream: &mut TestStream) -> Result<u8> {
    let mut buf = [0u8; 1];
    stream.read_exact(&mut buf).await?;
    Ok(buf[0])
}

async fn read_u16(stream: &mut TestStream) -> Result<u16> {
    let mut buf = [0u8; 2];
    stream.read_exact(&mut buf).await?;
    Ok(u16::from_be_bytes(buf))
}

async fn read_u32(stream: &mut TestStream) -> Result<u32> {
    let mut buf = [0u8; 4];
    stream.read_exact(&mut buf).await?;
    Ok(u32::from_be_bytes(buf))
}

async fn read_u64(stream: &mut TestStream) -> Result<u64> {
    let mut buf = [0u8; 8];
    stream.read_exact(&mut buf).await?;
    Ok(u64::from_be_bytes(buf))
}

fn pattern_buffer() -> Vec<u8> {
    (0..DEFAULT_CHUNK).map(|i| (i % 251) as u8).collect()
}

/// Render the measured FILTERING axis for a human.
///
/// The wording is chosen so the two useful states cannot be misread. "apdf"
/// alone means nothing to most operators; what they need to know is that this
/// side cannot be reached by a peer whose port they cannot predict — which is
/// exactly the cell the A×B matrix marks ✗. And "unknown" must never look
/// like a restriction: it means nobody could ask the question, usually
/// because the server has no alternate STUN socket.
fn filtering_label(filtering: Option<&str>) -> String {
    use holepunch::FilterProbe;
    match filtering {
        Some("apdf") => FilterProbe::AddressAndPortDependent.describe().to_string(),
        Some("adf-or-eif") => FilterProbe::AddressDependentOrOpen.describe().to_string(),
        // A label this build does not know: it came off the wire from a newer
        // peer, so show it verbatim rather than flattening it to "unknown",
        // which would claim the measurement was never taken.
        Some(other) if other != "unknown" => other.to_string(),
        _ => FilterProbe::Unsupported.describe().to_string(),
    }
}

fn nat_class_label(class: &NatClass) -> &'static str {
    match class {
        NatClass::Blocked => "blocked",
        NatClass::Open => "open/public",
        NatClass::Inconclusive => "inconclusive",
        NatClass::Cone => "cone",
        NatClass::Symmetric { sequential: true } => "symmetric-sequential",
        NatClass::Symmetric { sequential: false } => "symmetric-random",
    }
}

fn print_local_nat_report(report: &LocalNatReport, candidates: &[SocketAddr]) {
    println!();
    println!("Local NAT report");
    println!("----------------");
    println!("UDP socket        : {}", report.summary.local_udp);
    println!(
        "Primary local IP  : {}",
        report
            .summary
            .primary_local_ip
            .as_deref()
            .unwrap_or("<none>")
    );
    println!(
        "Selected STUN     : {}",
        report.summary.selected_stun.as_deref().unwrap_or("<none>")
    );
    println!(
        "Candidate roles   : {}",
        candidate_roles_label(&report.summary.candidate_kinds)
    );
    println!("NAT class         : {}", nat_class_label(&report.class));
    println!(
        "NAT filtering     : {}",
        filtering_label(report.summary.filtering.as_deref())
    );
    for probe in &report.probes {
        if probe.ok {
            println!(
                "  [ ok ] {:<28} -> {}",
                probe.server,
                probe.reflexive.expect("ok probe has reflexive address")
            );
        } else {
            println!(
                "  [FAIL] {:<28} -> {}",
                probe.server,
                probe.error.as_deref().unwrap_or("unknown error")
            );
        }
    }
    println!("Candidates        : {}", candidates.len());
    for candidate in candidates {
        println!("  - {candidate}");
    }
}

fn candidate_roles_label(kinds: &[UdpCandidateKind]) -> String {
    if kinds.is_empty() {
        return "<implicit>".to_string();
    }
    kinds
        .iter()
        .map(|kind| kind.as_str())
        .collect::<Vec<_>>()
        .join(", ")
}

fn adaptive_candidate_rank(kind: UdpCandidateKind, plan: &UdpAdaptivePlan) -> Option<usize> {
    let wire_kind = match kind {
        UdpCandidateKind::Reflexive => UdpAdaptiveCandidateKind::Reflexive,
        UdpCandidateKind::RouterMapped => UdpAdaptiveCandidateKind::RouterMapped,
        UdpCandidateKind::Predicted => UdpAdaptiveCandidateKind::Predicted,
        UdpCandidateKind::Local => UdpAdaptiveCandidateKind::Local,
    };
    plan.candidate_order
        .iter()
        .position(|candidate| *candidate == wire_kind)
}

fn order_peer_candidates(
    peer_candidates: &[SocketAddr],
    peer_summary: &UdpTestPeerSummary,
    plan: &UdpAdaptivePlan,
) -> Vec<SocketAddr> {
    if peer_candidates.len() != peer_summary.candidate_kinds.len() || peer_candidates.is_empty() {
        return peer_candidates.to_vec();
    }

    let fallback_rank = plan.candidate_order.len();
    let mut ordered: Vec<_> = peer_candidates
        .iter()
        .enumerate()
        .map(|(idx, addr)| {
            let rank = peer_summary
                .candidate_kinds
                .get(idx)
                .and_then(|kind| adaptive_candidate_rank(*kind, plan))
                .unwrap_or(fallback_rank);
            (rank, idx, *addr)
        })
        .collect();
    ordered.sort_by_key(|(rank, idx, _)| (*rank, *idx));
    ordered.into_iter().map(|(_, _, addr)| addr).collect()
}

fn bool_summary_label(value: Option<bool>) -> &'static str {
    match value {
        Some(true) => "yes",
        Some(false) => "no",
        None => "<unknown>",
    }
}

fn print_pairing_report(
    peer: &UdpTestPeerSummary,
    peer_candidates: &[SocketAddr],
    role: UdpTestRole,
    options: UdpTestOptions,
    adaptive_plan: &UdpAdaptivePlan,
) {
    println!();
    println!("Server pairing     : paired");
    println!("Local role         : {role:?}");
    println!("Peer NAT class     : {}", peer.nat_class);
    println!(
        "Peer NAT filtering : {}",
        filtering_label(peer.filtering.as_deref())
    );
    println!("Peer UDP socket    : {}", peer.local_udp);
    println!(
        "Peer candidate roles: {}",
        candidate_roles_label(&peer.candidate_kinds)
    );
    println!(
        "Peer selected STUN : {}",
        peer.selected_stun.as_deref().unwrap_or("<none>")
    );
    println!(
        "Peer candidates    : {} (summary {})",
        peer_candidates.len(),
        peer.candidate_count
    );
    println!(
        "Peer port preserved: {}",
        bool_summary_label(peer.port_preserved)
    );
    println!(
        "Peer bore STUN     : {}",
        bool_summary_label(peer.bore_stun)
    );
    println!("Adaptive plan      : {}", adaptive_plan.summary());
    // The WHY, on its own line, with the remedy when this build knows one.
    // The mode alone ("relay-first") tells an operator that something is
    // wrong and nothing about what to change, which is the gap Fase 6 closed
    // on the policy side and this line closes on the reporting side.
    if let Some(code) = adaptive_plan.reason_code.as_deref() {
        println!("Plan reason        : {code}");
        if let Some(remedy) = crate::adaptive_nat::plan_remedy(code) {
            println!("  -> {remedy}");
        }
    }
    println!(
        "Bandwidth test     : {}",
        if options.bandwidth {
            format!(
                "enabled, {} per direction/path",
                format_bytes(options.transfer_quota)
            )
        } else {
            "disabled".to_string()
        }
    );
}

fn print_path_metrics(label: &str, metrics: &PathMetrics) {
    if let Some(latency) = &metrics.latency_send {
        println!(
            "{label} : latency sent avg {:.2} ms (median {:.2}, stdev {:.2}, min {:.2}, max {:.2}, n={})",
            latency.avg_ms, latency.median_ms, latency.stdev_ms, latency.min_ms, latency.max_ms, latency.samples
        );
    }
    if let Some(bw) = &metrics.bandwidth_send {
        println!(
            "{label} : sent {} in {:.2}s ({:.2} Mbit/s{})",
            format_bytes(bw.bytes),
            bw.seconds,
            bw.mbps,
            if bw.ack_observed {
                ""
            } else {
                ", final ACK not observed"
            }
        );
    }
    if let Some(bw) = &metrics.bandwidth_recv {
        println!(
            "{label} : received {} in {:.2}s ({:.2} Mbit/s)",
            format_bytes(bw.bytes),
            bw.seconds,
            bw.mbps
        );
    }
    if let Some(transport) = &metrics.transport {
        print_transport_metrics(label, transport);
    }
    if let Some(tuning) = &metrics.tuning {
        print_tuning_metrics(label, tuning);
        print_tuning_advice(label, metrics);
    }
}

fn print_tuning_metrics(label: &str, tuning: &UdpDirectTuning) {
    let defaults = UdpDirectTuning::default();
    println!(
        "{label} tuning   : stream recv {} (default {}), conn recv {} (default {}), send {} (default {})",
        format_bytes(tuning.stream_receive_window as u64),
        format_bytes(defaults.stream_receive_window as u64),
        format_bytes(tuning.connection_receive_window as u64),
        format_bytes(defaults.connection_receive_window as u64),
        format_bytes(tuning.send_window),
        format_bytes(defaults.send_window),
    );
    println!(
        "{label} tuning   : sock recv {} (default {}), sock send {} (default {}), max streams {} (default {})",
        format_bytes(tuning.udp_socket_recv_buffer as u64),
        format_bytes(defaults.udp_socket_recv_buffer as u64),
        format_bytes(tuning.udp_socket_send_buffer as u64),
        format_bytes(defaults.udp_socket_send_buffer as u64),
        tuning.max_direct_streams,
        defaults.max_direct_streams,
    );
}

fn print_tuning_advice(label: &str, metrics: &PathMetrics) {
    let Some(current) = metrics.tuning.as_ref() else {
        return;
    };

    if let Some((send_mbps, recv_mbps, ratio, slower)) = bandwidth_balance(metrics) {
        if ratio >= 1.25 {
            println!(
                "{label} balance  : send {:.2} Mbit/s, recv {:.2} Mbit/s ({:.2}x skew, slower {})",
                send_mbps, recv_mbps, ratio, slower
            );
        }
    }

    let Some((preset, target, note)) = recommended_tuning(metrics) else {
        return;
    };

    println!("{label} preset   : {preset}");
    println!(
        "{label} target   : stream recv {}, conn recv {}, send {}, sock recv {}, sock send {}, max streams {}",
        tuning_target_entry(current.stream_receive_window as u64, target.stream_receive_window as u64),
        tuning_target_entry(
            current.connection_receive_window as u64,
            target.connection_receive_window as u64
        ),
        tuning_target_entry(current.send_window, target.send_window),
        tuning_target_entry(
            current.udp_socket_recv_buffer as u64,
            target.udp_socket_recv_buffer as u64
        ),
        tuning_target_entry(
            current.udp_socket_send_buffer as u64,
            target.udp_socket_send_buffer as u64
        ),
        tuning_target_count_entry(current.max_direct_streams, target.max_direct_streams),
    );
    println!("{label} note     : {note}");
}

fn tuning_target_entry(current: u64, target: u64) -> String {
    let direction = tuning_direction(current, target);
    if current == target {
        format!("{} (keep)", format_bytes(target))
    } else {
        format!(
            "{} {} from {}",
            format_bytes(target),
            direction,
            format_bytes(current)
        )
    }
}

fn tuning_target_count_entry(current: u32, target: u32) -> String {
    let direction = tuning_direction(current as u64, target as u64);
    if current == target {
        format!("{target} (keep)")
    } else {
        format!("{target} {direction} from {current}")
    }
}

fn tuning_direction(current: u64, target: u64) -> &'static str {
    match target.cmp(&current) {
        std::cmp::Ordering::Less => "↓",
        std::cmp::Ordering::Equal => "=",
        std::cmp::Ordering::Greater => "↑",
    }
}

fn print_final_report(
    local: &UdpTestPeerSummary,
    peer: &UdpTestPeerSummary,
    metrics: &PeerMetrics,
    peer_metrics: Option<&PeerMetrics>,
    udp_only: bool,
) {
    println!();
    println!("Final report");
    println!("============");
    println!(
        "Local NAT         : {} ({}, filtering {})",
        local.nat_class,
        local.local_udp,
        filtering_label(local.filtering.as_deref())
    );
    println!(
        "Peer NAT          : {} ({}, filtering {})",
        peer.nat_class,
        peer.local_udp,
        filtering_label(peer.filtering.as_deref())
    );
    println!(
        "UDP direct        : {}",
        if metrics.udp.is_some() {
            "working"
        } else {
            "not available"
        }
    );
    println!(
        "TCP fallback      : {}",
        tcp_fallback_status(metrics.tcp.as_ref(), udp_only)
    );
    print_host_metrics("Local host", &metrics.host);
    if let Some(peer_metrics) = peer_metrics {
        print_host_metrics("Peer host", &peer_metrics.host);
        println!(
            "Peer UDP direct   : {}",
            if peer_metrics.udp.is_some() {
                "working"
            } else {
                "not available"
            }
        );
        println!(
            "Peer TCP fallback : {}",
            tcp_fallback_status(peer_metrics.tcp.as_ref(), udp_only)
        );
    }
    if let Some(udp) = &metrics.udp {
        print_path_bottleneck_hints("UDP direct path", udp);
    }
    if let Some(tcp) = &metrics.tcp {
        print_path_bottleneck_hints("TCP relay fallback", tcp);
    }
    if metrics.udp.is_none() && metrics.tcp.is_some() {
        println!("Recommendation    : use the TCP relay fallback; direct UDP failed on this pair.");
    } else if metrics.udp.is_some() {
        println!(
            "Recommendation    : direct UDP is usable; TCP relay remains available as fallback."
        );
    }
}

fn print_host_metrics(label: &str, host: &HostMetrics) {
    println!("{label}          : sampled over {:.2}s", host.duration_secs);
    if let Some(cpu_seconds) = host.process_cpu_seconds {
        let pct = host.process_cpu_pct.unwrap_or(0.0);
        println!(
            "{label} CPU      : {:.2}s ({:.1}% of one core)",
            cpu_seconds, pct
        );
    }
    if let Some(rss) = host.process_rss_bytes {
        println!("{label} RSS      : {}", format_bytes(rss));
    }
    if let Some(vsize) = host.process_vsize_bytes {
        println!("{label} VSIZE    : {}", format_bytes(vsize));
    }
    if let Some(threads) = host.process_threads {
        println!("{label} threads  : {threads}");
    }
    if let Some(minor_faults) = host.process_minor_faults {
        println!("{label} faults   : minor {minor_faults}");
    }
    if let Some(major_faults) = host.process_major_faults {
        println!("{label} faults   : major {major_faults}");
    }
    if let Some(system_cpu_busy_pct) = host.system_cpu_busy_pct {
        println!(
            "{label} system   : busy {:.1}%, idle {:.1}%",
            system_cpu_busy_pct,
            host.system_cpu_idle_pct.unwrap_or(0.0)
        );
    }
    if let Some(load) = &host.system_load {
        println!(
            "{label} load     : {:.2} / {:.2} / {:.2} (cur {}, max {})",
            load.one, load.five, load.fifteen, load.cur, load.max
        );
    }
    if let Some(memory) = &host.memory {
        println!(
            "{label} memory   : avail {} / total {}, swap free {} / total {}",
            memory
                .mem_available_bytes
                .map(format_bytes)
                .unwrap_or_else(|| "<n/a>".to_string()),
            format_bytes(memory.mem_total_bytes),
            format_bytes(memory.swap_free_bytes),
            format_bytes(memory.swap_total_bytes)
        );
    }

    let hints = host_bottleneck_hints(host);
    if !hints.is_empty() {
        println!("{label} hint    : {}", hints.join(", "));
    }
}

fn print_path_bottleneck_hints(label: &str, metrics: &PathMetrics) {
    let hints = path_bottleneck_hints(metrics);
    if !hints.is_empty() {
        println!("{label} analysis : {}", hints.join(", "));
    }
}

fn tcp_fallback_status(tcp: Option<&PathMetrics>, udp_only: bool) -> &'static str {
    if udp_only && tcp.is_none() {
        "skipped (--udp-only)"
    } else if tcp.is_some() {
        "working"
    } else {
        "FAILED"
    }
}

#[cfg(test)]
fn tuning_recommendations(metrics: &PathMetrics) -> Vec<String> {
    let Some(current) = metrics.tuning.as_ref() else {
        return Vec::new();
    };

    let defaults = UdpDirectTuning::default();
    let Some((preset, _target, note)) = recommended_tuning(metrics) else {
        return Vec::new();
    };

    let mut hints = vec![note.to_string()];
    if preset == "stability/default" {
        hints.push(
            "loss/MTU instability: decrease stream_receive_window, connection_receive_window, send_window, and socket buffers toward the defaults before trying bigger values".to_string(),
        );
        if current.stream_receive_window > defaults.stream_receive_window
            || current.connection_receive_window > defaults.connection_receive_window
            || current.send_window > defaults.send_window
            || current.udp_socket_recv_buffer > defaults.udp_socket_recv_buffer
            || current.udp_socket_send_buffer > defaults.udp_socket_send_buffer
        {
            hints.push(
                "your current tuning is already above the project defaults, so it is more likely to amplify queued data than to fix this path".to_string(),
            );
        }
    } else if preset == "throughput-leaning" {
        hints.push(
            "flow-control pressure: increase stream_receive_window first, then connection_receive_window and send_window".to_string(),
        );
        if current.udp_socket_recv_buffer <= defaults.udp_socket_recv_buffer
            || current.udp_socket_send_buffer <= defaults.udp_socket_send_buffer
        {
            hints.push(
                "socket buffers are at or below the defaults; raise them only if kernel queueing or drops are suspected".to_string(),
            );
        }
    } else if preset == "stream-heavy" {
        hints.push(
            "bidi stream limit pressure: increase max_direct_streams only if you need many concurrent direct flows".to_string(),
        );
    } else {
        hints.push(
            "no clear pressure signal: keep buffers near the defaults and change one knob at a time".to_string(),
        );
    }

    if current.max_direct_streams > defaults.max_direct_streams {
        hints.push(
            "max_direct_streams is already above the project default; leave it alone unless stream-limit pressure appears".to_string(),
        );
    } else {
        hints.push(
            "max_direct_streams can stay at the default unless the report shows bidi stream limit pressure".to_string(),
        );
    }

    hints
}

fn bandwidth_balance(metrics: &PathMetrics) -> Option<(f64, f64, f64, &'static str)> {
    let send = metrics.bandwidth_send.as_ref()?.mbps;
    let recv = metrics.bandwidth_recv.as_ref()?.mbps;
    if send <= 0.0 || recv <= 0.0 {
        return None;
    }

    if send >= recv {
        Some((send, recv, send / recv, "receive"))
    } else {
        Some((send, recv, recv / send, "send"))
    }
}

fn recommended_tuning(
    metrics: &PathMetrics,
) -> Option<(&'static str, UdpDirectTuning, &'static str)> {
    let tuning = metrics.tuning.as_ref()?;

    let defaults = UdpDirectTuning::default();
    let transport = metrics.transport.as_ref();
    let skewed_bandwidth = bandwidth_balance(metrics).is_some_and(|(_, _, ratio, _)| ratio >= 1.25);
    let has_loss_or_mtu_issue = transport.is_some_and(|transport| {
        transport.path.lost_packets > 0
            || transport.path.lost_bytes > 0
            || transport.path.black_holes_detected > 0
            || transport.path.current_mtu_bytes < 1200
    });
    let has_flow_control_pressure = transport.is_some_and(|transport| {
        transport.frame_tx.data_blocked > 0
            || transport.frame_rx.data_blocked > 0
            || transport.frame_tx.stream_data_blocked > 0
            || transport.frame_rx.stream_data_blocked > 0
    });
    if has_loss_or_mtu_issue {
        Some((
            "stability/default",
            defaults,
            if skewed_bandwidth {
                "loss/MTU instability on a skewed path: return to the default profile before trying bigger values"
            } else {
                "loss/MTU instability: return to the default profile before trying bigger values"
            },
        ))
    } else if has_flow_control_pressure {
        let mut target = defaults;
        target.stream_receive_window = tuning
            .stream_receive_window
            .max(defaults.stream_receive_window.saturating_mul(2));
        Some((
            "throughput-leaning",
            target,
            if skewed_bandwidth {
                "clean path with flow-control pressure on a skewed path: increase stream_receive_window first, then recheck the slower direction"
            } else {
                "clean path with flow-control pressure: increase stream_receive_window first"
            },
        ))
    } else if transport.is_some_and(|transport| {
        transport.frame_tx.streams_blocked_bidi > 0 || transport.frame_rx.streams_blocked_bidi > 0
    }) {
        let mut target = defaults;
        target.max_direct_streams = tuning
            .max_direct_streams
            .max(defaults.max_direct_streams.saturating_mul(2));
        Some((
            "stream-heavy",
            target,
            if skewed_bandwidth {
                "bidi stream limit pressure on a skewed path: raise max_direct_streams only if you truly run many concurrent direct flows"
            } else {
                "bidi stream limit pressure: raise max_direct_streams only if you truly run many concurrent direct flows"
            },
        ))
    } else {
        Some((
            "balanced/default",
            defaults,
            if skewed_bandwidth {
                "directional throughput skew without flow-control pressure: keep the default profile; this looks more like path asymmetry than a tuning issue"
            } else {
                "no clear pressure signal: keep the default profile"
            },
        ))
    }
}

fn host_bottleneck_hints(host: &HostMetrics) -> Vec<String> {
    let mut hints = Vec::new();
    if host.process_cpu_pct.is_some_and(|pct| pct >= 85.0) {
        hints.push("process CPU saturation".to_string());
    }
    if host.system_cpu_busy_pct.is_some_and(|pct| pct >= 85.0) {
        hints.push("machine CPU saturation".to_string());
    }
    if let Some(memory) = &host.memory {
        if memory
            .mem_available_bytes
            .is_some_and(|available| available < memory.mem_total_bytes / 10)
        {
            hints.push("low available RAM".to_string());
        }
    }
    if host
        .system_load
        .as_ref()
        .and_then(|load| host.cpu_cores.map(|cores| (load.one, cores)))
        .is_some_and(|(load_one, cores)| load_one > cores as f32)
    {
        hints.push("load average above core count".to_string());
    }
    if host.process_major_faults.is_some_and(|faults| faults > 0) {
        hints.push("major page faults observed".to_string());
    }
    hints
}

fn transport_bottleneck_hints(transport: &DirectTransportMetrics) -> Vec<String> {
    let mut hints = Vec::new();
    if transport.path.rtt_ms >= 100.0 {
        hints.push(format!("high QUIC RTT ({:.2} ms)", transport.path.rtt_ms));
    }
    if transport.path.congestion_events > 0 {
        hints.push(format!(
            "QUIC congestion events observed ({})",
            transport.path.congestion_events
        ));
    }
    if transport.path.lost_packets > 0 || transport.path.lost_bytes > 0 {
        let loss_pct = if transport.path.sent_packets > 0 {
            (transport.path.lost_packets as f64 * 100.0) / transport.path.sent_packets as f64
        } else {
            0.0
        };
        if transport.path.sent_packets > 0 {
            hints.push(format!("QUIC loss visible ({:.1}% packet loss)", loss_pct));
        } else {
            hints.push("QUIC loss visible".to_string());
        }
    }
    if transport.path.sent_plpmtud_probes > 0 || transport.path.black_holes_detected > 0 {
        hints.push(format!(
            "PLPMTUD probes {} sent / {} lost / {} black holes",
            transport.path.sent_plpmtud_probes,
            transport.path.lost_plpmtud_probes,
            transport.path.black_holes_detected,
        ));
    }
    if transport.path.black_holes_detected > 0 {
        hints.push("PMTUD black holes detected".to_string());
    }
    if transport.frame_tx.data_blocked > 0 || transport.frame_rx.data_blocked > 0 {
        hints.push("connection flow-control pressure".to_string());
    }
    if transport.frame_tx.stream_data_blocked > 0 || transport.frame_rx.stream_data_blocked > 0 {
        hints.push("stream flow-control pressure".to_string());
    }
    if transport.frame_tx.streams_blocked_bidi > 0 || transport.frame_rx.streams_blocked_bidi > 0 {
        hints.push("bidi stream limit pressure".to_string());
    }
    if transport.path.current_mtu_bytes < 1200 {
        hints.push(format!(
            "small MTU may cap throughput ({} B)",
            transport.path.current_mtu_bytes
        ));
    }
    hints
}

fn path_bottleneck_hints(metrics: &PathMetrics) -> Vec<String> {
    let mut hints = Vec::new();
    if let Some(latency) = &metrics.latency_send {
        if latency.avg_ms >= 100.0 {
            hints.push(format!("high latency ({:.2} ms avg)", latency.avg_ms));
        } else if latency.stdev_ms >= latency.avg_ms.max(1.0) {
            hints.push(format!(
                "jittery latency ({:.2} ms stdev)",
                latency.stdev_ms
            ));
        }
    }
    if let Some(bw) = &metrics.bandwidth_send {
        if bw.mbps < 1.0 {
            hints.push(format!("slow send throughput ({:.2} Mbit/s)", bw.mbps));
        }
    }
    if let Some(bw) = &metrics.bandwidth_recv {
        if bw.mbps < 1.0 {
            hints.push(format!("slow receive throughput ({:.2} Mbit/s)", bw.mbps));
        }
    }
    if let Some(transport) = &metrics.transport {
        hints.extend(transport_bottleneck_hints(transport));
    }
    hints
}

fn print_transport_metrics(label: &str, transport: &DirectTransportMetrics) {
    println!(
        "{label} QUIC    : rtt {:.2} ms, cwnd {}, mtu {}, max datagram {}, loss {} pkts / {} B, sent {} pkts",
        transport.path.rtt_ms,
        format_bytes(transport.path.cwnd_bytes),
        format_bytes(transport.path.current_mtu_bytes),
        transport
            .max_datagram_size_bytes
            .map(format_bytes)
            .unwrap_or_else(|| "<n/a>".to_string()),
        transport.path.lost_packets,
        format_bytes(transport.path.lost_bytes),
        transport.path.sent_packets,
    );
    println!(
        "{label} PLPMTUD : sent {}, lost {}, black holes {}",
        transport.path.sent_plpmtud_probes,
        transport.path.lost_plpmtud_probes,
        transport.path.black_holes_detected,
    );
    println!(
        "{label} UDP     : tx {} datagrams / {} B / {} ios, rx {} datagrams / {} B / {} ios",
        transport.udp_tx.datagrams,
        format_bytes(transport.udp_tx.bytes),
        transport.udp_tx.ios,
        transport.udp_rx.datagrams,
        format_bytes(transport.udp_rx.bytes),
        transport.udp_rx.ios,
    );
    println!(
        "{label} frames  : tx acks {}, stream {}, datagram {}, blocked {} / {}, rx acks {}, stream {}, datagram {}, blocked {} / {}",
        transport.frame_tx.acks,
        transport.frame_tx.stream,
        transport.frame_tx.datagram,
        transport.frame_tx.data_blocked,
        transport.frame_tx.stream_data_blocked,
        transport.frame_rx.acks,
        transport.frame_rx.stream,
        transport.frame_rx.datagram,
        transport.frame_rx.data_blocked,
        transport.frame_rx.stream_data_blocked,
    );

    let hints = transport_bottleneck_hints(transport);
    if !hints.is_empty() {
        println!("{label} hint    : {}", hints.join(", "));
    }
}

fn format_bytes(bytes: u64) -> String {
    const UNITS: &[(&str, f64)] = &[
        ("GiB", 1024.0 * 1024.0 * 1024.0),
        ("MiB", 1024.0 * 1024.0),
        ("KiB", 1024.0),
    ];
    for (unit, scale) in UNITS {
        if bytes as f64 >= *scale {
            return format!("{:.2} {unit}", bytes as f64 / scale);
        }
    }
    format!("{bytes} B")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shared::UdpAdaptiveMode;

    fn round_summary(nat_class: &str, count: usize) -> UdpTestPeerSummary {
        UdpTestPeerSummary {
            nat_class: nat_class.to_string(),
            local_udp: "127.0.0.1:50000".to_string(),
            primary_local_ip: Some("127.0.0.1".to_string()),
            reflexive: vec![],
            candidate_kinds: vec![],
            selected_stun: None,
            bore_stun: Some(true),
            candidate_count: count,
            port_preserved: Some(true),
            filtering: None,
            // Legacy shape on purpose: the capability defaults OFF.
            checks: false,
        }
    }

    /// P1-fix gate: a retry round fires ONLY when both sides re-offered, mints
    /// a NEW generation + nonce, and hands each side the OTHER side's fresh
    /// candidates (never the stale ones from the previous round).
    #[tokio::test]
    async fn round_broker_fires_new_generation_with_fresh_candidates() {
        let broker = RoundBroker::new();
        let mut rx0 = broker.register(0);
        let mut rx1 = broker.register(1);

        let c0: Vec<SocketAddr> = vec!["198.51.100.1:40000".parse().unwrap()];
        let c1: Vec<SocketAddr> = vec!["198.51.100.2:41000".parse().unwrap()];

        // One side alone must not fire a round.
        assert_eq!(broker.offer(0, c0.clone(), round_summary("cone", 1)), None);
        assert!(rx0.try_recv().is_err());
        assert!(rx1.try_recv().is_err());

        // Both sides in → generation 1 delivered to both, candidates swapped.
        assert_eq!(
            broker.offer(1, c1.clone(), round_summary("cone", 1)),
            Some(1)
        );
        let s0 = rx0.try_recv().expect("side 0 restart");
        let s1 = rx1.try_recv().expect("side 1 restart");
        assert_eq!(s0.generation, 1);
        assert_eq!(s1.generation, 1);
        assert_eq!(s0.nonce, s1.nonce, "both sides must derive the same token");
        assert_eq!(s0.peer_candidates, c1, "side 0 gets side 1's candidates");
        assert_eq!(s1.peer_candidates, c0, "side 1 gets side 0's candidates");

        // Next round: fresh candidates published under generation 2, new nonce.
        let c0b: Vec<SocketAddr> = vec!["198.51.100.1:40007".parse().unwrap()];
        let c1b: Vec<SocketAddr> = vec!["198.51.100.2:41007".parse().unwrap()];
        assert_eq!(broker.offer(1, c1b.clone(), round_summary("cone", 1)), None);
        assert_eq!(
            broker.offer(0, c0b.clone(), round_summary("cone", 1)),
            Some(2)
        );
        let s0b = rx0.try_recv().expect("side 0 second restart");
        assert_eq!(s0b.generation, 2);
        assert_eq!(s0b.peer_candidates, c1b);
        assert_ne!(s0b.nonce, s0.nonce, "each round must mint a fresh nonce");
    }

    #[test]
    fn merge_options_enables_bandwidth_and_uses_lower_quota() {
        let a = UdpTestOptions {
            bandwidth: false,
            transfer_quota: 500,
            udp_only: false,
        };
        let b = UdpTestOptions {
            bandwidth: true,
            transfer_quota: 200,
            udp_only: true,
        };
        let merged = merge_options(a, b);
        assert!(merged.bandwidth);
        assert_eq!(merged.transfer_quota, 200);
        assert!(merged.udp_only);
    }

    #[test]
    fn order_peer_candidates_respects_adaptive_plan() {
        let peer_summary = UdpTestPeerSummary {
            nat_class: "cone".to_string(),
            local_udp: "127.0.0.1:50000".to_string(),
            primary_local_ip: Some("127.0.0.1".to_string()),
            reflexive: vec!["198.51.100.20:50000".to_string()],
            candidate_kinds: vec![
                UdpCandidateKind::Local,
                UdpCandidateKind::Predicted,
                UdpCandidateKind::Reflexive,
            ],
            selected_stun: Some("stun.cloudflare.com:3478".to_string()),
            bore_stun: Some(true),
            candidate_count: 3,
            port_preserved: Some(true),
            filtering: None,
            // Legacy shape on purpose: the capability defaults OFF.
            checks: false,
        };
        let candidates = vec![
            "127.0.0.1:50000".parse().unwrap(),
            "127.0.0.1:50001".parse().unwrap(),
            "198.51.100.20:50000".parse().unwrap(),
        ];
        let plan = UdpAdaptivePlan {
            mode: UdpAdaptiveMode::DirectFirst,
            candidate_order: vec![
                UdpAdaptiveCandidateKind::Reflexive,
                UdpAdaptiveCandidateKind::Predicted,
                UdpAdaptiveCandidateKind::Local,
                UdpAdaptiveCandidateKind::RelayFallback,
            ],
            retry_budget: 1,
            read_timeout_ms: 750,
            send_delay_ms: 0,
            reason_code: None,
            spray_role: None,
        };

        let ordered = order_peer_candidates(&candidates, &peer_summary, &plan);

        assert_eq!(
            ordered,
            vec![
                "198.51.100.20:50000".parse().unwrap(),
                "127.0.0.1:50001".parse().unwrap(),
                "127.0.0.1:50000".parse().unwrap(),
            ]
        );
    }

    /// V-2 gate 1: the round is GATED on the peer's declared capability, and
    /// the capability is read off the PEER's summary rather than off a version
    /// number. A peer that cannot answer the frames is indistinguishable from
    /// a network that ate them, which is exactly the false negative this
    /// diagnostic exists not to produce — so a legacy peer keeps both sides on
    /// the byte-identical blind path.
    #[cfg(feature = "udp")]
    #[test]
    fn check_config_is_none_for_a_peer_that_cannot_answer_the_round() {
        let mut peer = round_summary("cone", 1);
        let plan = v2_plan(None);
        let token = [7u8; holepunch::TOKEN_LEN];
        let peers: Vec<SocketAddr> = vec!["198.51.100.7:40000".parse().unwrap()];

        peer.checks = false;
        assert!(
            check_config_for(
                UdpTestRole::Dialer,
                3,
                &token,
                &peers,
                &[],
                &peer,
                &plan,
                true
            )
            .is_none(),
            "a peer without the capability must stay on the legacy blind punch"
        );

        peer.checks = true;
        let cfg = check_config_for(
            UdpTestRole::Dialer,
            3,
            &token,
            &peers,
            &[],
            &peer,
            &plan,
            true,
        )
        .expect("a capable peer runs the round");
        assert_eq!(
            cfg.generation, 3,
            "the round must carry the wire generation"
        );
        assert!(matches!(cfg.role, holepunch::CheckRole::Dialer));
        assert!(
            cfg.plan.is_none(),
            "no typed candidates means no planned groups, not an empty group list"
        );
    }

    /// V-2 gate 2: the spray role rides the plan, and only a SERVER-brokered
    /// plan carries one. The two halves of the escape must be complementary
    /// and only the broker sees both profiles; two locally derived plans can
    /// independently choose the same role, which sprays at each other and
    /// opens no filter.
    #[cfg(feature = "udp")]
    #[test]
    fn spray_role_is_taken_only_from_a_server_brokered_plan() {
        let mut peer = round_summary("cone", 1);
        peer.checks = true;
        let token = [9u8; holepunch::TOKEN_LEN];
        let peers: Vec<SocketAddr> = vec!["198.51.100.9:40000".parse().unwrap()];
        let plan = v2_plan(Some(crate::adaptive_nat::SPRAY_ROLE_EASY.to_string()));

        let brokered = check_config_for(
            UdpTestRole::Listener,
            1,
            &token,
            &peers,
            &[],
            &peer,
            &plan,
            true,
        )
        .expect("capable peer");
        assert!(
            matches!(brokered.spray, Some(holepunch::spray::SprayRole::Easy)),
            "a brokered plan's role must reach the round"
        );

        let local = check_config_for(
            UdpTestRole::Listener,
            1,
            &token,
            &peers,
            &[],
            &peer,
            &plan,
            false,
        )
        .expect("capable peer");
        assert!(
            local.spray.is_none(),
            "a locally derived plan carries no spray role, whatever the string says"
        );
    }

    /// V-2 gate 3: the typed list is built by ZIPPING two independently sent
    /// wire fields, so a length mismatch would silently mislabel every
    /// candidate past the first divergence — a kind is what the planner groups
    /// on. A mismatch yields NO typed candidates (the round then runs
    /// unplanned) rather than a plausible-looking wrong one.
    #[cfg(feature = "udp")]
    #[test]
    fn typed_peer_candidates_refuses_a_length_mismatch() {
        let mut peer = round_summary("cone", 2);
        peer.candidate_kinds = vec![UdpCandidateKind::Reflexive];
        let two: Vec<SocketAddr> = vec![
            "198.51.100.1:40000".parse().unwrap(),
            "198.51.100.2:40001".parse().unwrap(),
        ];
        assert!(
            typed_peer_candidates(&two, &peer).is_empty(),
            "2 addresses against 1 kind must produce nothing"
        );
        assert!(
            typed_peer_candidates(&[], &peer).is_empty(),
            "no addresses must produce nothing"
        );

        peer.candidate_kinds = vec![UdpCandidateKind::Local, UdpCandidateKind::Reflexive];
        let typed = typed_peer_candidates(&two, &peer);
        assert_eq!(typed.len(), 2);
        assert_eq!(typed[0].addr, two[0]);
        assert!(matches!(typed[1].kind, UdpCandidateKind::Reflexive));
    }

    /// Plan fixture for the V-2 gates. Deliberately minimal: these tests pin
    /// the POLICY that reads the plan, not the planner that produces it.
    #[cfg(feature = "udp")]
    fn v2_plan(spray_role: Option<String>) -> UdpAdaptivePlan {
        UdpAdaptivePlan {
            mode: UdpAdaptiveMode::DirectFirst,
            candidate_order: vec![UdpAdaptiveCandidateKind::Reflexive],
            retry_budget: 1,
            read_timeout_ms: 750,
            send_delay_ms: 0,
            reason_code: None,
            spray_role,
        }
    }

    #[test]
    fn tcp_fallback_status_honors_udp_only() {
        let metrics = PathMetrics::default();
        assert_eq!(tcp_fallback_status(None, true), "skipped (--udp-only)");
        assert_eq!(tcp_fallback_status(None, false), "FAILED");
        assert_eq!(tcp_fallback_status(Some(&metrics), true), "working");
    }

    #[test]
    fn latency_metrics_are_aggregated() {
        let metrics = LatencyMetrics::from_samples(&[
            Duration::from_millis(3),
            Duration::from_millis(1),
            Duration::from_millis(2),
        ]);
        assert_eq!(metrics.samples, 3);
        assert_eq!(metrics.min_ms, 1.0);
        assert_eq!(metrics.median_ms, 2.0);
        assert_eq!(metrics.avg_ms, 2.0);
        assert!((metrics.stdev_ms - 0.816_496_580_927_726).abs() < 1e-12);
        assert_eq!(metrics.max_ms, 3.0);
    }

    #[test]
    fn host_bottleneck_hints_flag_cpu_and_memory_pressure() {
        let host = HostMetrics {
            duration_secs: 12.0,
            process_cpu_seconds: Some(10.5),
            process_cpu_pct: Some(87.5),
            process_rss_bytes: Some(512 * 1024 * 1024),
            process_vsize_bytes: Some(768 * 1024 * 1024),
            process_threads: Some(12),
            process_minor_faults: Some(42),
            process_major_faults: Some(1),
            system_cpu_busy_pct: Some(91.0),
            system_cpu_idle_pct: Some(9.0),
            system_load: Some(LoadAverageMetrics {
                one: 5.0,
                five: 4.0,
                fifteen: 3.0,
                cur: 6,
                max: 8,
            }),
            memory: Some(MemoryMetrics {
                mem_total_bytes: 1_000,
                mem_free_bytes: 120,
                mem_available_bytes: Some(80),
                swap_total_bytes: 256,
                swap_free_bytes: 128,
            }),
            cpu_cores: Some(4),
        };

        let hints = host_bottleneck_hints(&host);
        assert!(hints
            .iter()
            .any(|hint| hint.contains("process CPU saturation")));
        assert!(hints
            .iter()
            .any(|hint| hint.contains("machine CPU saturation")));
        assert!(hints.iter().any(|hint| hint.contains("low available RAM")));
        assert!(hints
            .iter()
            .any(|hint| hint.contains("load average above core count")));
        assert!(hints
            .iter()
            .any(|hint| hint.contains("major page faults observed")));
    }

    #[test]
    fn path_bottleneck_hints_flag_transport_pressure() {
        let transport = DirectTransportMetrics {
            udp_tx: UdpStatsMetrics {
                datagrams: 10,
                bytes: 1_000,
                ios: 2,
            },
            udp_rx: UdpStatsMetrics {
                datagrams: 8,
                bytes: 900,
                ios: 1,
            },
            frame_tx: FrameStatsMetrics {
                data_blocked: 2,
                stream_data_blocked: 1,
                streams_blocked_bidi: 1,
                ..FrameStatsMetrics::default()
            },
            frame_rx: FrameStatsMetrics::default(),
            path: PathStatsMetrics {
                rtt_ms: 150.0,
                cwnd_bytes: 64 * 1024,
                congestion_events: 1,
                lost_packets: 3,
                lost_bytes: 256,
                sent_packets: 42,
                sent_plpmtud_probes: 1,
                lost_plpmtud_probes: 0,
                black_holes_detected: 1,
                current_mtu_bytes: 1100,
            },
            max_datagram_size_bytes: Some(1200),
        };
        let metrics = PathMetrics {
            latency_send: Some(LatencyMetrics {
                samples: 3,
                min_ms: 110.0,
                median_ms: 150.0,
                avg_ms: 140.0,
                stdev_ms: 16.0,
                max_ms: 160.0,
            }),
            bandwidth_send: Some(BandwidthMetrics {
                bytes: 10,
                seconds: 1.0,
                mbps: 0.08,
                ack_observed: false,
            }),
            bandwidth_recv: Some(BandwidthMetrics {
                bytes: 12,
                seconds: 1.0,
                mbps: 0.10,
                ack_observed: true,
            }),
            transport: Some(transport),
            tuning: None,
        };

        let hints = path_bottleneck_hints(&metrics);
        assert!(hints.iter().any(|hint| hint.contains("high latency")));
        assert!(hints
            .iter()
            .any(|hint| hint.contains("slow send throughput")));
        assert!(hints
            .iter()
            .any(|hint| hint.contains("slow receive throughput")));
        assert!(hints.iter().any(|hint| hint.contains("high QUIC RTT")));
        assert!(hints.iter().any(|hint| hint.contains("QUIC loss visible")));
        assert!(hints
            .iter()
            .any(|hint| hint.contains("QUIC congestion events observed")));
        assert!(hints.iter().any(|hint| hint.contains("PLPMTUD probes")));
        assert!(hints
            .iter()
            .any(|hint| hint.contains("PMTUD black holes detected")));
        assert!(hints
            .iter()
            .any(|hint| hint.contains("connection flow-control pressure")));
        assert!(hints
            .iter()
            .any(|hint| hint.contains("stream flow-control pressure")));
        assert!(hints
            .iter()
            .any(|hint| hint.contains("bidi stream limit pressure")));
        assert!(hints
            .iter()
            .any(|hint| hint.contains("small MTU may cap throughput")));
    }

    #[test]
    fn tuning_recommendations_decrease_on_loss_and_mtu_pressure() {
        let metrics = PathMetrics {
            transport: Some(DirectTransportMetrics {
                udp_tx: UdpStatsMetrics::default(),
                udp_rx: UdpStatsMetrics::default(),
                frame_tx: FrameStatsMetrics::default(),
                frame_rx: FrameStatsMetrics::default(),
                path: PathStatsMetrics {
                    lost_packets: 4,
                    black_holes_detected: 1,
                    current_mtu_bytes: 1100,
                    ..PathStatsMetrics::default()
                },
                max_datagram_size_bytes: Some(1200),
            }),
            tuning: Some(UdpDirectTuning {
                stream_receive_window: 64 * 1024 * 1024,
                connection_receive_window: 128 * 1024 * 1024,
                send_window: 128 * 1024 * 1024,
                udp_socket_recv_buffer: 32 * 1024 * 1024,
                udp_socket_send_buffer: 32 * 1024 * 1024,
                max_direct_streams: 4096,
            }),
            ..PathMetrics::default()
        };

        let hints = tuning_recommendations(&metrics);
        assert!(hints.iter().any(|hint| hint.contains("decrease")));
        assert!(hints.iter().any(|hint| hint.contains("project defaults")));
    }

    #[test]
    fn tuning_recommendations_increase_on_flow_control_pressure() {
        let metrics = PathMetrics {
            transport: Some(DirectTransportMetrics {
                udp_tx: UdpStatsMetrics::default(),
                udp_rx: UdpStatsMetrics::default(),
                frame_tx: FrameStatsMetrics {
                    data_blocked: 2,
                    stream_data_blocked: 1,
                    ..FrameStatsMetrics::default()
                },
                frame_rx: FrameStatsMetrics::default(),
                path: PathStatsMetrics {
                    current_mtu_bytes: 1400,
                    ..PathStatsMetrics::default()
                },
                max_datagram_size_bytes: Some(1200),
            }),
            tuning: Some(UdpDirectTuning::default()),
            ..PathMetrics::default()
        };

        let hints = tuning_recommendations(&metrics);
        assert!(hints
            .iter()
            .any(|hint| hint.contains("increase stream_receive_window")));
        assert!(hints
            .iter()
            .any(|hint| hint.contains("socket buffers are at or below the defaults")));
    }

    #[test]
    fn telemetry_round_trips_through_json() {
        let peer = PeerMetrics {
            host: HostMetrics {
                duration_secs: 9.5,
                process_cpu_seconds: Some(3.25),
                process_cpu_pct: Some(34.2),
                process_rss_bytes: Some(123_456),
                process_vsize_bytes: Some(234_567),
                process_threads: Some(4),
                process_minor_faults: Some(11),
                process_major_faults: Some(0),
                system_cpu_busy_pct: Some(28.0),
                system_cpu_idle_pct: Some(72.0),
                system_load: Some(LoadAverageMetrics {
                    one: 0.5,
                    five: 0.4,
                    fifteen: 0.3,
                    cur: 1,
                    max: 4,
                }),
                memory: Some(MemoryMetrics {
                    mem_total_bytes: 8_000,
                    mem_free_bytes: 2_000,
                    mem_available_bytes: Some(3_000),
                    swap_total_bytes: 1_000,
                    swap_free_bytes: 900,
                }),
                cpu_cores: Some(8),
            },
            udp: Some(PathMetrics {
                latency_send: Some(LatencyMetrics {
                    samples: 2,
                    min_ms: 1.0,
                    median_ms: 1.5,
                    avg_ms: 1.5,
                    stdev_ms: 0.5,
                    max_ms: 2.0,
                }),
                bandwidth_send: Some(BandwidthMetrics {
                    bytes: 2048,
                    seconds: 1.0,
                    mbps: 0.016,
                    ack_observed: true,
                }),
                bandwidth_recv: None,
                tuning: None,
                transport: Some(DirectTransportMetrics {
                    udp_tx: UdpStatsMetrics {
                        datagrams: 1,
                        bytes: 2,
                        ios: 3,
                    },
                    udp_rx: UdpStatsMetrics {
                        datagrams: 4,
                        bytes: 5,
                        ios: 6,
                    },
                    frame_tx: FrameStatsMetrics {
                        acks: 7,
                        ack_frequency: 8,
                        stream: 9,
                        ..FrameStatsMetrics::default()
                    },
                    frame_rx: FrameStatsMetrics::default(),
                    path: PathStatsMetrics {
                        rtt_ms: 23.0,
                        cwnd_bytes: 64_000,
                        congestion_events: 0,
                        lost_packets: 0,
                        lost_bytes: 0,
                        sent_packets: 10,
                        sent_plpmtud_probes: 0,
                        lost_plpmtud_probes: 0,
                        black_holes_detected: 0,
                        current_mtu_bytes: 1400,
                    },
                    max_datagram_size_bytes: Some(1350),
                }),
            }),
            tcp: None,
        };

        let encoded = serde_json::to_string(&peer).expect("serialize telemetry");
        let decoded: PeerMetrics = serde_json::from_str(&encoded).expect("deserialize telemetry");
        assert_eq!(decoded, peer);
    }

    /// The listener speaks last, and then its program ends: what it had just
    /// written stayed behind, and the other side waited 30 s for nothing ("Peer
    /// metrics: unavailable (timed out)").
    #[test]
    fn metrics_arrive_although_who_sent_them_ends_right_after() {
        fn metrics(rss: u64) -> PeerMetrics {
            let mut metrics = PeerMetrics::default();
            metrics.host.process_rss_bytes = Some(rss);
            metrics
        }
        /// `task` in a runtime that ends with it, as in `main`.
        fn program<T: Send + 'static>(
            task: impl std::future::Future<Output = T> + Send + 'static,
        ) -> std::thread::JoinHandle<T> {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            std::thread::spawn(move || runtime.block_on(task))
        }
        /// What the server does with the streams of one side.
        async fn relay(mut from: mux::Acceptor, to: mux::Opener) {
            while let Some(mut stream) = from.accept().await {
                let mut other = to.open().await.unwrap();
                other.write_all(&[mux::STREAM_READY]).await.unwrap();
                tokio::spawn(async move {
                    let _ = tokio::io::copy_bidirectional(&mut stream, &mut other).await;
                });
            }
        }

        for _ in 0..50 {
            let (dialer, listener) = (tokio::io::duplex(65536), tokio::io::duplex(65536));
            let peer = |socket, role, rss| {
                program(async move {
                    let (opener, acceptor) = mux::client(socket);
                    let mut path = TestPath::Tcp { opener, acceptor };
                    exchange_metrics(&mut path, role, &metrics(rss)).await
                })
            };
            let _server = program(async move {
                let (to_dialer, from_dialer) = mux::server(dialer.1);
                let (to_listener, from_listener) = mux::server(listener.1);
                let limit = Duration::from_secs(10);
                let relays = async {
                    tokio::join!(
                        relay(from_dialer, to_listener),
                        relay(from_listener, to_dialer)
                    )
                };
                let _ = timeout(limit, relays).await;
            });
            let listener = peer(listener.0, UdpTestRole::Listener, 2);
            let dialer = peer(dialer.0, UdpTestRole::Dialer, 1);
            assert_eq!(listener.join().unwrap().unwrap(), metrics(1));
            assert_eq!(dialer.join().unwrap().unwrap(), metrics(2));
        }
    }
}
