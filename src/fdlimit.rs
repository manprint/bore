//! Reconcile `--max-conns` with the process file-descriptor limit.
//!
//! `--max-conns` exists to bound concurrency *gracefully*: at capacity the
//! accept loop refuses one connection, counts it in `conn_rejections` and
//! keeps serving everything else. That contract only holds while the process
//! can still open a descriptor for each admitted connection. Above the
//! descriptor limit the kernel refuses first, with `EMFILE`, and `EMFILE` is
//! not graceful: it lands on `accept()` for EVERY listener the server owns, so
//! a single tunnel's concurrency takes down the admin API, the vhost
//! frontends and every other tunnel with it.
//!
//! MEASURED on the staging deployment (2026-09-11, campaign §11): the
//! container ran with `--max-conns 1024` and a soft `RLIMIT_NOFILE` of 1024.
//! At roughly 976 concurrently held connections through ONE public tunnel the
//! server logged `failed to accept tunnel connection err=No file descriptors
//! available (os error 24)` every 100 ms and answered nothing on its control
//! port for about half a minute — while `conn_rejections` stayed **0**,
//! because the semaphore bound could never be reached. The configured bound
//! was unreachable by construction.
//!
//! A process may raise its own soft limit up to its hard limit without any
//! privilege, so the fix is to do exactly that at startup, and to say so.
//! When even the hard limit cannot cover the bound, the operator is told the
//! two remedies (raise the container/service limit, or lower `--max-conns`)
//! instead of discovering `EMFILE` under load.

/// Descriptors set aside for control connections that have not identified
/// themselves yet (the smallest capacity of the pre-authentication gate).
pub(crate) const PRE_AUTH_FDS: u64 = 256;

/// One descriptor per admitted proxied connection, plus [`PRE_AUTH_FDS`] and
/// room for the listeners, the tunnel control connections, TLS material, the QUIC sockets,
/// the log files and the admin API.
///
/// The headroom is deliberately generous: the cost of over-reserving
/// descriptors is zero (they are not allocated until used), and the cost of
/// under-reserving is the `EMFILE` storm described above.
pub const FD_HEADROOM: u64 = 256 + PRE_AUTH_FDS;

/// Descriptors this server wants to be able to open for a given connection
/// bound.
pub fn fds_needed(max_conns: u64) -> u64 {
    max_conns.saturating_add(FD_HEADROOM)
}

/// Descriptors the browser-transfer surface can hold open at once, on top of
/// the proxied-connection bound.
///
/// Every one of the three is a socket this process owns for as long as the
/// thing it belongs to lives: a room's owner lease rides one control
/// connection, a browser peer is one control WebSocket, and a relay pair is
/// TWO — one socket per side, which is why that term is doubled. They are
/// admitted by their own semaphores and are invisible to `--max-conns`, so
/// without this term a server sized for its tunnels meets `EMFILE` on every
/// listener the moment the browser surface fills (P-12: `EMFILE` lands on
/// `accept()` for every listener the process owns, admin API included).
///
/// Saturating for the same reason `fd_budget` is: a wrap would silently
/// LOWER the limit, which is the storm this module exists to prevent.
pub fn web_transfer_fds(max_rooms: u64, max_peers_global: u64, max_relays_global: u64) -> u64 {
    max_rooms
        .saturating_add(max_peers_global)
        .saturating_add(max_relays_global.saturating_mul(2))
}

/// The bound [`reconcile_fd_limit`] must be given.
///
/// `web` is `None` when the browser surface is off, and the result is then
/// the historical value unchanged — a server that does not serve rooms must
/// not raise its own descriptor limit because the feature exists.
pub fn conn_bound_with_web(max_conns: usize, web: Option<u64>) -> usize {
    match web {
        None => max_conns,
        Some(fds) => max_conns.saturating_add(usize::try_from(fds).unwrap_or(usize::MAX)),
    }
}

/// What the process should do about its descriptor limit, given the bound it
/// was configured with and the limits it currently has.
///
/// Pure on purpose: the decision is unit-tested across the interesting
/// boundaries without touching the process' real limits, which a test cannot
/// change back for the rest of the test binary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FdBudget {
    /// The soft limit already covers the bound. Nothing to do.
    Sufficient {
        /// The soft limit as it stands.
        soft: u64,
        /// Descriptors the configured bound wants.
        needed: u64,
    },
    /// The soft limit is short but the hard limit allows raising it.
    Raise {
        /// The soft limit as it stands.
        from: u64,
        /// The soft limit to set.
        to: u64,
        /// Descriptors the configured bound wants.
        needed: u64,
    },
    /// Not even the hard limit covers the bound; raise as far as possible and
    /// tell the operator.
    Insufficient {
        /// The soft limit as it stands.
        soft: u64,
        /// The ceiling this process cannot raise itself past.
        hard: u64,
        /// Descriptors the configured bound wants.
        needed: u64,
    },
}

