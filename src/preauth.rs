//! Bound on control connections that have not identified themselves yet.
//!
//! An accepted connection costs a descriptor and a task before its peer has
//! proved anything. Each phase has its own deadline; this module bounds how
//! many connections can be in those phases at once.
//!
//! At capacity the OLDEST unidentified connection is dropped to make room,
//! never the newest one: a flood of silent peers then evicts itself, while a
//! legitimate peer (identified within a few round trips) is in and out before
//! it becomes the oldest. Refusing newcomers instead would let a few hundred
//! idle sockets lock everyone else out.
//!
//! A connection is identified when it authenticates (bore protocol, SSH) or
//! when its HTTP request head is complete (what it may do afterwards is
//! bounded by `--max-conns` and by each surface's own limits).

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use tokio::sync::oneshot;

/// Smallest capacity used, however tight the descriptor limit is.
const MIN_CAPACITY: usize = crate::fdlimit::PRE_AUTH_FDS as usize;

/// Capacity ceiling when `--max-conns` is smaller than this.
const DEFAULT_CEILING: usize = 1024;

/// How many unidentified connections to hold: the descriptors left once the
/// admitted connections and the rest of the headroom are set aside, at most
/// `max(max_conns, 1024)` so a burst that `--max-conns` would admit is never
/// evicted. `soft_limit` is `None` where there is no descriptor limit to read.
pub(crate) fn capacity(max_conns: usize, soft_limit: Option<u64>) -> usize {
    let ceiling = max_conns.max(DEFAULT_CEILING);
    let Some(soft) = soft_limit else {
        return ceiling;
    };
    let reserved = crate::fdlimit::FD_HEADROOM - crate::fdlimit::PRE_AUTH_FDS;
    let spare = soft.saturating_sub((max_conns as u64).saturating_add(reserved));
    usize::try_from(spare)
        .unwrap_or(usize::MAX)
        .clamp(MIN_CAPACITY, ceiling)
}

#[derive(Default)]
struct Pending {
    next: u64,
    /// Keyed by admission order, so the first entry is the oldest.
    slots: BTreeMap<u64, oneshot::Sender<()>>,
}

/// The set of unidentified connections of one server.
pub(crate) struct Gate {
    capacity: AtomicUsize,
    pending: Mutex<Pending>,
}

/// One connection's slot; released on identification or drop.
pub(crate) struct Ticket {
    gate: Arc<Gate>,
    id: u64,
}

tokio::task_local! {
    static TICKET: Arc<Ticket>;
}

impl Gate {
    pub(crate) fn new(capacity: usize) -> Arc<Self> {
        Arc::new(Self {
            capacity: AtomicUsize::new(capacity),
            pending: Mutex::default(),
        })
    }

    pub(crate) fn set_capacity(&self, capacity: usize) {
        self.capacity.store(capacity.max(1), Ordering::Relaxed);
    }

    fn admit(self: &Arc<Self>) -> (Arc<Ticket>, oneshot::Receiver<()>) {
        let (tx, rx) = oneshot::channel();
        let mut pending = self.pending.lock().unwrap();
        while pending.slots.len() >= self.capacity.load(Ordering::Relaxed) {
            let Some((_, oldest)) = pending.slots.pop_first() else {
                break;
            };
            let _ = oldest.send(());
        }
        let id = pending.next;
        pending.next += 1;
        pending.slots.insert(id, tx);
        drop(pending);
        let ticket = Arc::new(Ticket {
            gate: Arc::clone(self),
            id,
        });
        (ticket, rx)
    }

    /// Admit one connection and drive it. Returns `true` when it was dropped
    /// to make room while still unidentified.
    pub(crate) async fn run(self: &Arc<Self>, connection: impl Future<Output = ()>) -> bool {
        let (ticket, evicted) = self.admit();
        tokio::select! {
            biased;
            // `Err` means the slot was released by identification: the branch
            // is disabled and the connection runs to completion.
            Ok(()) = evicted => true,
            () = TICKET.scope(ticket, connection) => false,
        }
    }
}

impl Ticket {
    /// The peer showed who it is: it no longer counts and cannot be evicted.
    pub(crate) fn identified(&self) {
        self.gate.pending.lock().unwrap().slots.remove(&self.id);
    }
}

impl Drop for Ticket {
    fn drop(&mut self) {
        self.identified();
    }
}

/// The current connection's ticket, for code that completes identification on
/// another task (the SSH session).
pub(crate) fn current() -> Option<Arc<Ticket>> {
    TICKET.try_with(Arc::clone).ok()
}

/// Mark the current connection identified. A no-op outside [`Gate::run`].
pub(crate) fn identified() {
    if let Some(ticket) = current() {
        ticket.identified();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capacity_follows_the_descriptor_room() {
        let reserved = crate::fdlimit::FD_HEADROOM - crate::fdlimit::PRE_AUTH_FDS;
        // Tight limit: the floor, never zero.
        assert_eq!(capacity(1024, Some(1024)), MIN_CAPACITY);
        // Room for more than the floor, less than the ceiling.
        assert_eq!(capacity(512, Some(512 + reserved + 600)), 600);
        // Plenty of room: a burst within `--max-conns` must fit.
        assert_eq!(capacity(4096, Some(1 << 20)), 4096);
        assert_eq!(capacity(64, Some(1 << 20)), DEFAULT_CEILING);
        assert_eq!(capacity(64, None), DEFAULT_CEILING);
    }

    #[tokio::test]
    async fn the_oldest_unidentified_connection_makes_room() {
        let gate = Gate::new(2);
        let run = |identify: bool| {
            let gate = Arc::clone(&gate);
            tokio::spawn(async move {
                gate.run(async {
                    if identify {
                        identified();
                    }
                    std::future::pending::<()>().await;
                })
                .await
            })
        };
        let yield_now = || tokio::time::sleep(std::time::Duration::from_millis(20));

        let known = run(true);
        yield_now().await;
        let first = run(false);
        yield_now().await;
        let second = run(false);
        yield_now().await;
        let third = run(false);
        yield_now().await;

        assert!(
            first.is_finished() && first.await.unwrap(),
            "oldest evicted"
        );
        assert!(!second.is_finished() && !third.is_finished());
        assert!(!known.is_finished(), "an identified connection was evicted");
    }
}
