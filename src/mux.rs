//! Stream multiplexing over a single TCP connection, built on [`yamux`].
//!
//! `bore` forwards every proxied connection as an independent substream over one
//! long-lived TCP connection between client and server. This removes the TCP and
//! authentication handshake that the previous protocol paid for every proxied
//! connection.
//!
//! The `yamux` [`Connection`] is poll-based and must be driven by a single owner.
//! This module hides that behind a small actor: a background task owns the
//! connection, accepts inbound substreams onto a channel ([`Acceptor`]), and
//! services outbound-open requests sent over another channel ([`Opener`]).

use std::collections::VecDeque;
use std::future::poll_fn;
#[cfg(feature = "ssh-gateway")]
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll};
use std::time::Duration;

use futures_util::task::AtomicWaker;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufStream, ReadBuf};
use tokio::sync::{mpsc, oneshot};
use tokio_util::compat::{Compat, FuturesAsyncReadCompatExt, TokioAsyncReadCompatExt};
use tokio_util::sync::{CancellationToken, PollSender};
use tracing::debug;
use yamux::{Config, Connection, Mode};

/// A multiplexed substream exposing Tokio's async I/O traits.
pub type Stream = Compat<TrackedStream>;

/// Everything that can still make a connection useful, counted in one place:
/// every live [`Opener`], the [`Acceptor`], and every substream handed out.
///
/// The `yamux::Connection` lives in a detached driver task, so nothing the
/// caller holds owns it and nothing the caller drops takes it away. Before this
/// existed the driver left its loop only on `Step::Done` — which needs the
/// *peer* to close — and both peers run this same driver, so neither ever
/// initiated it: a mutual liveness deadlock that held one `ESTABLISHED` socket
/// per finished connection at both ends. MEASURED on the real path: a VPN
/// connector with `--auto-reconnect` leaked exactly one control connection per
/// reconnect (1→2→3→4, none reaped in 120 s), confirmed independently through
/// `/proc/<pid>/fd`. See `docs/vpn/VPN_CTRL_CONN_LEAK.md`.
#[derive(Debug, Default)]
struct Liveness {
    handles: AtomicUsize,
    waker: AtomicWaker,
}

/// One count on a connection's [`Liveness`]. Held by each `Opener`, by the
/// `Acceptor`, and by every substream; dropping the last one wakes the driver,
/// which then closes the connection.
///
/// Counting SUBSTREAMS is what makes this safe: substreams routinely outlive
/// the `Opener` (the relay hands a stream to a task and drops the opener), so
/// "close when the opener is gone" would tear down live traffic. Only a
/// connection with no handles AND no streams has nothing left to do.
#[derive(Debug)]
struct ConnRef(Arc<Liveness>);

impl ConnRef {
    fn new(liveness: &Arc<Liveness>) -> Self {
        liveness.handles.fetch_add(1, Ordering::Relaxed);
        ConnRef(Arc::clone(liveness))
    }
}

impl Clone for ConnRef {
    fn clone(&self) -> Self {
        ConnRef::new(&self.0)
    }
}

impl Drop for ConnRef {
    fn drop(&mut self) {
        // `AcqRel` so the driver's `Acquire` load cannot observe a stale count:
        // the wake and the decrement must not be reordered around each other.
        if self.0.handles.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.0.waker.wake();
        }
    }
}

/// A `yamux` substream that keeps its connection's driver alive for as long as
/// it exists.
///
/// This is the inner type of [`Stream`] and is otherwise transparent: every
/// read/write delegates to the substream unchanged. It exists only to carry a
/// [`ConnRef`], so a caller that holds a substream after dropping the `Opener`
/// and `Acceptor` — the ordinary relay shape — still owns a live connection.
#[derive(Debug)]
pub struct TrackedStream {
    inner: yamux::Stream,
    _alive: ConnRef,
}

impl futures_util::io::AsyncRead for TrackedStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut [u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().inner).poll_read(cx, buf)
    }
}

impl futures_util::io::AsyncWrite for TrackedStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().inner).poll_write(cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_flush(cx)
    }

    fn poll_close(self: Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_close(cx)
    }
}

/// Any byte stream `yamux` can run over (a plain TCP socket, a TLS stream, ...).
pub trait Transport: AsyncRead + AsyncWrite + Unpin + Send + 'static {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send + 'static> Transport for T {}

/// When this connection last heard from its peer, and the switch that kills it.
///
/// Liveness is measured at the TRANSPORT, below yamux: every byte the socket
/// yields stamps it, whatever substream (or yamux control frame) it belongs to.
/// That is the property that makes a liveness deadline safe on a busy tunnel. A
/// control frame queues behind bulk data in the peer's socket buffer (≈4 MiB at
/// 1 Mbit/s is ≈32 s), so a deadline on control MESSAGES would kill a healthy
/// congested tunnel; a deadline on BYTES cannot, because a path that is moving
/// data is by definition delivering bytes. A dead path delivers none.
///
/// Field report (2026-10-02): after a ~20 s outage with an ISP IP change a vhost
/// client stayed down ~16 minutes. Nothing in bore noticed the dead connection;
/// the kernel did, after `tcp_retries2` (≈924 s) — the client's own heartbeats
/// kept unacked data in flight, so SO_KEEPALIVE never fired.
#[derive(Debug)]
struct Activity {
    base: tokio::time::Instant,
    /// Milliseconds since `base` at the last non-empty read. `Relaxed` is
    /// enough: it is a monotonic hint, nothing is published through it.
    last_inbound_ms: AtomicU64,
    /// Cancelling it ends the driver task WITHOUT the graceful close: the
    /// `yamux::Connection` is dropped, which closes and wakes every substream
    /// (yamux 0.13 `Active::drop_all_streams`), and the socket is released.
    cancel: CancellationToken,
}

impl Activity {
    fn new() -> Self {
        Self {
            base: tokio::time::Instant::now(),
            last_inbound_ms: AtomicU64::new(0),
            cancel: CancellationToken::new(),
        }
    }

    fn stamp(&self) {
        let now = u64::try_from(self.base.elapsed().as_millis()).unwrap_or(u64::MAX);
        self.last_inbound_ms.store(now, Ordering::Relaxed);
    }
}

/// Liveness handle for one multiplexed connection; cheap to clone.
///
/// Obtained from [`Opener::activity`] or [`Acceptor::activity`].
#[derive(Clone, Debug)]
pub struct ConnActivity(Arc<Activity>);

impl ConnActivity {
    /// Time since the peer last delivered ANY byte on this connection (or since
    /// the connection was set up, if it never did).
    pub fn inbound_idle(&self) -> Duration {
        let last = Duration::from_millis(self.0.last_inbound_ms.load(Ordering::Relaxed));
        self.0.base.elapsed().saturating_sub(last)
    }

    /// Whether a liveness deadline has been reached. `None` never fires — the
    /// "this peer never promised to talk" case, which must keep the legacy path.
    pub fn reap_due(&self, deadline: Option<Duration>) -> bool {
        deadline.is_some_and(|deadline| self.inbound_idle() >= deadline)
    }