/// Decide what to do with the descriptor limits for `max_conns`.
///
/// `hard` is `None` for an unlimited (`RLIM_INFINITY`) hard limit, which can
/// always satisfy the request.
pub fn fd_budget(max_conns: u64, soft: u64, hard: Option<u64>) -> FdBudget {
    let needed = fds_needed(max_conns);
    if soft >= needed {
        return FdBudget::Sufficient { soft, needed };
    }
    match hard {
        // Unlimited hard limit: always raisable to exactly what is needed.
        None => FdBudget::Raise {
            from: soft,
            to: needed,
            needed,
        },
        Some(hard) if hard >= needed => FdBudget::Raise {
            from: soft,
            to: needed,
            needed,
        },
        // The hard limit is the ceiling. Raising to it is still strictly
        // better than leaving the soft limit where it is — it buys the
        // difference — so the caller does that AND warns.
        Some(hard) => FdBudget::Insufficient { soft, hard, needed },
    }
}

/// Widen the platform's `rlim_t` into the `u64` the decision is made in.
///
/// `rlim_t` is NOT the same width everywhere: 64 bits on most targets, but 32
/// on some 32-bit glibc ABIs — `arm-unknown-linux-gnueabi`, which this
/// project's cross matrix builds, is one. Keeping [`fd_budget`] on `u64` and
/// converting at the syscall boundary is what makes the decision (and its unit
/// tests) independent of the target. One of the two conversions below is a
/// no-op on any given target and clippy says so, which is why the lint is
/// silenced rather than the conversion dropped: dropping it is exactly the
/// build break this comment exists to prevent.
#[cfg(unix)]
#[allow(clippy::useless_conversion)]
fn widen(v: nix::libc::rlim_t) -> u64 {
    u64::from(v)
}

/// Narrow a `u64` back into the platform's `rlim_t` for the `setrlimit` call.
///
/// Saturating, never panicking: a value that does not fit the platform's own
/// limit type is above every limit that platform can express, so its ceiling
/// is the honest answer. In practice the values here are a connection bound
/// plus 256.
#[cfg(unix)]
#[allow(clippy::unnecessary_fallible_conversions)]
fn narrow(v: u64) -> nix::libc::rlim_t {
    nix::libc::rlim_t::try_from(v).unwrap_or(nix::libc::rlim_t::MAX)
}

/// Descriptors this process may still open: the soft `RLIMIT_NOFILE` minus
/// what is already open.
///
/// `None` when the question cannot be answered (no `/proc`, no `getrlimit`,
/// a non-unix target). A caller must treat `None` as "no information", never
/// as "no headroom" — the one use of this number is to stop a transient
/// burst of sockets from spending descriptors a live server needs, and a
/// failed measurement is not evidence that the burst is unaffordable.
#[cfg(all(unix, target_os = "linux"))]
pub fn fd_headroom() -> Option<u64> {
    use nix::sys::resource::{getrlimit, Resource};
    let used = std::fs::read_dir("/proc/self/fd").ok()?.count() as u64;
    let (soft, _) = getrlimit(Resource::RLIMIT_NOFILE).ok()?;
    Some(widen(soft).saturating_sub(used))
}

/// See the Linux variant. Without `/proc` there is no portable way to count
/// the descriptors this process already holds, so the honest answer is that
/// the question was not answered.
#[cfg(not(all(unix, target_os = "linux")))]
pub fn fd_headroom() -> Option<u64> {
    None
}

/// The current soft `RLIMIT_NOFILE`, or `None` where there is none to read.
#[cfg(unix)]
pub fn soft_limit() -> Option<u64> {
    use nix::sys::resource::{getrlimit, Resource};
    let (soft, _) = getrlimit(Resource::RLIMIT_NOFILE).ok()?;
    Some(widen(soft))
}

/// Non-unix targets have no descriptor limit of this kind.
#[cfg(not(unix))]
pub fn soft_limit() -> Option<u64> {
    None
}

/// Apply [`fd_budget`] to this process, logging what happened.
///
/// Called once, at server startup, before the first listener is bound. Never
/// fails the startup: a server that cannot raise its own limit must still
/// start, and the point of the advisory is that the operator hears about it
/// now rather than during an `EMFILE` storm.
#[cfg(unix)]
pub fn reconcile_fd_limit(max_conns: usize) {
    reconcile_fd_limit_with_web(max_conns, 0);
}

