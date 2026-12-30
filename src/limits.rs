//! `--max-conns` ([`Admission`]), and the caps that keep one tunnel, or one
//! visitor address, from taking all of it. Those are off by default.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv6Addr};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// The way into `--max-conns`.
///
/// Go through it once the connection has shown what it wants (a routed request,
/// an authenticated session), NEVER at accept: until then it belongs to the
/// pre-authentication gate, which drops the oldest silent peer. A permit taken
/// at accept let a few silent sockets on one listener refuse every other tunnel.
#[derive(Clone)]
pub struct Admission {
    permits: Arc<Semaphore>,
    /// The server's `conn_rejections`.
    rejections: Arc<AtomicU64>,
}

impl Admission {
    pub(crate) fn new(permits: Arc<Semaphore>, rejections: Arc<AtomicU64>) -> Self {
        Admission {
            permits,
            rejections,
        }
    }

    /// Take a slot, held until the permit drops, and leave the
    /// pre-authentication gate. `None`, counted, when they are all taken.
    pub(crate) fn admit(&self) -> Option<OwnedSemaphorePermit> {
        let Ok(permit) = Arc::clone(&self.permits).try_acquire_owned() else {
            self.rejections.fetch_add(1, Ordering::Relaxed);
            return None;
        };
        crate::preauth::identified();
        Some(permit)
    }
}

/// The per-tunnel and per-address caps of one server.
#[derive(Default)]
pub struct ConnLimits {
    /// `0` = no cap.
    per_tunnel: AtomicUsize,
    /// `0` = no cap.
    per_ip: AtomicUsize,
    /// Live connections per source, only filled while `per_ip` is set.
    by_ip: Mutex<HashMap<IpAddr, usize>>,
    /// The server's `conn_rejections`.
    rejections: Arc<AtomicU64>,
}

/// One connection counted against its source; released on drop.
pub(crate) struct IpSlot(Option<(Arc<ConnLimits>, IpAddr)>);

/// What a per-address cap counts: an IPv4 address, or an IPv6 `/64` (one host
/// usually holds a whole one).
pub(crate) fn source(ip: IpAddr) -> IpAddr {
    match ip.to_canonical() {
        IpAddr::V6(v6) => {
            let mut groups = v6.segments();
            groups[4..].fill(0);
            IpAddr::V6(Ipv6Addr::from(groups))
        }
        v4 => v4,
    }
}

impl ConnLimits {
    pub(crate) fn new(rejections: Arc<AtomicU64>) -> Arc<Self> {
        Arc::new(Self {
            rejections,
            ..Self::default()
        })
    }

    pub(crate) fn set_per_tunnel(&self, cap: usize) {
        self.per_tunnel.store(cap, Ordering::Relaxed);
    }

    pub(crate) fn set_per_ip(&self, cap: usize) {
        self.per_ip.store(cap, Ordering::Relaxed);
    }

    pub(crate) fn per_tunnel(&self) -> usize {
        self.per_tunnel.load(Ordering::Relaxed)
    }

    pub(crate) fn per_ip(&self) -> usize {
        self.per_ip.load(Ordering::Relaxed)
    }

    /// The cap of a tunnel that asked for `own` itself: the smaller of the
    /// two, `0` meaning none.
    pub(crate) fn tunnel_cap(&self, own: usize) -> usize {
        match (own, self.per_tunnel()) {
            (0, server) => server,
            (own, 0) => own,
            (own, server) => own.min(server),
        }
    }

    /// Count a connection from `ip`, or `None` when that source is at its cap.
    pub(crate) fn try_ip(self: &Arc<Self>, ip: IpAddr) -> Option<IpSlot> {
        let cap = self.per_ip();
        if cap == 0 {
            return Some(IpSlot(None));
        }
        let ip = source(ip);
        let mut by_ip = self.by_ip.lock().unwrap();
        let count = by_ip.entry(ip).or_insert(0);
        if *count >= cap {
            return None;
        }
        *count += 1;
        drop(by_ip);
        Some(IpSlot(Some((Arc::clone(self), ip))))
    }

    /// A connection was refused by one of these caps.
    pub(crate) fn refused(&self) {
        self.rejections.fetch_add(1, Ordering::Relaxed);
    }
}

impl Drop for IpSlot {
    fn drop(&mut self) {
        if let Some((limits, ip)) = &self.0 {
            let mut by_ip = limits.by_ip.lock().unwrap();
            if let Some(count) = by_ip.get_mut(ip) {
                *count -= 1;
                if *count == 0 {
                    by_ip.remove(ip);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(text: &str) -> IpAddr {
        text.parse().unwrap()
    }

    #[test]
    fn a_source_is_an_ipv4_address_or_an_ipv6_slash_64() {
        assert_eq!(source(ip("203.0.113.7")), ip("203.0.113.7"));
        assert_eq!(source(ip("::ffff:203.0.113.7")), ip("203.0.113.7"));
        assert_eq!(source(ip("2001:db8:1:2:aaaa::1")), ip("2001:db8:1:2::"));
        assert_ne!(source(ip("2001:db8:1:2::1")), source(ip("2001:db8:1:3::1")));
    }

    #[test]
    fn slots_are_counted_per_source_and_released() {
        let limits = ConnLimits::new(Arc::default());
        limits.set_per_ip(2);
        let first = limits.try_ip(ip("2001:db8::1")).unwrap();
        let second = limits.try_ip(ip("2001:db8::2")).unwrap();
        assert!(limits.try_ip(ip("2001:db8::3")).is_none());
        let other = limits.try_ip(ip("198.51.100.1")).unwrap();
        drop(first);
        let third = limits.try_ip(ip("2001:db8::3")).unwrap();
        drop((second, third, other));
        assert!(limits.by_ip.lock().unwrap().is_empty(), "entries leak");
    }

    #[test]
    fn nothing_is_tracked_without_a_cap() {
        let limits = ConnLimits::new(Arc::default());
        let _slot = limits.try_ip(ip("203.0.113.7")).unwrap();
        assert!(limits.by_ip.lock().unwrap().is_empty());
        assert_eq!(limits.tunnel_cap(0), 0);
        assert_eq!(limits.tunnel_cap(8), 8);
        limits.set_per_tunnel(4);
        assert_eq!(limits.tunnel_cap(0), 4);
        assert_eq!(limits.tunnel_cap(8), 4);
        assert_eq!(limits.tunnel_cap(2), 2);
    }
}