    /// Tear the connection down NOW: every substream ends promptly and the
    /// socket is released. Reserved for liveness trips — a path already proven
    /// dead, whose graceful close would park on a socket that never drains.
    /// Clean exits keep the graceful close. Idempotent.
    pub fn terminate(&self) {
        self.0.cancel.cancel();
    }

    /// Whether [`terminate`](Self::terminate) has been called.
    pub fn is_terminated(&self) -> bool {
        self.0.cancel.is_cancelled()
    }

    /// Whether `other` watches the same connection as `self`.
    pub fn same_connection(&self, other: &ConnActivity) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

/// The socket as the driver sees it: unchanged, except that every read that
/// delivers bytes stamps the connection's [`Activity`].
struct ActivityIo<S> {
    inner: S,
    activity: Arc<Activity>,
}

impl<S: AsyncRead + Unpin> AsyncRead for ActivityIo<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let before = buf.filled().len();
        let polled = Pin::new(&mut self.inner).poll_read(cx, buf);
        if matches!(polled, Poll::Ready(Ok(()))) && buf.filled().len() > before {
            self.activity.stamp();
        }
        polled
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for ActivityIo<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write_vectored(cx, bufs)
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// Readiness marker the substream opener writes immediately after opening.
///
/// `yamux` opens substreams lazily: the peer is not notified until the opener
/// sends its first frame. Forwarded connections must be established before any
/// payload flows (the local service may speak first), so the opener writes this
/// byte to announce the substream, and the acceptor consumes it before splicing.
pub const STREAM_READY: u8 = 0;

/// Generous cap on concurrent substreams. The meaningful bound on proxied
/// connections is enforced by the server's `--max-conns` semaphore; this only
/// keeps `yamux` itself from ever being the limiting factor.
///
/// `yamux` asserts `max_connection_receive_window >= max_num_streams * 256 KiB`
/// (computed even when the window is unbounded). On 32-bit targets that product
/// must stay under `usize::MAX` (~4 GiB), so the cap is lowered there — still
/// far above the default `--max-conns` of 1024.
#[cfg(target_pointer_width = "64")]
const MAX_NUM_STREAMS: usize = 1 << 16;
#[cfg(not(target_pointer_width = "64"))]
const MAX_NUM_STREAMS: usize = 1 << 13;

// Guard against re-introducing the 32-bit overflow: this is exactly the product
// `yamux` multiplies (and would panic on) in its config assertions.
const _: () = assert!(
    MAX_NUM_STREAMS
        .checked_mul(yamux::DEFAULT_CREDIT as usize)
        .is_some(),
    "MAX_NUM_STREAMS * yamux::DEFAULT_CREDIT must not overflow usize on this target",
);

/// Default size of the buffers between `yamux` and the socket, and of the
/// largest data frame `yamux` sends.
///
/// `yamux` writes a 12-byte header and the frame body as two separate writes and
/// allocates one buffer per frame; at its 16 KiB default that is 65 536 frames,
/// 131 072 write syscalls and as many allocations per GiB. MEASURED on a real
/// 0.7 ms link (TLS, musl + mimalloc): relay 2.2 → 3.4 Gbit/s down and
/// 1.9 → 3.6 Gbit/s up at 256 KiB, with unchanged connect/echo latency.
pub const DEFAULT_MUX_BUFFER_SIZE: usize = 256 * 1024;

/// Lower clamp: `yamux`'s own default frame size, i.e. the legacy framing.
const MIN_MUX_BUFFER_SIZE: usize = 16 * 1024;

/// Upper clamp. A peer REJECTS a frame body above 1 MiB (`yamux`'s
/// `MAX_FRAME_BODY_LEN`), so this is a wire limit, not a tuning preference.
const MAX_MUX_BUFFER_SIZE: usize = 1024 * 1024;

/// Buffer and frame size for multiplexed connections.
///
/// Honors `BORE_MUX_BUFFER_SIZE` (raw bytes or a `KiB`/`MiB` style suffix),
/// clamped to `[16 KiB, 1 MiB]`; defaults to [`DEFAULT_MUX_BUFFER_SIZE`].
/// Resolved once per process. Each side sizes only what IT sends and buffers,
/// so the two ends of a connection may differ, and a peer that predates this
/// setting interoperates unchanged. Costs up to twice this value of memory per
/// carrier that has moved bulk data.
pub fn mux_buffer_size() -> usize {
    static SIZE: OnceLock<usize> = OnceLock::new();
    *SIZE.get_or_init(|| resolve_mux_buffer_size(std::env::var("BORE_MUX_BUFFER_SIZE").ok()))
}

fn resolve_mux_buffer_size(raw: Option<String>) -> usize {
    raw.as_deref()
        .and_then(crate::shared::parse_size_bytes)
        .map(|bytes| {
            usize::try_from(bytes)
                .unwrap_or(MAX_MUX_BUFFER_SIZE)
                .clamp(MIN_MUX_BUFFER_SIZE, MAX_MUX_BUFFER_SIZE)
        })
        .unwrap_or(DEFAULT_MUX_BUFFER_SIZE)
}

/// The socket as `yamux` sees it: a buffer on top of the activity-stamping
/// wrapper. The order matters (O-1): [`ActivityIo`] sits BELOW the buffer, so
/// liveness is stamped by bytes that really left the socket, never by a read
/// served from memory.
type MuxIo<S> = BufStream<ActivityIo<S>>;

fn mux_io<S: Transport>(socket: S, activity: &Arc<Activity>) -> Compat<MuxIo<S>> {
    let size = mux_buffer_size();
    BufStream::with_capacity(
        size,
        size,
        ActivityIo {
            inner: socket,
            activity: Arc::clone(activity),
        },
    )
    .compat()
}

/// Inbound substreams the driver holds while the [`Acceptor`]'s channel is
/// full. Past this the newest stream is refused (reset) instead of queued.
const INBOUND_BACKLOG: usize = 256;

fn config() -> Config {
    let mut cfg = Config::default();
    cfg.set_split_send_size(mux_buffer_size());
    // Let each stream's receive window auto-tune to the bandwidth-delay product
    // for throughput; concurrency (and thus total memory) is bounded elsewhere.
    cfg.set_max_connection_receive_window(None);
    cfg.set_max_num_streams(MAX_NUM_STREAMS);
    cfg
}

fn disconnected() -> io::Error {
    io::Error::new(io::ErrorKind::NotConnected, "multiplexer connection closed")
}

/// Handle for opening new outbound substreams. Cheap to clone.
#[derive(Clone)]
pub struct Opener {
    requests: mpsc::Sender<oneshot::Sender<io::Result<Stream>>>,
    /// Keeps the connection's driver alive: a pool that holds only an opener
    /// (the server's `CarrierPool` does exactly that) still owns a connection.
    _alive: ConnRef,
    activity: ConnActivity,
}

impl Opener {
    /// Liveness handle of the connection this opener belongs to.
    pub fn activity(&self) -> ConnActivity {
        self.activity.clone()
    }

