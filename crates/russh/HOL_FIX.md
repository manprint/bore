# Vendored `russh` — per-channel head-of-line-blocking fix

This is a copy of **pristine `russh` 0.66.2** (crates.io) plus two local
deltas (below): a fix for **per-channel head-of-line (HOL) blocking** in the
SSH session read loop, and a close-wake/abort delta. The security fixes that
bore used to backport into 0.62.1 (GHSA-3hm4, -5xvq, -cqjc, -g6xm) are native
in 0.65.0+ and no longer carried. It is wired into
`bore` via `[patch.crates-io]` in the workspace root `Cargo.toml`, so every
`russh` dependency (direct and transitive) resolves to this tree.

## Why we carry it

`bore --ssh-gateway` embeds a `russh` **server**. Every proxied connection on a
public / vhost / secret `ssh -R`/`-L` tunnel is one SSH channel multiplexed
over the single client↔gateway TCP connection.

Stock `russh` forwards each inbound `CHANNEL_DATA` packet to that channel's
bounded mpsc with a **blocking `chan.send(..).await` inside the one session read
loop** (`server/encrypted.rs`), and replenishes the SSH receive window **on
receipt** (`session.rs::adjust_window_size`), decoupled from whether the
application actually consumed the bytes.

Consequence: a single slow or paused consumer — e.g. a **browser buffering a
video**, which stops reading its TCP socket for seconds at a time — fills that
one channel's mpsc, and the read loop then **parks the entire connection**. Every
*other* channel (every other browser/visitor on the same tunnel), plus
keepalives, starves until the slow consumer drains. Symptom in the field: a
second browser hitting the same tunnel hangs on "loading" until the first one is
closed. Raising `channel_buffer_size` only delays it (a continuously streaming
consumer keeps the buffer full indefinitely, and unbounded buffering just moves
the failure to OOM). The window-vs-drain decoupling makes a pure-config fix
impossible — the fix has to live in `russh`.

The native (yamux TCP) and QUIC/UDP bore paths do **not** have this bug (proper
per-stream flow control), so only the SSH gateway needed the change.

## The patch — upstream `Eugeny/russh#730`

Source: <https://github.com/Eugeny/russh/pull/730> ("fix: gate WINDOW_ADJUST on
consumption to fix per-channel HOL blocking"). The PR was **closed unmerged**,
so no released `russh` contains it; we port it here.

Mechanism:

- The session read loop no longer blocks. Inbound `CHANNEL_DATA` is delivered
  with `try_send`; on `Full` the message is queued in a bounded per-channel
  `ChannelBacklog` (`channels/mod.rs`) and **`WINDOW_ADJUST` is withheld** for
  that channel. The peer's SSH window for the stalled channel therefore drains
  to zero and *it* stops sending — while the loop stays live for every other
  channel and for keepalives.
- Window replenishment is split out of `adjust_window_size` into
  `record_received_data` (debit on receipt, no wire effect) +
  `replenish_receive_window` (emit `WINDOW_ADJUST`), and the latter is called
  from the **drain path** (`ChannelRx` consumer signals a shared `drain_notify`;
  the session loop drains the backlog and re-opens windows for fully-drained,
  non-closing channels). Backpressure is thus tied to actual consumption.
- The queue is bounded by the SSH receive window for a compliant peer (window
  withheld while a backlog exists ⇒ in-flight ≤ `window_size`). No data is
  dropped and no connection is force-closed — a slow consumer is simply
  throttled, exactly like OpenSSH's own server.
- `ChannelReadHalf` latches EOF locally (instead of closing the receiver) so a
  post-EOF backlog (`ExitStatus`/`Close`) still drains; `Session::drop` does a
  best-effort final drain.

`bore` only uses the `russh` **server**; the PR's symmetric **client**-side
changes are carried too, solely so the shared `session.rs` split compiles.

## Files changed vs pristine 0.66.2 (HOL delta)

`src/channels/mod.rs`, `src/channels/io/rx.rs`, `src/session.rs`,
`src/server/session.rs`, `src/server/mod.rs`, `src/server/encrypted.rs`,
`src/client/mod.rs`, `src/client/encrypted.rs`. Everything else is byte-for-byte
upstream 0.66.2. A diff against a fresh 0.66.2 checkout isolates the change.

## Regression coverage

- `crates/russh` in-tree unit tests (`ChannelBacklog` ordering / close-defer /
  closed-receiver) — run with `cargo test -p russh`.
- `tests/ssh_gateway_test.rs::t_ssh_hol1_slow_consumer_does_not_block_peers`
  (real `ssh` client, loopback): reader A stalls, reader B must still be served,
  A must resume.
- `scripts/ssh_gateway_test.sh` — `T-SSH-HOL-PUB` / `-VHOST` / `-SECRET` (netns,
  real network): same shape over all three ssh tunnel types.

## Re-applying on a `russh` version bump

Both deltas are preserved as diffs against pristine **0.66.2**, applied in
order, both with `-p1` from inside `crates/russh`:

1. Replace `crates/russh` with the new pristine crate source.
2. `cd crates/russh && patch -p1 --fuzz=3 < ../../scripts/patches/russh-hol-730.diff`
   (or port by hand if the flow-control internals moved).
3. `patch -p1 --fuzz=3 < ../../scripts/patches/russh-close-wake-abort.diff`
   (close-wake + abort, section below; also carries the Cargo.toml
   `[workspace]` block).