/// [`reconcile_fd_limit`] for a bound that already INCLUDES a browser-transfer
/// share, which the advisory then names separately.
///
/// The remedy line is the whole value of the warning, and it used to read
/// "lower --max-conns to about N" against a bound the operator never typed:
/// with the web surface folded in, `--max-conns 64` is reported as 5696, and
/// an operator who follows that advice lowers the wrong number. `web` is the
/// part of `bound` that came from [`web_transfer_fds`], so the message can
/// say which of the two to lower.
#[cfg(unix)]
pub fn reconcile_fd_limit_with_web(bound: usize, web: u64) {
    use nix::sys::resource::{getrlimit, setrlimit, Resource};
    use tracing::{debug, info, warn};

    let max_conns = bound;
    // `--max-conns` on its own, for the operator: the bound minus the share
    // the browser surface contributed.
    let conns_only = (bound as u64).saturating_sub(web);
    let remedy = if web > 0 {
        format!(
            " (of that bound {web} descriptors are the web-transfer surface and \
             {conns_only} are --max-conns: lower --max-conns, or \
             --web-transfer-max-rooms/--web-transfer-max-peers/--web-transfer-max-relays)"
        )
    } else {
        String::new()
    };

    let (soft_raw, hard_raw) = match getrlimit(Resource::RLIMIT_NOFILE) {
        Ok(pair) => pair,
        Err(err) => {
            debug!(%err, "cannot read RLIMIT_NOFILE; leaving the descriptor limit alone");
            return;
        }
    };
    let soft = widen(soft_raw);
    // `RLIM_INFINITY` is the sentinel for "no ceiling", which can satisfy any
    // request; anything else is a real ceiling this process cannot pass.
    let hard_opt = (hard_raw != nix::libc::RLIM_INFINITY).then(|| widen(hard_raw));

    match fd_budget(max_conns as u64, soft, hard_opt) {
        FdBudget::Sufficient { soft, needed } => {
            debug!(
                soft,
                needed, max_conns, "file-descriptor limit already covers --max-conns"
            );
        }
        FdBudget::Raise { from, to, needed } => {
            match setrlimit(Resource::RLIMIT_NOFILE, narrow(to), hard_raw) {
                Ok(()) => info!(
                    from,
                    to, needed, max_conns, "raised the file-descriptor limit to cover --max-conns"
                ),
                Err(err) => warn!(
                    %err, from, wanted = to, needed, max_conns,
                    "could not raise the file-descriptor limit: at {max_conns} concurrent \
                     connections the kernel will refuse with EMFILE before --max-conns \
                     refuses gracefully, and EMFILE affects every listener including the \
                     admin API. Raise the limit for this process (container: \
                     `ulimits: nofile:`; systemd: `LimitNOFILE=`) or lower --max-conns to \
                     about {}{remedy}",
                    from.saturating_sub(FD_HEADROOM)
                ),
            }
        }
        FdBudget::Insufficient { soft, hard, needed } => {
            // Still raise to the ceiling: it is the best this process can do
            // for itself, and it is strictly better than the current soft
            // limit.
            let _ = setrlimit(Resource::RLIMIT_NOFILE, narrow(hard), hard_raw);
            warn!(
                soft,
                hard,
                needed,
                max_conns,
                "--max-conns {max_conns} needs {needed} file descriptors but the hard \
                 limit is {hard}: raised the soft limit to the hard limit, which is \
                 still short. Above about {} concurrent connections the kernel will \
                 refuse with EMFILE before --max-conns refuses gracefully, and EMFILE \
                 affects every listener including the admin API. Raise the hard limit \
                 for this process (container: `ulimits: nofile:`; systemd: \
                 `LimitNOFILE=`) or lower --max-conns{remedy}",
                hard.saturating_sub(FD_HEADROOM)
            );
        }
    }
}

/// Non-unix hosts have no `RLIMIT_NOFILE`; Windows bounds descriptors per
/// process by a different mechanism that a process cannot raise at runtime.
#[cfg(not(unix))]
pub fn reconcile_fd_limit(_max_conns: usize) {}