    /// Open a new outbound substream to the peer.
    pub async fn open(&self) -> io::Result<Stream> {
        let (tx, rx) = oneshot::channel();
        self.requests.send(tx).await.map_err(|_| disconnected())?;
        rx.await.map_err(|_| disconnected())?
    }
}

/// Any stream usable as a forwarded connection's data path once opened and
/// readiness-marked. Boxed to erase the underlying transport (a yamux
/// substream today; an SSH channel in a later phase).
pub trait Duplex: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Duplex for T {}

/// A boxed, transport-erased forwarded-connection stream.
pub type LinkStream = Box<dyn Duplex>;

/// Opens a fresh channel toward an SSH gateway's registered peer, erasing the
/// `russh` `Handle`/channel-open plumbing behind a plain async call.
///
/// Native `async fn` in a trait isn't dyn-compatible (needed here for
/// `Arc<dyn ChannelOpen>` in [`LinkOpener::Ssh`]) without the `async-trait`
/// crate or nightly; hand-desugaring to a boxed future avoids adding a
/// dependency for one method.
#[cfg(feature = "ssh-gateway")]
pub trait ChannelOpen: Send + Sync {
    /// Open a channel and return it boxed as a [`LinkStream`]. `forward_ip`,
    /// when known, is the originating peer's address — implementors thread
    /// it into the channel-open request itself (SSH has no separate
    /// [`STREAM_READY`] marker to carry it; SSH-sourced links must NOT write
    /// that marker at all, see [`LinkOpener::open_ready`]).
    ///
    /// `caller`, when known, is the proxied connection's full source address.
    /// Unlike `forward_ip` (whose presence is a *wire* signal on the mux path
    /// — Some ⟺ the native client asked for webserver logging — and which
    /// carries the IP only), `caller` exists solely so SSH links can fill the
    /// RFC 4254 `forwarded-tcpip` originator address AND port truthfully,
    /// regardless of any logging option. It never touches the mux wire.
    fn open(
        &self,
        forward_ip: Option<&str>,
        caller: Option<std::net::SocketAddr>,
    ) -> Pin<Box<dyn Future<Output = io::Result<LinkStream>> + Send + '_>>;
}

/// How to open a fresh substream toward a tunnel's registered peer. Wraps the
/// transport so the public/vhost/secret relay paths don't need to know
/// whether the peer connected over the classic yamux mux or an SSH gateway
/// channel. [`CarrierPool`](crate::pool::CarrierPool) stores this instead of
/// a bare [`Opener`].
#[derive(Clone)]
pub enum LinkOpener {
    /// The classic yamux-multiplexed substream opener.
    Mux(Opener),
    /// An SSH gateway forwarded/direct-tcpip channel opener.
    #[cfg(feature = "ssh-gateway")]
    Ssh(Arc<dyn ChannelOpen>),
}

impl LinkOpener {
    /// Open a link without announcing it. Only meaningful for callers that
    /// need to interleave more setup before the peer sees any data (e.g.
    /// picking between a direct and a relayed path and announcing readiness
    /// once on whichever succeeded). Most callers want
    /// [`LinkOpener::open_ready`] instead.
    ///
    /// Note this is NOT a no-op for SSH links: unlike the mux path, an SSH
    /// channel open is itself the peer-visible announcement (there is no
    /// separate marker to skip), so `open` and `open_ready` do the same
    /// amount of work for `LinkOpener::Ssh` — the distinction only matters
    /// for `LinkOpener::Mux`.
    pub async fn open(&self) -> io::Result<LinkStream> {
        match self {
            LinkOpener::Mux(opener) => opener.open().await.map(|s| Box::new(s) as LinkStream),
            #[cfg(feature = "ssh-gateway")]
            LinkOpener::Ssh(opener) => opener.open(None, None).await,
        }
    }

    /// Open a link, announce it (write the STREAM_READY marker with the
    /// optional caller IP for a mux link; thread the caller address into the
    /// channel-open request itself for an SSH link), and return the boxed
    /// stream ready to splice. A failure at any step is reported as one
    /// error so carrier-failover callers can treat it identically to an
    /// open failure.
    ///
    /// SSH links skip the marker (I-4): a stock `ssh` client on the other
    /// end doesn't know about it and would see it as leading garbage on the
    /// forwarded connection.
    ///
    /// `caller` is used only by SSH links (the RFC 4254 originator fields);
    /// the mux wire is governed exclusively by `forward_ip` and stays
    /// byte-identical whether or not `caller` is passed.
    pub async fn open_ready(
        &self,
        forward_ip: Option<&str>,
        caller: Option<std::net::SocketAddr>,
    ) -> io::Result<LinkStream> {
        #[cfg(not(feature = "ssh-gateway"))]
        let _ = caller;
        match self {
            LinkOpener::Mux(opener) => {
                let mut stream = opener.open().await?;
                write_stream_ready(&mut stream, forward_ip).await?;
                stream.flush().await?;
                Ok(Box::new(stream))
            }
            #[cfg(feature = "ssh-gateway")]
            LinkOpener::Ssh(opener) => opener.open(forward_ip, caller).await,
        }
    }
}

/// Handle for accepting inbound substreams opened by the peer.
pub struct Acceptor {
    inbound: mpsc::Receiver<Stream>,
    /// Keeps the connection's driver alive; see [`Liveness`].
    _alive: ConnRef,
    activity: ConnActivity,
}

impl Acceptor {
    /// Liveness handle of the connection this acceptor belongs to.
    pub fn activity(&self) -> ConnActivity {
        self.activity.clone()
    }

