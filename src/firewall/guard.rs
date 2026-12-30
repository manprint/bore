//! Cutting a connection short when the rules stop allowing it, at no cost while
//! they do.

use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll, Wake, Waker};

use futures_util::task::AtomicWaker;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

/// Run `connection` until it ends or `revoked` resolves, which gives `None`.
/// Without a firewall there is no `revoked`, and nothing is added.
pub(crate) fn during<F: Future>(
    revoked: Option<impl Future<Output = ()> + Send + 'static>,
    connection: F,
) -> During<F> {
    During {
        connection,
        revoked: revoked.map(Quiet::new),
    }
}

pin_project_lite::pin_project! {
    /// See [`during`]. Not an `async fn`: that would keep a second copy of
    /// `connection`, which is the whole state of a tunnel.
    pub(crate) struct During<F> {
        #[pin]
        connection: F,
        revoked: Option<Quiet>,
    }
}

impl<F: Future> Future for During<F> {
    type Output = Option<F::Output>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.project();
        if let Poll::Ready(result) = this.connection.poll(cx) {
            return Poll::Ready(Some(result));
        }
        match this.revoked {
            Some(revoked) => Pin::new(revoked).poll(cx).map(|()| None),
            None => Poll::Pending,
        }
    }
}

/// A future next to a busy one: polled only when it is its own turn, and not
/// every time the other one moves. Waiting for a change of the rules takes a
/// lock that every connection shares.
struct Quiet {
    future: Pin<Box<dyn Future<Output = ()> + Send>>,
    bell: Arc<Bell>,
}

struct Bell {
    rung: AtomicBool,
    task: AtomicWaker,
}

impl Wake for Bell {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.rung.store(true, Ordering::Release);
        self.task.wake();
    }
}

impl Quiet {
    fn new(future: impl Future<Output = ()> + Send + 'static) -> Self {
        Quiet {
            future: Box::pin(future),
            bell: Arc::new(Bell {
                rung: AtomicBool::new(true),
                task: AtomicWaker::new(),
            }),
        }
    }
}

impl Future for Quiet {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        // Before looking at the bell, or a ring in between would be lost.
        self.bell.task.register(cx.waker());
        if !self.bell.rung.load(Ordering::Acquire) {
            return Poll::Pending;
        }
        self.bell.rung.store(false, Ordering::Release);
        let waker = Waker::from(self.bell.clone());
        self.future.as_mut().poll(&mut Context::from_waker(&waker))
    }
}

/// A stream that fails once its owner is no longer allowed: for the ones that
/// change hands, where [`during`] cannot follow them.
pub(crate) struct Guarded<S> {
    stream: S,
    /// `None` when it has resolved.
    revoked: Option<Quiet>,
}

impl<S> Guarded<S> {
    pub(crate) fn new(stream: S, revoked: impl Future<Output = ()> + Send + 'static) -> Self {
        Guarded {
            stream,
            revoked: Some(Quiet::new(revoked)),
        }
    }

    fn check(&mut self, cx: &mut Context<'_>) -> io::Result<()> {
        if let Some(revoked) = &mut self.revoked {
            if Pin::new(revoked).poll(cx).is_pending() {
                return Ok(());
            }
            self.revoked = None;
        }
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "no longer allowed by the firewall",
        ))
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for Guarded<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        self.check(cx)?;
        Pin::new(&mut self.stream).poll_read(cx, buf)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Guarded<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.check(cx)?;
        Pin::new(&mut self.stream).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.check(cx)?;
        Pin::new(&mut self.stream).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;
    use std::time::Duration;

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::sync::{oneshot, watch};

    use super::*;

    /// A future that counts how often it is polled.
    fn counted(
        inner: impl Future<Output = ()> + Send + 'static,
    ) -> (Arc<AtomicUsize>, impl Future<Output = ()> + Send + 'static) {
        let polls = Arc::new(AtomicUsize::new(0));
        let mut inner = Box::pin(inner);
        let counter = polls.clone();
        let future = std::future::poll_fn(move |cx| {
            counter.fetch_add(1, Ordering::Relaxed);
            inner.as_mut().poll(cx)
        });
        (polls, future)
    }

    #[tokio::test]
    async fn a_connection_ends_by_itself_or_with_its_permission() {
        let done = during(Some(std::future::pending()), async { 7 }).await;
        assert_eq!(done, Some(7));
        let unwatched = during(None::<std::future::Pending<()>>, async { 7 }).await;
        assert_eq!(unwatched, Some(7));
        let (revoke, revoked) = oneshot::channel::<()>();
        let connection = tokio::spawn(during(
            Some(async move { drop(revoked.await) }),
            std::future::pending::<()>(),
        ));
        tokio::task::yield_now().await;
        revoke.send(()).unwrap();
        assert_eq!(connection.await.unwrap(), None);
    }

    /// The traffic of a connection does not poll what waits for the rules.
    #[tokio::test]
    async fn waiting_costs_nothing_while_data_flows() {
        let (polls, revoked) = counted(std::future::pending());
        let busy = async {
            for _ in 0..1000 {
                tokio::task::yield_now().await;
            }
        };
        assert!(during(Some(revoked), busy).await.is_some());
        assert_eq!(polls.load(Ordering::Relaxed), 1);
    }

    /// Whatever the moment of the change, and whichever thread makes it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn no_change_is_ever_missed() {
        for round in 0..2000u32 {
            let rules = watch::Sender::new(0);
            let mut seen = rules.subscribe();
            let revoked = async move { drop(seen.wait_for(|value| *value == 2).await) };
            let connection = tokio::spawn(during(Some(revoked), async move {
                for _ in 0..round % 7 {
                    tokio::task::yield_now().await;
                }
                std::future::pending::<()>().await
            }));
            let sender = tokio::spawn(async move {
                rules.send_replace(1);
                rules.send_replace(2);
                rules
            });
            let ended = tokio::time::timeout(Duration::from_secs(10), connection).await;
            assert_eq!(ended.expect("missed").unwrap(), None);
            drop(sender.await);
        }
    }

    #[tokio::test]
    async fn a_guarded_stream_fails_wherever_it_has_gone() {
        let (near, mut far) = tokio::io::duplex(64);
        let (revoke, revoked) = oneshot::channel::<()>();
        let mut stream = Guarded::new(near, async move { drop(revoked.await) });
        stream.write_all(b"hello").await.unwrap();
        let mut buf = [0; 5];
        far.read_exact(&mut buf).await.unwrap();
        // Parked on a read in another task.
        let reader = tokio::spawn(async move {
            let error = stream.read(&mut [0; 8]).await.unwrap_err();
            (stream, error)
        });
        tokio::task::yield_now().await;
        revoke.send(()).unwrap();
        let (mut stream, error) = reader.await.unwrap();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert!(stream.write_all(b"x").await.is_err());
        assert!(stream.flush().await.is_err());
        // It can still be closed.
        stream.shutdown().await.unwrap();
    }
}