/// Non-unix twin of [`reconcile_fd_limit_with_web`].
#[cfg(not(unix))]
pub fn reconcile_fd_limit_with_web(_bound: usize, _web: u64) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_soft_limit_above_the_need_is_left_alone() {
        assert_eq!(
            fd_budget(1024, 65536, Some(524288)),
            FdBudget::Sufficient {
                soft: 65536,
                needed: 1536
            }
        );
    }

    #[test]
    fn the_staging_deployment_shape_asks_for_a_raise() {
        // The measured case: --max-conns 1024 with soft == hard-capable 1024.
        assert_eq!(
            fd_budget(1024, 1024, Some(524288)),
            FdBudget::Raise {
                from: 1024,
                to: 1536,
                needed: 1536
            }
        );
    }

    #[test]
    fn exactly_enough_is_enough() {
        // The boundary must not ask for a raise it does not need.
        assert_eq!(
            fd_budget(1024, 1536, Some(1536)),
            FdBudget::Sufficient {
                soft: 1536,
                needed: 1536
            }
        );
        assert!(matches!(
            fd_budget(1024, 1535, Some(1536)),
            FdBudget::Raise { to: 1536, .. }
        ));
    }

    #[test]
    fn an_unlimited_hard_limit_can_always_be_raised_to() {
        assert_eq!(
            fd_budget(4096, 1024, None),
            FdBudget::Raise {
                from: 1024,
                to: 4608,
                needed: 4608
            }
        );
    }

    #[test]
    fn a_hard_limit_below_the_need_is_reported_not_hidden() {
        assert_eq!(
            fd_budget(4096, 1024, Some(2048)),
            FdBudget::Insufficient {
                soft: 1024,
                hard: 2048,
                needed: 4608
            }
        );
    }

    #[test]
    fn the_headroom_is_charged_once_and_cannot_overflow() {
        assert_eq!(fds_needed(0), FD_HEADROOM);
        assert_eq!(fds_needed(u64::MAX), u64::MAX);
        // A pathological bound must still be reported, never wrapped into
        // "sufficient".
        assert!(matches!(
            fd_budget(u64::MAX, 1024, Some(524288)),
            FdBudget::Insufficient { .. }
        ));
    }

    /// The decision is made in `u64`; the syscall speaks the platform's
    /// `rlim_t`, which is 32 bits on some 32-bit glibc ABIs. This pins the
    /// round trip and the saturation, which is the only place the two widths
    /// can behave differently. A `usize`-sized `--max-conns` plus the headroom
    /// always fits, so the saturating case is a guard, not a path.
    #[cfg(unix)]
    #[test]
    fn the_limit_survives_the_round_trip_through_the_platform_type() {
        for v in [0u64, 1024, 1280, 65536, 1_048_576] {
            assert_eq!(widen(narrow(v)), v, "round trip at {v}");
        }
        // Above what the platform's own limit type can express, the ceiling is
        // the honest answer — never a wrap, which would silently LOWER the
        // limit and reintroduce exactly the EMFILE storm this module exists
        // to prevent.
        assert_eq!(narrow(u64::MAX), nix::libc::rlim_t::MAX);
    }

    /// The three terms and their weights, and the saturation that keeps a
    /// misconfigured maximum from wrapping into a LOWER limit.
    #[test]
    fn web_fd_budget_adds_rooms_peers_and_two_relay_sockets_without_wrap() {
        // The shipped defaults: 1024 rooms, 4096 peers, 256 relay PAIRS.
        assert_eq!(web_transfer_fds(1024, 4096, 256), 1024 + 4096 + 512);
        // A relay is two sockets, and only a relay is.
        assert_eq!(web_transfer_fds(0, 0, 1), 2);
        assert_eq!(web_transfer_fds(1, 1, 0), 2);
        // Saturation on every term, including the doubling.
        assert_eq!(web_transfer_fds(u64::MAX, 1, 1), u64::MAX);
        assert_eq!(web_transfer_fds(0, 0, u64::MAX), u64::MAX);
        assert_eq!(web_transfer_fds(u64::MAX, u64::MAX, u64::MAX), u64::MAX);
    }

    /// A server without the browser surface reconciles exactly the bound it
    /// always did: the feature costs nothing where it is off.
    #[test]
    fn fd_reconcile_existing_behavior_is_unchanged_when_web_disabled() {
        for conns in [0usize, 1, 1024, 65536] {
            assert_eq!(conn_bound_with_web(conns, None), conns);
        }
        assert_eq!(conn_bound_with_web(1024, Some(0)), 1024);
        assert_eq!(
            conn_bound_with_web(1024, Some(web_transfer_fds(1024, 4096, 256))),
            1024 + 1024 + 4096 + 512
        );
        // usize saturates rather than panicking on a 32-bit target.
        assert_eq!(conn_bound_with_web(usize::MAX, Some(1)), usize::MAX);
    }
}