    /// Wait for the next inbound substream, or `None` once the connection closes.
    pub async fn accept(&mut self) -> Option<Stream> {
        self.inbound.recv().await
    }
}

/// Start multiplexing as the connection initiator (dialer).
pub fn client<S: Transport>(socket: S) -> (Opener, Acceptor) {
    let activity = Arc::new(Activity::new());
    spawn_driver_inner(
        Connection::new(mux_io(socket, &activity), config(), Mode::Client),
        activity,
        None,
    )
}

/// Start a client connection whose yamux driver belongs to a transfer-link
/// lifecycle scope. The scope is supplied before the driver is spawned, so
/// shutdown can cancel and join the driver just like data-plane child tasks.
pub(crate) fn client_scoped<S: Transport>(
    socket: S,
    scope: Arc<crate::client::ClientScope>,
) -> (Opener, Acceptor) {
    let activity = Arc::new(Activity::new());
    spawn_driver_inner(
        Connection::new(mux_io(socket, &activity), config(), Mode::Client),
        activity,
        Some(scope),
    )
}

/// Start multiplexing as the connection responder (listener).
pub fn server<S: Transport>(socket: S) -> (Opener, Acceptor) {
    let activity = Arc::new(Activity::new());
    spawn_driver_inner(
        Connection::new(mux_io(socket, &activity), config(), Mode::Server),
        activity,
        None,
    )
}

fn spawn_driver_inner<S: Transport>(
    conn: Connection<Compat<MuxIo<S>>>,
    activity: Arc<Activity>,
    scope: Option<Arc<crate::client::ClientScope>>,
) -> (Opener, Acceptor) {
    let (open_tx, open_rx) = mpsc::channel(32);
    let (inbound_tx, inbound_rx) = mpsc::channel(32);
    let liveness: Arc<Liveness> = Arc::default();
    let handle = ConnActivity(Arc::clone(&activity));
    // Both handles are counted BEFORE the driver starts, so the driver can
    // never observe a zero count in the gap between spawning and returning.
    let opener = Opener {
        requests: open_tx,
        _alive: ConnRef::new(&liveness),
        activity: handle.clone(),
    };
    let acceptor = Acceptor {
        inbound: inbound_rx,
        _alive: ConnRef::new(&liveness),
        activity: handle,
    };
    let scope_for_spawn = scope.clone();
    let terminate = activity.cancel.clone();
    let task = async move {
        // `terminate` drops `drive` (and with it the `yamux::Connection`)
        // mid-flight: no graceful close, every substream is closed and woken.
        if let Some(scope) = scope {
            let cancel = scope.token();
            tokio::select! {
                _ = cancel.cancelled() => {}
                _ = terminate.cancelled() => {}
                _ = drive(conn, open_rx, inbound_tx, liveness) => {}
            }
        } else {
            tokio::select! {
                _ = terminate.cancelled() => {}
                _ = drive(conn, open_rx, inbound_tx, liveness) => {}
            }
        }
    };
    // A scoped connection is always registered before the task is started. The
    // legacy branch preserves the detached driver behavior byte-for-byte.
    match scope_for_spawn {
        Some(scope) => {
            let _ = scope.spawn(task);
        }
        None => {
            tokio::spawn(task);
        }
    }
    (opener, acceptor)
}

/// Drive the connection: this is the single owner of the `yamux::Connection`.
///
/// `yamux` only makes progress (for inbound, outbound, and already-open streams)
/// while the connection is polled, and every poll method needs `&mut`. So all of
/// it happens in one task, interleaving outbound-open requests with the inbound
/// driver inside a single `poll_fn`.
///
/// The driver NEVER parks on the `Acceptor`: an inbound substream the acceptor
/// has no room for waits in a local backlog while the connection keeps being
/// polled. Awaiting the channel here would freeze every already-open substream
/// of the connection behind one slow consumer of new ones.
async fn drive<S: AsyncRead + AsyncWrite + Unpin>(
    mut conn: Connection<Compat<S>>,
    mut open_rx: mpsc::Receiver<oneshot::Sender<io::Result<Stream>>>,
    inbound_tx: mpsc::Sender<Stream>,
    liveness: Arc<Liveness>,
) {
    enum Step {
        Inbound(yamux::Stream),
        Opened(Result<yamux::Stream, yamux::ConnectionError>),
        Done,
    }

    // An open request currently being serviced by `poll_new_outbound`.
    let mut pending: Option<oneshot::Sender<io::Result<Stream>>> = None;
    // Stop pulling new open requests once every `Opener` has been dropped, but
    // keep driving the connection for streams that are still alive.
    let mut openers_gone = false;
    let mut inbound = PollSender::new(inbound_tx);
    let mut backlog: VecDeque<Stream> = VecDeque::new();
    // Once the `Acceptor` is gone inbound streams are dropped, but the
    // connection keeps being driven for streams still in flight.
    let mut acceptor_gone = false;

    loop {
        let step = poll_fn(|cx| {
            // Register FIRST, then read the count: the reverse order can miss
            // the wake of a handle dropped between the two.
            liveness.waker.register(cx.waker());
            if liveness.handles.load(Ordering::Acquire) == 0 {
                // No opener, no acceptor, no substream: nothing can ever ask
                // this connection for anything again. Closing here is what
                // makes the peer's own driver reach `Step::Done`, so one side
                // noticing releases the socket at BOTH ends.
                return Poll::Ready(Step::Done);
            }
            while !backlog.is_empty() {
                match inbound.poll_reserve(cx) {
                    Poll::Ready(Ok(())) => {
                        if let Some(stream) = backlog.pop_front() {
                            let _ = inbound.send_item(stream);
                        }
                    }
                    Poll::Ready(Err(_)) => {
                        acceptor_gone = true;
                        backlog.clear();
                    }
                    Poll::Pending => break,
                }
            }
            if pending.is_none() && !openers_gone {
                match open_rx.poll_recv(cx) {
                    Poll::Ready(Some(reply)) => pending = Some(reply),
                    Poll::Ready(None) => openers_gone = true,
                    Poll::Pending => {}
                }
            }
            if pending.is_some() {
                if let Poll::Ready(result) = conn.poll_new_outbound(cx) {
                    return Poll::Ready(Step::Opened(result));
                }
            }
            match conn.poll_next_inbound(cx) {
                Poll::Ready(Some(Ok(stream))) => Poll::Ready(Step::Inbound(stream)),
                Poll::Ready(Some(Err(_)) | None) => Poll::Ready(Step::Done),
                Poll::Pending => Poll::Pending,
            }
        })
        .await;

        match step {
            Step::Opened(result) => {
                if let Some(reply) = pending.take() {
                    let _ = reply.send(
                        result
                            .map(|s| track(s, &liveness))
                            .map_err(io::Error::other),
                    );
                }
            }
            Step::Inbound(stream) => {
                if acceptor_gone {
                    drop(stream);
                } else if backlog.len() >= INBOUND_BACKLOG {
                    debug!("mux inbound backlog full; refusing a new substream");
                    drop(stream);
                } else {
                    // Delivered by the next turn's flush, which is also what
                    // registers the wake-up for a full channel.
                    backlog.push_back(track(stream, &liveness));
                }
            }
            Step::Done => break,
        }
    }

    let _ = poll_fn(|cx| conn.poll_close(cx)).await;
}

/// Hand a raw `yamux` substream to a caller with a [`ConnRef`] attached, so the
/// connection stays alive exactly as long as the substream does.
fn track(stream: yamux::Stream, liveness: &Arc<Liveness>) -> Stream {
    TrackedStream {
        inner: stream,
        _alive: ConnRef::new(liveness),
    }
    .compat()
}

/// Write the STREAM_READY marker with optional caller IP forwarding.
///
/// **Legacy (webserver_log=false):** writes `[0x00]` (BYTE-IDENTICAL to today).
///
/// **Extended (webserver_log=true):** writes `[0x00, ip_len:u8, ip_utf8]` where
/// `ip` is a string like "203.0.113.7:54321" (caller IP:port). If `forward_ip` is
/// `Some("")`, writes `ip_len=0` (server couldn't determine IP). If the IP is >255
/// bytes, truncates to 255.
pub async fn write_stream_ready<W: AsyncWrite + Unpin>(
    w: &mut W,
    forward_ip: Option<&str>,
) -> io::Result<()> {
    match forward_ip {
        None => {
            // Legacy path: write only the STREAM_READY marker.
            w.write_all(&[STREAM_READY]).await?;
        }
        Some(ip) => {
            // Extended path: write marker, length, then IP bytes (capped at 255).
            let ip_bytes = ip.as_bytes();
            let ip_len = (ip_bytes.len().min(255)) as u8;
            w.write_all(&[STREAM_READY]).await?;
            w.write_all(&[ip_len]).await?;
            w.write_all(&ip_bytes[..ip_len as usize]).await?;
        }
    }
    Ok(())
}

/// Read the STREAM_READY marker with optional caller IP.
///
/// **Legacy (expect_ip=false):** reads exactly 1 byte (the marker), validates it
/// is `STREAM_READY`, returns `Ok(None)`. Byte-identical to today's behavior.
///
/// **Extended (expect_ip=true):** reads the marker byte, then reads `ip_len:u8`
/// followed by `ip_len` bytes, returning `Ok(Some(ip_string))`. If `ip_len=0`,
/// returns `Ok(Some(String::new()))` (empty string signals "IP unknown").
///
/// On any I/O error or marker validation failure, returns `Err`.
pub async fn read_stream_ready<R: AsyncRead + Unpin>(
    r: &mut R,
    expect_ip: bool,
) -> io::Result<Option<String>> {
    // Read and validate the marker.
    let mut marker = [0u8; 1];
    r.read_exact(&mut marker).await?;
    if marker[0] != STREAM_READY {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid STREAM_READY marker",
        ));
    }

    if !expect_ip {
        // Legacy path: no IP extension, return None (marker consumed).
        return Ok(None);
    }

    // Extended path: read IP length and IP bytes.
    let mut ip_len = [0u8; 1];
    r.read_exact(&mut ip_len).await?;
    let len = ip_len[0] as usize;

    if len == 0 {
        // IP unknown (server couldn't determine it).
        return Ok(Some(String::new()));
    }

    let mut ip_bytes = vec![0u8; len];
    r.read_exact(&mut ip_bytes).await?;
    let ip_string = String::from_utf8(ip_bytes).map_err(|e| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid UTF-8 in IP: {e}"),
        )
    })?;
    Ok(Some(ip_string))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::{TcpListener, TcpStream};
    use tokio::time::{timeout, Duration};

    // Connection liveness group.
    //
    // These four tests are ONE statement with four faces: a connection stays
    // alive exactly as long as something can still use it, and not one moment
    // longer. The first is the red-check for the measured leak (it times out
    // without `Liveness`); the other three refuse the over-eager fixes that
    // would pass the first one while tearing down live traffic — which is why
    // they are here rather than in a follow-up. Real sockets throughout:
    // `tokio::io::duplex` cannot express "the peer never closes".

    /// A mux connection whose handles are ALL gone has nothing left to do, and
    /// must close rather than park on the socket forever.
    ///
    /// RED-CHECK: with the `Liveness` count removed from `drive()`, this test
    /// times out — the production symptom exactly (one leaked `ESTABLISHED`
    /// control connection per VPN reconnect, at BOTH ends, because both peers
    /// run this same driver and each waits for the other to close first).
    #[tokio::test]
    async fn a_connection_whose_handles_are_all_dropped_closes_itself() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        // The PEER never closes first — it only reports what it observes.
        let peer = tokio::spawn(async move {
            let (sock, _) = listener.accept().await.unwrap();
            let (_opener, mut acceptor) = server(sock);
            acceptor.accept().await.is_none() // None <=> the client closed
        });

        let (opener, acceptor) = client(TcpStream::connect(addr).await.unwrap());
        drop(opener);
        drop(acceptor);

        let observed_close = timeout(Duration::from_secs(5), peer)
            .await
            .expect("client never closed a connection it had finished with")
            .unwrap();
        assert!(observed_close);
    }

    /// The other half of the same invariant, and the reason the obvious fix is
    /// wrong: substreams routinely OUTLIVE the `Opener` (the relay hands a
    /// stream to a task and drops the opener), so "exit when the Opener is
    /// gone" would tear down live traffic.
    #[tokio::test]
    async fn a_connection_with_a_live_substream_keeps_driving() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let peer = tokio::spawn(async move {
            let (sock, _) = listener.accept().await.unwrap();
            let (_o, mut acceptor) = server(sock);
            let mut s = acceptor.accept().await.expect("inbound substream");
            let mut buf = [0u8; 4];
            s.read_exact(&mut buf).await.unwrap();
            s.write_all(b"pong").await.unwrap();
            s.flush().await.unwrap();
        });

        let (opener, acceptor) = client(TcpStream::connect(addr).await.unwrap());
        let mut stream = opener.open().await.unwrap();
        drop(opener); // the ordinary relay shape
        drop(acceptor);

        stream.write_all(b"ping").await.unwrap();
        stream.flush().await.unwrap();
        let mut buf = [0u8; 4];
        timeout(Duration::from_secs(5), stream.read_exact(&mut buf))
            .await
            .expect("the connection was torn down under a live substream")
            .unwrap();
        assert_eq!(&buf, b"pong");
        peer.await.unwrap();
    }

    /// ...and it closes as soon as that last substream goes too. This is the
    /// test that pins the count itself: the two above are also satisfied by
    /// "close when the Opener AND Acceptor are gone", which would fail this one
    /// the other way round (it would close early and the write would fail).
    #[tokio::test]
    async fn a_connection_closes_when_its_last_substream_is_dropped() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        // The peer signals that it has ACCEPTED and READ the substream BEFORE
        // the client drops anything. Without this handshake the test races its
        // own subject: the client's liveness count reaches zero the instant it
        // drops, the driver returns `Step::Done` and closes, and whether the
        // peer surfaced the inbound substream first is pure scheduling.
        // MEASURED: three failures on Apple targets (`aarch64-apple-darwin`
        // twice, `macos-14` once) on commits touching ZERO Rust, every one of
        // them `acceptor.accept()` answering `None` at the `expect` below,
        // while every Linux run passed. The close is the BEHAVIOUR UNDER TEST,
        // so the fix orders the observation -- it must never delay the close,
        // which would be the one change that makes the test stop testing.
        let (read_tx, read_rx) = oneshot::channel();
        let peer = tokio::spawn(async move {
            let (sock, _) = listener.accept().await.unwrap();
            let (_o, mut acceptor) = server(sock);
            let mut s = acceptor.accept().await.expect("inbound substream");
            let mut buf = [0u8; 4];
            s.read_exact(&mut buf).await.unwrap();
            let _ = read_tx.send(());
            // Still open here: the client holds the substream.
            drop(s);
            acceptor.accept().await.is_none()
        });

        let (opener, acceptor) = client(TcpStream::connect(addr).await.unwrap());
        let mut stream = opener.open().await.unwrap();
        stream.write_all(b"ping").await.unwrap();
        stream.flush().await.unwrap();
        read_rx
            .await
            .expect("the peer never accepted and read the substream");
        drop(opener);
        drop(acceptor);
        drop(stream);

        let observed_close = timeout(Duration::from_secs(5), peer)
            .await
            .expect("the connection outlived its last substream")
            .unwrap();
        assert!(observed_close);
    }

    /// An `Opener` on its own keeps the connection: the server's `CarrierPool`
    /// stores exactly that (`LinkOpener::Mux(Opener)`) and opens substreams
    /// through it for the whole life of a tunnel, long after the acceptor that
    /// came with it was dropped.
    #[tokio::test]
    async fn an_opener_alone_keeps_the_connection() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let peer = tokio::spawn(async move {
            let (sock, _) = listener.accept().await.unwrap();
            let (_o, mut acceptor) = server(sock);
            let mut s = acceptor.accept().await.expect("inbound substream");
            let mut buf = [0u8; 4];
            s.read_exact(&mut buf).await.unwrap();
            s.write_all(b"pong").await.unwrap();
            s.flush().await.unwrap();
        });

        let (opener, acceptor) = client(TcpStream::connect(addr).await.unwrap());
        drop(acceptor);
        // A round trip AFTER the acceptor is gone, on a substream opened after
        // it is gone: nothing here would work if dropping it closed the link.
        let mut stream = timeout(Duration::from_secs(5), opener.open())
            .await
            .expect("dropping the Acceptor closed the connection")
            .unwrap();
        stream.write_all(b"ping").await.unwrap();
        stream.flush().await.unwrap();
        let mut buf = [0u8; 4];
        timeout(Duration::from_secs(5), stream.read_exact(&mut buf))
            .await
            .expect("no answer on a substream opened after the Acceptor died")
            .unwrap();
        assert_eq!(&buf, b"pong");
        peer.await.unwrap();
    }

    // Transport activity group (O-1).
    //
    // The liveness deadlines of plan 005 read `ConnActivity`, so these pin the
    // two things they rely on: ANY byte from the peer refreshes it (a data
    // substream as much as a control frame — the property that keeps a busy
    // tunnel from tripping a deadline its heartbeats are queued behind), and
    // `terminate` really releases the connection and every substream on it.

    /// A connected `(client, server)` pair over real loopback sockets.
    async fn activity_pair() -> ((Opener, Acceptor), (Opener, Acceptor)) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let accept = tokio::spawn(async move { listener.accept().await.unwrap().0 });
        let client_side = client(TcpStream::connect(addr).await.unwrap());
        let server_side = server(accept.await.unwrap());
        (client_side, server_side)
    }

    #[tokio::test]
    async fn inbound_idle_grows_while_the_peer_is_silent_and_resets_on_a_frame() {
        let ((c_open, _c_acc), (_s_open, mut s_acc)) = activity_pair().await;
        let activity = s_acc.activity();

        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(
            activity.inbound_idle() >= Duration::from_millis(250),
            "nothing arrived, yet idle reads {:?}",
            activity.inbound_idle()
        );

        // yamux opens lazily: the SYN rides the first data frame.
        let mut stream = c_open.open().await.unwrap();
        stream.write_all(b"x").await.unwrap();
        stream.flush().await.unwrap();
        let _inbound = timeout(Duration::from_secs(5), s_acc.accept())
            .await
            .unwrap()
            .expect("inbound substream");
        assert!(
            activity.inbound_idle() < Duration::from_millis(200),
            "a frame arrived, yet idle reads {:?}",
            activity.inbound_idle()
        );
    }

    #[tokio::test]
    async fn inbound_idle_is_refreshed_by_data_substream_bytes() {
        let ((c_open, _c_acc), (_s_open, mut s_acc)) = activity_pair().await;
        let activity = s_acc.activity();

        let mut tx = c_open.open().await.unwrap();
        tx.write_all(b"x").await.unwrap();
        tx.flush().await.unwrap();
        let mut rx = timeout(Duration::from_secs(5), s_acc.accept())
            .await
            .unwrap()
            .expect("inbound substream");
        let drain = tokio::spawn(async move {
            let mut buf = [0u8; 1024];
            while matches!(rx.read(&mut buf).await, Ok(n) if n > 0) {}
        });

        // Only DATA flows for ~800 ms; idle must stay far below that.
        let mut worst = Duration::ZERO;
        for _ in 0..8 {
            tx.write_all(&[7u8; 512]).await.unwrap();
            tx.flush().await.unwrap();
            tokio::time::sleep(Duration::from_millis(100)).await;
            worst = worst.max(activity.inbound_idle());
        }
        assert!(
            worst < Duration::from_millis(350),
            "data bytes did not refresh the activity stamp (worst idle {worst:?})"
        );

        // And once the data stops, idle grows again.
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert!(activity.inbound_idle() >= Duration::from_millis(300));
        drop(tx);
        drain.abort();
    }

    /// RED-CHECK: without the `terminate` arm in the driver task, the peer's
    /// `accept()` never returns (the client still holds every handle, so the
    /// M-1 count never reaches zero) and this times out.
    #[tokio::test]
    async fn terminate_closes_live_substreams_promptly() {
        let ((c_open, c_acc), (_s_open, mut s_acc)) = activity_pair().await;
        let mut stream = c_open.open().await.unwrap();
        stream.write_all(b"x").await.unwrap();
        stream.flush().await.unwrap();
        let mut inbound = timeout(Duration::from_secs(5), s_acc.accept())
            .await
            .unwrap()
            .expect("inbound substream");
        let mut first = [0u8; 1];
        inbound.read_exact(&mut first).await.unwrap();

        let activity = c_open.activity();
        assert!(!activity.is_terminated());
        activity.terminate();
        activity.terminate(); // idempotent
        assert!(activity.is_terminated());
        assert!(
            c_acc.activity().is_terminated(),
            "one connection, one switch"
        );

        // The local substream ends promptly — never parks.
        let mut buf = [0u8; 8];
        let local = timeout(Duration::from_secs(3), stream.read(&mut buf))
            .await
            .expect("a live substream parked after terminate");
        assert!(!matches!(local, Ok(n) if n > 0));

        // The socket is released, so the PEER sees the connection end too,
        // although the client still holds its opener, acceptor and stream.
        let peer_read = timeout(Duration::from_secs(3), inbound.read(&mut buf))
            .await
            .expect("the peer's substream never ended");
        assert!(!matches!(peer_read, Ok(n) if n > 0));
        let peer_accept = timeout(Duration::from_secs(3), s_acc.accept())
            .await
            .expect("the peer never saw the connection close");
        assert!(peer_accept.is_none());

        // Nothing can be opened on a terminated connection.
        assert!(timeout(Duration::from_secs(3), c_open.open())
            .await
            .expect("open parked on a terminated connection")
            .is_err());
        drop(c_acc);
    }

    #[tokio::test]
    async fn reap_due_none_never_fires() {
        let ((c_open, _c_acc), _server) = activity_pair().await;
        let activity = c_open.activity();
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!activity.reap_due(None));
        assert!(activity.reap_due(Some(Duration::ZERO)));
    }

    #[tokio::test]
    async fn reap_due_fires_at_deadline() {
        let ((c_open, _c_acc), _server) = activity_pair().await;
        let activity = c_open.activity();
        assert!(!activity.reap_due(Some(Duration::from_millis(150))));
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(activity.reap_due(Some(Duration::from_millis(150))));
        assert!(!activity.reap_due(Some(Duration::from_secs(10))));
    }

    #[tokio::test]
    async fn readiness_legacy_plain() {
        // Legacy path: write [0x00], read it back with expect_ip=false.
        let (mut client, mut server) = tokio::io::duplex(64);

        write_stream_ready(&mut client, None).await.unwrap();

        let result = read_stream_ready(&mut server, false).await.unwrap();
        assert_eq!(result, None);
    }

    #[tokio::test]
    async fn readiness_header_roundtrip() {
        // Extended path: write IP, read it back.
        let (mut client, mut server) = tokio::io::duplex(64);

        write_stream_ready(&mut client, Some("203.0.113.7:54321"))
            .await
            .unwrap();

        let result = read_stream_ready(&mut server, true).await.unwrap();
        assert_eq!(result, Some("203.0.113.7:54321".to_string()));
    }

    #[tokio::test]
    async fn readiness_empty_ip() {
        // Empty IP (server couldn't determine it).
        let (mut client, mut server) = tokio::io::duplex(64);

        write_stream_ready(&mut client, Some("")).await.unwrap();

        let result = read_stream_ready(&mut server, true).await.unwrap();
        assert_eq!(result, Some(String::new()));
    }

    #[tokio::test]
    async fn readiness_long_ip_truncated() {
        // IP > 255 bytes is truncated to 255.
        let (mut client, mut server) = tokio::io::duplex(512);

        let long_ip = "x".repeat(300);
        write_stream_ready(&mut client, Some(&long_ip))
            .await
            .unwrap();

        let result = read_stream_ready(&mut server, true).await.unwrap();
        assert_eq!(result.as_ref().unwrap().len(), 255);
        assert_eq!(result.as_ref().unwrap(), &"x".repeat(255));
    }

    #[tokio::test]
    async fn readiness_interop_old_client() {
        // Old client (no webserver_log field) deserializes to false; server writes bare byte.
        // This is implicitly tested by readiness_legacy_plain, but make it explicit:
        // if opts.webserver_log is false, we write None, which produces [0x00].
        let (mut client, mut server) = tokio::io::duplex(64);

        // Simulate server behavior: opts.webserver_log is false, so we write None.
        write_stream_ready(&mut client, None).await.unwrap();

        // Old client reads exactly one byte and should get STREAM_READY.
        let result = read_stream_ready(&mut server, false).await.unwrap();
        assert_eq!(result, None);
    }

    #[tokio::test]
    async fn link_open_ready_writes_single_zero_byte() {
        // Real yamux pair: open a substream through LinkOpener and confirm the
        // peer sees exactly one byte, STREAM_READY, before any payload.
        let (a, b) = tokio::io::duplex(4096);
        let (opener, _client_acceptor) = client(a);
        let (_server_opener, mut server_acceptor) = server(b);

        let link = LinkOpener::Mux(opener);
        // A caller addr never leaks onto the mux wire (SSH-only field).
        let caller = "203.0.113.7:54321".parse().ok();
        let _stream = link.open_ready(None, caller).await.unwrap();

        let mut accepted = server_acceptor.accept().await.expect("substream accepted");
        let mut marker = [0u8; 1];
        accepted.read_exact(&mut marker).await.unwrap();
        assert_eq!(marker[0], STREAM_READY);

        // Nothing else was written yet (no IP header, since forward_ip was None).
        let mut probe = [0u8; 1];
        let n = tokio::time::timeout(std::time::Duration::from_millis(50), async {
            accepted.read(&mut probe).await
        })
        .await;
        assert!(n.is_err(), "no further bytes expected without forward_ip");
    }

    #[cfg(feature = "ssh-gateway")]
    #[tokio::test]
    async fn link_open_ready_ssh_writes_no_marker() {
        // A mock ChannelOpen that hands back one half of an in-memory duplex
        // and records the forward_ip it was asked to thread through, so the
        // test can assert on both without a real russh Handle/session.
        struct MockOpen {
            seen_forward_ip: Arc<std::sync::Mutex<Option<String>>>,
            seen_caller: Arc<std::sync::Mutex<Option<std::net::SocketAddr>>>,
            stream: Arc<std::sync::Mutex<Option<tokio::io::DuplexStream>>>,
        }

        impl ChannelOpen for MockOpen {
            fn open(
                &self,
                forward_ip: Option<&str>,
                caller: Option<std::net::SocketAddr>,
            ) -> Pin<Box<dyn Future<Output = io::Result<LinkStream>> + Send + '_>> {
                *self.seen_forward_ip.lock().unwrap() = forward_ip.map(str::to_string);
                *self.seen_caller.lock().unwrap() = caller;
                let stream = self.stream.lock().unwrap().take().expect("opened once");
                Box::pin(async move { Ok(Box::new(stream) as LinkStream) })
            }
        }

        let (a, b) = tokio::io::duplex(4096);
        let seen_forward_ip = Arc::new(std::sync::Mutex::new(None));
        let seen_caller = Arc::new(std::sync::Mutex::new(None));
        let opener = MockOpen {
            seen_forward_ip: Arc::clone(&seen_forward_ip),
            seen_caller: Arc::clone(&seen_caller),
            stream: Arc::new(std::sync::Mutex::new(Some(a))),
        };

        let caller: std::net::SocketAddr = "203.0.113.7:54321".parse().unwrap();
        let link = LinkOpener::Ssh(Arc::new(opener));
        let mut stream = link
            .open_ready(Some("203.0.113.7"), Some(caller))
            .await
            .unwrap();

        // The caller IP was threaded into the channel-open request itself...
        assert_eq!(
            seen_forward_ip.lock().unwrap().as_deref(),
            Some("203.0.113.7")
        );
        // ...alongside the full caller address (IP AND port, for the RFC 4254
        // originator fields)...
        assert_eq!(*seen_caller.lock().unwrap(), Some(caller));
        // ...and NOT written as a leading STREAM_READY-style marker byte (I-4):
        // whatever the SSH peer sent first arrives untouched.
        let mut b = b;
        b.write_all(b"hello").await.unwrap();
        b.flush().await.unwrap();
        let mut buf = [0u8; 5];
        stream.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"hello");
    }

    /// A visitor that aborts a download closes first (FIN) and goes away: the
    /// relay half-closes the substream, fails to write to the visitor, and drops
    /// the substream while the far end is still writing.
    ///
    /// RED-CHECK: with the registry's `yamux` 0.14.1 (no `crates/yamux` patch)
    /// this times out. The far writer spends its credit and then waits for ever,
    /// holding the origin's socket with its receive buffer full: MEASURED 16 MiB
    /// of kernel memory per aborted download, until the host's TCP stack clamped
    /// every window to 6 KiB (`crates/yamux/PATCH.md`).
    #[tokio::test]
    async fn dropping_a_half_closed_substream_releases_the_peer_writer() {
        let ((opener, _acceptor), (_peer_opener, mut peer_acceptor)) = activity_pair().await;
        let peer = tokio::spawn(async move {
            let mut s = peer_acceptor.accept().await.expect("inbound substream");
            let mut head = Vec::new();
            s.read_to_end(&mut head).await.unwrap(); // up to the FIN
            let chunk = vec![0u8; 64 * 1024];
            loop {
                if let Err(err) = s.write_all(&chunk).await {
                    return (head, err);
                }
            }
        });

        let mut s = opener.open().await.unwrap();
        s.write_all(b"GET").await.unwrap();
        s.shutdown().await.unwrap();
        let mut some = [0u8; 1024];
        s.read_exact(&mut some).await.unwrap(); // the download has begun
        drop(s);

        let (head, _err) = timeout(Duration::from_secs(5), peer)
            .await
            .expect("the peer is still writing to a substream nobody reads")
            .unwrap();
        assert_eq!(head, b"GET");
    }

    /// A substream's window follows its reader on a link of a fraction of a
    /// millisecond too. Credit is taken when the writer is accepted, so what the
    /// writer got in beyond what was read IS the window.
    ///
    /// RED-CHECK: with the registry's `yamux` 0.14.1 the window stays at its
    /// initial 256 KiB here. MEASURED between two VMs 0.3 ms apart, one download:
    /// 1.85 Gbit/s for the first ten seconds of a carrier, 3.0 with the patch.
    #[tokio::test]
    async fn the_window_grows_on_a_sub_millisecond_link() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        const HALF: usize = yamux::DEFAULT_CREDIT as usize / 2;
        let ((opener, _acceptor), (_peer_opener, mut peer_acceptor)) = activity_pair().await;
        let written = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&written);
        let writer = tokio::spawn(async move {
            let mut s = peer_acceptor.accept().await.expect("inbound substream");
            let chunk = vec![0u8; 64 * 1024];
            while let Ok(n) = s.write(&chunk).await {
                count.fetch_add(n, Ordering::Relaxed);
            }
        });
        let mut s = opener.open().await.unwrap();
        s.write_all(b"x").await.unwrap();
        s.flush().await.unwrap();

        // ~1 Gbit/s: half a window per millisecond, which is many round trips of
        // the loopback. A slow machine misses some rounds; it needs only one.
        let mut half = vec![0u8; HALF];
        let mut read = 0;
        for _ in 0..200 {
            let next = std::time::Instant::now() + Duration::from_millis(1);
            s.read_exact(&mut half).await.unwrap();
            read += HALF;
            while std::time::Instant::now() < next {
                tokio::task::yield_now().await;
            }
        }
        // The credit for what was read travels with the next read.
        s.read_exact(&mut half[..1]).await.unwrap();
        read += 1;
        tokio::time::sleep(Duration::from_millis(300)).await; // the writer fills the window
        let window = written.load(Ordering::Relaxed) - read;
        assert!(window > 2 * HALF, "the window is still {window} bytes");
        writer.abort();
    }

    /// The other side of the patch above: the reset travels AFTER the data and
    /// the FIN, so a substream written, half-closed and dropped at once is still
    /// read to the last byte, however late the peer starts reading.
    #[tokio::test]
    async fn a_reset_after_fin_loses_no_data() {
        let ((opener, _acceptor), (_peer_opener, mut peer_acceptor)) = activity_pair().await;
        let mut s = opener.open().await.unwrap();
        let payload: Vec<u8> = (0..200_000u32).map(|i| i as u8).collect();
        s.write_all(&payload).await.unwrap();
        s.shutdown().await.unwrap();
        drop(s);

        let mut peer = peer_acceptor.accept().await.expect("inbound substream");
        tokio::time::sleep(Duration::from_millis(200)).await; // the reset is in by now
        let mut got = Vec::new();
        timeout(Duration::from_secs(5), peer.read_to_end(&mut got))
            .await
            .expect("no end of stream")
            .unwrap();
        assert!(got == payload, "{} of {} bytes", got.len(), payload.len());
    }

    /// A consumer that stops accepting NEW substreams must not freeze the ones
    /// already open on the same connection.
    ///
    /// RED-CHECK: with `inbound_tx.send(..).await` back in `drive()`, the 33rd
    /// unaccepted substream parks the driver and the echo below times out.
    #[tokio::test]
    async fn a_full_accept_queue_does_not_stall_open_substreams() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let peer = tokio::spawn(async move {
            let (sock, _) = listener.accept().await.unwrap();
            let (_opener, mut acceptor) = server(sock);
            // Accept exactly ONE substream, then never look at the queue again.
            let mut first = acceptor.accept().await.expect("first substream");
            let mut buf = [0u8; 4];
            loop {
                if first.read_exact(&mut buf).await.is_err() {
                    break;
                }
                first.write_all(&buf).await.unwrap();
                first.flush().await.unwrap();
            }
            drop(acceptor);
        });

        let (opener, _acceptor) = client(TcpStream::connect(addr).await.unwrap());
        let mut live = opener.open().await.unwrap();
        live.write_all(b"ping").await.unwrap();
        live.flush().await.unwrap();
        let mut buf = [0u8; 4];
        live.read_exact(&mut buf).await.unwrap();

        // Well past the acceptor channel (32): each write announces the stream.
        let mut parked = Vec::new();
        for _ in 0..48 {
            let mut s = opener.open().await.unwrap();
            s.write_all(&[STREAM_READY]).await.unwrap();
            s.flush().await.unwrap();
            parked.push(s);
        }

        live.write_all(b"pong").await.unwrap();
        live.flush().await.unwrap();
        timeout(Duration::from_secs(5), live.read_exact(&mut buf))
            .await
            .expect("an unread accept queue stalled an already-open substream")
            .unwrap();
        assert_eq!(&buf, b"pong");
        drop(live);
        drop(parked);
        drop(opener);
        let _ = timeout(Duration::from_secs(5), peer).await;
    }

    /// The frame size is a WIRE limit at the top (a peer rejects bodies above
    /// 1 MiB) and the legacy framing at the bottom.
    #[test]
    fn mux_buffer_size_is_clamped_to_the_wire_limits() {
        assert_eq!(resolve_mux_buffer_size(None), DEFAULT_MUX_BUFFER_SIZE);
        assert_eq!(
            resolve_mux_buffer_size(Some("garbage".into())),
            DEFAULT_MUX_BUFFER_SIZE
        );
        assert_eq!(resolve_mux_buffer_size(Some("1".into())), 16 * 1024);
        assert_eq!(resolve_mux_buffer_size(Some("64KiB".into())), 64 * 1024);
        assert_eq!(resolve_mux_buffer_size(Some("1GiB".into())), 1024 * 1024);
    }

    /// One frame larger than the default split crosses a connection whose two
    /// ends buffer independently, in both directions, byte for byte.
    #[tokio::test]
    async fn bulk_data_survives_the_buffered_transport() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        const LEN: usize = 3 * 1024 * 1024 + 17;

        let peer = tokio::spawn(async move {
            let (sock, _) = listener.accept().await.unwrap();
            let (_opener, mut acceptor) = server(sock);
            let mut s = acceptor.accept().await.expect("inbound substream");
            let mut data = vec![0u8; LEN];
            s.read_exact(&mut data).await.unwrap();
            s.write_all(&data).await.unwrap();
            s.flush().await.unwrap();
            let mut end = [0u8; 1];
            let _ = s.read(&mut end).await;
        });

        let (opener, _acceptor) = client(TcpStream::connect(addr).await.unwrap());
        let mut stream = opener.open().await.unwrap();
        let sent: Vec<u8> = (0..LEN).map(|i| (i % 251) as u8).collect();
        let mut echoed = vec![0u8; LEN];
        // Write and read concurrently in ONE task (single yamux waker).
        let (mut rd, mut wr) = tokio::io::split(&mut stream);
        let write = async {
            wr.write_all(&sent).await?;
            wr.flush().await
        };
        let read = rd.read_exact(&mut echoed);
        let (w, r) = timeout(Duration::from_secs(20), async { tokio::join!(write, read) })
            .await
            .expect("bulk echo stalled on the buffered transport");
        w.unwrap();
        r.unwrap();
        assert!(echoed == sent, "bulk payload corrupted in transit");
        drop(peer);
    }
}