4. Rebuild + run all three regression suites above (now incl. the I-SSH10
   pair in `tests/ssh_gateway_test.rs`) plus the netns `T-SSH-*` harness.
5. If upstream has since merged an equivalent fix, drop the vendored crate and
   the `[patch.crates-io]` entry entirely and rely on the release.

Rebase log: 0.62.1 -> 0.65.0 (2026-10-26) was done from the pristine tree, not
by 3-way merge (the flow-control files drifted too far); the diffs were
re-derived and verified to reproduce `crates/russh` byte for byte.
0.65.0 -> 0.65.2 (2026-11-18): both diffs applied to the pristine 0.65.2 tree
with zero fuzz on the source hunks; the HOL diff body is unchanged, the
close-wake diff lost its two test-file hunks (upstream now ships the
`VerifiedPublicKey<'_>` signatures). Re-derived, verified byte for byte.
0.65.2 -> 0.65.4 (2026-12-04): upstream hardening (duplicate
`CHANNEL_OPEN_CONFIRMATION` rejected, `CHANNEL_OPEN_FAILURE` cannot drop an established
channel, client checks host-key/signature against the negotiated algorithm, unsolicited
`USERAUTH_FAILURE` rejected, `generic-array` dropped from the MAC). Both diffs apply in
order with `--fuzz=3`; the HOL diff only lost its `Reply::ChannelOpenFailure` send in
`client/encrypted.rs` (variant removed upstream). Close-wake diff unchanged.
0.65.4 -> 0.66.2 (2026-12-20): upstream made every algorithm family a cargo feature,
moved packet parsing to `Decoder::new(r)` and split `server::run_stream` into
`start_stream` + spawn. Two hunks needed a hand port, everything else applied with
`--fuzz=3`: (1) HOL, `client/encrypted.rs` — the merged `CHANNEL_DATA |
CHANNEL_EXTENDED_DATA` arm now starts with `let mut r = map_err!(Decoder::new(r))?`;
(2) close-wake, `server/mod.rs` — `tokio::spawn(session)` in `run_stream` (was
`tokio::spawn(session.run(stream, handler))`). Both diffs regenerated against pristine
0.66.2 and verified: pristine + the two diffs with `--fuzz=0` is byte-identical to this
tree. `ssh-key` is the stable 0.7.1 (the `=0.7.0-rc.12` pin is gone).
Re-derived, verified byte for byte; in-crate tests 273/0, netns `T-SSH-*` 21/0.

---

## Second vendored delta (2026-07-06, I-SSH10): close-wake for blocked writers + abortable sessions

Two further deviations from pristine 0.62.1 (carried unchanged onto 0.65.0, 0.65.2, 0.65.4 and 0.66.2), made for the bore ssh-gateway
resilience fix (wedged-but-TCP-alive clients; see `CLAUDE.md` I-SSH10):

1. **`WindowSizeRef.closed` + `close()` (`src/channels/mod.rs`,
   `src/channels/channel_ref.rs`, `src/channels/io/tx.rs`).** A
   `ChannelTx::poll_write` or `ChannelWriteHalf::send_bytes` parked on the
   window `Notify` was never woken when the channel closed (peer
   CHANNEL_CLOSE, session teardown, task abort) — nothing ever adjusts a
   closed channel's window, so the writing task wedged forever.
   `Drop for ChannelRef` (single owner: the session's channel map, so every
   teardown path is covered by one hook) sets the shared `closed` flag and
   wakes all waiters; writers then fail with `BrokenPipe` (io path) /
   `Error::SendError` (`send_bytes`). Woken writers re-notify so a stored
   single permit can never swallow the close for a sibling writer.
   Units: `data_bytes_window_wait_errors_on_close`,
   `channel_tx_window_wait_errors_on_channel_ref_drop`.

2. **`RunningSession::abort()` (`src/server/mod.rs`).** `run_stream` SPAWNS
   the session task; dropping the returned `RunningSession` future does NOT
   stop it, and russh-util's oneshot-based `JoinHandle` discards the tokio
   handle (no abort possible). The vendored `run_stream` now spawns with
   `tokio::spawn` directly and keeps `tokio::task::JoinHandle`, exposing
   `abort()` — the only teardown that works when the session dispatch loop
   itself is wedged (e.g. flushing to a zero-window peer, where keepalives
   are never sent and `keepalive_max` reaping is blind). Wasm builds are not
   a bore target; this trades russh's wasm portability in `server::run_stream`
   for abortability.

Also: the vendored crate's `Cargo.toml` gained an empty `[workspace]` table so
`cargo test --manifest-path crates/russh/Cargo.toml` runs standalone (the
parent consumes the crate via `[patch.crates-io]`, not as a workspace member).

## Retired: security backport (was the third delta)

`scripts/patches/russh-security-backport.diff` (GHSA-3hm4-p7h4-rvwp nested
certificates, GHSA-5xvq low-order curve25519, GHSA-cqjc `pty-req` modes,
GHSA-g6xm `max_auth_attempts`) is deleted: 0.65.0 contains all four fixes.
`sshgw::SSH_MAX_AUTH_ATTEMPTS` stays 6 (`none` probe plus wrong keys count).

## Local test notes

`tests/auth_agent_req_channel_reply.rs` needs `/usr/sbin/sshd` and fails without it
(environmental, identical on pristine).
The doctest on `keys::load_public_key` reads `../files/id_ed25519.pub`, a fixture of
the upstream git workspace that the crates.io tarball does not ship: it fails in this
tree exactly as on pristine (`cargo test --doc -- --skip load_public_key` for the rest).
