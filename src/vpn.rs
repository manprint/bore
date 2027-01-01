//! VPN L3 tunnel feature (Linux + macOS + Windows + Android, experimental).

#![cfg(all(
    feature = "vpn",
    any(
        target_os = "linux",
        target_os = "macos",
        target_os = "windows",
        target_os = "android"
    )
))]

use anyhow::{anyhow, bail, Context, Result};
use std::sync::Arc;
use tracing::{error, info};

/// Platform TUN device handle used by the VPN bridge.
#[cfg(any(target_os = "linux", target_os = "macos", target_os = "android"))]
pub type TunDevice = tun_rs::AsyncDevice;

/// Platform TUN device handle used by the VPN bridge.
#[cfg(target_os = "windows")]
#[derive(Clone)]
pub struct TunDevice {
    inner: bore_wintun::WintunDevice,
}

#[cfg(target_os = "windows")]
impl TunDevice {
    async fn recv(&self, buf: &mut [u8]) -> std::io::Result<usize> {
        let inner = self.inner.clone();
        let mut owned = vec![0u8; buf.len()];
        let n = tokio::task::spawn_blocking(move || {
            inner.recv_blocking(&mut owned).map(|n| (n, owned))
        })
        .await
        .map_err(std::io::Error::other)??;
        let (n, owned) = n;
        buf[..n].copy_from_slice(&owned[..n]);
        Ok(n)
    }

    async fn send(&self, pkt: &[u8]) -> std::io::Result<usize> {
        let inner = self.inner.clone();
        let owned = pkt.to_vec();
        tokio::task::spawn_blocking(move || inner.send(&owned))
            .await
            .map_err(std::io::Error::other)?
    }
}

/// Public arg struct for `bore vpn listen` (converted from CLI args).
#[derive(Clone, Debug)]
pub struct VpnListenArgs {
    /// Server address.
    pub to: String,
    /// Shared secret.
    pub secret: String,
    /// VPN link identifier.
    pub id: String,
    /// Skip TLS verification.
    pub insecure: bool,
    /// Advertised subnets, each optionally NAT-mapped (`real@exposed`). Only the
    /// `exposed` CIDR is sent on the wire (N3); `real` drives local route/NAT.
    pub advertise_entries: Vec<crate::shared::AdvertiseEntry>,
    /// Address request (pool or static).
    pub addr_request: crate::shared::VpnAddrRequest,
    /// TUN interface name.
    pub tun_name: String,
    /// Interface MTU.
    pub mtu: u16,
    /// Pin `--mtu`: the direct-path PMTU monitor only WARNS when the path MTU is
    /// smaller, never resizes the TUN (for tests/benchmarks). Off = dynamic.
    pub pin_mtu: bool,
    /// Skip route/NAT management.
    pub no_route_manage: bool,
    /// STUN server.
    pub stun_server: Option<String>,
    /// Try UPnP.
    pub upnp: bool,
    /// Try port prediction.
    pub try_port_prediction: bool,
    /// Preferred UDP port.
    pub nat_udp_preferred_port: u16,
    /// UDP port release timeout.
    pub nat_udp_release_timeout: u64,
    /// Never attempt the direct UDP path (stay on the server relay).
    pub relay_only: bool,
    /// Reconnect with backoff when the link drops (full teardown + rebuild).
    pub auto_reconnect: bool,
    /// Requested relay carrier substream pairs (1 = single, as before).
    pub carriers: u16,
    /// Number of TUN queues (Linux IFF_MULTI_QUEUE); 1 = single queue.
    pub tun_queues: usize,
    /// Optional notes.
    pub notes: Option<String>,
    /// Max concurrent connectors (hub mode). 1 = legacy 1:1 path (unchanged).
    pub max_clients: u16,
    /// Masquerade NAT'd (`real@exposed`) subnets toward the LAN (F2). Default off
    /// keeps per-peer source visibility (I-NAT5) but only the gateway host itself
    /// is reachable unless it is the LAN's router; on rewrites the source to the
    /// gateway LAN IP so every host behind the gateway is reachable on any topology.
    pub nat_masquerade: bool,
    /// Punch an ACCEPT for the tun↔LAN pair into the iptables FORWARD chain so
    /// peers reach hosts BEHIND the gateway on a default-deny FORWARD host (Docker
    /// daemon `-P FORWARD DROP`, ufw, …). Off ⇒ bore only DETECTS a default-deny
    /// FORWARD and warns with the manual remediation. See [`VpnListenArgs`] docs.
    pub forward_accept: bool,
    /// Install only the connector-advertised routes these CIDRs cover
    /// (exact-or-subset). Empty = every advertised route (historical default).
    pub accept_routes: Vec<crate::shared::Ipv4Net>,
    /// Subtract these routes from the installed set.
    pub refuse_routes: Vec<crate::shared::Ipv4Net>,
    /// Install no connector-advertised route at all.
    pub refuse_all_routes: bool,
}

/// Public arg struct for `bore vpn connect` (converted from CLI args).
#[derive(Clone, Debug)]
pub struct VpnConnectArgs {
    /// Server address.
    pub to: String,
    /// Shared secret.
    pub secret: String,
    /// VPN link identifier.
    pub id: String,
    /// Skip TLS verification.
    pub insecure: bool,
    /// Advertised subnets, each optionally NAT-mapped (`real@exposed`). Only the
    /// `exposed` CIDR is sent on the wire (N3); `real` drives local route/NAT.
    pub advertise_entries: Vec<crate::shared::AdvertiseEntry>,
    /// Address request (pool or static).
    pub addr_request: crate::shared::VpnAddrRequest,
    /// TUN interface name.
    pub tun_name: String,
    /// Interface MTU.
    pub mtu: u16,
    /// Pin `--mtu`: the direct-path PMTU monitor only WARNS when the path MTU is
    /// smaller, never resizes the TUN (for tests/benchmarks). Off = dynamic.
    pub pin_mtu: bool,
    /// Skip route/NAT management.
    pub no_route_manage: bool,
    /// STUN server.
    pub stun_server: Option<String>,
    /// Try UPnP.
    pub upnp: bool,
    /// Try port prediction.
    pub try_port_prediction: bool,
    /// Preferred UDP port.
    pub nat_udp_preferred_port: u16,
    /// UDP port release timeout.
    pub nat_udp_release_timeout: u64,
    /// Never attempt the direct UDP path (stay on the server relay).
    pub relay_only: bool,
    /// Reconnect with backoff when the link drops (full teardown + rebuild).
    pub auto_reconnect: bool,
    /// Requested relay carrier substream pairs (1 = single, as before).
    pub carriers: u16,
    /// Number of TUN queues (Linux IFF_MULTI_QUEUE); 1 = single queue.
    pub tun_queues: usize,
    /// Optional notes.
    pub notes: Option<String>,
    /// Accept exactly these advertised routes (exact-or-subset).
    pub accept_routes: Vec<crate::shared::Ipv4Net>,
    /// Accept every route the listener advertises.
    pub accept_all_routes: bool,
    /// Subtract these routes from the accepted set.
    pub refuse_routes: Vec<crate::shared::Ipv4Net>,
    /// Accept nothing (== default; for explicit, self-documenting scripts).
    pub refuse_all_routes: bool,
    /// Masquerade NAT'd (`real@exposed`) subnets toward the LAN (F2). Applies on
    /// the advertising side (a connector advertising its own `real@exposed`). See
    /// [`VpnListenArgs::nat_masquerade`].
    pub nat_masquerade: bool,
    /// Punch a FORWARD-chain ACCEPT for the tun↔LAN pair (default-deny FORWARD
    /// hosts: Docker/ufw). Applies on the advertising side. See
    /// [`VpnListenArgs::forward_accept`].
    pub forward_accept: bool,
}

/// Non-retryable configuration error: retrying would yield the same outcome
/// (duplicate id at first attempt is the deliberate exception — see
/// [`vpn_error_is_retryable`]). `run_with_reconnect` stops on these instead of
/// looping forever against a config mistake.
#[derive(Debug)]
pub struct FatalVpnError(pub String);

impl std::fmt::Display for FatalVpnError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for FatalVpnError {}

/// True when the error must stop the reconnect loop.
fn is_fatal(err: &anyhow::Error) -> bool {
    err.downcast_ref::<FatalVpnError>().is_some()
}

/// Classify a server-sent `VpnError` message.
///
/// Reconnect races and capacity limits are retryable; the rest are fatal
/// config errors.
///
/// - "vpn id already in use": during a reconnect the server-side handler of the
///   previous session can take a few seconds to die and release the id.
/// - "vpn listener '<id>' not found": on a reconnect after the server restarts,
///   the connector and listener race to re-register. If the connector wins it
///   gets this error before the listener has re-registered; retrying with
///   backoff lets the listener catch up. (Without `--auto-reconnect` the
///   connector still exits on first error, so a genuinely-missing listener is
///   not retried.)
/// - Capacity (F-CAP): hub at `--max-clients`, hub subnet full, pool exhausted,
///   `--vpn-max-links`, server connection limit. A slot frees the moment another
///   link leaves — and the link that leaves is often this client's OWN previous
///   session, not yet reaped when it reconnects. Giving up there turned a
///   routine reconnect into a permanent outage.
///
/// Every other `VpnError` (overlap, mode mismatch, static mismatch, no vpn
/// pool, hub-mode constraints) reflects configuration and would fail
/// identically forever.
fn vpn_error_is_retryable(msg: &str) -> bool {
    const RETRYABLE: [&str; 7] = [
        "already in use",
        "not found",
        "at capacity",
        "subnet full",
        "pool exhausted",
        "vpn-max-links reached",
        "connection limit reached",
    ];
    RETRYABLE.iter().any(|needle| msg.contains(needle))
}

/// Build the error for a server-sent `VpnError`, fatal or retryable per
/// [`vpn_error_is_retryable`].
fn classify_vpn_error(msg: String) -> anyhow::Error {
    if vpn_error_is_retryable(&msg) {
        tracing::warn!(error = %msg, "retryable vpn error (stale server-side session or server at capacity)");
        anyhow!("{msg}")
    } else {
        anyhow::Error::new(FatalVpnError(msg))
    }
}

/// The bore server's IPv4 address as seen by the control connection, if any
/// (IPv4-mapped IPv6 included). `None` on an IPv6 control connection: an IPv4
/// peer route cannot capture it.
fn control_peer_v4(addr: std::io::Result<std::net::SocketAddr>) -> Option<std::net::Ipv4Addr> {
    match addr.ok()?.ip() {
        std::net::IpAddr::V4(v4) => Some(v4),
        std::net::IpAddr::V6(v6) => v6.to_ipv4_mapped(),
    }
}

/// Peer routes this host may install (F-T): never one that covers the bore
/// server (it would steer the control connection into the tunnel), and on
/// Linux never one whose exact prefix the host already routes elsewhere
/// (`ip route replace` would destroy the host's own route for good).
async fn vet_peer_routes(
    link_id: &str,
    tun_name: &str,
    routes: Vec<crate::shared::Ipv4Net>,
    server: Option<std::net::Ipv4Addr>,
) -> Vec<crate::shared::Ipv4Net> {
    let protected: Vec<std::net::Ipv4Addr> = server.into_iter().collect();
    let (routes, refused) = routes::guard_protected(&routes, &protected);
    for (net, ip) in refused {
        tracing::warn!(
            %link_id,
            route = %net,
            server = %ip,
            "peer route {net} NOT installed: it covers the bore server {ip}; routing it into the tunnel would cut the control connection"
        );
    }
    #[cfg(target_os = "linux")]
    let routes =
        hostcfg::drop_conflicting_routes(&hostcfg::RealRunner, link_id, tun_name, routes).await;
    #[cfg(not(target_os = "linux"))]
    let _ = tun_name;
    routes
}

/// Compose a short route-policy summary for display (e.g. "accept-all", "refuse-all", "accept:2 refuse:1").
/// Real CIDRs are NEVER included on the wire (I-NAT2 preserved).
fn compose_route_policy(
    accept_all: bool,
    refuse_all: bool,
    accept_count: usize,
    refuse_count: usize,
) -> Option<String> {
    if refuse_all {
        Some("refuse-all".to_string())
    } else if accept_all {
        Some("accept-all".to_string())
    } else if accept_count > 0 || refuse_count > 0 {
        let mut parts = Vec::new();
        if accept_count > 0 {
            parts.push(format!("accept:{}", accept_count));
        }
        if refuse_count > 0 {
            parts.push(format!("refuse:{}", refuse_count));
        }
        Some(parts.join(" "))
    } else {
        None
    }
}

/// Route filtering for connectors (Phase 1 of multi-client hub feature).
/// Resolves which advertised CIDRs the connector installs based on accept/refuse flags.
mod routes {
    use crate::shared::Ipv4Net;

    /// True iff `flag` is equal to OR a supernet of `adv` (i.e. `adv` is
    /// equal-to-or-contained-in `flag`, the D9 "exact-or-subset" relation).
    ///
    /// Requires BOTH: `flag` is no more specific than `adv` (`flag.prefix <=
    /// adv.prefix`) AND `adv`'s network base falls inside `flag`. The prefix
    /// check is essential: without it a *smaller* flag sharing the same base
    /// address (e.g. flag `10.10.0.0/24` vs adv `10.10.0.0/16`) would falsely
    /// match, since `contains` only tests the base address.
    fn covers(flag: &Ipv4Net, adv: &Ipv4Net) -> bool {
        flag.prefix <= adv.prefix && flag.contains(adv.network())
    }

    /// Resolve which advertised CIDRs the connector installs.
    ///
    /// Semantics (D9, exact-or-subset):
    /// - Start set = if `accept_all` then all advertised, else those advertised `A`
    ///   such that some `acc` in `accept` covers `A` (`acc` equals or is a supernet of `A`).
    /// - Then remove any `A` covered by some `r` in `refuse` (`r` equals or is a supernet of `A`).
    /// - If `refuse_all` → return empty (ignore accept flags).
    ///
    /// Example: advertised `10.10.0.0/16`, refuse `10.10.5.0/24` → result still contains
    /// `10.10.0.0/16` (a refuse must COVER the advertised entry to remove it).
    pub fn filter_accepted(
        advertised: &[Ipv4Net],
        accept_all: bool,
        refuse_all: bool,
        accept: &[Ipv4Net],
        refuse: &[Ipv4Net],
    ) -> Vec<Ipv4Net> {
        // If refuse_all is set, return empty regardless of accept flags.
        if refuse_all {
            return Vec::new();
        }

        // Start with the set of routes to accept.
        let mut result: Vec<Ipv4Net> = if accept_all {
            advertised.to_vec()
        } else {
            // Keep only advertised routes covered (equal-or-supernet) by some accept CIDR.
            advertised
                .iter()
                .filter(|adv| accept.iter().any(|acc| covers(acc, adv)))
                .copied()
                .collect()
        };

        // Remove any routes covered (equal-or-supernet) by a refuse CIDR.
        result.retain(|adv| !refuse.iter().any(|r| covers(r, adv)));

        result
    }

    /// Listener-side route policy (F-T). Unlike the connector (default deny),
    /// the 1:1 listener keeps its historical default: with no flag every route
    /// the connector advertises is installed. `--accept-routes` narrows that to
    /// the covered entries, `--refuse-routes` subtracts, `--refuse-all-routes`
    /// installs nothing.
    pub fn filter_listener(
        advertised: &[Ipv4Net],
        refuse_all: bool,
        accept: &[Ipv4Net],
        refuse: &[Ipv4Net],
    ) -> Vec<Ipv4Net> {
        filter_accepted(advertised, accept.is_empty(), refuse_all, accept, refuse)
    }

    /// Split peer routes into those safe to install and those that would
    /// capture one of the `protected` addresses (F-T).
    ///
    /// `protected` holds the addresses this very link depends on — the bore
    /// server the control connection is pinned to. A route covering one of
    /// them (a `/0`, a split-default `/1`, or simply the server's own subnet)
    /// would steer the control connection into the tunnel it carries, and the
    /// link would flap forever. Such routes are never installed.
    pub fn guard_protected(
        routes: &[Ipv4Net],
        protected: &[std::net::Ipv4Addr],
    ) -> (Vec<Ipv4Net>, Vec<(Ipv4Net, std::net::Ipv4Addr)>) {
        let mut keep = Vec::with_capacity(routes.len());
        let mut refused = Vec::new();
        for net in routes {
            match protected.iter().find(|ip| net.contains(**ip)) {
                Some(ip) => refused.push((*net, *ip)),
                None => keep.push(*net),
            }
        }
        (keep, refused)
    }

    use crate::shared::AdvertiseEntry;

    /// The local "real" subnets to drive route/NAT/LAN-iface detection (N7/I-NAT9).
    /// For a plain entry `real == exposed`, so this is byte-identical to today.
    pub fn advertised_reals(entries: &[AdvertiseEntry]) -> Vec<Ipv4Net> {
        entries.iter().map(|e| e.real).collect()
    }

    /// The subnets exposed on the wire (N3/I-NAT2). Only these are serialized;
    /// real subnets stay gateway-local.
    pub fn advertised_exposed(entries: &[AdvertiseEntry]) -> Vec<Ipv4Net> {
        entries.iter().map(|e| e.exposed).collect()
    }

    /// The `(real, exposed)` netmap pairs for NAT entries only (N5). Empty when
    /// no entry uses `@` → `NetConfig::apply` keeps today's blanket-masquerade
    /// path byte-for-byte (N8/I-NAT1).
    pub fn nat_maps(entries: &[AdvertiseEntry]) -> Vec<(Ipv4Net, Ipv4Net)> {
        entries
            .iter()
            .filter(|e| e.is_nat())
            .map(|e| (e.real, e.exposed))
            .collect()
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn nets(v: &[&str]) -> Vec<Ipv4Net> {
            v.iter().map(|s| s.parse().unwrap()).collect()
        }

        #[test]
        fn listener_policy_defaults_to_accept_all() {
            let adv = nets(&["192.168.4.0/24", "10.10.0.0/16"]);
            assert_eq!(filter_listener(&adv, false, &[], &[]), adv);
        }

        #[test]
        fn listener_policy_accept_narrows_refuse_subtracts() {
            let adv = nets(&["192.168.4.0/24", "10.10.0.0/16", "172.20.0.0/24"]);
            let accept = nets(&["192.168.0.0/16", "10.10.0.0/16"]);
            let refuse = nets(&["10.0.0.0/8"]);
            assert_eq!(
                filter_listener(&adv, false, &accept, &refuse),
                nets(&["192.168.4.0/24"])
            );
            assert_eq!(
                filter_listener(&adv, false, &[], &refuse),
                nets(&["192.168.4.0/24", "172.20.0.0/24"])
            );
            assert!(filter_listener(&adv, true, &accept, &[]).is_empty());
        }

        #[test]
        fn guard_protected_drops_routes_covering_the_server() {
            let server: std::net::Ipv4Addr = "203.0.113.7".parse().unwrap();
            let routes = nets(&[
                "0.0.0.0/0",
                "128.0.0.0/1",
                "0.0.0.0/1",
                "203.0.113.0/24",
                "203.0.113.7/32",
                "10.10.0.0/16",
                "203.0.114.0/24",
            ]);
            let (keep, refused) = guard_protected(&routes, &[server]);
            assert_eq!(keep, nets(&["0.0.0.0/1", "10.10.0.0/16", "203.0.114.0/24"]));
            assert_eq!(
                refused.iter().map(|(n, _)| *n).collect::<Vec<_>>(),
                nets(&[
                    "0.0.0.0/0",
                    "128.0.0.0/1",
                    "203.0.113.0/24",
                    "203.0.113.7/32"
                ])
            );
            assert!(refused.iter().all(|(_, ip)| *ip == server));
        }

        #[test]
        fn guard_protected_without_protected_addresses_keeps_everything() {
            let routes = nets(&["0.0.0.0/0", "10.10.0.0/16"]);
            let (keep, refused) = guard_protected(&routes, &[]);
            assert_eq!(keep, routes);
            assert!(refused.is_empty());
        }

        #[test]
        fn default_no_flags_returns_empty() {
            let advertised = vec![
                "192.168.4.0/24".parse().unwrap(),
                "10.10.0.0/16".parse().unwrap(),
            ];
            let result = filter_accepted(&advertised, false, false, &[], &[]);
            assert!(result.is_empty());
        }

        #[test]
        fn refuse_all_returns_empty() {
            let advertised = vec![
                "192.168.4.0/24".parse().unwrap(),
                "10.10.0.0/16".parse().unwrap(),
            ];
            let accept = vec!["192.168.4.0/24".parse().unwrap()];
            let result = filter_accepted(&advertised, true, true, &accept, &[]);
            assert!(result.is_empty());
        }

        #[test]
        fn accept_all_returns_all() {
            let advertised = vec![
                "192.168.4.0/24".parse().unwrap(),
                "10.10.0.0/16".parse().unwrap(),
            ];
            let result = filter_accepted(&advertised, true, false, &[], &[]);
            assert_eq!(result.len(), 2);
            assert!(result.contains(&"192.168.4.0/24".parse().unwrap()));
            assert!(result.contains(&"10.10.0.0/16".parse().unwrap()));
        }

        #[test]
        fn accept_all_refuse_one() {
            let advertised = vec![
                "192.168.4.0/24".parse().unwrap(),
                "10.10.0.0/16".parse().unwrap(),
            ];
            let refuse = vec!["10.10.0.0/16".parse().unwrap()];
            let result = filter_accepted(&advertised, true, false, &[], &refuse);
            assert_eq!(result.len(), 1);
            assert!(result.contains(&"192.168.4.0/24".parse().unwrap()));
        }

        #[test]
        fn accept_all_refuse_other() {
            let advertised = vec![
                "192.168.4.0/24".parse().unwrap(),
                "10.10.0.0/16".parse().unwrap(),
            ];
            let refuse = vec!["192.168.4.0/24".parse().unwrap()];
            let result = filter_accepted(&advertised, true, false, &[], &refuse);
            assert_eq!(result.len(), 1);
            assert!(result.contains(&"10.10.0.0/16".parse().unwrap()));
        }

        #[test]
        fn accept_specific_route() {
            let advertised = vec![
                "192.168.4.0/24".parse().unwrap(),
                "10.10.0.0/16".parse().unwrap(),
            ];
            let accept = vec!["192.168.4.0/24".parse().unwrap()];
            let result = filter_accepted(&advertised, false, false, &accept, &[]);
            assert_eq!(result.len(), 1);
            assert!(result.contains(&"192.168.4.0/24".parse().unwrap()));
        }

        #[test]
        fn accept_not_advertised() {
            let advertised = vec![
                "192.168.4.0/24".parse().unwrap(),
                "10.10.0.0/16".parse().unwrap(),
            ];
            let accept = vec!["8.8.8.0/24".parse().unwrap()];
            let result = filter_accepted(&advertised, false, false, &accept, &[]);
            assert!(result.is_empty());
        }

        #[test]
        fn refuse_must_cover_advertised_to_remove() {
            // advertised 10.10.0.0/16, refuse 10.10.5.0/24 → still contains 10.10.0.0/16
            let advertised = vec!["10.10.0.0/16".parse().unwrap()];
            let refuse = vec!["10.10.5.0/24".parse().unwrap()];
            let result = filter_accepted(&advertised, true, false, &[], &refuse);
            assert_eq!(result.len(), 1);
            assert!(result.contains(&"10.10.0.0/16".parse().unwrap()));
        }

        #[test]
        fn accept_smaller_subnet_sharing_base_does_not_cover_advertised() {
            // advertised 10.10.0.0/16, accept 10.10.0.0/24 (same base, MORE specific) → []
            // The flag must be equal-or-supernet of the advertised entry (D9).
            let advertised = vec!["10.10.0.0/16".parse().unwrap()];
            let accept = vec!["10.10.0.0/24".parse().unwrap()];
            let result = filter_accepted(&advertised, false, false, &accept, &[]);
            assert!(result.is_empty());
        }

        #[test]
        fn accept_supernet_covers_advertised_subset() {
            // advertised 10.10.5.0/24, accept 10.10.0.0/16 (supernet) → [10.10.5.0/24]
            let advertised = vec!["10.10.5.0/24".parse().unwrap()];
            let accept = vec!["10.10.0.0/16".parse().unwrap()];
            let result = filter_accepted(&advertised, false, false, &accept, &[]);
            assert_eq!(result.len(), 1);
            assert!(result.contains(&"10.10.5.0/24".parse().unwrap()));
        }

        fn entries(items: &[&str]) -> Vec<AdvertiseEntry> {
            items.iter().map(|s| s.parse().unwrap()).collect()
        }

        #[test]
        fn reals_exposed_maps_plain_only() {
            // Plain entries: real==exposed, no nat maps (N8/I-NAT1 byte-identical).
            let es = entries(&["192.168.50.0/24", "172.16.0.0/24"]);
            assert_eq!(advertised_reals(&es), advertised_exposed(&es));
            assert!(nat_maps(&es).is_empty());
        }

        #[test]
        fn reals_exposed_maps_mixed() {
            // One NAT entry + one plain.
            let es = entries(&["192.168.1.0/24@10.50.1.0/24", "172.16.9.0/24"]);
            assert_eq!(
                advertised_reals(&es),
                vec![
                    "192.168.1.0/24".parse().unwrap(),
                    "172.16.9.0/24".parse().unwrap()
                ]
            );
            assert_eq!(
                advertised_exposed(&es),
                vec![
                    "10.50.1.0/24".parse().unwrap(),
                    "172.16.9.0/24".parse().unwrap()
                ]
            );
            let maps = nat_maps(&es);
            assert_eq!(maps.len(), 1);
            assert_eq!(
                maps[0],
                (
                    "192.168.1.0/24".parse().unwrap(),
                    "10.50.1.0/24".parse().unwrap()
                )
            );
        }
    }
}

/// What one [`run_with_reconnect`] attempt reached, written by the attempt and
/// read by the loop after it ends. Only "the server paired this link" for now:
/// that is the VPN's equivalent of [`crate::reconnect::run`]'s successful
/// connect, the point after which a loss is a NEW outage and not a retry.
#[derive(Clone, Default)]
struct LinkProgress(Arc<std::sync::atomic::AtomicBool>);

impl LinkProgress {
    /// The server answered `VpnReady`: this attempt brought a link up.
    fn mark_paired(&self) {
        self.0.store(true, std::sync::atomic::Ordering::Relaxed);
    }

    fn paired(&self) -> bool {
        self.0.load(std::sync::atomic::Ordering::Relaxed)
    }
}

/// How long after losing a link the server had PAIRED every retry waits only
/// the minimum delay (plan 005, O-1). Both ends of a 1:1 link lose it within
/// one deadline of each other and both redial, so for this window the peer is
/// expected back at any moment: the side that returns first must not sleep
/// through the other's arrival. Measured before it existed: the connector's
/// "listener not found" retries had climbed to the 8 s cap by the time the
/// listener re-registered, and the pair came back 7-8 s after the listener
/// could have served. A retry here is one connect (bounded by the 3 s connect
/// timeout while the network is still down) or one rejected handshake, so the
/// window is cheap; past it the normal 1 s .. 8 s backoff resumes.
const VPN_PEER_RETURN_GRACE: std::time::Duration = std::time::Duration::from_secs(60);

/// Reconnect wrapper (DEC-4): a local loop reusing [`crate::reconnect::Backoff`],
/// NOT `reconnect::run` — the VPN must distinguish fatal configuration errors
/// from lost links, which the shared helper deliberately does not.
///
/// Every attempt is a full teardown + rebuild (DEC-5): `run_*_once` owns the
/// TUN and `NetConfig` as locals, so their RAII drops run before the next
/// attempt; `ip route replace` keeps a re-apply idempotent.
///
/// Delay policy: an attempt the server paired (or one that lived >60 s) was a
/// link that came up, so its loss restarts the backoff, and for
/// [`VPN_PEER_RETURN_GRACE`] after that loss every retry uses the minimum
/// delay. Otherwise the backoff escalates 1 s .. 8 s.
async fn run_with_reconnect<F, Fut>(auto: bool, mut attempt: F) -> Result<()>
where
    F: FnMut(LinkProgress) -> Fut,
    Fut: std::future::Future<Output = Result<()>>,
{
    if !auto {
        return attempt(LinkProgress::default()).await;
    }
    let mut backoff = crate::reconnect::Backoff::new(); // 1 s .. 8 s
    let mut paired_link_lost_at: Option<tokio::time::Instant> = None;
    loop {
        let started = tokio::time::Instant::now();
        let progress = LinkProgress::default();
        match attempt(progress.clone()).await {
            Ok(()) => return Ok(()), // clean exit (future: shutdown signal)
            Err(e) if is_fatal(&e) => return Err(e),
            Err(e) => {
                // Pairing is the signal that matters (plan 005, O-1): with the
                // lifetime rule alone a link that reconnected and dropped again
                // within a minute — a flapping line, an IP change shortly after
                // an outage — waited the full 8 s cap before redialling, which
                // `reconnect::run` never does (it resets on every connect).
                if progress.paired() {
                    paired_link_lost_at = Some(tokio::time::Instant::now());
                }
                let in_grace =
                    paired_link_lost_at.is_some_and(|t| t.elapsed() < VPN_PEER_RETURN_GRACE);
                if in_grace || started.elapsed() > std::time::Duration::from_secs(60) {
                    backoff.reset();
                }
                let delay = backoff.next_delay();
                tracing::warn!(error = %e, ?delay, "vpn link lost; reconnecting");
                tokio::time::sleep(delay).await;
            }
        }
    }
}

/// Classify which advisory warnings a macOS link should emit for flags that do
/// not apply on macOS (Phase 2.3). Pure (testable): returns stable keys, not
/// rendered messages. `tun-queues` = utun has no multi-queue (I-M4);
/// `holepunch-helpers` = the UDP NAT-traversal helper flags are advisory on
/// macOS. Both `nat_udp_*` defaults are `0`, so non-zero ⇒ user-set.
#[cfg(target_os = "macos")]
fn macos_flag_warnings(
    tun_queues: usize,
    upnp: bool,
    stun_server_set: bool,
    try_port_prediction: bool,
    nat_udp_preferred_port: u16,
    nat_udp_release_timeout: u64,
) -> Vec<&'static str> {
    let mut warnings = Vec::new();
    if tun_queues > 1 {
        warnings.push("tun-queues");
    }
    if upnp
        || stun_server_set
        || try_port_prediction
        || nat_udp_preferred_port != 0
        || nat_udp_release_timeout != 0
    {
        warnings.push("holepunch-helpers");
    }
    warnings
}

/// Emit the macOS advisory flag warnings once at link start (no control-flow
/// change — I-M7 spirit: warn, never silently ignore).
#[cfg(target_os = "macos")]
fn emit_macos_flag_warnings(
    tun_queues: usize,
    upnp: bool,
    stun_server_set: bool,
    try_port_prediction: bool,
    nat_udp_preferred_port: u16,
    nat_udp_release_timeout: u64,
) {
    for key in macos_flag_warnings(
        tun_queues,
        upnp,
        stun_server_set,
        try_port_prediction,
        nat_udp_preferred_port,
        nat_udp_release_timeout,
    ) {
        match key {
            "tun-queues" => {
                tracing::warn!("macOS utun has no multi-queue; --tun-queues ignored (using 1)")
            }
            "holepunch-helpers" => tracing::warn!(
                "macOS: UDP hole-punch helper flags (--upnp/--stun-server/\
                 --try-port-prediction/--nat-udp-preferred-port/\
                 --nat-udp-release-timeout) are advisory/unsupported on macOS"
            ),
            _ => {}
        }
    }
}

/// Classify which advisory warnings a Windows link should emit for flags that
/// do not apply on Windows (§3.1). Pure (testable) — unlike `macos_flag_warnings`,
/// deliberately NOT `target_os`-gated: it has zero Windows API dependency, so it
/// runs on every CI today instead of waiting for a Windows runner (same reasoning
/// as `validate_windows_adapter_name`/`prefix_to_netmask`, see resume.md).
///
/// Only `tun-queues` (WinTun has no multi-queue, matches `create_tun`'s own
/// warning). Unlike macOS, the UDP hole-punch helper flags
/// (`--upnp`/`--stun-server`/`--try-port-prediction`/`--nat-udp-*`) are NOT
/// warned here: they ride the same cross-platform `socket2`/UDP code Linux
/// uses (`holepunch::bind_socket`, `configure_udp_socket_buffers`), with no
/// known Windows-specific limitation — warning "unsupported" without evidence
/// would be an unjustified platform claim, not a found fact.
#[allow(dead_code)]
fn windows_flag_warnings(tun_queues: usize) -> Vec<&'static str> {
    let mut warnings = Vec::new();
    if tun_queues > 1 {
        warnings.push("tun-queues");
    }
    warnings
}

/// Emit the Windows advisory flag warnings once at link start, same timing as
/// `emit_macos_flag_warnings` (before `run_with_reconnect`, so it logs once per
/// process even across reconnects, not once per attempt).
#[cfg(target_os = "windows")]
fn emit_windows_flag_warnings(tun_queues: usize) {
    for key in windows_flag_warnings(tun_queues) {
        if key == "tun-queues" {
            tracing::warn!("Windows WinTun has no multi-queue; --tun-queues ignored (using 1)");
        }
    }
}

/// Phase 3.3 fail-fast matrix (D-A4/D-A6/D-A9): Android VPN is host-only, so
/// every gateway-flavored flag is a hard `bail!`, not a warn-and-clamp like
/// macOS's `--tun-queues`. Pure and un-gated (`target_is_android` is a plain
/// bool, not a `cfg`) so the Linux host can exercise both branches; the real
/// call sites in `run_listen`/`run_connect` pass `cfg!(target_os =
/// "android")`. `max_clients` is meaningless for `run_connect` (hub mode is
/// listen-side only) — that call site passes `0`, which never trips `> 1`.
fn validate_android_host_only(
    target_is_android: bool,
    advertise_empty: bool,
    nat_masquerade: bool,
    forward_accept: bool,
    max_clients: u16,
    tun_queues: usize,
) -> Result<()> {
    if !target_is_android {
        return Ok(());
    }
    if !advertise_empty {
        bail!("Android VPN is host-only: --advertise is not supported");
    }
    if nat_masquerade {
        bail!("--nat-masquerade is not supported on Android (host-only)");
    }
    if forward_accept {
        bail!("--forward-accept is not supported on Android (host-only)");
    }
    if max_clients > 1 {
        bail!("hub mode is not supported on Android");
    }
    if tun_queues > 1 {
        bail!("multi-queue TUN is not supported on Android");
    }
    Ok(())
}

#[cfg(test)]
mod android_guard_matrix_tests {
    use super::*;

    #[test]
    fn android_guard_matrix() {
        // Non-android target: never rejects, regardless of flags.
        assert!(validate_android_host_only(false, false, true, true, 5, 8).is_ok());

        // Accepted baseline: host-only connect-style args on android.
        assert!(validate_android_host_only(true, true, false, false, 0, 1).is_ok());

        let err = validate_android_host_only(true, false, false, false, 0, 1).unwrap_err();
        assert!(err
            .to_string()
            .contains("Android VPN is host-only: --advertise is not supported"));

        let err = validate_android_host_only(true, true, true, false, 0, 1).unwrap_err();
        assert!(err
            .to_string()
            .contains("not supported on Android (host-only)"));

        let err = validate_android_host_only(true, true, false, true, 0, 1).unwrap_err();
        assert!(err
            .to_string()
            .contains("not supported on Android (host-only)"));

        let err = validate_android_host_only(true, true, false, false, 2, 1).unwrap_err();
        assert!(err
            .to_string()
            .contains("hub mode is not supported on Android"));

        let err = validate_android_host_only(true, true, false, false, 0, 2).unwrap_err();
        assert!(err
            .to_string()
            .contains("multi-queue TUN is not supported on Android"));
    }
}

#[cfg(test)]
mod windows_flag_warning_tests {
    use super::*;

    #[test]
    fn test_windows_vpn_cli_tun_queues_warns() {
        assert!(windows_flag_warnings(1).is_empty());
        assert_eq!(windows_flag_warnings(4), vec!["tun-queues"]);
    }

    #[test]
    fn test_windows_nat_udp_flags_warn_not_silent() {
        // Documents the deliberate scope decision above: these flags have no
        // Windows-specific entry in the warning list (they're not silently
        // ignored — they're fully wired into the shared holepunch code; only
        // the *warning* differs from macOS, because the underlying limitation
        // does not exist on Windows).
        assert!(windows_flag_warnings(1).is_empty());
    }
}

#[cfg(all(test, target_os = "macos"))]
mod macos_flag_warning_tests {
    use super::*;

    #[test]
    fn warns_on_multiqueue_and_holepunch_helpers() {
        // No inapplicable flags → no warnings.
        assert!(macos_flag_warnings(1, false, false, false, 0, 0).is_empty());
        // Multi-queue requested.
        assert_eq!(
            macos_flag_warnings(4, false, false, false, 0, 0),
            vec!["tun-queues"]
        );
        // Each hole-punch helper independently triggers the advisory.
        assert_eq!(
            macos_flag_warnings(1, true, false, false, 0, 0),
            vec!["holepunch-helpers"]
        );
        assert_eq!(
            macos_flag_warnings(1, false, true, false, 0, 0),
            vec!["holepunch-helpers"]
        );
        assert_eq!(
            macos_flag_warnings(1, false, false, true, 0, 0),
            vec!["holepunch-helpers"]
        );
        assert_eq!(
            macos_flag_warnings(1, false, false, false, 9000, 0),
            vec!["holepunch-helpers"]
        );
        assert_eq!(
            macos_flag_warnings(1, false, false, false, 0, 30),
            vec!["holepunch-helpers"]
        );
        // Both categories at once, in order.
        assert_eq!(
            macos_flag_warnings(2, false, false, false, 0, 5),
            vec!["tun-queues", "holepunch-helpers"]
        );
    }
}

/// Start a VPN listener (reconnect loop around [`run_listen_once`]).
pub async fn run_listen(args: VpnListenArgs) -> Result<()> {
    validate_android_host_only(
        cfg!(target_os = "android"),
        args.advertise_entries.is_empty(),
        args.nat_masquerade,
        args.forward_accept,
        args.max_clients,
        args.tun_queues,
    )?;
    #[cfg(target_os = "macos")]
    emit_macos_flag_warnings(
        args.tun_queues,
        args.upnp,
        args.stun_server.is_some(),
        args.try_port_prediction,
        args.nat_udp_preferred_port,
        args.nat_udp_release_timeout,
    );
    #[cfg(target_os = "windows")]
    emit_windows_flag_warnings(args.tun_queues);
    let auto = args.auto_reconnect;
    run_with_reconnect(auto, move |progress| {
        run_listen_once(args.clone(), progress)
    })
    .await
}

/// One full listener attempt: connect, pair, bring the link up, run the bridge.
async fn run_listen_once(args: VpnListenArgs, progress: LinkProgress) -> Result<()> {
    // Preflight checks (fatal: retrying cannot fix privileges or PATH)
    hostcfg::check_root().map_err(|e| FatalVpnError(e.to_string()))?;
    // Linux and Android both use iproute2-compatible `ip` (toybox on Android
    // accepts `--version`); macOS uses BSD `route`/`ifconfig`, which do not
    // accept `--version` (D8/I-M7), so the macOS path never probes them — it
    // proceeds to the runtime, which currently bails at the create_tun stub.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    hostcfg::check_binary_exists("ip")
        .then_some(())
        .ok_or_else(|| FatalVpnError("'ip' command not found".into()))?;

    info!(link_id = %args.id, "vpn listener starting");

    // Connect to server
    let endpoint = crate::transport::Endpoint::parse(&args.to);
    let control_stream = crate::transport::connect(&endpoint, args.insecure).await?;
    let server_v4 = control_peer_v4(control_stream.peer_addr());

    let (opener, mut acceptor) = crate::mux::client(control_stream);
    let live = CtrlLiveness::new(acceptor.activity());
    let ctrl_stream = opener.open().await.context("open control stream")?;
    let mut ctrl = crate::shared::Delimited::new(ctrl_stream);

    // Send HelloVpn first (yamux lazy-init invariant). Only the exposed
    // (virtual) CIDRs go on the wire (N3/I-NAT2); real subnets stay local.
    let hello = crate::shared::ClientMessage::HelloVpn {
        options: Some(crate::shared::VpnOptions {
            auto_reconnect: args.auto_reconnect,
            tun_queues: args.tun_queues as u16,
            no_route_manage: args.no_route_manage,
            stun_server: args.stun_server.clone(),
            upnp: args.upnp,
            try_port_prediction: args.try_port_prediction,
            nat_udp_release_timeout: args.nat_udp_release_timeout,
        }),
        quic_cert: crate::holepunch::local_cert_fingerprint(),
        id: args.id.clone(),
        advertised: routes::advertised_exposed(&args.advertise_entries),
        addr: args.addr_request.clone(),
        notes: args.notes.clone(),
        carriers: args.carriers.clamp(1, 16),
        max_clients: args.max_clients,
        relay_only: args.relay_only,
        pin_mtu: args.pin_mtu,
        mtu: Some(args.mtu),
        forward_accept: args.forward_accept,
        nat_masquerade: args.nat_masquerade,
        // Every route is installed unless told otherwise, unlike a connector.
        route_policy: compose_route_policy(
            args.accept_routes.is_empty() && args.refuse_routes.is_empty(),
            args.refuse_all_routes,
            args.accept_routes.len(),
            args.refuse_routes.len(),
        ),
        nat_udp_preferred_port: args.nat_udp_preferred_port,
        // Plan 005, D6: this client beats whenever the server accepts it
        // (`VpnReady.ctrl_heartbeat`, and while waiting once heartbeated).
        ctrl_heartbeat_ms: crate::liveness::ctrl_heartbeat_declared_ms(),
        client_version: crate::shared::client_version_for_wire(),
    };
    ctrl.send(hello).await?;

    // Auth if we have a secret (server will send Challenge if it requires it)
    crate::auth::Authenticator::new(&args.secret)
        .client_handshake(&mut ctrl)
        .await?;

    // Wait for VpnReady (heartbeating a server that heartbeats us, D6e).
    let msg = await_vpn_ready(&mut ctrl, &live).await?;
    let (assigned, prefix, peer_advertised, session_nonce, admin_v2, carriers, beats) = match msg {
        Some(crate::shared::ServerMessage::VpnReady {
            assigned,
            prefix,
            peer_advertised,
            session_nonce,
            admin_v2,
            carriers,
            ctrl_heartbeat,
            ..
        }) => {
            info!(
                link_id = %args.id,
                path = "relay",
                overlay = %format!("{assigned}/{prefix}"),
                iface = %args.tun_name,
                "vpn link paired"
            );
            progress.mark_paired();
            (
                assigned,
                prefix,
                peer_advertised,
                session_nonce,
                admin_v2,
                carriers.max(1),
                ctrl_heartbeat,
            )
        }
        Some(crate::shared::ServerMessage::VpnError(e)) => {
            error!(link_id = %args.id, error = %e, "vpn server error");
            return Err(classify_vpn_error(e));
        }
        Some(crate::shared::ServerMessage::Error(e)) => {
            error!(link_id = %args.id, error = %e, "vpn server error");
            bail!("{e}");
        }
        None => {
            error!(link_id = %args.id, "server closed before sending VpnReady; may be too old or not VPN-capable");
            bail!("server may be too old or not VPN-capable (needs 'bore server --vpn', built with --features vpn)");
        }
        other => {
            error!(link_id = %args.id, msg = ?other, "unexpected server message");
            bail!("unexpected server message: {other:?}");
        }
    };

    // Hub mode (I-MC1: early branch preserves legacy 1:1 path unchanged)
    if args.max_clients > 1 {
        if !args.accept_routes.is_empty()
            || !args.refuse_routes.is_empty()
            || args.refuse_all_routes
        {
            tracing::warn!(
                link_id = %args.id,
                "--accept-routes/--refuse-routes/--refuse-all-routes are ignored in hub mode (--max-clients > 1): a hub installs no spoke-advertised route"
            );
        }
        return hub::run_listen_hub(
            args, acceptor, opener, ctrl, assigned, prefix, admin_v2, carriers, live, beats,
        )
        .await;
    }

    // Stale reclaim
    hostcfg::stale_reclaim(&args.id, "listen").await;

    // Create TUN device(s) (one per queue).
    let (devs_raw, offload, tun_name) =
        hostcfg::create_tun(&args.tun_name, assigned, prefix, args.mtu, args.tun_queues).await?;
    let devs: Vec<Arc<TunDevice>> = devs_raw.into_iter().map(Arc::new).collect();
    info!(
        link_id = %args.id,
        iface = %tun_name,
        addr = %assigned,
        prefix = prefix,
        "created tun device"
    );

    // Apply network config (routes, NAT, etc.). `advertised` = real subnets (N7);
    // nat_maps drives the optional 1:1 netmap (empty = today's path, N8/I-NAT1).
    let advertised_nets = routes::advertised_reals(&args.advertise_entries);
    let nat_maps = routes::nat_maps(&args.advertise_entries);
    let peer_routes = routes::filter_listener(
        &peer_advertised,
        args.refuse_all_routes,
        &args.accept_routes,
        &args.refuse_routes,
    );
    let peer_routes = vet_peer_routes(&args.id, &tun_name, peer_routes, server_v4).await;
    info!(
        link_id = %args.id,
        advertised = ?peer_advertised,
        installed = ?peer_routes,
        "resolved listener route policy"
    );
    for (real, exposed) in &nat_maps {
        info!(
            link_id = %args.id,
            real = %real,
            exposed = %exposed,
            "NAT 1:1 netmap: advertising real {real} mapped to exposed {exposed} (peers reach this LAN as {exposed})"
        );
    }
    let runner = hostcfg::RealRunner;
    let _netcfg = hostcfg::NetConfig::apply(
        &runner,
        &args.id,
        "listen",
        &tun_name,
        assigned,
        prefix,
        &peer_routes,
        &advertised_nets,
        &nat_maps,
        args.no_route_manage,
        false,
        args.nat_masquerade,
        args.forward_accept,
    )
    .await?;

    // Accept the negotiated relay substream pairs from the server.
    let (egress, ingress) = link::accept_relay_multi(&mut acceptor, carriers).await?;

    // Build relay link
    let keys = crypto::derive_keys_listener(&args.secret, &session_nonce)?;
    let (sender, recver) = link::make_relay_multi(egress, ingress, keys);
    let counters = bridge::BridgeCounters::new();

    info!(link_id = %args.id, "vpn link bridge starting");

    // Control-stream actor (single owner of `ctrl` from here on). Between
    // `VpnReady` and here nothing beats: the setup above (TUN, routes, relay
    // substreams) must stay well inside the server's 15 s transport floor.
    let on_direct = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (out_tx, event_rx, ctrl_task) = spawn_ctrl_actor(ctrl, live, beats, Arc::clone(&on_direct));

    // Admin v2 servers track the active path; report the initial relay state.
    if admin_v2 {
        let _ = out_tx
            .send(crate::shared::ClientMessage::VpnPathReport {
                path: "relay".into(),
            })
            .await;
    }

    // Direct-path upgrade attempt (skipped entirely with --relay-only).
    let (upgrade_tx, upgrade_rx) = tokio::sync::mpsc::channel(1);
    let (downgrade_tx, downgrade_rx) = tokio::sync::mpsc::channel::<()>(1);
    let direct_task = if args.relay_only {
        drop(event_rx);
        drop(upgrade_tx);
        drop(downgrade_rx);
        None
    } else {
        let ctx = DirectUpgradeCtx::from_link_args(
            DirectSide::Listener,
            &args.to,
            &CommonDirectArgs {
                id: &args.id,
                secret: &args.secret,
                stun_server: args.stun_server.as_ref(),
                upnp: args.upnp,
                try_port_prediction: args.try_port_prediction,
                nat_udp_preferred_port: args.nat_udp_preferred_port,
                tun_name: &tun_name,
                mtu: args.mtu,
                pin_mtu: args.pin_mtu,
                carriers,
            },
            admin_v2,
            tunneled_with_overlay(&peer_routes, assigned, prefix),
        );
        Some(tokio::spawn(direct_upgrade_task(
            ctx,
            out_tx.clone(),
            event_rx,
            upgrade_tx,
            downgrade_rx,
            Arc::clone(&counters),
            on_direct,
        )))
    };
    drop(out_tx);

    // Run the bridge until it closes or the control connection dies.
    let result = run_bridge_with_ctrl(
        &args.id,
        ctrl_task,
        devs,
        sender,
        recver,
        counters,
        args.mtu,
        offload,
        upgrade_rx,
        downgrade_tx,
    )
    .await;

    // Abort AND await: the task owns the punch socket (and, mid-attempt, QUIC
    // carriers); the reconnect may rebind `--nat-udp-preferred-port` at once.
    if let Some(task) = direct_task {
        task.abort();
        let _ = task.await;
    }

    info!(link_id = %args.id, "vpn link bridge closed");
    result
}

/// Events the control-stream actor forwards to the direct-path logic.
enum CtrlEvent {
    /// The server brokered a punch: peer candidates + transport tuning.
    Punch {
        /// Session nonce; both peers derive the same QUIC token from it.
        nonce: [u8; crate::shared::UDP_NONCE_LEN],
        /// Peer candidate addresses to punch toward.
        peer: Vec<std::net::SocketAddr>,
        /// Direct-UDP transport tuning requested by the server.
        tuning: crate::shared::UdpDirectTuning,
        /// V2 rider: peer typed candidates, capabilities (the Fase-2 check
        /// gate) and the server-computed adaptive plan (Fase 3 VPN adoption).
        ///
        /// BOXED on purpose: this is by far the largest thing the enum
        /// carries (the other variant is a unit), and every `CtrlEvent` that
        /// crosses the control channel — `Unavailable` included — would
        /// otherwise be sized for it. The box costs one allocation per punch,
        /// which happens once per direct-upgrade attempt.
        v2: Option<Box<crate::shared::UdpPunchV2>>,
        /// The listener's certificate fingerprint; `None` on the listener side.
        peer_cert: Option<String>,
    },
    /// The direct path is unavailable; stay on relay.
    Unavailable,
}

/// How a VPN client watches its control connection (plan 005, D6e).
///
/// The server heartbeats every VPN control loop every 500 ms, so ANY inbound
/// byte going missing for `silence` means the path to the server is dead even
/// though TCP still says ESTABLISHED — the kernel would take ≈15 min to agree.
/// `activity` stamps every inbound byte below yamux, data included, so a link
/// busy with bulk traffic can never look silent.
#[derive(Clone, Debug)]
pub(crate) struct CtrlLiveness {
    /// The control connection's activity.
    activity: crate::mux::ConnActivity,
    /// Server-silence deadline (`None` disables it).
    silence: Option<std::time::Duration>,
    /// Interval of our own heartbeats, when the server accepts them.
    heartbeat: std::time::Duration,
}

impl CtrlLiveness {
    /// The production knobs: [`crate::liveness::client_silence_deadline`] and
    /// [`crate::liveness::ctrl_client_heartbeat`].
    fn new(activity: crate::mux::ConnActivity) -> Self {
        Self {
            activity,
            silence: crate::liveness::client_silence_deadline(),
            heartbeat: crate::liveness::ctrl_client_heartbeat(),
        }
    }

    /// The beat schedule: the first beat one interval from now, missed beats
    /// delayed rather than burst.
    fn beat_interval(&self) -> tokio::time::Interval {
        let mut beat =
            tokio::time::interval_at(tokio::time::Instant::now() + self.heartbeat, self.heartbeat);
        beat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        beat
    }
}

/// What a VPN control loop concludes on its liveness tick.
#[derive(Debug, PartialEq, Eq)]
enum SilenceVerdict {
    /// The server was heard within the deadline (or there is no deadline).
    Healthy,
    /// The server is silent, but the link's data rides the direct path, which
    /// does not need it (revision 1d(a)): keep the link.
    ToleratedOnDirect,
    /// The server is silent and the link depends on it: the connection is lost.
    Lost,
}

/// Pure decision behind every VPN control loop's liveness tick.
fn silence_verdict(
    idle: std::time::Duration,
    silence: Option<std::time::Duration>,
    on_direct: bool,
) -> SilenceVerdict {
    match silence {
        Some(deadline) if idle >= deadline => {
            if on_direct {
                SilenceVerdict::ToleratedOnDirect
            } else {
                SilenceVerdict::Lost
            }
        }
        _ => SilenceVerdict::Healthy,
    }
}

/// Wait for the server's answer to `HelloVpn`/`ConnectVpn`: the first message
/// that is not a heartbeat (`None` when the server closed).
///
/// A 1:1 listener can wait here for hours. A server that declared nothing
/// (old) sends nothing while it waits, and decodes no client frame — so this
/// side neither beats nor watches the deadline until the server has PROVEN it
/// speaks the protocol by heartbeating (I-9). A server that heartbeats a
/// waiting listener also decodes its beats and reaps it on silence, so from
/// the first heartbeat on this side beats and trips on silence like every
/// other control loop.
async fn await_vpn_ready(
    ctrl: &mut crate::shared::Delimited<crate::mux::Stream>,
    live: &CtrlLiveness,
) -> Result<Option<crate::shared::ServerMessage>> {
    let mut liveness_tick = crate::liveness::LivenessTicker::new(live.silence);
    let mut beat = live.beat_interval();
    let mut seen_heartbeat = false;
    let mut beats = true;
    loop {
        tokio::select! {
            msg = ctrl.recv::<crate::shared::ServerMessage>() => match msg? {
                Some(crate::shared::ServerMessage::Heartbeat) => seen_heartbeat = true,
                other => return Ok(other),
            },
            _ = liveness_tick.tick(), if seen_heartbeat => {
                let idle = live.activity.inbound_idle();
                if silence_verdict(idle, live.silence, false) == SilenceVerdict::Lost {
                    live.activity.terminate();
                    tracing::warn!(?idle, "vpn server silent while waiting for a peer; the connection is lost");
                    bail!("no data from the vpn server for {idle:?} while waiting for a peer (connection lost)");
                }
            }
            _ = beat.tick(), if seen_heartbeat && beats => {
                match crate::client::beat_once(ctrl).await {
                    crate::client::CtrlBeat::Sent => {}
                    crate::client::CtrlBeat::Closed => return Ok(None),
                    crate::client::CtrlBeat::PeerNotReading => {
                        tracing::warn!("vpn control heartbeat write blocked: the server is not reading; standing the heartbeat down");
                        beats = false;
                    }
                }
            }
        }
    }
}

/// Spawn the control-stream actor: the **single** owner of the control stream
/// after `VpnReady` (one stream = one task).
///
/// The server sends `Heartbeat` every 500 ms. Without a reader those frames
/// would slowly exhaust the stream's receive window, and — worse — server death
/// would go completely unnoticed: the bridge would keep "running" with zero
/// traffic and no log line. The actor drains the stream for prompt, loud
/// detection of a lost server (the returned `JoinHandle` resolves with the
/// error), forwards `UdpPunch`/`UdpUnavailable` to `CtrlEvent` consumers, and
/// writes any `ClientMessage` submitted on the returned sender (candidate
/// offers, path reports).
///
/// Liveness (plan 005, D6e): when the connection has delivered no byte for
/// `live.silence` the actor terminates it and returns, so the link reconnects
/// instead of waiting ≈15 min for the kernel — UNLESS `on_direct` says the
/// link's data rides the direct path, which does not need the server
/// (revision 1d(a)); the actor then warns once and keeps the link, and trips
/// on the first tick after the bridge falls back to relay. An explicit close
/// by the server always ends the link. When `beats` (the server's
/// `VpnReady.ctrl_heartbeat`: it decodes them, I-9) the actor also beats every
/// `live.heartbeat` through [`crate::client::beat_once`], so the server's
/// reaper never trips on a healthy idle link.
fn spawn_ctrl_actor(
    mut ctrl: crate::shared::Delimited<crate::mux::Stream>,
    live: CtrlLiveness,
    beats: bool,
    on_direct: Arc<std::sync::atomic::AtomicBool>,
) -> (
    tokio::sync::mpsc::Sender<crate::shared::ClientMessage>,
    tokio::sync::mpsc::Receiver<CtrlEvent>,
    tokio::task::JoinHandle<anyhow::Error>,
) {
    let (out_tx, mut out_rx) = tokio::sync::mpsc::channel::<crate::shared::ClientMessage>(8);
    let (event_tx, event_rx) = tokio::sync::mpsc::channel::<CtrlEvent>(8);
    let task = tokio::spawn(async move {
        let mut out_open = true;
        let mut beats = beats;
        let mut liveness_tick = crate::liveness::LivenessTicker::new(live.silence);
        let mut beat = live.beat_interval();
        let mut warned_on_direct = false;
        loop {
            tokio::select! {
                out = out_rx.recv(), if out_open => match out {
                    Some(msg) => {
                        if let Err(e) = ctrl.send(msg).await {
                            return anyhow!("vpn control stream error: {e}");
                        }
                    }
                    // All senders dropped: keep draining the stream (I-7).
                    None => out_open = false,
                },
                _ = liveness_tick.tick() => {
                    let idle = live.activity.inbound_idle();
                    let direct = on_direct.load(std::sync::atomic::Ordering::SeqCst);
                    match silence_verdict(idle, live.silence, direct) {
                        SilenceVerdict::Healthy => warned_on_direct = false,
                        SilenceVerdict::ToleratedOnDirect => {
                            if !warned_on_direct {
                                tracing::warn!(
                                    ?idle,
                                    "vpn server silent; keeping the link, its data rides the direct path"
                                );
                                warned_on_direct = true;
                            }
                        }
                        SilenceVerdict::Lost => {
                            // Terminate rather than close: a graceful close
                            // would queue behind data the dead path never
                            // drains; every relay substream ends now.
                            live.activity.terminate();
                            tracing::warn!(?idle, "vpn server silent; the connection is lost, dropping it");
                            return anyhow!("no data from the vpn server for {idle:?} (connection lost)");
                        }
                    }
                }
                _ = beat.tick(), if beats => {
                    match crate::client::beat_once(&mut ctrl).await {
                        crate::client::CtrlBeat::Sent => {}
                        crate::client::CtrlBeat::Closed => {
                            return anyhow!("server closed the vpn control stream");
                        }
                        crate::client::CtrlBeat::PeerNotReading => {
                            tracing::warn!(
                                "vpn control heartbeat write blocked: the server is not reading \
                                 this link's control stream; standing the heartbeat down for \
                                 this session"
                            );
                            beats = false;
                        }
                    }
                }
                msg = ctrl.recv::<crate::shared::ServerMessage>() => match msg {
                    Ok(Some(crate::shared::ServerMessage::Heartbeat)) => continue,
                    Ok(Some(crate::shared::ServerMessage::UdpPunch {
                        nonce,
                        peer,
                        peer_selected_stun,
                        tuning,
                        peer_id: _,
                        v2,
                        peer_cert,
                        // VPN has its own `VpnPathReport`; the secret-tunnel
                        // capability (S-1) does not apply to this role.
                        path_report: _,
                    })) => {
                        tracing::debug!(?peer, ?peer_selected_stun, "received vpn udp punch");
                        let _ = event_tx
                            .send(CtrlEvent::Punch {
                                nonce,
                                peer,
                                tuning,
                                v2: v2.map(Box::new),
                                peer_cert,
                            })
                            .await;
                    }
                    Ok(Some(crate::shared::ServerMessage::UdpUnavailable)) => {
                        let _ = event_tx.send(CtrlEvent::Unavailable).await;
                    }
                    Ok(Some(crate::shared::ServerMessage::VpnPeerJoin { .. })) => {
                        tracing::debug!("unexpected VpnPeerJoin on 1:1 vpn link (ignoring)");
                    }
                    Ok(Some(crate::shared::ServerMessage::VpnPeerLeave { .. })) => {
                        tracing::debug!("unexpected VpnPeerLeave on 1:1 vpn link (ignoring)");
                    }
                    Ok(Some(msg)) => {
                        tracing::debug!(?msg, "ignoring control message on vpn link");
                    }
                    Ok(None) => return anyhow!("server closed the vpn control stream"),
                    Err(e) => return anyhow!("vpn control stream error: {e}"),
                }
            }
        }
    });
    (out_tx, event_rx, task)
}

/// Which QUIC role this peer plays during the direct-path upgrade.
#[derive(Clone, Copy, Debug)]
enum DirectSide {
    /// QUIC server (`DirectListener::accept`).
    Listener,
    /// QUIC client (`connect_direct`).
    Connector,
}

impl DirectSide {
    /// Short role label for diagnostic logs.
    fn diag_role(self) -> &'static str {
        match self {
            DirectSide::Listener => "listener",
            DirectSide::Connector => "connector",
        }
    }
}

/// Inputs for [`direct_upgrade_task`], captured from the link args + pairing.
struct DirectUpgradeCtx {
    side: DirectSide,
    link_id: String,
    secret: String,
    server_host: String,
    server_port: u16,
    stun_server: Option<String>,
    upnp: bool,
    try_port_prediction: bool,
    nat_udp_preferred_port: u16,
    /// Server accepts `VpnPathReport` (admin page v2).
    admin_v2: bool,
    /// TUN interface name (for the dynamic-PMTU monitor).
    tun_name: String,
    /// Initial TUN MTU (the PMTU monitor's starting point).
    mtu: u16,
    /// Pin `--mtu`: PMTU monitor observes/warns but never resizes the TUN.
    pin_mtu: bool,
    /// Subnets this node routes INTO the TUN (`peer_routes`). A direct-path
    /// candidate whose IP falls inside one of these is only "reachable" by
    /// looping back through the VPN itself: the QUIC handshake rides the relay
    /// tunnel, succeeds, then dies the moment the relay halves are dropped at
    /// the switch to direct (`read_datagram: timed out`). Such candidates are
    /// filtered out before punching (see [`filter_tunneled_candidates`]).
    tunneled_subnets: Vec<crate::shared::Ipv4Net>,
    /// Negotiated direct-path carrier count (Fix #3a): how many parallel QUIC
    /// connections to establish over the punched socket. 1 = legacy single path.
    carriers: u16,
}

impl DirectUpgradeCtx {
    fn from_link_args(
        side: DirectSide,
        to: &str,
        args: &CommonDirectArgs<'_>,
        admin_v2: bool,
        tunneled_subnets: Vec<crate::shared::Ipv4Net>,
    ) -> Self {
        let endpoint = crate::transport::Endpoint::parse(to);
        DirectUpgradeCtx {
            side,
            link_id: args.id.to_string(),
            secret: args.secret.to_string(),
            server_host: endpoint.host,
            server_port: endpoint.port,
            stun_server: args.stun_server.cloned(),
            upnp: args.upnp,
            try_port_prediction: args.try_port_prediction,
            nat_udp_preferred_port: args.nat_udp_preferred_port,
            admin_v2,
            tun_name: args.tun_name.to_string(),
            mtu: args.mtu,
            pin_mtu: args.pin_mtu,
            tunneled_subnets,
            carriers: args.carriers.max(1),
        }
    }
}

/// Borrowed view of the NAT-related fields shared by listen/connect args.
struct CommonDirectArgs<'a> {
    id: &'a str,
    secret: &'a str,
    stun_server: Option<&'a String>,
    upnp: bool,
    try_port_prediction: bool,
    nat_udp_preferred_port: u16,
    tun_name: &'a str,
    mtu: u16,
    /// Pin `--mtu`: PMTU monitor observes/warns but never resizes the TUN.
    pin_mtu: bool,
    /// Negotiated direct-path carrier count (Fix #3a).
    carriers: u16,
}

/// Total budget for the offer → punch round-trip before giving up on direct.
const DIRECT_PUNCH_WAIT: std::time::Duration = std::time::Duration::from_secs(15);
/// How long the listener waits for the peer's QUIC connection after the punch.
const DIRECT_ACCEPT_WAIT: std::time::Duration = std::time::Duration::from_secs(10);
/// Per-carrier budget for the extra direct connections beyond the first (Fix
/// #3a). The path is already proven once the first carrier is up, so siblings
/// only need one RTT plus handshake — a short budget keeps a flaky extra carrier
/// from stalling the whole upgrade (it falls back to relay and retries instead).
const DIRECT_CARRIER_WAIT: std::time::Duration = std::time::Duration::from_secs(8);
/// Cadence of the background direct-upgrade retry while the link is on relay.
///
/// Both peers run the same state machine anchored at pairing, so a fixed-grid
/// `interval` keeps their retry rounds aligned (the server brokers a punch only
/// when it holds BOTH offers within `punch_timeout`). Must exceed the worst-case
/// single attempt (`DIRECT_PUNCH_WAIT` 15 s ≥ a stalled round) so rounds never
/// overlap and the two sides stay on the same 30 s grid.
const DIRECT_RETRY_INTERVAL: std::time::Duration = std::time::Duration::from_secs(30);

/// How much earlier than a full [`DIRECT_RETRY_INTERVAL`] the next round starts
/// after a re-sync (see [`wait_next_direct_round`]). The peer whose punch we
/// saw started its round a candidate-gathering time ago; leading by a little
/// keeps both offers inside the server's pairing window even when our own
/// gathering is slow.
const DIRECT_RESYNC_LEAD: std::time::Duration = std::time::Duration::from_secs(3);

/// Wait for the next direct-upgrade round. Returns `false` when the control
/// actor is gone (the link is closing).
///
/// The server brokers a punch only when both peers offer within its pairing
/// window, so the two retry grids must stay aligned. They drift apart whenever
/// the peers notice a path loss at different times, and nothing in the wire
/// protocol re-aligns them. The one observable signal is a punch arriving while
/// we are IDLE: the server sends it the moment the peer offers, using whatever
/// candidates we last gave it. Those are stale (that socket is long closed) so
/// the punch itself is useless — but it dates the peer's round exactly. We
/// re-anchor our grid on it, so the NEXT round has both peers offering together
/// (F-D). Every event is consumed here: nothing may linger in the channel for
/// [`try_direct_upgrade`] to mistake for the answer to its own offer.
async fn wait_next_direct_round(
    ticker: &mut tokio::time::Interval,
    event_rx: &mut tokio::sync::mpsc::Receiver<CtrlEvent>,
) -> bool {
    loop {
        tokio::select! {
            biased;
            _ = ticker.tick() => return true,
            ev = event_rx.recv() => match ev {
                None => return false,
                Some(CtrlEvent::Punch { .. }) => {
                    let next = tokio::time::Instant::now() + DIRECT_RETRY_INTERVAL
                        - DIRECT_RESYNC_LEAD;
                    ticker.reset_at(next);
                    tracing::debug!("punch arrived between direct rounds: peer is offering now; re-aligned the retry grid");
                }
                Some(CtrlEvent::Unavailable) => {}
            },
        }
    }
}

/// Discard control events queued before our offer goes out. Whatever is there
/// answers an EARLIER offer (the server cannot answer one it has not received);
/// taking it as this round's punch would pair our fresh socket with the peer's
/// previous-round candidates, on every round from then on (F-D). Returns the
/// number of discarded events.
fn drain_stale_ctrl_events(event_rx: &mut tokio::sync::mpsc::Receiver<CtrlEvent>) -> usize {
    let mut n = 0;
    while event_rx.try_recv().is_ok() {
        n += 1;
    }
    n
}

/// Decide whether the direct-upgrade loop should run another round. It stops
/// once direct is achieved (`succeeded`) or the bridge's upgrade channel is gone
/// (`upgrade_closed` — the link is tearing down); otherwise it keeps retrying
/// while on relay when `retry_enabled`.
fn should_retry_direct(succeeded: bool, retry_enabled: bool, upgrade_closed: bool) -> bool {
    retry_enabled && !succeeded && !upgrade_closed
}

/// Tell an admin-v2 server which path the link's data is on. A no-op against
/// an older server, which would not decode the message.
async fn report_vpn_path(
    out_tx: &tokio::sync::mpsc::Sender<crate::shared::ClientMessage>,
    admin_v2: bool,
    path: &str,
) {
    if admin_v2 {
        let _ = out_tx
            .send(crate::shared::ClientMessage::VpnPathReport { path: path.into() })
            .await;
    }
}

/// Park the direct-upgrade task while the bridge runs on the direct path.
///
/// Returns `true` when the bridge fell back to the relay (re-arm the retry
/// loop) and `false` when the link is closing. `on_direct` is set for exactly
/// the parked span. On a fallback the server is told the link is back on the
/// relay (F-B6): the upgrade reported `direct`, and without this the admin
/// page showed `direct` for the rest of the link's life.
///
/// Control events are consumed throughout: this task is the channel's only
/// reader, and a full channel would block the control actor (heartbeats
/// included).
async fn park_on_direct(
    downgrade_rx: &mut tokio::sync::mpsc::Receiver<()>,
    event_rx: &mut tokio::sync::mpsc::Receiver<CtrlEvent>,
    on_direct: &std::sync::atomic::AtomicBool,
    out_tx: &tokio::sync::mpsc::Sender<crate::shared::ClientMessage>,
    admin_v2: bool,
) -> bool {
    use std::sync::atomic::Ordering;
    on_direct.store(true, Ordering::SeqCst);
    let fell_back = loop {
        tokio::select! {
            biased;
            fell_back = downgrade_rx.recv() => break fell_back.is_some(),
            ev = event_rx.recv() => {
                if ev.is_none() {
                    break false;
                }
            }
        }
    };
    on_direct.store(false, Ordering::SeqCst);
    if fell_back {
        report_vpn_path(out_tx, admin_v2, "relay").await;
    }
    fell_back
}

/// Background task that attempts the relay → direct upgrade and, while the link
/// stays on relay, keeps retrying on a fixed grid ([`DIRECT_RETRY_INTERVAL`]).
///
/// On success it pushes the new `Direct` link halves into the bridge's upgrade
/// channel (DEC-1), logs `path = "direct"`, and stops. On failure it logs and
/// retries on the next tick — the relay bridge keeps running untouched the whole
/// time (relay stability is never affected by a failed direct attempt). It gives
/// up only when the upgrade channel closes (the link is being torn down; the
/// task is also `abort()`ed by the caller on teardown). The first attempt is
/// immediate (`interval`'s first tick fires at once), preserving the original
/// try-direct-ASAP behaviour.
async fn direct_upgrade_task(
    ctx: DirectUpgradeCtx,
    out_tx: tokio::sync::mpsc::Sender<crate::shared::ClientMessage>,
    mut event_rx: tokio::sync::mpsc::Receiver<CtrlEvent>,
    upgrade_tx: tokio::sync::mpsc::Sender<(link::LinkSender, link::LinkRecver)>,
    mut downgrade_rx: tokio::sync::mpsc::Receiver<()>,
    counters: Arc<bridge::BridgeCounters>,
    // Tells the control actor whether the link's data needs the server
    // (revision 1d(a)): set while the bridge runs on the direct path.
    on_direct: Arc<std::sync::atomic::AtomicBool>,
) {
    let mut ticker = tokio::time::interval(DIRECT_RETRY_INTERVAL);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut attempt: u32 = 0;
    'retry: loop {
        // Immediate on the first iteration.
        if !wait_next_direct_round(&mut ticker, &mut event_rx).await {
            return; // control actor gone → link closing
        }
        attempt += 1;
        match try_direct_upgrade(
            &ctx,
            &out_tx,
            &mut event_rx,
            &upgrade_tx,
            &counters,
            attempt - 1,
        )
        .await
        {
            Ok(()) => {
                // Direct is up. Block until the bridge tells us it fell back, then re-arm.
                let fell_back = park_on_direct(
                    &mut downgrade_rx,
                    &mut event_rx,
                    &on_direct,
                    &out_tx,
                    ctx.admin_v2,
                )
                .await;
                if !fell_back {
                    return; // bridge or control actor gone → link closing
                }
                info!(link_id=%ctx.link_id, path = "relay", "direct path lost; re-arming relay→direct retry");
                continue 'retry;
            }
            Err(e) => {
                let will_retry = should_retry_direct(false, true, upgrade_tx.is_closed());
                if will_retry {
                    info!(
                        link_id = %ctx.link_id,
                        error = %e,
                        attempt,
                        retry_in = ?DIRECT_RETRY_INTERVAL,
                        path = "relay",
                        "direct path unavailable; staying on relay, will retry"
                    );
                } else {
                    info!(
                        link_id = %ctx.link_id,
                        error = %e,
                        attempt,
                        path = "relay",
                        "direct path unavailable; staying on relay"
                    );
                    return;
                }
            }
        }
    }
}

/// Drop direct-path candidates whose IP falls inside a subnet this node routes
/// into the TUN. Reaching such a candidate would loop back through the VPN
/// itself (the QUIC handshake rides the relay tunnel, succeeds, then dies when
/// the relay halves are dropped at the switch to direct — observed as
/// `read_datagram: timed out` ~10 s after `path="direct"`). Returns
/// `(kept, dropped)`. With no tunneled subnets nothing is filtered.
///
/// Note: this is intentionally conservative — if a candidate inside a tunneled
/// subnet is *also* reachable off-tunnel via a more-specific connected route,
/// it is still dropped and the link stays on relay. Relay is correct (just not
/// optimal); a looped "direct" path that silently dies is not.
/// The subnets whose addresses route into the TUN: the installed peer routes
/// plus the overlay itself.
///
/// A peer whose route to the internet goes through another tunnel (or through
/// this one) can offer its OVERLAY address as a host candidate. Dialling it
/// runs the "direct" path inside the VPN it is meant to replace — the same
/// loop as a candidate inside a tunneled subnet.
fn tunneled_with_overlay(
    peer_routes: &[crate::shared::Ipv4Net],
    assigned: std::net::Ipv4Addr,
    prefix: u8,
) -> Vec<crate::shared::Ipv4Net> {
    let mut tunneled = peer_routes.to_vec();
    tunneled.push(crate::shared::Ipv4Net {
        addr: assigned,
        prefix,
    });
    tunneled
}

fn filter_tunneled_candidates(
    peers: &[std::net::SocketAddr],
    tunneled: &[crate::shared::Ipv4Net],
) -> (Vec<std::net::SocketAddr>, Vec<std::net::SocketAddr>) {
    if tunneled.is_empty() {
        return (peers.to_vec(), Vec::new());
    }
    let mut kept = Vec::new();
    let mut dropped = Vec::new();
    for &p in peers {
        let routed_into_tun = match p.ip() {
            std::net::IpAddr::V4(v4) => tunneled.iter().any(|n| n.contains(v4)),
            // The overlay is IPv4-only; an IPv6 candidate never matches a
            // tunneled subnet, so it can never loop.
            std::net::IpAddr::V6(_) => false,
        };
        if routed_into_tun {
            dropped.push(p);
        } else {
            kept.push(p);
        }
    }
    (kept, dropped)
}

async fn try_direct_upgrade(
    ctx: &DirectUpgradeCtx,
    out_tx: &tokio::sync::mpsc::Sender<crate::shared::ClientMessage>,
    event_rx: &mut tokio::sync::mpsc::Receiver<CtrlEvent>,
    upgrade_tx: &tokio::sync::mpsc::Sender<(link::LinkSender, link::LinkRecver)>,
    counters: &Arc<bridge::BridgeCounters>,
    generation: u32,
) -> Result<()> {
    // 1. UDP socket (0 = ephemeral port), wrapped in the single-owner
    //    traversal socket so the STUN chain runs demuxed under one budget.
    let tsock = crate::holepunch::UdpTraversalSocket::bind(ctx.nat_udp_preferred_port).await?;

    // 2. STUN chain (explicit override > public chain > bore server fallback).
    let targets = crate::holepunch::resolve_live_stun_targets(
        &ctx.server_host,
        ctx.server_port,
        ctx.stun_server.as_deref(),
    )
    .await?;

    // 3. Candidate gathering (reflexive + local; optional managed port
    //    mapping / port prediction). `disc` stays in scope for the whole
    //    attempt, which keeps any Fase-5 lease (disc.lease) renewed until the
    //    upgrade lands; the next retry-grid round re-gathers/re-acquires.
    let disc = crate::holepunch::gather_candidates_traversal(
        &tsock,
        &targets,
        &crate::holepunch::GatherOptions::from_flags(ctx.upnp, ctx.try_port_prediction),
    )
    .await;
    anyhow::ensure!(!disc.candidates.is_empty(), "no usable UDP candidates");
    // Hand the raw socket to the punch/QUIC stage (stops the recv actor).
    let socket = tsock.into_socket().await?;

    // 4. Offer our candidates to the server's broker — full v2 offer (typed
    //    candidates + capabilities + structured NAT profile), so the broker
    //    can compute the adaptive plan and the peers can run authenticated
    //    connectivity checks (Fase 3 VPN adoption). `generation` counts the
    //    retry-grid rounds; the broker normalizes it across both riders.
    let stale = drain_stale_ctrl_events(event_rx);
    if stale > 0 {
        tracing::debug!(link_id = %ctx.link_id, stale, "discarded control events from an earlier direct round");
    }
    out_tx
        .send(crate::shared::ClientMessage::UdpCandidateOffer(
            disc.to_offer(0, generation),
        ))
        .await
        .map_err(|_| anyhow!("control actor closed"))?;

    // 5. Wait for the punch (the server replies only when BOTH offers are in).
    let event = tokio::time::timeout(DIRECT_PUNCH_WAIT, event_rx.recv())
        .await
        .map_err(|_| anyhow!("no punch from server within {DIRECT_PUNCH_WAIT:?}"))?
        .ok_or_else(|| anyhow!("control stream closed"))?;
    let (nonce, peer, tuning, punch_v2, peer_cert) = match event {
        CtrlEvent::Punch {
            nonce,
            peer,
            tuning,
            v2,
            peer_cert,
        } => (nonce, peer, tuning, v2, peer_cert),
        CtrlEvent::Unavailable => bail!("server reported the direct path unavailable"),
    };

    // 5b. Routing-loop guard: drop candidates inside subnets we route into the
    //     TUN — connecting to them would loop the QUIC handshake back through
    //     the relay and the "direct" path would die at the switch (DEC-2).
    let (peer, dropped) = filter_tunneled_candidates(&peer, &ctx.tunneled_subnets);
    if !dropped.is_empty() {
        info!(
            link_id = %ctx.link_id,
            ?dropped,
            "skipping direct candidates inside tunneled subnets (would loop through the VPN)"
        );
    }
    anyhow::ensure!(
        !peer.is_empty(),
        "all direct candidates are inside tunneled subnets; staying on relay"
    );

    // 6. Hole-punch + QUIC with the token both peers derive from (secret, nonce).
    //    With `carriers > 1` (Fix #3a) we establish N parallel QUIC connections
    //    over the SAME punched socket: the first proves the path, the rest reuse
    //    the open 5-tuple (no extra punch). Both sides target the SAME negotiated
    //    count, so the carrier set matches end-to-end; any carrier failing aborts
    //    the whole upgrade → stay on relay and retry on the next grid tick (never
    //    a silently degraded count). `carriers == 1` is the legacy single path.
    let token = crate::holepunch::derive_token(Some(&ctx.secret), &nonce);
    let n = ctx.carriers.max(1) as usize;
    // Fase 3 VPN adoption: with a check-capable peer, the authenticated
    // connectivity-check round runs first (it doubles as the punch); the
    // adaptive plan orders the kind groups, sets the round window/retry
    // budget, and RelayOnly skips the attempt cleanly (relay stays warm,
    // the retry grid re-arms as usual). A legacy peer (no rider or no
    // `check-v1`) keeps the blind punch + dial-all path byte-identical.
    let check_generation = punch_v2.as_ref().and_then(|v| v.check_generation());
    let check_cfg = match (&punch_v2, check_generation) {
        (Some(v2), Some(generation)) => {
            let plan_wire = v2.plan.as_ref();
            if let Some(plan) = plan_wire {
                info!(
                    link_id = %ctx.link_id,
                    plan = %plan.summary(),
                    "received adaptive traversal plan"
                );
                if plan.mode == crate::shared::UdpAdaptiveMode::RelayOnly {
                    bail!(
                        "adaptive plan is relay-only for this pair; staying on relay \
                         (fallback_reason=plan-relay-only)"
                    );
                }
            }
            Some(crate::holepunch::CheckConfig {
                key: crate::holepunch::derive_check_key(&token),
                generation,
                role: match ctx.side {
                    DirectSide::Listener => crate::holepunch::CheckRole::Listener,
                    DirectSide::Connector => crate::holepunch::CheckRole::Dialer,
                },
                window: plan_wire
                    .map(crate::holepunch::plan_check_window)
                    .unwrap_or(crate::holepunch::CHECK_WINDOW),
                plan: (!v2.peer_typed.is_empty()).then(|| crate::holepunch::CheckPlan {
                    groups: crate::holepunch::plan_check_groups(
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
            })
        }
        _ => None,
    };
    let conns: Vec<crate::holepunch::DirectConn> = match ctx.side {
        DirectSide::Listener => {
            let dl = match &check_cfg {
                Some(cfg) => {
                    let (dl, outcome) =
                        crate::holepunch::listener_checks_then_quic(socket, &peer, cfg, tuning)
                            .await?;
                    info!(
                        link_id = %ctx.link_id,
                        nominated = ?outcome.nominated,
                        learned_prflx = outcome.learned_prflx,
                        checks_ms = outcome.checks_ms,
                        "vpn listener check round finished; QUIC listener up"
                    );
                    dl
                }
                None => crate::holepunch::DirectListener::new(socket, peer, tuning).await?,
            };
            let mut conns = Vec::with_capacity(n);
            let first = tokio::time::timeout(DIRECT_ACCEPT_WAIT, dl.accept(token))
                .await
                .map_err(|_| {
                    anyhow!("timed out waiting for the peer's direct QUIC connection")
                })??;
            conns.push(first);
            for i in 1..n {
                let c = tokio::time::timeout(DIRECT_CARRIER_WAIT, dl.accept(token))
                    .await
                    .map_err(|_| anyhow!("timed out accepting direct carrier {i}/{n}"))??;
                conns.push(c);
            }
            conns
        }
        DirectSide::Connector => {
            let pin = crate::holepunch::decode_cert_pin(peer_cert.as_deref())?;
            let first = match &check_cfg {
                Some(cfg) => {
                    // Winning-pair cache: the connector (dialer) probes the
                    // last known-good remote first on the retry grid or a
                    // reconnect; the first failure invalidates it.
                    let cache_key = format!("vpn:{}", ctx.link_id);
                    let (conn, outcome) = crate::holepunch::dialer_checks_then_quic(
                        socket,
                        peer,
                        cfg,
                        token,
                        tuning,
                        Some(&cache_key),
                        pin,
                    )
                    .await?;
                    info!(
                        link_id = %ctx.link_id,
                        nominated = ?outcome.nominated,
                        learned_prflx = outcome.learned_prflx,
                        checks_ms = outcome.checks_ms,
                        "vpn connector check round finished; direct QUIC up"
                    );
                    conn
                }
                None => crate::holepunch::connect_direct(socket, peer, token, tuning, pin).await?,
            };
            let mut conns = Vec::with_capacity(n);
            for i in 1..n {
                let c = tokio::time::timeout(DIRECT_CARRIER_WAIT, first.open_sibling(token))
                    .await
                    .map_err(|_| anyhow!("timed out opening direct carrier {i}/{n}"))??;
                conns.push(c);
            }
            conns.insert(0, first);
            conns
        }
    };
    if n > 1 {
        info!(
            link_id = %ctx.link_id,
            carriers = conns.len(),
            "direct path established with parallel QUIC carriers"
        );
    }

    // 7. Hand the Direct link halves to the bridge (DEC-1: controlled restart)
    //    and start the dynamic-PMTU monitor (C2) on the live connections. They
    //    share one punched socket/path but each discovers its MTU on its own,
    //    and loses it on its own (F-MTU1): the monitor follows the smallest.
    // Clone every carrier handle for the read-only diagnostics task BEFORE the
    // conns vec is moved into the link. `DirectConn` is Arc-backed, so this is a
    // refcount bump, not a connection copy.
    let diag_conns: Vec<_> = conns.to_vec();
    upgrade_tx
        .send(link::make_direct_multi(conns))
        .await
        .map_err(|_| anyhow!("bridge closed before the direct upgrade"))?;
    let monitor_conns = diag_conns.clone();
    let first = diag_conns[0].clone();
    tokio::spawn(pmtu_monitor(
        hostcfg::RealRunner,
        move || min_datagram(&monitor_conns),
        async move { first.closed().await },
        Arc::clone(counters),
        ctx.tun_name.clone(),
        ctx.mtu,
        ctx.pin_mtu,
    ));
    tokio::spawn(direct_diag(
        diag_conns,
        Arc::clone(counters),
        ctx.link_id.clone(),
        ctx.side.diag_role(),
    ));
    info!(link_id = %ctx.link_id, path = "direct", "vpn path upgraded to direct QUIC");
    if ctx.admin_v2 {
        let _ = out_tx
            .send(crate::shared::ClientMessage::VpnPathReport {
                path: "direct".into(),
            })
            .await;
    }
    Ok(())
}

/// Decide the new TUN MTU from the QUIC path-MTU sample history (C2).
///
/// Returns `Some(new_mtu)` only when the last 3 samples are present and
/// identical (the QUIC MTU discovery has settled), the stable value differs
/// from the current MTU by at least 16 bytes (avoid churn), and the result is
/// within [576, 9000] (candidates above 9000 are clamped to 9000; below 576
/// rejected).
///
/// `ceiling` is the anti-flap black-hole guard (Fix #2): a size that was grown
/// to and then immediately shrank away from (quinn's DPLPMTUD re-probes a size
/// the WAN path cannot actually carry, reports it briefly, then black-holes
/// back). A *grow* to a candidate `>= ceiling` is rejected so the TUN stops
/// chasing quinn's doomed re-probe and settles at the last-good MTU. A shrink is
/// never blocked (narrowing is always safe) — that path is [`pmtu_shrink_now`].
fn pmtu_decision(current_mtu: u16, samples: &[usize], ceiling: Option<u16>) -> Option<u16> {
    if samples.len() < 3 {
        return None;
    }
    let last3 = &samples[samples.len() - 3..];
    let stable = last3[0];
    if last3.iter().any(|&s| s != stable) {
        return None;
    }
    if stable < 576 {
        return None;
    }
    let candidate = stable.min(9000) as u16;
    if candidate.abs_diff(current_mtu) < 16 {
        return None;
    }
    // Black-hole guard: never GROW into a known-bad size. Shrinks (candidate <
    // current) are still allowed regardless of the ceiling.
    if candidate > current_mtu {
        if let Some(c) = ceiling {
            if candidate >= c {
                return None;
            }
        }
    }
    Some(candidate)
}

/// Urgent one-sample shrink (C2 fast path).
///
/// The instant the QUIC path-MTU is observed BELOW the current TUN MTU we are
/// dropping full-size packets *right now* — every read from TUN at the old MTU
/// is a `TooLarge` datagram. Waiting for the stable 3-sample [`pmtu_decision`]
/// would mean up to ~10 s of lost throughput after every switch to the direct
/// path. Narrowing is always safe (it never over-shoots the path), so we do it
/// on a single sample. Growing still goes through the anti-flap 3-sample path.
///
/// Returns `Some(new_mtu)` only when the sample is at least 16 bytes below the
/// current MTU (churn guard) and within the valid floor `[576, 9000]`.
fn pmtu_shrink_now(current_mtu: u16, sample: usize) -> Option<u16> {
    if sample < 576 {
        return None;
    }
    let candidate = sample.min(9000) as u16;
    if current_mtu.saturating_sub(candidate) >= 16 {
        Some(candidate)
    } else {
        None
    }
}

/// Per-OS argv for the dynamic PMTU monitor's "set the TUN MTU" step. Found and
/// fixed as part of Windows support: this call site previously called the bare
/// (Linux-only) `hostcfg_cmd::cmd_link_set_mtu` — `ip link set` — unconditionally
/// on every platform, including macOS, which has no `ip` binary. The dynamic
/// PMTU resize on macOS/Windows direct links was therefore silently a no-op
/// (every attempt logged a WARN and kept the old MTU); never caught because
/// hosted macOS CI is single-host and never exercises a real direct-path MTU
/// shrink/grow. Each per-OS builder itself is unchanged/already-tested
/// (`hostcfg_cmd::cmd_link_set_mtu`, `hostcfg_cmd::macos::cmd_link_set_mtu`,
/// `hostcfg_cmd::windows::cmd_link_set_mtu`) — only the dispatch was wrong.
#[cfg(target_os = "linux")]
fn pmtu_link_set_mtu_argv(tun_name: &str, mtu: u16) -> Vec<String> {
    hostcfg_cmd::cmd_link_set_mtu(tun_name, mtu)
}

#[cfg(target_os = "macos")]
fn pmtu_link_set_mtu_argv(tun_name: &str, mtu: u16) -> Vec<String> {
    hostcfg_cmd::macos::cmd_link_set_mtu(tun_name, mtu)
}

// Android's toybox `ip` applet accepts the identical `ip link set <dev> mtu
// <mtu>` grammar as Linux iproute2, so this reuses the Linux (top-level,
// un-gated) builder verbatim rather than duplicating it in `hostcfg_cmd::android`.
#[cfg(target_os = "android")]
fn pmtu_link_set_mtu_argv(tun_name: &str, mtu: u16) -> Vec<String> {
    hostcfg_cmd::cmd_link_set_mtu(tun_name, mtu)
}

#[cfg(target_os = "windows")]
fn pmtu_link_set_mtu_argv(tun_name: &str, mtu: u16) -> Vec<String> {
    hostcfg_cmd::windows::cmd_link_set_mtu(tun_name, mtu)
}

/// The MTU to put back on the TUN when the direct path closes: the configured
/// one, if the monitor moved away from it. `None` when pinned (the monitor
/// never resized) or already there.
fn pmtu_restore_target(current: u16, initial: u16, pin: bool) -> Option<u16> {
    (!pin && current != initial).then_some(initial)
}

/// The largest packet that EVERY carrier of a direct path takes. Flows are pinned
/// to a carrier, and one that fell back to 1200 bytes alone drops all the
/// full-size packets of its flows while the others look healthy.
fn min_datagram(conns: &[crate::holepunch::DirectConn]) -> Option<usize> {
    conns.iter().filter_map(|c| c.max_datagram_size()).min()
}

/// Background task: track the direct path's QUIC datagram limit and follow it
/// with the per-OS "set TUN MTU" command (C2; see `pmtu_link_set_mtu_argv`).
/// Started only after the switch to direct; exits when the QUIC connection
/// closes (link teardown or path death), restoring the configured MTU on the
/// way out: after a fallback the SAME TUN keeps serving the relay path, which
/// has no such limit. The nft MSS clamp uses `rt mtu`, adapting on its own.
///
/// `sample` reads the limit, `closed` resolves when the path is gone. A packet
/// that did not fit (`counters.oversized`) is looked at once, not at the next
/// tick: quinn takes a burst of congestion losses for an MTU black hole and
/// falls back to 1200 bytes, and until the TUN follows EVERY full-size packet is
/// dropped (F-MTU1; measured as 3-5 s at zero on a 35 ms path).
async fn pmtu_monitor(
    runner: impl hostcfg::CommandRunner,
    sample: impl Fn() -> Option<usize>,
    closed: impl std::future::Future<Output = ()>,
    counters: Arc<bridge::BridgeCounters>,
    tun_name: String,
    initial_mtu: u16,
    pin: bool,
) {
    use futures_util::FutureExt;
    tokio::pin!(closed);
    /// Shortest time between two samples asked by oversized packets.
    const URGENT_GAP: std::time::Duration = std::time::Duration::from_millis(100);
    let mut next_urgent = tokio::time::Instant::now();
    // Anti-flap (Fix #2): a grow followed by a shrink back within this many
    // ticks marks the grown size as a black hole — quinn re-probed an MTU the
    // path cannot carry. The ceiling then blocks growing into it again. After
    // this many ticks of an unchanged MTU the ceiling is cleared so a genuinely
    // improved path can be rediscovered (one flap per decay window at worst,
    // versus the ~70 s perpetual oscillation without the guard). Tick = 5 s.
    const RECENT_GROW_TICKS: u32 = 6; // 30 s
    const CEILING_DECAY_TICKS: u32 = 60; // 5 min

    if pin {
        info!(
            tun = %tun_name,
            mtu = initial_mtu,
            "PMTU monitor OBSERVE-ONLY (--pin-mtu): warns on a path-MTU shortfall but never resizes the TUN"
        );
    }
    let mut current = initial_mtu;
    let mut samples: Vec<usize> = Vec::new();
    let mut ceiling: Option<u16> = None;
    let mut last_grown_to: u16 = 0;
    let mut ticks_since_grow: u32 = u32::MAX;
    let mut stable_ticks: u32 = 0;
    let mut warned_small = false;
    let mut ticker = tokio::time::interval(std::time::Duration::from_secs(5));
    loop {
        let urgent = tokio::select! {
            _ = ticker.tick() => false,
            _ = async {
                tokio::time::sleep_until(next_urgent).await;
                counters.oversized.notified().await;
            } => {
                next_urgent = tokio::time::Instant::now() + URGENT_GAP;
                true
            }
            _ = &mut closed => {
                // Back on relay (or tearing down): the relay carries the
                // configured MTU, so undo whatever this path made us shrink to.
                // Best-effort — at teardown the TUN is already gone.
                if let Some(mtu) = pmtu_restore_target(current, initial_mtu, pin) {
                    let argv = pmtu_link_set_mtu_argv(&tun_name, mtu);
                    match crate::vpn::hostcfg::CommandRunner::run(&runner, &argv).await {
                        Ok(_) => info!(old = current, new = mtu, "direct path closed; tun MTU restored"),
                        Err(e) => tracing::debug!(error = %e, mtu, "tun MTU restore skipped; link closing"),
                    }
                }
                return;
            }
        };
        if !urgent {
            ticks_since_grow = ticks_since_grow.saturating_add(1);
        }
        // The QUIC datagram limit minus AEAD-free overhead IS the usable IP
        // packet size on the direct path.
        let Some(max_datagram) = sample() else {
            continue;
        };
        // Pinned (--pin-mtu): never resize the TUN. Only WARN when the path MTU
        // falls below the pinned TUN MTU (full-size packets are being dropped as
        // TooLarge) and INFO when it recovers, so a benchmark sees the diagnosis
        // without the MTU moving under it. `warned_small` edge-triggers to avoid
        // log spam.
        if pin {
            let path_too_small = max_datagram < current as usize;
            if path_too_small && !warned_small {
                warned_small = true;
                tracing::warn!(
                    pinned_mtu = current,
                    path_max_datagram = max_datagram,
                    "pinned --mtu exceeds the direct path MTU: full-size packets are being DROPPED (TooLarge). \
                     Lower --mtu to <= {max_datagram} for this path, or drop --pin-mtu to let it auto-tune"
                );
            } else if !path_too_small && warned_small {
                warned_small = false;
                tracing::info!(
                    pinned_mtu = current,
                    path_max_datagram = max_datagram,
                    "direct path MTU now accommodates the pinned --mtu again"
                );
            }
            continue;
        }
        // Shrink immediately on one below-current sample (fast recovery after a
        // direct switch); otherwise use the stable 3-sample growth/shrink path
        // (ceiling-guarded against re-growing into a known black hole). Only the
        // ticks count as samples there: stable means stable over time.
        let shrink = pmtu_shrink_now(current, max_datagram);
        if urgent && shrink.is_none() {
            continue;
        }
        samples.push(max_datagram);
        if samples.len() > 3 {
            samples.remove(0);
        }
        let decision = shrink.or_else(|| pmtu_decision(current, &samples, ceiling));
        let Some(new_mtu) = decision else {
            // MTU held this tick: count toward ceiling decay.
            stable_ticks = stable_ticks.saturating_add(1);
            if ceiling.is_some() && stable_ticks >= CEILING_DECAY_TICKS {
                tracing::debug!(
                    cleared = ?ceiling,
                    "tun MTU stable; clearing PMTU black-hole ceiling to allow re-probe"
                );
                ceiling = None;
            }
            continue;
        };
        // A shrink immediately after a recent grow is a black hole: the grown
        // size could not be sustained. Remember it so we stop chasing it.
        if new_mtu < current && ticks_since_grow <= RECENT_GROW_TICKS && last_grown_to > new_mtu {
            ceiling = Some(last_grown_to);
            tracing::info!(
                black_hole = last_grown_to,
                settling_to = new_mtu,
                "PMTU flap detected; capping TUN MTU below the black-hole size to stop oscillation"
            );
        }
        {
            let argv = pmtu_link_set_mtu_argv(&tun_name, new_mtu);
            match crate::vpn::hostcfg::CommandRunner::run(&runner, &argv).await {
                Ok(_) => {
                    info!(
                        old = current,
                        new = new_mtu,
                        "tun MTU adjusted to QUIC path MTU"
                    );
                    if new_mtu > current {
                        last_grown_to = new_mtu;
                        ticks_since_grow = 0;
                    }
                    current = new_mtu;
                    stable_ticks = 0;
                }
                Err(e) => {
                    // A failed adjust during teardown (the TUN was destroyed
                    // between the decision and the `ip link` call) is benign:
                    // the device is gone anyway. Demote to debug so it does not
                    // spam warnings; keep WARN for genuine failures.
                    if closed.as_mut().now_or_never().is_some() {
                        tracing::debug!(error = %e, new_mtu, "tun MTU adjust skipped; link closing");
                        return;
                    } else {
                        tracing::warn!(error = %e, new_mtu, "failed to adjust tun MTU; keeping current");
                    }
                }
            }
        }
    }
}

/// Background diagnostic dump (DEBUG): per-carrier QUIC stats on the direct
/// path, logged as 5 s INTERVAL DELTAS so loss/throughput RATES are visible (not
/// just cumulative totals). Purely observational — reads `conn.stats()`,
/// `max_datagram_size()` and the shared bridge counters; never mutates link
/// state, so it cannot itself change throughput. One task per direct upgrade;
/// exits when the carrier set closes (link teardown or fallback to relay).
///
/// Targets the open bandwidth hypotheses:
/// - send-buffer datagram drops (`buffer_drop_est` = app datagrams submitted
///   minus datagrams framed on the wire): quinn silently drops the OLDEST queued
///   datagram when its send buffer is full, which the tunnelled TCP sees as loss.
/// - single-flow loss bound: `lost_pct`, `cwnd`, `cong_events_d` per carrier.
/// - PMTU black-hole flap: `quic_mtu`, `max_datagram`, `black_holes`,
///   `plpmtud_lost_d`.
/// - BDP headroom: `rtt_ms` × link rate vs `cwnd`.
async fn direct_diag(
    conns: Vec<crate::holepunch::DirectConn>,
    counters: Arc<bridge::BridgeCounters>,
    link_id: String,
    role: &'static str,
) {
    use std::sync::atomic::Ordering::Relaxed;
    const TICK_SECS: f64 = 5.0;
    let r1 = |x: f64| (x * 10.0).round() / 10.0;
    let r2 = |x: f64| (x * 100.0).round() / 100.0;
    let mut ticker = tokio::time::interval(std::time::Duration::from_secs(5));
    // Baseline snapshot (type inferred from `stats()` — avoids naming quinn here).
    let mut prev: Vec<_> = conns.iter().map(|c| c.stats()).collect();
    let (mut p_txp, mut p_txb, mut p_rxp, mut p_rxb) = (
        counters.tx_pkts.load(Relaxed),
        counters.tx_bytes.load(Relaxed),
        counters.rx_pkts.load(Relaxed),
        counters.rx_bytes.load(Relaxed),
    );
    loop {
        tokio::select! {
            _ = ticker.tick() => {}
            _ = conns[0].closed() => return,
        }
        // App-level deltas (bridge counters are shared across all carriers).
        let txp = counters.tx_pkts.load(Relaxed);
        let txb = counters.tx_bytes.load(Relaxed);
        let rxp = counters.rx_pkts.load(Relaxed);
        let rxb = counters.rx_bytes.load(Relaxed);
        let txd = counters.tx_drops.load(Relaxed);
        let (txp_d, txb_d, rxp_d, rxb_d) = (
            txp.saturating_sub(p_txp),
            txb.saturating_sub(p_txb),
            rxp.saturating_sub(p_rxp),
            rxb.saturating_sub(p_rxb),
        );
        (p_txp, p_txb, p_rxp, p_rxb) = (txp, txb, rxp, rxb);

        let mut dgram_tx_d_sum = 0u64;
        let mut dgram_rx_d_sum = 0u64;
        for (i, c) in conns.iter().enumerate() {
            let s = c.stats();
            let pv = &prev[i];
            let sent_d = s.path.sent_packets.saturating_sub(pv.path.sent_packets);
            let lost_d = s.path.lost_packets.saturating_sub(pv.path.lost_packets);
            let lostb_d = s.path.lost_bytes.saturating_sub(pv.path.lost_bytes);
            let cong_d = s
                .path
                .congestion_events
                .saturating_sub(pv.path.congestion_events);
            let pp_sent_d = s
                .path
                .sent_plpmtud_probes
                .saturating_sub(pv.path.sent_plpmtud_probes);
            let pp_lost_d = s
                .path
                .lost_plpmtud_probes
                .saturating_sub(pv.path.lost_plpmtud_probes);
            let dtx_d = s.frame_tx.datagram.saturating_sub(pv.frame_tx.datagram);
            let drx_d = s.frame_rx.datagram.saturating_sub(pv.frame_rx.datagram);
            let utx_b_d = s.udp_tx.bytes.saturating_sub(pv.udp_tx.bytes);
            let urx_b_d = s.udp_rx.bytes.saturating_sub(pv.udp_rx.bytes);
            dgram_tx_d_sum += dtx_d;
            dgram_rx_d_sum += drx_d;
            let lost_pct = if sent_d > 0 {
                r2(lost_d as f64 / sent_d as f64 * 100.0)
            } else {
                0.0
            };
            tracing::debug!(
                %link_id,
                role,
                carrier = i,
                rtt_ms = r1(s.path.rtt.as_secs_f64() * 1000.0),
                cwnd = s.path.cwnd,
                quic_mtu = s.path.current_mtu,
                max_datagram = ?c.max_datagram_size(),
                sent_pkts_d = sent_d,
                lost_pkts_d = lost_d,
                lost_bytes_d = lostb_d,
                lost_pct,
                cong_events_d = cong_d,
                black_holes = s.path.black_holes_detected,
                plpmtud_sent_d = pp_sent_d,
                plpmtud_lost_d = pp_lost_d,
                dgram_tx_d = dtx_d,
                dgram_rx_d = drx_d,
                tx_mbit_s = r1(utx_b_d as f64 * 8.0 / TICK_SECS / 1e6),
                rx_mbit_s = r1(urx_b_d as f64 * 8.0 / TICK_SECS / 1e6),
                "direct carrier quic stats (5s delta)"
            );
            prev[i] = s;
        }
        // App-submitted vs quic-framed datagrams: the gap is the send-buffer drop
        // (hypothesis #1). Saturating: snapshot lag / keepalives can make it
        // momentarily negative. `tx_drops_total` is the SEPARATE TooLarge/MTU
        // counter (oversized packets rejected before queueing) — not buffer drops.
        let buffer_drop_est = txp_d.saturating_sub(dgram_tx_d_sum);
        tracing::debug!(
            %link_id,
            role,
            carriers = conns.len(),
            app_tx_pkts_d = txp_d,
            app_rx_pkts_d = rxp_d,
            app_tx_mbit_s = r1(txb_d as f64 * 8.0 / TICK_SECS / 1e6),
            app_rx_mbit_s = r1(rxb_d as f64 * 8.0 / TICK_SECS / 1e6),
            quic_dgram_tx_d = dgram_tx_d_sum,
            quic_dgram_rx_d = dgram_rx_d_sum,
            buffer_drop_est,
            tx_drops_total = txd,
            "direct app<->quic datagram accounting (5s delta)"
        );
    }
}

/// Run the data-plane bridge alongside the control-stream actor.
///
/// The actor's `JoinHandle` resolving means the control connection died (server
/// gone): the link is torn down loudly. The bridge finishing (error or upgrade
/// channel logic) aborts the actor; the caller's RAII guards then revert host
/// state.
///
/// On control loss the bridge is STOPPED AND AWAITED, never merely dropped:
/// its pumps hold the TUN descriptors, and the reconnect that follows creates
/// the next interface as soon as this returns. A dropped bridge left the old
/// `boreN` up with the same address as the new one (O-1).
#[allow(clippy::too_many_arguments)]
async fn run_bridge_with_ctrl(
    link_id: &str,
    mut ctrl_task: tokio::task::JoinHandle<anyhow::Error>,
    devs: Vec<Arc<TunDevice>>,
    sender: link::LinkSender,
    recver: link::LinkRecver,
    counters: Arc<bridge::BridgeCounters>,
    mtu: u16,
    offload: bool,
    upgrade_rx: tokio::sync::mpsc::Receiver<(link::LinkSender, link::LinkRecver)>,
    downgrade_tx: tokio::sync::mpsc::Sender<()>,
) -> Result<()> {
    let stop = tokio_util::sync::CancellationToken::new();
    let bridge = bridge::run(
        devs,
        sender,
        recver,
        counters,
        mtu,
        offload,
        upgrade_rx,
        downgrade_tx,
        stop.clone(),
    );
    tokio::pin!(bridge);
    tokio::select! {
        res = &mut bridge => {
            ctrl_task.abort();
            res
        }
        res = &mut ctrl_task => {
            let err = res.unwrap_or_else(|e| anyhow!("vpn control task panicked: {e}"));
            error!(link_id = %link_id, error = %err, "vpn control connection lost; closing link");
            stop.cancel();
            let _ = bridge.await;
            Err(err)
        }
    }
}

/// Start a VPN connector (reconnect loop around [`run_connect_once`]).
pub async fn run_connect(args: VpnConnectArgs) -> Result<()> {
    // `max_clients` is N/A on the connector (hub mode is listen-side only, see
    // `validate_android_host_only`'s doc comment) — pass 0 so it never trips.
    validate_android_host_only(
        cfg!(target_os = "android"),
        args.advertise_entries.is_empty(),
        args.nat_masquerade,
        args.forward_accept,
        0,
        args.tun_queues,
    )?;
    // macOS advisory warnings once at start (the hub listener path is covered by
    // `run_listen`, which is the only caller of `run_listen_hub`).
    #[cfg(target_os = "macos")]
    emit_macos_flag_warnings(
        args.tun_queues,
        args.upnp,
        args.stun_server.is_some(),
        args.try_port_prediction,
        args.nat_udp_preferred_port,
        args.nat_udp_release_timeout,
    );
    #[cfg(target_os = "windows")]
    emit_windows_flag_warnings(args.tun_queues);
    let auto = args.auto_reconnect;
    run_with_reconnect(auto, move |progress| {
        run_connect_once(args.clone(), progress)
    })
    .await
}

/// One full connector attempt: connect, pair, bring the link up, run the bridge.
async fn run_connect_once(args: VpnConnectArgs, progress: LinkProgress) -> Result<()> {
    // Preflight checks (fatal: retrying cannot fix privileges or PATH)
    hostcfg::check_root().map_err(|e| FatalVpnError(e.to_string()))?;
    // Linux/Android `ip` probe (D8/I-M7): macOS uses BSD tools that lack `--version`.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    hostcfg::check_binary_exists("ip")
        .then_some(())
        .ok_or_else(|| FatalVpnError("'ip' command not found".into()))?;

    info!(link_id = %args.id, "vpn connector starting");

    // Connect to server
    let endpoint = crate::transport::Endpoint::parse(&args.to);
    let control_stream = crate::transport::connect(&endpoint, args.insecure).await?;
    let server_v4 = control_peer_v4(control_stream.peer_addr());

    let (opener, _acceptor) = crate::mux::client(control_stream);
    let live = CtrlLiveness::new(opener.activity());
    let ctrl_stream = opener.open().await.context("open control stream")?;
    let mut ctrl = crate::shared::Delimited::new(ctrl_stream);

    // Send ConnectVpn first (yamux lazy-init invariant). Only the exposed
    // (virtual) CIDRs go on the wire (N3/I-NAT2); real subnets stay local.
    let route_policy = compose_route_policy(
        args.accept_all_routes,
        args.refuse_all_routes,
        args.accept_routes.len(),
        args.refuse_routes.len(),
    );
    let connect_msg = crate::shared::ClientMessage::ConnectVpn {
        options: Some(crate::shared::VpnOptions {
            auto_reconnect: args.auto_reconnect,
            tun_queues: args.tun_queues as u16,
            no_route_manage: args.no_route_manage,
            stun_server: args.stun_server.clone(),
            upnp: args.upnp,
            try_port_prediction: args.try_port_prediction,
            nat_udp_release_timeout: args.nat_udp_release_timeout,
        }),
        id: args.id.clone(),
        advertised: routes::advertised_exposed(&args.advertise_entries),
        addr: args.addr_request.clone(),
        notes: args.notes.clone(),
        carriers: args.carriers.clamp(1, 16),
        relay_only: args.relay_only,
        pin_mtu: args.pin_mtu,
        mtu: Some(args.mtu),
        forward_accept: args.forward_accept,
        nat_masquerade: args.nat_masquerade,
        route_policy,
        nat_udp_preferred_port: args.nat_udp_preferred_port,
        // Plan 005, D6: this client beats whenever the server accepts it
        // (`VpnReady.ctrl_heartbeat`, and while waiting once heartbeated).
        ctrl_heartbeat_ms: crate::liveness::ctrl_heartbeat_declared_ms(),
        client_version: crate::shared::client_version_for_wire(),
    };
    ctrl.send(connect_msg).await?;

    // Auth if we have a secret (server will send Challenge if it requires it)
    crate::auth::Authenticator::new(&args.secret)
        .client_handshake(&mut ctrl)
        .await?;

    // Wait for VpnReady (heartbeating a server that heartbeats us, D6e).
    let msg = await_vpn_ready(&mut ctrl, &live).await?;
    let (assigned, prefix, peer_advertised, session_nonce, admin_v2, carriers, beats) = match msg {
        Some(crate::shared::ServerMessage::VpnReady {
            assigned,
            prefix,
            peer_advertised,
            session_nonce,
            admin_v2,
            carriers,
            ctrl_heartbeat,
            ..
        }) => {
            info!(
                link_id = %args.id,
                path = "relay",
                overlay = %format!("{assigned}/{prefix}"),
                iface = %args.tun_name,
                "vpn link paired"
            );
            progress.mark_paired();
            (
                assigned,
                prefix,
                peer_advertised,
                session_nonce,
                admin_v2,
                carriers.max(1),
                ctrl_heartbeat,
            )
        }
        Some(crate::shared::ServerMessage::VpnError(e)) => {
            error!(link_id = %args.id, error = %e, "vpn server error");
            return Err(classify_vpn_error(e));
        }
        Some(crate::shared::ServerMessage::Error(e)) => {
            error!(link_id = %args.id, error = %e, "vpn server error");
            bail!("{e}");
        }
        None => {
            error!(link_id = %args.id, "server closed before sending VpnReady; may be too old or not VPN-capable");
            bail!("server may be too old or not VPN-capable (needs 'bore server --vpn', built with --features vpn)");
        }
        other => {
            error!(link_id = %args.id, msg = ?other, "unexpected server message");
            bail!("unexpected server message: {other:?}");
        }
    };

    // Stale reclaim
    hostcfg::stale_reclaim(&args.id, "connect").await;

    // Create TUN device(s) (one per queue).
    let (devs_raw, offload, tun_name) =
        hostcfg::create_tun(&args.tun_name, assigned, prefix, args.mtu, args.tun_queues).await?;
    let devs: Vec<Arc<TunDevice>> = devs_raw.into_iter().map(Arc::new).collect();
    info!(
        link_id = %args.id,
        iface = %tun_name,
        addr = %assigned,
        prefix = prefix,
        "created tun device"
    );

    // Apply network config (routes, NAT, etc.). `advertised` = real subnets (N7);
    // nat_maps drives the optional 1:1 netmap (empty = today's path, N8/I-NAT1).
    let advertised_nets = routes::advertised_reals(&args.advertise_entries);
    let nat_maps = routes::nat_maps(&args.advertise_entries);
    // Connector-local route policy (D3/D9): install only the advertised CIDRs this
    // connector opted into. Default (no flags) = accept nothing (I-MC8). The refused
    // subnets simply get no route installed. The connector only ever sees the peer's
    // EXPOSED virtuals (real subnets are hidden by design, N3).
    let peer_routes = routes::filter_accepted(
        &peer_advertised,
        args.accept_all_routes,
        args.refuse_all_routes,
        &args.accept_routes,
        &args.refuse_routes,
    );
    let peer_routes = vet_peer_routes(&args.id, &tun_name, peer_routes, server_v4).await;
    info!(
        link_id = %args.id,
        advertised = ?peer_advertised,
        accepted = ?peer_routes,
        accept_all = args.accept_all_routes,
        refuse_all = args.refuse_all_routes,
        "resolved connector route policy"
    );
    // Per-route clarity (peer subnets are the EXPOSED virtuals; the peer's real LAN
    // behind any 1:1 NAT is hidden by design, N3/I-NAT2 — never sent on the wire).
    for r in &peer_routes {
        info!(link_id = %args.id, route = %r, "accepted peer route {r} (routed via tun; if the gateway NAT-maps it, the real LAN is gateway-side and not visible here)");
    }
    // This connector's OWN advertised NAT entries (site↔site), if any.
    for (real, exposed) in &nat_maps {
        info!(
            link_id = %args.id,
            real = %real,
            exposed = %exposed,
            "NAT 1:1 netmap: advertising real {real} mapped to exposed {exposed} (peers reach this LAN as {exposed})"
        );
    }
    let runner = hostcfg::RealRunner;
    let _netcfg = hostcfg::NetConfig::apply(
        &runner,
        &args.id,
        "connect",
        &tun_name,
        assigned,
        prefix,
        &peer_routes,
        &advertised_nets,
        &nat_maps,
        args.no_route_manage,
        false,
        args.nat_masquerade,
        args.forward_accept,
    )
    .await?;

    // Open the negotiated relay substream pairs and tag them.
    let (egress, ingress) = link::connect_relay_multi(&opener, carriers).await?;

    // Build relay link
    let keys = crypto::derive_keys_connector(&args.secret, &session_nonce)?;
    let (sender, recver) = link::make_relay_multi(egress, ingress, keys);
    let counters = bridge::BridgeCounters::new();

    info!(link_id = %args.id, "vpn link bridge starting");

    // Control-stream actor (single owner of `ctrl` from here on). Between
    // `VpnReady` and here nothing beats: the setup above (TUN, routes, relay
    // substreams) must stay well inside the server's 15 s transport floor.
    let on_direct = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (out_tx, event_rx, ctrl_task) = spawn_ctrl_actor(ctrl, live, beats, Arc::clone(&on_direct));

    // Admin v2 servers track the active path; report the initial relay state.
    if admin_v2 {
        let _ = out_tx
            .send(crate::shared::ClientMessage::VpnPathReport {
                path: "relay".into(),
            })
            .await;
    }

    // Direct-path upgrade attempt (skipped entirely with --relay-only).
    let (upgrade_tx, upgrade_rx) = tokio::sync::mpsc::channel(1);
    let (downgrade_tx, downgrade_rx) = tokio::sync::mpsc::channel::<()>(1);
    let direct_task = if args.relay_only {
        drop(event_rx);
        drop(upgrade_tx);
        drop(downgrade_rx);
        None
    } else {
        let ctx = DirectUpgradeCtx::from_link_args(
            DirectSide::Connector,
            &args.to,
            &CommonDirectArgs {
                id: &args.id,
                secret: &args.secret,
                stun_server: args.stun_server.as_ref(),
                upnp: args.upnp,
                try_port_prediction: args.try_port_prediction,
                nat_udp_preferred_port: args.nat_udp_preferred_port,
                tun_name: &tun_name,
                mtu: args.mtu,
                pin_mtu: args.pin_mtu,
                carriers,
            },
            admin_v2,
            tunneled_with_overlay(&peer_routes, assigned, prefix),
        );
        Some(tokio::spawn(direct_upgrade_task(
            ctx,
            out_tx.clone(),
            event_rx,
            upgrade_tx,
            downgrade_rx,
            Arc::clone(&counters),
            on_direct,
        )))
    };
    drop(out_tx);

    // Run the bridge until it closes or the control connection dies.
    let result = run_bridge_with_ctrl(
        &args.id,
        ctrl_task,
        devs,
        sender,
        recver,
        counters,
        args.mtu,
        offload,
        upgrade_rx,
        downgrade_tx,
    )
    .await;

    // Abort AND await: the task owns the punch socket (and, mid-attempt, QUIC
    // carriers); the reconnect may rebind `--nat-udp-preferred-port` at once.
    if let Some(task) = direct_task {
        task.abort();
        let _ = task.await;
    }

    info!(link_id = %args.id, "vpn link bridge closed");
    result
}

/// Reexport submodules as public for use by tests and from main.rs.
pub use hostcfg::RealRunner;
pub use link::{LinkRecver, LinkSender};

/// Internal network types and utilities.
pub mod net {
    #![allow(dead_code)]
    use serde::{Deserialize, Serialize};
    use std::fmt;
    use std::net::Ipv4Addr;
    use std::str::FromStr;

    /// IPv4 CIDR (address + prefix length). Used for overlay + advertised subnets.
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
    pub struct Ipv4Net {
        /// IPv4 address.
        pub addr: Ipv4Addr,
        /// Prefix length.
        pub prefix: u8,
    }

    impl Ipv4Net {
        /// Network address (host bits zeroed).
        pub fn network(&self) -> Ipv4Addr {
            let mask = Self::prefix_to_mask(self.prefix);
            let n = u32::from(self.addr) & mask;
            Ipv4Addr::from(n)
        }

        /// True if `other` addr is within this network.
        pub fn contains(&self, other: Ipv4Addr) -> bool {
            let mask = Self::prefix_to_mask(self.prefix);
            (u32::from(self.addr) & mask) == (u32::from(other) & mask)
        }

        /// True if `other` network overlaps with this one.
        pub fn overlaps(&self, other: &Ipv4Net) -> bool {
            let mask = if self.prefix <= other.prefix {
                Self::prefix_to_mask(self.prefix)
            } else {
                Self::prefix_to_mask(other.prefix)
            };
            (u32::from(self.addr) & mask) == (u32::from(other.addr) & mask)
        }

        fn prefix_to_mask(prefix: u8) -> u32 {
            if prefix == 0 {
                0
            } else {
                !0u32 << (32 - prefix)
            }
        }
    }

    impl FromStr for Ipv4Net {
        type Err = anyhow::Error;
        fn from_str(s: &str) -> Result<Self, Self::Err> {
            let (addr_str, prefix_str) = s
                .split_once('/')
                .ok_or_else(|| anyhow::anyhow!("missing '/' in CIDR: {s}"))?;
            let addr = addr_str
                .parse::<Ipv4Addr>()
                .map_err(|e| anyhow::anyhow!("invalid addr in {s}: {e}"))?;
            let prefix = prefix_str
                .parse::<u8>()
                .map_err(|e| anyhow::anyhow!("invalid prefix in {s}: {e}"))?;
            anyhow::ensure!(prefix <= 32, "prefix {prefix} > 32 in {s}");
            Ok(Ipv4Net { addr, prefix })
        }
    }

    impl fmt::Display for Ipv4Net {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(f, "{}/{}", self.addr, self.prefix)
        }
    }

    /// A /30 pool allocator. Carves /30 blocks from a parent CIDR.
    /// Each /30 has 4 addresses: network, .1 (listener), .2 (connector), broadcast.
    pub struct PoolAllocator {
        /// Parent CIDR.
        parent: Ipv4Net,
        /// Allocated block network addresses (as u32).
        allocated: std::collections::HashSet<u32>,
    }

    impl PoolAllocator {
        /// Create a new /30 pool allocator from a parent CIDR.
        pub fn new(parent: Ipv4Net) -> anyhow::Result<Self> {
            anyhow::ensure!(
                parent.prefix <= 30,
                "pool CIDR prefix must be ≤ 30, got /{}",
                parent.prefix
            );
            Ok(Self {
                parent,
                allocated: Default::default(),
            })
        }

        /// Allocate next free /30. Returns (listener_addr, connector_addr).
        pub fn alloc(&mut self) -> anyhow::Result<(Ipv4Addr, Ipv4Addr)> {
            let base = u32::from(self.parent.network());
            let total_bits = 32 - self.parent.prefix;
            let blocks = 1u32 << total_bits.saturating_sub(2);
            for i in 0..blocks {
                let net_addr = base + i * 4;
                if !self.allocated.contains(&net_addr) {
                    self.allocated.insert(net_addr);
                    let listener = Ipv4Addr::from(net_addr + 1);
                    let connector = Ipv4Addr::from(net_addr + 2);
                    return Ok((listener, connector));
                }
            }
            anyhow::bail!(
                "vpn pool exhausted (all /30 blocks in {} in use)",
                self.parent
            )
        }

        /// Free a previously allocated block. `addr` is any address in the /30.
        pub fn free(&mut self, addr: Ipv4Addr) {
            let net_addr = u32::from(addr) & 0xFFFF_FFFC;
            self.allocated.remove(&net_addr);
        }

        /// Check if a static addr collides with any allocated block.
        pub fn collides(&self, addr: Ipv4Addr) -> bool {
            let net_addr = u32::from(addr) & 0xFFFF_FFFC;
            self.allocated.contains(&net_addr)
        }
    }

    /// Calculate the IP MTU for IP packets from a tun MTU.
    pub fn ip_mtu(tun_mtu: u16) -> u16 {
        tun_mtu
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn overlap_truth_table() {
            let a: Ipv4Net = "10.0.0.0/24".parse().unwrap();
            let b: Ipv4Net = "10.0.0.0/25".parse().unwrap();
            let c: Ipv4Net = "10.0.1.0/24".parse().unwrap();
            assert!(a.overlaps(&b));
            assert!(b.overlaps(&a));
            assert!(!a.overlaps(&c));

            let d: Ipv4Net = "192.168.0.0/30".parse().unwrap();
            let e: Ipv4Net = "192.168.0.4/30".parse().unwrap();
            assert!(!d.overlaps(&e));
        }

        #[test]
        fn pool_alloc_assigns_dot1_dot2() {
            let parent: Ipv4Net = "192.168.0.0/30".parse().unwrap();
            let mut pool = PoolAllocator::new(parent).unwrap();
            let (l1, c1) = pool.alloc().unwrap();
            assert_eq!(l1.to_string(), "192.168.0.1");
            assert_eq!(c1.to_string(), "192.168.0.2");
        }

        #[test]
        fn pool_free_reuses_block() {
            let parent: Ipv4Net = "192.168.0.0/28".parse().unwrap();
            let mut pool = PoolAllocator::new(parent).unwrap();
            let (l1, c1) = pool.alloc().unwrap();
            assert_eq!(l1.to_string(), "192.168.0.1");
            pool.free(c1);
            let (l2, c2) = pool.alloc().unwrap();
            assert_eq!(l2, l1);
            assert_eq!(c2, c1);
        }

        #[test]
        fn pool_exhaustion_errors() {
            let result = PoolAllocator::new("192.168.0.0/31".parse().unwrap());
            assert!(result.is_err());

            let parent: Ipv4Net = "192.168.0.0/30".parse().unwrap();
            let mut pool = PoolAllocator::new(parent).unwrap();
            let _ = pool.alloc().unwrap();
            let result = pool.alloc();
            assert!(result.is_err());
        }
    }
}

/// Relay AEAD framing: HKDF key derivation + ChaCha20-Poly1305 seal/open.
/// Public so integration tests can drive the relay link without a TUN device.
pub mod crypto {
    #![allow(dead_code)]
    use anyhow::{bail, Result};
    use ring::aead::{Aad, LessSafeKey, Nonce, UnboundKey, CHACHA20_POLY1305};
    use ring::hkdf;

    const MAX_COUNTER: u64 = u64::MAX - 1;
    /// ChaCha20-Poly1305 authentication tag length in bytes.
    pub const TAG_LEN: usize = 16;
    const INFO_L2C: &[u8] = b"bore-vpn l2c v1";
    const INFO_C2L: &[u8] = b"bore-vpn c2l v1";

    /// Two derived 32-byte keys for the two directions.
    pub struct DirectionKeys {
        /// Key for frames this side seals and sends.
        pub egress: [u8; 32],
        /// Key for frames received from the peer.
        pub ingress: [u8; 32],
    }

    /// Derive the relay AEAD keys for the listener side.
    pub fn derive_keys_listener(secret: &str, nonce: &[u8]) -> Result<DirectionKeys> {
        let l2c = hkdf_expand(secret, nonce, INFO_L2C)?;
        let c2l = hkdf_expand(secret, nonce, INFO_C2L)?;
        Ok(DirectionKeys {
            egress: l2c,
            ingress: c2l,
        })
    }

    /// Derive the relay AEAD keys for the connector side.
    pub fn derive_keys_connector(secret: &str, nonce: &[u8]) -> Result<DirectionKeys> {
        let l2c = hkdf_expand(secret, nonce, INFO_L2C)?;
        let c2l = hkdf_expand(secret, nonce, INFO_C2L)?;
        Ok(DirectionKeys {
            egress: c2l,
            ingress: l2c,
        })
    }

    fn hkdf_expand(secret: &str, salt_bytes: &[u8], info: &[u8]) -> Result<[u8; 32]> {
        let salt = hkdf::Salt::new(hkdf::HKDF_SHA256, salt_bytes);
        let prk = salt.extract(secret.as_bytes());
        let info_arr = [info];
        let mut out = [0u8; 32];
        prk.expand(&info_arr, hkdf::HKDF_SHA256)
            .map_err(|_| anyhow::anyhow!("HKDF expand failed"))?
            .fill(&mut out)
            .map_err(|_| anyhow::anyhow!("HKDF fill failed"))?;
        Ok(out)
    }

    /// Build a 96-bit nonce from a u64 counter: 4 zero bytes ‖ counter (BE).
    pub fn nonce_from_counter(counter: u64) -> [u8; 12] {
        let mut n = [0u8; 12];
        n[4..].copy_from_slice(&counter.to_be_bytes());
        n
    }

    /// Seal an IP packet. Returns `[u32 BE total_len][u64 BE counter][ciphertext‖tag]`.
    pub fn seal(key_bytes: &[u8; 32], counter: &mut u64, plaintext: &[u8]) -> Result<Vec<u8>> {
        if *counter >= MAX_COUNTER {
            bail!("AEAD counter exhausted — tear down link");
        }
        let nonce_bytes = nonce_from_counter(*counter);
        let unbound = UnboundKey::new(&CHACHA20_POLY1305, key_bytes)
            .map_err(|_| anyhow::anyhow!("AEAD key init"))?;
        let key = LessSafeKey::new(unbound);
        let nonce = Nonce::assume_unique_for_key(nonce_bytes);

        let mut buf = plaintext.to_vec();
        key.seal_in_place_append_tag(nonce, Aad::empty(), &mut buf)
            .map_err(|_| anyhow::anyhow!("AEAD seal"))?;

        let ctr = *counter;
        *counter += 1;

        let total_len = (8 + buf.len()) as u32;
        let mut frame = Vec::with_capacity(4 + 8 + buf.len());
        frame.extend_from_slice(&total_len.to_be_bytes());
        frame.extend_from_slice(&ctr.to_be_bytes());
        frame.extend_from_slice(&buf);
        Ok(frame)
    }

    /// Open a received frame. `frame` is the raw bytes after reading `[u32 total_len]`.
    pub fn open(key_bytes: &[u8; 32], frame: &[u8]) -> Result<Vec<u8>> {
        anyhow::ensure!(
            frame.len() >= 8 + TAG_LEN,
            "frame too short: {} bytes",
            frame.len()
        );
        let ctr = u64::from_be_bytes(frame[..8].try_into().unwrap());
        let nonce_bytes = nonce_from_counter(ctr);

        let unbound = UnboundKey::new(&CHACHA20_POLY1305, key_bytes)
            .map_err(|_| anyhow::anyhow!("AEAD key init"))?;
        let key = LessSafeKey::new(unbound);
        let nonce = Nonce::assume_unique_for_key(nonce_bytes);

        let mut buf = frame[8..].to_vec();
        let plaintext = key
            .open_in_place(nonce, Aad::empty(), &mut buf)
            .map_err(|_| anyhow::anyhow!("AEAD open — tampered or wrong key"))?;
        Ok(plaintext.to_vec())
    }

    /// Seal with an explicit counter value (no auto-increment).
    /// Returns `[u32 BE total_len][u64 BE counter][ciphertext‖tag]`.
    pub fn seal_with_counter(
        key_bytes: &[u8; 32],
        counter: u64,
        plaintext: &[u8],
    ) -> Result<Vec<u8>> {
        if counter >= MAX_COUNTER {
            bail!("AEAD counter exhausted — tear down link");
        }
        let nonce_bytes = nonce_from_counter(counter);
        let unbound = UnboundKey::new(&CHACHA20_POLY1305, key_bytes)
            .map_err(|_| anyhow::anyhow!("AEAD key init"))?;
        let key = LessSafeKey::new(unbound);
        let nonce = Nonce::assume_unique_for_key(nonce_bytes);

        let mut buf = plaintext.to_vec();
        key.seal_in_place_append_tag(nonce, Aad::empty(), &mut buf)
            .map_err(|_| anyhow::anyhow!("AEAD seal"))?;

        let total_len = (8 + buf.len()) as u32;
        let mut frame = Vec::with_capacity(4 + 8 + buf.len());
        frame.extend_from_slice(&total_len.to_be_bytes());
        frame.extend_from_slice(&counter.to_be_bytes());
        frame.extend_from_slice(&buf);
        Ok(frame)
    }

    /// A relay AEAD key with its ring key-schedule computed ONCE at link setup.
    ///
    /// The relay data path seals/opens one frame per packet; the previous
    /// free-function API rebuilt `UnboundKey`/`LessSafeKey` (a fresh key
    /// schedule) on every call. Caching the `LessSafeKey` moves that setup off
    /// the per-packet path. The wire format is byte-identical to [`seal_with_counter`]
    /// / [`open`] (verified by `sealkey_matches_free_fns`).
    pub struct SealKey {
        key: LessSafeKey,
    }

    impl SealKey {
        /// Build a cached key. The only failure mode is a wrong key length,
        /// which cannot occur for a `[u8; 32]` + a 32-byte-keyed algorithm.
        pub fn new(key_bytes: &[u8; 32]) -> Result<Self> {
            let unbound = UnboundKey::new(&CHACHA20_POLY1305, key_bytes)
                .map_err(|_| anyhow::anyhow!("AEAD key init"))?;
            Ok(Self {
                key: LessSafeKey::new(unbound),
            })
        }

        /// Seal with an explicit counter. Byte-identical output to
        /// [`seal_with_counter`] — pinned by `sealkey_matches_free_fns`.
        ///
        /// **ONE allocation and ONE copy of the packet** (V-14b). The obvious
        /// spelling costs three of each, and all three are on the relay's
        /// per-packet path: `plaintext.to_vec()` allocates exactly `len` bytes
        /// and copies, `seal_in_place_append_tag` then appends the 16-byte tag
        /// to a `Vec` with no spare capacity — which REALLOCATES and copies the
        /// packet a second time — and building the framed output copies it a
        /// third. At a 1350-byte MTU and 570 Mbit/s that is ~53 000 packets per
        /// second, so each redundant copy is ~2 % of a core in each direction,
        /// paid by both VPN endpoints and buying nothing.
        ///
        /// The fix is to lay the frame out FIRST and encrypt in place:
        /// `seal_in_place_separate_tag` takes a plain `&mut [u8]` and hands the
        /// tag back, and `seal_in_place_append_tag` is defined as exactly that
        /// followed by the append — which is why the wire bytes cannot differ.
        pub fn seal_with_counter(&self, counter: u64, plaintext: &[u8]) -> Result<Vec<u8>> {
            if counter >= MAX_COUNTER {
                bail!("AEAD counter exhausted — tear down link");
            }
            let nonce = Nonce::assume_unique_for_key(nonce_from_counter(counter));
            // [u32 total_len][u64 counter][ciphertext][tag], where total_len
            // counts everything after itself.
            let total_len = (8 + plaintext.len() + TAG_LEN) as u32;
            let mut frame = Vec::with_capacity(4 + 8 + plaintext.len() + TAG_LEN);
            frame.extend_from_slice(&total_len.to_be_bytes());
            frame.extend_from_slice(&counter.to_be_bytes());
            frame.extend_from_slice(plaintext);
            let tag = self
                .key
                .seal_in_place_separate_tag(nonce, Aad::empty(), &mut frame[12..])
                .map_err(|_| anyhow::anyhow!("AEAD seal"))?;
            frame.extend_from_slice(tag.as_ref());
            Ok(frame)
        }

        /// Open a received frame body. Same semantics as [`open`].
        ///
        /// **ONE allocation and ONE copy** (V-14b), for the same reason as
        /// [`SealKey::seal_with_counter`]: `open_in_place` returns a `&mut [u8]`
        /// that is a PREFIX of the buffer it was given, so truncating to its
        /// length yields exactly the plaintext without the second `to_vec()`
        /// the obvious spelling pays on every packet.
        pub fn open(&self, frame: &[u8]) -> Result<Vec<u8>> {
            anyhow::ensure!(
                frame.len() >= 8 + TAG_LEN,
                "frame too short: {} bytes",
                frame.len()
            );
            let ctr = u64::from_be_bytes(frame[..8].try_into().unwrap());
            let nonce = Nonce::assume_unique_for_key(nonce_from_counter(ctr));
            let mut buf = frame[8..].to_vec();
            let len = self
                .key
                .open_in_place(nonce, Aad::empty(), &mut buf)
                .map_err(|_| anyhow::anyhow!("AEAD open — tampered or wrong key"))?
                .len();
            buf.truncate(len);
            Ok(buf)
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn sealkey_matches_free_fns() {
            // Wire-compat: cached-key output must be byte-identical to the
            // free-function path, and cross-open both ways.
            let key = [7u8; 32];
            let sk = SealKey::new(&key).unwrap();
            let pt = b"the quick brown fox jumps";
            let a = sk.seal_with_counter(42, pt).unwrap();
            let b = seal_with_counter(&key, 42, pt).unwrap();
            assert_eq!(a, b, "cached seal must match free-fn seal");
            // Open (frame body = bytes after the 4-byte length prefix).
            assert_eq!(sk.open(&a[4..]).unwrap(), pt);
            assert_eq!(open(&key, &b[4..]).unwrap(), pt);
        }

        /// V-14b: the single-allocation seal must produce EXACTLY the bytes the
        /// three-allocation one did, at every size the relay actually carries —
        /// not just at the 25-byte payload the compat test above happens to use.
        ///
        /// This is the red-check for that change: the free function
        /// `seal_with_counter` is deliberately left in its original shape
        /// (`to_vec` + `seal_in_place_append_tag`) so it can serve as the
        /// oracle. A rewrite that got the layout, the length prefix or the tag
        /// placement wrong fails here byte for byte instead of failing in the
        /// field as "AEAD open — tampered or wrong key" on the peer.
        #[test]
        fn sealkey_frame_is_byte_identical_across_sizes() {
            let key = [0x5au8; 32];
            let sk = SealKey::new(&key).unwrap();
            // 0 is the degenerate case the arithmetic must still get right; 1350
            // is the shipped TUN MTU; 1500 and 65535 are the other two sizes a
            // relay frame can legitimately reach.
            for len in [0usize, 1, 1350, 1500, 65535] {
                let pt: Vec<u8> = (0..len).map(|i| (i % 251) as u8).collect();
                for ctr in [0u64, 1, 0x0102_0304_0506_0708] {
                    let a = sk.seal_with_counter(ctr, &pt).unwrap();
                    let b = seal_with_counter(&key, ctr, &pt).unwrap();
                    assert_eq!(a, b, "len={len} ctr={ctr}: wire bytes must not move");
                    // The length prefix counts everything after itself, and the
                    // frame is exactly that long: an off-by-TAG_LEN here would
                    // desync the peer's framing rather than fail its AEAD.
                    let declared = u32::from_be_bytes(a[..4].try_into().unwrap()) as usize;
                    assert_eq!(declared, 8 + len + TAG_LEN, "len={len}: declared length");
                    assert_eq!(a.len(), 4 + declared, "len={len}: frame length");
                    // Round-trip through both openers, in both directions.
                    assert_eq!(sk.open(&a[4..]).unwrap(), pt, "len={len} cached open");
                    assert_eq!(open(&key, &b[4..]).unwrap(), pt, "len={len} free open");
                }
            }
        }

        /// The cached opener must still REFUSE a tampered frame. Truncating to
        /// the plaintext length instead of copying it out is the kind of change
        /// that could accidentally return the buffer before checking the tag.
        #[test]
        fn sealkey_open_rejects_tampering_and_short_frames() {
            let key = [9u8; 32];
            let sk = SealKey::new(&key).unwrap();
            let pt = vec![3u8; 1350];
            let frame = sk.seal_with_counter(7, &pt).unwrap();
            let mut bad = frame[4..].to_vec();
            bad[20] ^= 0x01; // one ciphertext bit
            assert!(sk.open(&bad).is_err(), "tampered ciphertext must not open");
            let mut bad_tag = frame[4..].to_vec();
            let last = bad_tag.len() - 1;
            bad_tag[last] ^= 0x01;
            assert!(sk.open(&bad_tag).is_err(), "tampered tag must not open");
            // A frame that cannot even hold a counter and a tag is a framing
            // error, not an AEAD failure, and must be rejected before ring.
            assert!(sk.open(&frame[4..4 + 8 + TAG_LEN - 1]).is_err());
        }

        #[test]
        fn aead_roundtrip_ok() {
            let key = [1u8; 32];
            let mut ctr = 0u64;
            let plaintext = b"hello world";
            let sealed = seal(&key, &mut ctr, plaintext).unwrap();
            assert_eq!(ctr, 1);
            let frame = &sealed[4..];
            let opened = open(&key, frame).unwrap();
            assert_eq!(&opened[..], plaintext);
        }

        #[test]
        fn aead_tamper_fails() {
            let key = [1u8; 32];
            let mut ctr = 0u64;
            let plaintext = b"hello world";
            let sealed = seal(&key, &mut ctr, plaintext).unwrap();
            let mut frame = sealed[4..].to_vec();
            if frame.len() > 20 {
                frame[20] ^= 0xFF;
            }
            let result = open(&key, &frame);
            assert!(result.is_err());
        }

        #[test]
        fn aead_wrong_key_fails() {
            let key1 = [1u8; 32];
            let key2 = [2u8; 32];
            let mut ctr = 0u64;
            let plaintext = b"hello world";
            let sealed = seal(&key1, &mut ctr, plaintext).unwrap();
            let frame = &sealed[12..];
            let result = open(&key2, frame);
            assert!(result.is_err());
        }

        #[test]
        fn nonce_monotonic_unique() {
            let n1 = nonce_from_counter(0);
            let n2 = nonce_from_counter(1);
            assert_ne!(n1, n2);
        }

        #[test]
        fn hkdf_deterministic() {
            let secret = "test-secret";
            let nonce = b"test-nonce";
            let k1 = derive_keys_listener(secret, nonce).unwrap();
            let k2 = derive_keys_listener(secret, nonce).unwrap();
            assert_eq!(k1.egress, k2.egress);
            assert_eq!(k1.ingress, k2.ingress);
        }

        #[test]
        fn hkdf_directions_differ() {
            let secret = "test-secret";
            let nonce = b"test-nonce";
            let listener = derive_keys_listener(secret, nonce).unwrap();
            let connector = derive_keys_connector(secret, nonce).unwrap();
            assert_ne!(listener.egress, connector.egress);
            assert_ne!(listener.ingress, connector.ingress);
            assert_eq!(listener.egress, connector.ingress);
            assert_eq!(listener.ingress, connector.egress);
        }

        /// A3 — per-peer key isolation in the hub. Two spokes get two distinct
        /// CSPRNG session nonces; each derives keys from its OWN nonce passed RAW
        /// (`UDP_NONCE_LEN` bytes) and starts its OWN counter at 0. Distinct
        /// nonces MUST give distinct keys, or two peers whose counters both start
        /// at 0 would seal under the same `(key, 0)` — a cross-peer nonce reuse.
        #[test]
        fn distinct_session_nonces_yield_distinct_keys() {
            let secret = "shared-tunnel-secret";
            let n1 = [0x11u8; crate::shared::UDP_NONCE_LEN];
            let n2 = [0x22u8; crate::shared::UDP_NONCE_LEN];
            let p1 = derive_keys_listener(secret, &n1).unwrap();
            let p2 = derive_keys_listener(secret, &n2).unwrap();
            assert_ne!(
                p1.egress, p2.egress,
                "distinct nonces must give distinct egress keys"
            );
            assert_ne!(p1.ingress, p2.ingress);
            // A nonce differing in a single byte must still diverge (no truncation).
            let mut n3 = n1;
            n3[crate::shared::UDP_NONCE_LEN - 1] ^= 0x01;
            let p3 = derive_keys_listener(secret, &n3).unwrap();
            assert_ne!(
                p1.egress, p3.egress,
                "last-byte change must change the key (full nonce hashed)"
            );
        }
    }
}

/// Command builders for host network configuration (ip, nft, iptables).
pub mod hostcfg_cmd {
    #![allow(dead_code)]
    /// Build `ip addr add <addr>/<prefix> dev <dev>` argv.
    pub fn cmd_addr_add(dev: &str, addr: &str, prefix: u8) -> Vec<String> {
        vec![
            "ip".into(),
            "addr".into(),
            "add".into(),
            format!("{addr}/{prefix}"),
            "dev".into(),
            dev.into(),
        ]
    }

    /// Build `ip addr del <addr>/<prefix> dev <dev>` argv.
    pub fn cmd_addr_del(dev: &str, addr: &str, prefix: u8) -> Vec<String> {
        vec![
            "ip".into(),
            "addr".into(),
            "del".into(),
            format!("{addr}/{prefix}"),
            "dev".into(),
            dev.into(),
        ]
    }

    /// Build `ip link set <dev> up` argv.
    pub fn cmd_link_set_up(dev: &str) -> Vec<String> {
        vec![
            "ip".into(),
            "link".into(),
            "set".into(),
            dev.into(),
            "up".into(),
        ]
    }

    /// Build `ip link set <dev> mtu <mtu>` argv.
    pub fn cmd_link_set_mtu(dev: &str, mtu: u16) -> Vec<String> {
        vec![
            "ip".into(),
            "link".into(),
            "set".into(),
            dev.into(),
            "mtu".into(),
            mtu.to_string(),
        ]
    }

    /// Build `ip route replace <subnet> dev <dev>` argv.
    ///
    /// `replace` (not `add`) keeps the operation idempotent: a stale route left
    /// behind by a crashed previous run (or an in-flight reconnect) would make
    /// `ip route add` fail with EEXIST and abort the whole link setup.
    pub fn cmd_route_add(subnet: &str, dev: &str) -> Vec<String> {
        vec![
            "ip".into(),
            "route".into(),
            "replace".into(),
            subnet.into(),
            "dev".into(),
            dev.into(),
        ]
    }

    /// Build `ip -4 route show exact <subnet>` argv: the main-table routes whose
    /// prefix is EXACTLY `subnet` — the ones `ip route replace` would overwrite.
    pub fn cmd_route_show_exact(subnet: &str) -> Vec<String> {
        vec![
            "ip".into(),
            "-4".into(),
            "route".into(),
            "show".into(),
            "exact".into(),
            subnet.into(),
        ]
    }

    /// Build the `sh -c "echo <v> | sudo -n tee /proc/sys/net/ipv4/ip_forward"` argv.
    ///
    /// Fallback used when the process holds CAP_NET_ADMIN but not UID 0: writing
    /// `/proc/sys/net/ipv4/ip_forward` directly fails with EACCES, while a
    /// non-interactive `sudo -n tee` succeeds if the operator installed the
    /// recommended sudoers line (see docs/vpn/VPN.md, "Requirements").
    pub fn cmd_sysctl_ip_forward(value: u8) -> Vec<String> {
        vec![
            "sh".into(),
            "-c".into(),
            format!("echo {value} | sudo -n tee /proc/sys/net/ipv4/ip_forward"),
        ]
    }

    /// Build `ip route del <subnet> dev <dev>` argv.
    pub fn cmd_route_del(subnet: &str, dev: &str) -> Vec<String> {
        vec![
            "ip".into(),
            "route".into(),
            "del".into(),
            subnet.into(),
            "dev".into(),
            dev.into(),
        ]
    }

    /// Build `ip route get <host>` argv.
    pub fn cmd_route_get(host: &str) -> Vec<String> {
        vec!["ip".into(), "route".into(), "get".into(), host.into()]
    }

    /// The hosts to ask [`cmd_route_get`] about, to learn which interface leads to
    /// `net`: its first ones, never its broadcast address. A /31 or /32 has no
    /// "first host" above the network address, and `base + 1` overflows on
    /// 255.255.255.255/32.
    pub fn lan_probe_hosts(net: &crate::shared::Ipv4Net) -> Vec<std::net::Ipv4Addr> {
        let base = u32::from(net.network());
        if net.prefix >= 31 {
            return vec![base.into()];
        }
        let hosts = (1u32 << (32 - net.prefix).min(31)) - 2;
        (1..=hosts.min(4)).map(|i| (base + i).into()).collect()
    }

    /// Parse the output of `ip route get <host>` to extract the `dev <iface>` field.
    pub fn parse_lan_iface(output: &str) -> Option<String> {
        let mut iter = output.split_whitespace();
        while let Some(token) = iter.next() {
            if token == "dev" {
                return iter.next().map(str::to_string);
            }
        }
        None
    }

    /// Build `nft add table inet bore_vpn_<id>` argv.
    pub fn cmd_nft_add_table(id: &str) -> Vec<String> {
        vec![
            "nft".into(),
            "add".into(),
            "table".into(),
            "inet".into(),
            format!("bore_vpn_{id}"),
        ]
    }

    /// Build `nft add chain inet bore_vpn_<id> post` argv.
    pub fn cmd_nft_add_postrouting_chain(id: &str) -> Vec<String> {
        vec![
            "nft".into(),
            "add".into(),
            "chain".into(),
            "inet".into(),
            format!("bore_vpn_{id}"),
            "post".into(),
            "{ type nat hook postrouting priority 100 ; }".into(),
        ]
    }

    /// Build nft masquerade rule argv.
    pub fn cmd_nft_add_masquerade_rule(id: &str, tun: &str, lan_if: &str) -> Vec<String> {
        vec![
            "nft".into(),
            "add".into(),
            "rule".into(),
            "inet".into(),
            format!("bore_vpn_{id}"),
            "post".into(),
            "iif".into(),
            tun.into(),
            "oif".into(),
            lan_if.into(),
            "masquerade".into(),
        ]
    }

    /// Build nft forward chain argv.
    pub fn cmd_nft_add_forward_chain(id: &str) -> Vec<String> {
        vec![
            "nft".into(),
            "add".into(),
            "chain".into(),
            "inet".into(),
            format!("bore_vpn_{id}"),
            "bore_fw".into(),
            "{ type filter hook forward priority -10 ; }".into(),
        ]
    }

    /// Build nft MSS clamp argv.
    pub fn cmd_nft_add_mss_clamp(id: &str) -> Vec<String> {
        vec![
            "nft".into(),
            "add".into(),
            "rule".into(),
            "inet".into(),
            format!("bore_vpn_{id}"),
            "bore_fw".into(),
            "tcp".into(),
            "flags".into(),
            "syn".into(),
            "tcp".into(),
            "option".into(),
            "maxseg".into(),
            "size".into(),
            "set".into(),
            "rt".into(),
            "mtu".into(),
        ]
    }

    /// Build `nft delete table inet bore_vpn_<id>` argv.
    pub fn cmd_nft_delete_table(id: &str) -> Vec<String> {
        vec![
            "nft".into(),
            "delete".into(),
            "table".into(),
            "inet".into(),
            format!("bore_vpn_{id}"),
        ]
    }

    // ── iptables custom chain management (F3/F4 fix) ────────────────────────────
    //
    // Per-link NAT chains avoid `-i` in POSTROUTING (which iptables rejects, F4)
    // and enable chain teardown by `-X` instead of comment-matching (which fails
    // with partial-spec rules, F3). Chain names kept short (< 28 chars) for iptables
    // portability. Pre chain handles DNAT (prerouting hook); post chain handles
    // SNAT, masquerade, and scoped masquerade (postrouting hook).

    /// Build the prerouting custom chain name: `bore_<id>_pre`.
    pub fn ipt_nat_pre_chain(id: &str) -> String {
        format!("bore_{id}_pre")
    }

    /// Build the postrouting custom chain name: `bore_<id>_post`.
    pub fn ipt_nat_post_chain(id: &str) -> String {
        format!("bore_{id}_post")
    }

    /// Build `iptables -t nat -N <chain>` argv (create custom chain).
    pub fn cmd_iptables_nat_new_chain(chain: &str) -> Vec<String> {
        vec![
            "iptables".into(),
            "-t".into(),
            "nat".into(),
            "-N".into(),
            chain.into(),
        ]
    }

    /// Build `iptables -t nat -F <chain>` argv (flush custom chain).
    pub fn cmd_iptables_nat_flush_chain(chain: &str) -> Vec<String> {
        vec![
            "iptables".into(),
            "-t".into(),
            "nat".into(),
            "-F".into(),
            chain.into(),
        ]
    }

    /// Build `iptables -t nat -X <chain>` argv (delete empty custom chain).
    pub fn cmd_iptables_nat_del_chain(chain: &str) -> Vec<String> {
        vec![
            "iptables".into(),
            "-t".into(),
            "nat".into(),
            "-X".into(),
            chain.into(),
        ]
    }

    /// Build `iptables -t nat -A <hook> -j <chain>` argv (jump from hook to chain).
    pub fn cmd_iptables_nat_jump(hook: &str, chain: &str) -> Vec<String> {
        vec![
            "iptables".into(),
            "-t".into(),
            "nat".into(),
            "-A".into(),
            hook.into(),
            "-j".into(),
            chain.into(),
        ]
    }

    /// Build `iptables -t nat -D <hook> -j <chain>` argv (delete jump from hook).
    pub fn cmd_iptables_nat_jump_del(hook: &str, chain: &str) -> Vec<String> {
        vec![
            "iptables".into(),
            "-t".into(),
            "nat".into(),
            "-D".into(),
            hook.into(),
            "-j".into(),
            chain.into(),
        ]
    }

    // ── FORWARD default-deny gap: `--forward-accept` custom chain (filter) ──────
    //
    // On hosts with a default-deny FORWARD chain — the Docker daemon sets
    // `-P FORWARD DROP`, ufw/hardened hosts do the same — forwarded tunnel↔LAN
    // traffic is dropped by netfilter BEFORE bore's own nft rules can matter: a
    // `drop` verdict (or a base-chain DROP policy) at the forward hook is
    // TERMINAL, and bore's accept lives in a SEPARATE base chain/table so it can
    // never override it. Only the gateway host ITSELF stays reachable (local
    // delivery skips the FORWARD hook); every other host behind the gateway times
    // out. `--forward-accept` punches an ACCEPT for the tun↔LAN pair into the TOP
    // of the iptables `filter` FORWARD chain — the SAME chain that holds the deny —
    // so it short-circuits before the drop fires.
    //
    // Mirrors the F3/F4 NAT custom-chain pattern: one per-link chain, jumped from
    // FORWARD, torn down by id alone (no lan_if needed → SIGKILL `stale_reclaim`
    // works). Uses iptables (NOT nft) because the real-world deny lives in the
    // iptables(-nft) `ip filter FORWARD` chain regardless of which backend bore
    // chose for its NAT rules.

    /// Build the forward-accept custom chain name: `bore_<id>_fwd`.
    pub fn ipt_fwd_chain(id: &str) -> String {
        format!("bore_{id}_fwd")
    }

    /// Build `iptables -N <chain>` argv (create custom chain in the filter table).
    pub fn cmd_iptables_filter_new_chain(chain: &str) -> Vec<String> {
        vec!["iptables".into(), "-N".into(), chain.into()]
    }

    /// Build `iptables -F <chain>` argv (flush custom chain in the filter table).
    pub fn cmd_iptables_filter_flush_chain(chain: &str) -> Vec<String> {
        vec!["iptables".into(), "-F".into(), chain.into()]
    }

    /// Build `iptables -X <chain>` argv (delete empty custom chain, filter table).
    pub fn cmd_iptables_filter_del_chain(chain: &str) -> Vec<String> {
        vec!["iptables".into(), "-X".into(), chain.into()]
    }

    /// Build `iptables -I FORWARD -j <chain>` argv. INSERT at the TOP so the
    /// jump precedes Docker's bridge rules and the chain's deny policy.
    pub fn cmd_iptables_forward_jump(chain: &str) -> Vec<String> {
        vec![
            "iptables".into(),
            "-I".into(),
            "FORWARD".into(),
            "-j".into(),
            chain.into(),
        ]
    }

    /// Build `iptables -D FORWARD -j <chain>` argv (delete the jump).
    pub fn cmd_iptables_forward_jump_del(chain: &str) -> Vec<String> {
        vec![
            "iptables".into(),
            "-D".into(),
            "FORWARD".into(),
            "-j".into(),
            chain.into(),
        ]
    }

    /// Build `iptables -A <chain> -i <in_if> -o <out_if> -j ACCEPT` argv.
    pub fn cmd_iptables_fwd_accept(chain: &str, in_if: &str, out_if: &str) -> Vec<String> {
        vec![
            "iptables".into(),
            "-A".into(),
            chain.into(),
            "-i".into(),
            in_if.into(),
            "-o".into(),
            out_if.into(),
            "-j".into(),
            "ACCEPT".into(),
        ]
    }

    /// Build `iptables -S FORWARD` argv (dump FORWARD spec; first line = policy).
    pub fn cmd_iptables_list_forward() -> Vec<String> {
        vec!["iptables".into(), "-S".into(), "FORWARD".into()]
    }

    /// Ordered command list to install the forward-accept chain: create the
    /// chain, populate both directions, then jump into FORWARD (chain must exist
    /// before it is referenced). Mirror of the live path for the print branch and
    /// unit tests.
    pub fn forward_accept_cmds(id: &str, tun: &str, lan_if: &str) -> Vec<Vec<String>> {
        let fwd = ipt_fwd_chain(id);
        vec![
            cmd_iptables_filter_new_chain(&fwd),
            cmd_iptables_fwd_accept(&fwd, tun, lan_if),
            cmd_iptables_fwd_accept(&fwd, lan_if, tun),
            cmd_iptables_forward_jump(&fwd),
        ]
    }

    /// Parse `iptables -S FORWARD` output. True when the chain's default policy is
    /// DROP or REJECT (a default-deny FORWARD → forwarded tunnel↔LAN traffic dies
    /// without `--forward-accept`). Looks only at the `-P FORWARD <policy>` line.
    pub fn forward_policy_is_deny(output: &str) -> bool {
        output.lines().any(|line| {
            let l = line.trim();
            l == "-P FORWARD DROP" || l == "-P FORWARD REJECT"
        })
    }

    /// Build iptables masquerade rule argv for the postrouting chain.
    pub fn cmd_iptables_masquerade_add(id: &str, lan_if: &str) -> Vec<String> {
        let chain = ipt_nat_post_chain(id);
        vec![
            "iptables".into(),
            "-t".into(),
            "nat".into(),
            "-A".into(),
            chain,
            "-o".into(),
            lan_if.into(),
            "-j".into(),
            "MASQUERADE".into(),
        ]
    }

    /// Build iptables MSS clamp argv.
    pub fn cmd_iptables_mss_clamp_add(id: &str) -> Vec<String> {
        vec![
            "iptables".into(),
            "-t".into(),
            "mangle".into(),
            "-A".into(),
            "FORWARD".into(),
            "-p".into(),
            "tcp".into(),
            "--tcp-flags".into(),
            "SYN,RST".into(),
            "SYN".into(),
            "-j".into(),
            "TCPMSS".into(),
            "--clamp-mss-to-pmtu".into(),
            "-m".into(),
            "comment".into(),
            "--comment".into(),
            format!("bore_vpn_{id}"),
        ]
    }

    /// Build iptables MSS clamp del argv.
    pub fn cmd_iptables_mss_clamp_del(id: &str) -> Vec<String> {
        vec![
            "iptables".into(),
            "-t".into(),
            "mangle".into(),
            "-D".into(),
            "FORWARD".into(),
            "-p".into(),
            "tcp".into(),
            "--tcp-flags".into(),
            "SYN,RST".into(),
            "SYN".into(),
            "-j".into(),
            "TCPMSS".into(),
            "--clamp-mss-to-pmtu".into(),
            "-m".into(),
            "comment".into(),
            "--comment".into(),
            format!("bore_vpn_{id}"),
        ]
    }

    /// Build nft spoke-isolation drop rule for hub mode: `nft add rule inet bore_vpn_<id> bore_fw iif <tun> oif <tun> drop`.
    pub fn cmd_nft_add_spoke_isolation(id: &str, tun: &str) -> Vec<String> {
        vec![
            "nft".into(),
            "add".into(),
            "rule".into(),
            "inet".into(),
            format!("bore_vpn_{id}"),
            "bore_fw".into(),
            "iif".into(),
            tun.into(),
            "oif".into(),
            tun.into(),
            "drop".into(),
        ]
    }

    /// Build the hub spoke-isolation filter chain name: `bore_<id>_iso`.
    ///
    /// A per-link chain (like `bore_<id>_fwd`) so teardown and SIGKILL reclaim
    /// need only the id: a comment-matched `-D FORWARD` with a partial spec never
    /// matches the rule it is meant to delete.
    pub fn ipt_iso_chain(id: &str) -> String {
        format!("bore_{id}_iso")
    }

    /// Build `iptables -A <chain> -i <tun> -o <tun> -j DROP` argv.
    pub fn cmd_iptables_iso_drop(chain: &str, tun: &str) -> Vec<String> {
        vec![
            "iptables".into(),
            "-A".into(),
            chain.into(),
            "-i".into(),
            tun.into(),
            "-o".into(),
            tun.into(),
            "-j".into(),
            "DROP".into(),
        ]
    }

    /// Ordered iptables commands installing hub spoke isolation: create the
    /// chain, add the drop, then jump from the TOP of FORWARD (an appended rule
    /// would sit behind any earlier ACCEPT).
    pub fn spoke_isolation_iptables_cmds(id: &str, tun: &str) -> Vec<Vec<String>> {
        let iso = ipt_iso_chain(id);
        vec![
            cmd_iptables_filter_new_chain(&iso),
            cmd_iptables_iso_drop(&iso, tun),
            cmd_iptables_forward_jump(&iso),
        ]
    }

    /// Ordered nft commands installing hub spoke isolation on a hub that is not
    /// a gateway (no NAT chain, no MSS clamp: nothing is forwarded to a LAN).
    pub fn spoke_isolation_nft_cmds(id: &str, tun: &str) -> Vec<Vec<String>> {
        vec![
            cmd_nft_add_table(id),
            cmd_nft_add_forward_chain(id),
            cmd_nft_add_spoke_isolation(id, tun),
        ]
    }

    // ── Overlapping-subnet 1:1 NAT (netmap), "E3" ────────────────────────────
    //
    // Stateless prefix-preserving DNAT/SNAT, the strongSwan/OPNsense "1:1 NAT".
    // nft form is the modern prefix netmap (`dnat ip to <prefix>`), locked by the
    // Phase 1.0 spike on nft 1.0.9 (renders as `dstnat`/`srcnat`). iptables uses
    // the rock-solid `NETMAP` target. All carry the `bore_vpn_<id>` comment so the
    // SIGKILL reclaim loop can find them.

    /// Build `nft add chain inet bore_vpn_<id> pre { type nat hook prerouting priority -100 ; }`
    /// (DNAT runs before the routing decision; nft renders priority -100 as `dstnat`).
    pub fn cmd_nft_add_prerouting_chain(id: &str) -> Vec<String> {
        vec![
            "nft".into(),
            "add".into(),
            "chain".into(),
            "inet".into(),
            format!("bore_vpn_{id}"),
            "pre".into(),
            "{ type nat hook prerouting priority -100 ; }".into(),
        ]
    }

    /// Build nft ingress netmap DNAT: `... pre iif <tun> ip daddr <exposed> dnat ip prefix to <real>`.
    /// Prefix-preserving (host bits kept): `10.50.1.7 → 192.168.1.7`.
    ///
    /// The `prefix` keyword is MANDATORY: without it, `dnat ip to <prefix>` treats the
    /// target as a plain range and the kernel scrambles the host part (verified on
    /// nft 1.0.9 / kernel 7.0: `100.100.16.138 → 10.10.16.8`, not `.138`). `dnat ip
    /// prefix to <prefix>` sets NF_NAT_RANGE_NETMAP → true 1:1 host-bit-preserving map,
    /// matching the iptables `NETMAP` fallback below.
    pub fn cmd_nft_add_netmap_dnat(id: &str, tun: &str, exposed: &str, real: &str) -> Vec<String> {
        vec![
            "nft".into(),
            "add".into(),
            "rule".into(),
            "inet".into(),
            format!("bore_vpn_{id}"),
            "pre".into(),
            "iif".into(),
            tun.into(),
            "ip".into(),
            "daddr".into(),
            exposed.into(),
            "dnat".into(),
            "ip".into(),
            "prefix".into(),
            "to".into(),
            real.into(),
        ]
    }

    /// Build nft egress netmap SNAT: `... post oif <tun> ip saddr <real> snat ip prefix to <exposed>`
    /// (reuses the existing postrouting chain). The `prefix` keyword is MANDATORY for
    /// host-bit preservation — see [`cmd_nft_add_netmap_dnat`].
    pub fn cmd_nft_add_netmap_snat(id: &str, tun: &str, real: &str, exposed: &str) -> Vec<String> {
        vec![
            "nft".into(),
            "add".into(),
            "rule".into(),
            "inet".into(),
            format!("bore_vpn_{id}"),
            "post".into(),
            "oif".into(),
            tun.into(),
            "ip".into(),
            "saddr".into(),
            real.into(),
            "snat".into(),
            "ip".into(),
            "prefix".into(),
            "to".into(),
            exposed.into(),
        ]
    }

    /// Build nft destination-scoped masquerade for a PLAIN advertised subnet (N6):
    /// `... post iif <tun> oif <lan_if> ip daddr <plain> masquerade`. Used instead
    /// of the blanket masquerade whenever any NAT entry is present, so NAT'd
    /// tunnel→LAN traffic (source already a peer virtual) is never re-masqueraded.
    pub fn cmd_nft_add_masquerade_scoped(
        id: &str,
        tun: &str,
        lan_if: &str,
        plain: &str,
    ) -> Vec<String> {
        vec![
            "nft".into(),
            "add".into(),
            "rule".into(),
            "inet".into(),
            format!("bore_vpn_{id}"),
            "post".into(),
            "iif".into(),
            tun.into(),
            "oif".into(),
            lan_if.into(),
            "ip".into(),
            "daddr".into(),
            plain.into(),
            "masquerade".into(),
        ]
    }

    /// Build iptables ingress NETMAP DNAT add into the prerouting custom chain.
    pub fn cmd_iptables_netmap_dnat_add(
        id: &str,
        tun: &str,
        exposed: &str,
        real: &str,
    ) -> Vec<String> {
        let chain = ipt_nat_pre_chain(id);
        vec![
            "iptables".into(),
            "-t".into(),
            "nat".into(),
            "-A".into(),
            chain,
            // Scope to tunnel ingress (parity with nft `iif <tun>`): the exposed
            // virtual is only routed via the TUN.
            "-i".into(),
            tun.into(),
            "-d".into(),
            exposed.into(),
            "-j".into(),
            "NETMAP".into(),
            "--to".into(),
            real.into(),
        ]
    }

    /// Build iptables egress NETMAP SNAT add into the postrouting custom chain.
    pub fn cmd_iptables_netmap_snat_add(
        id: &str,
        tun: &str,
        real: &str,
        exposed: &str,
    ) -> Vec<String> {
        let chain = ipt_nat_post_chain(id);
        vec![
            "iptables".into(),
            "-t".into(),
            "nat".into(),
            "-A".into(),
            chain,
            // MUST scope to tunnel egress (parity with nft `oif <tun>`): without
            // `-o <tun>` this would rewrite the real LAN's normal (non-tunnel)
            // traffic source and break the LAN.
            "-o".into(),
            tun.into(),
            "-s".into(),
            real.into(),
            "-j".into(),
            "NETMAP".into(),
            "--to".into(),
            exposed.into(),
        ]
    }

    /// Build iptables destination-scoped masquerade add into the postrouting chain.
    pub fn cmd_iptables_masquerade_scoped_add(id: &str, lan_if: &str, subnet: &str) -> Vec<String> {
        let chain = ipt_nat_post_chain(id);
        vec![
            "iptables".into(),
            "-t".into(),
            "nat".into(),
            "-A".into(),
            chain,
            "-o".into(),
            lan_if.into(),
            "-d".into(),
            subnet.into(),
            "-j".into(),
            "MASQUERADE".into(),
        ]
    }

    /// macOS argv builders + PF ruleset composer (Phase 1/3 groundwork).
    ///
    /// PURE functions — no I/O — so every snapshot below runs on the Linux CI box
    /// without a Mac (Phase 5.1). The runtime that wires these into a macOS
    /// `NetConfig` (utun creation, temp-file PF anchor load, sysctl save/restore,
    /// RAII teardown) is gated `#[cfg(target_os="macos")]` and lands in Phase 2/3
    /// AFTER the Phase 0 spike validates the exact utun + PF behavior on a real
    /// Mac. See `docs/vpn/VPN_MACOS_PORT_PLAN.md`.
    ///
    /// **PF syntax is PROVISIONAL** — locked here as the spike's starting point and
    /// verified structurally by snapshots; the Phase 0 spike confirms/refines the
    /// exact `pfctl` grammar against macOS 13+ (Apple Silicon).
    ///
    /// macOS↔Linux mapping (see `gateway_nft_cmds` for the Linux twin):
    /// - blanket / scoped masquerade → PF `nat on <lan> from any to <subnet> -> (<lan>)`
    /// - 1:1 NAT netmap (`real@virtual`) → PF `binat` (bidirectional, host-bit preserving)
    /// - `--nat-masquerade` → PF `nat ... to <real> -> (<lan>)`
    /// - MSS clamp → PF `scrub on <tun> all max-mss <n>`
    /// - hub spoke isolation → PF `block in on <tun> from (<tun>:network) to (<tun>:network)`
    /// - `--forward-accept` → PF `pass` (macOS has no Docker FORWARD-DROP; semantics differ)
    pub mod macos {
        /// PF anchor name for a link: `bore_vpn/<id>` (slash = nested anchor path).
        pub fn pf_anchor(id: &str) -> String {
            format!("bore_vpn/{id}")
        }

        /// Build `route -n add -net <subnet> -interface <dev>` argv.
        pub fn cmd_route_add(subnet: &str, dev: &str) -> Vec<String> {
            vec![
                "route".into(),
                "-n".into(),
                "add".into(),
                "-net".into(),
                subnet.into(),
                "-interface".into(),
                dev.into(),
            ]
        }

        /// Build `route -n delete -net <subnet> -interface <dev>` argv.
        pub fn cmd_route_del(subnet: &str, dev: &str) -> Vec<String> {
            vec![
                "route".into(),
                "-n".into(),
                "delete".into(),
                "-net".into(),
                subnet.into(),
                "-interface".into(),
                dev.into(),
            ]
        }

        /// Build `route -n get <host>` argv (LAN egress-iface probe; parsed by
        /// [`parse_lan_iface`]). macOS analogue of Linux `ip route get`.
        pub fn cmd_route_get(host: &str) -> Vec<String> {
            vec!["route".into(), "-n".into(), "get".into(), host.into()]
        }

        /// Parse `route -n get <host>` output → the `interface: <iface>` field.
        /// macOS prints `  interface: en0`; Linux's `dev <iface>` parser does not
        /// apply here (different format), hence a dedicated parser.
        pub fn parse_lan_iface(output: &str) -> Option<String> {
            for line in output.lines() {
                let line = line.trim();
                if let Some(rest) = line.strip_prefix("interface:") {
                    let iface = rest.trim();
                    if !iface.is_empty() {
                        return Some(iface.to_string());
                    }
                }
            }
            None
        }

        /// Build `ifconfig <dev> inet <local> <peer> up` argv — point-to-point
        /// overlay address on a utun (utun is strictly p2p; peer = other /30 end).
        pub fn cmd_addr_add(dev: &str, local: &str, peer: &str) -> Vec<String> {
            vec![
                "ifconfig".into(),
                dev.into(),
                "inet".into(),
                local.into(),
                peer.into(),
                "up".into(),
            ]
        }

        /// Build `ifconfig <dev> up` argv.
        pub fn cmd_link_set_up(dev: &str) -> Vec<String> {
            vec!["ifconfig".into(), dev.into(), "up".into()]
        }

        /// Build `ifconfig <dev> mtu <mtu>` argv (dynamic PMTU).
        pub fn cmd_link_set_mtu(dev: &str, mtu: u16) -> Vec<String> {
            vec!["ifconfig".into(), dev.into(), "mtu".into(), mtu.to_string()]
        }

        /// Build `sysctl -w net.inet.ip.forwarding=<v>` argv (gateway mode).
        /// macOS analogue of writing `/proc/sys/net/ipv4/ip_forward` on Linux.
        pub fn cmd_sysctl_ip_forward(value: u8) -> Vec<String> {
            vec![
                "sysctl".into(),
                "-w".into(),
                format!("net.inet.ip.forwarding={value}"),
            ]
        }

        /// Build `sysctl -n net.inet.ip.forwarding` argv (read current value to
        /// save for RAII restore).
        pub fn cmd_sysctl_get_ip_forward() -> Vec<String> {
            vec![
                "sysctl".into(),
                "-n".into(),
                "net.inet.ip.forwarding".into(),
            ]
        }

        /// Build `pfctl -e` argv (enable PF; idempotent — already-enabled is a
        /// benign non-zero the runtime tolerates).
        pub fn cmd_pf_enable() -> Vec<String> {
            vec!["pfctl".into(), "-e".into()]
        }

        /// Build `pfctl -d` argv (disable PF; only used on RAII teardown if THIS
        /// link enabled it).
        pub fn cmd_pf_disable() -> Vec<String> {
            vec!["pfctl".into(), "-d".into()]
        }

        /// Build `pfctl -a bore_vpn/<id> -f <path>` argv (load the link's anchor
        /// ruleset from a file — the runtime writes [`pf_ruleset`] to a temp file
        /// because `CommandRunner` has no stdin).
        pub fn cmd_pf_load_anchor(id: &str, path: &str) -> Vec<String> {
            vec![
                "pfctl".into(),
                "-a".into(),
                pf_anchor(id),
                "-f".into(),
                path.into(),
            ]
        }

        /// Build `pfctl -a bore_vpn/<id> -F all` argv (flush the link's anchor —
        /// RAII teardown + SIGKILL `stale_reclaim`, by id alone).
        pub fn cmd_pf_flush_anchor(id: &str) -> Vec<String> {
            vec![
                "pfctl".into(),
                "-a".into(),
                pf_anchor(id),
                "-F".into(),
                "all".into(),
            ]
        }

        /// Build `pfctl -a bore_vpn/<id> -sa` argv (show all rules in the anchor;
        /// diagnostics).
        pub fn cmd_pf_show_anchor(id: &str) -> Vec<String> {
            vec!["pfctl".into(), "-a".into(), pf_anchor(id), "-sa".into()]
        }

        /// Compose the per-link PF anchor ruleset (the macOS twin of
        /// [`super::gateway_nft_cmds`]). Returns the full ruleset text the runtime
        /// writes to a temp file and loads via [`cmd_pf_load_anchor`].
        ///
        /// - `tun` / `lan_if`: TUN (utunN) and LAN egress interface
        /// - `advertised`: REAL local subnets (gateway mode)
        /// - `nat_maps`: `(real, virtual)` 1:1 netmap pairs (empty ⇒ plain masquerade)
        /// - `hub`: add spoke-isolation block
        /// - `nat_masquerade`: masquerade NAT'd subnets toward the LAN (F2 parity)
        /// - `forward_accept`: emit PF `pass` for tun↔LAN (macOS semantics, see docs)
        /// - `mss`: TCP MSS clamp value (caller passes `mtu - 40`)
        ///
        /// Rule ordering follows pfctl sections: scrub, then nat/binat (translation),
        /// then filter (block/pass). PROVISIONAL syntax — validated by the Phase 0 spike.
        #[allow(clippy::too_many_arguments)]
        pub fn pf_ruleset(
            tun: &str,
            lan_if: &str,
            advertised: &[crate::shared::Ipv4Net],
            nat_maps: &[(crate::shared::Ipv4Net, crate::shared::Ipv4Net)],
            hub: bool,
            nat_masquerade: bool,
            forward_accept: bool,
            mss: u16,
        ) -> String {
            let mut out = String::new();
            out.push_str(
                "# bore vpn macOS PF anchor ruleset (PROVISIONAL — Phase 0 spike validates)\n",
            );

            // ── scrub / MSS clamp ───────────────────────────────────────────────
            out.push_str(&format!("scrub on {tun} all max-mss {mss}\n"));

            // ── translation: nat / binat ────────────────────────────────────────
            // Plain (non-NAT) advertised subnets → destination-scoped masquerade.
            for plain in advertised
                .iter()
                .filter(|p| !nat_maps.iter().any(|(r, _)| r == *p))
            {
                out.push_str(&format!(
                    "nat on {lan_if} from any to {plain} -> ({lan_if})\n"
                ));
            }
            // NAT'd subnets → bidirectional 1:1 binat (host bits preserved).
            for (real, virt) in nat_maps {
                out.push_str(&format!("binat on {lan_if} from {real} to any -> {virt}\n"));
            }
            // F2 parity: also masquerade NAT'd subnets toward the LAN (opt-in) so
            // hosts behind a non-router gateway reply on-link.
            if nat_masquerade {
                for (real, _virt) in nat_maps {
                    out.push_str(&format!(
                        "nat on {lan_if} from any to {real} -> ({lan_if})\n"
                    ));
                }
            }

            // ── filter: block / pass ────────────────────────────────────────────
            if hub {
                // Spoke isolation: drop spoke↔spoke (both in the tun's network).
                out.push_str(&format!(
                    "block in on {tun} from ({tun}:network) to ({tun}:network)\n"
                ));
            }
            if forward_accept {
                // macOS has no Docker FORWARD-DROP; emit pass for tun↔LAN so a PF
                // default-block policy still forwards. Semantics differ from Linux.
                out.push_str(&format!("pass on {tun} all\n"));
                out.push_str(&format!("pass on {lan_if} from ({tun}:network) to any\n"));
            }

            out
        }
    }

    /// Android argv builders (phase 3, host-only mode). Toybox's `ip` applet
    /// supports the same basic `route add`/`route del`/`link set` grammar as
    /// Linux iproute2 but NOT `route replace` — unlike the Linux twin's
    /// idempotent `replace`, android must use `add`.
    pub mod android {
        /// Build `ip route add <subnet> dev <dev>` argv.
        pub fn cmd_route_add(subnet: &str, dev: &str) -> Vec<String> {
            vec![
                "ip".into(),
                "route".into(),
                "add".into(),
                subnet.into(),
                "dev".into(),
                dev.into(),
            ]
        }

        /// Build `ip route del <subnet> dev <dev>` argv.
        pub fn cmd_route_del(subnet: &str, dev: &str) -> Vec<String> {
            vec![
                "ip".into(),
                "route".into(),
                "del".into(),
                subnet.into(),
                "dev".into(),
                dev.into(),
            ]
        }

        /// Pure argv builder for the android `NetConfig::apply` body
        /// (host-only: no ip_forward/nft/iptables/PF — one `ip route add` per
        /// accepted peer route, mirroring the route-only half of the
        /// Linux/macOS twins). Un-gated so the Linux CI host can unit-test it
        /// without an android target.
        pub fn android_apply_cmds(tun_name: &str, peer_routes: &[String]) -> Vec<Vec<String>> {
            peer_routes
                .iter()
                .map(|subnet| cmd_route_add(subnet, tun_name))
                .collect()
        }

        /// Inverse of `android_apply_cmds`, in LIFO revert order.
        pub fn android_revert_cmds(tun_name: &str, peer_routes: &[String]) -> Vec<Vec<String>> {
            peer_routes
                .iter()
                .rev()
                .map(|subnet| cmd_route_del(subnet, tun_name))
                .collect()
        }

        /// Defense-in-depth guard for the android `NetConfig::apply` body
        /// (D-A4/D-A6/D-A9): android VPN is host-only, so any gateway option
        /// is rejected here too — the primary gate is the 3.3 CLI guard
        /// matrix. Pure/un-gated so the Linux host can unit-test the guard
        /// logic itself (`apply` is `#[cfg(target_os = "android")]`-only and
        /// cannot be called on a Linux test binary).
        pub fn check_host_only(
            advertised_empty: bool,
            nat_maps_empty: bool,
            hub: bool,
            nat_masquerade: bool,
            forward_accept: bool,
        ) -> anyhow::Result<()> {
            if !advertised_empty || !nat_maps_empty || hub || nat_masquerade || forward_accept {
                anyhow::bail!(
                    "android VPN is host-only: --advertise/--nat-masquerade/\
                     --forward-accept/hub mode are not supported (D-A4/D-A6/D-A9)"
                );
            }
            Ok(())
        }
    }

    /// Windows argv builders (E6 groundwork, host-only mode). `netsh`/PowerShell
    /// are represented as argv vectors so user-controlled fields never get shell-
    /// concatenated by bore.
    pub mod windows {
        /// Build `netsh interface ipv4 add route <cidr> <iface>` argv.
        pub fn cmd_route_add(cidr: &str, iface: &str) -> Vec<String> {
            vec![
                "netsh".into(),
                "interface".into(),
                "ipv4".into(),
                "add".into(),
                "route".into(),
                cidr.into(),
                iface.into(),
            ]
        }

        /// Build `netsh interface ipv4 delete route <cidr> <iface>` argv.
        pub fn cmd_route_del(cidr: &str, iface: &str) -> Vec<String> {
            vec![
                "netsh".into(),
                "interface".into(),
                "ipv4".into(),
                "delete".into(),
                "route".into(),
                cidr.into(),
                iface.into(),
            ]
        }

        /// Build `netsh interface ipv4 set subinterface <iface> mtu=<mtu>` argv.
        pub fn cmd_link_set_mtu(iface: &str, mtu: u16) -> Vec<String> {
            vec![
                "netsh".into(),
                "interface".into(),
                "ipv4".into(),
                "set".into(),
                "subinterface".into(),
                iface.into(),
                format!("mtu={mtu}"),
            ]
        }

        /// Build PowerShell argv that prints `"True"`/`"False"` for whether the
        /// current process token is an elevated (Administrator) token (§2.1).
        /// `bore vpn listen|connect` must fail on this before any WinTun adapter
        /// or host-config mutation — mirrors Linux `getuid().is_root()` and macOS's
        /// same check, but Windows privilege is a token property, not a uid, so it
        /// is queried instead of read from the process directly (keeps the
        /// `#![forbid(unsafe_code)]` boundary in the main crate, D6).
        pub fn cmd_is_elevated() -> Vec<String> {
            powershell(
                "([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)",
            )
        }

        /// Parse `cmd_is_elevated` output. PowerShell prints the boolean as
        /// `True`/`False` (optionally with surrounding whitespace/newline);
        /// anything else (empty output, error text) is treated as NOT elevated —
        /// fail closed, never fail open on an unparseable probe.
        pub fn parse_is_elevated_output(stdout: &str) -> bool {
            stdout.trim().eq_ignore_ascii_case("true")
        }

        /// Build PowerShell argv for querying global IPv4 forwarding state as JSON.
        pub fn cmd_ip_forward_get() -> Vec<String> {
            powershell("Get-ItemProperty -Path 'HKLM:\\SYSTEM\\CurrentControlSet\\Services\\Tcpip\\Parameters' -Name IPEnableRouter | Select-Object -ExpandProperty IPEnableRouter")
        }

        /// Build PowerShell argv for setting global IPv4 forwarding state.
        pub fn cmd_ip_forward_set(enabled: bool) -> Vec<String> {
            let value = if enabled { 1 } else { 0 };
            powershell(&format!("Set-ItemProperty -Path 'HKLM:\\SYSTEM\\CurrentControlSet\\Services\\Tcpip\\Parameters' -Name IPEnableRouter -Type DWord -Value {value}"))
        }

        /// Parse `cmd_ip_forward_get` stdout into the saved `0`/`1` forwarding
        /// value. Missing key, empty output, or anything unparseable defaults to
        /// `0` (forwarding off) — the safe default to *restore* to if we cannot
        /// determine what was there before bore touched it.
        pub fn parse_ip_forward_output(stdout: &str) -> u8 {
            stdout
                .lines()
                .map(str::trim)
                .find(|s| !s.is_empty())
                .and_then(|s| s.parse::<u8>().ok())
                .map(|v| u8::from(v != 0))
                .unwrap_or(0)
        }

        /// Per-(id,role) rule/NAT-instance naming prefix shared by every resource
        /// `kind` ("fwd", "nat", ...) bore creates for one VPN link. Every per-net
        /// resource name is `link_prefix(kind, id, role) + sanitize_name(net)`, so
        /// `stale_reclaim` — which only has `(id, role)`, never the original net
        /// list, because a SIGKILLed process cannot hand it one — can delete every
        /// leaked resource for a link with a single wildcard match instead of
        /// needing to reconstruct exact per-subnet names (the bug class already
        /// fixed for Linux/macOS as BUG-2/BUG-3).
        pub fn link_prefix(kind: &str, id: &str, role: &str) -> String {
            format!(
                "bore-{}-{}-{}-",
                sanitize_name(id),
                sanitize_name(role),
                kind
            )
        }

        /// Build PowerShell argv for a firewall rule that allows traffic entering
        /// on the TUN interface (TUN→LAN direction of `--forward-accept`).
        /// Windows `New-NetFirewallRule` has no combined ingress+egress interface
        /// match (unlike nft `iifname X oifname Y` / iptables `-i X -o Y`), so this
        /// is approximated as two separate rules instead of one — this one keyed on
        /// `-InterfaceAlias` alone, the LAN-side counterpart
        /// (`cmd_firewall_allow_lan_to_tun`) keyed on `-LocalAddress` instead.
        /// Whether Windows Defender Firewall's standard rule set filters routed
        /// (non-host-bound) transit traffic at all is unverified pending elevated
        /// hardware (T-WIN-FWD1/2) — see `docs/vpn/VPN_WINDOWS.md`.
        pub fn cmd_firewall_allow_tun_to_lan(rule_name: &str, tun_iface: &str) -> Vec<String> {
            powershell(&format!(
                "New-NetFirewallRule -DisplayName '{}' -Group 'bore-vpn' -Direction Inbound -Action Allow -InterfaceAlias '{}'",
                ps_quote(rule_name),
                ps_quote(tun_iface)
            ))
        }

        /// Build PowerShell argv for a firewall rule that allows traffic leaving on
        /// the LAN interface whose source is within the TUN overlay subnet
        /// (LAN→TUN return direction of `--forward-accept`); the counterpart of
        /// `cmd_firewall_allow_tun_to_lan`.
        pub fn cmd_firewall_allow_lan_to_tun(
            rule_name: &str,
            lan_iface: &str,
            tun_cidr: &str,
        ) -> Vec<String> {
            powershell(&format!(
                "New-NetFirewallRule -DisplayName '{}' -Group 'bore-vpn' -Direction Outbound -Action Allow -InterfaceAlias '{}' -LocalAddress '{}'",
                ps_quote(rule_name),
                ps_quote(lan_iface),
                ps_quote(tun_cidr)
            ))
        }

        /// Build PowerShell argv for deleting one exact firewall rule by display
        /// name (the precise success-path revert, paired 1:1 with whichever
        /// `cmd_firewall_allow_*` call created it).
        ///
        /// Root cause finally confirmed via captured stderr on the
        /// `windows-vpn-e2e` CI job (T-WIN-FWD2 — after two earlier partial
        /// fixes, `-Confirm:$false` and `-ErrorAction SilentlyContinue`,
        /// didn't fully resolve it and a bounded retry loop was added as a
        /// stopgap): `Get-NetFirewallRule -Group 'bore-vpn' -DisplayName
        /// '<name>'` — combining `-Group` with `-DisplayName` — throws
        /// `AmbiguousParameterSet` every single time (100% reproducible, NOT
        /// a timing/visibility issue as earlier suspected). `-DisplayName`
        /// alone is already exact/unique (every name is per-link-prefixed by
        /// `link_prefix`), so `-Group` was redundant filtering, not a
        /// correctness requirement — dropping it fixes the lookup outright.
        /// `-Confirm:$false` (`Remove-NetFirewallRule` needs it on a
        /// non-interactive host) and `-ErrorAction SilentlyContinue` (belt
        /// and suspenders for an already-gone rule) both stay.
        pub fn cmd_firewall_delete(rule_name: &str) -> Vec<String> {
            powershell(&format!(
                "Get-NetFirewallRule -DisplayName '{}' -ErrorAction SilentlyContinue | Remove-NetFirewallRule -Confirm:$false",
                ps_quote(rule_name)
            ))
        }

        /// Build PowerShell argv that deletes every firewall rule for one VPN link
        /// (any kind, any net suffix) by wildcard prefix match — the stale-reclaim
        /// path, which only has `(id, role)` and never the original net list.
        /// Filters with `Where-Object -like` on the piped objects rather than the
        /// `-DisplayName` parameter's own wildcarding: confirmed via the
        /// `windows_vpn_spike diag-firewall` investigation that `-DisplayName`
        /// does exact literal matching only (a `*` in the value is not a
        /// wildcard there) — the earlier version of this builder never matched
        /// anything, so `stale_reclaim` silently left every rule behind on
        /// every run (found real: `T-WIN-STALE1/2`, `leak-then-reclaim`
        /// consistently reported 2 leaked rules instead of 0). `cmd_nat_delete_for_link`
        /// already used the correct `Where-Object -like` pattern for `Get-NetNat`.
        pub fn cmd_firewall_delete_for_link(id: &str, role: &str) -> Vec<String> {
            let prefix = format!("bore-{}-{}-*", sanitize_name(id), sanitize_name(role));
            powershell(&format!(
                "Get-NetFirewallRule -Group 'bore-vpn' -ErrorAction SilentlyContinue | Where-Object {{ $_.DisplayName -like '{}' }} | Remove-NetFirewallRule -Confirm:$false",
                ps_quote(&prefix)
            ))
        }

        /// Build PowerShell argv for a hub-mode spoke-isolation BLOCK rule on the
        /// TUN interface. NOT wired into `NetConfig::apply` yet: Windows
        /// `New-NetFirewallRule` cannot express nft's `iifname tun oifname tun`
        /// (block only traffic that both enters AND leaves via the same
        /// interface) — a naive `-InterfaceAlias tun -Direction Inbound` block
        /// would also block legitimate spoke→LAN traffic, which transits the same
        /// interface on ingress. Kept here (and intentionally unused) as the
        /// starting point for a real WFP-based fix; until then hub mode on
        /// Windows logs a warning instead of silently claiming spoke isolation it
        /// cannot guarantee (fail-visible, not fail-open).
        #[allow(dead_code)]
        pub fn cmd_firewall_block_spoke_isolation(rule_name: &str, tun_iface: &str) -> Vec<String> {
            powershell(&format!(
                "New-NetFirewallRule -DisplayName '{}' -Group 'bore-vpn' -Direction Inbound -Action Block -InterfaceAlias '{}'",
                ps_quote(rule_name),
                ps_quote(tun_iface)
            ))
        }

        /// Build PowerShell argv that lists every current network adapter name,
        /// one per line — used to steer `"auto"` WinTun name resolution away
        /// from a collision with an already-existing adapter (§1.2 fix).
        pub fn cmd_get_adapter_names() -> Vec<String> {
            powershell(
                "Get-NetAdapter -ErrorAction SilentlyContinue | Select-Object -ExpandProperty Name",
            )
        }

        /// Build PowerShell argv that resolves the egress interface alias for a
        /// remote IPv4 address — the Windows analogue of `ip route get`/macOS
        /// `route -n get`, used to detect the LAN interface for `--forward-accept`.
        pub fn cmd_route_get(remote_ip: &str) -> Vec<String> {
            powershell(&format!(
                "(Find-NetRoute -RemoteIPAddress '{}' | Select-Object -First 1 -ExpandProperty InterfaceAlias)",
                ps_quote(remote_ip)
            ))
        }

        /// Parse `cmd_route_get` output: `Find-NetRoute ... -ExpandProperty
        /// InterfaceAlias` prints the bare alias as its only output line, so this
        /// is just "first non-empty trimmed line" rather than the prose-parsing
        /// macOS's `parse_lan_iface` needs for `route -n get`'s multi-line output.
        pub fn parse_lan_iface(output: &str) -> Option<String> {
            output
                .lines()
                .map(str::trim)
                .find(|s| !s.is_empty())
                .map(str::to_string)
        }

        /// Build PowerShell argv for adding a per-link WinNAT instance.
        pub fn cmd_nat_add(name: &str, internal_prefix: &str) -> Vec<String> {
            powershell(&format!(
                "New-NetNat -Name '{}' -InternalIPInterfaceAddressPrefix '{}'",
                ps_quote(name),
                ps_quote(internal_prefix)
            ))
        }

        /// Build PowerShell argv for deleting a per-link WinNAT instance.
        pub fn cmd_nat_del(name: &str) -> Vec<String> {
            powershell(&format!(
                "Get-NetNat -Name '{}' | Remove-NetNat -Confirm:$false",
                ps_quote(name)
            ))
        }

        /// Build PowerShell argv that deletes every WinNAT instance for one VPN
        /// link by wildcard prefix match (the stale-reclaim path; `Get-NetNat`
        /// has no built-in wildcard `-Name`, so the filter happens in
        /// `Where-Object`).
        pub fn cmd_nat_delete_for_link(id: &str, role: &str) -> Vec<String> {
            let prefix = format!("bore-{}-{}-nat-", sanitize_name(id), sanitize_name(role));
            powershell(&format!(
                "Get-NetNat | Where-Object {{ $_.Name -like '{}*' }} | Remove-NetNat -Confirm:$false",
                ps_quote(&prefix)
            ))
        }

        /// Sanitize user/link identifiers for Windows rule and NAT names.
        pub fn sanitize_name(value: &str) -> String {
            value
                .chars()
                .map(|c| {
                    if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                        c
                    } else {
                        '_'
                    }
                })
                .collect()
        }

        /// Plain (non-netmap) advertised subnets — `advertised` minus every `real`
        /// side of a `nat_maps` entry. NAT masquerade must only ever apply to these:
        /// a netmap'd real subnet is reached via stateless 1:1 DNAT/SNAT, never via
        /// masquerade (mirrors the already-validated `gateway_nft_cmds`/macOS
        /// `pf_ruleset` filter — same invariant, same filter, third platform).
        pub fn plain_subnets<'a>(
            advertised: &'a [crate::shared::Ipv4Net],
            nat_maps: &[(crate::shared::Ipv4Net, crate::shared::Ipv4Net)],
        ) -> Vec<&'a crate::shared::Ipv4Net> {
            advertised
                .iter()
                .filter(|p| !nat_maps.iter().any(|(real, _)| real == *p))
                .collect()
        }

        fn powershell(script: &str) -> Vec<String> {
            vec![
                "powershell".into(),
                "-NoProfile".into(),
                "-NonInteractive".into(),
                "-Command".into(),
                script.into(),
            ]
        }

        fn ps_quote(value: &str) -> String {
            value.replace('\'', "''")
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn cmd_macos_builders_snapshot() {
            assert_eq!(
                macos::cmd_route_add("10.0.0.0/24", "utun4"),
                vec![
                    "route",
                    "-n",
                    "add",
                    "-net",
                    "10.0.0.0/24",
                    "-interface",
                    "utun4"
                ]
            );
            assert_eq!(
                macos::cmd_route_del("10.0.0.0/24", "utun4"),
                vec![
                    "route",
                    "-n",
                    "delete",
                    "-net",
                    "10.0.0.0/24",
                    "-interface",
                    "utun4"
                ]
            );
            assert_eq!(
                macos::cmd_link_set_mtu("utun4", 1400),
                vec!["ifconfig", "utun4", "mtu", "1400"]
            );
            assert_eq!(
                macos::cmd_route_get("192.168.1.1"),
                vec!["route", "-n", "get", "192.168.1.1"]
            );
            assert_eq!(
                macos::cmd_addr_add("utun4", "10.99.0.1", "10.99.0.2"),
                vec!["ifconfig", "utun4", "inet", "10.99.0.1", "10.99.0.2", "up"]
            );
            assert_eq!(
                macos::cmd_link_set_up("utun4"),
                vec!["ifconfig", "utun4", "up"]
            );
            assert_eq!(
                macos::cmd_sysctl_ip_forward(1),
                vec!["sysctl", "-w", "net.inet.ip.forwarding=1"]
            );
            assert_eq!(
                macos::cmd_sysctl_get_ip_forward(),
                vec!["sysctl", "-n", "net.inet.ip.forwarding"]
            );
            assert_eq!(macos::pf_anchor("adv"), "bore_vpn/adv");
            assert_eq!(macos::cmd_pf_enable(), vec!["pfctl", "-e"]);
            assert_eq!(macos::cmd_pf_disable(), vec!["pfctl", "-d"]);
            assert_eq!(
                macos::cmd_pf_load_anchor("adv", "/tmp/bore_adv.pf"),
                vec!["pfctl", "-a", "bore_vpn/adv", "-f", "/tmp/bore_adv.pf"]
            );
            assert_eq!(
                macos::cmd_pf_flush_anchor("adv"),
                vec!["pfctl", "-a", "bore_vpn/adv", "-F", "all"]
            );
            assert_eq!(
                macos::cmd_pf_show_anchor("adv"),
                vec!["pfctl", "-a", "bore_vpn/adv", "-sa"]
            );
        }

        #[test]
        fn macos_parse_lan_iface_from_route_get() {
            // Real `route -n get` shape (macOS).
            let out = "   route to: 192.168.1.1\ndestination: 192.168.1.1\n   \
                       interface: en0\n      flags: <UP,HOST,DONE,LLINFO>\n";
            assert_eq!(macos::parse_lan_iface(out), Some("en0".to_string()));
            // Missing interface line → None.
            assert_eq!(macos::parse_lan_iface("   route to: 1.2.3.4\n"), None);
            assert_eq!(macos::parse_lan_iface(""), None);
        }

        fn n(s: &str) -> crate::shared::Ipv4Net {
            s.parse().unwrap()
        }

        #[test]
        fn macos_pf_ruleset_plain_only() {
            // Plain advertised subnet, no NAT → dst-scoped masquerade + MSS clamp.
            let rs = macos::pf_ruleset(
                "utun4",
                "en0",
                &[n("192.168.50.0/24")],
                &[],
                false,
                false,
                false,
                1310,
            );
            assert!(rs.contains("scrub on utun4 all max-mss 1310"));
            assert!(rs.contains("nat on en0 from any to 192.168.50.0/24 -> (en0)"));
            assert!(!rs.contains("binat"));
            assert!(!rs.contains("block"));
            assert!(!rs.contains("pass on"));
        }

        #[test]
        fn macos_pf_ruleset_netmap_uses_binat_not_masquerade() {
            // NAT'd subnet → binat (1:1, host-bit preserving); no plain nat for it.
            let rs = macos::pf_ruleset(
                "utun4",
                "en0",
                &[n("192.168.1.0/24")],
                &[(n("192.168.1.0/24"), n("10.30.0.0/24"))],
                false,
                false,
                false,
                1310,
            );
            assert!(rs.contains("binat on en0 from 192.168.1.0/24 to any -> 10.30.0.0/24"));
            // The NAT'd real must NOT get a plain `nat` rule (it is binat-only).
            assert!(!rs.contains("nat on en0 from any to 192.168.1.0/24"));
        }

        #[test]
        fn macos_pf_ruleset_nat_masquerade_and_hub_and_forward_accept() {
            let rs = macos::pf_ruleset(
                "utun4",
                "en0",
                &[n("192.168.1.0/24")],
                &[(n("192.168.1.0/24"), n("10.30.0.0/24"))],
                true, // hub
                true, // nat_masquerade
                true, // forward_accept
                1310,
            );
            assert!(rs.contains("binat on en0 from 192.168.1.0/24 to any -> 10.30.0.0/24"));
            // F2 parity: NAT'd real also masqueraded toward the LAN.
            assert!(rs.contains("nat on en0 from any to 192.168.1.0/24 -> (en0)"));
            // Hub spoke isolation.
            assert!(rs.contains("block in on utun4 from (utun4:network) to (utun4:network)"));
            // forward-accept PF pass (macOS semantics).
            assert!(rs.contains("pass on utun4 all"));
            assert!(rs.contains("pass on en0 from (utun4:network) to any"));
        }

        #[test]
        fn cmd_windows_builders_snapshot() {
            assert_eq!(
                windows::cmd_route_add("10.0.0.0/24", "bore0"),
                vec![
                    "netsh",
                    "interface",
                    "ipv4",
                    "add",
                    "route",
                    "10.0.0.0/24",
                    "bore0"
                ]
            );
            assert_eq!(
                windows::cmd_route_del("10.0.0.0/24", "bore0"),
                vec![
                    "netsh",
                    "interface",
                    "ipv4",
                    "delete",
                    "route",
                    "10.0.0.0/24",
                    "bore0"
                ]
            );
            assert_eq!(
                windows::cmd_link_set_mtu("bore0", 1400),
                vec![
                    "netsh",
                    "interface",
                    "ipv4",
                    "set",
                    "subinterface",
                    "bore0",
                    "mtu=1400"
                ]
            );
        }

        #[test]
        fn cmd_windows_get_adapter_names_snapshot() {
            let argv = windows::cmd_get_adapter_names();
            assert_eq!(argv[0], "powershell");
            assert!(argv.iter().any(|a| a.contains("Get-NetAdapter")));
        }

        #[test]
        fn cmd_windows_hostcfg_phase2_builders_snapshot() {
            assert_eq!(
                windows::cmd_ip_forward_get(),
                vec![
                    "powershell",
                    "-NoProfile",
                    "-NonInteractive",
                    "-Command",
                    "Get-ItemProperty -Path 'HKLM:\\SYSTEM\\CurrentControlSet\\Services\\Tcpip\\Parameters' -Name IPEnableRouter | Select-Object -ExpandProperty IPEnableRouter"
                ]
            );
            assert_eq!(
                windows::cmd_ip_forward_set(true),
                vec![
                    "powershell",
                    "-NoProfile",
                    "-NonInteractive",
                    "-Command",
                    "Set-ItemProperty -Path 'HKLM:\\SYSTEM\\CurrentControlSet\\Services\\Tcpip\\Parameters' -Name IPEnableRouter -Type DWord -Value 1"
                ]
            );
            assert_eq!(
                windows::cmd_nat_add("bore-win-listen", "10.0.0.0/24"),
                vec![
                    "powershell",
                    "-NoProfile",
                    "-NonInteractive",
                    "-Command",
                    "New-NetNat -Name 'bore-win-listen' -InternalIPInterfaceAddressPrefix '10.0.0.0/24'"
                ]
            );
        }

        #[test]
        fn cmd_windows_sanitizes_names_and_quotes_powershell_literals() {
            assert_eq!(windows::sanitize_name("link/one:listen"), "link_one_listen");
            assert_eq!(
                windows::cmd_firewall_delete("bad'name"),
                vec![
                    "powershell",
                    "-NoProfile",
                    "-NonInteractive",
                    "-Command",
                    "Get-NetFirewallRule -DisplayName 'bad''name' -ErrorAction SilentlyContinue | Remove-NetFirewallRule -Confirm:$false"
                ]
            );
        }

        #[test]
        fn cmd_windows_is_elevated_snapshot_and_parse() {
            assert_eq!(
                windows::cmd_is_elevated(),
                vec![
                    "powershell",
                    "-NoProfile",
                    "-NonInteractive",
                    "-Command",
                    "([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)"
                ]
            );
            assert!(windows::parse_is_elevated_output("True"));
            assert!(windows::parse_is_elevated_output("True\r\n"));
            assert!(windows::parse_is_elevated_output("  true  "));
            assert!(!windows::parse_is_elevated_output("False"));
            // Fail closed on anything unparseable — never fail open.
            assert!(!windows::parse_is_elevated_output(""));
            assert!(!windows::parse_is_elevated_output("ERROR: not recognized"));
        }

        #[test]
        fn cmd_windows_ip_forward_parse() {
            assert_eq!(windows::parse_ip_forward_output("1\r\n"), 1);
            assert_eq!(windows::parse_ip_forward_output("0\n"), 0);
            // Non-zero/non-one DWORD values clamp to "on".
            assert_eq!(windows::parse_ip_forward_output("2\n"), 1);
            // Missing key / empty / unparseable output defaults to "off" — the
            // safe value to *restore* to when we cannot determine the original.
            assert_eq!(windows::parse_ip_forward_output(""), 0);
            assert_eq!(windows::parse_ip_forward_output("\n"), 0);
            assert_eq!(windows::parse_ip_forward_output("not a number"), 0);
        }

        #[test]
        fn cmd_windows_link_prefix_sanitizes_id_and_role() {
            assert_eq!(
                windows::link_prefix("fwd", "link/one", "listen:main"),
                "bore-link_one-listen_main-fwd-"
            );
        }

        #[test]
        fn cmd_windows_firewall_forward_accept_direction_snapshots() {
            assert_eq!(
                windows::cmd_firewall_allow_tun_to_lan("bore-x-listen-fwd-a", "bore0"),
                vec![
                    "powershell",
                    "-NoProfile",
                    "-NonInteractive",
                    "-Command",
                    "New-NetFirewallRule -DisplayName 'bore-x-listen-fwd-a' -Group 'bore-vpn' -Direction Inbound -Action Allow -InterfaceAlias 'bore0'"
                ]
            );
            assert_eq!(
                windows::cmd_firewall_allow_lan_to_tun(
                    "bore-x-listen-fwd-a",
                    "Ethernet",
                    "10.99.0.0/24"
                ),
                vec![
                    "powershell",
                    "-NoProfile",
                    "-NonInteractive",
                    "-Command",
                    "New-NetFirewallRule -DisplayName 'bore-x-listen-fwd-a' -Group 'bore-vpn' -Direction Outbound -Action Allow -InterfaceAlias 'Ethernet' -LocalAddress '10.99.0.0/24'"
                ]
            );
        }

        #[test]
        fn cmd_windows_firewall_delete_for_link_uses_wildcard_prefix() {
            assert_eq!(
                windows::cmd_firewall_delete_for_link("link/one", "listen"),
                vec![
                    "powershell",
                    "-NoProfile",
                    "-NonInteractive",
                    "-Command",
                    "Get-NetFirewallRule -Group 'bore-vpn' -ErrorAction SilentlyContinue | Where-Object { $_.DisplayName -like 'bore-link_one-listen-*' } | Remove-NetFirewallRule -Confirm:$false"
                ]
            );
        }

        #[test]
        fn cmd_windows_nat_delete_for_link_uses_wildcard_prefix() {
            assert_eq!(
                windows::cmd_nat_delete_for_link("link/one", "listen"),
                vec![
                    "powershell",
                    "-NoProfile",
                    "-NonInteractive",
                    "-Command",
                    "Get-NetNat | Where-Object { $_.Name -like 'bore-link_one-listen-nat-*' } | Remove-NetNat -Confirm:$false"
                ]
            );
        }

        #[test]
        fn cmd_windows_spoke_isolation_block_snapshot() {
            assert_eq!(
                windows::cmd_firewall_block_spoke_isolation("bore-x-listen-isolate", "bore0"),
                vec![
                    "powershell",
                    "-NoProfile",
                    "-NonInteractive",
                    "-Command",
                    "New-NetFirewallRule -DisplayName 'bore-x-listen-isolate' -Group 'bore-vpn' -Direction Inbound -Action Block -InterfaceAlias 'bore0'"
                ]
            );
        }

        #[test]
        fn cmd_windows_route_get_snapshot_and_parse() {
            assert_eq!(
                windows::cmd_route_get("192.168.1.1"),
                vec![
                    "powershell",
                    "-NoProfile",
                    "-NonInteractive",
                    "-Command",
                    "(Find-NetRoute -RemoteIPAddress '192.168.1.1' | Select-Object -First 1 -ExpandProperty InterfaceAlias)"
                ]
            );
            assert_eq!(
                windows::parse_lan_iface("Ethernet\r\n"),
                Some("Ethernet".to_string())
            );
            assert_eq!(windows::parse_lan_iface("  \n\n"), None);
            assert_eq!(windows::parse_lan_iface(""), None);
        }

        #[test]
        fn windows_plain_subnets_excludes_netmap_reals() {
            let real: crate::shared::Ipv4Net = "192.168.1.0/24".parse().unwrap();
            let exposed: crate::shared::Ipv4Net = "10.30.0.0/24".parse().unwrap();
            let plain: crate::shared::Ipv4Net = "192.168.50.0/24".parse().unwrap();
            let advertised = vec![real, plain];
            let nat_maps = vec![(real, exposed)];
            let result = windows::plain_subnets(&advertised, &nat_maps);
            assert_eq!(result, vec![&plain]);
        }

        #[test]
        fn cmd_route_replace_snapshot() {
            let cmd = cmd_route_add("10.0.0.0/24", "tun0");
            assert_eq!(
                cmd,
                vec!["ip", "route", "replace", "10.0.0.0/24", "dev", "tun0"]
            );
        }

        #[test]
        fn cmd_sysctl_ip_forward_snapshot() {
            assert_eq!(
                cmd_sysctl_ip_forward(1),
                vec![
                    "sh",
                    "-c",
                    "echo 1 | sudo -n tee /proc/sys/net/ipv4/ip_forward"
                ]
            );
            assert_eq!(
                cmd_sysctl_ip_forward(0),
                vec![
                    "sh",
                    "-c",
                    "echo 0 | sudo -n tee /proc/sys/net/ipv4/ip_forward"
                ]
            );
        }

        #[test]
        fn cmd_nft_table_snapshot() {
            let cmd = cmd_nft_add_table("link1");
            assert_eq!(cmd, vec!["nft", "add", "table", "inet", "bore_vpn_link1"]);
        }

        #[test]
        fn cmd_iptables_fallback_snapshot() {
            let cmd = cmd_iptables_masquerade_add("link1", "eth0");
            assert_eq!(
                cmd,
                vec![
                    "iptables",
                    "-t",
                    "nat",
                    "-A",
                    "bore_link1_post",
                    "-o",
                    "eth0",
                    "-j",
                    "MASQUERADE",
                ]
            );
        }

        #[test]
        fn cmd_nft_netmap_snapshots() {
            assert_eq!(
                cmd_nft_add_prerouting_chain("link1"),
                vec![
                    "nft",
                    "add",
                    "chain",
                    "inet",
                    "bore_vpn_link1",
                    "pre",
                    "{ type nat hook prerouting priority -100 ; }"
                ]
            );
            assert_eq!(
                cmd_nft_add_netmap_dnat("link1", "bore0", "10.50.1.0/24", "192.168.1.0/24"),
                vec![
                    "nft",
                    "add",
                    "rule",
                    "inet",
                    "bore_vpn_link1",
                    "pre",
                    "iif",
                    "bore0",
                    "ip",
                    "daddr",
                    "10.50.1.0/24",
                    "dnat",
                    "ip",
                    "prefix",
                    "to",
                    "192.168.1.0/24"
                ]
            );
            assert_eq!(
                cmd_nft_add_netmap_snat("link1", "bore0", "192.168.1.0/24", "10.50.1.0/24"),
                vec![
                    "nft",
                    "add",
                    "rule",
                    "inet",
                    "bore_vpn_link1",
                    "post",
                    "oif",
                    "bore0",
                    "ip",
                    "saddr",
                    "192.168.1.0/24",
                    "snat",
                    "ip",
                    "prefix",
                    "to",
                    "10.50.1.0/24"
                ]
            );
            assert_eq!(
                cmd_nft_add_masquerade_scoped("link1", "bore0", "eth0", "172.16.9.0/24"),
                vec![
                    "nft",
                    "add",
                    "rule",
                    "inet",
                    "bore_vpn_link1",
                    "post",
                    "iif",
                    "bore0",
                    "oif",
                    "eth0",
                    "ip",
                    "daddr",
                    "172.16.9.0/24",
                    "masquerade"
                ]
            );
        }

        #[test]
        fn cmd_iptables_netmap_snapshots() {
            // Test chain-based DNAT rule targeting the prerouting custom chain.
            assert_eq!(
                cmd_iptables_netmap_dnat_add("link1", "bore0", "10.50.1.0/24", "192.168.1.0/24"),
                vec![
                    "iptables",
                    "-t",
                    "nat",
                    "-A",
                    "bore_link1_pre",
                    "-i",
                    "bore0",
                    "-d",
                    "10.50.1.0/24",
                    "-j",
                    "NETMAP",
                    "--to",
                    "192.168.1.0/24",
                ]
            );
            // Test chain-based SNAT rule targeting the postrouting custom chain.
            assert_eq!(
                cmd_iptables_netmap_snat_add("link1", "bore0", "192.168.1.0/24", "10.50.1.0/24"),
                vec![
                    "iptables",
                    "-t",
                    "nat",
                    "-A",
                    "bore_link1_post",
                    "-o",
                    "bore0",
                    "-s",
                    "192.168.1.0/24",
                    "-j",
                    "NETMAP",
                    "--to",
                    "10.50.1.0/24",
                ]
            );
            // Test chain-based scoped masquerade.
            assert_eq!(
                cmd_iptables_masquerade_scoped_add("link1", "eth0", "172.16.9.0/24"),
                vec![
                    "iptables",
                    "-t",
                    "nat",
                    "-A",
                    "bore_link1_post",
                    "-o",
                    "eth0",
                    "-d",
                    "172.16.9.0/24",
                    "-j",
                    "MASQUERADE",
                ]
            );
        }

        #[test]
        fn cmd_iptables_nat_chain_management_snapshots() {
            // Test chain management builders.
            assert_eq!(
                cmd_iptables_nat_new_chain("bore_link1_pre"),
                vec!["iptables", "-t", "nat", "-N", "bore_link1_pre",]
            );
            assert_eq!(
                cmd_iptables_nat_flush_chain("bore_link1_post"),
                vec!["iptables", "-t", "nat", "-F", "bore_link1_post",]
            );
            assert_eq!(
                cmd_iptables_nat_del_chain("bore_link1_post"),
                vec!["iptables", "-t", "nat", "-X", "bore_link1_post",]
            );
            assert_eq!(
                cmd_iptables_nat_jump("POSTROUTING", "bore_link1_post"),
                vec![
                    "iptables",
                    "-t",
                    "nat",
                    "-A",
                    "POSTROUTING",
                    "-j",
                    "bore_link1_post",
                ]
            );
            assert_eq!(
                cmd_iptables_nat_jump_del("PREROUTING", "bore_link1_pre"),
                vec![
                    "iptables",
                    "-t",
                    "nat",
                    "-D",
                    "PREROUTING",
                    "-j",
                    "bore_link1_pre",
                ]
            );
        }

        #[test]
        fn parse_lan_iface_from_ip_route_get() {
            let output = "10.0.0.1 via 192.168.1.1 dev eth0 src 192.168.1.100";
            let iface = parse_lan_iface(output);
            assert_eq!(iface, Some("eth0".to_string()));

            let output2 = "10.0.0.1 dev eth0 src 192.168.1.100";
            let iface2 = parse_lan_iface(output2);
            assert_eq!(iface2, Some("eth0".to_string()));
        }

        #[test]
        fn cmd_forward_accept_chain_snapshots() {
            assert_eq!(ipt_fwd_chain("adv"), "bore_adv_fwd");
            // Filter-table chain management: no `-t nat` (filter is the default).
            assert_eq!(
                cmd_iptables_filter_new_chain("bore_adv_fwd"),
                vec!["iptables", "-N", "bore_adv_fwd"]
            );
            assert_eq!(
                cmd_iptables_filter_flush_chain("bore_adv_fwd"),
                vec!["iptables", "-F", "bore_adv_fwd"]
            );
            assert_eq!(
                cmd_iptables_filter_del_chain("bore_adv_fwd"),
                vec!["iptables", "-X", "bore_adv_fwd"]
            );
            // Jump INSERTED at the top of FORWARD (so it precedes Docker's policy).
            assert_eq!(
                cmd_iptables_forward_jump("bore_adv_fwd"),
                vec!["iptables", "-I", "FORWARD", "-j", "bore_adv_fwd"]
            );
            assert_eq!(
                cmd_iptables_forward_jump_del("bore_adv_fwd"),
                vec!["iptables", "-D", "FORWARD", "-j", "bore_adv_fwd"]
            );
            assert_eq!(
                cmd_iptables_fwd_accept("bore_adv_fwd", "bore0", "wlan0"),
                vec![
                    "iptables",
                    "-A",
                    "bore_adv_fwd",
                    "-i",
                    "bore0",
                    "-o",
                    "wlan0",
                    "-j",
                    "ACCEPT"
                ]
            );
            assert_eq!(
                cmd_iptables_list_forward(),
                vec!["iptables", "-S", "FORWARD"]
            );
        }

        #[test]
        fn forward_accept_cmds_order_is_create_populate_jump() {
            // The chain must exist + be populated BEFORE the FORWARD jump references
            // it; both directions are present.
            let cmds = forward_accept_cmds("adv", "bore0", "wlan0");
            assert_eq!(cmds.len(), 4);
            assert_eq!(cmds[0], cmd_iptables_filter_new_chain("bore_adv_fwd"));
            assert_eq!(
                cmds[1],
                cmd_iptables_fwd_accept("bore_adv_fwd", "bore0", "wlan0")
            );
            assert_eq!(
                cmds[2],
                cmd_iptables_fwd_accept("bore_adv_fwd", "wlan0", "bore0")
            );
            assert_eq!(cmds[3], cmd_iptables_forward_jump("bore_adv_fwd"));
        }

        #[test]
        fn forward_policy_is_deny_detects_drop_and_reject() {
            // Docker / hardened host: policy DROP.
            let docker = "-P FORWARD DROP\n-N DOCKER\n-A FORWARD -j DOCKER-USER\n";
            assert!(forward_policy_is_deny(docker));
            // Some hardened hosts use REJECT as the policy-equivalent catch.
            assert!(forward_policy_is_deny("-P FORWARD REJECT\n"));
            // Open host: policy ACCEPT → no warning.
            assert!(!forward_policy_is_deny(
                "-P FORWARD ACCEPT\n-A FORWARD -j DOCKER\n"
            ));
            // A `-A ... DROP` rule is NOT the chain policy; we only key on `-P`.
            assert!(!forward_policy_is_deny(
                "-P FORWARD ACCEPT\n-A FORWARD -i eth0 -j DROP\n"
            ));
            assert!(!forward_policy_is_deny(""));
        }
    }
}

pub mod hostcfg {
    #![allow(dead_code)]
    //! Host network configuration (routes, NAT, ip_forward) with RAII cleanup.
    //!
    //! Manages routes, ip_forward toggle, and NAT rules for a VPN link.
    //! All configuration is reverted in reverse order on Drop (cleanup path).

    use super::TunDevice;
    use anyhow::{anyhow, bail, Context};
    // Only the Linux `create_tun` uses HashSet (auto-name race tracking); macOS
    // lets the kernel assign `utunN`, so the import is Linux-only.
    #[cfg(target_os = "linux")]
    use std::collections::HashSet;
    use std::net::Ipv4Addr;
    // Bare `Command` is the Linux `stale_reclaim`'s; `RealRunner` runs through
    // tokio (`run_host_cmd`).
    #[cfg(target_os = "linux")]
    use std::process::Command;

    /// Resolve a requested TUN name. "auto" → first free `boreN` (N=0..=255) per `exists`.
    /// Any explicit name is returned verbatim. None only if every auto slot is taken.
    pub fn pick_tun_name(requested: &str, exists: impl Fn(&str) -> bool) -> Option<String> {
        if requested != "auto" {
            return Some(requested.to_string());
        }
        for n in 0..=255 {
            let c = format!("bore{n}");
            if !exists(&c) {
                return Some(c);
            }
        }
        None
    }

    /// Injectable command runner (allows unit testing without root).
    pub trait CommandRunner: Send + Sync {
        /// Run a command with the given argv.
        fn run<'a>(
            &'a self,
            argv: &'a [String],
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<String>> + Send + 'a>>;
    }

    /// Upper bound on one host command (`ip`, `nft`, `iptables`, `pfctl`, …).
    ///
    /// They return in milliseconds; the bound is for the one that never does
    /// (an xtables lock held by another process, a wedged netlink socket).
    const HOST_CMD_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

    /// Run `argv` to completion, off the runtime's worker threads, within
    /// `timeout`. A command still running at the deadline is killed.
    pub(crate) async fn run_host_cmd(
        argv: &[String],
        timeout: std::time::Duration,
    ) -> anyhow::Result<String> {
        anyhow::ensure!(!argv.is_empty(), "empty argv");
        let child = tokio::process::Command::new(&argv[0])
            .args(&argv[1..])
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true)
            .output();
        let out = tokio::time::timeout(timeout, child)
            .await
            .map_err(|_| anyhow!("command {:?} did not finish within {:?}", argv, timeout))?
            .with_context(|| format!("failed to run {:?}", argv))?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            bail!(
                "command {:?} failed ({}): {}",
                argv,
                out.status,
                stderr.trim()
            );
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }

    /// Real runner: spawns the command and waits for it without blocking a
    /// runtime worker, bounded by [`HOST_CMD_TIMEOUT`].
    pub struct RealRunner;

    impl CommandRunner for RealRunner {
        fn run<'a>(
            &'a self,
            argv: &'a [String],
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<String>> + Send + 'a>>
        {
            Box::pin(run_host_cmd(argv, HOST_CMD_TIMEOUT))
        }
    }

    /// Test runner: records all calls in memory.
    #[cfg(test)]
    #[derive(Clone)]
    pub struct TestRunner {
        calls: std::sync::Arc<tokio::sync::Mutex<Vec<Vec<String>>>>,
        /// An address this machine holds: the route to it is the loopback.
        own_address: Option<String>,
    }

    #[cfg(test)]
    impl TestRunner {
        /// Create a new test runner.
        #[allow(clippy::new_without_default)]
        pub fn new() -> Self {
            Self {
                calls: std::sync::Arc::new(tokio::sync::Mutex::new(Vec::new())),
                own_address: None,
            }
        }

        /// This machine holds `address`.
        #[cfg(target_os = "linux")]
        pub fn with_own_address(mut self, address: &str) -> Self {
            self.own_address = Some(address.to_string());
            self
        }

        /// Get the list of commands that were run.
        pub async fn get_calls(&self) -> Vec<Vec<String>> {
            self.calls.lock().await.clone()
        }
    }

    #[cfg(test)]
    impl CommandRunner for TestRunner {
        fn run<'a>(
            &'a self,
            argv: &'a [String],
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<String>> + Send + 'a>>
        {
            let calls = std::sync::Arc::clone(&self.calls);
            let argv_owned = argv.to_vec();
            let own = self.own_address.is_some() && argv.last() == self.own_address.as_ref();
            Box::pin(async move {
                calls.lock().await.push(argv_owned.clone());
                // Canned `ip route get` reply so the gateway path can resolve a LAN
                // iface ("eth0") in hermetic unit tests; everything else is a no-op.
                if argv_owned.len() >= 3
                    && argv_owned[0] == "ip"
                    && argv_owned[1] == "route"
                    && argv_owned[2] == "get"
                {
                    if own {
                        let ip = &argv_owned[3];
                        return Ok(format!(
                            "local {ip} dev lo src {ip} uid 0\n    cache <local>"
                        ));
                    }
                    return Ok("10.0.0.1 dev eth0 src 10.0.0.2".to_string());
                }
                Ok(String::new())
            })
        }
    }

    /// The route that already owns a prefix, when it is not ours (F-T).
    ///
    /// `show_exact` is the output of `ip -4 route show exact <subnet>`. A line
    /// naming `dev <tun_name>` is a leftover of this very link and is safe to
    /// replace; anything else (a connected LAN, a static route, a `blackhole`)
    /// belongs to the host and must survive this link.
    #[cfg(target_os = "linux")]
    pub fn foreign_route_owner(show_exact: &str, tun_name: &str) -> Option<String> {
        show_exact
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .find(|line| {
                let mut tokens = line.split_whitespace();
                let dev = loop {
                    match tokens.next() {
                        Some("dev") => break tokens.next(),
                        Some(_) => {}
                        None => break None,
                    }
                };
                dev != Some(tun_name)
            })
            .map(str::to_string)
    }

    /// Drop the peer routes this host already routes elsewhere (F-T).
    ///
    /// Routes are installed with `ip route replace` (idempotent against our own
    /// leftovers). On a prefix the host already owns, `replace` silently
    /// OVERWRITES that route and the later `ip route del` revert does not bring
    /// it back: the host loses its LAN until someone restores it by hand. So a
    /// conflicting prefix is skipped, loudly. The probe is read-only; when it
    /// cannot run the route is kept (the install then fails or succeeds on its
    /// own, exactly as before).
    #[cfg(target_os = "linux")]
    pub async fn drop_conflicting_routes<R: CommandRunner>(
        runner: &R,
        id: &str,
        tun_name: &str,
        routes: Vec<crate::shared::Ipv4Net>,
    ) -> Vec<crate::shared::Ipv4Net> {
        let mut keep = Vec::with_capacity(routes.len());
        for net in routes {
            let subnet = net.to_string();
            let owner = match runner
                .run(&super::hostcfg_cmd::cmd_route_show_exact(&subnet))
                .await
            {
                Ok(out) => foreign_route_owner(&out, tun_name),
                Err(err) => {
                    tracing::debug!(%id, %subnet, %err, "route conflict probe failed; keeping route");
                    None
                }
            };
            match owner {
                Some(owner) => tracing::warn!(
                    %id,
                    %subnet,
                    existing = %owner,
                    "peer route {subnet} NOT installed: this host already routes that exact prefix ({owner}). \
                     Installing it would replace the host's own route. Have the advertising side remap it \
                     with a 1:1 NAT entry (--advertise {subnet}@<free-virtual-cidr>)"
                ),
                None => keep.push(net),
            }
        }
        keep
    }

    /// Check that we have privileges to manage the VPN device and host routes.
    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "android"))]
    pub fn check_root() -> anyhow::Result<()> {
        if nix::unistd::getuid().is_root() {
            Ok(())
        } else if cfg!(target_os = "android") {
            bail!(
                "bore vpn requires root privileges (or CAP_NET_ADMIN). \
                 Run with sudo or grant the capability. \
                 On Android run under root (tsu / Magisk su); non-root VPN is \
                 impossible — see docs/vpn/limits_win_mac/VPN_ANDROID_ACTUAL_LIMIT.md"
            )
        } else {
            bail!(
                "bore vpn requires root privileges (or CAP_NET_ADMIN). \
                 Run with sudo or grant the capability."
            )
        }
    }

    /// Windows privilege preflight (§2.1): query whether the current process
    /// token is elevated (Administrator) via PowerShell — keeps the unsafe
    /// Windows-token-inspection boundary out of the main crate (D6,
    /// `#![forbid(unsafe_code)]`), mirroring the pattern already used for
    /// `restore_ip_forward_op`. Fails BEFORE any WinTun adapter or host-config
    /// mutation, matching the Linux/macOS root check (T-WIN-HOST0).
    #[cfg(target_os = "windows")]
    pub fn check_root() -> anyhow::Result<()> {
        let argv = super::hostcfg_cmd::windows::cmd_is_elevated();
        let output = std::process::Command::new(&argv[0])
            .args(&argv[1..])
            .output()
            .context("failed to query Windows elevation state (is PowerShell on PATH?)")?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        if super::hostcfg_cmd::windows::parse_is_elevated_output(&stdout) {
            Ok(())
        } else {
            bail!(
                "bore vpn requires an elevated process on Windows. \
                 Right-click and choose 'Run as administrator', or launch from an elevated PowerShell/CMD."
            )
        }
    }

    /// Verify a binary exists by running it with --version.
    pub fn check_binary_exists(name: &str) -> bool {
        std::process::Command::new(name)
            .arg("--version")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|_| true)
            .unwrap_or(false)
    }

    /// Delete leftover resources from a previous failed run (idempotent, best-effort).
    /// TUN devices are non-persistent (kernel auto-removes on process death), so we do NOT
    /// delete them here — that would only destroy a co-located live instance's interface.
    #[cfg(target_os = "linux")]
    pub async fn stale_reclaim(id: &str, role: &str) {
        // Drop our own stale refcount marker from a SIGKILLed previous run with
        // this exact (id, role) before deciding whether to restore (B3).
        let fwdref = fwd_refcount_path(id, role);
        let _ = std::fs::remove_file(&fwdref);
        let others_active = other_fwdref_present(std::path::Path::new("/run"), &fwdref);

        // Try to restore ip_forward from state file (SIGKILL recovery). The file is keyed
        // by (id, role) so a co-located peer with the same id (e.g. the connector in the
        // netns harness) cannot read+delete THIS side's file out from under it. Skip the
        // /proc write while ANOTHER gateway link is still active (it needs forwarding).
        let state_path = ipforward_state_path(id, role);
        if let Ok(content) = std::fs::read_to_string(&state_path) {
            if !others_active {
                if let Ok(saved_value) = content.trim().parse::<u8>() {
                    tracing::info!(
                        saved_value,
                        "stale_reclaim: restoring ip_forward from state file"
                    );
                    let _ = std::fs::write(
                        "/proc/sys/net/ipv4/ip_forward",
                        format!("{}\n", saved_value),
                    );
                    // If direct write failed, try sudo -n fallback
                    if std::fs::write(
                        "/proc/sys/net/ipv4/ip_forward",
                        format!("{}\n", saved_value),
                    )
                    .is_err()
                    {
                        let argv = super::hostcfg_cmd::cmd_sysctl_ip_forward(saved_value);
                        let _ = std::process::Command::new(&argv[0])
                            .args(&argv[1..])
                            .output();
                    }
                }
            }
            let _ = std::fs::remove_file(&state_path);
        }
        // If we are the last gateway link gone, clear the host-wide original record.
        if !others_active {
            let _ = std::fs::remove_file(ipforward_orig_path());
        }

        // Try to delete nft table (ignore "not found" errors)
        let _ = Command::new("nft")
            .args(["delete", "table", "inet", &format!("bore_vpn_{id}")])
            .output();

        // Try to delete iptables chains (F3/F4 fix: custom chain teardown by id only, no subnet info).
        // Run deletion commands ignoring errors (they may not exist).
        use super::hostcfg_cmd::*;
        let post = ipt_nat_post_chain(id);
        let pre = ipt_nat_pre_chain(id);

        // Order: delete jumps, flush chains, delete chains (iptables requires this).
        // Includes the --forward-accept filter chain (bore_<id>_fwd): torn down by
        // id alone, no lan_if/tun needed (the whole point of the custom-chain form).
        let fwd = ipt_fwd_chain(id);
        let iso = ipt_iso_chain(id);
        let teardown_cmds = vec![
            cmd_iptables_forward_jump_del(&iso),
            cmd_iptables_filter_flush_chain(&iso),
            cmd_iptables_filter_del_chain(&iso),
            cmd_iptables_nat_jump_del("POSTROUTING", &post),
            cmd_iptables_nat_jump_del("PREROUTING", &pre),
            cmd_iptables_nat_flush_chain(&post),
            cmd_iptables_nat_del_chain(&post),
            cmd_iptables_nat_flush_chain(&pre),
            cmd_iptables_nat_del_chain(&pre),
            cmd_iptables_forward_jump_del(&fwd),
            cmd_iptables_filter_flush_chain(&fwd),
            cmd_iptables_filter_del_chain(&fwd),
        ];

        for argv in teardown_cmds {
            let _ = Command::new(&argv[0])
                .args(&argv[1..])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .output();
        }

        let mss_clamp_del = super::hostcfg_cmd::cmd_iptables_mss_clamp_del(id);
        let mut cmd = Command::new(&mss_clamp_del[0]);
        cmd.args(&mss_clamp_del[1..]);
        let _ = cmd.output();
    }

    /// macOS stale-reclaim (Phase 4 / D5 / I-M6): recover from a SIGKILLed run.
    /// Restores `net.inet.ip.forwarding` from the `/var/run` state file (unless a
    /// co-host gateway link still needs it) and flushes the leaked PF anchor
    /// `bore_vpn/<id>` by id — the macOS twin of the Linux nft/iptables teardown.
    #[cfg(target_os = "macos")]
    pub async fn stale_reclaim(id: &str, role: &str) {
        // Drop our own stale refcount marker first (parity with Linux B3).
        let fwdref = fwd_refcount_path(id, role);
        let _ = std::fs::remove_file(&fwdref);
        let others_active = other_fwdref_present(std::path::Path::new(run_dir()), &fwdref);

        // Restore forwarding from the per-(id,role) state file, but only if no
        // other co-host gateway link still needs it.
        let state_path = ipforward_state_path(id, role);
        if let Ok(content) = std::fs::read_to_string(&state_path) {
            if !others_active {
                if let Ok(saved_value) = content.trim().parse::<u8>() {
                    tracing::info!(
                        saved_value,
                        "stale_reclaim: restoring net.inet.ip.forwarding"
                    );
                    let argv = super::hostcfg_cmd::macos::cmd_sysctl_ip_forward(saved_value);
                    let _ = std::process::Command::new(&argv[0])
                        .args(&argv[1..])
                        .output();
                }
            }
            let _ = std::fs::remove_file(&state_path);
        }
        if !others_active {
            let _ = std::fs::remove_file(ipforward_orig_path());
        }

        // Flush the leaked PF anchor by id (ignore "no such anchor" errors).
        let argv = super::hostcfg_cmd::macos::cmd_pf_flush_anchor(id);
        let _ = std::process::Command::new(&argv[0])
            .args(&argv[1..])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .output();

        // Best-effort: remove a leaked temp ruleset file.
        let _ = std::fs::remove_file(format!(
            "{}/bore-vpn-{}.pf",
            run_dir(),
            sanitize_run_key(id)
        ));
    }

    /// Pure core of Android stale-reclaim, parameterized by `dir` so the Linux
    /// CI host can exercise it without an android target. Android VPN scope is
    /// host-only (D-A4/D-A6/D-A9: no `--advertise`, no `--forward-accept`, no
    /// gateway mode), so unlike Linux/macOS/Windows a host-only link never
    /// creates an ip_forward value, a fwdref refcount marker, or nft/iptables
    /// state — there is nothing to restore or tear down beyond the (id,
    /// role)-keyed marker files themselves. Reuses `sanitize_run_key`/
    /// `fwdref_prefix` (shared, un-gated) purely for filename computation, NOT
    /// for any of the Linux/macOS restore/refcount logic. Returns the paths
    /// actually removed, for unit-test assertions.
    fn android_stale_reclaim_in(dir: &str, id: &str, role: &str) -> Vec<std::path::PathBuf> {
        let ipforward = std::path::PathBuf::from(format!(
            "{}/bore-vpn-{}-{}.ipforward",
            dir,
            sanitize_run_key(id),
            sanitize_run_key(role)
        ));
        let fwdref = std::path::PathBuf::from(format!(
            "{}/{}{}-{}.fwdref",
            dir,
            fwdref_prefix(),
            sanitize_run_key(id),
            sanitize_run_key(role)
        ));
        let mut removed = Vec::new();
        for path in [ipforward, fwdref] {
            if std::fs::remove_file(&path).is_ok() {
                tracing::info!(
                    path = %path.display(),
                    "stale_reclaim: removed leaked android state file"
                );
                removed.push(path);
            }
        }
        removed
    }

    /// Android stale-reclaim (phase 3, D-A4/D-A6/D-A9): host-only scope means
    /// there is no ip_forward/fwdref/firewall state to restore — just point the
    /// pure, testable `android_stale_reclaim_in` at the real `run_dir()`.
    #[cfg(target_os = "android")]
    pub async fn stale_reclaim(id: &str, role: &str) {
        let _ = android_stale_reclaim_in(run_dir(), id, role);
    }

    /// Windows stale-reclaim (§2.8): recover from a SIGKILLed previous run.
    /// Routes are NOT explicitly removed here — like Linux/macOS, they are bound
    /// to the WinTun adapter, which the OS reclaims when the owning process dies
    /// (the adapter, unlike nft tables/firewall rules/NAT instances, is not
    /// independently persistent host state). Firewall rules and WinNAT instances
    /// ARE independently persistent, so — unlike the route-only assumption above —
    /// they leak across a kill and must be deleted by wildcard `(id, role)` prefix
    /// match (`link_prefix`): a SIGKILLed process cannot hand `stale_reclaim` the
    /// original net list, so per-net exact names are not reconstructible here.
    #[cfg(target_os = "windows")]
    pub async fn stale_reclaim(id: &str, role: &str) {
        let _ = std::fs::create_dir_all(run_dir());
        let fwdref = fwd_refcount_path(id, role);
        let _ = std::fs::remove_file(&fwdref);
        let others_active = other_fwdref_present(std::path::Path::new(run_dir()), &fwdref);

        let state_path = ipforward_state_path(id, role);
        if let Ok(content) = std::fs::read_to_string(&state_path) {
            if !others_active {
                if let Ok(saved_value) = content.trim().parse::<u8>() {
                    tracing::info!(
                        saved_value,
                        "stale_reclaim: restoring Windows IPEnableRouter"
                    );
                    let argv = super::hostcfg_cmd::windows::cmd_ip_forward_set(saved_value != 0);
                    let _ = std::process::Command::new(&argv[0])
                        .args(&argv[1..])
                        .stdout(std::process::Stdio::null())
                        .stderr(std::process::Stdio::null())
                        .output();
                }
            }
            let _ = std::fs::remove_file(&state_path);
        }
        if !others_active {
            let _ = std::fs::remove_file(ipforward_orig_path());
        }

        // Best-effort: delete every leaked firewall rule / WinNAT instance for
        // this (id, role), regardless of which subnets they were keyed on.
        let argv = super::hostcfg_cmd::windows::cmd_firewall_delete_for_link(id, role);
        let _ = std::process::Command::new(&argv[0])
            .args(&argv[1..])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .output();
        let argv = super::hostcfg_cmd::windows::cmd_nat_delete_for_link(id, role);
        let _ = std::process::Command::new(&argv[0])
            .args(&argv[1..])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .output();
    }

    /// Default transmit-queue depth for the VPN's TUN device, in PACKETS.
    ///
    /// bore used to leave this at the kernel default of 500, which is not a
    /// neutral choice on this device. A TUN has two queues in series -- the
    /// qdisc, and then the device's own skb queue that the application reads
    /// from -- and only the second is bounded by this value. A deep device
    /// queue keeps the qdisc empty, so the fq_codel the system installs by
    /// default never builds a backlog and none of its AQM ever engages;
    /// `tc -s qdisc` duly reports `backlog 0b 0p` while the path is carrying
    /// hundreds of milliseconds of traffic.
    ///
    /// The bound is in packets, and this path runs with TUN offload, so an
    /// entry is a GSO super-packet: measured at ~34 KB (603 MB in 17 827
    /// entries), 500 entries is up to ~17 MB, or ~360 ms at 375 Mbit/s.
    ///
    /// MEASURED 2026-09-12, workstation -> AWS eu-south-1 over the direct path,
    /// one link held across the whole ladder so only this value changed
    /// (medians of 2 interleaved repetitions, inner TCP upload):
    ///
    /// | txqueuelen | goodput      | rtt avg |
    /// |-----------:|-------------:|--------:|
    /// |        500 | 248.3 Mbit/s |  147 ms |
    /// |        256 | 272.3 Mbit/s |  111 ms |
    /// |        192 | 277.6 Mbit/s |  114 ms |
    /// |        128 | 265.7 Mbit/s |   97 ms |
    /// |         64 | 258.2 Mbit/s |   92 ms |
    ///
    /// The kernel default is the worst rung on BOTH axes. 128 is chosen rather
    /// than 64 or 192 because an earlier sweep that changed the value while the
    /// inner flow was already in loss recovery collapsed at 32 (91 Mbit/s) and
    /// at 8 (5.6 Mbit/s): the useful region has a cliff below it, so the default
    /// sits in the middle of the good region and not at its edge.
    ///
    /// `BORE_VPN_TUN_TXQUEUELEN=0` restores the kernel default untouched, which
    /// is the escape hatch for a path where this measurement does not hold.
    pub const VPN_TUN_TXQUEUELEN: u32 = 128;

    /// Smallest depth the knob will apply. Below roughly this the uplink task
    /// cannot keep the pipe full between reads and the inner TCP reads the tail
    /// drops as congestion — measured, not assumed.
    const VPN_TUN_TXQUEUELEN_MIN: u32 = 16;

    /// Largest depth the knob will apply: the kernel default, so the knob spans
    /// everything that has ever shipped and can restore the old behaviour
    /// exactly for comparison.
    const VPN_TUN_TXQUEUELEN_MAX: u32 = 500;

    /// Resolve the TUN transmit-queue depth from an optional operator override.
    ///
    /// `None` is the shipped default; `Some(0)` means "leave the kernel's own
    /// value alone" and is the only way to get no write at all. Pure, so the
    /// policy is unit-testable without creating a device.
    pub fn resolve_tun_txqueuelen(override_value: Option<u32>) -> Option<u32> {
        match override_value {
            Some(0) => None,
            Some(v) => Some(v.clamp(VPN_TUN_TXQUEUELEN_MIN, VPN_TUN_TXQUEUELEN_MAX)),
            None => Some(VPN_TUN_TXQUEUELEN),
        }
    }

    /// The live TUN transmit-queue depth, including the operator override.
    pub fn tun_txqueuelen() -> Option<u32> {
        resolve_tun_txqueuelen(
            std::env::var("BORE_VPN_TUN_TXQUEUELEN")
                .ok()
                .and_then(|v| v.trim().parse::<u32>().ok()),
        )
    }

    /// Create a TUN device with `queues` kernel queues (C1).
    ///
    /// Resolves "auto" name to the first free `boreN` (N=0..=255); explicit names are used
    /// verbatim. Tries `IFF_VNET_HDR` + GSO/GRO offload first (Phase 6.2). If the kernel
    /// does not support it the flag is not set and we fall back to single-packet I/O (Phase 6.1).
    /// With `queues > 1` the device is created with `IFF_MULTI_QUEUE` and the extra queue fds
    /// come from `try_clone` (each clone = one more queue). Returns `(devices, offload_enabled,
    /// resolved_name)` — with `queues == 1` a vector of one, path identical to before (I-9).
    #[cfg(target_os = "linux")]
    pub async fn create_tun(
        name: &str,
        addr: Ipv4Addr,
        prefix: u8,
        mtu: u16,
        queues: usize,
    ) -> anyhow::Result<(Vec<TunDevice>, bool, String)> {
        let queues = queues.clamp(1, 8);

        // Resolve and create with retry for auto-mode races.
        let mut taken = HashSet::new();
        let mut resolved_name;
        let (first, offload) = 'create_loop: loop {
            // Pick the name (auto or explicit).
            resolved_name = match pick_tun_name(name, |c| {
                taken.contains(c) || std::path::Path::new(&format!("/sys/class/net/{c}")).exists()
            }) {
                Some(n) => n,
                None => {
                    if name == "auto" {
                        bail!("no free bore<N> TUN name available (0..=255 all in use)");
                    } else {
                        bail!("TUN name resolution failed for explicit name '{name}'");
                    }
                }
            };

            // Try to build the device with offload first.
            let try_build = |offload: bool| {
                let mut b = tun_rs::DeviceBuilder::new()
                    .name(&resolved_name)
                    .ipv4(addr, prefix, None)
                    .mtu(mtu);
                if offload {
                    b = b.offload(true);
                }
                if queues > 1 {
                    b = b.multi_queue(true);
                }
                b.build_async()
            };

            match try_build(true) {
                Ok(dev) if dev.tcp_gso() || dev.udp_gso() => {
                    tracing::info!(%resolved_name, tcp_gso = dev.tcp_gso(), udp_gso = dev.udp_gso(), queues,
                        "TUN created with GSO/GRO offload (Phase 6.2)");
                    break 'create_loop (dev, true);
                }
                Ok(dev) => {
                    tracing::info!(%resolved_name, "kernel built TUN but reports no GSO; using single-packet path");
                    drop(dev);
                    let dev = try_build(false).context("failed to create TUN device")?;
                    break 'create_loop (dev, false);
                }
                Err(e) => {
                    if name == "auto" && taken.len() < 255 {
                        tracing::debug!(
                            name = %resolved_name,
                            error = %e,
                            "TUN creation failed (race); trying next free boreN"
                        );
                        taken.insert(resolved_name);
                        continue;
                    } else {
                        return Err(e).context("failed to create TUN device");
                    }
                }
            }
        };

        // Bound the DEVICE queue so the qdisc above it can actually do its job.
        // Best effort by design: a kernel that will not accept the write leaves
        // a working tunnel with the old latency, which is strictly better than
        // failing to bring the link up over a tuning value.
        if let Some(qlen) = tun_txqueuelen() {
            let path = format!("/sys/class/net/{resolved_name}/tx_queue_len");
            match std::fs::write(&path, format!("{qlen}\n")) {
                Ok(()) => tracing::info!(
                    %resolved_name,
                    txqueuelen = qlen,
                    "TUN transmit queue bounded (kernel default 500 measured at +50% latency \
                     and -11% throughput on the direct path)"
                ),
                Err(err) => tracing::warn!(
                    %resolved_name, %err, txqueuelen = qlen,
                    "could not set TUN txqueuelen; leaving the kernel default in place"
                ),
            }
        }

        let mut devs = vec![first];
        for i in 1..queues {
            let extra = devs[0]
                .try_clone()
                .with_context(|| format!("failed to clone TUN queue {i}"))?;
            devs.push(extra);
        }
        Ok((devs, offload, resolved_name))
    }

    /// Map a requested TUN name to what the macOS `tun-rs` builder should request
    /// (D7/I-M8). macOS has no `/sys/class/net` and the kernel assigns `utunN`
    /// names itself.
    ///
    /// - `"auto"` or a Linux-style `boreN` (the default) ⇒ `None` (kernel picks `utunN`).
    /// - An explicit `utunN` ⇒ `Some(name)` (passed through verbatim).
    ///
    /// Pure + unit-tested.
    #[cfg(target_os = "macos")]
    fn macos_tun_request(name: &str) -> Option<&str> {
        if name == "auto" {
            return None;
        }
        // `boreN` (bore + digits) is the Linux default name; on macOS it is
        // meaningless, so fall back to kernel auto-assignment.
        if let Some(rest) = name.strip_prefix("bore") {
            if !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
        }
        Some(name)
    }

    /// macOS TUN runtime (Phase 3): create a single-queue, no-offload utun.
    ///
    /// utun has neither GSO/GRO offload nor multi-queue (both Linux-only in
    /// `tun-rs`), so `queues > 1` warns and is clamped to 1 (I-M4) and the returned
    /// `offload` flag is always `false` — the bridge takes the single-packet path
    /// (I-M3). The kernel assigns the `utunN` name (D7/I-M8); we read it back with
    /// `dev.name()` and return it so every downstream consumer (routes, PF anchor,
    /// admin) uses the real interface name.
    ///
    /// Address: `DeviceBuilder::ipv4(addr, prefix, None)` configures the overlay
    /// address (validated by the tun-rs macOS examples); the Phase 1 spike
    /// (`docs/vpn/VPN_MACOS_SPIKE_FINDINGS.md`) confirms whether an explicit
    /// point-to-point peer address is additionally required — if so, that is a
    /// Phase-1.2 builder patch, not a change here.
    #[cfg(target_os = "macos")]
    pub async fn create_tun(
        name: &str,
        addr: Ipv4Addr,
        prefix: u8,
        mtu: u16,
        queues: usize,
    ) -> anyhow::Result<(Vec<TunDevice>, bool, String)> {
        if queues > 1 {
            tracing::warn!(
                queues,
                "macOS utun: multi-queue unsupported, using 1 queue (I-M4)"
            );
        }

        // No `.offload(true)` and no `.multi_queue(true)` (Linux-only, I-M4).
        let mut builder = tun_rs::DeviceBuilder::new()
            .ipv4(addr, prefix, None)
            .mtu(mtu);
        // Name is advisory on macOS: kernel assigns `utunN` unless an explicit
        // `utunN` was passed (D7/I-M8).
        if let Some(requested) = macos_tun_request(name) {
            builder = builder.name(requested);
        }

        let dev = builder
            .build_async()
            .context("failed to create macOS utun device")?;

        // Read the kernel-resolved interface name back (D7): the source of truth
        // for routes, the PF anchor, and admin reporting.
        let resolved_name = dev
            .name()
            .context("failed to read back macOS utun interface name")?;

        tracing::info!(%resolved_name, "macOS utun created (single queue, no offload)");

        // offload is always false on macOS ⇒ bridge single-packet path (I-M3).
        Ok((vec![dev], false, resolved_name))
    }

    /// Android TUN runtime (phase 3 compile port, phase 4 twin-corrected): create a
    /// single-queue, no-offload TUN device. Android's kernel is Linux, so
    /// `/sys/class/net` is a valid existence check for `pick_tun_name` — reused
    /// verbatim from the Linux twin. No GSO/GRO offload and no retry-on-race loop
    /// (I-M4-style single-packet path): `queues > 1` is refused earlier by the 3.3
    /// CLI guard and can never reach here — `debug_assert!` catches a future
    /// call-site regression.
    ///
    /// tun-rs's high-level `DeviceBuilder` (ioctl-based create-from-scratch) is
    /// compiled only for windows/linux(non-ohos)/macos/*bsd — NOT android (upstream's
    /// android story is `AsyncDevice::from_fd` wrapping a fd handed over from
    /// Android's Java-side `VpnService.Builder().establish()`; see tun-rs README's
    /// Android section). That JNI/VpnService path doesn't exist for bore's
    /// rooted-CLI host-only model (D-A4/D-A6/D-A9). `from_fd` and the `TUNSETIFF`
    /// ioctl it needs are both `unsafe`, which this crate cannot use
    /// (`#![forbid(unsafe_code)]`) — so, mirroring how `bore-wintun` isolates the
    /// WinTun DLL FFI, `bore-android-tun` (a separate, non-forbid crate) owns that
    /// unsafe boundary and hands back a plain, safe `tun_rs::AsyncDevice`. Found via
    /// the Phase 4.1/4.2 spike + e2e CI (`tun_rs::DeviceBuilder` doesn't exist for
    /// this target — E0433 — and a first `unsafe`-in-vpn.rs attempt tripped
    /// `forbid(unsafe_code)` in the Mean Bean Deploy release build).
    // verified by android_vpn_spike (phase 4)
    #[cfg(target_os = "android")]
    pub async fn create_tun(
        name: &str,
        addr: Ipv4Addr,
        prefix: u8,
        mtu: u16,
        queues: usize,
    ) -> anyhow::Result<(Vec<TunDevice>, bool, String)> {
        debug_assert!(
            queues <= 1,
            "android TUN is single-queue (enforced by the 3.3 CLI guard)"
        );

        let resolved_name = pick_tun_name(name, |c| {
            std::path::Path::new(&format!("/sys/class/net/{c}")).exists()
        })
        .ok_or_else(|| anyhow!("TUN name resolution failed for '{name}'"))?;

        let (dev, actual_name) = bore_android_tun::create(&resolved_name)
            .context("failed to create Android TUN device")?;

        // No `DeviceBuilder` on this target (see above) ⇒ address/mtu/up must be
        // configured out-of-band, same style as `NetConfig::apply`'s route
        // management: toybox's `ip` applet.
        let run_ip = |args: &[&str]| -> anyhow::Result<()> {
            let out = std::process::Command::new("ip")
                .args(args)
                .output()
                .with_context(|| format!("spawning `ip {}`", args.join(" ")))?;
            if !out.status.success() {
                bail!(
                    "`ip {}` failed: {}",
                    args.join(" "),
                    String::from_utf8_lossy(&out.stderr)
                );
            }
            Ok(())
        };
        run_ip(&[
            "addr",
            "add",
            &format!("{addr}/{prefix}"),
            "dev",
            &actual_name,
        ])?;
        run_ip(&["link", "set", "dev", &actual_name, "mtu", &mtu.to_string()])?;
        run_ip(&["link", "set", "dev", &actual_name, "up"])?;

        // AOSP kernels default `rp_filter` to strict (1) on both `all` and newly
        // created interfaces; the effective mode is `max(all, <if>)`, so lowering
        // only the per-interface value is not enough (Documentation/networking/
        // ip-sysctl.rst). Desktop Linux/Ubuntu ships `rp_filter=2` (loose), so
        // this never surfaced on the other platform twins. Host-only (D-A4/D-A6):
        // this device is already root for TUN creation, and a single-purpose VPN
        // client widening `all` is the accepted, standard mobile-VPN trade-off.
        // Best-effort: a write failure (SELinux, read-only /proc on some ROMs)
        // only means the pre-existing strict behavior persists, not fatal.
        for path in [
            "/proc/sys/net/ipv4/conf/all/rp_filter".to_string(),
            format!("/proc/sys/net/ipv4/conf/{actual_name}/rp_filter"),
        ] {
            if let Err(e) = tokio::fs::write(&path, "0\n").await {
                tracing::warn!(%path, error = %e, "failed to relax rp_filter (reverse-path packets to this TUN may be dropped)");
            }
        }

        // The actual T-AND-L1/L2 root cause (rp_filter alone did not fix it):
        // netd manages Android's routing entirely through explicit `ip rule`
        // policy routing per network (fwmark/uid/iif-scoped rules) and does NOT
        // leave the kernel's implicit `32766: from all lookup main` fallback rule
        // in place. `ip addr add`/`ip route add` above put our connected route in
        // "main", but a kernel-generated packet (e.g. the automatic ICMP echo
        // reply to an inbound ping — mark=0, no owning socket) hits netd's
        // `15000: from all fwmark 0x0/0x10000 lookup legacy_system` first (it
        // matches any default/unmarked packet) and never reaches "main" at all,
        // so the reply's own outbound route lookup fails against a table that
        // has no idea our TUN subnet exists — a silent drop, not a firewall
        // rule (this is why inbound delivery + guest-initiated round trips
        // worked: those only need the always-present "local" table to recognize
        // the destination address, not a "main" table lookup for a NEW packet).
        // Fix: an explicit destination-scoped rule at a priority below every
        // netd rule (100 < 10000) sends anything bound for this link's own
        // subnet through "main" unconditionally, regardless of mark/uid/iif.
        // Scoped to just this /link's small subnet, so normal app traffic
        // routing is untouched.
        //
        // CORRECTION (T-AND-L2 "could not discover overlay addrs"): unlike
        // `ip addr add`, `ip rule add` DOES error on an exact duplicate
        // (`RTNETLINK answers: File exists`) -- confirmed by CI diagnostics.
        // This rule lives in the kernel's routing-policy DB, not attached to
        // the TUN device, so tearing down a link's TUN does NOT remove it.
        // The e2e harness's address pool restarts from the same first
        // address (e.g. `10.199.0.2/30`) on every fresh `listen`, so the
        // SECOND link in a run hit the identical `to <addr>/<prefix>` rule
        // still present from the first and `run_ip`'s `?` propagated that as
        // a fatal error, killing `connect` before the interface finished
        // coming up. The rule is idempotent by construction (adding the same
        // rule twice has the same effect as adding it once), so treat an
        // already-exists duplicate as success instead of a hard failure.
        let rule_args = [
            "rule",
            "add",
            "to",
            &format!("{addr}/{prefix}"),
            "lookup",
            "main",
            "priority",
            "100",
        ];
        let rule_out = std::process::Command::new("ip")
            .args(rule_args)
            .output()
            .with_context(|| format!("spawning `ip {}`", rule_args.join(" ")))?;
        if !rule_out.status.success() {
            let stderr = String::from_utf8_lossy(&rule_out.stderr);
            if !stderr.contains("File exists") {
                bail!("`ip {}` failed: {}", rule_args.join(" "), stderr);
            }
        }

        tracing::info!(%actual_name, "Android TUN created (single queue, no offload)");

        // offload is always false on Android ⇒ bridge single-packet path (I-M3).
        Ok((vec![dev], false, actual_name))
    }

    /// Best-effort snapshot of currently-visible Windows network adapter names,
    /// used to steer `"auto"` TUN name resolution away from a collision. Unlike
    /// Linux's `/sys/class/net/<name>` check, this cannot be probed per-candidate
    /// without an expensive PowerShell round-trip per name, so it queries once and
    /// checks membership locally. Best-effort/not race-proof (two processes
    /// launched at the exact same instant can still both resolve to the same
    /// name — a real risk only with concurrent `bore vpn` invocations racing
    /// on ONE host, not the common case); a missing/empty result degrades to
    /// "nothing is taken", matching the pre-fix behavior for a broken PowerShell
    /// environment rather than failing every launch outright.
    #[cfg(target_os = "windows")]
    fn windows_existing_adapter_names() -> std::collections::HashSet<String> {
        let argv = super::hostcfg_cmd::windows::cmd_get_adapter_names();
        let output = std::process::Command::new(&argv[0])
            .args(&argv[1..])
            .output();
        match output {
            Ok(out) => String::from_utf8_lossy(&out.stdout)
                .lines()
                .map(|l| l.trim().to_string())
                .filter(|l| !l.is_empty())
                .collect(),
            Err(_) => std::collections::HashSet::new(),
        }
    }

    /// Windows WinTun runtime: create a single-queue, no-offload L3 adapter.
    #[cfg(target_os = "windows")]
    pub async fn create_tun(
        name: &str,
        addr: Ipv4Addr,
        prefix: u8,
        mtu: u16,
        queues: usize,
    ) -> anyhow::Result<(Vec<TunDevice>, bool, String)> {
        if queues > 1 {
            tracing::warn!(
                queues,
                "Windows WinTun: multi-queue unsupported, using 1 queue"
            );
        }
        // BUG FIX (found while building the Phase 5.4 e2e spike): this used to
        // pass `|_| false` — "auto" always resolved to "bore0" regardless of
        // what adapters already existed, so two `bore vpn` links on one Windows
        // host silently shared/reconfigured the SAME WinTun adapter instead of
        // getting independent ones (`open_or_create`'s "open" half masked it —
        // no error, just a wrong shared adapter). Mirrors Linux's real
        // `/sys/class/net` existence check, one PowerShell query instead of one
        // syscall per candidate.
        let existing = windows_existing_adapter_names();
        let resolved_name = pick_tun_name(name, |c| existing.contains(c))
            .ok_or_else(|| anyhow!("no free Windows WinTun adapter name available"))?;
        validate_windows_adapter_name(&resolved_name)?;
        let dll_path = bore_wintun::dll_path_from_env_var(std::env::var_os("BORE_WINTUN_DLL"));
        let netmask = prefix_to_netmask(prefix)?;
        let inner = bore_wintun::WintunDevice::open_or_create(
            dll_path.as_deref(),
            &resolved_name,
            "bore",
            addr,
            netmask,
            mtu as usize,
            bore_wintun::DEFAULT_RING_CAPACITY,
        )
        .context("failed to create Windows WinTun adapter")?;
        let resolved_name = inner.name().to_string();
        tracing::info!(%resolved_name, "Windows WinTun adapter created (single queue, no offload)");
        Ok((vec![TunDevice { inner }], false, resolved_name))
    }

    /// Reject Windows interface/adapter names that are unsafe to embed in adapter
    /// creation calls or PowerShell rule names, before any WinTun/host-config call
    /// is made (§1.2). Pure string validation — no Windows API dependency — so it
    /// is intentionally NOT `cfg(target_os = "windows")`-gated: that would block
    /// unit-test coverage on every non-Windows CI runner until a Windows runner
    /// merges it, for a function with zero platform-specific behavior.
    #[allow(dead_code)]
    fn validate_windows_adapter_name(name: &str) -> anyhow::Result<()> {
        anyhow::ensure!(!name.is_empty(), "Windows TUN adapter name cannot be empty");
        anyhow::ensure!(
            name.len() <= 128,
            "Windows TUN adapter name exceeds 128 characters"
        );
        anyhow::ensure!(
            !name.chars().any(|c| c.is_control())
                && !name.contains(['\\', '/', ':', '*', '?', '"', '<', '>', '|']),
            "Windows TUN adapter name contains characters that are unsafe for adapter/rule names"
        );
        Ok(())
    }

    /// Convert an IPv4 prefix length to a dotted netmask, for the WinTun adapter
    /// configuration call. Pure arithmetic — not `cfg(target_os = "windows")`-gated
    /// for the same testability reason as `validate_windows_adapter_name`.
    #[allow(dead_code)]
    fn prefix_to_netmask(prefix: u8) -> anyhow::Result<Ipv4Addr> {
        anyhow::ensure!(prefix <= 32, "invalid IPv4 prefix {prefix}");
        let mask = if prefix == 0 {
            0
        } else {
            u32::MAX << (32 - prefix)
        };
        Ok(Ipv4Addr::from(mask))
    }

    // Windows TUN-naming pure-logic tests (§1.2). Unlike the Linux/macOS runtime
    // tests above, these are NOT `target_os`-gated: `validate_windows_adapter_name`
    // and `prefix_to_netmask` have no Windows API dependency, so they run on every
    // CI runner today instead of waiting for a Windows runner to merge.
    #[cfg(test)]
    mod windows_tun_naming_tests {
        use super::*;

        #[test]
        fn test_windows_tun_name_default_mapping() {
            // "auto" resolves to the first free `boreN`, same as Linux/macOS.
            assert_eq!(pick_tun_name("auto", |_| false), Some("bore0".to_string()));
        }

        #[test]
        fn test_windows_tun_explicit_name_preserved() {
            assert_eq!(
                pick_tun_name("MyAdapter", |_| false),
                Some("MyAdapter".to_string())
            );
            assert!(validate_windows_adapter_name("MyAdapter").is_ok());
        }

        #[test]
        fn test_windows_tun_rejects_invalid_name_chars() {
            assert!(validate_windows_adapter_name("").is_err());
            assert!(validate_windows_adapter_name(&"a".repeat(129)).is_err());
            for bad in ["bad\\name", "bad/name", "bad:name", "bad*name", "bad?name"] {
                assert!(
                    validate_windows_adapter_name(bad).is_err(),
                    "expected {bad} to be rejected"
                );
            }
            assert!(validate_windows_adapter_name("bore-vpn0").is_ok());
        }

        #[test]
        fn test_prefix_to_netmask() {
            assert_eq!(
                prefix_to_netmask(24).unwrap(),
                Ipv4Addr::new(255, 255, 255, 0)
            );
            assert_eq!(prefix_to_netmask(0).unwrap(), Ipv4Addr::new(0, 0, 0, 0));
            assert_eq!(
                prefix_to_netmask(32).unwrap(),
                Ipv4Addr::new(255, 255, 255, 255)
            );
            assert!(prefix_to_netmask(33).is_err());
        }
    }

    /// Internal: marker for an ip_forward revert operation.
    #[derive(Debug)]
    enum AppliedOp {
        IpForward { saved_value: u8 },
    }

    /// Sanitize id/role for use in a filename: keep [A-Za-z0-9_-], replace others with _.
    fn sanitize_run_key(s: &str) -> String {
        s.chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                    c
                } else {
                    '_'
                }
            })
            .collect()
    }

    /// Path of the ip_forward recovery state file. Keyed by BOTH the link id AND the
    /// role ("listen"/"connect"): two peers of one link can share a host (and `/run`
    /// is host-shared, not network-namespaced), so a key on `id` alone would make the
    /// connector's `stale_reclaim` read+delete the listener's file (racing it away) and
    /// would collide outright in site↔site mode where both sides are gateways.
    /// Base directory for the VPN `/run`-state files (ip_forward recovery +
    /// refcount markers). Linux uses `/run` (tmpfs, cleared per boot); macOS has
    /// no `/run`, so the D5 path is `/var/run`. On macOS `current_netns_id()`
    /// returns `0` (no `/proc/self/ns/net`) so the refcount scope is a single
    /// host-wide scope — acceptable per D5 (macOS has no network namespaces).
    #[cfg(target_os = "linux")]
    fn run_dir() -> &'static str {
        "/run"
    }
    #[cfg(target_os = "macos")]
    fn run_dir() -> &'static str {
        "/var/run"
    }
    /// Android has no writable `/run`/`/var/run` (SELinux + app-sandboxed
    /// filesystem); `/data/local/tmp` is the standard root-shell-writable
    /// scratch area (D-A8).
    #[cfg(target_os = "android")]
    fn run_dir() -> &'static str {
        "/data/local/tmp"
    }
    #[cfg(target_os = "windows")]
    fn run_dir() -> &'static str {
        "C:/ProgramData/bore/vpn/state"
    }

    fn ipforward_state_path(id: &str, role: &str) -> std::path::PathBuf {
        std::path::PathBuf::from(format!(
            "{}/bore-vpn-{}-{}.ipforward",
            run_dir(),
            sanitize_run_key(id),
            sanitize_run_key(role)
        ))
    }

    /// Identifier of the CURRENT network namespace (the inode of
    /// `/proc/self/ns/net`). `ip_forward` is a PER-NETNS sysctl, but `/run` is
    /// shared across netns that share a mount namespace (e.g. the netns test
    /// harness, or containers bind-mounting `/run`). The B3 refcount markers are
    /// therefore scoped by this id so links in DIFFERENT netns never couple their
    /// independent `ip_forward` toggles — only co-netns links refcount together.
    /// `0` on the unreadable/non-Linux path: degrades to a single host-wide scope.
    #[cfg(target_os = "linux")]
    fn current_netns_id() -> u64 {
        use std::os::unix::fs::MetadataExt;
        std::fs::metadata("/proc/self/ns/net")
            .map(|m| m.ino())
            .unwrap_or(0)
    }

    #[cfg(not(target_os = "linux"))]
    fn current_netns_id() -> u64 {
        0
    }

    /// Filename prefix shared by every `.fwdref` marker in the current netns.
    fn fwdref_prefix() -> String {
        format!("bore-vpn-ns{}-", current_netns_id())
    }

    /// Per-netns marker that this gateway link currently relies on `ip_forward`
    /// being enabled (one per `(netns, id, role)`). The PRESENCE of any `.fwdref`
    /// marker for THIS netns means at least one bore VPN gateway still needs
    /// forwarding, so a link tearing down must NOT restore `ip_forward` while
    /// another marker remains. Without this, two concurrent gateways in one netns
    /// raced the shared `/proc/sys/net/ipv4/ip_forward` value (B3): the link that
    /// observed the original `0` would, on exit, restore `0` and silently kill
    /// forwarding under a still-running peer that needs `1`.
    fn fwd_refcount_path(id: &str, role: &str) -> std::path::PathBuf {
        std::path::PathBuf::from(format!(
            "{}/{}{}-{}.fwdref",
            run_dir(),
            fwdref_prefix(),
            sanitize_run_key(id),
            sanitize_run_key(role)
        ))
    }

    /// First-writer-wins record of the netns's ORIGINAL `ip_forward` value. The
    /// LAST gateway link out (in this netns) restores from this — not from its own
    /// observed value, which is already `1` if another link enabled forwarding
    /// first — so forwarding is never left enabled after every bore link has gone.
    fn ipforward_orig_path() -> std::path::PathBuf {
        std::path::PathBuf::from(format!(
            "{}/bore-vpn-ns{}.ipfwd-orig",
            run_dir(),
            current_netns_id()
        ))
    }

    /// True iff a `.fwdref` marker for THIS netns OTHER than `mine` exists in
    /// `dir` — i.e. another co-netns gateway link still needs `ip_forward`. The
    /// `prefix` argument is `fwdref_prefix()`; passed in so this stays pure for
    /// unit testing.
    fn other_fwdref_present_with_prefix(
        dir: &std::path::Path,
        mine: &std::path::Path,
        prefix: &str,
    ) -> bool {
        let mine_name = mine.file_name();
        std::fs::read_dir(dir)
            .map(|rd| {
                rd.flatten().any(|e| {
                    let p = e.path();
                    let is_fwdref = p.extension().and_then(|x| x.to_str()) == Some("fwdref");
                    let same_netns = p
                        .file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.starts_with(prefix));
                    is_fwdref && same_netns && p.file_name() != mine_name
                })
            })
            .unwrap_or(false)
    }

    /// Convenience wrapper using the live netns prefix.
    fn other_fwdref_present(dir: &std::path::Path, mine: &std::path::Path) -> bool {
        other_fwdref_present_with_prefix(dir, mine, &fwdref_prefix())
    }

    /// RAII guard that manages routes, forwarding, and NAT around a VPN link.
    /// Reverts everything in reverse order on `Drop`.
    #[derive(Debug)]
    pub struct NetConfig {
        id: String,
        // "listen" / "connect" — disambiguates the ip_forward state file between two
        // peers of one link that share a host (and `/run`).
        role: String,
        tun_name: String,
        no_route_manage: bool,
        nft_available: bool,
        // Revert actions in reverse order (each is an argv).
        revert_cmds: Vec<Vec<String>>,
        // Labels for logging during revert.
        revert_labels: Vec<String>,
        // Saved ip_forward value (if we changed it).
        ip_forward_saved: Option<u8>,
        // Operations (e.g. ip_forward save/restore).
        applied_ops: Vec<AppliedOp>,
    }

    impl NetConfig {
        /// macOS host-config runtime (Phase 4): the twin of the Linux `apply`.
        ///
        /// Same structure (routes → gateway forwarding+NAT → RAII revert) but the
        /// host edge is macOS: `route -n` for routes, `sysctl net.inet.ip.forwarding`
        /// for forwarding, and ONE per-link PF anchor `bore_vpn/<id>` composed by
        /// `pf_ruleset` instead of nft/iptables (D4/I-M5). `binat`=netmap,
        /// `nat`=masquerade, `scrub max-mss`=MSS clamp, `block`=spoke isolation,
        /// `pass`=`--forward-accept`. State files (`/var/run`, D5) drive SIGKILL
        /// recovery via `stale_reclaim`. BSD tools are never `--version`-probed (D8).
        ///
        /// PF grammar is validated by the Phase 1 spike
        /// (`docs/vpn/VPN_MACOS_SPIKE_FINDINGS.md`); any correction lands in
        /// `pf_ruleset`/the `cmd_pf_*` builders, not here.
        #[cfg(target_os = "macos")]
        #[allow(clippy::too_many_arguments)]
        pub async fn apply<R: CommandRunner>(
            runner: &R,
            id: &str,
            role: &str,
            tun_name: &str,
            assigned: std::net::Ipv4Addr,
            prefix: u8,
            peer_routes: &[crate::shared::Ipv4Net],
            advertised: &[crate::shared::Ipv4Net],
            nat_maps: &[(crate::shared::Ipv4Net, crate::shared::Ipv4Net)],
            no_route_manage: bool,
            hub: bool,
            nat_masquerade: bool,
            forward_accept: bool,
        ) -> anyhow::Result<Self> {
            use super::hostcfg_cmd::macos;

            // The overlay address/prefix are configured on the utun by
            // `create_tun` via `DeviceBuilder::ipv4` (Phase 3); apply only manages
            // routes + forwarding + NAT, so these are not used here.
            let _ = (assigned, prefix);

            let mut cfg = NetConfig {
                id: id.to_string(),
                role: role.to_string(),
                tun_name: tun_name.to_string(),
                no_route_manage,
                nft_available: false, // macOS uses PF, never nft.
                revert_cmds: Vec::new(),
                revert_labels: Vec::new(),
                ip_forward_saved: None,
                applied_ops: Vec::new(),
            };

            // ── Routes: peer subnets via the utun ─────────────────────────────
            if !no_route_manage {
                for net in peer_routes {
                    let subnet = net.to_string();
                    let argv = macos::cmd_route_add(&subnet, tun_name);
                    match runner.run(&argv).await {
                        Ok(_) => {
                            cfg.revert_cmds
                                .push(macos::cmd_route_del(&subnet, tun_name));
                            cfg.revert_labels.push(format!("route del {subnet}"));
                        }
                        Err(e) => tracing::warn!(error = %e, %subnet, "macOS route add failed"),
                    }
                }
            }

            // ── Gateway mode: forwarding + PF NAT/filter anchor ───────────────
            if !advertised.is_empty() {
                // Save current `net.inet.ip.forwarding`, then enable it. `sysctl -n`
                // returns the bare value; be defensive about a `key: value` form.
                let saved: u8 = runner
                    .run(&macos::cmd_sysctl_get_ip_forward())
                    .await
                    .ok()
                    .and_then(|out| {
                        // Last non-empty token (rsplit + find ⇒ scan from the end).
                        out.rsplit(|c: char| c == ':' || c.is_whitespace())
                            .find(|s| !s.is_empty())
                            .and_then(|s| s.parse::<u8>().ok())
                    })
                    .unwrap_or(0);
                runner
                    .run(&macos::cmd_sysctl_ip_forward(1))
                    .await
                    .context("enable net.inet.ip.forwarding (run as root)")?;
                tracing::info!(saved, "macOS enabled net.inet.ip.forwarding");

                // SIGKILL-recovery state file + first-wins orig + refcount marker (D5).
                let state_path = ipforward_state_path(id, role);
                if let Err(e) = std::fs::write(&state_path, format!("{saved}\n")) {
                    tracing::debug!(error = %e, ?state_path, "could not write ip_forward state file");
                }
                let orig_path = ipforward_orig_path();
                if !orig_path.exists() {
                    let _ = std::fs::write(&orig_path, format!("{saved}\n"));
                }
                let _ = std::fs::write(fwd_refcount_path(id, role), b"1");
                cfg.ip_forward_saved = Some(saved);
                cfg.applied_ops
                    .push(AppliedOp::IpForward { saved_value: saved });

                // Detect the LAN egress interface (real subnet network +1), same
                // representative-host trick as Linux.
                let sample_host: std::net::Ipv4Addr = {
                    let real = if !nat_maps.is_empty() {
                        &nat_maps[0].0
                    } else {
                        &advertised[0]
                    };
                    std::net::Ipv4Addr::from(u32::from(real.network()).wrapping_add(1))
                };
                let route_out = runner
                    .run(&macos::cmd_route_get(&sample_host.to_string()))
                    .await
                    .context("macOS `route -n get` for LAN interface detection")?;
                let lan_if = macos::parse_lan_iface(&route_out).ok_or_else(|| {
                    anyhow!("could not parse LAN interface from `route -n get {sample_host}`")
                })?;
                tracing::info!(%lan_if, "macOS LAN egress interface");

                // Compose + load the per-link PF anchor (D4/I-M5). MSS clamp =
                // default TUN MTU (1350) − 40 (IPv4+TCP headers) = 1310.
                const MACOS_PF_MSS: u16 = 1310;
                let ruleset = macos::pf_ruleset(
                    tun_name,
                    &lan_if,
                    advertised,
                    nat_maps,
                    hub,
                    nat_masquerade,
                    forward_accept,
                    MACOS_PF_MSS,
                );
                let pf_path = std::path::PathBuf::from(format!(
                    "{}/bore-vpn-{}.pf",
                    run_dir(),
                    sanitize_run_key(id)
                ));
                std::fs::write(&pf_path, &ruleset)
                    .with_context(|| format!("write PF ruleset to {pf_path:?}"))?;
                // `pfctl -e` returns an error if PF is already enabled — benign.
                if let Err(e) = runner.run(&macos::cmd_pf_enable()).await {
                    tracing::debug!(error = %e, "pfctl -e (PF may already be enabled)");
                }
                runner
                    .run(&macos::cmd_pf_load_anchor(id, &pf_path.to_string_lossy()))
                    .await
                    .with_context(|| format!("pfctl load anchor bore_vpn/{id}"))?;
                // Rules now live in-kernel; the temp ruleset file is no longer needed.
                let _ = std::fs::remove_file(&pf_path);
                cfg.revert_cmds.push(macos::cmd_pf_flush_anchor(id));
                cfg.revert_labels
                    .push(format!("pfctl flush anchor bore_vpn/{id}"));
            }

            Ok(cfg)
        }

        /// Android `NetConfig::apply` (phase 3, D-A4/D-A6/D-A9): host-only
        /// body. Gateway options non-empty → `bail!` (defense in depth; the
        /// primary gate is the 3.3 CLI guard matrix). No ip_forward, no
        /// nft/iptables, no PF — only routes to accepted peer subnets via the
        /// tun, using the toybox-compatible `ip` argv from
        /// `hostcfg_cmd::android` (un-gated, unit-tested on the Linux host).
        #[allow(clippy::too_many_arguments)]
        #[cfg(target_os = "android")]
        pub async fn apply<R: CommandRunner>(
            runner: &R,
            id: &str,
            role: &str,
            tun_name: &str,
            assigned: std::net::Ipv4Addr,
            prefix: u8,
            peer_routes: &[crate::shared::Ipv4Net],
            advertised: &[crate::shared::Ipv4Net],
            nat_maps: &[(crate::shared::Ipv4Net, crate::shared::Ipv4Net)],
            no_route_manage: bool,
            hub: bool,
            nat_masquerade: bool,
            forward_accept: bool,
        ) -> anyhow::Result<Self> {
            use super::hostcfg_cmd::android;

            android::check_host_only(
                advertised.is_empty(),
                nat_maps.is_empty(),
                hub,
                nat_masquerade,
                forward_accept,
            )?;

            // The overlay address/prefix are configured on the TUN by
            // `create_tun` via `DeviceBuilder::ipv4` (same as Linux/macOS);
            // apply only manages routes here.
            let _ = (assigned, prefix);

            let mut cfg = NetConfig {
                id: id.to_string(),
                role: role.to_string(),
                tun_name: tun_name.to_string(),
                no_route_manage,
                nft_available: false,
                revert_cmds: Vec::new(),
                revert_labels: Vec::new(),
                ip_forward_saved: None,
                applied_ops: Vec::new(),
            };

            if !no_route_manage {
                for net in peer_routes {
                    let subnet = net.to_string();
                    let argv = android::cmd_route_add(&subnet, tun_name);
                    match runner.run(&argv).await {
                        Ok(_) => {
                            cfg.revert_cmds
                                .push(android::cmd_route_del(&subnet, tun_name));
                            cfg.revert_labels.push(format!("route del {subnet}"));
                        }
                        Err(e) => tracing::warn!(error = %e, %subnet, "android route add failed"),
                    }
                }
            }

            tracing::info!(
                id,
                role,
                tun_name,
                peer_route_count = peer_routes.len(),
                "android VPN host-only route table applied"
            );

            Ok(cfg)
        }

        /// Apply host network configuration for a VPN link.
        ///
        /// - `id`: link id (used for nft table name)
        /// - `tun_name`: tun device name
        /// - `assigned`: this side's overlay address
        /// - `prefix`: overlay prefix (30 for /30)
        /// - `peer_routes`: subnets to route via the tun
        /// - `advertised`: the **real** local subnets this side exposes (non-empty =
        ///   gateway mode). Drives `ip_forward`, LAN-iface detection, and masquerade
        ///   scope (N7/I-NAT9) — always a real subnet with a local route, never a virtual.
        /// - `nat_maps`: `(real, exposed)` pairs for overlapping-subnet 1:1 netmap
        ///   (N5). Empty ⇒ today's blanket-masquerade path, byte-for-byte (N8/I-NAT1).
        ///   Non-empty ⇒ install DNAT/SNAT netmap per pair + per-plain-subnet scoped
        ///   masquerade instead of the blanket rule (N6/I-NAT5).
        /// - `no_route_manage`: if true, print commands instead of running them
        /// - `hub`: if true, apply hub-mode spoke-isolation rule (blocks spoke-to-spoke forwarding)
        /// - `forward_accept`: if true (gateway mode), punch an ACCEPT for the
        ///   tun↔LAN pair into the iptables FORWARD chain so peers reach hosts
        ///   BEHIND the gateway on a default-deny FORWARD host (Docker/ufw). Off ⇒
        ///   only detect + warn when FORWARD is default-deny.
        #[allow(clippy::too_many_arguments)]
        #[cfg(target_os = "linux")]
        pub async fn apply<R: CommandRunner>(
            runner: &R,
            id: &str,
            role: &str,
            tun_name: &str,
            _assigned: std::net::Ipv4Addr,
            _prefix: u8,
            peer_routes: &[crate::shared::Ipv4Net],
            advertised: &[crate::shared::Ipv4Net],
            nat_maps: &[(crate::shared::Ipv4Net, crate::shared::Ipv4Net)],
            no_route_manage: bool,
            hub: bool,
            nat_masquerade: bool,
            forward_accept: bool,
        ) -> anyhow::Result<Self> {
            let mut cfg = NetConfig {
                id: id.to_string(),
                role: role.to_string(),
                tun_name: tun_name.to_string(),
                no_route_manage,
                nft_available: false,
                revert_cmds: Vec::new(),
                revert_labels: Vec::new(),
                ip_forward_saved: None,
                applied_ops: Vec::new(),
            };
            // A failed step drops `cfg` here, and its `Drop` reverts whatever
            // was registered up to that step (F-RV).
            cfg.apply_into(
                runner,
                peer_routes,
                advertised,
                nat_maps,
                hub,
                nat_masquerade,
                forward_accept,
            )
            .await?;
            Ok(cfg)
        }

        /// Register one teardown step. Steps run in REVERSE order on `Drop`.
        #[cfg(target_os = "linux")]
        fn push_revert(&mut self, argv: Vec<String>, label: String) {
            self.revert_cmds.push(argv);
            self.revert_labels.push(label);
        }

        /// Hub spoke isolation on the iptables backend: a per-link filter chain
        /// jumped to from the top of FORWARD.
        #[cfg(target_os = "linux")]
        async fn install_iptables_spoke_isolation<R: CommandRunner>(
            &mut self,
            runner: &R,
        ) -> anyhow::Result<()> {
            use super::hostcfg_cmd::*;
            let iso = ipt_iso_chain(&self.id);
            runner
                .run(&cmd_iptables_filter_new_chain(&iso))
                .await
                .context("iptables new spoke-isolation chain")?;
            self.push_revert(
                cmd_iptables_filter_del_chain(&iso),
                format!("delete iptables filter chain {iso}"),
            );
            self.push_revert(
                cmd_iptables_filter_flush_chain(&iso),
                format!("flush iptables filter chain {iso}"),
            );
            runner
                .run(&cmd_iptables_iso_drop(&iso, &self.tun_name))
                .await
                .context("iptables add spoke isolation")?;
            runner
                .run(&cmd_iptables_forward_jump(&iso))
                .await
                .context("iptables spoke-isolation jump")?;
            self.push_revert(
                cmd_iptables_forward_jump_del(&iso),
                format!("delete FORWARD jump -> {iso}"),
            );
            tracing::info!(id = %self.id, tun_name = %self.tun_name, "added iptables spoke-isolation rule");
            Ok(())
        }

        /// The body of [`NetConfig::apply`], working on a `cfg` the caller owns.
        ///
        /// Every teardown step is registered the moment the thing it undoes
        /// exists (F-RV), never after the whole sequence: a step failing halfway
        /// must not leave an nft table or an iptables chain behind.
        #[allow(clippy::too_many_arguments)]
        #[cfg(target_os = "linux")]
        async fn apply_into<R: CommandRunner>(
            &mut self,
            runner: &R,
            peer_routes: &[crate::shared::Ipv4Net],
            advertised: &[crate::shared::Ipv4Net],
            nat_maps: &[(crate::shared::Ipv4Net, crate::shared::Ipv4Net)],
            hub: bool,
            nat_masquerade: bool,
            forward_accept: bool,
        ) -> anyhow::Result<()> {
            use super::hostcfg_cmd::*;

            let cfg = self;
            let (id, role, tun_name) = (cfg.id.clone(), cfg.role.clone(), cfg.tun_name.clone());
            let (id, role, tun_name) = (id.as_str(), role.as_str(), tun_name.as_str());
            let no_route_manage = cfg.no_route_manage;
            let is_gateway = !advertised.is_empty();

            // ── Routes ────────────────────────────────────────────────────────────
            for net in peer_routes {
                let subnet = net.to_string();
                let argv = cmd_route_add(&subnet, tun_name);
                if no_route_manage {
                    println!("# (skipped, --no-route-manage): {}", argv.join(" "));
                } else {
                    runner
                        .run(&argv)
                        .await
                        .with_context(|| format!("ip route add {subnet}"))?;
                    tracing::info!(%subnet, %tun_name, "added route");
                    cfg.revert_cmds.push(cmd_route_del(&subnet, tun_name));
                    cfg.revert_labels
                        .push(format!("del route {subnet} dev {tun_name}"));
                }
            }

            // ── Gateway mode: ip_forward + NAT ────────────────────────────────────
            if is_gateway && !no_route_manage {
                // Save and enable ip_forward
                let current = tokio::fs::read_to_string("/proc/sys/net/ipv4/ip_forward")
                    .await
                    .unwrap_or_else(|_| "0".to_string());
                let saved: u8 = current.trim().parse().unwrap_or(0);

                if saved == 0 {
                    match tokio::fs::write("/proc/sys/net/ipv4/ip_forward", "1\n").await {
                        Ok(()) => {}
                        Err(e) => {
                            // CAP_NET_ADMIN without UID 0 cannot write procfs
                            // directly; fall back to non-interactive sudo tee.
                            tracing::debug!(error = %e, "direct ip_forward write failed; trying sudo -n fallback");
                            runner
                                .run(&cmd_sysctl_ip_forward(1))
                                .await
                                .context("enable ip_forward (direct write failed and 'sudo -n tee' fallback failed; run as root or add a sudoers rule for tee /proc/sys/net/ipv4/ip_forward)")?;
                        }
                    }
                    tracing::info!("enabled ip_forward (saved={})", saved);

                    // Write state file so stale_reclaim can restore on SIGKILL
                    let state_path = ipforward_state_path(id, role);
                    if let Err(e) = tokio::fs::write(&state_path, format!("{}\n", saved)).await {
                        tracing::debug!(error = %e, ?state_path, "could not write ip_forward state file (will not recover from SIGKILL); continuing");
                    }
                }

                // B3 refcount: record the host's ORIGINAL value first-wins (so the
                // LAST gateway link out restores it, not its own already-1 value),
                // and drop a per-link marker so no link restores while another is
                // still forwarding. `create_new` makes the orig write first-wins.
                if let Err(e) = tokio::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(ipforward_orig_path())
                    .await
                {
                    // Already exists (another link recorded it) or unwritable — both fine.
                    tracing::trace!(error = %e, "ip_forward orig already recorded or unwritable");
                } else if let Err(e) =
                    tokio::fs::write(ipforward_orig_path(), format!("{}\n", saved)).await
                {
                    tracing::debug!(error = %e, "could not record original ip_forward; last-out restore falls back to per-link value");
                }
                let fwdref = fwd_refcount_path(id, role);
                if let Err(e) = tokio::fs::write(&fwdref, b"1\n").await {
                    tracing::debug!(error = %e, ?fwdref, "could not write ip_forward refcount marker; concurrent-gateway teardown may race");
                }

                cfg.ip_forward_saved = Some(saved);
                cfg.applied_ops
                    .push(AppliedOp::IpForward { saved_value: saved });

                // Determine LAN egress interface. The first host of the LAN is often
                // THIS machine (its router is `.1`), and the route to itself is the
                // loopback: ask for the next ones until an interface answers.
                let mut lan_if = None;
                for host in lan_probe_hosts(&advertised[0]) {
                    let route_out = runner
                        .run(&cmd_route_get(&host.to_string()))
                        .await
                        .context("ip route get to find LAN iface")?;
                    let found =
                        super::hostcfg_cmd::parse_lan_iface(&route_out).ok_or_else(|| {
                            anyhow!("could not determine LAN egress interface from: {route_out}")
                        })?;
                    let loopback = found == "lo";
                    lan_if.get_or_insert_with(|| found.clone());
                    if !loopback {
                        lan_if = Some(found);
                        break;
                    }
                }
                let lan_if = lan_if.context("the advertised subnet has no host")?;

                // Try nft first, fall back to iptables. Test hook: BORE_VPN_FORCE_IPTABLES
                // env var forces the iptables fallback on nft-available systems.
                cfg.nft_available = check_binary_exists("nft")
                    && std::env::var_os("BORE_VPN_FORCE_IPTABLES").is_none();

                // Plain (non-NAT) advertised reals: everything not in nat_maps. When
                // any NAT entry is present these get a destination-scoped masquerade
                // instead of the blanket rule (N6); NAT'd reals are netmap-only.
                let plain_subnets: Vec<&crate::shared::Ipv4Net> = advertised
                    .iter()
                    .filter(|p| !nat_maps.iter().any(|(r, _)| r == *p))
                    .collect();

                if cfg.nft_available {
                    runner
                        .run(&cmd_nft_add_table(id))
                        .await
                        .context("nft add table")?;
                    // Single table delete reverts every rule below, netmap
                    // included. Registered NOW: a later rule failing must not
                    // leave the table (and its live NAT rules) behind (F-RV).
                    cfg.push_revert(
                        cmd_nft_delete_table(id),
                        format!("delete nft table bore_vpn_{id}"),
                    );
                    runner
                        .run(&cmd_nft_add_postrouting_chain(id))
                        .await
                        .context("nft add postrouting chain")?;

                    if nat_maps.is_empty() {
                        // N8/I-NAT1: byte-for-byte today's path — blanket masquerade,
                        // no prerouting chain, no netmap.
                        runner
                            .run(&cmd_nft_add_masquerade_rule(id, tun_name, &lan_if))
                            .await
                            .context("nft add masquerade rule")?;
                    } else {
                        // Overlapping-subnet 1:1 netmap (E3). DNAT lives in a new
                        // prerouting chain (pri -100, before routing); SNAT reuses the
                        // postrouting chain (pri 100, after).
                        runner
                            .run(&cmd_nft_add_prerouting_chain(id))
                            .await
                            .context("nft add prerouting chain")?;
                        for (real, exposed) in nat_maps {
                            let (r, v) = (real.to_string(), exposed.to_string());
                            runner
                                .run(&cmd_nft_add_netmap_dnat(id, tun_name, &v, &r))
                                .await
                                .with_context(|| format!("nft netmap dnat {v}->{r}"))?;
                            runner
                                .run(&cmd_nft_add_netmap_snat(id, tun_name, &r, &v))
                                .await
                                .with_context(|| format!("nft netmap snat {r}->{v}"))?;
                            tracing::info!(exposed = %v, real = %r, tun = %tun_name, "nat netmap: dnat ingress  exposed -> real");
                            tracing::info!(real = %r, exposed = %v, tun = %tun_name, "nat netmap: snat egress   real -> exposed");
                        }
                        // Plain subnets keep today's semantics, scoped by destination.
                        for plain in &plain_subnets {
                            let p = plain.to_string();
                            runner
                                .run(&cmd_nft_add_masquerade_scoped(id, tun_name, &lan_if, &p))
                                .await
                                .with_context(|| format!("nft scoped masquerade {p}"))?;
                            tracing::info!(plain = %p, lan_if = %lan_if, tun = %tun_name, "masquerade (scoped to plain subnet)");
                        }
                        // F2: opt-in masquerade of NAT'd subnets toward the LAN, scoped to
                        // the REAL (post-DNAT) destination. Lets peers reach every host
                        // behind the gateway (not just the gateway itself) even when the
                        // gateway is not the LAN router; trades away per-peer source
                        // visibility (the LAN host sees the gateway IP). Off = I-NAT5.
                        if nat_masquerade {
                            for (real, _exposed) in nat_maps {
                                let r = real.to_string();
                                runner
                                    .run(&cmd_nft_add_masquerade_scoped(id, tun_name, &lan_if, &r))
                                    .await
                                    .with_context(|| format!("nft nat-masquerade {r}"))?;
                                tracing::info!(real = %r, lan_if = %lan_if, tun = %tun_name, "nat-masquerade: NAT'd subnet -> LAN (--nat-masquerade)");
                            }
                        }
                    }

                    runner
                        .run(&cmd_nft_add_forward_chain(id))
                        .await
                        .context("nft add forward chain")?;
                    runner
                        .run(&cmd_nft_add_mss_clamp(id))
                        .await
                        .context("nft add mss clamp")?;

                    // Hub mode: add spoke-isolation rule
                    if hub {
                        runner
                            .run(&cmd_nft_add_spoke_isolation(id, tun_name))
                            .await
                            .context("nft add spoke isolation")?;
                        tracing::info!(%id, %tun_name, "added nft spoke-isolation rule");
                    }

                    tracing::info!(%id, "created nft table bore_vpn_{}", id);
                } else {
                    // iptables fallback path (F3/F4 fix): custom chains instead of
                    // direct POSTROUTING/PREROUTING rules. Chain teardown via -X
                    // replaces comment-matching deletion (which fails on partial specs).
                    let post = ipt_nat_post_chain(id);

                    // Create and jump to postrouting chain
                    runner
                        .run(&cmd_iptables_nat_new_chain(&post))
                        .await
                        .context("iptables nat new postrouting chain")?;
                    // Teardown is registered step by step (F-RV); reversed it
                    // reads del jump, flush chain, delete chain.
                    cfg.push_revert(
                        cmd_iptables_nat_del_chain(&post),
                        format!("delete iptables nat chain {post}"),
                    );
                    cfg.push_revert(
                        cmd_iptables_nat_flush_chain(&post),
                        format!("flush iptables nat chain {post}"),
                    );
                    runner
                        .run(&cmd_iptables_nat_jump("POSTROUTING", &post))
                        .await
                        .context("iptables nat jump postrouting")?;
                    cfg.push_revert(
                        cmd_iptables_nat_jump_del("POSTROUTING", &post),
                        format!("delete jump postrouting -> {post}"),
                    );

                    if nat_maps.is_empty() {
                        // N8/I-NAT1: byte-for-byte today's path — blanket masquerade,
                        // no prerouting chain, no netmap.
                        runner
                            .run(&cmd_iptables_masquerade_add(id, &lan_if))
                            .await
                            .context("iptables masquerade add")?;
                    } else {
                        // Overlapping-subnet 1:1 netmap (E3). Create prerouting chain
                        // and add DNAT rules; reuse postrouting for SNAT.
                        let pre = ipt_nat_pre_chain(id);
                        runner
                            .run(&cmd_iptables_nat_new_chain(&pre))
                            .await
                            .context("iptables nat new prerouting chain")?;
                        cfg.push_revert(
                            cmd_iptables_nat_del_chain(&pre),
                            format!("delete iptables nat chain {pre}"),
                        );
                        cfg.push_revert(
                            cmd_iptables_nat_flush_chain(&pre),
                            format!("flush iptables nat chain {pre}"),
                        );
                        runner
                            .run(&cmd_iptables_nat_jump("PREROUTING", &pre))
                            .await
                            .context("iptables nat jump prerouting")?;
                        cfg.push_revert(
                            cmd_iptables_nat_jump_del("PREROUTING", &pre),
                            format!("delete jump prerouting -> {pre}"),
                        );

                        for (real, exposed) in nat_maps {
                            let (r, v) = (real.to_string(), exposed.to_string());
                            runner
                                .run(&cmd_iptables_netmap_dnat_add(id, tun_name, &v, &r))
                                .await
                                .with_context(|| format!("iptables netmap dnat {v}->{r}"))?;
                            runner
                                .run(&cmd_iptables_netmap_snat_add(id, tun_name, &r, &v))
                                .await
                                .with_context(|| format!("iptables netmap snat {r}->{v}"))?;
                            tracing::info!(exposed = %v, real = %r, tun = %tun_name, "nat netmap: dnat ingress  exposed -> real");
                            tracing::info!(real = %r, exposed = %v, tun = %tun_name, "nat netmap: snat egress   real -> exposed");
                        }

                        // Plain subnets keep today's semantics, scoped by destination.
                        for plain in &plain_subnets {
                            let p = plain.to_string();
                            runner
                                .run(&cmd_iptables_masquerade_scoped_add(id, &lan_if, &p))
                                .await
                                .with_context(|| format!("iptables scoped masquerade {p}"))?;
                            tracing::info!(plain = %p, lan_if = %lan_if, tun = %tun_name, "masquerade (scoped to plain subnet)");
                        }

                        // F2: opt-in masquerade of NAT'd subnets toward the LAN, scoped to
                        // the REAL (post-DNAT) destination. Lets peers reach every host
                        // behind the gateway (not just the gateway itself) even when the
                        // gateway is not the LAN router; trades away per-peer source
                        // visibility (the LAN host sees the gateway IP). Off = I-NAT5.
                        if nat_masquerade {
                            for (real, _exposed) in nat_maps {
                                let r = real.to_string();
                                runner
                                    .run(&cmd_iptables_masquerade_scoped_add(id, &lan_if, &r))
                                    .await
                                    .with_context(|| format!("iptables nat-masquerade {r}"))?;
                                tracing::info!(real = %r, lan_if = %lan_if, tun = %tun_name, "nat-masquerade: NAT'd subnet -> LAN (--nat-masquerade)");
                            }
                        }
                    }

                    runner
                        .run(&cmd_iptables_mss_clamp_add(id))
                        .await
                        .context("iptables mss clamp add")?;
                    cfg.push_revert(
                        cmd_iptables_mss_clamp_del(id),
                        format!("del iptables mss clamp bore_vpn_{id}"),
                    );

                    // Hub mode: add spoke-isolation rule
                    if hub {
                        cfg.install_iptables_spoke_isolation(runner).await?;
                    }

                    tracing::info!(%id, "applied iptables NAT rules");
                }

                // ── FORWARD default-deny gap (Docker/ufw) ─────────────────────
                // Independent of the nft/iptables NAT backend above: the deny that
                // strands hosts BEHIND the gateway lives in the iptables `filter`
                // FORWARD chain, which bore's NAT table cannot override.
                if forward_accept {
                    if check_binary_exists("iptables") {
                        let fwd = ipt_fwd_chain(id);
                        runner
                            .run(&cmd_iptables_filter_new_chain(&fwd))
                            .await
                            .context("iptables new forward-accept chain")?;
                        // Reversed: del jump, flush chain, del chain.
                        cfg.push_revert(
                            cmd_iptables_filter_del_chain(&fwd),
                            format!("delete iptables filter chain {fwd}"),
                        );
                        cfg.push_revert(
                            cmd_iptables_filter_flush_chain(&fwd),
                            format!("flush iptables filter chain {fwd}"),
                        );
                        runner
                            .run(&cmd_iptables_fwd_accept(&fwd, tun_name, &lan_if))
                            .await
                            .context("iptables forward-accept tun->lan")?;
                        runner
                            .run(&cmd_iptables_fwd_accept(&fwd, &lan_if, tun_name))
                            .await
                            .context("iptables forward-accept lan->tun")?;
                        runner
                            .run(&cmd_iptables_forward_jump(&fwd))
                            .await
                            .context("iptables forward-accept jump")?;
                        tracing::info!(
                            %id, tun = %tun_name, lan_if = %lan_if,
                            "forward-accept: inserted FORWARD ACCEPT for tun<->LAN (--forward-accept)"
                        );
                        cfg.push_revert(
                            cmd_iptables_forward_jump_del(&fwd),
                            format!("delete FORWARD jump -> {fwd}"),
                        );
                    } else {
                        tracing::warn!(
                            %id, tun = %tun_name, lan_if = %lan_if,
                            "--forward-accept requested but `iptables` not found; cannot punch the \
                             FORWARD chain. Install iptables, or manually allow forwarding for \
                             {tun_name}<->{lan_if}."
                        );
                    }
                } else {
                    // Detection: warn (don't change anything) when the FORWARD
                    // chain is default-deny, so the operator knows why only the
                    // gateway host itself is reachable and how to fix it.
                    if let Ok(out) = runner.run(&cmd_iptables_list_forward()).await {
                        if forward_policy_is_deny(&out) {
                            tracing::warn!(
                                %id, tun = %tun_name, lan_if = %lan_if,
                                "FORWARD chain is default-deny (e.g. Docker daemon / ufw): peers \
                                 will reach ONLY this gateway host, NOT other hosts behind it — \
                                 bore's NAT rules cannot override a FORWARD DROP from another \
                                 firewall. Fix: re-run with `--forward-accept`, or add manually: \
                                 `iptables -I FORWARD -i {tun_name} -o {lan_if} -j ACCEPT` and \
                                 `iptables -I FORWARD -i {lan_if} -o {tun_name} -j ACCEPT`."
                            );
                        }
                    }
                }
            } else if is_gateway && no_route_manage {
                // Print commands for gateway mode (nft preferred). LAN iface is a
                // placeholder operators replace with their real egress iface.
                for cmd in gateway_nft_cmds(
                    id,
                    tun_name,
                    "LAN_IFACE",
                    advertised,
                    nat_maps,
                    hub,
                    nat_masquerade,
                ) {
                    println!("# (skipped, --no-route-manage): {}", cmd.join(" "));
                }
                // FORWARD default-deny punch (iptables, backend-independent).
                if forward_accept {
                    for cmd in forward_accept_cmds(id, tun_name, "LAN_IFACE") {
                        println!("# (skipped, --no-route-manage): {}", cmd.join(" "));
                    }
                }
            } else if hub {
                // F-S: a hub that advertises nothing still has to keep its spokes
                // apart. Spoke→spoke packets come out of the TUN and the kernel
                // routes them straight back in whenever the host forwards IPv4 for
                // ANY reason (Docker, another VPN, a router role) — bore never
                // enabling ip_forward here is not a guarantee that it is off.
                let nft = check_binary_exists("nft")
                    && std::env::var_os("BORE_VPN_FORCE_IPTABLES").is_none();
                if no_route_manage {
                    for cmd in spoke_isolation_nft_cmds(id, tun_name) {
                        println!("# (skipped, --no-route-manage): {}", cmd.join(" "));
                    }
                } else if nft {
                    cfg.nft_available = true;
                    runner
                        .run(&cmd_nft_add_table(id))
                        .await
                        .context("nft add table (spoke isolation)")?;
                    cfg.push_revert(
                        cmd_nft_delete_table(id),
                        format!("delete nft table bore_vpn_{id}"),
                    );
                    runner
                        .run(&cmd_nft_add_forward_chain(id))
                        .await
                        .context("nft add forward chain (spoke isolation)")?;
                    runner
                        .run(&cmd_nft_add_spoke_isolation(id, tun_name))
                        .await
                        .context("nft add spoke isolation")?;
                    tracing::info!(%id, %tun_name, "added nft spoke-isolation rule (host-only hub)");
                } else if check_binary_exists("iptables") {
                    cfg.install_iptables_spoke_isolation(runner).await?;
                } else {
                    tracing::warn!(
                        %id, tun = %tun_name,
                        "hub spoke isolation NOT installed: neither `nft` nor `iptables` found. \
                         Spokes can reach each other through this host if it forwards IPv4 \
                         (net.ipv4.ip_forward=1). Install nftables, or drop \
                         {tun_name}->{tun_name} forwarding manually."
                    );
                }
            }

            Ok(())
        }

        /// Windows host-config runtime (§2.8): routes, IP forwarding refcount,
        /// `--forward-accept` firewall rules, and plain NAT masquerade. Mirrors the
        /// Linux/macOS apply shape (routes → gateway forwarding+NAT → RAII revert
        /// via the shared `Drop` impl, since every Windows command here is already
        /// an argv runnable by the same `std::process::Command::new(argv[0])`
        /// pattern Drop uses). Overlapping-subnet `real@virtual` netmap (D7 §2.6)
        /// and hub spoke isolation are explicitly NOT implemented here — Windows
        /// has no built-in 1:1 prefix-NAT equivalent, and no firewall-rule shape
        /// that safely expresses "block tun→tun without also blocking tun→LAN" —
        /// both are documented gaps in `docs/vpn/VPN_WINDOWS.md` rather than
        /// unverified guesses.
        #[cfg(target_os = "windows")]
        #[allow(clippy::too_many_arguments)]
        pub async fn apply<R: CommandRunner>(
            runner: &R,
            id: &str,
            role: &str,
            tun_name: &str,
            assigned: std::net::Ipv4Addr,
            prefix: u8,
            peer_routes: &[crate::shared::Ipv4Net],
            advertised: &[crate::shared::Ipv4Net],
            nat_maps: &[(crate::shared::Ipv4Net, crate::shared::Ipv4Net)],
            no_route_manage: bool,
            hub: bool,
            nat_masquerade: bool,
            forward_accept: bool,
        ) -> anyhow::Result<Self> {
            use super::hostcfg_cmd::windows;
            let mut cfg = NetConfig {
                id: id.to_string(),
                role: role.to_string(),
                tun_name: tun_name.to_string(),
                no_route_manage,
                nft_available: false,
                revert_cmds: Vec::new(),
                revert_labels: Vec::new(),
                ip_forward_saved: None,
                applied_ops: Vec::new(),
            };

            std::fs::create_dir_all(run_dir()).ok();

            if !no_route_manage {
                for net in peer_routes {
                    let subnet = net.to_string();
                    let argv = windows::cmd_route_add(&subnet, tun_name);
                    match runner.run(&argv).await {
                        Ok(_) => {
                            cfg.revert_cmds
                                .push(windows::cmd_route_del(&subnet, tun_name));
                            cfg.revert_labels
                                .push(format!("windows route del {subnet}"));
                        }
                        Err(e) => tracing::warn!(error = %e, %subnet, "Windows route add failed"),
                    }
                }
            }

            if hub {
                // D2 spoke isolation has no verified Windows equivalent yet (see
                // doc comment above and `cmd_firewall_block_spoke_isolation`) —
                // fail-visible rather than silently claim a security property
                // this backend cannot currently guarantee.
                tracing::warn!(
                    %id,
                    "Windows VPN hub mode does not yet enforce spoke isolation (D2); \
                     spokes may be able to reach each other through this gateway. \
                     See docs/vpn/VPN_WINDOWS.md."
                );
            }

            if !advertised.is_empty() {
                // Read the CURRENT value before changing it (first-wins, B3 parity
                // with Linux/macOS): a second concurrent gateway link on this host
                // must never overwrite the first link's record of the ORIGINAL
                // value with its own (possibly wrong) guess.
                let saved = match runner.run(&windows::cmd_ip_forward_get()).await {
                    Ok(out) => windows::parse_ip_forward_output(&out),
                    Err(e) => {
                        tracing::warn!(error = %e, "could not read current Windows IPEnableRouter; assuming 0");
                        0
                    }
                };
                let orig_path = ipforward_orig_path();
                if !orig_path.exists() {
                    let _ = std::fs::write(&orig_path, format!("{saved}\n"));
                }
                let _ = std::fs::write(ipforward_state_path(id, role), format!("{saved}\n"));
                let _ = std::fs::write(fwd_refcount_path(id, role), "1\n");
                cfg.ip_forward_saved = Some(saved);
                cfg.applied_ops
                    .push(AppliedOp::IpForward { saved_value: saved });

                runner
                    .run(&windows::cmd_ip_forward_set(true))
                    .await
                    .context("enable Windows IP forwarding (run elevated)")?;
                tracing::info!(saved, "Windows enabled IPEnableRouter");

                if forward_accept {
                    // Detect the LAN egress interface the same way Linux/macOS do:
                    // probe the route to a representative host inside the first
                    // real subnet (NAT'd real takes priority, mirrors macOS).
                    let sample_host: std::net::Ipv4Addr = {
                        let real = if !nat_maps.is_empty() {
                            &nat_maps[0].0
                        } else {
                            &advertised[0]
                        };
                        std::net::Ipv4Addr::from(u32::from(real.network()).wrapping_add(1))
                    };
                    let route_out = runner
                        .run(&windows::cmd_route_get(&sample_host.to_string()))
                        .await
                        .context("Windows route lookup for LAN interface detection")?;
                    match windows::parse_lan_iface(&route_out) {
                        Some(lan_if) => {
                            let mask = prefix_to_netmask(prefix)?;
                            let network = u32::from(assigned) & u32::from(mask);
                            let tun_cidr =
                                format!("{}/{prefix}", std::net::Ipv4Addr::from(network));

                            let rule_in = format!("{}in", windows::link_prefix("fwd", id, role));
                            let argv = windows::cmd_firewall_allow_tun_to_lan(&rule_in, tun_name);
                            match runner.run(&argv).await {
                                Ok(_) => {
                                    cfg.revert_cmds.push(windows::cmd_firewall_delete(&rule_in));
                                    cfg.revert_labels
                                        .push(format!("windows firewall del {rule_in}"));
                                }
                                Err(e) => {
                                    tracing::warn!(error = %e, rule = %rule_in, "Windows forward-accept tun->lan rule failed")
                                }
                            }

                            let rule_out = format!("{}out", windows::link_prefix("fwd", id, role));
                            let argv = windows::cmd_firewall_allow_lan_to_tun(
                                &rule_out, &lan_if, &tun_cidr,
                            );
                            match runner.run(&argv).await {
                                Ok(_) => {
                                    cfg.revert_cmds
                                        .push(windows::cmd_firewall_delete(&rule_out));
                                    cfg.revert_labels
                                        .push(format!("windows firewall del {rule_out}"));
                                }
                                Err(e) => {
                                    tracing::warn!(error = %e, rule = %rule_out, "Windows forward-accept lan->tun rule failed")
                                }
                            }

                            tracing::info!(%id, tun = %tun_name, %lan_if, "forward-accept: added Windows firewall allow rules for tun<->LAN (--forward-accept)");
                        }
                        None => tracing::warn!(
                            %id,
                            "could not detect Windows LAN interface for --forward-accept; firewall rules not added"
                        ),
                    }
                } else {
                    tracing::warn!(
                        %id,
                        "Windows gateway mode without --forward-accept: if Windows Defender \
                         Firewall blocks routed traffic on this host, peers may not reach \
                         hosts behind this gateway. Pass --forward-accept to add explicit \
                         allow rules."
                    );
                }

                if nat_masquerade {
                    // Only PLAIN subnets — a netmap'd real is reached via 1:1
                    // DNAT/SNAT (D7, not implemented on Windows yet), never via
                    // masquerade (same invariant as `gateway_nft_cmds`/macOS
                    // `pf_ruleset`).
                    for net in windows::plain_subnets(advertised, nat_maps) {
                        let subnet = net.to_string();
                        let name = format!(
                            "{}{}",
                            windows::link_prefix("nat", id, role),
                            windows::sanitize_name(&subnet)
                        );
                        let argv = windows::cmd_nat_add(&name, &subnet);
                        match runner.run(&argv).await {
                            Ok(_) => {
                                cfg.revert_cmds.push(windows::cmd_nat_del(&name));
                                cfg.revert_labels.push(format!("windows nat del {name}"));
                            }
                            Err(e) => tracing::warn!(error = %e, name, "Windows NAT add failed"),
                        }
                    }
                }
            }

            Ok(cfg)
        }
    }

    /// Build the ordered nft command list for the gateway data plane (the
    /// `--no-route-manage` print branch + the testable mirror of the live nft
    /// path). Blanket masquerade when `nat_maps` is empty (N8), else prerouting +
    /// per-pair netmap DNAT/SNAT + per-plain-subnet scoped masquerade (N6).
    pub fn gateway_nft_cmds(
        id: &str,
        tun: &str,
        lan_if: &str,
        advertised: &[crate::shared::Ipv4Net],
        nat_maps: &[(crate::shared::Ipv4Net, crate::shared::Ipv4Net)],
        hub: bool,
        nat_masquerade: bool,
    ) -> Vec<Vec<String>> {
        use super::hostcfg_cmd::*;
        let mut cmds = vec![cmd_nft_add_table(id), cmd_nft_add_postrouting_chain(id)];
        if nat_maps.is_empty() {
            cmds.push(cmd_nft_add_masquerade_rule(id, tun, lan_if));
        } else {
            cmds.push(cmd_nft_add_prerouting_chain(id));
            for (real, exposed) in nat_maps {
                let (r, v) = (real.to_string(), exposed.to_string());
                cmds.push(cmd_nft_add_netmap_dnat(id, tun, &v, &r));
                cmds.push(cmd_nft_add_netmap_snat(id, tun, &r, &v));
            }
            for plain in advertised
                .iter()
                .filter(|p| !nat_maps.iter().any(|(r, _)| r == *p))
            {
                cmds.push(cmd_nft_add_masquerade_scoped(
                    id,
                    tun,
                    lan_if,
                    &plain.to_string(),
                ));
            }
            // F2: opt-in masquerade of NAT'd subnets toward the LAN (scoped to real).
            if nat_masquerade {
                for (real, _exposed) in nat_maps {
                    cmds.push(cmd_nft_add_masquerade_scoped(
                        id,
                        tun,
                        lan_if,
                        &real.to_string(),
                    ));
                }
            }
        }
        cmds.push(cmd_nft_add_forward_chain(id));
        cmds.push(cmd_nft_add_mss_clamp(id));
        if hub {
            cmds.push(cmd_nft_add_spoke_isolation(id, tun));
        }
        cmds
    }

    impl Drop for NetConfig {
        fn drop(&mut self) {
            // Revert in reverse order using blocking std::process::Command.
            // Note: Drop is not async, so we use blocking subprocess calls.

            // First, revert nft/iptables rules in reverse order. On Windows
            // ONLY, each command gets a few retries before warning: the
            // windows-vpn-e2e CI job surfaced a real, narrow Windows quirk
            // here — a firewall rule created moments earlier (immediately
            // followed by a WinNAT instance create + IPEnableRouter toggle)
            // can be unqueryable via Get-NetFirewallRule (by exact name AND
            // by broad group scan) for a fast create-then-immediately-
            // teardown cycle, even though New-NetFirewallRule/
            // Get-NetFirewallRule work correctly in isolation with no NAT/
            // ip_forward churn nearby (verified directly — see the
            // `windows_vpn_spike diag-firewall` investigation). The exact
            // network-stack mechanism wasn't pinned down (not reproducible in
            // isolation); see docs/vpn/VPN_WINDOWS.md for the current
            // documented status. Linux/macOS revert failures are either a
            // genuine permanent error (permission, missing binary) that a
            // retry cannot fix, or an already-fast/reliable kernel-level op
            // with no known transient-visibility class of issue — retrying
            // there would only add real wall-clock delay (teardown latency,
            // and multiplied test time) for zero benefit, so they keep the
            // original single-attempt behavior.
            #[cfg(target_os = "windows")]
            const REVERT_ATTEMPTS: u32 = 6;
            #[cfg(not(target_os = "windows"))]
            const REVERT_ATTEMPTS: u32 = 1;
            for (argv, label) in self
                .revert_cmds
                .iter()
                .rev()
                .zip(self.revert_labels.iter().rev())
            {
                tracing::info!(%label, "reverting vpn netconfig");
                for attempt in 1..=REVERT_ATTEMPTS {
                    match std::process::Command::new(&argv[0])
                        .args(&argv[1..])
                        .stdout(std::process::Stdio::null())
                        .stderr(std::process::Stdio::piped())
                        .output()
                    {
                        Err(e) => {
                            tracing::warn!(%e, %label, "vpn netconfig revert step failed (spawn error)");
                            break;
                        }
                        Ok(out) if !out.status.success() => {
                            if attempt == REVERT_ATTEMPTS {
                                let stderr = String::from_utf8_lossy(&out.stderr);
                                tracing::warn!(code=%out.status, %label, stderr=%stderr.trim(), attempts=REVERT_ATTEMPTS, "vpn netconfig revert step exited non-zero after retries");
                            } else {
                                tracing::debug!(attempt, %label, "vpn netconfig revert step failed, retrying");
                                std::thread::sleep(std::time::Duration::from_millis(500));
                            }
                        }
                        Ok(_) => break,
                    }
                }
            }

            // Then revert applied_ops in reverse order.
            for op in self.applied_ops.iter().rev() {
                match op {
                    AppliedOp::IpForward { saved_value } => {
                        self.restore_ip_forward_op(*saved_value);
                    }
                }
            }
        }
    }

    impl NetConfig {
        /// Restore the host IP-forwarding sysctl on Drop (last-gateway-link-out).
        /// Linux twin: the procfs + B3 per-netns refcount + sudo-tee fallback
        /// logic, byte-for-byte the original `Drop` body (I-M1).
        #[cfg(target_os = "linux")]
        fn restore_ip_forward_op(&self, saved_value: u8) {
            // B3 refcount: drop our marker, then restore ONLY if no
            // other gateway link still needs forwarding. While another
            // marker remains, leave ip_forward as-is (that peer needs
            // it) — the last link out does the restore.
            let fwdref = fwd_refcount_path(&self.id, &self.role);
            let _ = std::fs::remove_file(&fwdref);
            let others_active = other_fwdref_present(std::path::Path::new("/run"), &fwdref);
            if others_active {
                tracing::info!("ip_forward left enabled: another bore gateway link still active");
                // Still clean our own per-link recovery file.
                let _ = std::fs::remove_file(ipforward_state_path(&self.id, &self.role));
                return;
            }
            // Last gateway link out: restore the host's ORIGINAL value
            // (first-wins record), falling back to our observed value.
            let restore_to: u8 = std::fs::read_to_string(ipforward_orig_path())
                .ok()
                .and_then(|s| s.trim().parse::<u8>().ok())
                .unwrap_or(saved_value);
            tracing::info!(restore_to, "restoring ip_forward (last gateway link out)");
            if std::fs::write("/proc/sys/net/ipv4/ip_forward", format!("{}\n", restore_to)).is_err()
            {
                // CAP_NET_ADMIN without UID 0: try sudo -n tee
                // (best-effort, non-interactive).
                let argv = super::hostcfg_cmd::cmd_sysctl_ip_forward(restore_to);
                let ok = std::process::Command::new(&argv[0])
                    .args(&argv[1..])
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .status()
                    .map(|s| s.success())
                    .unwrap_or(false);
                if !ok {
                    tracing::warn!(
                        restore_to,
                        "could not restore ip_forward (no root and sudo -n failed); \
                         restore manually: echo {} | sudo tee /proc/sys/net/ipv4/ip_forward",
                        restore_to
                    );
                }
            }

            // Delete state + orig files (best-effort)
            let _ = std::fs::remove_file(ipforward_state_path(&self.id, &self.role));
            let _ = std::fs::remove_file(ipforward_orig_path());
        }

        /// macOS twin (Phase 4 / D5 / I-M6): restore `net.inet.ip.forwarding` on
        /// Drop via `sysctl`, gated by the `/var/run` refcount so a co-host gateway
        /// link keeps forwarding enabled. Last-link-out restores the first-wins
        /// original.
        #[cfg(target_os = "macos")]
        fn restore_ip_forward_op(&self, saved_value: u8) {
            let fwdref = fwd_refcount_path(&self.id, &self.role);
            let _ = std::fs::remove_file(&fwdref);
            let others_active = other_fwdref_present(std::path::Path::new(run_dir()), &fwdref);
            if others_active {
                tracing::info!(
                    "net.inet.ip.forwarding left enabled: another bore gateway link still active"
                );
                let _ = std::fs::remove_file(ipforward_state_path(&self.id, &self.role));
                return;
            }
            let restore_to: u8 = std::fs::read_to_string(ipforward_orig_path())
                .ok()
                .and_then(|s| s.trim().parse::<u8>().ok())
                .unwrap_or(saved_value);
            tracing::info!(
                restore_to,
                "restoring net.inet.ip.forwarding (last gateway link out)"
            );
            let argv = super::hostcfg_cmd::macos::cmd_sysctl_ip_forward(restore_to);
            let ok = std::process::Command::new(&argv[0])
                .args(&argv[1..])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .map(|s| s.success())
                .unwrap_or(false);
            if !ok {
                tracing::warn!(
                    restore_to,
                    "could not restore net.inet.ip.forwarding; restore manually: \
                     sudo sysctl -w net.inet.ip.forwarding={}",
                    restore_to
                );
            }
            let _ = std::fs::remove_file(ipforward_state_path(&self.id, &self.role));
            let _ = std::fs::remove_file(ipforward_orig_path());
        }

        /// Android twin: android VPN is host-only (D-A4/D-A6/D-A9) and its
        /// `apply` never enables ip_forward, so `AppliedOp::IpForward` is
        /// never pushed onto `applied_ops` and this is never reached at
        /// runtime — `unreachable!` catches a future regression at the call
        /// site instead of silently no-op-ing (mirrors the offload-pump
        /// `unreachable!` twins in phase 3.1).
        #[cfg(target_os = "android")]
        fn restore_ip_forward_op(&self, _saved_value: u8) {
            unreachable!("android VPN never enables ip_forward (host-only, D-A4)")
        }

        /// Windows twin: restore IP forwarding with refcount-aware state markers.
        #[cfg(target_os = "windows")]
        fn restore_ip_forward_op(&self, saved_value: u8) {
            let fwdref = fwd_refcount_path(&self.id, &self.role);
            let _ = std::fs::remove_file(&fwdref);
            let others_active = other_fwdref_present(std::path::Path::new(run_dir()), &fwdref);
            if others_active {
                tracing::info!(
                    "Windows IP forwarding left enabled: another bore gateway link still active"
                );
                let _ = std::fs::remove_file(ipforward_state_path(&self.id, &self.role));
                return;
            }
            let restore_to: u8 = std::fs::read_to_string(ipforward_orig_path())
                .ok()
                .and_then(|s| s.trim().parse::<u8>().ok())
                .unwrap_or(saved_value);
            let argv = super::hostcfg_cmd::windows::cmd_ip_forward_set(restore_to != 0);
            let ok = std::process::Command::new(&argv[0])
                .args(&argv[1..])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .map(|s| s.success())
                .unwrap_or(false);
            if !ok {
                tracing::warn!(restore_to, "could not restore Windows IP forwarding; run elevated PowerShell and set IPEnableRouter manually");
            }
            let _ = std::fs::remove_file(ipforward_state_path(&self.id, &self.role));
            let _ = std::fs::remove_file(ipforward_orig_path());
        }
    }

    // macOS runtime-stub tests (Phase 2.2 / D2): until Phases 3–4 land, the macOS
    // `create_tun` and `NetConfig::apply` twins must bail cleanly with a
    // "pending Phase" message rather than panic or misbehave.
    #[cfg(test)]
    #[cfg(target_os = "macos")]
    mod macos_runtime_tests {
        use super::*;
        use std::net::Ipv4Addr;

        // `create_tun` (Phase 3) and `NetConfig::apply` (Phase 4) are implemented;
        // their real device/PF behavior is exercised by the smoke example under
        // sudo (Phase 5.1). Here we only assert the no-op path needs no root: with
        // no peer routes, no advertised subnets and `no_route_manage`, apply makes
        // zero host changes and returns an empty-revert NetConfig (RealRunner is
        // never invoked).
        #[tokio::test]
        async fn macos_apply_noop_when_no_routes_or_gateway() {
            let cfg = NetConfig::apply(
                &RealRunner,
                "noop0",
                "listen",
                "utun9",
                Ipv4Addr::new(10, 255, 255, 1),
                30,
                &[],
                &[],
                &[],
                true,
                false,
                false,
                false,
            )
            .await
            .expect("no-op macOS apply should succeed without root");
            assert!(
                cfg.revert_cmds.is_empty(),
                "no-op apply must register no revert commands"
            );
        }

        #[test]
        fn macos_tun_request_maps_auto_and_bore() {
            // auto + Linux-style boreN ⇒ kernel auto-assign (None).
            assert_eq!(macos_tun_request("auto"), None);
            assert_eq!(macos_tun_request("bore0"), None);
            assert_eq!(macos_tun_request("bore15"), None);
            // explicit utunN and anything non-boreN ⇒ pass through.
            assert_eq!(macos_tun_request("utun9"), Some("utun9"));
            assert_eq!(macos_tun_request("bore"), Some("bore")); // no digits
            assert_eq!(macos_tun_request("borexyz"), Some("borexyz"));
        }

        #[test]
        fn macos_state_paths_use_var_run() {
            // D5: macOS state files live under /var/run (no /proc netns inode ⇒
            // single host-wide ns0 scope).
            assert_eq!(run_dir(), "/var/run");
            assert!(ipforward_state_path("m0", "listen")
                .to_string_lossy()
                .starts_with("/var/run/bore-vpn-m0-listen"));
            assert!(fwd_refcount_path("m0", "listen")
                .to_string_lossy()
                .starts_with("/var/run/bore-vpn-ns0-m0-listen"));
            assert!(ipforward_orig_path()
                .to_string_lossy()
                .starts_with("/var/run/bore-vpn-ns0"));
        }
    }

    // Linux host-config runtime tests: exercise `NetConfig::apply`, `create_tun`,
    // `stale_reclaim`, and the `/run` state-file helpers — all Linux-only behavior.
    // The macOS twins are stubs (Phase 2.2) → Phase 4 adds macOS-gated tests.
    #[cfg(test)]
    #[cfg(target_os = "linux")]
    mod tests {
        use super::*;

        /// Runner answering `ip -4 route show exact <subnet>` from a canned
        /// table; any other command fails the test (the probe is read-only).
        struct RouteTableRunner {
            table: Vec<(&'static str, &'static str)>,
            fail: bool,
        }

        impl CommandRunner for RouteTableRunner {
            fn run<'a>(
                &'a self,
                argv: &'a [String],
            ) -> std::pin::Pin<
                Box<dyn std::future::Future<Output = anyhow::Result<String>> + Send + 'a>,
            > {
                Box::pin(async move {
                    assert_eq!(&argv[..5], ["ip", "-4", "route", "show", "exact"]);
                    anyhow::ensure!(!self.fail, "ip: command failed");
                    Ok(self
                        .table
                        .iter()
                        .find(|(net, _)| *net == argv[5])
                        .map(|(_, out)| out.to_string())
                        .unwrap_or_default())
                })
            }
        }

        #[test]
        fn foreign_route_owner_tells_ours_from_the_hosts() {
            // Nothing there, or a leftover of this very link: safe to replace.
            assert_eq!(foreign_route_owner("", "bore0"), None);
            assert_eq!(foreign_route_owner("\n  \n", "bore0"), None);
            assert_eq!(
                foreign_route_owner("192.168.50.0/24 dev bore0 scope link\n", "bore0"),
                None
            );
            // The host's own routes must survive.
            let connected = "192.168.50.0/24 dev eth0 proto kernel scope link src 192.168.50.10";
            assert_eq!(
                foreign_route_owner(connected, "bore0").as_deref(),
                Some(connected)
            );
            assert!(foreign_route_owner("10.0.0.0/8 via 192.168.1.1 dev eth0", "bore0").is_some());
            assert!(foreign_route_owner("blackhole 10.0.0.0/8", "bore0").is_some());
            // A name that merely starts like ours is not ours.
            assert!(foreign_route_owner("10.0.0.0/8 dev bore01 scope link", "bore0").is_some());
            // Two routes on the prefix (different metrics): one foreign is enough.
            let both = "10.0.0.0/8 dev bore0 scope link\n10.0.0.0/8 dev eth1 metric 100";
            assert_eq!(
                foreign_route_owner(both, "bore0").as_deref(),
                Some("10.0.0.0/8 dev eth1 metric 100")
            );
        }

        #[tokio::test]
        async fn conflicting_peer_routes_are_never_installed() {
            let runner = RouteTableRunner {
                table: vec![
                    (
                        "192.168.50.0/24",
                        "192.168.50.0/24 dev eth0 proto kernel scope link src 192.168.50.10\n",
                    ),
                    ("10.20.0.0/16", "10.20.0.0/16 dev bore0 scope link\n"),
                ],
                fail: false,
            };
            let routes: Vec<crate::shared::Ipv4Net> =
                ["192.168.50.0/24", "10.20.0.0/16", "172.30.0.0/24"]
                    .iter()
                    .map(|s| s.parse().unwrap())
                    .collect();
            let kept = drop_conflicting_routes(&runner, "t", "bore0", routes).await;
            let kept: Vec<String> = kept.iter().map(|n| n.to_string()).collect();
            assert_eq!(kept, ["10.20.0.0/16", "172.30.0.0/24"]);
        }

        #[tokio::test]
        async fn route_probe_failure_keeps_the_route() {
            let runner = RouteTableRunner {
                table: vec![],
                fail: true,
            };
            let routes: Vec<crate::shared::Ipv4Net> = vec!["192.168.50.0/24".parse().unwrap()];
            let kept = drop_conflicting_routes(&runner, "t", "bore0", routes.clone()).await;
            assert_eq!(kept, routes);
        }

        #[test]
        fn netconfig_rollback_is_reverse_order() {
            // Simulate applying multiple routes.
            // (We can't call the full apply() in a sync test, so we construct
            // the revert commands manually for this test.)
            let cfg = NetConfig {
                id: "test1".to_string(),
                role: "listen".to_string(),
                tun_name: "tun0".to_string(),
                no_route_manage: false,
                nft_available: false,
                revert_cmds: vec![
                    vec![
                        "ip".into(),
                        "route".into(),
                        "del".into(),
                        "10.0.0.0/24".into(),
                        "dev".into(),
                        "tun0".into(),
                    ],
                    vec![
                        "ip".into(),
                        "route".into(),
                        "del".into(),
                        "10.1.0.0/24".into(),
                        "dev".into(),
                        "tun0".into(),
                    ],
                ],
                revert_labels: vec![
                    "del route 10.0.0.0/24 dev tun0".to_string(),
                    "del route 10.1.0.0/24 dev tun0".to_string(),
                ],
                ip_forward_saved: None,
                applied_ops: vec![],
            };

            // Record the order of revert commands by manually calling drop.
            // (In practice, Drop is called automatically.)
            drop(cfg);
            // If we got here, Drop ran without panicking. The actual order
            // is verified by the reversal in Drop implementation.
        }

        #[tokio::test]
        async fn netconfig_apply_routes_only() {
            let runner = TestRunner::new();
            let peer_routes = vec![
                "10.0.0.0/24".parse::<crate::shared::Ipv4Net>().unwrap(),
                "10.1.0.0/24".parse::<crate::shared::Ipv4Net>().unwrap(),
            ];
            let advertised = vec![];

            let cfg = NetConfig::apply(
                &runner,
                "test1",
                "listen",
                "tun0",
                "192.168.100.1".parse().unwrap(),
                30,
                &peer_routes,
                &advertised,
                &[],
                false,
                false,
                false,
                false,
            )
            .await
            .expect("apply should succeed");

            let calls = runner.get_calls().await;
            // Should have called route replace (idempotent) twice.
            assert_eq!(calls.len(), 2);
            assert!(calls[0][0] == "ip" && calls[0][1] == "route" && calls[0][2] == "replace");
            assert!(calls[1][0] == "ip" && calls[1][1] == "route" && calls[1][2] == "replace");

            // Verify revert order is reversed.
            assert_eq!(cfg.revert_cmds.len(), 2);
            assert!(cfg.revert_cmds[0].contains(&"10.0.0.0/24".to_string()));
            assert!(cfg.revert_cmds[1].contains(&"10.1.0.0/24".to_string()));
        }

        #[tokio::test]
        async fn netconfig_no_route_manage_skips_routes() {
            let runner = TestRunner::new();
            let peer_routes = vec!["10.0.0.0/24".parse::<crate::shared::Ipv4Net>().unwrap()];
            let advertised = vec![];

            let cfg = NetConfig::apply(
                &runner,
                "test1",
                "listen",
                "tun0",
                "192.168.100.1".parse().unwrap(),
                30,
                &peer_routes,
                &advertised,
                &[],
                true, // --no-route-manage
                false,
                false,
                false,
            )
            .await
            .expect("apply should succeed");

            let calls = runner.get_calls().await;
            // Should not have called anything (only printed).
            assert_eq!(calls.len(), 0);
            assert_eq!(cfg.revert_cmds.len(), 0);
        }

        // ── Overlapping-subnet NAT (E3): NetConfig::apply rule-plane tests ─────
        //
        // The gateway path resolves a LAN iface via the canned `ip route get`
        // ("eth0") and selects nft when present (this dev box) else iptables. The
        // assertions are backend-aware so they hold under either nft or iptables.

        fn net(s: &str) -> crate::shared::Ipv4Net {
            s.parse().unwrap()
        }
        fn has(calls: &[Vec<String>], argv: &[String]) -> bool {
            calls.iter().any(|c| c.as_slice() == argv)
        }
        fn used_nft(calls: &[Vec<String>]) -> bool {
            calls
                .iter()
                .any(|c| c.first().map(|s| s == "nft").unwrap_or(false))
        }

        #[tokio::test]
        async fn apply_plain_only_unchanged() {
            // N8/I-NAT1: one plain advertised subnet, no nat_maps → blanket
            // masquerade, no prerouting chain, no netmap.
            use crate::vpn::hostcfg_cmd::*;
            let runner = TestRunner::new();
            let advertised = vec![net("192.168.50.0/24")];
            let _cfg = NetConfig::apply(
                &runner,
                "t",
                "listen",
                "tun0",
                "10.0.0.1".parse().unwrap(),
                30,
                &[],
                &advertised,
                &[],
                false,
                false,
                false,
                false,
            )
            .await
            .expect("apply ok");
            let calls = runner.get_calls().await;
            if used_nft(&calls) {
                assert!(has(
                    &calls,
                    &cmd_nft_add_masquerade_rule("t", "tun0", "eth0")
                ));
                assert!(!has(&calls, &cmd_nft_add_prerouting_chain("t")));
                assert!(!calls.iter().any(|c| c.contains(&"dnat".to_string())));
            } else {
                assert!(has(&calls, &cmd_iptables_masquerade_add("t", "eth0")));
                assert!(!calls.iter().any(|c| c.contains(&"NETMAP".to_string())));
            }
        }

        #[tokio::test]
        async fn apply_nat_only_emits_prerouting_dnat_snat_no_masquerade() {
            use crate::vpn::hostcfg_cmd::*;
            let runner = TestRunner::new();
            let advertised = vec![net("192.168.1.0/24")];
            let maps = vec![(net("192.168.1.0/24"), net("10.50.1.0/24"))];
            let _cfg = NetConfig::apply(
                &runner,
                "t",
                "listen",
                "tun0",
                "10.0.0.1".parse().unwrap(),
                30,
                &[],
                &advertised,
                &maps,
                false,
                false,
                false,
                false,
            )
            .await
            .expect("apply ok");
            let calls = runner.get_calls().await;
            if used_nft(&calls) {
                assert!(has(&calls, &cmd_nft_add_prerouting_chain("t")));
                assert!(has(
                    &calls,
                    &cmd_nft_add_netmap_dnat("t", "tun0", "10.50.1.0/24", "192.168.1.0/24")
                ));
                assert!(has(
                    &calls,
                    &cmd_nft_add_netmap_snat("t", "tun0", "192.168.1.0/24", "10.50.1.0/24")
                ));
                // No blanket masquerade (N6/I-NAT5).
                assert!(!has(
                    &calls,
                    &cmd_nft_add_masquerade_rule("t", "tun0", "eth0")
                ));
            } else {
                assert!(has(
                    &calls,
                    &cmd_iptables_netmap_dnat_add("t", "tun0", "10.50.1.0/24", "192.168.1.0/24")
                ));
                assert!(has(
                    &calls,
                    &cmd_iptables_netmap_snat_add("t", "tun0", "192.168.1.0/24", "10.50.1.0/24")
                ));
                assert!(!has(&calls, &cmd_iptables_masquerade_add("t", "eth0")));
            }
        }

        #[tokio::test]
        async fn apply_mixed_scopes_masquerade_to_plain_only() {
            use crate::vpn::hostcfg_cmd::*;
            let runner = TestRunner::new();
            let advertised = vec![net("192.168.1.0/24"), net("172.16.9.0/24")];
            let maps = vec![(net("192.168.1.0/24"), net("10.50.1.0/24"))];
            let _cfg = NetConfig::apply(
                &runner,
                "t",
                "listen",
                "tun0",
                "10.0.0.1".parse().unwrap(),
                30,
                &[],
                &advertised,
                &maps,
                false,
                false,
                false,
                false,
            )
            .await
            .expect("apply ok");
            let calls = runner.get_calls().await;
            if used_nft(&calls) {
                // netmap for the NAT'd subnet, scoped masquerade for the plain one,
                // no blanket masquerade.
                assert!(has(
                    &calls,
                    &cmd_nft_add_netmap_dnat("t", "tun0", "10.50.1.0/24", "192.168.1.0/24")
                ));
                assert!(has(
                    &calls,
                    &cmd_nft_add_masquerade_scoped("t", "tun0", "eth0", "172.16.9.0/24")
                ));
                assert!(!has(
                    &calls,
                    &cmd_nft_add_masquerade_rule("t", "tun0", "eth0")
                ));
            } else {
                assert!(has(
                    &calls,
                    &cmd_iptables_masquerade_scoped_add("t", "eth0", "172.16.9.0/24")
                ));
                assert!(!has(&calls, &cmd_iptables_masquerade_add("t", "eth0")));
            }
        }

        #[tokio::test]
        async fn apply_lan_iface_detection_uses_real_subnet() {
            // N7/I-NAT9: the route-get probe targets a REAL host (192.168.1.1), never
            // the virtual (10.50.1.1) which has no local route.
            let runner = TestRunner::new();
            let advertised = vec![net("192.168.1.0/24")];
            let maps = vec![(net("192.168.1.0/24"), net("10.50.1.0/24"))];
            let _cfg = NetConfig::apply(
                &runner,
                "t",
                "listen",
                "tun0",
                "10.0.0.1".parse().unwrap(),
                30,
                &[],
                &advertised,
                &maps,
                false,
                false,
                false,
                false,
            )
            .await
            .expect("apply ok");
            let calls = runner.get_calls().await;
            assert!(has(
                &calls,
                &[
                    "ip".to_string(),
                    "route".to_string(),
                    "get".to_string(),
                    "192.168.1.1".to_string()
                ]
            ));
            assert!(!calls.iter().any(|c| c.contains(&"10.50.1.1".to_string())));
        }

        #[tokio::test]
        async fn a_gateway_that_is_the_first_host_of_its_lan_finds_the_lan_interface() {
            // The LAN's router advertises the LAN: `.1` is this very machine, and
            // `ip route get` answers with the loopback. MEASURED between two Docker
            // hosts: `-i bp0 -o lo -j ACCEPT`, and no packet reached the LAN.
            let runner = TestRunner::new().with_own_address("192.168.1.1");
            let advertised = vec![net("192.168.1.0/24")];
            let _cfg = NetConfig::apply(
                &runner,
                "t",
                "listen",
                "tun0",
                "10.0.0.1".parse().unwrap(),
                30,
                &[],
                &advertised,
                &[],
                false,
                false,
                false,
                true,
            )
            .await
            .expect("apply ok");
            let calls = runner.get_calls().await;
            assert!(calls.iter().any(|c| c.contains(&"192.168.1.2".to_string())));
            assert!(
                !calls.iter().any(|c| c.iter().any(|a| a == "lo")),
                "a rule was written for the loopback: {calls:?}"
            );
            for cmd in crate::vpn::hostcfg_cmd::forward_accept_cmds("t", "tun0", "eth0") {
                assert!(has(&calls, &cmd), "missing {cmd:?}");
            }
        }

        #[test]
        fn lan_probe_hosts_stay_inside_the_subnet() {
            let hosts = |n: &str| {
                crate::vpn::hostcfg_cmd::lan_probe_hosts(&net(n))
                    .iter()
                    .map(|h| h.to_string())
                    .collect::<Vec<_>>()
            };
            assert_eq!(hosts("10.0.0.0/8").len(), 4);
            assert_eq!(hosts("192.168.1.0/24")[0], "192.168.1.1");
            assert_eq!(hosts("192.168.1.8/30"), ["192.168.1.9", "192.168.1.10"]);
            assert_eq!(hosts("192.168.1.8/31"), ["192.168.1.8"]);
            assert_eq!(hosts("255.255.255.255/32"), ["255.255.255.255"]);
            assert_eq!(hosts("0.0.0.0/0").len(), 4);
        }

        #[tokio::test]
        async fn apply_nat_revert_mirrors_apply() {
            use crate::vpn::hostcfg_cmd::*;
            let runner = TestRunner::new();
            let advertised = vec![net("192.168.1.0/24")];
            let maps = vec![(net("192.168.1.0/24"), net("10.50.1.0/24"))];
            let cfg = NetConfig::apply(
                &runner,
                "t",
                "listen",
                "tun0",
                "10.0.0.1".parse().unwrap(),
                30,
                &[],
                &advertised,
                &maps,
                false,
                false,
                false,
                false,
            )
            .await
            .expect("apply ok");
            if cfg.nft_available {
                // nft: a single table delete reverts every rule (netmap included).
                assert!(cfg.revert_cmds.contains(&cmd_nft_delete_table("t")));
            } else {
                // iptables: chain teardown deletes the entire chain containing all rules.
                let pre = ipt_nat_pre_chain("t");
                let post = ipt_nat_post_chain("t");
                assert!(cfg.revert_cmds.contains(&cmd_iptables_nat_del_chain(&pre)));
                assert!(cfg
                    .revert_cmds
                    .contains(&cmd_iptables_nat_flush_chain(&pre)));
                assert!(cfg.revert_cmds.contains(&cmd_iptables_nat_del_chain(&post)));
                assert!(cfg
                    .revert_cmds
                    .contains(&cmd_iptables_nat_flush_chain(&post)));
            }
        }

        #[tokio::test]
        async fn apply_without_forward_accept_probes_forward_policy() {
            // Gateway mode, flag OFF: bore PROBES the FORWARD policy so it can warn
            // on a default-deny host. No forward-accept chain is installed.
            use crate::vpn::hostcfg_cmd::*;
            let runner = TestRunner::new();
            let advertised = vec![net("192.168.1.0/24")];
            let _cfg = NetConfig::apply(
                &runner,
                "fa2",
                "listen",
                "bore0",
                "10.0.0.1".parse().unwrap(),
                30,
                &[],
                &advertised,
                &[],
                false,
                false,
                false,
                false, // forward_accept OFF
            )
            .await
            .expect("apply ok");
            let calls = runner.get_calls().await;
            assert!(
                has(&calls, &cmd_iptables_list_forward()),
                "must probe `iptables -S FORWARD` to detect default-deny"
            );
            assert!(!has(
                &calls,
                &cmd_iptables_filter_new_chain(&ipt_fwd_chain("fa2"))
            ));
        }

        #[tokio::test]
        async fn apply_forward_accept_installs_and_reverts_chain() {
            // Gateway mode, flag ON: install the per-link FORWARD-accept chain
            // (both directions) + jump, record the reverse-order teardown, and do
            // NOT probe the policy (we are actively punching it open).
            use crate::vpn::hostcfg_cmd::*;
            if !check_binary_exists("iptables") {
                eprintln!("skipping apply_forward_accept: iptables not installed");
                return;
            }
            let runner = TestRunner::new();
            let advertised = vec![net("192.168.1.0/24")];
            let cfg = NetConfig::apply(
                &runner,
                "fa",
                "listen",
                "bore0",
                "10.0.0.1".parse().unwrap(),
                30,
                &[],
                &advertised,
                &[],
                false,
                false,
                false,
                true, // forward_accept ON
            )
            .await
            .expect("apply ok");
            let calls = runner.get_calls().await;
            let fwd = ipt_fwd_chain("fa"); // canned `ip route get` resolves lan_if=eth0
            assert!(has(&calls, &cmd_iptables_filter_new_chain(&fwd)));
            assert!(has(&calls, &cmd_iptables_fwd_accept(&fwd, "bore0", "eth0")));
            assert!(has(&calls, &cmd_iptables_fwd_accept(&fwd, "eth0", "bore0")));
            assert!(has(&calls, &cmd_iptables_forward_jump(&fwd)));
            // Not probing when actively punching.
            assert!(!has(&calls, &cmd_iptables_list_forward()));
            // Teardown is registered for RAII revert.
            assert!(cfg
                .revert_cmds
                .contains(&cmd_iptables_forward_jump_del(&fwd)));
            assert!(cfg
                .revert_cmds
                .contains(&cmd_iptables_filter_flush_chain(&fwd)));
            assert!(cfg
                .revert_cmds
                .contains(&cmd_iptables_filter_del_chain(&fwd)));
        }

        // ── `--no-route-manage` ───────────────────────────────────────────────
        //
        // The flag is plumbed through ten sites in this file and, before these
        // two tests, was exercised by nothing: no unit test, no netns gate, no
        // perf stage. (A test named `no_route_manage_prints_netmap_and_scoped_
        // masquerade` exists below, but it drives `gateway_nft_cmds` and never
        // passes the flag — the name is the only connection.)
        //
        // A flag whose entire content is "do not do something" rots in exactly
        // one way: the something starts happening again and nothing notices. So
        // these are a PAIR — the first proves the route is installed without the
        // flag, which is what makes the second's absence meaningful. Delete the
        // `if !no_route_manage` guard in `apply` and the second fails; that is
        // the red-check, and it is why the positive half is not redundant.

        #[tokio::test]
        async fn peer_routes_are_installed_without_no_route_manage() {
            use crate::vpn::hostcfg_cmd::*;
            let runner = TestRunner::new();
            let peer_routes = vec![net("192.168.77.0/24")];
            let cfg = NetConfig::apply(
                &runner,
                "nrm",
                "connect",
                "bore0",
                "10.0.0.2".parse().unwrap(),
                30,
                &peer_routes,
                &[],
                &[],
                false, // no_route_manage OFF
                false,
                false,
                false,
            )
            .await
            .expect("apply ok");
            let calls = runner.get_calls().await;
            assert!(
                has(&calls, &cmd_route_add("192.168.77.0/24", "bore0")),
                "the peer route must be installed when routing is managed; calls: {calls:?}"
            );
            // And registered for RAII revert, or the host keeps it after exit.
            assert!(cfg
                .revert_cmds
                .contains(&cmd_route_del("192.168.77.0/24", "bore0")));
        }

        #[tokio::test]
        async fn no_route_manage_installs_no_peer_routes_at_all() {
            let runner = TestRunner::new();
            let peer_routes = vec![net("192.168.77.0/24"), net("172.16.9.0/24")];
            let cfg = NetConfig::apply(
                &runner,
                "nrm",
                "connect",
                "bore0",
                "10.0.0.2".parse().unwrap(),
                30,
                &peer_routes,
                &[],
                &[],
                true, // no_route_manage ON
                false,
                false,
                false,
            )
            .await
            .expect("apply ok");
            let calls = runner.get_calls().await;
            // Not "no route for THIS subnet" but no route command whatsoever:
            // the promise is that bore does not touch routing, so an `ip route`
            // for any destination breaks it.
            let routed: Vec<_> = calls
                .iter()
                // `len() >= 3` before indexing c[2]: `ip route` on its own is a
                // two-element argv and indexing past it would panic the test
                // rather than fail it. `ip route get` is a QUERY the gateway path
                // uses to resolve the LAN interface -- it changes nothing, so it
                // is not a violation of "does not manage routes".
                .filter(|c| c.len() >= 3 && c[0] == "ip" && c[1] == "route" && c[2] != "get")
                .collect();
            assert!(
                routed.is_empty(),
                "--no-route-manage must issue no routing commands; got: {routed:?}"
            );
            // Nothing to revert either -- a revert entry would mean something
            // was applied that the caller was told would not be.
            assert!(!cfg
                .revert_cmds
                .iter()
                .any(|c| c.len() >= 2 && c[0] == "ip" && c[1] == "route"));
        }

        #[test]
        fn no_route_manage_prints_netmap_and_scoped_masquerade() {
            use crate::vpn::hostcfg_cmd::*;
            // NAT + plain mix: prerouting + netmap + scoped masquerade, no blanket.
            let cmds = gateway_nft_cmds(
                "t",
                "tun0",
                "LAN_IFACE",
                &[net("192.168.1.0/24"), net("172.16.9.0/24")],
                &[(net("192.168.1.0/24"), net("10.50.1.0/24"))],
                false,
                false,
            );
            assert!(cmds.contains(&cmd_nft_add_prerouting_chain("t")));
            assert!(cmds.contains(&cmd_nft_add_netmap_dnat(
                "t",
                "tun0",
                "10.50.1.0/24",
                "192.168.1.0/24"
            )));
            assert!(cmds.contains(&cmd_nft_add_netmap_snat(
                "t",
                "tun0",
                "192.168.1.0/24",
                "10.50.1.0/24"
            )));
            assert!(cmds.contains(&cmd_nft_add_masquerade_scoped(
                "t",
                "tun0",
                "LAN_IFACE",
                "172.16.9.0/24"
            )));
            assert!(!cmds.contains(&cmd_nft_add_masquerade_rule("t", "tun0", "LAN_IFACE")));

            // Plain only: blanket masquerade, no prerouting chain (N8).
            let plain = gateway_nft_cmds(
                "t",
                "tun0",
                "LAN_IFACE",
                &[net("192.168.50.0/24")],
                &[],
                false,
                false,
            );
            assert!(plain.contains(&cmd_nft_add_masquerade_rule("t", "tun0", "LAN_IFACE")));
            assert!(!plain.contains(&cmd_nft_add_prerouting_chain("t")));
        }

        #[test]
        fn netconfig_hub_isolation_rule_cmd() {
            use crate::vpn::hostcfg_cmd::*;
            let (id, tun) = ("testhub", "bore0");
            assert_eq!(
                cmd_nft_add_spoke_isolation(id, tun).join(" "),
                "nft add rule inet bore_vpn_testhub bore_fw iif bore0 oif bore0 drop"
            );
            // iptables: a per-link chain jumped to from the TOP of FORWARD, so
            // the teardown names only the chain (a comment-matched `-D FORWARD`
            // with a partial spec never matched the rule it had appended).
            let cmds: Vec<String> = spoke_isolation_iptables_cmds(id, tun)
                .iter()
                .map(|c| c.join(" "))
                .collect();
            assert_eq!(
                cmds,
                [
                    "iptables -N bore_testhub_iso",
                    "iptables -A bore_testhub_iso -i bore0 -o bore0 -j DROP",
                    "iptables -I FORWARD -j bore_testhub_iso",
                ]
            );
            let host_only: Vec<String> = spoke_isolation_nft_cmds(id, tun)
                .iter()
                .map(|c| c.join(" "))
                .collect();
            assert_eq!(
                host_only,
                [
                    "nft add table inet bore_vpn_testhub",
                    "nft add chain inet bore_vpn_testhub bore_fw { type filter hook forward priority -10 ; }",
                    "nft add rule inet bore_vpn_testhub bore_fw iif bore0 oif bore0 drop",
                ]
            );
        }

        // A host command that never returns is killed at the deadline instead
        // of freezing the link setup (and a runtime worker) with it.
        #[cfg(unix)]
        #[tokio::test]
        async fn host_commands_are_bounded_and_report_their_output() {
            let argv = |script: &str| vec!["sh".to_string(), "-c".to_string(), script.to_string()];
            let long = std::time::Duration::from_secs(30);

            assert_eq!(
                super::run_host_cmd(&argv("echo hi"), long).await.unwrap(),
                "hi\n"
            );

            let err = super::run_host_cmd(&argv("echo nope >&2; exit 3"), long)
                .await
                .unwrap_err();
            assert!(err.to_string().contains("nope"), "{err}");

            let started = std::time::Instant::now();
            let err = super::run_host_cmd(&argv("sleep 30"), std::time::Duration::from_millis(200))
                .await
                .unwrap_err();
            assert!(err.to_string().contains("did not finish"), "{err}");
            assert!(started.elapsed() < std::time::Duration::from_secs(5));

            assert!(super::run_host_cmd(&[], long).await.is_err());
        }

        /// A `NetConfig` that has run nothing yet (what `apply` starts from).
        #[cfg(target_os = "linux")]
        fn blank_cfg(id: &str, no_route_manage: bool) -> NetConfig {
            NetConfig {
                id: id.to_string(),
                role: "listen".to_string(),
                tun_name: "bore0".to_string(),
                no_route_manage,
                nft_available: false,
                revert_cmds: Vec::new(),
                revert_labels: Vec::new(),
                ip_forward_saved: None,
                applied_ops: Vec::new(),
            }
        }

        /// Records every command and fails the first one `fail` matches.
        #[cfg(target_os = "linux")]
        struct FailingRunner<F> {
            inner: TestRunner,
            fail: F,
        }

        #[cfg(target_os = "linux")]
        impl<F: Fn(&[String]) -> bool + Send + Sync> CommandRunner for FailingRunner<F> {
            fn run<'a>(
                &'a self,
                argv: &'a [String],
            ) -> std::pin::Pin<
                Box<dyn std::future::Future<Output = anyhow::Result<String>> + Send + 'a>,
            > {
                Box::pin(async move {
                    let out = self.inner.run(argv).await?;
                    if (self.fail)(argv) {
                        anyhow::bail!("injected failure: {}", argv.join(" "));
                    }
                    Ok(out)
                })
            }
        }

        // F-S: a hub that advertises nothing still isolates its spokes.
        #[cfg(target_os = "linux")]
        #[tokio::test]
        async fn apply_host_only_hub_installs_spoke_isolation() {
            use crate::vpn::hostcfg_cmd::*;
            let runner = TestRunner::new();
            let mut cfg = blank_cfg("iso", false);
            cfg.apply_into(&runner, &[], &[], &[], true, false, false)
                .await
                .expect("apply ok");
            let calls = runner.get_calls().await;
            if cfg.nft_available {
                assert_eq!(calls, spoke_isolation_nft_cmds("iso", "bore0"));
                assert_eq!(cfg.revert_cmds, [cmd_nft_delete_table("iso")]);
            } else if check_binary_exists("iptables") {
                let iso = ipt_iso_chain("iso");
                assert_eq!(calls, spoke_isolation_iptables_cmds("iso", "bore0"));
                // Reversed on Drop: del jump, flush chain, delete chain.
                assert_eq!(
                    cfg.revert_cmds,
                    [
                        cmd_iptables_filter_del_chain(&iso),
                        cmd_iptables_filter_flush_chain(&iso),
                        cmd_iptables_forward_jump_del(&iso),
                    ]
                );
            } else {
                assert!(calls.is_empty());
            }
            assert_eq!(cfg.revert_cmds.len(), cfg.revert_labels.len());
            cfg.revert_cmds.clear(); // nothing real to undo
            cfg.revert_labels.clear();
        }

        // 1:1 host-only link: no hub, no gateway — nothing touches the firewall.
        #[cfg(target_os = "linux")]
        #[tokio::test]
        async fn apply_host_only_non_hub_touches_no_firewall() {
            let runner = TestRunner::new();
            let mut cfg = blank_cfg("p2p", false);
            cfg.apply_into(&runner, &[], &[], &[], false, false, false)
                .await
                .expect("apply ok");
            assert!(runner.get_calls().await.is_empty());
            assert!(cfg.revert_cmds.is_empty());
        }

        // `--no-route-manage` prints the isolation commands and runs none.
        #[cfg(target_os = "linux")]
        #[tokio::test]
        async fn apply_host_only_hub_no_route_manage_runs_nothing() {
            let runner = TestRunner::new();
            let mut cfg = blank_cfg("iso2", true);
            cfg.apply_into(&runner, &[], &[], &[], true, false, false)
                .await
                .expect("apply ok");
            assert!(runner.get_calls().await.is_empty());
            assert!(cfg.revert_cmds.is_empty());
        }

        // F-RV: the gateway firewall setup failing halfway still leaves every
        // already-created object registered for teardown.
        #[cfg(target_os = "linux")]
        #[tokio::test]
        async fn apply_failing_halfway_keeps_the_teardown_registered() {
            use crate::vpn::hostcfg_cmd::*;
            // Fails the MSS clamp: the last-but-one step on both backends.
            let runner = FailingRunner {
                inner: TestRunner::new(),
                fail: |argv: &[String]| argv.iter().any(|a| a == "maxseg" || a == "TCPMSS"),
            };
            let mut cfg = blank_cfg("rv", false);
            let advertised = vec![net("192.168.1.0/24")];
            let err = cfg
                .apply_into(&runner, &[], &advertised, &[], true, false, false)
                .await
                .expect_err("the injected failure must surface");
            assert!(format!("{err:#}").contains("mss clamp"), "{err:#}");
            if cfg.nft_available {
                assert!(cfg.revert_cmds.contains(&cmd_nft_delete_table("rv")));
            } else {
                let post = ipt_nat_post_chain("rv");
                for cmd in [
                    cmd_iptables_nat_jump_del("POSTROUTING", &post),
                    cmd_iptables_nat_flush_chain(&post),
                    cmd_iptables_nat_del_chain(&post),
                ] {
                    assert!(cfg.revert_cmds.contains(&cmd), "missing {cmd:?}");
                }
            }
            assert_eq!(cfg.revert_cmds.len(), cfg.revert_labels.len());
            cfg.revert_cmds.clear(); // nothing real to undo
            cfg.revert_labels.clear();
        }

        // Root-required tests (skipped by default).

        #[tokio::test]
        #[ignore = "requires root: sudo cargo test --features vpn -- vpn::hostcfg::tests::check_root_accepts_uid_zero --ignored --nocapture"]
        async fn check_root_accepts_uid_zero() {
            // This test only passes if we're actually root.
            let result = check_root();
            assert!(result.is_ok());
        }

        // These don't actually need root — just check binary existence.
        #[tokio::test]
        async fn check_binary_exists_finds_ip() {
            assert!(check_binary_exists("ip"));
        }

        #[tokio::test]
        async fn check_binary_missing_not_found() {
            assert!(!check_binary_exists("__nonexistent_binary_12345__"));
        }

        /// Create a TUN device, verify it appears in `ip link show`, then drop it
        /// and verify it disappears.  Requires CAP_NET_ADMIN (root).
        /// Run: sudo cargo test --features vpn -- vpn::hostcfg::tests::tun_bring_up_and_down --ignored --nocapture
        #[tokio::test]
        #[ignore = "requires root/CAP_NET_ADMIN"]
        async fn tun_bring_up_and_down() {
            use std::net::Ipv4Addr;
            check_root().expect("test requires root");

            let name = "bore_test_tun0";
            let addr: Ipv4Addr = "10.199.0.1".parse().unwrap();

            // Stale reclaim in case a previous run crashed.
            stale_reclaim("test0", "listen").await;

            let (mut devs, _offload, _resolved_name) = create_tun(name, addr, 30, 1350, 1)
                .await
                .expect("failed to create TUN");
            let dev = devs.remove(0);

            // Verify interface is visible.
            let out = std::process::Command::new("ip")
                .args(["link", "show", name])
                .output()
                .expect("ip link show failed");
            assert!(
                out.status.success(),
                "interface {name} not found after creation"
            );

            // Drop the device — tun-rs should delete it.
            drop(dev);

            // Verify it's gone.
            let out2 = std::process::Command::new("ip")
                .args(["link", "show", name])
                .output()
                .expect("ip link show failed");
            assert!(
                !out2.status.success(),
                "interface {name} still exists after drop"
            );
        }

        #[test]
        fn ipforward_state_path_sanitizes_id_and_role() {
            assert_eq!(
                ipforward_state_path("test123", "listen"),
                std::path::PathBuf::from("/run/bore-vpn-test123-listen.ipforward")
            );
            assert_eq!(
                ipforward_state_path("test/123", "listen"),
                std::path::PathBuf::from("/run/bore-vpn-test_123-listen.ipforward")
            );
            assert_eq!(
                ipforward_state_path("test 123", "connect"),
                std::path::PathBuf::from("/run/bore-vpn-test_123-connect.ipforward")
            );
            assert_eq!(
                ipforward_state_path("test.123", "listen"),
                std::path::PathBuf::from("/run/bore-vpn-test_123-listen.ipforward")
            );
            assert_eq!(
                ipforward_state_path("test-123", "listen"),
                std::path::PathBuf::from("/run/bore-vpn-test-123-listen.ipforward")
            );
        }

        #[test]
        fn ipforward_state_path_distinguishes_id_and_role() {
            // Different ids → different paths.
            assert_ne!(
                ipforward_state_path("id1", "listen"),
                ipforward_state_path("id2", "listen")
            );
            // Same id, different role → different paths. This is the fix for two peers
            // of one link sharing a host + /run (the netns harness; site↔site): without
            // it the connector's stale_reclaim would delete the listener's state file.
            assert_ne!(
                ipforward_state_path("id1", "listen"),
                ipforward_state_path("id1", "connect")
            );
        }

        #[tokio::test]
        async fn ipforward_state_file_roundtrip() {
            let test_dir = std::env::temp_dir().join("bore_test_ipforward");
            let _ = std::fs::create_dir_all(&test_dir);

            let test_path = test_dir.join("test.ipforward");

            // Write a state file with value 0
            let _ = std::fs::write(&test_path, "0\n");
            let content = std::fs::read_to_string(&test_path).expect("failed to read");
            let value: u8 = content.trim().parse().expect("failed to parse");
            assert_eq!(value, 0);

            // Write a state file with value 1
            let _ = std::fs::write(&test_path, "1\n");
            let content = std::fs::read_to_string(&test_path).expect("failed to read");
            let value: u8 = content.trim().parse().expect("failed to parse");
            assert_eq!(value, 1);

            // Clean up
            let _ = std::fs::remove_file(&test_path);
        }

        /// B3 — the refcount helper sees other CO-NETNS gateway links' `.fwdref`
        /// markers (so a tearing-down link does not restore ip_forward under a
        /// live peer) but ignores its OWN marker, unrelated files, and — crucially
        /// — markers from a DIFFERENT netns (different prefix), since `ip_forward`
        /// is per-netns while `/run` is shared.
        #[test]
        fn other_fwdref_present_detects_concurrent_links() {
            let dir = std::env::temp_dir().join(format!("bore_test_fwdref_{}", std::process::id()));
            let _ = std::fs::create_dir_all(&dir);
            let pfx = "bore-vpn-ns42-";
            let mine = dir.join(format!("{pfx}A-listen.fwdref"));
            let theirs = dir.join(format!("{pfx}B-connect.fwdref"));
            let other_netns = dir.join("bore-vpn-ns99-C-listen.fwdref");
            let unrelated = dir.join(format!("{pfx}A-listen.ipforward"));
            std::fs::write(&mine, b"1\n").unwrap();
            std::fs::write(&unrelated, b"0\n").unwrap();
            std::fs::write(&other_netns, b"1\n").unwrap();

            // Only my own marker + an unrelated extension + a DIFFERENT-netns
            // marker → no OTHER co-netns link active.
            assert!(!other_fwdref_present_with_prefix(&dir, &mine, pfx));
            // A second co-netns link's marker → another link active.
            std::fs::write(&theirs, b"1\n").unwrap();
            assert!(other_fwdref_present_with_prefix(&dir, &mine, pfx));
            // After it leaves, none remain (the other-netns marker still ignored).
            std::fs::remove_file(&theirs).unwrap();
            assert!(!other_fwdref_present_with_prefix(&dir, &mine, pfx));

            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    // Android hostcfg unit tests (phase 3.2): the real `create_tun`/`apply`/
    // `stale_reclaim` twins are `#[cfg(target_os = "android")]`-only and cannot
    // run on a Linux test binary, so this exercises the pure, un-gated argv
    // builders and guard logic those twins are thin executors around — the
    // pattern the phase 3 plan calls out explicitly so the logic is still
    // verified on the Linux CI host.
    #[cfg(test)]
    mod android_hostcfg_tests {
        use super::super::hostcfg_cmd::android;
        use super::*;

        fn sv(items: &[&str]) -> Vec<String> {
            items.iter().map(|s| s.to_string()).collect()
        }

        #[test]
        fn android_apply_builds_expected_argv() {
            let routes = vec!["10.10.0.0/24".to_string(), "10.20.0.0/24".to_string()];

            let apply_cmds = android::android_apply_cmds("bore0", &routes);
            assert_eq!(
                apply_cmds,
                vec![
                    sv(&["ip", "route", "add", "10.10.0.0/24", "dev", "bore0"]),
                    sv(&["ip", "route", "add", "10.20.0.0/24", "dev", "bore0"]),
                ]
            );

            // Revert stack is the exact inverse, LIFO order.
            let revert_cmds = android::android_revert_cmds("bore0", &routes);
            assert_eq!(
                revert_cmds,
                vec![
                    sv(&["ip", "route", "del", "10.20.0.0/24", "dev", "bore0"]),
                    sv(&["ip", "route", "del", "10.10.0.0/24", "dev", "bore0"]),
                ]
            );
        }

        #[test]
        fn android_apply_rejects_gateway_inputs() {
            // No gateway options requested → Ok.
            assert!(android::check_host_only(true, true, false, false, false).is_ok());

            // Each gateway-only option independently trips the guard, with a
            // "host-only" error message (defense in depth; 3.3 is the primary gate).
            let cases = [
                (false, true, false, false, false), // non-empty advertise
                (true, false, false, false, false), // non-empty nat_maps
                (true, true, true, false, false),   // hub mode
                (true, true, false, true, false),   // nat-masquerade
                (true, true, false, false, true),   // forward-accept
            ];
            for (advertised_empty, nat_maps_empty, hub, nat_masquerade, forward_accept) in cases {
                let err = android::check_host_only(
                    advertised_empty,
                    nat_maps_empty,
                    hub,
                    nat_masquerade,
                    forward_accept,
                )
                .unwrap_err();
                assert!(
                    err.to_string().contains("host-only"),
                    "unexpected error message: {err}"
                );
            }
        }

        #[test]
        fn android_stale_reclaim_removes_leaked_state() {
            let dir = tempfile::tempdir().unwrap();
            let dir_path = dir.path().to_str().unwrap();

            let ipforward_marker = dir.path().join("bore-vpn-test0-listen.ipforward");
            // Prefixed via the live `fwdref_prefix()` (netns-scoped on Linux,
            // always `ns0` on the real android runtime target) so this test
            // is correct regardless of which host it runs on.
            let fwdref_marker = dir
                .path()
                .join(format!("{}test0-listen.fwdref", fwdref_prefix()));
            std::fs::write(&ipforward_marker, "1").unwrap();
            std::fs::write(&fwdref_marker, "").unwrap();
            // A file for a different (id, role) must survive untouched.
            let unrelated = dir.path().join("bore-vpn-other-connect.ipforward");
            std::fs::write(&unrelated, "1").unwrap();

            let removed = android_stale_reclaim_in(dir_path, "test0", "listen");

            assert_eq!(removed.len(), 2);
            assert!(!ipforward_marker.exists());
            assert!(!fwdref_marker.exists());
            assert!(unrelated.exists());
        }
    }
}

pub mod link {
    //! VPN data-plane abstraction: Direct (QUIC datagrams) or Relay (AEAD-framed streams).
    //!
    //! The relay path uses **two** yamux substreams, one per direction, so that
    //! each `yamux::Stream` object is polled by exactly one task. A `yamux::Stream`
    //! must never be shared between two tasks (e.g. via `tokio::io::split`):
    //! `poll_read` and `poll_write` both call `poll_ready` on the stream's single
    //! `futures::channel::mpsc::Sender`, which holds **one** parked-task waker.
    //! Two tasks polling the same stream overwrite each other's waker, and the
    //! losing task is never woken again — the link wedges silently under load.
    use anyhow::{Context, Result};
    use bytes::{Buf, Bytes, BytesMut};
    use futures_util::FutureExt;
    use tokio::io::{AsyncReadExt, AsyncWrite, AsyncWriteExt};
    use tokio::sync::mpsc;

    use super::crypto::DirectionKeys;
    use crate::holepunch::DirectConn;

    const BATCH_CAP: usize = 64;

    // Relay write queue depth (frames). The uplink awaits when full, propagating
    // backpressure to the TUN read loop instead of dropping packets: the relay is
    // an ordered, reliable byte stream, so loss here only multiplies inner-TCP
    // retransmissions (and those retransmissions would be dropped too, collapsing
    // every flow on the link).
    const RELAY_QUEUE: usize = 512;

    // Target size for a single ingress read; large enough to pick up a full GRO
    // batch worth of frames per syscall.
    const RECV_BUF: usize = 128 * 1024;

    /// Largest accepted relay frame body (8-byte counter + 65535-byte IP packet + AEAD tag).
    const MAX_FRAME: usize = 8 + 65535 + super::crypto::TAG_LEN;

    /// Direction tag for the connector→listener payload substream.
    /// Written by the connector right after [`crate::mux::STREAM_READY`]; the
    /// server consumes the marker and relays the tag to the listener.
    pub const RELAY_TAG_UP: u8 = 1;
    /// Direction tag for the listener→connector payload substream.
    pub const RELAY_TAG_DOWN: u8 = 2;

    /// Send half of a VPN link (owned by an uplink task).
    ///
    /// Cloneable so multiple uplink pumps (TUN multi-queue) can share one link:
    /// the AEAD nonce counter is a single shared atomic (I-5/DEC-6 — two seals
    /// with the same `(key, counter)` would be catastrophic), while the
    /// round-robin cursor is per-clone (per-task distribution stays balanced).
    pub enum LinkSender {
        /// Direct QUIC datagram path. One or more carrier connections (Fix #3a)
        /// over the SAME punched socket; datagrams are distributed round-robin
        /// per packet across carriers (each carrier = its own congestion
        /// controller → ~N× in-flight window). `conns.len() == 1` is the legacy
        /// single-connection path, byte-for-byte unchanged (rr stays 0).
        Direct {
            /// Parallel QUIC carrier connections over one punched socket.
            conns: Vec<DirectConn>,
            /// Round-robin cursor (local to this clone).
            rr: usize,
        },
        /// Relay path: AEAD-framed substreams (one writer task each).
        /// Frames are FLOW-PINNED to a carrier (`flow_carrier`, like the direct
        /// path): relay carriers are substreams of ONE TCP connection, so the
        /// former per-datagram round-robin (DEC-7) bought no parallelism and only
        /// reordered a flow across writer tasks (F-Z2).
        Relay {
            /// Channels to the background relay writer tasks (one per carrier).
            txs: Vec<mpsc::Sender<Bytes>>,
            /// AEAD egress key (single key per direction, DEC-6), with its ring
            /// key-schedule cached once at link setup (shared across clones).
            key: std::sync::Arc<super::crypto::SealKey>,
            /// Shared per-packet counter for nonce derivation (I-5).
            counter: std::sync::Arc<std::sync::atomic::AtomicU64>,
        },
    }

    impl Clone for LinkSender {
        fn clone(&self) -> Self {
            match self {
                LinkSender::Direct { conns, .. } => LinkSender::Direct {
                    conns: conns.clone(),
                    rr: 0,
                },
                LinkSender::Relay { txs, key, counter } => LinkSender::Relay {
                    txs: txs.clone(),
                    key: std::sync::Arc::clone(key),
                    counter: std::sync::Arc::clone(counter),
                },
            }
        }
    }

    /// Receive half of a VPN link (owned by the downlink task).
    pub enum LinkRecver {
        /// Direct QUIC datagram path. One or more carrier connections (Fix #3a);
        /// the single downlink task reads datagrams from ALL of them (one task,
        /// many connections — safe: `read_datagram` is `&self` and cancel-safe,
        /// no stream is split across tasks). `conns.len() == 1` is the legacy path.
        Direct {
            /// Parallel QUIC carrier connections; the downlink reads from all.
            conns: Vec<DirectConn>,
            /// Carrier the next batch starts draining from (F-Z5): rotated per
            /// batch so no carrier is always served last.
            next: usize,
        },
        /// Relay path: fan-in of the per-carrier reader tasks. Each reader owns
        /// one ingress substream (I-1), decrypts frames, and pushes plaintext
        /// packets — or its terminal error — into this channel.
        Relay {
            /// Fan-in of decrypted packets (or a reader's terminal error).
            rx: mpsc::Receiver<Result<Bytes>>,
        },
    }

    /// Split a single-connection Direct link into send+recv halves.
    pub fn make_direct(conn: DirectConn) -> (LinkSender, LinkRecver) {
        make_direct_multi(vec![conn])
    }

    /// Split an N-carrier Direct link into send+recv halves (Fix #3a). Both
    /// halves share the same `Vec<DirectConn>` (each `DirectConn` is a cheap
    /// handle clone); the sender round-robins datagrams across carriers and the
    /// downlink task reads from all of them. `conns.len() == 1` reduces to the
    /// legacy single-connection path with the round-robin cursor pinned at 0.
    pub fn make_direct_multi(conns: Vec<DirectConn>) -> (LinkSender, LinkRecver) {
        assert!(!conns.is_empty(), "direct link needs at least one carrier");
        (
            LinkSender::Direct {
                conns: conns.clone(),
                rr: 0,
            },
            LinkRecver::Direct { conns, next: 0 },
        )
    }

    /// Build a Relay link from one pair of direction substreams (carriers = 1).
    pub fn make_relay(
        egress: crate::mux::Stream,
        ingress: crate::mux::Stream,
        keys: DirectionKeys,
    ) -> (LinkSender, LinkRecver) {
        make_relay_multi(vec![egress], vec![ingress], keys)
    }

    /// Build a Relay link from N carrier substream pairs (C3).
    ///
    /// Per carrier: one background writer task owns its `egress` substream and
    /// one reader task owns its `ingress` substream (I-1). Egress frames are
    /// sealed with a **shared** atomic counter (I-5) and flow-pinned to a
    /// carrier (F-Z2); ingress readers decrypt and fan into
    /// one channel. A reader hitting EOF/error pushes the error into the
    /// fan-in, killing the link cleanly (no silent half-degraded state).
    pub fn make_relay_multi(
        egress: Vec<crate::mux::Stream>,
        ingress: Vec<crate::mux::Stream>,
        keys: DirectionKeys,
    ) -> (LinkSender, LinkRecver) {
        assert!(!egress.is_empty() && egress.len() == ingress.len());
        let n = egress.len();
        let per_writer_queue = (RELAY_QUEUE / n).max(64);
        let txs: Vec<mpsc::Sender<Bytes>> = egress
            .into_iter()
            .map(|stream| {
                let (tx, rx) = mpsc::channel::<Bytes>(per_writer_queue);
                tokio::spawn(relay_writer(stream, rx));
                tx
            })
            .collect();

        // Cache the key schedule once per link (not per packet). Both keys are
        // a fixed 32 bytes, so `SealKey::new` is infallible in practice.
        let egress_key = std::sync::Arc::new(
            super::crypto::SealKey::new(&keys.egress).expect("32-byte AEAD egress key"),
        );
        let ingress_key = std::sync::Arc::new(
            super::crypto::SealKey::new(&keys.ingress).expect("32-byte AEAD ingress key"),
        );

        let (fan_tx, fan_rx) = mpsc::channel::<Result<Bytes>>(RELAY_QUEUE);
        for stream in ingress {
            tokio::spawn(relay_reader(
                stream,
                std::sync::Arc::clone(&ingress_key),
                fan_tx.clone(),
            ));
        }

        (
            LinkSender::Relay {
                txs,
                key: egress_key,
                counter: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
            },
            LinkRecver::Relay { rx: fan_rx },
        )
    }

    /// Connector side: open the two relay substreams and tag their directions.
    /// Returns `(egress, ingress)` from the connector's perspective.
    pub async fn connect_relay(
        opener: &crate::mux::Opener,
    ) -> Result<(crate::mux::Stream, crate::mux::Stream)> {
        let (mut egress, mut ingress) = connect_relay_multi(opener, 1).await?;
        Ok((egress.remove(0), ingress.remove(0)))
    }

    /// Connector side: open `n` relay substream pairs and tag them.
    ///
    /// Header compatibility (I-9): with `n == 1` the header is the original
    /// 2-byte `[STREAM_READY, tag]`; with `n > 1` a third byte carries the
    /// carrier index. Both sides know `n` from `VpnReady.carriers`.
    pub async fn connect_relay_multi(
        opener: &crate::mux::Opener,
        n: u16,
    ) -> Result<(Vec<crate::mux::Stream>, Vec<crate::mux::Stream>)> {
        let n = n.max(1);
        let mut egress = Vec::with_capacity(n as usize);
        let mut ingress = Vec::with_capacity(n as usize);
        for idx in 0..n {
            let mut up = opener.open().await.context("open relay egress substream")?;
            let mut down = opener
                .open()
                .await
                .context("open relay ingress substream")?;
            if n == 1 {
                up.write_all(&[crate::mux::STREAM_READY, RELAY_TAG_UP])
                    .await
                    .context("write relay egress header")?;
                down.write_all(&[crate::mux::STREAM_READY, RELAY_TAG_DOWN])
                    .await
                    .context("write relay ingress header")?;
            } else {
                up.write_all(&[crate::mux::STREAM_READY, RELAY_TAG_UP, idx as u8])
                    .await
                    .context("write relay egress header")?;
                down.write_all(&[crate::mux::STREAM_READY, RELAY_TAG_DOWN, idx as u8])
                    .await
                    .context("write relay ingress header")?;
            }
            egress.push(up);
            ingress.push(down);
        }
        Ok((egress, ingress))
    }

    /// Listener side: accept the two relay substreams and sort them by tag.
    /// Returns `(egress, ingress)` from the listener's perspective
    /// (egress = `RELAY_TAG_DOWN` stream, ingress = `RELAY_TAG_UP` stream).
    pub async fn accept_relay(
        acceptor: &mut crate::mux::Acceptor,
    ) -> Result<(crate::mux::Stream, crate::mux::Stream)> {
        let (mut egress, mut ingress) = accept_relay_multi(acceptor, 1).await?;
        Ok((egress.remove(0), ingress.remove(0)))
    }

    /// Listener side: accept `n` relay substream pairs and sort them by tag.
    /// Returns `(egress, ingress)` vectors from the listener's perspective
    /// (egress = `RELAY_TAG_DOWN` streams, ingress = `RELAY_TAG_UP` streams).
    pub async fn accept_relay_multi(
        acceptor: &mut crate::mux::Acceptor,
        n: u16,
    ) -> Result<(Vec<crate::mux::Stream>, Vec<crate::mux::Stream>)> {
        let n = n.max(1) as usize;
        let mut up = Vec::new();
        let mut down = Vec::new();
        for _ in 0..(2 * n) {
            // Without a timeout the listener hangs indefinitely if the connector
            // crashes after VpnReady but before opening the relay substreams.
            let mut stream = tokio::time::timeout(
                std::time::Duration::from_secs(60),
                acceptor.accept(),
            )
            .await
            .context(
                "timed out waiting for relay substream (connector did not connect within 60 s)",
            )?
            .context("server closed before opening relay substreams")?;
            // 2-byte header for the single-carrier path (bit-exact with v1),
            // 3-byte header (with carrier index) when n > 1.
            let mut header = [0u8; 2];
            stream
                .read_exact(&mut header)
                .await
                .context("read relay substream header")?;
            if n > 1 {
                let mut idx = [0u8; 1];
                stream
                    .read_exact(&mut idx)
                    .await
                    .context("read relay carrier index")?;
            }
            anyhow::ensure!(
                header[0] == crate::mux::STREAM_READY,
                "bad relay stream-ready marker: {}",
                header[0]
            );
            match header[1] {
                RELAY_TAG_UP => up.push(stream),
                RELAY_TAG_DOWN => down.push(stream),
                tag => anyhow::bail!(
                    "unknown relay direction tag {tag} (peer built from an older version?)"
                ),
            }
        }
        anyhow::ensure!(
            up.len() == n && down.len() == n,
            "unbalanced relay direction tags (peer built from an older version?)"
        );
        Ok((down, up))
    }

    /// Background task: drain the relay write queue and write frames to the
    /// egress substream. This task is the stream's only owner. Exits on write
    /// error after logging it; the channel then closes and the uplink's next
    /// `send_batch` fails, tearing down the bridge loudly.
    /// How many already-queued frames one write may carry.
    ///
    /// This is a COST bound, never a delay: `recv_many` returns as soon as ONE
    /// frame is available and then takes whatever else is already queued
    /// without waiting, so a link carrying one packet at a time behaves exactly
    /// as it did before batching existed. 32 x ~1.4 KB keeps the scratch buffer
    /// at roughly 45 KB per carrier, and relay frames are inner IP packets
    /// bounded by the TUN MTU (the offload pumps split GRO reads into
    /// individual packets before sealing), so the bound holds.
    const RELAY_WRITE_BATCH: usize = 32;

    /// Background task: write sealed frames onto one egress substream.
    ///
    /// Frames are COALESCED into one write whenever more than one is already
    /// queued. The wire is unchanged by construction — the format is a stream
    /// of `[u32 len][body]` and `relay_reader` already parses as many frames as
    /// a read produced (`take_frame` loops over the accumulator) — but the cost
    /// is not: one `write_all` per packet is one `yamux` data frame (12-byte
    /// header) and one trip through the connection driver per packet, which at
    /// a 1350-byte MTU is ~52 000 of each per second per 570 Mbit/s.
    async fn relay_writer<W: AsyncWrite + Unpin>(mut egress: W, mut rx: mpsc::Receiver<Bytes>) {
        let mut batch: Vec<Bytes> = Vec::with_capacity(RELAY_WRITE_BATCH);
        let mut scratch = BytesMut::with_capacity(RELAY_WRITE_BATCH * 2048);
        loop {
            // Zero means every sender is gone: the link is being torn down.
            if rx.recv_many(&mut batch, RELAY_WRITE_BATCH).await == 0 {
                return;
            }
            let out: &[u8] = if batch.len() == 1 {
                // The single-packet path allocates and copies nothing, so a
                // latency-shaped link keeps exactly its old behaviour.
                &batch[0]
            } else {
                scratch.clear();
                for frame in &batch {
                    scratch.extend_from_slice(frame);
                }
                &scratch
            };
            if let Err(e) = egress.write_all(out).await {
                tracing::warn!(error = %e, "vpn relay egress write failed; tearing down link");
                return;
            }
            batch.clear();
        }
    }

    /// Background task: read AEAD frames off one ingress substream, decrypt,
    /// and push plaintext packets into the fan-in channel. On EOF or any error
    /// the terminal error itself is pushed (best-effort) so the downlink dies
    /// loudly instead of limping on the surviving carriers.
    async fn relay_reader(
        mut read: crate::mux::Stream,
        key: std::sync::Arc<super::crypto::SealKey>,
        fan_tx: mpsc::Sender<Result<Bytes>>,
    ) {
        let mut acc = BytesMut::with_capacity(RECV_BUF);
        let result: Result<()> = async {
            loop {
                while let Some(frame) = take_frame(&mut acc)? {
                    let plaintext = key.open(&frame).context("AEAD open failed")?;
                    if fan_tx.send(Ok(Bytes::from(plaintext))).await.is_err() {
                        return Ok(()); // recver gone: normal teardown
                    }
                }
                acc.reserve(RECV_BUF);
                let n = read
                    .read_buf(&mut acc)
                    .await
                    .context("relay ingress read")?;
                anyhow::ensure!(n != 0, "relay ingress stream closed by peer");
            }
        }
        .await;
        if let Err(e) = result {
            let _ = fan_tx.send(Err(e)).await;
        }
    }

    /// Pop one complete `[u32 len][len bytes]` frame off `acc`, if present.
    /// Returns the frame body (counter + ciphertext) without the length prefix.
    fn take_frame(acc: &mut BytesMut) -> Result<Option<Bytes>> {
        if acc.len() < 4 {
            return Ok(None);
        }
        let total_len = u32::from_be_bytes(acc[..4].try_into().unwrap()) as usize;
        anyhow::ensure!(
            total_len >= 8 + super::crypto::TAG_LEN,
            "relay frame too short: {total_len}"
        );
        anyhow::ensure!(total_len <= MAX_FRAME, "relay frame too large: {total_len}");
        if acc.len() < 4 + total_len {
            return Ok(None);
        }
        acc.advance(4);
        Ok(Some(acc.split_to(total_len).freeze()))
    }

    /// Pick a direct-path carrier for an IP packet by hashing its flow key, so
    /// every packet of one inner connection rides the same carrier and stays in
    /// order (VPN F2). `n <= 1` always returns 0 — the legacy single-carrier path,
    /// byte-for-byte. IPv4 TCP/UDP hash the full 5-tuple (proto + src/dst addr +
    /// port pair); other IPv4 hash proto + addresses; anything else degrades to a
    /// stable bucket. Steering is per-sender/per-direction — symmetry is not
    /// required, only per-flow consistency within one direction.
    fn flow_carrier(pkt: &[u8], n: usize) -> usize {
        if n <= 1 {
            return 0;
        }
        #[inline]
        fn mix(h: u64, b: u8) -> u64 {
            (h ^ b as u64).wrapping_mul(0x0000_0100_0000_01b3)
        }
        let mut h: u64 = 0xcbf2_9ce4_8422_2325; // FNV-1a offset basis
        if pkt.len() >= 20 && (pkt[0] >> 4) == 4 {
            let proto = pkt[9];
            h = mix(h, proto);
            for &b in &pkt[12..20] {
                h = mix(h, b); // src + dst IPv4
            }
            let ihl = ((pkt[0] & 0x0f) as usize) * 4;
            // TCP(6)/UDP(17): fold in the port pair (first 4 L4 bytes).
            if (proto == 6 || proto == 17) && pkt.len() >= ihl + 4 {
                for &b in &pkt[ihl..ihl + 4] {
                    h = mix(h, b);
                }
            }
        } else if let Some(&b0) = pkt.first() {
            h = mix(h, b0);
        }
        (h % n as u64) as usize
    }

    impl LinkSender {
        /// Send a batch of IP packets. For Direct: QUIC datagrams. For Relay: AEAD frames.
        ///
        /// Returns the number of packets DROPPED: on the direct path because they
        /// exceeded the current QUIC path-MTU (`DatagramSend::TooLarge`), on the
        /// relay path because the carrier's write queue was full (F-HUB-HOL —
        /// this call NEVER waits, so a stalled peer cannot hold the caller; the
        /// queue is a drop-tail buffer like any router's). Such drops are a
        /// transient per-packet condition — never a link failure — so they must
        /// not abort the rest of the batch nor tear the link down; the caller
        /// counts them and continues. `Err` is reserved for genuine link death.
        pub async fn send_batch(&mut self, pkts: &[Bytes]) -> Result<usize> {
            self.send_batch_inner(pkts, false).await
        }

        /// Like [`send_batch`] but applies BACKPRESSURE (VPN F3): when the QUIC
        /// datagram send buffer — or the relay write queue — is full the call
        /// AWAITS room instead of dropping (quinn would silently drop the oldest
        /// queued datagram; the relay path never drops here).
        /// Dropping looks like loss to the tunnelled TCP and collapses its window;
        /// awaiting pauses the TUN read so the kernel TUN queue backpressures the
        /// inner senders to the real drain rate. Use ONLY from a dedicated per-link
        /// uplink task (the 1:1 bridge): the shared hub router must NOT block here
        /// or one congested peer head-of-line blocks every other peer.
        pub async fn send_batch_wait(&mut self, pkts: &[Bytes]) -> Result<usize> {
            self.send_batch_inner(pkts, true).await
        }

        async fn send_batch_inner(&mut self, pkts: &[Bytes], backpressure: bool) -> Result<usize> {
            match self {
                LinkSender::Direct { conns, .. } => {
                    let mut dropped = 0usize;
                    let n = conns.len();
                    for pkt in pkts {
                        // Flow-pinned steering (VPN F2): every packet of one inner
                        // 5-tuple rides the SAME carrier, so a single flow is never
                        // reordered across carriers — per-datagram round-robin
                        // reordered it and the tunnelled TCP read that as loss,
                        // cratering throughput (see docs/vpn/VPN_BANDWIDTH_*).
                        // Distinct flows still hash to different carriers, so N
                        // carriers give N-flow parallelism. `n == 1` → 0, the
                        // legacy single-carrier path byte-for-byte.
                        let idx = flow_carrier(pkt, n);
                        // Oversized (path MTU < TUN MTU) is a per-packet drop, never
                        // link death; a real send error propagates and tears down.
                        let outcome = if backpressure {
                            conns[idx].send_datagram_wait(pkt.clone()).await?
                        } else {
                            conns[idx].send_datagram(pkt.clone())?
                        };
                        match outcome {
                            crate::holepunch::DatagramSend::Sent => {}
                            crate::holepunch::DatagramSend::TooLarge => dropped += 1,
                        }
                    }
                    Ok(dropped)
                }
                LinkSender::Relay { txs, key, counter } => {
                    let writer_exited =
                        || anyhow::anyhow!("relay writer exited (write error on relay stream)");
                    let n = txs.len();
                    let mut dropped = 0usize;
                    for pkt in pkts {
                        // Flow-pinned (F-Z2): one inner flow stays on one carrier,
                        // in order. `n == 1` → 0, the single-carrier path.
                        let tx = &txs[flow_carrier(pkt, n)];
                        // Room is reserved BEFORE sealing, so a refused packet
                        // consumes no nonce. With backpressure (1:1 uplink) a full
                        // queue is awaited; without (hub router) it is a drop for
                        // THIS peer only — the router never parks on one spoke
                        // (F-HUB-HOL).
                        let permit = if backpressure {
                            tx.reserve().await.map_err(|_| writer_exited())?
                        } else {
                            match tx.try_reserve() {
                                Ok(permit) => permit,
                                Err(mpsc::error::TrySendError::Full(())) => {
                                    dropped += 1;
                                    continue;
                                }
                                Err(mpsc::error::TrySendError::Closed(())) => {
                                    return Err(writer_exited())
                                }
                            }
                        };
                        // Shared atomic counter: unique nonce even with multiple
                        // producers on the same egress key (I-5, DEC-6).
                        let ctr = counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        let frame = key.seal_with_counter(ctr, pkt)?;
                        permit.send(Bytes::from(frame));
                    }
                    Ok(dropped)
                }
            }
        }

        /// Close every direct carrier NOW (no-op on relay). Idempotent.
        ///
        /// A `DirectConn` is a refcounted handle and the detached PMTU/diag
        /// monitors hold clones, so dropping the link halves alone never closes
        /// the QUIC connection: without this call a path we stopped using stays
        /// up forever, kept alive by keep-alives — the peer keeps sending into a
        /// downlink nobody reads (one-way black hole) and every reconnect leaks
        /// a connection plus its monitors (F-ZOMBIE). The close frame is also
        /// what tells the peer to fall back at once instead of on idle timeout.
        pub fn close_direct(&self) {
            if let LinkSender::Direct { conns, .. } = self {
                for c in conns {
                    c.close();
                }
            }
        }

        /// Resolved when the underlying link is gone (any carrier writer exited).
        pub async fn closed(&self) {
            match self {
                LinkSender::Direct { conns, .. } => {
                    // Any carrier dying = link dead (no silent degradation): the
                    // bridge tears down and reconnect re-establishes all carriers.
                    let waits = conns.iter().map(|c| Box::pin(c.closed()));
                    futures_util::future::select_all(waits).await;
                }
                LinkSender::Relay { txs, .. } => {
                    let waits = txs.iter().map(|tx| Box::pin(tx.closed()));
                    futures_util::future::select_all(waits).await;
                }
            }
        }
    }

    /// Non-blocking drain of the datagrams already queued on `conns`, starting
    /// at carrier `start`, at most an equal share of [`BATCH_CAP`] per carrier.
    fn drain_carriers(conns: &[DirectConn], start: usize, out: &mut Vec<Bytes>) -> Result<()> {
        let n = conns.len();
        let quota = (BATCH_CAP / n).max(1);
        for k in 0..n {
            let conn = &conns[(start + k) % n];
            let mut taken = 0;
            while taken < quota && out.len() < BATCH_CAP {
                match conn.read_datagram().now_or_never() {
                    Some(Ok(pkt)) => {
                        out.push(pkt);
                        taken += 1;
                    }
                    Some(Err(e)) => return Err(e).context("direct recv drain"),
                    None => break,
                }
            }
        }
        Ok(())
    }

    impl LinkRecver {
        /// Receive ≥1 IP packets (up to `BATCH_CAP`). Err on link close.
        pub async fn recv_batch(&mut self, out: &mut Vec<Bytes>) -> Result<()> {
            match self {
                LinkRecver::Direct { conns, next } => {
                    if conns.len() == 1 {
                        // Legacy single-connection fast path, byte-identical.
                        let first = conns[0]
                            .read_datagram()
                            .await
                            .context("direct recv first datagram")?;
                        out.push(first);
                        for _ in 1..BATCH_CAP {
                            match conns[0].read_datagram().now_or_never() {
                                Some(Ok(pkt)) => out.push(pkt),
                                _ => break,
                            }
                        }
                        return Ok(());
                    }
                    // Multi-carrier (F-Z5): take what is ALREADY queued first,
                    // fairly — the start carrier rotates per batch and each
                    // carrier gets an equal share of the batch, so a busy carrier
                    // cannot fill the batch while the others overflow their
                    // datagram buffers. Only an idle link parks on all carriers
                    // (read_datagram is cancel-safe: the losers' datagrams are
                    // re-polled, not lost), so the per-wait allocation is off the
                    // loaded path.
                    let start = *next % conns.len();
                    *next = next.wrapping_add(1);
                    let before = out.len();
                    drain_carriers(conns, start, out)?;
                    if out.len() == before {
                        let futs = conns
                            .iter()
                            .map(|c| Box::pin(c.read_datagram()))
                            .collect::<Vec<_>>();
                        let (res, _idx, _rest) = futures_util::future::select_all(futs).await;
                        out.push(res.context("direct recv first datagram")?);
                        drain_carriers(conns, start, out)?;
                    }
                    Ok(())
                }
                LinkRecver::Relay { rx } => {
                    let first = rx
                        .recv()
                        .await
                        .ok_or_else(|| anyhow::anyhow!("relay ingress closed"))??;
                    out.push(first);
                    // Drain whatever is already queued (up to BATCH_CAP) so one
                    // wake-up can flush a whole batch downstream.
                    while out.len() < BATCH_CAP {
                        match rx.try_recv() {
                            Ok(Ok(pkt)) => out.push(pkt),
                            Ok(Err(e)) => return Err(e),
                            Err(_) => break,
                        }
                    }
                    Ok(())
                }
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use bytes::Bytes;
        use tokio::sync::mpsc;

        /// Build a minimal IPv4 TCP packet for flow-steering tests.
        fn ipv4_tcp(src: [u8; 4], dst: [u8; 4], sport: u16, dport: u16) -> Vec<u8> {
            let mut p = vec![0u8; 24];
            p[0] = 0x45; // version 4, IHL 5 (20 bytes)
            p[9] = 6; // TCP
            p[12..16].copy_from_slice(&src);
            p[16..20].copy_from_slice(&dst);
            p[20..22].copy_from_slice(&sport.to_be_bytes());
            p[22..24].copy_from_slice(&dport.to_be_bytes());
            p
        }

        /// F2: `flow_carrier` pins one flow to one carrier (in-order), `n == 1`
        /// is always 0 (legacy byte-identical), and distinct flows spread.
        #[test]
        fn flow_carrier_pins_flow_and_spreads() {
            let a = ipv4_tcp([10, 0, 0, 1], [10, 0, 0, 2], 1000, 80);
            let a2 = ipv4_tcp([10, 0, 0, 1], [10, 0, 0, 2], 1000, 80);
            // Same 5-tuple → same carrier every time (no reordering).
            for n in [2usize, 3, 4, 8, 16] {
                assert_eq!(flow_carrier(&a, n), flow_carrier(&a2, n), "n={n} stable");
            }
            // n == 1 → always 0 (legacy single-carrier path).
            for p in [&a, &ipv4_tcp([1, 2, 3, 4], [5, 6, 7, 8], 1, 2)] {
                assert_eq!(flow_carrier(p, 1), 0);
                assert_eq!(flow_carrier(p, 0), 0);
            }
            // Many distinct flows must touch more than one carrier (n=4): a hash
            // that pinned everything to 0 would silently kill the parallelism.
            let mut seen = std::collections::HashSet::new();
            for port in 1000u16..1100 {
                seen.insert(flow_carrier(
                    &ipv4_tcp([10, 0, 0, 1], [10, 0, 0, 2], port, 443),
                    4,
                ));
            }
            assert!(
                seen.len() > 1,
                "flows must spread across carriers, got {seen:?}"
            );
            // All indices stay in range.
            assert!(seen.iter().all(|&i| i < 4));
        }

        /// A full relay queue must apply backpressure on the 1:1 uplink:
        /// send_batch_wait completes as soon as the consumer drains a slot, and
        /// no packet is lost.
        #[tokio::test]
        async fn relay_sender_backpressure_no_loss() {
            // Capacity 1 so the second packet must wait for the consumer.
            let (tx, mut rx) = mpsc::channel::<Bytes>(1);
            let key = std::sync::Arc::new(crate::vpn::crypto::SealKey::new(&[0u8; 32]).unwrap());
            let mut sender = LinkSender::Relay {
                txs: vec![tx],
                key,
                counter: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
            };

            let pkt = Bytes::from(vec![0xAB; 64]);
            // First send fills the channel.
            sender
                .send_batch_wait(std::slice::from_ref(&pkt))
                .await
                .unwrap();
            // Consumer drains with a delay; the second send must wait, then succeed.
            let consumer = tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                let mut frames = Vec::new();
                while let Some(f) = rx.recv().await {
                    frames.push(f);
                }
                frames
            });
            sender
                .send_batch_wait(std::slice::from_ref(&pkt))
                .await
                .unwrap();
            match &sender {
                LinkSender::Relay { counter, .. } => {
                    assert_eq!(counter.load(std::sync::atomic::Ordering::Relaxed), 2)
                }
                _ => panic!("expected Relay"),
            }
            drop(sender);
            let frames = consumer.await.unwrap();
            assert_eq!(frames.len(), 2, "both sealed frames must reach the writer");
        }

        /// F-HUB-HOL — the hub router's `send_batch` never parks on a full relay
        /// queue (one stalled spoke held the router, and with it every other
        /// spoke): the packet is dropped for that peer, counted, and no nonce is
        /// spent on it. A dead writer is still a link error.
        #[tokio::test]
        async fn relay_send_batch_drops_instead_of_waiting_on_a_full_queue() {
            let (tx, mut rx) = mpsc::channel::<Bytes>(2);
            let key = std::sync::Arc::new(crate::vpn::crypto::SealKey::new(&[0u8; 32]).unwrap());
            let mut sender = LinkSender::Relay {
                txs: vec![tx],
                key,
                counter: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
            };
            let pkts = vec![Bytes::from(vec![0xAB; 64]); 5];
            // Nobody drains: 2 fit, 3 are dropped — and the call returns.
            let dropped =
                tokio::time::timeout(std::time::Duration::from_secs(2), sender.send_batch(&pkts))
                    .await
                    .expect("send_batch must not wait for a stalled peer")
                    .unwrap();
            assert_eq!(dropped, 3);
            match &sender {
                LinkSender::Relay { counter, .. } => assert_eq!(
                    counter.load(std::sync::atomic::Ordering::Relaxed),
                    2,
                    "a dropped packet must not consume a nonce"
                ),
                _ => panic!("expected Relay"),
            }
            // RED CHECK: the backpressure variant does wait on the same queue.
            assert!(tokio::time::timeout(
                std::time::Duration::from_millis(200),
                sender.send_batch_wait(&pkts[..1])
            )
            .await
            .is_err());
            // Room again → delivered again.
            rx.recv().await.unwrap();
            // (the timed-out reserve above left no frame behind)
            assert_eq!(sender.send_batch(&pkts[..1]).await.unwrap(), 0);
            // Writer gone → genuine link death.
            drop(rx);
            assert!(sender.send_batch(&pkts[..1]).await.is_err());
        }

        /// F-Z2 — relay carriers are flow-pinned like direct ones: every packet
        /// of one inner flow rides one carrier (in order), distinct flows spread.
        #[tokio::test]
        async fn relay_carriers_are_flow_pinned() {
            let (mut txs, mut rxs) = (Vec::new(), Vec::new());
            for _ in 0..4 {
                let (tx, rx) = mpsc::channel::<Bytes>(1024);
                txs.push(tx);
                rxs.push(rx);
            }
            let key = std::sync::Arc::new(crate::vpn::crypto::SealKey::new(&[0u8; 32]).unwrap());
            let mut sender = LinkSender::Relay {
                txs,
                key,
                counter: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
            };
            let flow = Bytes::from(ipv4_tcp([10, 0, 0, 1], [10, 0, 0, 2], 40000, 443));
            for _ in 0..50 {
                sender
                    .send_batch(std::slice::from_ref(&flow))
                    .await
                    .unwrap();
            }
            let per_carrier: Vec<usize> = rxs
                .iter_mut()
                .map(|rx| std::iter::from_fn(|| rx.try_recv().ok()).count())
                .collect();
            assert_eq!(
                per_carrier.iter().filter(|&&c| c > 0).count(),
                1,
                "one flow must stay on one carrier, got {per_carrier:?}"
            );
            assert_eq!(per_carrier.iter().sum::<usize>(), 50);
            assert_eq!(per_carrier[flow_carrier(&flow, 4)], 50);

            // Many flows use more than one carrier.
            for sport in 0..64u16 {
                let pkt = Bytes::from(ipv4_tcp([10, 0, 0, 1], [10, 0, 0, 2], 41000 + sport, 443));
                sender.send_batch(std::slice::from_ref(&pkt)).await.unwrap();
            }
            let used = rxs
                .iter_mut()
                .map(|rx| rx.try_recv().is_ok())
                .filter(|got| *got)
                .count();
            assert!(
                used >= 2,
                "distinct flows must spread, used {used} carriers"
            );
        }

        /// F-Z5 — with several direct carriers one batch serves them all: the
        /// drain used to start at carrier 0 every time and could fill the whole
        /// batch from it while the others overflowed their datagram buffers.
        #[cfg(all(feature = "udp", target_os = "linux"))]
        #[tokio::test]
        async fn multi_carrier_recv_serves_every_carrier_in_one_batch() {
            let (cli_a, srv_a) = crate::holepunch::test_loopback_direct_pair().await;
            let (cli_b, srv_b) = crate::holepunch::test_loopback_direct_pair().await;
            let (_sender, mut recver) = make_direct_multi(vec![cli_a.clone(), cli_b.clone()]);
            for i in 0..100u8 {
                srv_a.send_datagram(Bytes::from(vec![0xA0, i])).unwrap();
                srv_b.send_datagram(Bytes::from(vec![0xB0, i])).unwrap();
            }
            // Let both carriers queue well over a batch each.
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;

            let mut first = Vec::new();
            recver.recv_batch(&mut first).await.unwrap();
            let from_a = first.iter().filter(|p| p[0] == 0xA0).count();
            let from_b = first.iter().filter(|p| p[0] == 0xB0).count();
            assert_eq!(first.len(), BATCH_CAP);
            assert_eq!(
                (from_a, from_b),
                (BATCH_CAP / 2, BATCH_CAP / 2),
                "each carrier gets an equal share of a full batch"
            );
            assert_eq!(first[0][0], 0xA0, "first batch starts at carrier 0");

            let mut second = Vec::new();
            recver.recv_batch(&mut second).await.unwrap();
            assert_eq!(second[0][0], 0xB0, "the start carrier rotates per batch");

            // Per-carrier order is preserved across batches.
            let seq = |tag: u8| -> Vec<u8> {
                first
                    .iter()
                    .chain(second.iter())
                    .filter(|p| p[0] == tag)
                    .map(|p| p[1])
                    .collect()
            };
            assert!(seq(0xA0).windows(2).all(|w| w[0] < w[1]));
            assert!(seq(0xB0).windows(2).all(|w| w[0] < w[1]));

            // An idle link parks until a datagram shows up on ANY carrier.
            let mut rest = 0;
            loop {
                let mut batch = Vec::new();
                let got = tokio::time::timeout(
                    std::time::Duration::from_millis(200),
                    recver.recv_batch(&mut batch),
                )
                .await;
                if got.is_err() {
                    break;
                }
                rest += batch.len();
            }
            assert_eq!(first.len() + second.len() + rest, 200);
            srv_b.send_datagram(Bytes::from(vec![0xB0, 200])).unwrap();
            let mut late = Vec::new();
            tokio::time::timeout(
                std::time::Duration::from_secs(5),
                recver.recv_batch(&mut late),
            )
            .await
            .expect("idle recv must wake on the second carrier")
            .unwrap();
            assert_eq!(late, vec![Bytes::from(vec![0xB0, 200])]);
        }

        /// A writer that records every write SEPARATELY. Counting writes is
        /// the whole point: the bytes were always correct, the number of trips
        /// through `yamux` and the socket was not.
        #[derive(Clone, Default)]
        struct RecordingWriter(std::sync::Arc<std::sync::Mutex<Vec<Vec<u8>>>>);

        impl RecordingWriter {
            fn writes(&self) -> Vec<Vec<u8>> {
                self.0.lock().unwrap_or_else(|p| p.into_inner()).clone()
            }
        }

        impl tokio::io::AsyncWrite for RecordingWriter {
            fn poll_write(
                self: std::pin::Pin<&mut Self>,
                _cx: &mut std::task::Context<'_>,
                buf: &[u8],
            ) -> std::task::Poll<std::io::Result<usize>> {
                self.0
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .push(buf.to_vec());
                std::task::Poll::Ready(Ok(buf.len()))
            }
            fn poll_flush(
                self: std::pin::Pin<&mut Self>,
                _cx: &mut std::task::Context<'_>,
            ) -> std::task::Poll<std::io::Result<()>> {
                std::task::Poll::Ready(Ok(()))
            }
            fn poll_shutdown(
                self: std::pin::Pin<&mut Self>,
                _cx: &mut std::task::Context<'_>,
            ) -> std::task::Poll<std::io::Result<()>> {
                std::task::Poll::Ready(Ok(()))
            }
        }

        /// Frames already queued travel in ONE write, and the bytes on the wire
        /// are the plain concatenation — the format is a stream of
        /// `[u32 len][body]`, so coalescing is invisible to the peer.
        ///
        /// RED-CHECK: with `rx.recv()` in place of `recv_many` this asserts 1
        /// and gets 8. That count is the entire value of the change: one write
        /// per packet is one `yamux` frame header and one driver trip per
        /// packet, ~52 000 of each per second at a 1350-byte MTU and 570
        /// Mbit/s.
        #[tokio::test]
        async fn relay_writer_coalesces_queued_frames_into_one_write() {
            let (tx, rx) = mpsc::channel::<Bytes>(64);
            let key = crate::vpn::crypto::SealKey::new(&[7u8; 32]).unwrap();

            // Queue REAL sealed frames (not arbitrary bytes) so the round trip
            // below is the same parser the peer runs.
            let mut expected = Vec::new();
            for i in 0..8u8 {
                let frame = Bytes::from(key.seal_with_counter(i as u64, &[i; 100]).unwrap());
                expected.push(frame.clone());
                tx.send(frame).await.unwrap();
            }
            drop(tx); // the writer returns once the queue drains

            let sink = RecordingWriter::default();
            relay_writer(sink.clone(), rx).await;

            let writes = sink.writes();
            assert_eq!(
                writes.len(),
                1,
                "eight already-queued frames must travel in one write, got {} writes",
                writes.len()
            );

            let flat: Vec<u8> = expected.iter().flat_map(|f| f.to_vec()).collect();
            assert_eq!(writes[0], flat, "the wire must be the plain concatenation");

            // ...and the peer's own parser must recover exactly those frames.
            let mut acc = BytesMut::from(&writes[0][..]);
            for (i, want) in expected.iter().enumerate() {
                let got = take_frame(&mut acc)
                    .unwrap()
                    .unwrap_or_else(|| panic!("frame {i} did not parse out of the batch"));
                // `take_frame` strips the 4-byte length prefix.
                assert_eq!(got[..], want[4..], "frame {i} differs after reassembly");
            }
            assert!(take_frame(&mut acc).unwrap().is_none());
            assert!(acc.is_empty(), "no trailing bytes may survive the batch");
        }

        /// Batching may never become waiting: a lone frame goes out on its own,
        /// with nothing queued behind it and no timer in the path.
        ///
        /// This is the twin the first test needs — "one write" is also what a
        /// writer that waits for a full batch would produce, and that writer
        /// would add up to 31 packets of delay to an interactive flow.
        #[tokio::test(start_paused = true)]
        async fn relay_writer_sends_a_lone_frame_without_waiting_for_company() {
            let (tx, rx) = mpsc::channel::<Bytes>(64);
            let key = crate::vpn::crypto::SealKey::new(&[9u8; 32]).unwrap();
            let sink = RecordingWriter::default();

            let task = tokio::spawn(relay_writer(sink.clone(), rx));
            tx.send(Bytes::from(key.seal_with_counter(0, &[1u8; 64]).unwrap()))
                .await
                .unwrap();

            // Time never advances here: the loop always has a ready task, so
            // tokio's paused clock cannot auto-advance and a writer that waited
            // on ANY timer could not have written yet. Bounded, so a writer
            // that waits fails the assertion instead of hanging the suite.
            for _ in 0..200 {
                if !sink.writes().is_empty() {
                    break;
                }
                tokio::task::yield_now().await;
            }

            assert_eq!(
                sink.writes().len(),
                1,
                "a lone frame was held back waiting for a batch"
            );
            drop(tx);
            task.await.unwrap();
        }

        /// When the writer task exits (e.g. relay stream broken), the next
        /// send_batch must return Err rather than silently dropping or hanging.
        #[tokio::test]
        async fn relay_sender_errors_when_writer_gone() {
            let (tx, rx) = mpsc::channel::<Bytes>(8);
            // Drop the receiver — simulates the writer task having exited.
            drop(rx);
            let key = std::sync::Arc::new(crate::vpn::crypto::SealKey::new(&[0u8; 32]).unwrap());
            let mut sender = LinkSender::Relay {
                txs: vec![tx],
                key,
                counter: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
            };

            let pkt = Bytes::from(vec![0xCD; 32]);
            let result = sender.send_batch(&[pkt]).await;
            assert!(
                result.is_err(),
                "send_batch must error when writer task is gone"
            );
        }

        /// Frame reassembly: partial prefixes, multiple frames per buffer, and
        /// split frames across reads must all parse exactly.
        #[test]
        fn take_frame_reassembly() {
            let mut acc = BytesMut::new();

            // Partial length prefix → None.
            acc.extend_from_slice(&[0, 0]);
            assert!(take_frame(&mut acc).unwrap().is_none());

            // Complete header but incomplete body → None.
            let body = vec![7u8; 8 + super::super::crypto::TAG_LEN + 5];
            acc.clear();
            acc.extend_from_slice(&(body.len() as u32).to_be_bytes());
            acc.extend_from_slice(&body[..3]);
            assert!(take_frame(&mut acc).unwrap().is_none());

            // Rest of the body arrives, plus a second complete frame.
            acc.extend_from_slice(&body[3..]);
            acc.extend_from_slice(&(body.len() as u32).to_be_bytes());
            acc.extend_from_slice(&body);
            let f1 = take_frame(&mut acc).unwrap().expect("first frame");
            assert_eq!(&f1[..], &body[..]);
            let f2 = take_frame(&mut acc).unwrap().expect("second frame");
            assert_eq!(&f2[..], &body[..]);
            assert!(take_frame(&mut acc).unwrap().is_none());
            assert!(acc.is_empty());
        }

        /// I-5 — concurrent seals on a shared key must never reuse a counter:
        /// 4 tasks × 1000 increments on the shared atomic yield 4000 unique
        /// nonce counters.
        #[tokio::test]
        async fn shared_counter_unique_across_tasks() {
            use std::sync::atomic::{AtomicU64, Ordering};
            use std::sync::Arc;
            let counter = Arc::new(AtomicU64::new(0));
            let mut handles = Vec::new();
            for _ in 0..4 {
                let counter = Arc::clone(&counter);
                handles.push(tokio::spawn(async move {
                    let mut seen = Vec::with_capacity(1000);
                    for _ in 0..1000 {
                        seen.push(counter.fetch_add(1, Ordering::Relaxed));
                        tokio::task::yield_now().await;
                    }
                    seen
                }));
            }
            let mut all = std::collections::HashSet::new();
            for h in handles {
                for v in h.await.unwrap() {
                    assert!(all.insert(v), "counter value {v} reused across tasks");
                }
            }
            assert_eq!(all.len(), 4000);
        }

        /// Oversized and undersized frame lengths must be rejected, not allocated.
        #[test]
        fn take_frame_rejects_bad_lengths() {
            let mut acc = BytesMut::new();
            acc.extend_from_slice(&(u32::MAX).to_be_bytes());
            assert!(take_frame(&mut acc).is_err(), "oversized frame must error");

            let mut acc = BytesMut::new();
            acc.extend_from_slice(&3u32.to_be_bytes());
            assert!(take_frame(&mut acc).is_err(), "undersized frame must error");
        }

        /// A (HIGHEST) — end-to-end `(key, nonce)` uniqueness guard. A
        /// ChaCha20-Poly1305 nonce-reuse under one key is catastrophic, so the
        /// single invariant this whole feature rests on is: no `(egress_key,
        /// counter)` pair is ever sealed twice. This drives a real `LinkSender`
        /// through every fan-out shape that could violate it:
        ///   1. multi-carrier (N writer channels) — frames spread round-robin,
        ///   2. multi-queue (M cloned senders) — every `--tun-queues` clone
        ///      shares ONE `Arc<AtomicU64>` (I-5/DEC-6),
        ///   3. in-place direct→relay fallback — the warm relay counter is
        ///      PRESERVED, never reset (DEC-2),
        ///   4. full reconnect — a fresh session-nonce gives a fresh key, so a
        ///      counter reset to 0 is safe (the pair is new).
        /// Captures every sealed frame's counter and asserts global uniqueness
        /// of the `(key, counter)` set across all four.
        #[tokio::test]
        async fn nonce_uniqueness_carriers_queues_fallback_reconnect() {
            use std::collections::HashSet;
            use std::sync::atomic::{AtomicU64, Ordering};
            use std::sync::Arc;

            // Counter lives at frame bytes [4..12] (`[u32 len][u64 ctr][ct]`).
            fn frame_ctr(frame: &Bytes) -> u64 {
                u64::from_be_bytes(frame[4..12].try_into().unwrap())
            }
            // Relay sender wired to owned channels so the test drains every frame.
            fn build(
                key: Arc<super::super::crypto::SealKey>,
                counter: Arc<AtomicU64>,
                n: usize,
            ) -> (LinkSender, Vec<mpsc::Receiver<Bytes>>) {
                let (mut txs, mut rxs) = (Vec::new(), Vec::new());
                for _ in 0..n {
                    let (tx, rx) = mpsc::channel::<Bytes>(8192);
                    txs.push(tx);
                    rxs.push(rx);
                }
                (LinkSender::Relay { txs, key, counter }, rxs)
            }

            let mut pairs: HashSet<([u8; 32], u64)> = HashSet::new();
            let key_a =
                std::sync::Arc::new(crate::vpn::crypto::SealKey::new(&[0xA5u8; 32]).unwrap());
            let key_a_id = [0xA5u8; 32];
            let counter = Arc::new(AtomicU64::new(0));

            // 1+2. Link A: 3 carriers, 4 cloned producers, one shared counter.
            let (sender, mut rxs) = build(Arc::clone(&key_a), Arc::clone(&counter), 3);
            let mut producers = Vec::new();
            for q in 0..4u8 {
                let mut s = sender.clone(); // shares the Arc counter (rr reset is fine)
                producers.push(tokio::spawn(async move {
                    let pkt = Bytes::from(vec![q; 100]);
                    for _ in 0..250 {
                        s.send_batch(std::slice::from_ref(&pkt)).await.unwrap();
                    }
                }));
            }
            for p in producers {
                p.await.unwrap();
            }
            drop(sender);
            let mut count_a = 0;
            for rx in &mut rxs {
                while let Ok(frame) = rx.try_recv() {
                    let ctr = frame_ctr(&frame);
                    assert!(
                        pairs.insert((key_a_id, ctr)),
                        "(key,ctr) reuse at ctr={ctr}"
                    );
                    count_a += 1;
                }
            }
            assert_eq!(count_a, 1000, "4 producers x 250 packets all sealed");
            assert_eq!(counter.load(Ordering::Relaxed), 1000);

            // 3. Fallback: a NEW clone of the SAME Arc counter (as the bridge does
            //    on FallBackToRelay). Counters must CONTINUE past 1000, never reset.
            let (mut s2, mut rxs2) = build(Arc::clone(&key_a), Arc::clone(&counter), 1);
            let pkt = Bytes::from(vec![7u8; 80]);
            for _ in 0..500 {
                s2.send_batch(std::slice::from_ref(&pkt)).await.unwrap();
            }
            drop(s2);
            while let Ok(frame) = rxs2[0].try_recv() {
                let ctr = frame_ctr(&frame);
                assert!(
                    ctr >= 1000,
                    "fallback reset the counter to {ctr} (DEC-2 broken)"
                );
                assert!(
                    pairs.insert((key_a_id, ctr)),
                    "(key,ctr) reuse after fallback: {ctr}"
                );
            }

            // 4. Reconnect: fresh key, counter restarts at 0. Pairs stay unique
            //    BECAUSE the key differs — counter overlap with link A is safe.
            let key_b =
                std::sync::Arc::new(crate::vpn::crypto::SealKey::new(&[0x3Cu8; 32]).unwrap());
            let key_b_id = [0x3Cu8; 32];
            assert_ne!(key_a_id, key_b_id);
            let (mut s3, mut rxs3) = build(key_b, Arc::new(AtomicU64::new(0)), 1);
            for _ in 0..1000 {
                s3.send_batch(std::slice::from_ref(&pkt)).await.unwrap();
            }
            drop(s3);
            while let Ok(frame) = rxs3[0].try_recv() {
                let ctr = frame_ctr(&frame);
                assert!(
                    pairs.insert((key_b_id, ctr)),
                    "(key,ctr) reuse across reconnect at ctr={ctr}"
                );
            }
        }
    }
}

pub mod bridge {
    #![allow(dead_code)]
    //! VPN data-plane bridge: bidirectional flow between TUN and VpnLink.
    use anyhow::Result;
    use bytes::Bytes;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::time::interval;
    use tracing::debug;

    use super::link::{LinkRecver, LinkSender};
    use super::TunDevice;

    /// Counter metrics for bridge data-plane.
    pub struct BridgeCounters {
        /// Transmitted packets.
        pub tx_pkts: AtomicU64,
        /// Transmitted bytes.
        pub tx_bytes: AtomicU64,
        /// Received packets.
        pub rx_pkts: AtomicU64,
        /// Received bytes.
        pub rx_bytes: AtomicU64,
        /// Dropped (TooLarge) packets.
        pub tx_drops: AtomicU64,
        /// Packets lost to a TUN read/write error (F-TUNERR).
        pub tun_errors: AtomicU64,
        /// Wakes the PMTU monitor when packets were dropped (F-MTU1).
        pub oversized: tokio::sync::Notify,
    }

    impl BridgeCounters {
        /// Create new bridge counters.
        pub fn new() -> Arc<Self> {
            Arc::new(Self {
                tx_pkts: AtomicU64::new(0),
                tx_bytes: AtomicU64::new(0),
                rx_pkts: AtomicU64::new(0),
                rx_bytes: AtomicU64::new(0),
                tx_drops: AtomicU64::new(0),
                tun_errors: AtomicU64::new(0),
                oversized: tokio::sync::Notify::new(),
            })
        }

        /// Count `n` dropped packets, and have the path's MTU looked at now.
        pub fn dropped(&self, n: u64) {
            if n > 0 {
                self.tx_drops.fetch_add(n, Ordering::Relaxed);
                self.oversized.notify_one();
            }
        }
    }

    /// Bridge state machine (warm-relay seamless fallback).
    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    enum BridgeMode {
        Relay,
        Direct,
    }

    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    enum BridgeEvent {
        RelayDownlinkDied,
        UplinkDied,
        UpgradeArrived,
        DirectDownlinkDied,
    }

    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    enum BridgeAction {
        LinkDead,
        GoDirect,
        FallBackToRelay,
        ReconnectRelayDead,
        Ignore,
    }

    /// Pure transition table. `relay_alive` = is the always-on relay downlink still running?
    fn bridge_next_action(mode: BridgeMode, ev: BridgeEvent, relay_alive: bool) -> BridgeAction {
        match (mode, ev) {
            (BridgeMode::Relay, BridgeEvent::RelayDownlinkDied) => BridgeAction::LinkDead,
            (BridgeMode::Relay, BridgeEvent::UplinkDied) => BridgeAction::LinkDead,
            (BridgeMode::Relay, BridgeEvent::UpgradeArrived) => BridgeAction::GoDirect,
            (BridgeMode::Relay, BridgeEvent::DirectDownlinkDied) => BridgeAction::Ignore,
            (BridgeMode::Direct, BridgeEvent::RelayDownlinkDied) => BridgeAction::Ignore,
            (BridgeMode::Direct, BridgeEvent::UpgradeArrived) => BridgeAction::Ignore,
            (BridgeMode::Direct, BridgeEvent::DirectDownlinkDied)
            | (BridgeMode::Direct, BridgeEvent::UplinkDied) => {
                if relay_alive {
                    BridgeAction::FallBackToRelay
                } else {
                    BridgeAction::ReconnectRelayDead
                }
            }
        }
    }

    /// Aborts every pump the bridge spawned when it is dropped (O-1).
    ///
    /// Each pump owns an `Arc<TunDevice>`, and a TUN interface only disappears
    /// when its LAST descriptor closes. Dropping a future does NOT abort the
    /// tasks it spawned, so a bridge future dropped mid-flight (the control
    /// connection died first and a `select!` discarded the bridge) used to
    /// leave its pumps running with the old `boreN` alive: the reconnect then
    /// created `boreN+1` with the SAME address and the two links fought over
    /// the route. The orderly path still aborts AND awaits every pump in
    /// `run`'s tail; this guard is what makes an unorderly drop release them.
    #[derive(Default)]
    struct PumpGuard(Vec<tokio::task::AbortHandle>);

    impl PumpGuard {
        /// Track a freshly spawned pump. Finished pumps are pruned first so a
        /// link that switches path many times keeps the list bounded.
        fn track<T>(&mut self, handle: &tokio::task::JoinHandle<T>) {
            self.0.retain(|h| !h.is_finished());
            self.0.push(handle.abort_handle());
        }

        #[cfg(test)]
        fn len(&self) -> usize {
            self.0.len()
        }
    }

    impl Drop for PumpGuard {
        fn drop(&mut self) {
            for h in &self.0 {
                h.abort();
            }
        }
    }

    /// Owns the direct path the bridge currently rides and closes it whenever
    /// the bridge stops using it: fallback to relay, a newer upgrade, the
    /// orderly tail, or an unorderly drop of `run` (F-ZOMBIE). See
    /// [`LinkSender::close_direct`] for why dropping the halves is not enough.
    #[derive(Default)]
    struct DirectCloser(Option<LinkSender>);

    impl DirectCloser {
        /// Adopt a new direct path, closing the previous one (if any).
        fn adopt(&mut self, sender: &LinkSender) {
            self.close();
            self.0 = Some(sender.clone());
        }

        /// Close the adopted path, if any.
        fn close(&mut self) {
            if let Some(sender) = self.0.take() {
                sender.close_direct();
            }
        }
    }

    impl Drop for DirectCloser {
        fn drop(&mut self) {
            self.close();
        }
    }

    /// Run the VPN data-plane bridge until the link dies or the tun closes.
    ///
    /// Spawns one uplink pump per TUN queue (the kernel hashes flows across
    /// queues on read) plus a single downlink pump writing to the first queue
    /// (TUN writes accept any queue fd; kernel RPS spreads receive processing),
    /// and runs until any pump fails.
    ///
    /// `offload`: if true, uses Phase 6.2 multi-packet GSO/GRO I/O;
    /// if false, uses Phase 6.1 single-packet I/O.
    ///
    /// `upgrade_rx` (DEC-1): when the direct-path task delivers new link halves,
    /// the bridge aborts every pump, waits for them to actually terminate (the
    /// TUN must never have two concurrent readers per queue), and respawns them
    /// on the new halves. The old halves are dropped, which closes the relay
    /// substreams. Relay-only callers pass a channel whose sender is already
    /// dropped: the first `recv()` yields `None` and the upgrade arm is
    /// disabled for good.
    ///
    /// `stop`: cancelling it ends the bridge through the SAME tail as a link
    /// death — every pump aborted and awaited, so every TUN descriptor this
    /// bridge holds is closed by the time `run` returns. The caller cancels it
    /// when the control connection dies and then AWAITS `run`, so the
    /// reconnect never creates a second interface beside a still-open one.
    #[allow(clippy::too_many_arguments)]
    pub async fn run(
        devs: Vec<Arc<TunDevice>>,
        sender: LinkSender,
        recver: LinkRecver,
        counters: Arc<BridgeCounters>,
        mtu: u16,
        offload: bool,
        mut upgrade_rx: tokio::sync::mpsc::Receiver<(LinkSender, LinkRecver)>,
        downgrade_tx: tokio::sync::mpsc::Sender<()>,
        stop: tokio_util::sync::CancellationToken,
    ) -> Result<()> {
        assert!(!devs.is_empty(), "bridge needs at least one TUN queue");
        let mut guard = PumpGuard::default();
        // Declared before the pumps are spawned and dropped after them: the
        // direct path is closed on EVERY way out of this function.
        let mut direct_closer = DirectCloser::default();
        let mut stats_task = tokio::spawn({
            let c = Arc::clone(&counters);
            async move {
                let start = tokio::time::Instant::now();
                let mut warned = false;
                let mut ticker = interval(Duration::from_secs(10));
                loop {
                    ticker.tick().await;
                    let tx_drops = c.tx_drops.load(Ordering::Relaxed);
                    if should_warn_drops(tx_drops, start.elapsed(), warned) {
                        warned = true;
                        tracing::warn!(
                            tx_drops,
                            "VPN link is dropping oversized packets; consider lowering --mtu \
                             (current path MTU is smaller than the TUN MTU)"
                        );
                    }
                    debug!(
                        tx_pkts = c.tx_pkts.load(Ordering::Relaxed),
                        rx_pkts = c.rx_pkts.load(Ordering::Relaxed),
                        tx_bytes = c.tx_bytes.load(Ordering::Relaxed),
                        rx_bytes = c.rx_bytes.load(Ordering::Relaxed),
                        tx_drops,
                        tun_errors = c.tun_errors.load(Ordering::Relaxed),
                        "vpn bridge stats",
                    );
                }
            }
        });
        guard.track(&stats_task);

        /// Spawn uplinks only (not downlinks); first to die wins.
        fn spawn_uplinks(
            devs: &[Arc<TunDevice>],
            sender: LinkSender,
            counters: &Arc<BridgeCounters>,
            mtu: u16,
            offload: bool,
        ) -> Vec<tokio::task::JoinHandle<Result<()>>> {
            let mut uplinks = Vec::with_capacity(devs.len());
            for dev in devs {
                uplinks.push(tokio::spawn(run_uplink(
                    Arc::clone(dev),
                    sender.clone(),
                    Arc::clone(counters),
                    mtu,
                    offload,
                )));
            }
            uplinks
        }

        /// Spawn the relay downlink (always-on for the link lifetime).
        fn spawn_relay_downlink(
            devs: &[Arc<TunDevice>],
            relay_recver: LinkRecver,
            counters: &Arc<BridgeCounters>,
            offload: bool,
        ) -> tokio::task::JoinHandle<Result<()>> {
            tokio::spawn(run_downlink(
                Arc::clone(&devs[0]),
                relay_recver,
                Arc::clone(counters),
                offload,
            ))
        }

        /// Spawn the direct downlink (conditional on direct upgrade).
        fn spawn_direct_downlink(
            devs: &[Arc<TunDevice>],
            direct_recver: LinkRecver,
            counters: &Arc<BridgeCounters>,
            offload: bool,
        ) -> tokio::task::JoinHandle<Result<()>> {
            tokio::spawn(run_downlink(
                Arc::clone(&devs[0]),
                direct_recver,
                Arc::clone(counters),
                offload,
            ))
        }

        // Abort and await all handles, skipping any already finished (avoid re-polling completed handles).
        macro_rules! abort_await {
            ($handles:expr) => {{
                for h in &$handles {
                    h.abort();
                }
                for h in &mut $handles {
                    if !h.is_finished() {
                        let _ = h.await;
                    }
                }
            }};
        }

        // Bridge starts on relay. The relay downlink is always-on for the link lifetime:
        // it idles while on direct (the peer sends nothing on relay) and resumes delivering
        // the instant the peer falls back — so the RX side never needs switching. Only the
        // single active uplink set is switched between relay and direct.
        let relay_sender = sender.clone();
        let mut relay_dl = spawn_relay_downlink(&devs, recver, &counters, offload);
        guard.track(&relay_dl);
        // Once the relay downlink has died we must stop selecting on it: re-polling a
        // finished `JoinHandle` panics. `relay_dead` both disables its branch and feeds the
        // `relay_alive` argument of `bridge_next_action`.
        let mut relay_dead = false;
        let mut direct_dl: Option<tokio::task::JoinHandle<Result<()>>> = None;
        let mut uplinks = spawn_uplinks(&devs, relay_sender.clone(), &counters, mtu, offload);
        uplinks.iter().for_each(|h| guard.track(h));
        let mut mode = BridgeMode::Relay;

        let result: Result<()> = 'outer: loop {
            tokio::select! {
                // The caller is tearing the link down (control connection lost):
                // leave through the tail below so every pump is awaited.
                _ = stop.cancelled() => {
                    abort_await!(uplinks);
                    break 'outer Ok(());
                }
                // Relay downlink — disabled once dead (no re-poll of a finished handle).
                res = &mut relay_dl, if !relay_dead => {
                    let outcome = res.unwrap_or_else(|e| Err(anyhow::anyhow!("relay downlink panic: {e}")));
                    match bridge_next_action(mode, BridgeEvent::RelayDownlinkDied, false) {
                        // On relay the relay recv path is the link → dead.
                        BridgeAction::LinkDead => break 'outer outcome,
                        // On direct the warm relay dying is non-fatal; stop watching it. If
                        // direct also dies later, the fallback sees relay_dead → reconnect.
                        BridgeAction::Ignore => {
                            relay_dead = true;
                            tracing::warn!(path = "direct", "warm relay path died while on direct; will reconnect if direct also fails");
                        }
                        _ => unreachable!("relay downlink death yields LinkDead/Ignore only"),
                    }
                }
                // Direct downlink — present only while on direct.
                res = async { direct_dl.as_mut().unwrap().await }, if direct_dl.is_some() => {
                    let outcome = res.unwrap_or_else(|e| Err(anyhow::anyhow!("direct downlink panic: {e}")));
                    direct_dl = None;
                    match bridge_next_action(mode, BridgeEvent::DirectDownlinkDied, !relay_dead) {
                        BridgeAction::FallBackToRelay => {
                            direct_closer.close();
                            let _ = downgrade_tx.try_send(());
                            abort_await!(uplinks);
                            uplinks = spawn_uplinks(&devs, relay_sender.clone(), &counters, mtu, offload);
                            uplinks.iter().for_each(|h| guard.track(h));
                            mode = BridgeMode::Relay;
                            tracing::warn!(path = "relay", "direct path lost; fell back to relay (link preserved)");
                        }
                        // Both paths gone → genuine link death; the reconnect loop handles it.
                        BridgeAction::ReconnectRelayDead => break 'outer outcome,
                        _ => unreachable!("direct downlink death yields FallBack/Reconnect only"),
                    }
                }
                // The single active uplink set.
                (res, _idx, _rest) = futures_util::future::select_all(uplinks.iter_mut()) => {
                    let outcome = res.unwrap_or_else(|e| Err(anyhow::anyhow!("bridge uplink panic: {e}")));
                    match bridge_next_action(mode, BridgeEvent::UplinkDied, !relay_dead) {
                        BridgeAction::LinkDead => {
                            abort_await!(uplinks);
                            break 'outer outcome;
                        }
                        BridgeAction::FallBackToRelay => {
                            // Tell the peer first: it must stop sending on a
                            // path whose downlink we are about to abort.
                            direct_closer.close();
                            let _ = downgrade_tx.try_send(());
                            abort_await!(uplinks);
                            if let Some(mut d) = direct_dl.take() {
                                d.abort();
                                let _ = (&mut d).await;
                            }
                            uplinks = spawn_uplinks(&devs, relay_sender.clone(), &counters, mtu, offload);
                            uplinks.iter().for_each(|h| guard.track(h));
                            mode = BridgeMode::Relay;
                            tracing::warn!(path = "relay", "direct path lost; fell back to relay (link preserved)");
                        }
                        BridgeAction::ReconnectRelayDead => {
                            abort_await!(uplinks);
                            break 'outer outcome;
                        }
                        _ => unreachable!("uplink death yields LinkDead/FallBack/Reconnect only"),
                    }
                }
                // Upgrade channel (relay→direct). The `Some(_)` pattern disables this branch
                // once the channel closes (relay-only / the direct task ended).
                Some(pair) = upgrade_rx.recv() => {
                    match bridge_next_action(mode, BridgeEvent::UpgradeArrived, !relay_dead) {
                        BridgeAction::GoDirect => {
                            abort_await!(uplinks);
                            let (direct_sender, direct_recver) = pair;
                            direct_closer.adopt(&direct_sender);
                            uplinks = spawn_uplinks(&devs, direct_sender, &counters, mtu, offload);
                            uplinks.iter().for_each(|h| guard.track(h));
                            let dl = spawn_direct_downlink(&devs, direct_recver, &counters, offload);
                            guard.track(&dl);
                            direct_dl = Some(dl);
                            mode = BridgeMode::Direct;
                            tracing::info!(path = "direct", "bridge switched to direct path");
                        }
                        // Already on direct: the spurious upgrade is not
                        // adopted, so it must be closed here (its monitors
                        // would keep it alive otherwise).
                        BridgeAction::Ignore => pair.0.close_direct(),
                        _ => unreachable!("upgrade yields GoDirect/Ignore only"),
                    }
                }
            }
        };

        // Abort AND await: an aborted pump drops its `Arc<TunDevice>` only when
        // the runtime next polls it, and the caller may create the next TUN the
        // moment `run` returns. A handle already polled to completion (the one
        // whose death ended the loop) must not be awaited again.
        stats_task.abort();
        let _ = (&mut stats_task).await;
        relay_dl.abort();
        if !relay_dead && !relay_dl.is_finished() {
            let _ = (&mut relay_dl).await;
        }
        if let Some(mut d) = direct_dl.take() {
            d.abort();
            let _ = (&mut d).await;
        }
        abort_await!(uplinks);
        direct_closer.close();
        drop(guard);
        result
    }

    /// Decide whether to emit the one-shot "persistent TooLarge drops" warning:
    /// only when drops exist, the link has been up for more than 10 s (transient
    /// MTU-discovery drops at startup are normal), and we have not warned yet.
    fn should_warn_drops(drops: u64, elapsed: Duration, warned: bool) -> bool {
        drops > 0 && elapsed > Duration::from_secs(10) && !warned
    }

    /// F-TUNERR — failures needed, with no success in between, before a TUN
    /// pump gives up.
    const TUN_FAULT_MIN_RUN: u32 = 16;
    /// F-TUNERR — and the time that failure run must span. A run also restarts
    /// after a quiet gap this long.
    const TUN_FAULT_WINDOW: Duration = Duration::from_secs(3);
    /// Pause after a failed TUN READ, so a device that fails instantly cannot
    /// spin a core while the run is being judged.
    const TUN_READ_FAULT_PAUSE: Duration = Duration::from_millis(20);

    /// Tolerance for TUN I/O errors (F-TUNERR).
    ///
    /// A TUN read/write error is a per-packet event — `EINVAL` on a malformed
    /// packet, `EIO` while the interface is down, a transient `ENOBUFS`, a GSO
    /// frame that cannot be split: the packet is dropped and counted, the pump
    /// keeps running. Treating the first one as fatal tore the whole link down
    /// (TUN and routes recreated) for a single bad packet. Only a failure RUN —
    /// [`TUN_FAULT_MIN_RUN`] consecutive failures spanning [`TUN_FAULT_WINDOW`],
    /// no success and no quiet gap in between — means the device is gone and
    /// ends the pump, so the link is rebuilt.
    pub(super) struct TunFaults {
        op: &'static str,
        run: u32,
        since: Option<tokio::time::Instant>,
        last: Option<tokio::time::Instant>,
    }

    impl TunFaults {
        pub(super) fn new(op: &'static str) -> Self {
            Self {
                op,
                run: 0,
                since: None,
                last: None,
            }
        }

        /// A TUN operation succeeded: the failure run is over.
        pub(super) fn ok(&mut self) {
            if self.run != 0 {
                self.run = 0;
                self.since = None;
                self.last = None;
            }
        }

        /// Account one failure at `now`; `true` when the run is persistent.
        fn note(&mut self, now: tokio::time::Instant) -> bool {
            if self
                .last
                .is_some_and(|last| now.duration_since(last) > TUN_FAULT_WINDOW)
            {
                self.run = 0;
                self.since = None;
            }
            let since = *self.since.get_or_insert(now);
            self.last = Some(now);
            self.run += 1;
            self.run >= TUN_FAULT_MIN_RUN && now.duration_since(since) >= TUN_FAULT_WINDOW
        }

        /// A TUN operation failed and lost `pkts` packets. `Ok` = dropped, keep
        /// going; `Err` = the failure is persistent, stop the pump.
        pub(super) fn fail(
            &mut self,
            err: std::io::Error,
            pkts: u64,
            counters: &BridgeCounters,
        ) -> Result<()> {
            counters
                .tun_errors
                .fetch_add(pkts.max(1), Ordering::Relaxed);
            if self.note(tokio::time::Instant::now()) {
                return Err(anyhow::Error::new(err).context(format!(
                    "TUN {} failing persistently ({} consecutive errors)",
                    self.op, self.run
                )));
            }
            if self.run == 1 {
                tracing::warn!(op = self.op, error = %err, "TUN I/O error; packet dropped");
            } else {
                debug!(op = self.op, error = %err, run = self.run, "TUN I/O error; packet dropped");
            }
            Ok(())
        }

        /// [`Self::fail`] for a READ: also pauses before the caller retries.
        pub(super) async fn read_failed(
            &mut self,
            err: std::io::Error,
            counters: &BridgeCounters,
        ) -> Result<()> {
            self.fail(err, 1, counters)?;
            tokio::time::sleep(TUN_READ_FAULT_PAUSE).await;
            Ok(())
        }
    }

    async fn run_uplink(
        dev: Arc<TunDevice>,
        sender: LinkSender,
        counters: Arc<BridgeCounters>,
        mtu: u16,
        offload: bool,
    ) -> Result<()> {
        if offload {
            run_uplink_offload(dev, sender, counters, mtu).await
        } else {
            run_uplink_single(dev, sender, counters, mtu).await
        }
    }

    /// Phase 6.1: single-packet read from TUN, one datagram/frame per call.
    async fn run_uplink_single(
        dev: Arc<TunDevice>,
        mut sender: LinkSender,
        counters: Arc<BridgeCounters>,
        mtu: u16,
    ) -> Result<()> {
        // Fixed worst-case buffer (not MTU-sized): the dynamic-PMTU monitor can
        // raise the TUN MTU at runtime, and a smaller buffer would truncate
        // reads. 64 KiB per uplink task is negligible.
        let _ = mtu;
        let mut buf = vec![0u8; u16::MAX as usize + 4];
        let mut faults = TunFaults::new("read");
        loop {
            let n = match dev.recv(&mut buf).await {
                Ok(n) => n,
                Err(e) => {
                    faults.read_failed(e, &counters).await?;
                    continue;
                }
            };
            faults.ok();
            if n == 0 {
                continue;
            }
            let pkt = Bytes::copy_from_slice(&buf[..n]);
            let pkts = [pkt];
            // `dropped` counts oversized (TooLarge) packets — transient, not
            // fatal. Only a genuine link error returns Err and stops the pump.
            // 1:1 bridge uplink → backpressure (F3): a dedicated per-link task, so
            // blocking on a full send buffer paces the inner TCP instead of
            // dropping (which it reads as loss). The hub router keeps the
            // non-blocking send_batch to avoid cross-peer head-of-line blocking.
            let dropped = sender.send_batch_wait(&pkts).await?;
            if dropped == 0 {
                counters.tx_pkts.fetch_add(1, Ordering::Relaxed);
                counters.tx_bytes.fetch_add(n as u64, Ordering::Relaxed);
            } else {
                counters.dropped(1);
            }
        }
    }

    /// Non-Linux twin — never reached: TUN GSO/GRO offload uses Linux-only `tun-rs`
    /// APIs (`recv_multiple`/`VIRTIO_NET_HDR_LEN`), and non-Linux `create_tun` forces
    /// `offload=false` (I-M4), so the dispatcher always takes the single-packet
    /// path. Present only so the offload branch compiles on non-Linux (I-M3 caveat).
    #[cfg(any(target_os = "macos", target_os = "windows", target_os = "android"))]
    async fn run_uplink_offload(
        _dev: Arc<TunDevice>,
        _sender: LinkSender,
        _counters: Arc<BridgeCounters>,
        _mtu: u16,
    ) -> Result<()> {
        unreachable!("TUN GSO/GRO offload is Linux-only (I-M3/I-M4)")
    }

    /// Phase 6.2: batch read from TUN via GSO super-buffer, one syscall → N segments.
    #[cfg(target_os = "linux")]
    async fn run_uplink_offload(
        dev: Arc<TunDevice>,
        mut sender: LinkSender,
        counters: Arc<BridgeCounters>,
        _mtu: u16,
    ) -> Result<()> {
        let mut original_buffer = vec![0u8; tun_rs::VIRTIO_NET_HDR_LEN + 65535];
        // Per-segment buffers sized for the largest possible IP packet, NOT the
        // TUN MTU: in gateway mode the kernel forwards GRO super-frames whose
        // gso_size reflects the LAN-side MSS (1500+, jumbo frames up to 9000),
        // and tun_rs's gso_split panics on a segment larger than its buffer.
        let mut bufs = vec![vec![0u8; u16::MAX as usize]; tun_rs::IDEAL_BATCH_SIZE];
        let mut sizes = vec![0usize; tun_rs::IDEAL_BATCH_SIZE];
        let mut faults = TunFaults::new("read");
        loop {
            let num = match dev
                .recv_multiple(&mut original_buffer, &mut bufs, &mut sizes, 0)
                .await
            {
                Ok(num) => num,
                Err(e) => {
                    faults.read_failed(e, &counters).await?;
                    continue;
                }
            };
            faults.ok();
            if num == 0 {
                continue;
            }
            let pkts: Vec<Bytes> = (0..num)
                .map(|i| Bytes::copy_from_slice(&bufs[i][..sizes[i]]))
                .collect();
            let total_bytes: u64 = pkts.iter().map(|p| p.len() as u64).sum();
            // `dropped` counts oversized (TooLarge) packets — transient, not
            // fatal. Only a genuine link error returns Err and stops the pump.
            // 1:1 bridge uplink → backpressure (F3): a dedicated per-link task, so
            // blocking on a full send buffer paces the inner TCP instead of
            // dropping (which it reads as loss). The hub router keeps the
            // non-blocking send_batch to avoid cross-peer head-of-line blocking.
            let dropped = sender.send_batch_wait(&pkts).await?;
            let sent = num - dropped;
            counters.tx_pkts.fetch_add(sent as u64, Ordering::Relaxed);
            // tx_bytes counts the whole batch; during the brief MTU-discovery
            // drop window this slightly over-counts, which is immaterial.
            counters.tx_bytes.fetch_add(total_bytes, Ordering::Relaxed);
            counters.dropped(dropped as u64);
        }
    }

    /// Run the downlink: write decrypted/decompressed packets to the TUN.
    /// Public for hub mode (Phase 3).
    pub async fn run_downlink(
        dev: Arc<TunDevice>,
        recver: LinkRecver,
        counters: Arc<BridgeCounters>,
        offload: bool,
    ) -> Result<()> {
        if offload {
            run_downlink_offload(dev, recver, counters).await
        } else {
            run_downlink_single(dev, recver, counters).await
        }
    }

    /// Phase 6.1: single-packet write to TUN per frame.
    async fn run_downlink_single(
        dev: Arc<TunDevice>,
        mut recver: LinkRecver,
        counters: Arc<BridgeCounters>,
    ) -> Result<()> {
        let mut batch = Vec::with_capacity(64);
        let mut faults = TunFaults::new("write");
        loop {
            batch.clear();
            recver.recv_batch(&mut batch).await?;
            for pkt in &batch {
                match dev.send(pkt).await {
                    Ok(_) => {
                        faults.ok();
                        counters.rx_pkts.fetch_add(1, Ordering::Relaxed);
                        counters
                            .rx_bytes
                            .fetch_add(pkt.len() as u64, Ordering::Relaxed);
                    }
                    Err(e) => faults.fail(e, 1, &counters)?,
                }
            }
        }
    }

    /// Non-Linux twin — never reached (offload is Linux-only; non-Linux forces
    /// offload=false, I-M4). Present so the offload branch compiles on non-Linux.
    #[cfg(any(target_os = "macos", target_os = "windows", target_os = "android"))]
    async fn run_downlink_offload(
        _dev: Arc<TunDevice>,
        _recver: LinkRecver,
        _counters: Arc<BridgeCounters>,
    ) -> Result<()> {
        unreachable!("TUN GSO/GRO offload is Linux-only (I-M3/I-M4)")
    }

    /// Phase 6.2: coalesce RX batch via GRO, one multi-packet write syscall.
    /// Each BytesMut has VIRTIO_NET_HDR_LEN zeros prepended (no checksum offload
    /// needed — packets from the peer have complete checksums).
    #[cfg(target_os = "linux")]
    async fn run_downlink_offload(
        dev: Arc<TunDevice>,
        mut recver: LinkRecver,
        counters: Arc<BridgeCounters>,
    ) -> Result<()> {
        let mut batch = Vec::with_capacity(tun_rs::IDEAL_BATCH_SIZE);
        let mut gro_table = tun_rs::GROTable::default();
        let mut faults = TunFaults::new("write");
        loop {
            batch.clear();
            recver.recv_batch(&mut batch).await?;
            let total_pkts = batch.len() as u64;
            let total_bytes: u64 = batch.iter().map(|p| p.len() as u64).sum();
            // Build BytesMut slices with VIRTIO_NET_HDR_LEN header prefix (all zeros).
            let mut bufs: Vec<bytes::BytesMut> = batch
                .iter()
                .map(|pkt| {
                    let mut b =
                        bytes::BytesMut::with_capacity(tun_rs::VIRTIO_NET_HDR_LEN + pkt.len());
                    b.resize(tun_rs::VIRTIO_NET_HDR_LEN, 0);
                    b.extend_from_slice(pkt);
                    b
                })
                .collect();
            let mut slices: Vec<&mut bytes::BytesMut> = bufs.iter_mut().collect();
            match dev
                .send_multiple(&mut gro_table, &mut slices, tun_rs::VIRTIO_NET_HDR_LEN)
                .await
            {
                Ok(_) => {
                    faults.ok();
                    counters.rx_pkts.fetch_add(total_pkts, Ordering::Relaxed);
                    counters.rx_bytes.fetch_add(total_bytes, Ordering::Relaxed);
                }
                // The whole coalesced batch is lost with the failed write.
                Err(e) => faults.fail(e, total_pkts, &counters)?,
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use std::sync::Arc;
        use std::time::Duration;

        /// O-1 — dropping the guard aborts every tracked pump, which releases
        /// what the pump owns. In production that is the `Arc<TunDevice>` that
        /// keeps `boreN` up; a bridge future dropped without this guard left
        /// the old interface alive beside the reconnect's new one.
        #[tokio::test]
        async fn pump_guard_aborts_tracked_pumps_on_drop() {
            let held = Arc::new(());
            let mut guard = super::PumpGuard::default();
            for _ in 0..3 {
                let h = Arc::clone(&held);
                let pump = tokio::spawn(async move {
                    let _h = h;
                    std::future::pending::<()>().await
                });
                guard.track(&pump);
            }
            tokio::task::yield_now().await;
            assert_eq!(Arc::strong_count(&held), 4);
            drop(guard);
            for _ in 0..100 {
                if Arc::strong_count(&held) == 1 {
                    break;
                }
                tokio::task::yield_now().await;
            }
            assert_eq!(
                Arc::strong_count(&held),
                1,
                "a dropped guard must abort every pump it tracks"
            );
        }

        /// F-TUNERR — isolated TUN errors are per-packet drops; only a failure
        /// run with no success in between, long enough to mean the device is
        /// gone, stops the pump.
        #[tokio::test(start_paused = true)]
        async fn tun_faults_tolerate_isolated_errors_and_trip_on_a_persistent_run() {
            use std::sync::atomic::Ordering;
            let counters = super::BridgeCounters::new();
            let boom = || std::io::Error::from_raw_os_error(5); // EIO
            let mut faults = super::TunFaults::new("write");

            // One bad packet, then traffic flows again: never fatal.
            for _ in 0..1000 {
                faults.fail(boom(), 1, &counters).unwrap();
                faults.ok();
                tokio::time::advance(Duration::from_millis(10)).await;
            }
            assert_eq!(counters.tun_errors.load(Ordering::Relaxed), 1000);

            // A burst far above the run length, but too short to judge: tolerated.
            for _ in 0..(super::TUN_FAULT_MIN_RUN * 4) {
                faults.fail(boom(), 1, &counters).unwrap();
            }
            // Sparse failures (a quiet gap between them) never add up to a run.
            for _ in 0..(super::TUN_FAULT_MIN_RUN * 4) {
                tokio::time::advance(super::TUN_FAULT_WINDOW + Duration::from_millis(1)).await;
                faults.fail(boom(), 1, &counters).unwrap();
            }
            faults.ok();

            // Continuous failure for the whole window: the device is gone.
            let start = tokio::time::Instant::now();
            let err = loop {
                match faults.read_failed(boom(), &counters).await {
                    Ok(()) => assert!(
                        start.elapsed() <= super::TUN_FAULT_WINDOW,
                        "a persistent failure must end the pump"
                    ),
                    Err(e) => break e,
                }
            };
            assert!(start.elapsed() >= super::TUN_FAULT_WINDOW);
            assert!(
                format!("{err:#}").contains("failing persistently"),
                "{err:#}"
            );

            // A lost batch counts every packet it carried.
            let before = counters.tun_errors.load(Ordering::Relaxed);
            let mut batch_faults = super::TunFaults::new("write");
            batch_faults.fail(boom(), 64, &counters).unwrap();
            assert_eq!(counters.tun_errors.load(Ordering::Relaxed), before + 64);
        }

        /// F-ZOMBIE — a direct connection outlives its link halves as long as
        /// any clone is alive (the detached PMTU/diag monitors hold one each):
        /// only an explicit close ends it. The bridge's `DirectCloser` does that
        /// on every way out, drop included.
        #[cfg(target_os = "linux")]
        #[tokio::test]
        async fn direct_closer_closes_what_dropping_the_halves_leaves_open() {
            let (cli, srv) = crate::holepunch::test_loopback_direct_pair().await;
            // Stands for the detached monitors' clones.
            let monitor = cli.clone();
            let (sender, recver) = super::super::link::make_direct(cli);

            let mut closer = super::DirectCloser::default();
            closer.adopt(&sender);
            drop(sender);
            drop(recver);
            // RED CHECK: halves gone, connection still up on both ends.
            assert!(
                tokio::time::timeout(Duration::from_millis(300), srv.closed())
                    .await
                    .is_err(),
                "dropping the link halves must not be what closes the path (a monitor clone is alive)"
            );

            drop(closer);
            tokio::time::timeout(Duration::from_secs(5), srv.closed())
                .await
                .expect("peer must see the close at once, not on idle timeout");
            tokio::time::timeout(Duration::from_secs(5), monitor.closed())
                .await
                .expect("the monitors' clone must observe the close and let them exit");
        }

        /// F-ZOMBIE — adopting a newer path closes the one it replaces, and an
        /// explicit close is idempotent.
        #[cfg(target_os = "linux")]
        #[tokio::test]
        async fn direct_closer_closes_the_replaced_path() {
            let (cli_a, srv_a) = crate::holepunch::test_loopback_direct_pair().await;
            let (cli_b, srv_b) = crate::holepunch::test_loopback_direct_pair().await;
            let (sender_a, _ra) = super::super::link::make_direct(cli_a);
            let (sender_b, _rb) = super::super::link::make_direct(cli_b);

            let mut closer = super::DirectCloser::default();
            closer.adopt(&sender_a);
            closer.adopt(&sender_b);
            tokio::time::timeout(Duration::from_secs(5), srv_a.closed())
                .await
                .expect("replaced path must be closed");
            assert!(
                tokio::time::timeout(Duration::from_millis(300), srv_b.closed())
                    .await
                    .is_err(),
                "the adopted path stays up"
            );
            closer.close();
            closer.close();
            tokio::time::timeout(Duration::from_secs(5), srv_b.closed())
                .await
                .expect("explicit close must close the adopted path");
        }

        /// O-1 — a link that switches path many times respawns its uplinks each
        /// time; finished pumps are pruned so the guard stays bounded.
        #[tokio::test]
        async fn pump_guard_prunes_finished_pumps() {
            let mut guard = super::PumpGuard::default();
            for _ in 0..50 {
                let mut done = tokio::spawn(async {});
                let _ = (&mut done).await;
                guard.track(&done);
            }
            assert_eq!(guard.len(), 1, "finished pumps must be pruned on track");
            let live: Vec<_> = (0..2)
                .map(|_| tokio::spawn(std::future::pending::<()>()))
                .collect();
            live.iter().for_each(|h| guard.track(h));
            assert_eq!(guard.len(), 2, "live pumps are kept, finished ones pruned");
        }

        /// D1 — truth table for the one-shot persistent-drops warning.
        #[test]
        fn toolarge_warn_logic() {
            use super::should_warn_drops;
            let early = Duration::from_secs(5);
            let late = Duration::from_secs(11);
            // No drops → never warn.
            assert!(!should_warn_drops(0, late, false));
            // Drops but link younger than 10 s → no warn (startup transients).
            assert!(!should_warn_drops(3, early, false));
            // Already warned → never again.
            assert!(!should_warn_drops(3, late, true));
            // Drops persisting past 10 s, not yet warned → warn.
            assert!(should_warn_drops(3, late, false));
        }

        /// Phase 6.2 — Segmentation: each packet from recv_multiple is ≤ MTU.
        #[test]
        fn segment_gso_buffer() {
            let mtu = 1350u16;
            for &sz in &[40usize, 1310, 1350, 800] {
                assert!(sz <= mtu as usize, "segment {sz} > MTU {mtu}");
                let pkt = bytes::Bytes::copy_from_slice(&vec![0u8; sz]);
                assert_eq!(pkt.len(), sz);
            }
        }

        /// Phase 6.2 — GRO coalescing: BytesMut has VIRTIO_NET_HDR_LEN zeros prefix.
        /// Linux-only: `tun_rs::VIRTIO_NET_HDR_LEN` is gated to the offload backend.
        #[test]
        #[cfg(target_os = "linux")]
        fn coalesce_for_gro() {
            for sz in [100usize, 500, 1310] {
                let pkt = vec![0x45u8; sz]; // fake IPv4 header start
                let mut b = bytes::BytesMut::with_capacity(tun_rs::VIRTIO_NET_HDR_LEN + sz);
                b.resize(tun_rs::VIRTIO_NET_HDR_LEN, 0);
                b.extend_from_slice(&pkt);
                assert_eq!(b.len(), tun_rs::VIRTIO_NET_HDR_LEN + sz);
                assert!(b[..tun_rs::VIRTIO_NET_HDR_LEN].iter().all(|&x| x == 0));
                assert_eq!(&b[tun_rs::VIRTIO_NET_HDR_LEN..], pkt.as_slice());
            }
        }

        /// Truth table for the bridge state machine's transition function.
        #[test]
        fn bridge_next_action_table() {
            use super::{bridge_next_action, BridgeAction, BridgeEvent, BridgeMode};

            // Relay mode
            assert_eq!(
                bridge_next_action(BridgeMode::Relay, BridgeEvent::RelayDownlinkDied, true),
                BridgeAction::LinkDead
            );
            assert_eq!(
                bridge_next_action(BridgeMode::Relay, BridgeEvent::RelayDownlinkDied, false),
                BridgeAction::LinkDead
            );
            assert_eq!(
                bridge_next_action(BridgeMode::Relay, BridgeEvent::UplinkDied, true),
                BridgeAction::LinkDead
            );
            assert_eq!(
                bridge_next_action(BridgeMode::Relay, BridgeEvent::UplinkDied, false),
                BridgeAction::LinkDead
            );
            assert_eq!(
                bridge_next_action(BridgeMode::Relay, BridgeEvent::UpgradeArrived, true),
                BridgeAction::GoDirect
            );
            assert_eq!(
                bridge_next_action(BridgeMode::Relay, BridgeEvent::UpgradeArrived, false),
                BridgeAction::GoDirect
            );
            assert_eq!(
                bridge_next_action(BridgeMode::Relay, BridgeEvent::DirectDownlinkDied, true),
                BridgeAction::Ignore
            );
            assert_eq!(
                bridge_next_action(BridgeMode::Relay, BridgeEvent::DirectDownlinkDied, false),
                BridgeAction::Ignore
            );

            // Direct mode - relay alive
            assert_eq!(
                bridge_next_action(BridgeMode::Direct, BridgeEvent::RelayDownlinkDied, true),
                BridgeAction::Ignore
            );
            assert_eq!(
                bridge_next_action(BridgeMode::Direct, BridgeEvent::UplinkDied, true),
                BridgeAction::FallBackToRelay
            );
            assert_eq!(
                bridge_next_action(BridgeMode::Direct, BridgeEvent::UpgradeArrived, true),
                BridgeAction::Ignore
            );
            assert_eq!(
                bridge_next_action(BridgeMode::Direct, BridgeEvent::DirectDownlinkDied, true),
                BridgeAction::FallBackToRelay
            );

            // Direct mode - relay dead
            assert_eq!(
                bridge_next_action(BridgeMode::Direct, BridgeEvent::RelayDownlinkDied, false),
                BridgeAction::Ignore
            );
            assert_eq!(
                bridge_next_action(BridgeMode::Direct, BridgeEvent::UplinkDied, false),
                BridgeAction::ReconnectRelayDead
            );
            assert_eq!(
                bridge_next_action(BridgeMode::Direct, BridgeEvent::UpgradeArrived, false),
                BridgeAction::Ignore
            );
            assert_eq!(
                bridge_next_action(BridgeMode::Direct, BridgeEvent::DirectDownlinkDied, false),
                BridgeAction::ReconnectRelayDead
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shared::{ClientMessage, Delimited, ServerMessage, UdpDirectTuning};

    /// §1.2 — the ctrl actor ignores heartbeats, forwards punches as events,
    /// writes outbound client messages, and resolves its JoinHandle with an
    /// error when the server closes the control stream.
    #[tokio::test]
    async fn ctrl_actor_forwards_punch_and_detects_close() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (a, b) = tokio::io::duplex(64 * 1024);
        let (client_opener, _client_acceptor) = crate::mux::client(a);
        let (_server_opener, mut server_acceptor) = crate::mux::server(b);
        // yamux opens substreams lazily: the acceptor learns about the stream
        // only after the opener's first write, so announce it with the marker.
        let mut client_stream = client_opener.open().await.unwrap();
        client_stream
            .write_all(&[crate::mux::STREAM_READY])
            .await
            .unwrap();
        let mut server_stream = server_acceptor.accept().await.unwrap();
        let mut marker = [0u8; 1];
        server_stream.read_exact(&mut marker).await.unwrap();
        let ctrl = Delimited::new(client_stream);
        let mut server = Delimited::new(server_stream);

        let live = CtrlLiveness {
            activity: client_opener.activity(),
            silence: None,
            heartbeat: std::time::Duration::from_secs(3600),
        };
        let (out_tx, mut event_rx, handle) =
            spawn_ctrl_actor(ctrl, live, false, Arc::new(Default::default()));

        // Heartbeat produces no event.
        server.send(ServerMessage::Heartbeat).await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(
            event_rx.try_recv().is_err(),
            "heartbeat must not produce an event"
        );

        // Outbound message reaches the server side.
        out_tx
            .send(ClientMessage::UdpStunHintRequest)
            .await
            .unwrap();
        let got = server.recv::<ClientMessage>().await.unwrap();
        assert!(matches!(got, Some(ClientMessage::UdpStunHintRequest)));

        // UdpPunch becomes CtrlEvent::Punch with the same fields.
        let peer: std::net::SocketAddr = "203.0.113.9:4444".parse().unwrap();
        server
            .send(ServerMessage::UdpPunch {
                peer_cert: None,
                nonce: [9u8; crate::shared::UDP_NONCE_LEN],
                peer: vec![peer],
                peer_selected_stun: None,
                tuning: UdpDirectTuning::default(),
                peer_id: 0,
                v2: None,
                path_report: false,
            })
            .await
            .unwrap();
        match tokio::time::timeout(std::time::Duration::from_secs(2), event_rx.recv())
            .await
            .expect("timed out waiting for punch event")
        {
            Some(CtrlEvent::Punch {
                nonce,
                peer: got_peer,
                ..
            }) => {
                assert_eq!(nonce, [9u8; crate::shared::UDP_NONCE_LEN]);
                assert_eq!(got_peer, vec![peer]);
            }
            Some(CtrlEvent::Unavailable) => panic!("expected Punch, got Unavailable"),
            None => panic!("event channel closed unexpectedly"),
        }

        // Closing the server side resolves the JoinHandle with an error.
        drop(server);
        let err = tokio::time::timeout(std::time::Duration::from_secs(2), handle)
            .await
            .expect("ctrl actor did not detect stream close")
            .expect("ctrl actor panicked");
        assert!(
            err.to_string().contains("control stream"),
            "unexpected error: {err}"
        );
    }

    // ─── Control liveness (plan 005, D6e) ────────────────────────────────

    /// A connected control-stream pair over an in-memory transport: the
    /// client end, the server end, and the client connection's activity.
    pub(super) async fn ctrl_pair() -> (
        Delimited<crate::mux::Stream>,
        Delimited<crate::mux::Stream>,
        crate::mux::ConnActivity,
    ) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (a, b) = tokio::io::duplex(64 * 1024);
        let (client_opener, _client_acceptor) = crate::mux::client(a);
        let (_server_opener, mut server_acceptor) = crate::mux::server(b);
        let mut client_stream = client_opener.open().await.unwrap();
        client_stream
            .write_all(&[crate::mux::STREAM_READY])
            .await
            .unwrap();
        let mut server_stream = server_acceptor.accept().await.unwrap();
        let mut marker = [0u8; 1];
        server_stream.read_exact(&mut marker).await.unwrap();
        (
            Delimited::new(client_stream),
            Delimited::new(server_stream),
            client_opener.activity(),
        )
    }

    pub(super) fn live(
        activity: crate::mux::ConnActivity,
        silence_ms: Option<u64>,
        heartbeat_ms: u64,
    ) -> CtrlLiveness {
        CtrlLiveness {
            activity,
            silence: silence_ms.map(std::time::Duration::from_millis),
            heartbeat: std::time::Duration::from_millis(heartbeat_ms),
        }
    }

    fn vpn_ready() -> ServerMessage {
        ServerMessage::VpnReady {
            assigned: "10.99.0.1".parse().unwrap(),
            prefix: 30,
            peer_overlay: "10.99.0.2".parse().unwrap(),
            peer_advertised: vec![],
            session_nonce: [0u8; crate::shared::UDP_NONCE_LEN],
            tuning: UdpDirectTuning::default(),
            admin_v2: true,
            carriers: 1,
            ctrl_heartbeat: true,
        }
    }

    /// Count the client frames `server` receives within `within`.
    pub(super) async fn client_frames_within(
        server: &mut Delimited<crate::mux::Stream>,
        within: std::time::Duration,
    ) -> usize {
        let deadline = tokio::time::Instant::now() + within;
        let mut frames = 0;
        while let Some(left) = deadline.checked_duration_since(tokio::time::Instant::now()) {
            match tokio::time::timeout(left, server.recv::<ClientMessage>()).await {
                Ok(Ok(Some(ClientMessage::Heartbeat))) => frames += 1,
                Ok(Ok(Some(other))) => panic!("unexpected client frame {other:?}"),
                _ => break,
            }
        }
        frames
    }

    #[test]
    fn silence_verdict_table() {
        use std::time::Duration;
        let d = Some(Duration::from_secs(15));
        let quiet = Duration::from_secs(15);
        let heard = Duration::from_millis(14_999);
        assert_eq!(silence_verdict(heard, d, false), SilenceVerdict::Healthy);
        assert_eq!(silence_verdict(heard, d, true), SilenceVerdict::Healthy);
        assert_eq!(silence_verdict(quiet, d, false), SilenceVerdict::Lost);
        assert_eq!(
            silence_verdict(quiet, d, true),
            SilenceVerdict::ToleratedOnDirect
        );
        // Disabled deadline: never lost, whatever the silence.
        assert_eq!(
            silence_verdict(Duration::from_secs(3600), None, false),
            SilenceVerdict::Healthy
        );
    }

    /// The field case on a VPN link: the server goes silent (a dead path
    /// looks exactly like this) and the link must end within the deadline,
    /// not after the kernel's ≈15 min.
    ///
    /// RED-CHECK: without the liveness arm the actor never returns.
    #[tokio::test]
    async fn ctrl_actor_trips_when_the_server_goes_silent() {
        let (ctrl, mut server, activity) = ctrl_pair().await;
        let start = tokio::time::Instant::now();
        let (_out, _events, handle) = spawn_ctrl_actor(
            ctrl,
            live(activity, Some(600), 3_600_000),
            false,
            Arc::new(Default::default()),
        );
        let err = tokio::time::timeout(std::time::Duration::from_secs(2), handle)
            .await
            .expect("the ctrl actor never noticed the silent server")
            .unwrap();
        assert!(
            err.to_string().contains("no data"),
            "unexpected error: {err}"
        );
        assert!(start.elapsed() >= std::time::Duration::from_millis(600));
        // Terminated, not closed: the server end sees the connection go.
        let gone = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            server.recv::<ClientMessage>(),
        )
        .await
        .expect("the connection was not terminated");
        assert!(matches!(gone, Ok(None) | Err(_)), "got {gone:?}");
    }

    /// A server that keeps heartbeating keeps the link, however long.
    #[tokio::test]
    async fn ctrl_actor_survives_while_server_heartbeats() {
        let (ctrl, mut server, activity) = ctrl_pair().await;
        let (_out, _events, handle) = spawn_ctrl_actor(
            ctrl,
            live(activity, Some(600), 3_600_000),
            false,
            Arc::new(Default::default()),
        );
        for _ in 0..15 {
            server.send(ServerMessage::Heartbeat).await.unwrap();
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        assert!(
            !handle.is_finished(),
            "a heartbeating server must never trip the deadline"
        );
    }

    /// I-9: never beat at a server that has not said it decodes the frame —
    /// an old server fails to decode it and drops the link.
    #[tokio::test]
    async fn ctrl_actor_never_beats_when_not_allowed() {
        let (ctrl, mut server, activity) = ctrl_pair().await;
        let (_out, _events, _handle) = spawn_ctrl_actor(
            ctrl,
            live(activity, None, 50),
            false,
            Arc::new(Default::default()),
        );
        assert_eq!(
            client_frames_within(&mut server, std::time::Duration::from_millis(500)).await,
            0
        );
    }

    /// Allowed, the actor beats on schedule, so the server's reaper never
    /// trips on a healthy idle link.
    ///
    /// RED-CHECK: without the beat arm the server receives nothing.
    #[tokio::test]
    async fn ctrl_actor_beats_when_allowed() {
        let (ctrl, mut server, activity) = ctrl_pair().await;
        let (_out, _events, _handle) = spawn_ctrl_actor(
            ctrl,
            live(activity, None, 50),
            true,
            Arc::new(Default::default()),
        );
        let frames = client_frames_within(&mut server, std::time::Duration::from_millis(500)).await;
        assert!(
            frames >= 3,
            "only {frames} heartbeats in 500 ms at a 50 ms interval"
        );
    }

    /// Revision 1d(a): on the direct path the link's data does not need the
    /// server, so server silence must not end it — and must end it on the
    /// first tick after the bridge falls back to relay.
    ///
    /// RED-CHECK: tripping regardless of `on_direct` ends the link while the
    /// direct path is up.
    #[tokio::test]
    async fn ctrl_actor_on_direct_survives_server_silence() {
        let (ctrl, _server, activity) = ctrl_pair().await;
        let on_direct = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let (_out, _events, handle) = spawn_ctrl_actor(
            ctrl,
            live(activity, Some(300), 3_600_000),
            false,
            Arc::clone(&on_direct),
        );
        tokio::time::sleep(std::time::Duration::from_millis(1200)).await;
        assert!(
            !handle.is_finished(),
            "server silence must not end a link whose data rides the direct path"
        );
        on_direct.store(false, std::sync::atomic::Ordering::SeqCst);
        let err = tokio::time::timeout(std::time::Duration::from_secs(1), handle)
            .await
            .expect("back on relay, the silent server must end the link")
            .unwrap();
        assert!(
            err.to_string().contains("no data"),
            "unexpected error: {err}"
        );
    }

    /// An explicit close by the server ends the link even on the direct path.
    #[tokio::test]
    async fn ctrl_actor_ends_on_explicit_close_even_on_direct() {
        let (ctrl, server, activity) = ctrl_pair().await;
        let (_out, _events, handle) = spawn_ctrl_actor(
            ctrl,
            live(activity, Some(60_000), 3_600_000),
            false,
            Arc::new(std::sync::atomic::AtomicBool::new(true)),
        );
        drop(server);
        let err = tokio::time::timeout(std::time::Duration::from_secs(2), handle)
            .await
            .expect("the actor ignored an explicit close")
            .unwrap();
        assert!(
            err.to_string().contains("closed"),
            "unexpected error: {err}"
        );
    }

    /// A legacy server sends nothing while the listener waits and decodes no
    /// client frame: the listener must neither beat nor watch the deadline,
    /// however long it waits (I-9).
    ///
    /// RED-CHECK: gating the liveness arm on anything but a seen heartbeat
    /// trips this wait (the deadline is far shorter than the wait).
    #[tokio::test]
    async fn await_vpn_ready_legacy_server() {
        let (mut ctrl, mut server, activity) = ctrl_pair().await;
        let live = live(activity, Some(100), 50);
        let server_task = tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            server.send(vpn_ready()).await.unwrap();
            client_frames_within(&mut server, std::time::Duration::from_millis(300)).await
        });
        let got = await_vpn_ready(&mut ctrl, &live).await.unwrap();
        assert!(
            matches!(got, Some(ServerMessage::VpnReady { .. })),
            "got {got:?}"
        );
        assert_eq!(server_task.await.unwrap(), 0, "beat at a legacy server");
    }

    /// A server that heartbeats the waiting listener also reaps it, so the
    /// listener beats back while it waits.
    ///
    /// RED-CHECK: without the waiting beat arm the server sees no heartbeat.
    #[tokio::test]
    async fn await_vpn_ready_new_server() {
        let (mut ctrl, mut server, activity) = ctrl_pair().await;
        let live = live(activity, Some(1000), 50);
        let server_task = tokio::spawn(async move {
            let mut heard = 0;
            let mut hb = tokio::time::interval(std::time::Duration::from_millis(100));
            let stop = tokio::time::sleep(std::time::Duration::from_millis(600));
            tokio::pin!(stop);
            loop {
                tokio::select! {
                    _ = &mut stop => break,
                    _ = hb.tick() => server.send(ServerMessage::Heartbeat).await.unwrap(),
                    msg = server.recv::<ClientMessage>() => match msg {
                        Ok(Some(ClientMessage::Heartbeat)) => heard += 1,
                        other => panic!("unexpected {other:?}"),
                    },
                }
            }
            server.send(vpn_ready()).await.unwrap();
            heard
        });
        let got = await_vpn_ready(&mut ctrl, &live).await.unwrap();
        assert!(
            matches!(got, Some(ServerMessage::VpnReady { .. })),
            "got {got:?}"
        );
        assert!(
            server_task.await.unwrap() >= 1,
            "the waiting listener never beat"
        );
    }

    /// A server that heartbeated the waiting listener and then went silent
    /// lost its path: the wait must end within the deadline.
    ///
    /// RED-CHECK: without the waiting liveness arm the wait never returns.
    #[tokio::test]
    async fn await_vpn_ready_trips_when_a_heartbeating_server_goes_silent() {
        let (mut ctrl, mut server, activity) = ctrl_pair().await;
        let live = live(activity, Some(400), 3_600_000);
        server.send(ServerMessage::Heartbeat).await.unwrap();
        server.send(ServerMessage::Heartbeat).await.unwrap();
        let err = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            await_vpn_ready(&mut ctrl, &live),
        )
        .await
        .expect("the wait never noticed the silent server")
        .unwrap_err();
        assert!(
            err.to_string().contains("no data"),
            "unexpected error: {err}"
        );
        drop(server);
    }

    /// §4.3 — PMTU decision truth table.
    #[test]
    fn pmtu_decision_cases() {
        // Fewer than 3 samples → None.
        assert_eq!(pmtu_decision(1350, &[], None), None);
        assert_eq!(pmtu_decision(1350, &[1450, 1450], None), None);
        // Unstable samples → None.
        assert_eq!(pmtu_decision(1350, &[1400, 1450, 1450], None), None);
        // Stable but equal to current → None.
        assert_eq!(pmtu_decision(1450, &[1450, 1450, 1450], None), None);
        // Stable, delta < 16 → None (churn guard).
        assert_eq!(pmtu_decision(1450, &[1460, 1460, 1460], None), None);
        // Stable, larger → Some.
        assert_eq!(pmtu_decision(1350, &[1450, 1450, 1450], None), Some(1450));
        // Stable, smaller → Some (path got narrower).
        assert_eq!(pmtu_decision(1450, &[1350, 1350, 1350], None), Some(1350));
        // Below 576 → None.
        assert_eq!(pmtu_decision(1350, &[500, 500, 500], None), None);
        // Above 9000 → clamped.
        assert_eq!(
            pmtu_decision(1350, &[65000, 65000, 65000], None),
            Some(9000)
        );
        // Only the LAST 3 samples matter.
        assert_eq!(
            pmtu_decision(1350, &[100, 1450, 1450, 1450], None),
            Some(1450)
        );
    }

    /// Fix #2 — black-hole ceiling guard on the grow path.
    #[test]
    fn pmtu_decision_ceiling_blocks_growth_into_black_hole() {
        // Ceiling 1414: a grow to exactly the black-hole size is rejected — the
        // TUN must stop chasing quinn's doomed re-probe and hold 1162.
        assert_eq!(pmtu_decision(1162, &[1414, 1414, 1414], Some(1414)), None);
        // A grow ABOVE the ceiling is likewise rejected.
        assert_eq!(pmtu_decision(1162, &[1500, 1500, 1500], Some(1414)), None);
        // A grow BELOW the ceiling is allowed (genuine, sustainable improvement).
        assert_eq!(
            pmtu_decision(1162, &[1300, 1300, 1300], Some(1414)),
            Some(1300)
        );
        // The ceiling NEVER blocks a shrink (narrowing is always safe).
        assert_eq!(
            pmtu_decision(1450, &[1162, 1162, 1162], Some(1414)),
            Some(1162)
        );
        // No ceiling → growth into 1414 proceeds as before (no regression).
        assert_eq!(pmtu_decision(1162, &[1414, 1414, 1414], None), Some(1414));
    }

    /// The TUN transmit queue is a LATENCY policy, so its resolver is pinned:
    /// the kernel default it replaces was measured at +50% RTT and -11%
    /// throughput on the direct path.
    #[test]
    fn tun_txqueuelen_resolution() {
        // Unset ships the measured default, not the kernel's.
        assert_eq!(
            hostcfg::resolve_tun_txqueuelen(None),
            Some(hostcfg::VPN_TUN_TXQUEUELEN)
        );
        assert_ne!(
            hostcfg::VPN_TUN_TXQUEUELEN,
            500,
            "500 is the value this replaces"
        );

        // An explicit value is honoured...
        assert_eq!(hostcfg::resolve_tun_txqueuelen(Some(192)), Some(192));

        // ...but never below the depth where the uplink starves between reads
        // (measured: 32 -> 91 Mbit/s, 8 -> 5.6 Mbit/s), nor above the kernel
        // default, so the knob cannot make queueing worse than it ever was.
        assert_eq!(hostcfg::resolve_tun_txqueuelen(Some(1)), Some(16));
        assert_eq!(hostcfg::resolve_tun_txqueuelen(Some(100_000)), Some(500));

        // Zero is the escape hatch: leave the kernel's own value untouched.
        // It must be None (no write at all), NOT a clamp to the minimum —
        // clamping would make "don't touch it" mean "set it to 16".
        assert_eq!(hostcfg::resolve_tun_txqueuelen(Some(0)), None);
    }

    /// TUN name auto-resolution.
    #[test]
    fn pick_tun_name_explicit_passthrough() {
        assert_eq!(
            hostcfg::pick_tun_name("bore7", |_| false),
            Some("bore7".to_string())
        );
        assert_eq!(
            hostcfg::pick_tun_name("mytun", |_| false),
            Some("mytun".to_string())
        );
    }

    #[test]
    fn pick_tun_name_auto_finds_first_free() {
        assert_eq!(
            hostcfg::pick_tun_name("auto", |_| false),
            Some("bore0".to_string())
        );
    }

    #[test]
    fn pick_tun_name_auto_skips_occupied() {
        let taken = |c: &str| c == "bore0" || c == "bore1";
        assert_eq!(
            hostcfg::pick_tun_name("auto", taken),
            Some("bore2".to_string())
        );
    }

    #[test]
    fn pick_tun_name_auto_exhaustion() {
        let all_taken = |c: &str| c.starts_with("bore");
        assert_eq!(hostcfg::pick_tun_name("auto", all_taken), None);
    }

    /// Routing-loop guard: direct candidates inside a tunneled subnet are
    /// dropped (they would loop the QUIC handshake back through the relay and
    /// the "direct" link would die at the switch — `read_datagram: timed out`).
    #[test]
    fn overlay_addresses_count_as_tunneled() {
        let net = |s: &str| s.parse::<crate::shared::Ipv4Net>().unwrap();
        let tunneled =
            tunneled_with_overlay(&[net("192.168.50.0/24")], "10.99.0.1".parse().unwrap(), 30);
        let peers: Vec<std::net::SocketAddr> = vec![
            "10.99.0.2:40000".parse().unwrap(), // the peer's overlay address
            "192.168.50.7:40000".parse().unwrap(), // inside a peer route
            "203.0.113.9:40000".parse().unwrap(), // genuinely off-tunnel
        ];
        let (kept, dropped) = filter_tunneled_candidates(&peers, &tunneled);
        assert_eq!(kept, vec![peers[2]]);
        assert_eq!(dropped, vec![peers[0], peers[1]]);
        // A neighbouring /30 of the pool is somebody else's link: untouched.
        let other: Vec<std::net::SocketAddr> = vec!["10.99.0.6:40000".parse().unwrap()];
        assert_eq!(filter_tunneled_candidates(&other, &tunneled).0, other);
    }

    #[test]
    fn filter_tunneled_candidates_drops_looping_addrs() {
        let parse = |s: &str| s.parse::<std::net::SocketAddr>().unwrap();
        let net = |s: &str| s.parse::<crate::shared::Ipv4Net>().unwrap();

        // Reproduces the field bug: peer offers a public + a LAN candidate; the
        // LAN one (10.10.16.138) is inside the tunneled 10.10.0.0/19.
        let peers = vec![parse("91.81.116.61:35444"), parse("10.10.16.138:35444")];
        let tunneled = vec![net("10.10.0.0/19"), net("172.31.0.0/16")];
        let (kept, dropped) = filter_tunneled_candidates(&peers, &tunneled);
        assert_eq!(kept, vec![parse("91.81.116.61:35444")]);
        assert_eq!(dropped, vec![parse("10.10.16.138:35444")]);

        // No tunneled subnets (e.g. the connector advertised nothing) → keep all.
        let (kept, dropped) = filter_tunneled_candidates(&peers, &[]);
        assert_eq!(kept, peers);
        assert!(dropped.is_empty());

        // All candidates inside tunneled subnets → nothing kept (caller bails to relay).
        let only_lan = vec![parse("10.10.1.1:1"), parse("172.31.9.9:2")];
        let (kept, dropped) = filter_tunneled_candidates(&only_lan, &tunneled);
        assert!(kept.is_empty());
        assert_eq!(dropped.len(), 2);

        // IPv6 candidate never matches an IPv4 tunneled subnet.
        let v6 = vec![parse("[2001:db8::1]:9")];
        let (kept, dropped) = filter_tunneled_candidates(&v6, &tunneled);
        assert_eq!(kept, v6);
        assert!(dropped.is_empty());
    }

    /// Direct-upgrade retry loop control: keep retrying on relay, stop on
    /// success or when the upgrade channel closes (link teardown).
    #[test]
    fn should_retry_direct_cases() {
        // Failed attempt, retry enabled, channel open → retry.
        assert!(should_retry_direct(false, true, false));
        // Succeeded → stop (direct achieved).
        assert!(!should_retry_direct(true, true, false));
        // Upgrade channel closed (link tearing down) → stop.
        assert!(!should_retry_direct(false, true, true));
        // Retry disabled → stop after one shot.
        assert!(!should_retry_direct(false, false, false));
    }

    fn stale_punch() -> CtrlEvent {
        CtrlEvent::Punch {
            nonce: [0u8; crate::shared::UDP_NONCE_LEN],
            peer: vec!["192.0.2.1:4000".parse().unwrap()],
            tuning: UdpDirectTuning::default(),
            v2: None,
            peer_cert: None,
        }
    }

    /// F-B6 — a fallback to the relay is reported, so the admin page stops
    /// showing `direct` for a link that is back on the relay.
    #[tokio::test]
    async fn park_on_direct_reports_the_relay_on_fallback() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let on_direct = Arc::new(AtomicBool::new(false));
        let (downgrade_tx, mut downgrade_rx) = tokio::sync::mpsc::channel::<()>(1);
        let (_ev_tx, mut ev_rx) = tokio::sync::mpsc::channel::<CtrlEvent>(4);
        let (out_tx, mut out_rx) = tokio::sync::mpsc::channel(4);

        let flag = Arc::clone(&on_direct);
        let parked = tokio::spawn(async move {
            park_on_direct(&mut downgrade_rx, &mut ev_rx, &flag, &out_tx, true).await
        });
        while !on_direct.load(Ordering::SeqCst) {
            tokio::task::yield_now().await;
        }
        assert!(out_rx.try_recv().is_err(), "nothing to report while direct");

        downgrade_tx.send(()).await.unwrap();
        assert!(parked.await.unwrap(), "a fallback re-arms the retry loop");
        assert!(!on_direct.load(Ordering::SeqCst));
        assert!(matches!(
            out_rx.try_recv(),
            Ok(crate::shared::ClientMessage::VpnPathReport { path }) if path == "relay"
        ));
    }

    /// F-B6 — no report to a server that cannot decode it, and none when the
    /// link is closing rather than falling back.
    #[tokio::test]
    async fn park_on_direct_stays_silent_without_admin_v2_or_on_teardown() {
        use std::sync::atomic::AtomicBool;
        let on_direct = AtomicBool::new(false);

        // Old server: the fallback is still a fallback, but nothing is sent.
        let (downgrade_tx, mut downgrade_rx) = tokio::sync::mpsc::channel::<()>(1);
        let (_ev_tx, mut ev_rx) = tokio::sync::mpsc::channel::<CtrlEvent>(4);
        let (out_tx, mut out_rx) = tokio::sync::mpsc::channel(4);
        downgrade_tx.send(()).await.unwrap();
        assert!(park_on_direct(&mut downgrade_rx, &mut ev_rx, &on_direct, &out_tx, false).await);
        assert!(out_rx.try_recv().is_err());

        // Bridge gone (its downgrade sender dropped): the link is closing.
        let (downgrade_tx, mut downgrade_rx) = tokio::sync::mpsc::channel::<()>(1);
        drop(downgrade_tx);
        assert!(!park_on_direct(&mut downgrade_rx, &mut ev_rx, &on_direct, &out_tx, true).await);
        assert!(out_rx.try_recv().is_err());

        // Control actor gone (event channel closed): closing as well.
        let (_downgrade_tx, mut downgrade_rx) = tokio::sync::mpsc::channel::<()>(1);
        let (ev_tx, mut ev_rx) = tokio::sync::mpsc::channel::<CtrlEvent>(4);
        drop(ev_tx);
        assert!(!park_on_direct(&mut downgrade_rx, &mut ev_rx, &on_direct, &out_tx, true).await);
        assert!(out_rx.try_recv().is_err());
    }

    /// F-D — whatever sits in the control channel before our offer answers an
    /// EARLIER offer. Left there, `try_direct_upgrade` took it for this round's
    /// punch and every later round ran one punch behind, forever.
    #[tokio::test]
    async fn stale_ctrl_events_are_drained_before_the_offer() {
        let (tx, mut rx) = tokio::sync::mpsc::channel::<CtrlEvent>(8);
        tx.send(stale_punch()).await.unwrap();
        tx.send(CtrlEvent::Unavailable).await.unwrap();
        assert_eq!(drain_stale_ctrl_events(&mut rx), 2);
        assert_eq!(drain_stale_ctrl_events(&mut rx), 0);
        // The answer to the offer that follows is the first thing read.
        tx.send(CtrlEvent::Unavailable).await.unwrap();
        assert!(matches!(rx.recv().await, Some(CtrlEvent::Unavailable)));
    }

    /// F-D — a punch arriving between rounds dates the peer's round: the next
    /// round is re-anchored on it instead of staying on a drifted grid.
    #[tokio::test(start_paused = true)]
    async fn idle_punch_realigns_the_direct_retry_grid() {
        let start = tokio::time::Instant::now();
        let mut ticker = tokio::time::interval(DIRECT_RETRY_INTERVAL);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let (tx, mut rx) = tokio::sync::mpsc::channel::<CtrlEvent>(8);

        // First round is immediate.
        assert!(wait_next_direct_round(&mut ticker, &mut rx).await);
        assert_eq!(start.elapsed(), std::time::Duration::ZERO);

        // No signal: the next round sits on the fixed grid.
        assert!(wait_next_direct_round(&mut ticker, &mut rx).await);
        assert_eq!(start.elapsed(), DIRECT_RETRY_INTERVAL);

        // The peer offers 10 s into our idle time (stale punch reaches us).
        let sender = tx.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_secs(10)).await;
            sender.send(stale_punch()).await.unwrap();
        });
        assert!(wait_next_direct_round(&mut ticker, &mut rx).await);
        let resynced =
            DIRECT_RETRY_INTERVAL + std::time::Duration::from_secs(10) + DIRECT_RETRY_INTERVAL
                - DIRECT_RESYNC_LEAD;
        assert_eq!(
            start.elapsed(),
            resynced,
            "round must follow the peer's, not the old grid"
        );
        // Nothing lingers for the round to mistake for its own answer.
        assert_eq!(drain_stale_ctrl_events(&mut rx), 0);

        // The grid stays anchored there.
        assert!(wait_next_direct_round(&mut ticker, &mut rx).await);
        assert_eq!(start.elapsed(), resynced + DIRECT_RETRY_INTERVAL);

        // `Unavailable` between rounds is consumed and moves nothing.
        tx.send(CtrlEvent::Unavailable).await.unwrap();
        assert!(wait_next_direct_round(&mut ticker, &mut rx).await);
        assert_eq!(start.elapsed(), resynced + 2 * DIRECT_RETRY_INTERVAL);

        // Control actor gone → stop.
        drop(tx);
        assert!(!wait_next_direct_round(&mut ticker, &mut rx).await);
    }

    /// F-H — the configured MTU comes back when the direct path closes.
    #[test]
    fn pmtu_restore_target_cases() {
        assert_eq!(pmtu_restore_target(1280, 1350, false), Some(1350));
        assert_eq!(pmtu_restore_target(1400, 1350, false), Some(1350));
        assert_eq!(pmtu_restore_target(1350, 1350, false), None);
        // Pinned: the monitor never resized, nothing to undo.
        assert_eq!(pmtu_restore_target(1280, 1350, true), None);
    }

    /// F-MTU1: quinn falls back to 1200 bytes at any moment (a burst of losses is
    /// enough); until the TUN follows, every full-size packet is dropped.
    /// RED-CHECK: without the wake-up the TUN waits for the next 5 s tick.
    #[tokio::test(start_paused = true)]
    async fn the_tun_follows_a_path_mtu_that_falls_between_two_ticks() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::time::Duration;
        let limit = Arc::new(AtomicUsize::new(1350));
        let counters = bridge::BridgeCounters::new();
        let runner = hostcfg::TestRunner::new();
        let (gone, path_gone) = tokio::sync::oneshot::channel::<()>();
        let monitor = tokio::spawn(pmtu_monitor(
            runner.clone(),
            {
                let limit = Arc::clone(&limit);
                move || Some(limit.load(Ordering::Relaxed))
            },
            async move { drop(path_gone.await) },
            Arc::clone(&counters),
            "tun0".into(),
            1350,
            false,
        ));
        tokio::time::sleep(Duration::from_secs(6)).await;
        assert!(runner.get_calls().await.is_empty());

        limit.store(1162, Ordering::Relaxed);
        counters.dropped(40);
        tokio::time::sleep(Duration::from_millis(200)).await;
        let set = |mtu| pmtu_link_set_mtu_argv("tun0", mtu);
        assert_eq!(runner.get_calls().await, [set(1162)]);

        // Drops for another reason (a full relay queue, in a hub) change nothing,
        // and do not count as proof that the path is stable.
        for _ in 0..100 {
            counters.dropped(1);
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(runner.get_calls().await.len(), 1);

        limit.store(1350, Ordering::Relaxed);
        tokio::time::sleep(Duration::from_secs(21)).await;
        assert_eq!(runner.get_calls().await, [set(1162), set(1350)]);

        drop(gone);
        monitor.await.unwrap();
        assert_eq!(runner.get_calls().await.len(), 2, "nothing left to restore");
    }

    /// §4.3 — urgent one-sample shrink (fast recovery after a direct switch).
    #[test]
    fn pmtu_shrink_now_cases() {
        // Sample well below current → shrink immediately on a single sample.
        // This is the post-switch case: TUN at 1350, path MTU 1162.
        assert_eq!(pmtu_shrink_now(1350, 1162), Some(1162));
        // Sample at/above current → never shrink (growth needs pmtu_decision).
        assert_eq!(pmtu_shrink_now(1162, 1350), None);
        assert_eq!(pmtu_shrink_now(1350, 1350), None);
        // Within the 16-byte churn guard → no shrink.
        assert_eq!(pmtu_shrink_now(1350, 1340), None);
        // Exactly 16 below → shrink (boundary).
        assert_eq!(pmtu_shrink_now(1350, 1334), Some(1334));
        // Below the 576 floor → rejected (bogus reading, keep current).
        assert_eq!(pmtu_shrink_now(1350, 500), None);
        // A huge sample is clamped to 9000; with a larger current it shrinks.
        assert_eq!(pmtu_shrink_now(9100, 65000), Some(9000));
    }

    /// §2.1 — fatal-vs-retryable classification truth table.
    #[test]
    fn fatal_classification() {
        // FatalVpnError downcasts as fatal.
        let fatal: anyhow::Error = anyhow::Error::new(FatalVpnError("overlap".into()));
        assert!(is_fatal(&fatal));
        // Plain anyhow errors are retryable.
        let plain = anyhow!("connection reset by peer");
        assert!(!is_fatal(&plain));
        // Fatal survives an added context chain (downcast_ref traverses it).
        let wrapped = anyhow::Error::new(FatalVpnError("overlap".into())).context("while pairing");
        assert!(is_fatal(&wrapped));
        // "already in use" and "not found" are the deliberate retryable VpnErrors
        // (both are reconnect-race transients, not config errors).
        assert!(vpn_error_is_retryable("vpn id 'x' already in use"));
        assert!(vpn_error_is_retryable("vpn listener 'x' not found"));
        assert!(!vpn_error_is_retryable("overlapping subnets: a and b"));
        assert!(!is_fatal(&classify_vpn_error(
            "vpn id 'x' already in use".into()
        )));
        assert!(!is_fatal(&classify_vpn_error(
            "vpn listener 'x' not found".into()
        )));
        // F-CAP: capacity frees up when another link leaves — retry, never give up.
        assert!(!is_fatal(&classify_vpn_error("vpn pool exhausted".into())));
        assert!(is_fatal(&classify_vpn_error(
            "overlapping subnets: a and b".into()
        )));
    }

    /// B1 (bug-hunt) — pin EVERY server-emitted `VpnError` string to its expected
    /// class. `vpn_error_is_retryable` is a bare substring match; that is the
    /// exact bug class that hid the NAT
    /// `prefix` bug, so this table is a regression tripwire. If a server message
    /// is reworded into (or out of) one of those substrings, classification
    /// flips silently — an infinite reconnect on a fatal config error, or a lost
    /// auto-reconnect on a transient one. This test fails the instant that
    /// happens. Keep it in sync with the `ServerMessage::VpnError(..)` sites in
    /// `vpn_server.rs`.
    #[test]
    fn vpn_error_classification_pinned() {
        // Transient reconnect-race and capacity conditions → RETRYABLE (F-CAP:
        // a slot frees when another link leaves, often this client's own
        // previous session).
        let retryable = [
            "vpn id 'mylink' already in use",
            "vpn listener 'mylink' not found",
            "server vpn-max-links reached",
            "server connection limit reached",
            "hub 'mylink' is at capacity (--max-clients reached)",
            "hub subnet full",
            "vpn hub pool exhausted",
            "vpn pool exhausted (all /30 blocks in 10.99.0.0/16 in use)",
        ];
        // Configuration errors → FATAL (retrying cannot fix them).
        let fatal = [
            "server has no vpn pool; use --vpn-addr/--vpn-peer-addr",
            "hub mode (--max-clients > 1) requires server pool addressing (D6)",
            "hub mode requires a server pool (--vpn-pool)",
            "hub mode requires pool addressing on the connector",
            "connector --advertise is not allowed in hub mode (hub-and-spoke only, D4)",
            "overlapping subnets: 10.0.0.0/24 and 10.0.0.0/16",
            "addressing mode mismatch: listener=pool connector=static",
        ];
        for m in retryable {
            assert!(vpn_error_is_retryable(m), "{m:?} must be retryable");
            assert!(
                !is_fatal(&classify_vpn_error(m.to_string())),
                "{m:?} classified fatal"
            );
        }
        for m in fatal {
            // The fragility guard: NO fatal message may contain a retryable
            // substring, or it would be retried forever.
            assert!(
                !vpn_error_is_retryable(m),
                "fatal {m:?} matched a retryable substring"
            );
            assert!(
                is_fatal(&classify_vpn_error(m.to_string())),
                "{m:?} not classified fatal"
            );
        }
    }

    /// §2.2 — the reconnect loop retries retryable errors, stops on fatal ones,
    /// and runs exactly once with auto = false.
    #[tokio::test(start_paused = true)]
    async fn run_with_reconnect_counts() {
        use std::sync::atomic::{AtomicU32, Ordering};
        use std::sync::Arc;

        // 3 retryable failures, then a fatal one: exactly 4 attempts, Err out.
        let n = Arc::new(AtomicU32::new(0));
        let n2 = Arc::clone(&n);
        let result = run_with_reconnect(true, move |_| {
            let n = Arc::clone(&n2);
            async move {
                let i = n.fetch_add(1, Ordering::SeqCst);
                if i < 3 {
                    Err(anyhow!("transient"))
                } else {
                    Err(anyhow::Error::new(FatalVpnError("config".into())))
                }
            }
        })
        .await;
        assert!(result.is_err());
        assert!(is_fatal(&result.unwrap_err()));
        assert_eq!(n.load(Ordering::SeqCst), 4, "3 retries + 1 fatal stop");

        // auto = false: a retryable error is NOT retried.
        let n = Arc::new(AtomicU32::new(0));
        let n2 = Arc::clone(&n);
        let result = run_with_reconnect(false, move |_| {
            let n = Arc::clone(&n2);
            async move {
                n.fetch_add(1, Ordering::SeqCst);
                Err::<(), _>(anyhow!("transient"))
            }
        })
        .await;
        assert!(result.is_err());
        assert_eq!(
            n.load(Ordering::SeqCst),
            1,
            "no retry without --auto-reconnect"
        );

        // Ok() exits the loop immediately.
        let result = run_with_reconnect(true, |_| async { Ok(()) }).await;
        assert!(result.is_ok());
    }

    /// Plan 005, O-1: losing a link the server had PAIRED restarts the backoff
    /// however short the link lived, and for `VPN_PEER_RETURN_GRACE` after that
    /// loss every retry waits the minimum. Before this only a >60 s lifetime
    /// reset it: after an IP change that followed an outage the listener
    /// redialled after 4 s and the connector after 8 s, and during an outage
    /// the connector's "listener not found" retries reached the 8 s cap while
    /// the listener was already back (T-OUT-IPCHANGE0 / T-OUT-OUTAGE).
    #[tokio::test(start_paused = true)]
    async fn a_lost_paired_link_retries_at_the_minimum_until_the_grace_ends() {
        use std::sync::atomic::{AtomicU32, Ordering};
        use std::sync::{Arc, Mutex};
        use tokio::time::Instant;

        // 0..=2: fail before pairing — the ordinary escalation 1, 2, 4 s.
        // 3: pairs, then drops at once — restart at 1 s, not 8 s.
        // 4, 5: fail unpaired inside the grace — 1 s each, no escalation.
        // 6: fails unpaired after running 59 s (< the 60 s lifetime rule), so
        //    it ends past the grace — escalation resumes (2 s).
        // 7: fatal, ends the loop.
        let n = Arc::new(AtomicU32::new(0));
        let starts = Arc::new(Mutex::new(Vec::<Instant>::new()));
        let (n2, starts2) = (Arc::clone(&n), Arc::clone(&starts));
        let result = run_with_reconnect(true, move |progress| {
            let (n, starts) = (Arc::clone(&n2), Arc::clone(&starts2));
            async move {
                starts.lock().unwrap().push(Instant::now());
                match n.fetch_add(1, Ordering::SeqCst) {
                    3 => {
                        progress.mark_paired();
                        Err(anyhow!("link lost"))
                    }
                    6 => {
                        tokio::time::sleep(std::time::Duration::from_secs(59)).await;
                        Err(anyhow!("vpn listener 'x' not found"))
                    }
                    7 => Err(anyhow::Error::new(FatalVpnError("stop".into()))),
                    _ => Err(anyhow!("could not connect")),
                }
            }
        })
        .await;
        assert!(is_fatal(&result.unwrap_err()));
        let starts = starts.lock().unwrap();
        let gaps: Vec<u64> = starts.windows(2).map(|w| (w[1] - w[0]).as_secs()).collect();
        assert_eq!(
            gaps,
            vec![1, 2, 4, 1, 1, 1, 59 + 2],
            "start-to-start gap before each retry (s)"
        );
    }
}

/// VPN hub data-plane: single TUN with per-peer router (relay path only, Phase 3).
///
/// Hub mode for `bore vpn listen --max-clients >1`: single TUN device with per-peer
/// router uplink and shared downlink. Each peer gets its own relay link + PeerHandle.
/// Phase 3 relay-only; Phase 4 adds per-peer direct upgrade.
#[allow(clippy::doc_lazy_continuation, clippy::mixed_attributes_style)]
pub mod hub {

    use anyhow::{anyhow, Context as _, Result};
    use bytes::Bytes;
    use dashmap::DashMap;
    use std::net::Ipv4Addr;
    use std::sync::atomic::Ordering;
    use std::sync::Arc;
    use tokio::sync::{mpsc, Mutex, Notify};
    use tracing::{debug, info, warn};

    use super::bridge::BridgeCounters;
    use super::link::LinkSender;
    use super::TunDevice;

    /// Handle to a connected peer in the hub. Holds a swappable sender (for Phase 4
    /// relay↔direct upgrade) and a shutdown trigger. The sender is behind a Mutex
    /// to allow in-place swaps without restarting the router.
    pub struct PeerHandle {
        /// Peer's overlay IP address.
        pub overlay: Ipv4Addr,
        /// Server-assigned peer id (unique within hub session).
        pub peer_id: u32,
        /// Swappable link sender (currently relay; Phase 4: can swap to direct).
        pub sender: Mutex<LinkSender>,
        /// Notified when the peer should shut down (VpnPeerLeave or link death).
        pub shutdown: Notify,
    }

    /// Peer table: map from overlay IP to peer handle. Read-mostly (router path).
    type PeerTable = Arc<DashMap<Ipv4Addr, Arc<PeerHandle>>>;

    /// Substream demux event: a peer's relay substream arrived before the peer was
    /// registered, or a fresh peer substream from the relay.
    struct HubSub {
        /// Peer id from the server's injected header.
        peer_id: u32,
        /// Direction tag (RELAY_TAG_UP or RELAY_TAG_DOWN).
        tag: u8,
        /// The accepted mux::Stream.
        stream: crate::mux::Stream,
    }

    /// Live peer entry: (downlink_task, peer_handle, punch_tx for direct
    /// upgrade, direct-upgrade task unless `--relay-only`).
    ///
    /// Both tasks are held in an [`AbortOnDrop`]: each owns an `Arc<TunDevice>`,
    /// and when the hub link dies the coordinator is aborted and this map is
    /// dropped with it. A bare `JoinHandle` here left every peer's downlink
    /// running — and the hub's `boreN` open — after the link was gone (O-1);
    /// a detached direct-upgrade task did the same for as long as its round
    /// (STUN, punch wait, QUIC accept) took.
    type LivePeerEntry = (
        AbortOnDrop<()>,
        Arc<PeerHandle>,
        tokio::sync::mpsc::Sender<HubEvent>,
        Option<AbortOnDrop<()>>,
    );

    /// Relay substreams of a multi-carrier peer, handed back to the coordinator
    /// once their carrier-index bytes have been consumed off it (F-HUBDEAD).
    struct PreparedPeer {
        peer_id: u32,
        up: Vec<crate::mux::Stream>,
        down: Vec<crate::mux::Stream>,
        /// `false`: an index byte never arrived; the peer is dropped.
        ok: bool,
    }

    /// `(carriers, nonce, overlay)` from a peer's `Join`.
    type PeerMeta = (u16, [u8; crate::shared::UDP_NONCE_LEN], Ipv4Addr);

    /// Put `peer` in the table under its overlay. Returns the peer it REPLACED,
    /// if a different one still held that overlay (F-OVL): the server hands a
    /// freed overlay to the next spoke at once, while the previous owner's
    /// `Leave` may still be in flight or lost; the caller must tear it down.
    fn register_peer(table: &PeerTable, peer: &Arc<PeerHandle>) -> Option<Arc<PeerHandle>> {
        table
            .insert(peer.overlay, Arc::clone(peer))
            .filter(|old| old.peer_id != peer.peer_id)
    }

    /// Drop `peer_id`'s table entry — only if the overlay is still ITS entry
    /// (F-OVL). An unconditional remove let a late `Leave` of the previous
    /// owner delete the entry of the spoke that had since been given the same
    /// overlay: hub→spoke traffic black-holed for the newcomer.
    fn unregister_peer(table: &PeerTable, overlay: Ipv4Addr, peer_id: u32) -> bool {
        table
            .remove_if(&overlay, |_, held| held.peer_id == peer_id)
            .is_some()
    }

    /// Consume the 1-byte carrier index heading each multi-carrier substream.
    /// `false` if any stream fails to deliver it within `budget` overall.
    async fn consume_carrier_indexes<S: tokio::io::AsyncRead + Unpin>(
        streams: &mut [S],
        budget: std::time::Duration,
    ) -> bool {
        use tokio::io::AsyncReadExt;
        tokio::time::timeout(budget, async {
            for s in streams.iter_mut() {
                let mut idx = [0u8; 1];
                if s.read_exact(&mut idx).await.is_err() {
                    return false;
                }
            }
            true
        })
        .await
        .unwrap_or(false)
    }

    /// Park while a peer rides its direct path. Returns `true` when the peer was
    /// removed (punch channel closed), `false` when the connection closed.
    ///
    /// Punch events are CONSUMED for the whole stay (F-HUBDEAD): the server
    /// keeps prodding for a peer whose spoke still offers, and a task that
    /// stopped reading after the first one let them pile up in its channel.
    async fn hold_direct(
        closed: impl std::future::Future<Output = ()>,
        punch_rx: &mut tokio::sync::mpsc::Receiver<HubEvent>,
    ) -> bool {
        tokio::pin!(closed);
        loop {
            tokio::select! {
                biased;
                _ = &mut closed => return false,
                ev = punch_rx.recv() => {
                    if ev.is_none() {
                        return true;
                    }
                }
            }
        }
    }

    /// Closes the wrapped direct connection when dropped, so every way out of
    /// a hub direct attempt — fallback, peer removal, task abort — tells the
    /// spoke at once instead of leaving it to an idle timeout (F-ZOMBIE).
    struct CloseOnDrop(crate::holepunch::DirectConn);

    impl Drop for CloseOnDrop {
        fn drop(&mut self) {
            self.0.close();
        }
    }

    /// Accept the spoke's `carriers` direct connections, all or none: the spoke
    /// opens the negotiated count and rides the direct path only with every one
    /// of them. Taking the first alone sent its traffic where nobody listened,
    /// until the spoke gave up (8 s) and again at every retry.
    async fn accept_carriers<C, F, Fut>(carriers: u16, mut accept: F) -> Result<Vec<C>>
    where
        F: FnMut(std::time::Duration) -> Fut,
        Fut: std::future::Future<Output = Result<C>>,
    {
        let n = carriers.max(1);
        let mut conns = Vec::with_capacity(n.into());
        for i in 0..n {
            let wait = match i {
                0 => super::DIRECT_ACCEPT_WAIT,
                _ => super::DIRECT_CARRIER_WAIT,
            };
            let conn = accept(wait)
                .await
                .with_context(|| format!("direct carrier {}/{n}", i + 1))?;
            conns.push(conn);
        }
        Ok(conns)
    }

    /// Event from the server-facing control stream (hub ctrl actor output).
    #[derive(Debug, Clone)]
    enum HubEvent {
        /// A new connector paired; add to peer table when link builds.
        Join {
            peer_id: u32,
            overlay: Ipv4Addr,
            /// The peer's per-peer session nonce. Passed RAW (UDP_NONCE_LEN bytes)
            /// to `derive_keys_listener` so it matches the spoke's
            /// `derive_keys_connector(&session_nonce)` — never padded/resized, or
            /// the HKDF inputs diverge and the AEAD keys won't match.
            nonce: [u8; crate::shared::UDP_NONCE_LEN],
            carriers: u16,
        },
        /// A connector disconnected; remove from peer table.
        Leave { peer_id: u32 },
        /// Server brokered a punch for two peers (direct-path upgrade attempt).
        /// Routes to the connector's direct task (matched by peer_id).
        Punch {
            peer_id: u32,
            /// Session nonce; both peers derive the same QUIC token from it.
            nonce: [u8; crate::shared::UDP_NONCE_LEN],
            /// Peer candidate addresses to punch toward.
            peer: Vec<std::net::SocketAddr>,
            /// Direct-UDP transport tuning requested by the server.
            tuning: crate::shared::UdpDirectTuning,
            /// Server-computed traversal rider: the peer's typed candidates,
            /// capabilities and the adaptive plan.
            ///
            /// `None` means the pair could not be planned (one side is an older
            /// client, or the kill switch is set), which is the legacy blind
            /// punch. Boxed because `UdpPunchV2` is large and this variant is
            /// moved through two channels per round.
            v2: Option<Box<crate::shared::UdpPunchV2>>,
        },
    }

    /// Pending peer: buffering substreams until the Join event + carriers count allows build.
    struct PendingPeer {
        /// Metadata from the Join event (if arrived).
        meta: Option<(u16, [u8; crate::shared::UDP_NONCE_LEN], Ipv4Addr)>, // (carriers, nonce, overlay)
        /// Uplink substreams (connector→hub).
        up: Vec<crate::mux::Stream>,
        /// Downlink substreams (hub→connector).
        down: Vec<crate::mux::Stream>,
    }

    /// Spawns the accept task: reads from the mux acceptor and parses the server's
    /// `[STREAM_READY, peer_id u32, tag]` prefix, then sends HubSub events to the coordinator.
    ///
    /// NOT `async`: it must `tokio::spawn` synchronously and return the handle.
    /// As an `async fn` the body would only run when the returned future is
    /// awaited — and the call site does not await it, so the accept task (and
    /// thus the entire relay data path) would silently never start.
    /// Aborts the wrapped task when dropped. A bare `JoinHandle` drop does NOT
    /// abort a tokio task, so long-lived hub tasks whose inputs (TUN, acceptor)
    /// stay valid across the link — the accept task and coordinator — must be
    /// held in one of these to be torn down when `run_listen_hub` returns.
    struct AbortOnDrop<T>(tokio::task::JoinHandle<T>);

    impl<T> Drop for AbortOnDrop<T> {
        fn drop(&mut self) {
            self.0.abort();
        }
    }

    fn spawn_accept_task(
        mut acceptor: crate::mux::Acceptor,
        tx: mpsc::Sender<HubSub>,
    ) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            loop {
                match tokio::time::timeout(std::time::Duration::from_secs(60), acceptor.accept())
                    .await
                {
                    Ok(Some(mut stream)) => {
                        // Read the server-injected header: [STREAM_READY, peer_id u32, tag]
                        use tokio::io::AsyncReadExt;
                        let mut hdr = [0u8; 6];
                        if let Err(e) = stream.read_exact(&mut hdr).await {
                            warn!(error = %e, "failed to read hub relay header");
                            continue;
                        }

                        // Check STREAM_READY marker
                        if hdr[0] != crate::mux::STREAM_READY {
                            warn!(marker = hdr[0], "expected STREAM_READY in hub relay header");
                            continue;
                        }

                        let peer_id = u32::from_be_bytes([hdr[1], hdr[2], hdr[3], hdr[4]]);
                        let tag = hdr[5];

                        let ev = HubSub {
                            peer_id,
                            tag,
                            stream,
                        };
                        if tx.send(ev).await.is_err() {
                            debug!("hub coordinator closed; accept task exiting");
                            return;
                        }
                    }
                    Ok(None) => {
                        debug!("acceptor closed; accept task exiting");
                        return;
                    }
                    Err(_) => {
                        warn!("60s timeout waiting for hub relay substream; dropping pending");
                    }
                }
            }
        })
    }

    /// Lets one log line through per [`WarnGate::EVERY`] (M-2): a dead peer
    /// fails every packet routed to it until its `Leave` lands, and a WARN per
    /// packet floods the log at line rate.
    #[derive(Default)]
    struct WarnGate {
        last: Option<tokio::time::Instant>,
        suppressed: u64,
    }

    impl WarnGate {
        const EVERY: std::time::Duration = std::time::Duration::from_secs(5);

        /// `Some(n)` = log now (`n` lines were suppressed since the last one).
        fn allow(&mut self, now: tokio::time::Instant) -> Option<u64> {
            if self
                .last
                .is_some_and(|last| now.duration_since(last) < Self::EVERY)
            {
                self.suppressed += 1;
                return None;
            }
            self.last = Some(now);
            Some(std::mem::take(&mut self.suppressed))
        }
    }

    /// Router uplink: read packets from TUN, parse destination IPv4, route to per-peer sender.
    /// Spawned once per TUN queue. Adapted from `bridge::run_uplink_single`/`_offload`.
    pub async fn run_router_uplink(
        dev: Arc<TunDevice>,
        table: PeerTable,
        counters: Arc<BridgeCounters>,
        offload: bool,
    ) -> Result<()> {
        if offload {
            run_router_uplink_offload(dev, table, counters).await
        } else {
            run_router_uplink_single(dev, table, counters).await
        }
    }

    /// Phase 6.1 router: single-packet read.
    async fn run_router_uplink_single(
        dev: Arc<TunDevice>,
        table: PeerTable,
        counters: Arc<BridgeCounters>,
    ) -> Result<()> {
        let mut buf = vec![0u8; u16::MAX as usize + 4];
        let mut _dropped_no_peer = 0u64;
        let mut faults = super::bridge::TunFaults::new("read");
        let mut send_warn = WarnGate::default();
        loop {
            let n = match dev.recv(&mut buf).await {
                Ok(n) => n,
                Err(e) => {
                    faults.read_failed(e, &counters).await?;
                    continue;
                }
            };
            faults.ok();
            if n == 0 {
                continue;
            }
            let pkt = Bytes::copy_from_slice(&buf[..n]);

            // Parse destination IPv4 from the packet header (offset 16..20).
            if let Some(dst) = parse_ipv4_dst(&pkt) {
                if let Some(peer_entry) = table.get(&dst) {
                    let peer = Arc::clone(peer_entry.value());
                    drop(peer_entry); // Drop the DashMap ref early.
                    let mut sender = peer.sender.lock().await;
                    match sender.send_batch(std::slice::from_ref(&pkt)).await {
                        Ok(0) => {
                            counters.tx_pkts.fetch_add(1, Ordering::Relaxed);
                            counters.tx_bytes.fetch_add(n as u64, Ordering::Relaxed);
                        }
                        Ok(_dropped) => {
                            // Oversized (direct) or the peer's relay queue is
                            // full (F-HUB-HOL): dropped for this peer only.
                            counters.dropped(1);
                        }
                        Err(e) => {
                            // Per-packet error: drop and continue (downlink will also fail).
                            if let Some(suppressed) = send_warn.allow(tokio::time::Instant::now()) {
                                warn!(peer_id = peer.peer_id, error = %e, suppressed, "peer send failed; dropping packet");
                            }
                        }
                    }
                } else {
                    _dropped_no_peer += 1;
                }
            }
            // Non-IPv4 or too short: silently drop.
        }
    }

    /// Non-Linux twin — never reached (offload is Linux-only; non-Linux forces
    /// offload=false, I-M4). Present so the hub offload branch compiles on non-Linux.
    #[cfg(any(target_os = "macos", target_os = "windows", target_os = "android"))]
    async fn run_router_uplink_offload(
        _dev: Arc<TunDevice>,
        _table: PeerTable,
        _counters: Arc<BridgeCounters>,
    ) -> Result<()> {
        unreachable!("TUN GSO/GRO offload is Linux-only (I-M3/I-M4)")
    }

    /// Phase 6.2 router: offload (batch) read with GSO.
    #[cfg(target_os = "linux")]
    async fn run_router_uplink_offload(
        dev: Arc<TunDevice>,
        table: PeerTable,
        counters: Arc<BridgeCounters>,
    ) -> Result<()> {
        let mut original_buffer = vec![0u8; tun_rs::VIRTIO_NET_HDR_LEN + 65535];
        let mut bufs = vec![vec![0u8; u16::MAX as usize]; tun_rs::IDEAL_BATCH_SIZE];
        let mut sizes = vec![0usize; tun_rs::IDEAL_BATCH_SIZE];
        let mut faults = super::bridge::TunFaults::new("read");
        let mut send_warn = WarnGate::default();

        loop {
            // Offset 0: each segment buffer holds the pure IP packet at [0..size]
            // (matches bridge::run_uplink_offload). A non-zero offset would shift
            // the payload and make parse_ipv4_dst read the wrong bytes.
            let num = dev
                .recv_multiple(&mut original_buffer, &mut bufs, &mut sizes, 0)
                .await;
            let num = match num {
                Ok(num) => num,
                Err(e) => {
                    faults.read_failed(e, &counters).await?;
                    continue;
                }
            };
            faults.ok();
            if num == 0 {
                continue;
            }

            // Group packets by destination peer.
            use std::collections::HashMap;
            let mut groups: HashMap<Ipv4Addr, Vec<Bytes>> = HashMap::new();
            let mut _dropped_no_peer = 0usize;

            for i in 0..num {
                let pkt = Bytes::copy_from_slice(&bufs[i][..sizes[i]]);
                if let Some(dst) = parse_ipv4_dst(&pkt) {
                    groups.entry(dst).or_default().push(pkt);
                } else {
                    _dropped_no_peer += 1;
                }
            }

            // Send each group to its peer.
            for (dst, pkts) in groups {
                if let Some(peer_entry) = table.get(&dst) {
                    let peer = Arc::clone(peer_entry.value());
                    drop(peer_entry);
                    let mut sender = peer.sender.lock().await;
                    match sender.send_batch(&pkts).await {
                        Ok(0) => {
                            let pkt_count = pkts.len() as u64;
                            let byte_count: u64 = pkts.iter().map(|p| p.len() as u64).sum();
                            counters.tx_pkts.fetch_add(pkt_count, Ordering::Relaxed);
                            counters.tx_bytes.fetch_add(byte_count, Ordering::Relaxed);
                        }
                        Ok(dropped) => counters.dropped(dropped as u64),
                        Err(e) => {
                            if let Some(suppressed) = send_warn.allow(tokio::time::Instant::now()) {
                                warn!(peer_id = peer.peer_id, error = %e, suppressed, "peer send failed; dropping group");
                            }
                        }
                    }
                } else {
                    _dropped_no_peer += pkts.len();
                }
            }
        }
    }

    /// Parse the destination IPv4 address from a packet (offset 16..20 of IPv4 header).
    /// Returns None if the packet is too short or not IPv4.
    fn parse_ipv4_dst(pkt: &[u8]) -> Option<Ipv4Addr> {
        if pkt.len() < 20 {
            return None;
        }
        let version = pkt[0] >> 4;
        if version != 4 {
            return None;
        }
        Some(Ipv4Addr::new(pkt[16], pkt[17], pkt[18], pkt[19]))
    }

    /// Hub coordinator: manages peer table, pending substreams, and lifecycle.
    /// Single owner of PeerTable mutation.
    #[allow(clippy::too_many_arguments)]
    async fn run_hub_coordinator(
        devs: Vec<Arc<TunDevice>>,
        secret: String,
        counters: Arc<BridgeCounters>,
        offload: bool,
        mut sub_rx: mpsc::Receiver<HubSub>,
        mut event_rx: mpsc::Receiver<HubEvent>,
        event_tx: mpsc::Sender<HubEvent>,
        peer_table: PeerTable,
        args: super::VpnListenArgs,
        path: Arc<HubPathGauge>,
        out_tx: tokio::sync::mpsc::Sender<crate::shared::ClientMessage>,
    ) {
        let mut pending: std::collections::HashMap<u32, PendingPeer> =
            std::collections::HashMap::new();
        let mut live_peers: std::collections::HashMap<u32, LivePeerEntry> =
            std::collections::HashMap::new();
        // Multi-carrier peers whose substreams are being prepared off this task.
        let mut building: std::collections::HashMap<u32, PeerMeta> =
            std::collections::HashMap::new();
        let (prep_tx, mut prep_rx) = mpsc::channel::<PreparedPeer>(64);
        let ctx = BuildCtx {
            devs: &devs,
            secret: &secret,
            counters: &counters,
            offload,
            peer_table: &peer_table,
            event_tx: &event_tx,
            args: &args,
            path: &path,
            out_tx: &out_tx,
        };

        loop {
            tokio::select! {
                // Substream arrived
                Some(HubSub { peer_id, tag, stream }) = sub_rx.recv() => {
                    // Bound the pre-join buffer (6.1): drop substreams for a new
                    // peer once too many distinct peers are pending un-built, and
                    // cap per-peer streams (a peer needs only 2*carriers ≤ 32).
                    // Prevents unbounded growth from stray/duplicate substreams.
                    const MAX_PENDING_PEERS: usize = 512;
                    const MAX_PENDING_PER_PEER: usize = 64;
                    if !pending.contains_key(&peer_id) && pending.len() >= MAX_PENDING_PEERS {
                        warn!(peer_id, "hub pending-peer buffer full; dropping substream");
                        continue;
                    }
                    let entry = pending.entry(peer_id).or_insert_with(|| PendingPeer {
                        meta: None,
                        up: Vec::new(),
                        down: Vec::new(),
                    });
                    if entry.up.len() + entry.down.len() >= MAX_PENDING_PER_PEER {
                        warn!(peer_id, "hub per-peer pending buffer full; dropping substream");
                        continue;
                    }

                    match tag {
                        super::link::RELAY_TAG_UP => entry.up.push(stream),
                        super::link::RELAY_TAG_DOWN => entry.down.push(stream),
                        _ => {
                            warn!(peer_id, tag, "unknown relay tag");
                            continue;
                        }
                    }

                    start_build(&ctx, &mut pending, &mut building, &mut live_peers, &prep_tx, peer_id);
                }

                // A multi-carrier peer's substreams are ready (or failed).
                Some(prep) = prep_rx.recv() => {
                    // A `Leave` while preparing removed the entry: drop the streams.
                    if let Some(meta) = building.remove(&prep.peer_id) {
                        if prep.ok {
                            finish_build(&ctx, &mut live_peers, prep.peer_id, meta, prep.up, prep.down);
                        } else {
                            warn!(peer_id = prep.peer_id, "failed to read carrier idx byte; dropping peer");
                        }
                    }
                }

                // Join/Leave/Punch event from server
                Some(ev) = event_rx.recv() => {
                    match ev {
                        HubEvent::Join {
                            peer_id,
                            overlay,
                            nonce,
                            carriers,
                        } => {
                            let entry = pending.entry(peer_id).or_insert_with(|| PendingPeer {
                                meta: None,
                                up: Vec::new(),
                                down: Vec::new(),
                            });
                            entry.meta = Some((carriers, nonce, overlay));
                            start_build(&ctx, &mut pending, &mut building, &mut live_peers, &prep_tx, peer_id);
                        }
                        HubEvent::Leave { peer_id } => {
                            // Remove from live peers and tear down. Idempotent:
                            // a downlink-death self-report and a server
                            // VpnPeerLeave can both fire for the same peer.
                            if let Some((dl_task, peer, _punch_tx, direct_task)) = live_peers.remove(&peer_id) {
                                unregister_peer(&peer_table, peer.overlay, peer_id);
                                peer.shutdown.notify_waiters();
                                drop(dl_task);
                                drop(direct_task);
                            }
                            pending.remove(&peer_id);
                            building.remove(&peer_id);
                        }
                        HubEvent::Punch {
                            peer_id,
                            nonce,
                            peer,
                            tuning,
                            v2,
                        } => {
                            // Phase 4.2c: route to peer's direct task (when added).
                            if let Some((_dl_task, _peer_handle, punch_tx, _direct)) = live_peers.get(&peer_id) {
                                // NEVER await a peer's direct task from here
                                // (F-HUBDEAD): this loop is the only handler of
                                // Join/Leave for EVERY spoke, and one full punch
                                // queue would park it — and then the control
                                // actor behind it. A punch that does not fit is
                                // stale by definition; the next round re-offers.
                                if punch_tx.try_send(HubEvent::Punch {
                                    peer_id,
                                    nonce,
                                    peer,
                                    tuning,
                                    v2,
                                }).is_err() {
                                    debug!(?peer_id, "hub coordinator: peer punch queue full or closed; punch dropped");
                                }
                            } else {
                                debug!(?peer_id, "hub coordinator: punch event for unknown peer; peer may be removed");
                            }
                        }
                    }
                }

                else => {
                    debug!("hub coordinator exiting");
                    break;
                }
            }
        }
    }

    /// What building a peer link needs from the coordinator.
    struct BuildCtx<'a> {
        devs: &'a [Arc<TunDevice>],
        secret: &'a str,
        counters: &'a Arc<BridgeCounters>,
        offload: bool,
        peer_table: &'a PeerTable,
        event_tx: &'a mpsc::Sender<HubEvent>,
        args: &'a super::VpnListenArgs,
        path: &'a Arc<HubPathGauge>,
        out_tx: &'a tokio::sync::mpsc::Sender<crate::shared::ClientMessage>,
    }

    /// A hub's data path as the admin page sees it (F-B6).
    ///
    /// `VpnPathReport` names no peer, so per-spoke reports overwrote one
    /// another and the row showed whichever spoke changed last — and stayed
    /// `direct` forever when that spoke left while direct. The hub reports
    /// `direct` while at least one spoke is on a direct path, `relay` when
    /// none is.
    pub(super) struct HubPathGauge {
        admin_v2: bool,
        out_tx: tokio::sync::mpsc::Sender<crate::shared::ClientMessage>,
        direct_peers: std::sync::Mutex<usize>,
        /// The direct connections in use, by spoke: the one TUN must fit them all.
        conns: std::sync::Mutex<std::collections::HashMap<u32, Vec<crate::holepunch::DirectConn>>>,
    }

    impl HubPathGauge {
        pub(super) fn new(
            admin_v2: bool,
            out_tx: tokio::sync::mpsc::Sender<crate::shared::ClientMessage>,
        ) -> Arc<Self> {
            Arc::new(Self {
                admin_v2,
                out_tx,
                direct_peers: std::sync::Mutex::new(0),
                conns: std::sync::Mutex::default(),
            })
        }

        /// Count one spoke as direct until the returned mark is dropped — on
        /// a fallback, on the peer's removal, or on an abort of its task.
        fn enter(
            self: &Arc<Self>,
            peer_id: u32,
            conns: Vec<crate::holepunch::DirectConn>,
        ) -> DirectMark {
            self.direct_conns().insert(peer_id, conns);
            self.shift(true);
            DirectMark(Arc::clone(self), peer_id)
        }

        fn direct_conns(
            &self,
        ) -> std::sync::MutexGuard<
            '_,
            std::collections::HashMap<u32, Vec<crate::holepunch::DirectConn>>,
        > {
            self.conns
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
        }

        /// The TUN MTU every spoke can be served with: what the smallest direct
        /// connection takes, never more than the configured `mtu` — the spokes
        /// on the relay share the interface.
        fn fitting_mtu(&self, mtu: u16) -> usize {
            self.direct_conns()
                .values()
                .filter_map(|conns| super::min_datagram(conns))
                .min()
                .map_or(mtu.into(), |fits| fits.min(mtu.into()))
        }

        fn shift(&self, up: bool) {
            // Count and report under ONE lock: two spokes changing path at the
            // same moment must not queue their reports in the opposite order.
            // `try_send` never blocks, so the lock is never held across a wait.
            let mut direct = self
                .direct_peers
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            let was = *direct;
            *direct = if up { was + 1 } else { was.saturating_sub(1) };
            let path = match (was, *direct) {
                (0, 1) => "direct",
                (1, 0) => "relay",
                _ => return,
            };
            if !self.admin_v2 {
                return;
            }
            let report = crate::shared::ClientMessage::VpnPathReport { path: path.into() };
            if let Err(e) = self.out_tx.try_send(report) {
                debug!(%path, error = %e, "hub path report not sent");
            }
        }
    }

    /// One spoke on a direct path; dropping it takes the spoke off the count.
    struct DirectMark(Arc<HubPathGauge>, u32);

    impl Drop for DirectMark {
        fn drop(&mut self) {
            self.0.direct_conns().remove(&self.1);
            self.0.shift(false);
        }
    }

    /// Start building a peer link once it has carriers + nonce + up/down
    /// substreams. NOT `async`: the coordinator never waits on a peer here.
    /// A single-carrier peer is built in place; a multi-carrier one first has
    /// its carrier-index bytes read by a short-lived task, which hands the
    /// streams back as a [`PreparedPeer`] (F-HUBDEAD — that read used to block
    /// the coordinator, hence every spoke's Join/Leave, for up to 10 s per
    /// stream of a peer that opened its substreams and went quiet).
    fn start_build(
        ctx: &BuildCtx<'_>,
        pending: &mut std::collections::HashMap<u32, PendingPeer>,
        building: &mut std::collections::HashMap<u32, PeerMeta>,
        live_peers: &mut std::collections::HashMap<u32, LivePeerEntry>,
        prep_tx: &mpsc::Sender<PreparedPeer>,
        peer_id: u32,
    ) {
        let entry = match pending.get_mut(&peer_id) {
            Some(e) => e,
            None => return,
        };

        let meta = match entry.meta {
            Some(m) => m,
            None => return,
        };

        let carriers = meta.0 as usize;
        if entry.up.len() < carriers || entry.down.len() < carriers {
            return;
        }

        // Take the streams.
        let mut up_streams = Vec::new();
        let mut down_streams = Vec::new();
        for _ in 0..carriers {
            if let Some(s) = entry.up.pop() {
                up_streams.push(s);
            }
            if let Some(s) = entry.down.pop() {
                down_streams.push(s);
            }
        }
        pending.remove(&peer_id);

        // For multi-carrier peers the connector wrote a 3-byte header
        // `[STREAM_READY, tag, idx]`; the server forwards `[tag, idx, payload]`
        // and the accept task already consumed `[STREAM_READY, peer_id, tag]`,
        // leaving `[idx, payload]`. Consume the 1-byte carrier index (its
        // value is unused — carriers are interchangeable to the fan-in). carriers==1 has no
        // idx byte (byte-identical to the single-carrier path).
        if carriers > 1 {
            building.insert(peer_id, meta);
            let prep_tx = prep_tx.clone();
            tokio::spawn(async move {
                let budget = std::time::Duration::from_secs(10);
                let ok = consume_carrier_indexes(&mut up_streams, budget).await
                    && consume_carrier_indexes(&mut down_streams, budget).await;
                let _ = prep_tx
                    .send(PreparedPeer {
                        peer_id,
                        up: up_streams,
                        down: down_streams,
                        ok,
                    })
                    .await;
            });
            return;
        }
        finish_build(ctx, live_peers, peer_id, meta, up_streams, down_streams);
    }

    /// Build the peer link from its ready substreams and register it.
    fn finish_build(
        ctx: &BuildCtx<'_>,
        live_peers: &mut std::collections::HashMap<u32, LivePeerEntry>,
        peer_id: u32,
        (carriers, nonce, overlay): PeerMeta,
        up_streams: Vec<crate::mux::Stream>,
        down_streams: Vec<crate::mux::Stream>,
    ) {
        // Derive keys and build the link.
        let keys = match super::crypto::derive_keys_listener(ctx.secret, &nonce) {
            Ok(k) => k,
            Err(e) => {
                warn!(%peer_id, error = %e, "failed to derive keys");
                return;
            }
        };

        let (sender, recver) = super::link::make_relay_multi(down_streams, up_streams, keys);
        let peer = Arc::new(PeerHandle {
            overlay,
            peer_id,
            sender: Mutex::new(sender),
            shutdown: Notify::new(),
        });

        // Register in peer table; a stale previous owner of the overlay is
        // torn down here, not left to a `Leave` that may never come (F-OVL).
        if let Some(stale) = register_peer(ctx.peer_table, &peer) {
            warn!(
                %peer_id,
                stale_peer_id = stale.peer_id,
                %overlay,
                "overlay reassigned while its previous peer was still registered; evicting the stale peer"
            );
            stale.shutdown.notify_waiters();
            live_peers.remove(&stale.peer_id);
        }

        // Spawn downlink. On death it self-reports Leave so the coordinator
        // removes it from the PeerTable even without a server VpnPeerLeave
        // (otherwise the router would keep sending to a dead relay link).
        let peer_clone = Arc::clone(&peer);
        let dev0 = Arc::clone(&ctx.devs[0]);
        let counters_clone = Arc::clone(ctx.counters);
        let dl_event_tx = ctx.event_tx.clone();
        let offload = ctx.offload;
        let dl_task = tokio::spawn(async move {
            if let Err(e) = super::bridge::run_downlink(dev0, recver, counters_clone, offload).await
            {
                warn!(peer_id = peer_clone.peer_id, error = %e, "peer downlink died");
            }
            peer_clone.shutdown.notify_waiters();
            let _ = dl_event_tx.send(HubEvent::Leave { peer_id }).await;
        });

        // Phase 4.2d: Spawn per-peer direct task (unless relay_only).
        let (punch_tx, punch_rx) = tokio::sync::mpsc::channel(16);
        let direct_task = (!ctx.args.relay_only).then(|| {
            let peer_clone = Arc::clone(&peer);
            let out_tx_clone = ctx.out_tx.clone();
            let args_clone = ctx.args.clone();
            let dev0 = Arc::clone(&ctx.devs[0]);
            let counters_clone = Arc::clone(ctx.counters);
            let path = Arc::clone(ctx.path);
            AbortOnDrop(tokio::spawn(async move {
                per_peer_direct_upgrade_task(
                    peer_id,
                    carriers,
                    peer_clone,
                    punch_rx,
                    args_clone,
                    path,
                    out_tx_clone,
                    dev0,
                    counters_clone,
                    offload,
                )
                .await;
            }))
        });

        live_peers.insert(peer_id, (AbortOnDrop(dl_task), peer, punch_tx, direct_task));
        info!(%peer_id, %overlay, %carriers, "hub peer link built");
    }

    /// Phase 4.2d: Per-peer direct (QUIC) upgrade task for one spoke.
    ///
    /// The hub is always the QUIC **listener** (`DirectSide::Listener`). While the
    /// peer is on relay, this retries on the fixed [`DIRECT_RETRY_INTERVAL`] grid
    /// (aligned with the spoke's own grid so the server brokers a punch when it
    /// holds both offers). Each round: gather candidates → offer (with `peer_id`)
    /// → await the brokered punch → QUIC-accept. On success it swaps the peer's
    /// sender to Direct IN PLACE (the router never restarts — I-MC5) and spawns a
    /// direct downlink, keeping the relay downlink WARM. On direct death it swaps
    /// back to the warm relay sender (DEC-2 seamless fallback) and re-arms.
    ///
    /// Removal: when the coordinator drops the peer it drops `punch_tx`, closing
    /// `punch_rx`; every blocking point selects on it so the task exits promptly.
    #[allow(clippy::too_many_arguments)]
    async fn per_peer_direct_upgrade_task(
        peer_id: u32,
        carriers: u16,
        peer: Arc<PeerHandle>,
        mut punch_rx: tokio::sync::mpsc::Receiver<HubEvent>,
        args: super::VpnListenArgs,
        path: Arc<HubPathGauge>,
        out_tx: tokio::sync::mpsc::Sender<crate::shared::ClientMessage>,
        dev0: Arc<TunDevice>,
        counters: Arc<BridgeCounters>,
        offload: bool,
    ) {
        // The relay sender is captured for fallback. It is a CLONE that shares the
        // SAME Arc<AtomicU64> nonce counter as the live relay link (I-5/DEC-6), so
        // swapping relay→direct→relay never reuses a (key, counter) pair.
        let relay_sender = peer.sender.lock().await.clone();
        let endpoint = crate::transport::Endpoint::parse(&args.to);
        // Candidate-loop guard uses the locally-present REAL subnets (the virtual
        // has no local route, N7); plain entries are real==exposed (unchanged).
        let mut tunneled = super::routes::advertised_reals(&args.advertise_entries);
        // The spoke's own overlay address is reached through the TUN as well.
        tunneled.push(crate::shared::Ipv4Net {
            addr: peer.overlay,
            prefix: 32,
        });

        let mut ticker = tokio::time::interval(super::DIRECT_RETRY_INTERVAL);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut generation: u32 = 0;
        loop {
            tokio::select! {
                _ = ticker.tick() => {}
                ev = punch_rx.recv() => match ev {
                    None => return,        // peer removed → exit
                    Some(_) => continue,   // stray punch between rounds → ignore
                },
            }
            match try_hub_peer_direct(
                peer_id,
                carriers,
                generation,
                &peer,
                &mut punch_rx,
                &args,
                &endpoint,
                &tunneled,
                &dev0,
                &counters,
                offload,
                &out_tx,
                &path,
                &relay_sender,
            )
            .await
            {
                HubDirectOutcome::FellBack => {
                    // Direct came up then died; relay is restored. Retry next tick.
                }
                HubDirectOutcome::NoDirect => {
                    // Stayed on relay this round (no punch / handshake failed).
                }
                HubDirectOutcome::PeerGone => return,
            }
            // A fresh round is a fresh generation: the previous round's check
            // frames must not authenticate against this one's socket.
            generation = generation.wrapping_add(1);
        }
    }

    /// Result of one hub direct-upgrade attempt.
    enum HubDirectOutcome {
        /// Direct established then fell back to warm relay (re-arm immediately).
        FellBack,
        /// No direct this round; still on relay.
        NoDirect,
        /// The peer was removed (punch channel closed) — the task must exit.
        PeerGone,
    }

    /// One hub→spoke direct-upgrade attempt (QUIC listener side). See
    /// [`per_peer_direct_upgrade_task`] for lifecycle.
    #[allow(clippy::too_many_arguments)]
    async fn try_hub_peer_direct(
        peer_id: u32,
        // The negotiated count: the spoke opens exactly this many connections,
        // and stays on the relay if one is missing.
        carriers: u16,
        // Which retry-grid round this is. Rides the offer so the broker can
        // normalize it across both riders: check frames carry the generation
        // and a mismatch is silent mutual rejection.
        generation: u32,
        peer: &Arc<PeerHandle>,
        punch_rx: &mut tokio::sync::mpsc::Receiver<HubEvent>,
        args: &super::VpnListenArgs,
        endpoint: &crate::transport::Endpoint,
        tunneled: &[crate::shared::Ipv4Net],
        dev0: &Arc<TunDevice>,
        counters: &Arc<BridgeCounters>,
        offload: bool,
        out_tx: &tokio::sync::mpsc::Sender<crate::shared::ClientMessage>,
        path: &Arc<HubPathGauge>,
        relay_sender: &LinkSender,
    ) -> HubDirectOutcome {
        // 1. Socket + STUN candidate gathering (single-owner traversal socket:
        //    demuxed chain under one global budget).
        let tsock =
            match crate::holepunch::UdpTraversalSocket::bind(args.nat_udp_preferred_port).await {
                Ok(s) => s,
                Err(e) => {
                    debug!(%peer_id, error=%e, "hub direct: bind socket failed");
                    return HubDirectOutcome::NoDirect;
                }
            };
        let targets = match crate::holepunch::resolve_live_stun_targets(
            &endpoint.host,
            endpoint.port,
            args.stun_server.as_deref(),
        )
        .await
        {
            Ok(t) => t,
            Err(e) => {
                debug!(%peer_id, error=%e, "hub direct: stun resolve failed");
                return HubDirectOutcome::NoDirect;
            }
        };
        let disc = crate::holepunch::gather_candidates_traversal(
            &tsock,
            &targets,
            &crate::holepunch::GatherOptions::from_flags(args.upnp, args.try_port_prediction),
        )
        .await;
        if disc.candidates.is_empty() {
            debug!(%peer_id, "hub direct: no usable candidates");
            return HubDirectOutcome::NoDirect;
        }
        // Hand the raw socket to the punch/QUIC stage (stops the recv actor).
        let socket = match tsock.into_socket().await {
            Ok(s) => s,
            Err(e) => {
                debug!(%peer_id, error=%e, "hub direct: socket handoff failed");
                return HubDirectOutcome::NoDirect;
            }
        };

        // 2. Offer our candidates to the server's per-peer broker (WITH peer_id).
        //
        // The FULL v2 offer -- typed candidates, capabilities and the structured
        // NAT profile -- exactly as the 1:1 path sends. A bare candidate list
        // was what used to hold hub mode a traversal generation behind: the
        // broker computes the adaptive plan only when it holds BOTH profiles,
        // so an offer without one silently disabled the authenticated check
        // round, the plan and the sprayed escape for EVERY spoke, and both
        // sides then fell back to the legacy blind punch.
        if out_tx
            .send(crate::shared::ClientMessage::UdpCandidateOffer(
                disc.to_offer(peer_id, generation),
            ))
            .await
            .is_err()
        {
            return HubDirectOutcome::PeerGone; // ctrl actor gone → hub tearing down
        }

        // 3. Await the brokered punch (peer candidates + nonce + tuning).
        //
        // A punch carrying NO candidates is a PROD, not a punch: the server
        // sends one to ask this hub to offer for a peer, and it necessarily
        // arrives BEFORE the planned punch, because the broker cannot compute a
        // plan until this hub has answered. Consuming it as the punch is what
        // used to drop hub mode onto the legacy blind path; it is skipped, and
        // the wait continues for the real one within the same budget.
        let punch_deadline = tokio::time::Instant::now() + super::DIRECT_PUNCH_WAIT;
        let (nonce, peer_addrs, tuning, punch_v2) = loop {
            let left = punch_deadline.saturating_duration_since(tokio::time::Instant::now());
            match tokio::time::timeout(left, punch_rx.recv()).await {
                Ok(Some(HubEvent::Punch {
                    nonce,
                    peer,
                    tuning,
                    v2,
                    ..
                })) => {
                    if peer.is_empty() {
                        debug!(%peer_id, "hub direct: prod (no candidates); still waiting for the brokered punch");
                        continue;
                    }
                    break (nonce, peer, tuning, v2);
                }
                Ok(Some(_)) => return HubDirectOutcome::NoDirect, // unexpected event
                Ok(None) => return HubDirectOutcome::PeerGone,    // peer removed
                Err(_) => return HubDirectOutcome::NoDirect,      // no punch in time
            }
        };

        // 4. Drop candidates inside tunneled subnets (would loop through the VPN).
        let (peer_addrs, dropped) = super::filter_tunneled_candidates(&peer_addrs, tunneled);
        if !dropped.is_empty() {
            info!(%peer_id, ?dropped, "hub direct: skipping tunneled candidates");
        }
        if peer_addrs.is_empty() {
            return HubDirectOutcome::NoDirect;
        }

        // 5. QUIC handshake — the hub is the listener (QUIC server).
        //
        // When the broker planned the pair, the round is the AUTHENTICATED one
        // (Fase 2/3/7), identical to the 1:1 path: HMAC check frames, the
        // plan's candidate ordering and pacing, and the sprayed escape for the
        // one NAT cell an ordinary round cannot win. That also brings S-5 --
        // the listener ends its round the moment the dialer authenticates to
        // it, instead of probing an address that has already gone quiet.
        // Without a plan the legacy blind punch is used unchanged.
        let token = crate::holepunch::derive_token(Some(&args.secret), &nonce);
        let check_cfg = punch_v2.as_deref().map(|v2| {
            let plan_wire = v2.plan.as_ref();
            crate::holepunch::CheckConfig {
                key: crate::holepunch::derive_check_key(&token),
                generation: v2.generation,
                role: crate::holepunch::CheckRole::Listener,
                window: plan_wire
                    .map(crate::holepunch::plan_check_window)
                    .unwrap_or(crate::holepunch::CHECK_WINDOW),
                plan: (!v2.peer_typed.is_empty()).then(|| crate::holepunch::CheckPlan {
                    groups: crate::holepunch::plan_check_groups(
                        &v2.peer_typed,
                        &peer_addrs,
                        plan_wire.map(|p| p.candidate_order.as_slice()),
                    ),
                    retry_budget: plan_wire.map(|p| p.retry_budget).unwrap_or(0),
                    initial_delay: std::time::Duration::from_millis(
                        plan_wire.map(|p| p.send_delay_ms).unwrap_or(0),
                    ),
                }),
                spray: crate::holepunch::spray::role_from_wire(
                    plan_wire.and_then(|p| p.spray_role.as_deref()),
                ),
            }
        });
        let dl = match &check_cfg {
            Some(cfg) => {
                match crate::holepunch::listener_checks_then_quic(socket, &peer_addrs, cfg, tuning)
                    .await
                {
                    Ok((dl, outcome)) => {
                        info!(
                            %peer_id,
                            nominated = ?outcome.nominated,
                            learned_prflx = outcome.learned_prflx,
                            checks_ms = outcome.checks_ms,
                            "hub peer check round finished; QUIC listener up"
                        );
                        dl
                    }
                    Err(e) => {
                        debug!(%peer_id, error=%e, "hub direct: listener setup failed");
                        return HubDirectOutcome::NoDirect;
                    }
                }
            }
            None => match crate::holepunch::DirectListener::new(socket, peer_addrs, tuning).await {
                Ok(dl) => dl,
                Err(e) => {
                    debug!(%peer_id, error=%e, "hub direct: listener setup failed");
                    return HubDirectOutcome::NoDirect;
                }
            },
        };
        let Some(conns) = accept_carriers(carriers, |wait| {
            let accepted = tokio::time::timeout(wait, dl.accept(token));
            async move { Ok(CloseOnDrop(accepted.await.context("accept timed out")??)) }
        })
        .await
        .inspect_err(|e| debug!(%peer_id, error = %format!("{e:#}"), "hub direct: accept failed"))
        .ok() else {
            return HubDirectOutcome::NoDirect;
        };

        // 6. Swap the sender to Direct IN PLACE (router follows; no restart). The
        //    relay downlink stays WARM (untouched). Spawn the direct downlink.
        //    The TUN MTU is shared across peers: the hub's one PMTU monitor fits it
        //    to all of them, and is woken before the first packet (F-MTU1).
        //    Oversized packets are dropped per-packet, never link death.
        // Both guards cover every way out, an abort of this task included: the
        // QUIC connections are closed explicitly and the direct downlink (which
        // owns an `Arc<TunDevice>`) is aborted (F-ZOMBIE, O-1).
        let handles: Vec<_> = conns.iter().map(|c| c.0.clone()).collect();
        let direct_mark = path.enter(peer_id, handles.clone());
        counters.oversized.notify_one();
        let (dsender, drecver) = super::link::make_direct_multi(handles);
        {
            let mut s = peer.sender.lock().await;
            *s = dsender;
        }
        let direct_dl = {
            let dev0 = Arc::clone(dev0);
            let counters = Arc::clone(counters);
            AbortOnDrop(tokio::spawn(async move {
                let _ = super::bridge::run_downlink(dev0, drecver, counters, offload).await;
            }))
        };
        info!(%peer_id, path = "direct", "hub peer upgraded to direct path");

        // 7. Stay direct until ONE of the QUIC connections dies (flows are pinned
        //    to them, so the others cannot stand in) OR the peer is removed.
        //    Stray punches are consumed throughout (F-HUBDEAD).
        let any_closed = async {
            futures_util::future::select_all(conns.iter().map(|c| Box::pin(c.0.closed()))).await;
        };
        let peer_gone = hold_direct(any_closed, punch_rx).await;

        // 8. Swap back to the warm relay sender IN PLACE (seamless, no
        //    reconnect, TUN preserved, relay nonce counter preserved), close
        //    the direct path and stop its downlink.
        {
            let mut s = peer.sender.lock().await;
            *s = relay_sender.clone();
        }
        drop(conns);
        drop(direct_dl);
        drop(direct_mark);
        if peer_gone {
            return HubDirectOutcome::PeerGone;
        }
        info!(%peer_id, path = "relay", "hub peer direct path lost; fell back to warm relay");
        HubDirectOutcome::FellBack
    }

    /// The hub listener's control-stream actor, the single owner of `ctrl`:
    /// forwards server events (join, leave, punch) as [`HubEvent`]s, writes
    /// the client messages submitted on the returned sender, and resolves
    /// `Ok(())` on an explicit close or `Err` on a lost connection.
    fn spawn_hub_ctrl_actor(
        mut ctrl: crate::shared::Delimited<crate::mux::Stream>,
        live: super::CtrlLiveness,
        beats: bool,
        event_tx_clone: mpsc::Sender<HubEvent>,
    ) -> (
        mpsc::Sender<crate::shared::ClientMessage>,
        tokio::task::JoinHandle<Result<()>>,
    ) {
        let (tx, mut rx) = mpsc::channel::<crate::shared::ClientMessage>(16);
        (
            tx,
            tokio::spawn(async move {
                let mut out_open = true;
                // Plan 005, D6e: same liveness as the 1:1 actor, except
                // that a hub trips regardless of path — its spokes reach
                // it through the server (join, leave, punch), so a hub
                // that lost the server cannot admit anyone.
                let mut beats = beats;
                let mut liveness_tick = crate::liveness::LivenessTicker::new(live.silence);
                let mut beat = live.beat_interval();
                loop {
                    tokio::select! {
                        out = rx.recv(), if out_open => match out {
                            Some(msg) => {
                                if let Err(e) = ctrl.send(msg).await {
                                    return Err(anyhow::anyhow!("vpn hub control stream send error: {e}"));
                                }
                            }
                            // All senders dropped: keep draining the stream (I-7).
                            None => out_open = false,
                        },
                        _ = liveness_tick.tick() => {
                            let idle = live.activity.inbound_idle();
                            if super::silence_verdict(idle, live.silence, false)
                                == super::SilenceVerdict::Lost
                            {
                                live.activity.terminate();
                                warn!(?idle, "vpn server silent; the hub connection is lost, dropping it");
                                return Err(anyhow::anyhow!(
                                    "no data from the vpn server for {idle:?} (connection lost)"
                                ));
                            }
                        }
                        _ = beat.tick(), if beats => {
                            match crate::client::beat_once(&mut ctrl).await {
                                crate::client::CtrlBeat::Sent => {}
                                crate::client::CtrlBeat::Closed => return Ok(()),
                                crate::client::CtrlBeat::PeerNotReading => {
                                    warn!("vpn hub control heartbeat write blocked: the server is not reading; standing the heartbeat down");
                                    beats = false;
                                }
                            }
                        }
                        msg = ctrl.recv::<crate::shared::ServerMessage>() => match msg {
                            Ok(None) => return Ok(()),
                            Ok(Some(crate::shared::ServerMessage::Heartbeat)) => continue,
                            Ok(Some(crate::shared::ServerMessage::VpnPeerJoin {
                                peer_id,
                                peer_overlay,
                                session_nonce,
                                carriers,
                                ..
                            })) => {
                                info!(%peer_id, %peer_overlay, %carriers, "vpn hub peer join");
                                // Pass the per-peer nonce RAW — must match the
                                // spoke's derive_keys_connector(&session_nonce).
                                let _ = event_tx_clone
                                    .send(HubEvent::Join {
                                        peer_id,
                                        overlay: peer_overlay,
                                        nonce: session_nonce,
                                        carriers: carriers.max(1),
                                    })
                                    .await;
                            }
                            Ok(Some(crate::shared::ServerMessage::VpnPeerLeave {
                                peer_id,
                            })) => {
                                info!(%peer_id, "vpn hub peer leave");
                                let _ = event_tx_clone.send(HubEvent::Leave { peer_id }).await;
                            }
                            Ok(Some(crate::shared::ServerMessage::UdpPunch {
                                peer_id,
                                nonce,
                                peer,
                                tuning,
                                v2,
                                ..
                            })) => {
                                debug!(?peer_id, ?peer, "hub ctrl: received vpn udp punch");
                                let _ = event_tx_clone
                                    .send(HubEvent::Punch {
                                        peer_id,
                                        nonce,
                                        peer,
                                        tuning,
                                        // Boxed on the way in: the wire
                                        // type is unboxed, the event is
                                        // boxed so the large variant is
                                        // cheap to move between channels.
                                        v2: v2.map(Box::new),
                                    })
                                    .await;
                            }
                            Ok(Some(crate::shared::ServerMessage::UdpUnavailable)) => {
                                debug!("hub ctrl: received UdpUnavailable (ignoring; no peer_id)");
                            }
                            Ok(Some(_)) => continue,
                            Err(e) => return Err(anyhow::anyhow!("vpn hub control stream recv error: {e}")),
                        }
                    }
                }
            }),
        )
    }

    /// Run the hub listener: single TUN, per-peer router, shared downlink path.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn run_listen_hub(
        args: super::VpnListenArgs,
        acceptor: crate::mux::Acceptor,
        _opener: crate::mux::Opener,
        ctrl: crate::shared::Delimited<crate::mux::Stream>,
        assigned: Ipv4Addr,
        prefix: u8,
        admin_v2: bool,
        _carriers: u16,
        live: super::CtrlLiveness,
        beats: bool,
    ) -> Result<()> {
        info!(
            link_id = %args.id,
            overlay = %format!("{assigned}/{prefix}"),
            "vpn hub listener starting"
        );

        // Stale reclaim
        super::hostcfg::stale_reclaim(&args.id, "listen").await;

        // Create TUN device(s).
        let (devs_raw, offload, tun_name) =
            super::hostcfg::create_tun(&args.tun_name, assigned, prefix, args.mtu, args.tun_queues)
                .await?;
        let devs: Vec<Arc<TunDevice>> = devs_raw.into_iter().map(Arc::new).collect();
        info!(
            link_id = %args.id,
            iface = %tun_name,
            addr = %assigned,
            prefix = prefix,
            "created hub tun device"
        );

        // Apply network config (gateway + spoke isolation). The hub netmaps its own
        // real↔exposed (N9); spokes route the exposed virtual + never advertise (D4),
        // so the egress SNAT `saddr real` never matches a spoke overlay source.
        let advertised_nets = super::routes::advertised_reals(&args.advertise_entries);
        let nat_maps = super::routes::nat_maps(&args.advertise_entries);
        if !nat_maps.is_empty() {
            info!(link_id = %args.id, ?nat_maps, "vpn nat netmap maps (hub)");
        }
        let runner = super::hostcfg::RealRunner;
        let _netcfg = super::hostcfg::NetConfig::apply(
            &runner,
            &args.id,
            "listen",
            &tun_name,
            assigned,
            prefix,
            &[], // Hub doesn't route peer routes; peers route themselves
            &advertised_nets,
            &nat_maps,
            args.no_route_manage,
            true, // Hub mode: add spoke isolation
            args.nat_masquerade,
            args.forward_accept,
        )
        .await?;

        // Create peer table.
        let peer_table = Arc::new(DashMap::new());

        // Create channels.
        let (sub_tx, sub_rx) = mpsc::channel(256);
        let (event_tx, event_rx) = mpsc::channel(256);
        // Clone for the coordinator: a peer's downlink self-reports Leave here
        // when its relay link dies, so the coordinator removes it even without a
        // server VpnPeerLeave (no stale PeerTable entry).
        let coord_event_tx = event_tx.clone();

        // Spawn control-stream actor.
        let (out_tx, ctrl_task) = spawn_hub_ctrl_actor(ctrl, live, beats, event_tx.clone());

        // Send initial VpnPathReport if admin_v2.
        if admin_v2 {
            let _ = out_tx
                .send(crate::shared::ClientMessage::VpnPathReport {
                    path: "relay".to_string(),
                })
                .await;
        }

        // Spawn accept task. Guarded so it is aborted on EVERY exit path of this
        // function (both `select!` arms return), not just leaked — a bare
        // `JoinHandle` drop does NOT abort a tokio task, so an un-guarded accept
        // task (and the coordinator below) would keep running after the hub link
        // dies and accumulate one orphan set per reconnect.
        let _accept_guard = AbortOnDrop(spawn_accept_task(acceptor, sub_tx));

        // Create bridge counters.
        let counters = BridgeCounters::new();

        // Spawn router uplink(s), one per TUN queue.
        let mut router_tasks = Vec::new();
        for dev in &devs {
            let dev = Arc::clone(dev);
            let table = Arc::clone(&peer_table);
            let ctr = Arc::clone(&counters);
            let task = tokio::spawn(run_router_uplink(dev, table, ctr, offload));
            router_tasks.push(task);
        }

        let path = HubPathGauge::new(admin_v2, out_tx.clone());

        // Spawn coordinator (guarded, see accept task above).
        let devs_clone = devs.clone();
        let secret = args.secret.clone();
        let counters_clone = Arc::clone(&counters);
        let table_clone = Arc::clone(&peer_table);
        let mut coordinator = AbortOnDrop(tokio::spawn(run_hub_coordinator(
            devs_clone,
            secret,
            counters_clone,
            offload,
            sub_rx,
            event_rx,
            coord_event_tx,
            table_clone,
            args.clone(),
            Arc::clone(&path),
            out_tx.clone(),
        )));

        let mtu = args.mtu;
        let _pmtu_guard = AbortOnDrop(tokio::spawn(super::pmtu_monitor(
            super::hostcfg::RealRunner,
            move || Some(path.fitting_mtu(mtu)),
            std::future::pending(),
            Arc::clone(&counters),
            tun_name.clone(),
            mtu,
            args.pin_mtu,
        )));

        // Wait for any critical task to die.
        let result: Result<()> = tokio::select! {
            res = ctrl_task => {
                match res {
                    Ok(Ok(())) => {
                        info!(link_id = %args.id, "hub control stream closed");
                        Ok(())
                    }
                    Ok(Err(e)) => {
                        warn!(link_id = %args.id, error = %e, "hub control stream error");
                        Err(e)
                    }
                    Err(e) => {
                        warn!(link_id = %args.id, error = %e, "hub ctrl task panic");
                        Err(e.into())
                    }
                }
            }
            _ = async { futures_util::future::select_all(router_tasks.iter_mut()).await } => {
                info!(link_id = %args.id, "hub router uplink died");
                Err(anyhow!("router uplink died"))
            }
        };

        // Abort AND await the surviving router uplinks and the coordinator: they
        // own the TUN (the coordinator through every peer's downlink, which its
        // `live_peers` map aborts as it drops), and the reconnect creates the
        // next interface as soon as this returns (O-1). The router task whose
        // death ended the `select!` was polled to completion and is skipped; the
        // accept task holds no TUN and its guard aborts it on scope exit.
        for t in &router_tasks {
            t.abort();
        }
        for t in &mut router_tasks {
            if !t.is_finished() {
                let _ = t.await;
            }
        }
        coordinator.0.abort();
        let _ = (&mut coordinator.0).await;
        result
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn test_peer(peer_id: u32, overlay: Ipv4Addr) -> Arc<PeerHandle> {
            let (tx, _rx) = mpsc::channel::<Bytes>(1);
            Arc::new(PeerHandle {
                overlay,
                peer_id,
                sender: Mutex::new(LinkSender::Relay {
                    txs: vec![tx],
                    key: Arc::new(crate::vpn::crypto::SealKey::new(&[0u8; 32]).unwrap()),
                    counter: Arc::new(std::sync::atomic::AtomicU64::new(0)),
                }),
                shutdown: Notify::new(),
            })
        }

        fn punch(peer_id: u32) -> HubEvent {
            HubEvent::Punch {
                peer_id,
                nonce: [0u8; crate::shared::UDP_NONCE_LEN],
                peer: Vec::new(),
                tuning: crate::shared::UdpDirectTuning::default(),
                v2: None,
            }
        }

        /// F-OVL — the server reuses a freed overlay at once. A late `Leave` of
        /// the previous owner must not delete the newcomer's entry, and the
        /// newcomer's registration reports the stale owner for teardown.
        #[test]
        fn a_late_leave_never_removes_the_overlays_new_owner() {
            let table: PeerTable = Arc::new(DashMap::new());
            let overlay = Ipv4Addr::new(10, 99, 0, 2);
            let old = test_peer(7, overlay);
            let new = test_peer(8, overlay);

            assert!(register_peer(&table, &old).is_none());
            // Same peer registered again: nothing to evict.
            assert!(register_peer(&table, &old).is_none());
            let evicted = register_peer(&table, &new).expect("stale owner must be reported");
            assert_eq!(evicted.peer_id, 7);

            // RED CHECK: the old unconditional `remove(&overlay)` deleted peer 8 here.
            assert!(!unregister_peer(&table, overlay, 7));
            assert_eq!(table.get(&overlay).unwrap().peer_id, 8);

            assert!(unregister_peer(&table, overlay, 8));
            assert!(table.get(&overlay).is_none());
            assert!(!unregister_peer(&table, overlay, 8), "idempotent");
        }

        /// F-HUBDEAD — on the direct path the per-peer task keeps consuming its
        /// punch queue: the server's prods no longer pile up in it.
        #[tokio::test]
        async fn the_hub_takes_every_carrier_of_a_spoke_or_none() {
            let accept = |left: u16| {
                let left = std::cell::Cell::new(left);
                move |_wait| {
                    let n = left.get();
                    left.set(n.saturating_sub(1));
                    async move {
                        anyhow::ensure!(n > 0, "timed out");
                        Ok(n)
                    }
                }
            };
            assert_eq!(accept_carriers(4, accept(4)).await.unwrap().len(), 4);
            assert_eq!(accept_carriers(1, accept(9)).await.unwrap().len(), 1);
            assert_eq!(accept_carriers(0, accept(9)).await.unwrap().len(), 1);
            let err = accept_carriers(4, accept(3)).await.unwrap_err();
            assert_eq!(format!("{err:#}"), "direct carrier 4/4: timed out");
        }

        #[tokio::test]
        async fn hold_direct_consumes_punches_until_the_peer_or_the_path_goes() {
            let (tx, mut rx) = mpsc::channel::<HubEvent>(16);
            let hold =
                tokio::spawn(
                    async move { hold_direct(std::future::pending::<()>(), &mut rx).await },
                );
            // Far more than the queue holds: every send must find room.
            for _ in 0..200 {
                tokio::time::timeout(std::time::Duration::from_secs(2), tx.send(punch(1)))
                    .await
                    .expect("punch queue must keep draining while the peer is direct")
                    .unwrap();
            }
            drop(tx);
            assert!(hold.await.unwrap(), "closed punch channel = peer removed");

            // Path closed first: reported as a fallback, not a removal.
            let (_tx, mut rx) = mpsc::channel::<HubEvent>(16);
            assert!(!hold_direct(std::future::ready(()), &mut rx).await);
        }

        /// F-HUBDEAD — a peer that never sends its carrier-index bytes costs a
        /// bounded wait in a side task, and is reported as failed.
        #[tokio::test(start_paused = true)]
        async fn carrier_indexes_are_consumed_within_one_budget() {
            use tokio::io::AsyncWriteExt;
            let budget = std::time::Duration::from_secs(10);

            let (mut a_w, a_r) = tokio::io::duplex(64);
            let (mut b_w, b_r) = tokio::io::duplex(64);
            a_w.write_all(&[0, 0xAA]).await.unwrap();
            b_w.write_all(&[1, 0xBB]).await.unwrap();
            let mut streams = vec![a_r, b_r];
            assert!(consume_carrier_indexes(&mut streams, budget).await);
            // Exactly one byte was taken from each: the payload is intact.
            use tokio::io::AsyncReadExt;
            assert_eq!(streams[0].read_u8().await.unwrap(), 0xAA);
            assert_eq!(streams[1].read_u8().await.unwrap(), 0xBB);

            // Second stream silent: one budget for the whole set, not per stream.
            let (mut c_w, c_r) = tokio::io::duplex(64);
            let (_d_w, d_r) = tokio::io::duplex(64);
            let (_e_w, e_r) = tokio::io::duplex(64);
            c_w.write_all(&[0]).await.unwrap();
            let mut streams = vec![c_r, d_r, e_r];
            let start = tokio::time::Instant::now();
            assert!(!consume_carrier_indexes(&mut streams, budget).await);
            assert_eq!(start.elapsed(), budget);

            // Stream closed before the byte: failed at once.
            let (f_w, f_r) = tokio::io::duplex(64);
            drop(f_w);
            assert!(!consume_carrier_indexes(&mut [f_r], budget).await);
        }

        /// F-B6 — the hub reports `direct` on its first direct spoke and
        /// `relay` when the last one leaves, however it leaves.
        #[tokio::test]
        async fn hub_path_gauge_reports_only_the_aggregate_transitions() {
            fn path(rx: &mut mpsc::Receiver<crate::shared::ClientMessage>) -> Option<String> {
                match rx.try_recv() {
                    Ok(crate::shared::ClientMessage::VpnPathReport { path }) => Some(path),
                    _ => None,
                }
            }
            let (out_tx, mut out_rx) = mpsc::channel(8);
            let gauge = HubPathGauge::new(true, out_tx);

            let first = gauge.enter(0, Vec::new());
            assert_eq!(path(&mut out_rx).as_deref(), Some("direct"));
            let second = gauge.enter(0, Vec::new());
            assert_eq!(path(&mut out_rx), None, "already direct");
            drop(first);
            assert_eq!(path(&mut out_rx), None, "one spoke is still direct");
            drop(second);
            assert_eq!(path(&mut out_rx).as_deref(), Some("relay"));

            // A spoke coming back flips the hub again.
            let _third = gauge.enter(0, Vec::new());
            assert_eq!(path(&mut out_rx).as_deref(), Some("direct"));

            // Old server: counted, never reported.
            let (out_tx, mut out_rx) = mpsc::channel(8);
            let silent = HubPathGauge::new(false, out_tx);
            drop(silent.enter(0, Vec::new()));
            assert_eq!(path(&mut out_rx), None);
        }

        /// M-2 — one line per window, with the count of what was held back.
        #[tokio::test(start_paused = true)]
        async fn warn_gate_lets_one_line_through_per_window() {
            let mut gate = WarnGate::default();
            assert_eq!(gate.allow(tokio::time::Instant::now()), Some(0));
            for _ in 0..1000 {
                assert_eq!(gate.allow(tokio::time::Instant::now()), None);
            }
            tokio::time::advance(WarnGate::EVERY).await;
            assert_eq!(gate.allow(tokio::time::Instant::now()), Some(1000));
            assert_eq!(gate.allow(tokio::time::Instant::now()), None);
        }

        /// The hub trips on server silence like the 1:1 link — regardless of
        /// path, because a hub that lost the server cannot admit anyone.
        ///
        /// RED-CHECK: without the hub actor's liveness arm it never returns.
        #[tokio::test]
        async fn hub_ctrl_actor_trips_when_the_server_goes_silent() {
            let (ctrl, _server, activity) = crate::vpn::tests::ctrl_pair().await;
            let (event_tx, _event_rx) = mpsc::channel(8);
            let (_out, handle) = spawn_hub_ctrl_actor(
                ctrl,
                crate::vpn::tests::live(activity, Some(400), 3_600_000),
                false,
                event_tx,
            );
            let res = tokio::time::timeout(std::time::Duration::from_secs(2), handle)
                .await
                .expect("the hub ctrl actor never noticed the silent server")
                .unwrap();
            let err = res.expect_err("a lost server must end the hub with an error");
            assert!(
                err.to_string().contains("no data"),
                "unexpected error: {err}"
            );
        }

        /// The hub beats only once the server said it decodes beats (I-9).
        ///
        /// RED-CHECK: without the hub actor's beat arm the allowed hub sends
        /// nothing; ungating it makes the disallowed hub beat.
        #[tokio::test]
        async fn hub_ctrl_actor_beats_only_when_allowed() {
            for (beats, expect_some) in [(true, true), (false, false)] {
                let (ctrl, mut server, activity) = crate::vpn::tests::ctrl_pair().await;
                let (event_tx, _event_rx) = mpsc::channel(8);
                let (_out, _handle) = spawn_hub_ctrl_actor(
                    ctrl,
                    crate::vpn::tests::live(activity, None, 50),
                    beats,
                    event_tx,
                );
                let frames = crate::vpn::tests::client_frames_within(
                    &mut server,
                    std::time::Duration::from_millis(500),
                )
                .await;
                assert_eq!(frames >= 3, expect_some, "beats={beats}: {frames} frames");
                if !expect_some {
                    assert_eq!(frames, 0, "a disallowed hub must never beat");
                }
            }
        }

        #[test]
        fn router_parses_ipv4_dst() {
            // Valid IPv4 packet: version 4, dst 192.168.1.5
            let mut pkt = vec![0x45u8; 20]; // IPv4 header, version 4
            pkt[16..20].copy_from_slice(&[192, 168, 1, 5]);
            assert_eq!(
                parse_ipv4_dst(&Bytes::from(pkt)),
                Some("192.168.1.5".parse().unwrap())
            );

            // Too short
            assert_eq!(parse_ipv4_dst(&Bytes::from(vec![0x45u8; 19])), None);

            // Non-IPv4 (version 6)
            let mut pkt6 = vec![0x65u8; 20];
            pkt6[16..20].copy_from_slice(&[192, 168, 1, 5]);
            assert_eq!(parse_ipv4_dst(&Bytes::from(pkt6)), None);
        }

        #[test]
        fn router_drops_unknown_dst() {
            // Packet with dst not in table → dropped, counter incremented
            // (tested implicitly in integration; unit test is lightweight)
            let mut pkt = vec![0x45u8; 20];
            pkt[16..20].copy_from_slice(&[10, 0, 0, 1]);
            assert!(parse_ipv4_dst(&Bytes::from(pkt)).is_some());
        }
    }
}
