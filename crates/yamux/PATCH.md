# Vendored `yamux` — two fixes for the relay

A copy of **pristine `yamux` 0.14.1** (crates.io, the latest release) plus the two changes below,
both marked `BORE PATCH` in the source. It is wired into `bore` through `[patch.crates-io]` in the
workspace root `Cargo.toml`. Neither changes the wire format: an older peer understands both.

To see the changes: `diff -r ~/.cargo/registry/src/*/yamux-0.14.1/src crates/yamux/src`.
The crate's own tests need `quickcheck-ext`, which was never published, so the gates are in bore's
`src/mux.rs`. Each fails with the registry's crate.

## 1. A substream dropped after its FIN resets the peer (`connection.rs`, `on_drop_stream`)

**Symptom** (measured on 2027-01-01, bore 2.2.0, every relay mode: public, vhost, secret). A visitor
who aborts a download leaves the origin's socket behind for as long as the provider lives: provider
side `FIN-WAIT-2` with a full 16 MiB receive buffer, origin side `CLOSE-WAIT` with a full send
buffer. Sixteen aborted downloads held 350 MiB of kernel memory. Past `net.ipv4.tcp_mem` the kernel
clamps **every** TCP window of the host to 4 segments: an upload on the same provider fell from 3000
to 255 Mbit/s and did not recover.

**Cause.** The visitor closes, so the relay sends FIN on the substream; the next write to the visitor
fails, so the relay drops it. In that state (`SendClosed`) upstream sends nothing, because "we will
reply with an RST in `Connection::on_data`". `on_data` stopped doing so with paritytech/yamux#110.
The far writer spends its credit and waits for a window update that never comes.

**Fix.** Send the RST there. It cannot overtake data: `on_drop_stream` runs when the substream's
command channel is drained, so the RST follows every data frame and the FIN. A reader still gets all
that was buffered before it sees the end.

**Which side must be updated:** the one that drops. A new server is enough for public tunnels and
vhosts, with any client; a secret tunnel needs the consumer (`bore proxy`) too. QUIC is not
concerned (`STOP_SENDING` does this job).

Gates: `dropping_a_half_closed_substream_releases_the_peer_writer`, `a_reset_after_fin_loses_no_data`.

## 2. Window auto-tuning never reasons with less than 1 ms (`connection/stream/flow_control.rs`)

**Symptom.** Between two machines 0.3 ms apart, one download ran at 1.85 Gbit/s for about ten
seconds, then at 3.1. OPTIMIZATION_NOVEMBER_2026.md §15.5 and §15.7 had seen it twice and could not
explain it.

**Cause.** A receive window doubles when half of it is consumed in less than two round trips. At
0.3 ms, the initial 256 KiB window doubles only above ~1.7 Gbit/s, which that window does not allow.
It opened when a ping, sent every 10 s, happened to measure a loaded and therefore longer round trip.

**Fix.** `MIN_TUNING_RTT` = 1 ms: a window grows up to what its reader consumes in 4 ms. Above 1 ms
of round trip nothing changes, and a slow reader still keeps the initial window.

Measured, three fresh carriers per arm, Mbit/s (median): one download 1853 → 2969, four downloads
2798 → 3203, one upload 3148 → 3286, four uploads 3177 → 3357. 500 µs and 2 ms give the same.

**Which side must be updated:** the one that receives. A new server is enough for downloads from any
client.

Gate: `the_window_grows_on_a_sub_millisecond_link`.
