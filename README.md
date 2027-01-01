# bore (forked from ekzhang/bore)

[![Build status](https://img.shields.io/github/actions/workflow/status/manprint/bore/ci.yml)](https://github.com/manprint/bore/actions)
[![Crates.io](https://img.shields.io/crates/v/bore-cli.svg)](https://crates.io/crates/bore-cli)

A modern, simple TCP tunnel in Rust that exposes local ports to a remote server, bypassing standard NAT connection firewalls.

![Video demo](https://i.imgur.com/vDeGsmx.gif)

This document is the **single source of truth** for deploying and using every mode of this
fork: public/secret tunnels, vhost subdomain routing, secure file transfer, NAT diagnostics,
the L3 VPN, and the SSH ingress gateway (stock `ssh -R`/`-L`, no `bore` binary needed on the
client). Every CLI flag, every subcommand, and worked `sudo` examples for every mode are
below — nothing is left to another document.

> **This is a hard fork.** VPN (`bore vpn`), the vhost subdomain reverse proxy (`bore vhost`),
> secure file transfer (`bore transfer`), and the SSH ingress gateway (`--ssh-gateway`) do
> **not** exist upstream in [ekzhang/bore](https://github.com/ekzhang/bore) — they are
> features of this repository only. See [Installation](#installation) for which
> distribution channels actually ship them.

```shell
# On your local machine (see "Installation" for how to get a binary of THIS fork)
bore local 8000
```

This exposes local port `8000` to the public internet through the default server
`https://brp.0912345.xyz`, with a public port assigned randomly.

Similar to [localtunnel](https://github.com/localtunnel/localtunnel) and
[ngrok](https://ngrok.io/), except `bore` is intended to be a highly efficient, unopinionated
tool for forwarding TCP/HTTP traffic that is simple to install and easy to self-host, with no
frills attached.

## Table of contents

- [Installation](#installation)
  - [Releases and how a release is gated](#releases-and-how-a-release-is-gated)
- [Command overview](#command-overview)
- [Detailed usage (`bore local` / `bore proxy`)](#detailed-usage)
  - [Local forwarding](#local-forwarding)
  - [Parallel carriers (`--carriers`)](#parallel-carriers---carriers)
  - [Automatic reconnection](#automatic-reconnection)
  - [Connection liveness and outage recovery](#connection-liveness-and-outage-recovery)
  - [HTTPS on the tunnel port](#https-on-the-tunnel-port)
  - [WebSocket support](#websocket-support)
- [Self-hosting (`bore server`)](#self-hosting)
  - [Host tuning for bandwidth](#host-tuning-for-bandwidth)
  - [Nginx on ports 80/443](#nginx-on-ports-80443)
  - [Full server flag reference](#full-server-flag-reference)
  - [Serving over HTTPS/HTTP](#serving-over-httpshttp)
  - [Basic auth on tunnels](#basic-auth-on-tunnels)
  - [Admin status page](#admin-status-page)
- [Firewall and WAF (`--firewall-dir`)](#firewall-and-waf)
  - [Manuale italiano completo](docs/firewall/MANUALE.md)
- [SSH jump hosts (`bore sshjhost` / OpenSSH provider)](#ssh-jump-hosts)
- [SSH ingress gateway (no `bore` client needed)](#ssh-ingress-gateway)
- [Secret tunnels (no public port)](#secret-tunnels-no-public-port)
  - [Direct UDP path (hole-punching)](#direct-udp-path-hole-punching)
- [Secure file transfer (`bore transfer`)](#secure-file-transfer-bore-transfer)
  - [Public download link (`bore transfer link`)](#public-download-link-bore-transfer-link)
  - [Guida italiana completa](docs/transfer/TRANSFER_LINK.md)
  - [Browser-to-browser transfer (`bore transfer web`)](#browser-to-browser-transfer-bore-transfer-web)
- [Fast link transfer (`curl -T` → one-shot link)](#fast-link-transfer-curl--t--one-shot-link)
- [Diagnosing UDP / NAT (`bore test-udp`)](#diagnosing-udp--nat-bore-test-udp)
- [VPN — point-to-point L3 tunnel (`bore vpn`)](#vpn--point-to-point-l3-tunnel)
- [Vhost — subdomain reverse proxy (`bore vhost`)](#vhost--subdomain-reverse-proxy)
- [Access logging](#access-logging)
- [End-to-end deployment recipes](#end-to-end-deployment-recipes)
- [Protocol](#protocol)
- [Authentication](#authentication)
- [Troubleshooting](#troubleshooting)
- [Acknowledgements](#acknowledgements)

## Installation

### This fork's own artifacts (required for VPN / SSH gateway / vhost / transfer)

`cargo install bore-cli`, Homebrew, the AUR, and the Gentoo overlay package below all install
the **upstream** `ekzhang/bore` project from crates.io — a plain TCP tunnel **without** this
fork's VPN, vhost, secure-transfer, or SSH-gateway features. To get everything documented in
this file, install from **this repository** instead, via one of:

**GitHub Releases (recommended, no build toolchain needed).** This fork publishes a release
for **every push** (any branch), named `<branch>-<sha7>`, plus one per `vX.Y.Z` tag — with
binaries for macOS (x86_64/arm64), Linux (x86_64, aarch64, arm, armv7, i686), Windows
(x86_64/i686), and Android (aarch64), all built with `--all-features` (VPN + SSH gateway +
UDP direct path). Download from the
[releases page](https://github.com/manprint/bore/releases), unzip, and move the `bore`
executable onto your `PATH`.

**Which of those is a fixed point, and which is not.** `/releases/latest/` follows the newest
**`vX.Y.Z` release** and nothing else: a branch build is published as a pre-release and never
claims the label. It used to claim it — `make_latest` was unconditional, so the newest branch
build won, and right after `v1.1.0` was published `/releases/latest` answered `main-7c3a82f`,
a snapshot from fourteen minutes later. So `latest` moves, but only from one release to the
next. A **`vX.Y.Z` tag is the fixed point**: the git tag is annotated and protected against
being moved or deleted, the binary it produces says so about itself
(`bore 1.1.0 - v1.1.0 - <sha8>` — the middle field is the tag, not a branch), and the release
run records the image **digests** so a deployment can pin something that cannot be re-pointed
at all. For anything that must still mean the same thing in six months, reference
`/releases/download/vX.Y.Z/<asset>` or an image digest, not `latest`.

**Docker.** Multi-arch images (`linux/amd64` + `linux/arm64`) are pushed to the GitHub
Packages registry on **every branch push**, tagged by branch and commit. A **`vX.Y.Z` tag**
takes a different route and publishes only after the full test matrix is green — see
[Releases and how a release is gated](#releases-and-how-a-release-is-gated):

```shell
docker run -it --init --rm --network host ghcr.io/manprint/bore <ARGS>
```

| Tag | Runs as | Use for |
|---|---|---|
| `latest`, `v<version>`, `<version>`, `v<major>.<minor>`, `<major>.<minor>`, `<branch>`, `sha-<sha7>` | uid **1000** (non-root) | server side, and any client that does not need the direct UDP path |
| **`client`**, `client-v<version>`, `client-<version>`, `client-v<major>.<minor>`, `client-<major>.<minor>`, `client-<branch>`, `client-sha-<sha7>` | **root** | client side with `--udp` / `--privileged` (see below) |

A release is published under **both** spellings of its version — `:v1.1.0` and `:1.1.0`,
`:client-v1.1.0` and `:client-1.1.0` — which are two names for one manifest, not two images.
Pin whichever you prefer; neither will be withdrawn in favour of the other.

The `:client` tag carries the **same binary** as the default image (it is re-tagged from the
same pipeline run, never rebuilt) and is moved on every pipeline run, so it always tracks the
newest build. It only drops the `USER 1000:1000` line, because Docker/runc clears the whole
capability set for a non-root UID — **even under `--privileged`** — and the direct-UDP path
needs an effective `CAP_NET_ADMIN` for `setsockopt(SO_{RCV,SND}BUFFORCE)`. Without it the
kernel clamps the socket buffers to `net.core.{r,w}mem_max`, direct-path throughput is capped
at roughly `buffer/RTT`, and every socket logs `UDP socket buffer clamped below request`:

```shell
# root image + --privileged  ->  forced=true, no clamp warning
docker run -it --init --rm --privileged --network host \
  ghcr.io/manprint/bore:client local 8080 --to bore.example.com --udp
```

The default (non-root) image works fine for the same tunnel — it just runs with the clamped
buffers. The alternative, if you would rather not run as root, is to raise the ceiling on the
host: `sysctl -w net.core.rmem_max=16777216 net.core.wmem_max=16777216` (`--sysctl` on
`docker run` does **not** work here: `net.core.*` is not network-namespaced). Build it
locally with
`docker build -f docker/Dockerfile.client --build-arg BORE_IMAGE=ghcr.io/manprint/bore:latest -t bore:client .`.

The **same non-root constraint has a second face**, and it bites the server rather than the
client: under `--network host` the default image cannot bind a port **below 1024**. It exits
immediately with `Error: Permission denied (os error 13)`, which reads like a Docker
misconfiguration and is not one. The kernel knob that lets an unprivileged process bind a low
port, `net.ipv4.ip_unprivileged_port_start`, is **per network namespace**: Docker sets it to
`0` in every namespace it creates, so a bridge container binds 80/443 as uid 1000 and nobody
ever notices — while host networking shares the *host's* namespace, where it is the stock
`1024`. Measured on Docker 29.8.0 with this image on a free port 81:

| network | user | port | result |
|---|---|---|---|
| bridge | 1000 | 81 | listening |
| host | 1000 | 81 | **Permission denied (os error 13)** |
| host | 1000 | 17835 | listening (any port ≥ 1024 is fine) |
| host | 1000 + `cap_add: NET_BIND_SERVICE` | 81 | **Permission denied** |
| host | `user: "0:0"` | 81 | listening |
| host | 1000, host `ip_unprivileged_port_start=80` | 81 | listening |

`cap_add: [NET_BIND_SERVICE]` is the natural guess and does **not** work, for exactly the
reason above: the capability lands in the bounding and permitted sets, but a non-root
`execve` clears the effective set and Docker does not raise the ambient one. Nor can you
push the sysctl in per-container — the daemon refuses `--sysctl
net.ipv4.ip_unprivileged_port_start=0` with *"not allowed in host network namespace"*, since
with a shared namespace it would be silently changing the host. So, when running the server
with host networking **and** any port below 1024 (typically `BORE_VHOST_HTTP_PORT=80` /
`BORE_VHOST_HTTPS_PORT=443`), pick one: add `user: "0:0"` to the service, or set
`sysctl -w net.ipv4.ip_unprivileged_port_start=80` on the host (persist it in
`/etc/sysctl.d/`), or keep bridge networking for those frontends. Ports ≥ 1024 need none of
this.

Ready-to-run compose files live in [`docker/`](docker/):

| File | Purpose |
|---|---|
| `docker-compose.server.yml` | Basic server, bridge network, control port + tunnel range forwarded explicitly |
| `docker-compose.server.prod.yml` | Full production server: TLS + secret + admin + SSH gateway, every env var documented (optional ones commented) |
| `docker-compose.client.yml` | `bore local` client example |
| `docker-compose.secret-proxy.yml` | `bore proxy` (secret consumer) example |
| `docker-compose-full-yml.yml` | All-in-one server example (TLS, vhost, UDP, VPN broker, SSH gateway, access logs, web transfer, fast link) |

Every compose file documents **every** `BORE_*` environment variable of the subcommand it
runs (`server`, `local`, `proxy`): active where the example needs it, commented with its
default otherwise. Optional features that are off by default — SSH gateway (`BORE_SSH_*`),
VPN broker (`BORE_VPN*`), access logs (`BORE_WEBSERVER_LOG*`), web transfer
(`BORE_WEB_TRANSFER_*`), fast link (`BORE_FAST_LINK_TRANSFER_*`: needs `ENABLED`, `VHOST`
and a TLS listener) and the UDP hole-punch helpers (`BORE_UPNP`, `BORE_UDP_CANDIDATES`,
`BORE_UDP_NO_STUN`, `BORE_TRY_PORT_PREDICTION`, `BORE_NAT_UDP_RELEASE_TIMEOUT`) — are enabled
by uncommenting their lines. `tests/compose_env_coverage_test.rs` fails if a flag gains an env
var that the examples do not mention, or an example names a variable the binary no longer
reads.

The default image is `ghcr.io/manprint/bore:latest` (override with `BORE_IMAGE`); `latest`
follows the last **stable** release, so features that only exist in a release candidate (for
example fast link, `v1.2.1-rc.2`+) need an explicit tag such as `ghcr.io/manprint/bore:dev` or
`ghcr.io/manprint/bore:v1.2.1-rc.3`. `docker-compose.server.prod.yml` deliberately pins `:dev`.

```shell
docker compose -f docker/docker-compose.server.yml up -d
# or the production template:
docker compose -f docker/docker-compose.server.prod.yml up -d
```

For an SSH-gateway **client** container (no `bore` binary, just OpenSSH + autossh), see
[`compose.ssh.yml`](compose.ssh.yml) at the repo root — a fully documented, env-var-driven
`autossh` wrapper image (`ghcr.io/manprint/bore-ssh-client`) with one example service per
tunnel mode (vhost/public/secret provider/secret consumer). The image already runs with
`ServerAliveInterval=2`, `ServerAliveCountMax=7` and `AUTOSSH_GATETIME=0` (override with
`SERVER_ALIVE_INTERVAL`/`SERVER_ALIVE_COUNT_MAX`), so it reconnects within seconds of a network
outage or an IP change — see
[Connection liveness and outage recovery](#connection-liveness-and-outage-recovery).

Server-side UDP, relay, Docker networking, carrier, and file-descriptor tuning notes are in
[`docs/server/SERVER_UDP_OPTIMIZATION.md`](docs/server/SERVER_UDP_OPTIMIZATION.md).

**Build from source** (Rust 1.89 or newer, `rust-version` in `Cargo.toml`; the Docker builds
pin their base images — `rust:1.100-alpine3.24` for the server image, `rust:1.100-bookworm`
for Android, `messense/cargo-zigbuild:0.24.1` for cross builds, `alpine:3.24` /
`debian:trixie-slim` for client images — and are bumped deliberately):

```shell
cargo install --git https://github.com/manprint/bore --locked bore-cli --features vpn,ssh-gateway
# or, from a checked-out clone:
cargo build --release --all-features
```

**Cross-compilation via Docker** — [`Justfile`](Justfile) builds release binaries into
`./bin/` for several targets (`just --list`):

```shell
just build-amd64       # Linux x86_64
just build-arm64       # Linux aarch64
just macos-m5          # macOS Apple Silicon (aarch64-apple-darwin)
just windows-amd64     # Windows x86_64
just build             # all of the above
just push              # build + push a multi-arch (amd64+arm64) image to Docker Hub
```

### Releases and how a release is gated

A **branch push** publishes immediately: a rolling `<branch>-<sha7>` GitHub pre-release and
mutable `<branch>` / `sha-<sha7>` images. That is deliberate — those artifacts are disposable
and the convenience is the point.

A **`vX.Y.Z` tag** does not. `.github/workflows/release.yml` is the only workflow that answers
to a tag, and it runs the gates FIRST:

| Gate | What it covers |
|---|---|
| CI matrix | `cargo fmt` / `clippy -D warnings` / `cargo test --all-features` on Linux; transfer-path tests on macOS and Windows; VPN cross-checks for windows-msvc, apple-darwin and both Android ABIs; **real device e2e** on `windows-latest` (WinTun adapter, routes, firewall, WinNAT, stale-reclaim) and on `macos-latest` (utun, PF); two Android emulator e2e suites; `cargo audit`; `actionlint` over the workflows themselves |
| Cross-architecture | build **and test** on every target the release ships: 7 Linux targets under `cross` (x86_64/aarch64/armv7/arm/i686, musl + gnueabi), `i686`/`x86_64-pc-windows-msvc`, `aarch64-apple-darwin`; `x86_64-apple-darwin` is cross-built here (the hosted macOS runner is arm64) |
| Browser slice | the `web-transfer` job: frontend unit tests, a bundle rebuild that must leave `web/transfer/dist` unchanged, the serial Rust web-transfer suite, the full browser e2e on **Chromium, Firefox and WebKit**, the cross-engine pair matrix, a time-budgeted fuzz pass over every wire decoder and the packaging gate. Real Chrome, Edge and Brave run in a separate `web-transfer-branded` job, on demand and weekly |
| netns e2e | the nine root network-namespace correctness suites — admin dashboard, local/proxy, secret, vhost (+ hard), SSH gateway, the `--udp` connection-window regression, VPN (+ hard) — **blocking** for a release, unlike on a branch push |

Only then do the three publishing workflows run, as called workflows: the GHCR images, the
`bore-ssh-client` image, and the GitHub Release with every Linux, Windows and Android binary
attached.

**The data of the firewall is always that of the day.** The countries and the address lists are
downloaded while the image is built and for `bore-firewall-data.tar.gz`; if that fails, so does the
publication, and running the failed jobs again is enough. The **rules** of the WAF are in the
repository, and `.github/workflows/firewall_rules.yml` looks after them: every Monday it takes the
latest OWASP CRS and the rule list of AWS and, if something is new and passes the tests of the WAF,
opens a pull request on `dev`. A release also says if they are not the latest ones ("Advisory / WAF
rules up to date"), without stopping: a tag cannot be moved. To know before tagging:

```shell
python3 scripts/firewall/check_aws_rules.py      # names and actions of the rules, against the AWS documentation
python3 scripts/firewall/update_crs.py --check   # attack patterns, against the latest CRS (needs PyYAML)
python3 scripts/firewall/update_crs.py           # take them; then: cargo test --lib firewall::
```

**The macOS legs run separately, in `.github/workflows/release-macos.yml`.** Hosted arm64
macOS runners are routinely unavailable (jobs cancelled with zero steps: "The job was not
acquired by Runner of type hosted even after multiple attempts"), and a release that waits for
them ships nothing on any platform. So `release.yml` calls every gate and the binary
publication with `platforms: no-macos`, and `release-macos.yml` runs ONLY the macOS legs of
the same gates (transfer paths, the apple-darwin VPN cross check, the utun/PF device e2e, the
`aarch64-apple-darwin` build + test and the `x86_64-apple-darwin` build) and then attaches
`bore-x86_64-apple-darwin` / `bore-aarch64-apple-darwin` (raw + `.tar.gz`) to the release that
already exists. No Darwin binary is published before its own gates.

It runs three times a night (23:17, 01:17, 03:17 UTC): it looks at the newest version-tag
release, does nothing if the four Darwin assets are there, and otherwise starts itself on that
tag — or re-runs only the failed jobs of the previous attempt, so a night that obtained some
of the runners does not have to win all of them again. **Until it has gone green the release
has no `bore-*-apple-darwin` asset** and `/releases/latest/download/bore-aarch64-apple-darwin`
answers 404. To run it by hand:

```shell
gh workflow run release-macos.yml --ref v1.2.0   # gate + publish the Darwin binaries of that tag now
gh workflow run release-macos.yml                # what the nightly does: find the release, start or resume
gh workflow run release-macos.yml --ref dev -f rehearse=true   # macOS gates on a branch, nothing published
```

The build half runs on the tag ref, so it uses the workflow files as they are at that tag: a
tag older than `release-macos.yml` cannot be completed by it.

Before any of that, a preflight refuses the release unless the tag is `vMAJOR.MINOR.PATCH`,
**`Cargo.toml`'s version equals the tag without the `v`**, `Cargo.lock` is already in sync,
the tagged commit is an ancestor of `main`, and the tag is **annotated** (`git tag -a`). The
version check is the one that matters in practice: `bore --version` prints `Cargo.toml`'s
version, so a `v1.1.0` tag on a crate still at `1.0.0` would ship an image named `v1.1.0`
whose contents introduce themselves as `1.0.0` — a mismatch invisible from outside the
container. The annotated check asks the **GitHub API**, not the checkout: `actions/checkout`
fetches a tag push as `+<commit sha>:refs/tags/<tag>`, so the runner's local ref is a
lightweight ref to the commit however the real tag was made, and `git cat-file -t` on it
answers `commit` for a perfectly annotated tag.

To cut a release:

```shell
# 1. bump the crate version and let Cargo.lock follow
#    (edit Cargo.toml's [package] version, then)
cargo metadata --format-version 1 >/dev/null

# 2. commit on main and let CI go green
# 3. tag the exact commit CI validated, and push the tag
git tag -a v1.2.0 -m "bore v1.2.0"
git push origin v1.2.0
# 4. the Darwin binaries follow from release-macos.yml (nightly, or by hand as above)
```

**Prereleases (`v1.2.0-rc.1`) are the one exception, and they may be cut from any branch.**
A prerelease exists to be installed and exercised *before* the code reaches `main`, so
requiring `main` first would leave it nothing to test — the ancestry check above is the only
one it is exempt from, and the tag shape, the crate version (`1.2.0-rc.1` in `Cargo.toml`
too), `Cargo.lock` and the annotation are all still enforced. The same gates run: a
prerelease is published only after the full CI matrix, the cross-architecture matrix and the
blocking netns e2e suites are green.

What it buys with that exemption is that **nothing pointing at a moving target can receive it
by accident**. Whether a release is a prerelease is derived from the tag itself — a semver
prerelease identifier, i.e. anything after a `-` — never from a flag somebody has to
remember, so the two can never disagree:

| coordinate | `v1.2.0` | `v1.2.0-rc.1` |
| --- | --- | --- |
| GitHub Release | release | **pre-release** |
| `/releases/latest/download/...` | this one | never |
| `ghcr.io/manprint/bore:` | `v1.2.0`, `1.2.0`, `v1.2`, `1.2`, `latest` | `v1.2.0-rc.1`, `1.2.0-rc.1` only |

The `v` spelling of an image tag comes from `{{raw}}` — the tag exactly as pushed — and not
from a `v{{version}}` pattern: `docker/metadata-action` emits **nothing** for the latter when
the semver tag is a prerelease, which is how `v1.2.0-rc.1` shipped under `:1.2.0-rc.1` alone
and left all three digests in its release body unresolved. The withholding of
`{{major}}.{{minor}}` from a prerelease is the opposite case and is deliberate: it is what
keeps `:1.2` from ever pointing at a release candidate.

Install a prerelease by naming it exactly — `ghcr.io/manprint/bore:v1.2.0-rc.1`, or the asset
URL under `/releases/download/v1.2.0-rc.1/` — or better, by the digest the release body pins.

Run `Release` from the Actions tab with **`publish: false`** to rehearse: the gates run and
nothing is published. Worth doing whenever the release path itself changed, because a
publishing bug otherwise surfaces at the least recoverable moment there is. Know its one
limit: a rehearsal runs on a branch, so `github.ref_type` is not `tag` and the five preflight
tag checks report "rehearsal mode" and are skipped. They are exercised only by a real tag.

**Tags never move.** A repository ruleset (`Tags are immutable`, target `tag`, applied to
every tag) refuses `deletion`, `update` and `non_fast_forward` on the server side, so a tag
in this repository is a fixed reference to one commit — not a pointer that merely has not been
moved yet. Verified against the live server, not assumed: a delete and a force-move both come
back `push declined due to repository rule violations`. A release therefore has three
independent fixed coordinates: the tag, the commit it names, and the image **digests** the
release run records in the release notes. The digest is the strongest of the three, because a
registry tag is still a pointer and a digest is the content's own hash.

The rule is deliberately wide. It also covers the repository's historical `vpn-<sha>`,
`vhost-<sha>` and `windows-<sha>` snapshot tags, which means tidying those up now needs the
ruleset disabled for the duration — a deliberate trade, made because "a tag is a fixed point"
is easier to rely on when it has no exceptions. Note the related trap the release trigger had
to dodge: `tags: ["v*"]` is a glob, not a semver test, so it matched every one of those
snapshot tags too; `release.yml` triggers on `v[0-9]*`.

### Upstream-only channels (plain tunnel, no VPN/vhost/transfer/SSH-gateway)

```shell
cargo install bore-cli        # crates.io — upstream ekzhang/bore
brew install bore-cli         # Homebrew core formula — upstream
yay -S bore                   # AUR — upstream
```

```shell
# Gentoo (gentoo-zh overlay) — upstream
sudo eselect repository enable gentoo-zh
sudo emerge --sync gentoo-zh
sudo emerge net-proxy/bore
```

Fine if you only need a basic public/secret TCP tunnel and don't need VPN, vhost, transfer,
or the SSH gateway.

## Command overview

Commands and utilities. `-v`/`-vv` (global) raises log verbosity to
debug/trace; `RUST_LOG` overrides. All flags accept the matching `BORE_*` environment
variable shown in each table — handy for Docker/systemd.

| Command | Role | Section |
|---|---|---|
| `bore local <PORT>` | Expose a local port: public tunnel, or secret-tunnel provider with `--tcp-secret-id` | [Detailed usage](#detailed-usage) |
| `bore proxy` | Consume a secret tunnel, exposing it on a local port | [Detailed usage](#detailed-usage) |
| `bore vhost <TARGET>` | Expose local HTTP(S) at a subdomain, no dedicated port | [Vhost](#vhost--subdomain-reverse-proxy) |
| `bore sshjhost <TARGET>` | Publish an SSH daemon as a namespaced stock-OpenSSH ProxyJump target | [SSH jump hosts](#ssh-jump-hosts) |
| `bore server` | Run the relay server (control port, tunnels, vhost, VPN broker, SSH gateway, admin page) | [Self-hosting](#self-hosting) |
| `bore transfer listener` / `bore transfer sender` | Resumable, BLAKE3-verified file transfer over the tunnel transport | [Secure file transfer](#secure-file-transfer-bore-transfer) |
| `bore transfer link` | Publish files, directories or one-shot producer output as an HTTPS download link | [Public download link](#public-download-link-bore-transfer-link) |
| `bore transfer web` | Open a browser-to-browser end-to-end encrypted transfer room and hold it | [Browser-to-browser transfer](#browser-to-browser-transfer-bore-transfer-web) |
| `bore test-udp` | NAT/UDP diagnostic; two-peer latency/bandwidth test with `--tcp-secret-id` | [Diagnosing UDP/NAT](#diagnosing-udp--nat-bore-test-udp) |
| `bore vpn listen` / `bore vpn connect` | Point-to-point L3 VPN (`--features vpn`, root/`CAP_NET_ADMIN`) | [VPN](#vpn--point-to-point-l3-tunnel) |
| `bore firewall check` / `update` / `rules` | Check the files of the server's firewall and try them on a visitor, download countries and address lists, list the WAF rules | [Firewall and WAF](#firewall-and-waf) |
| `bore hash-password` | Generate an Argon2id hash line for `--ssh-passwords-file` (`--features ssh-gateway`) | [SSH ingress gateway](#ssh-ingress-gateway) |

The default server for every client/proxy/transfer/test-udp command, if `--to`/`BORE_SERVER`
is omitted, is `https://brp.0912345.xyz`.

The `--to` value selects the control-connection transport:

| `--to` | Scheme | Default port | TLS |
|---|---|---|---|
| `bore.tld` | bare | control port (`7835`) | no |
| `bore.tld:9000` | bare + port | 9000 | no |
| `http://bore.tld` | http | 80 | no |
| `https://bore.tld` | https | 443 | **yes** (`--insecure` for self-signed) |
| `https://bore.tld:7835` | https + port | 7835 | **yes** |

## Detailed usage

This section describes detailed usage for the `bore` CLI command.

### Local forwarding

You can forward a port on your local machine by using the `bore local` command. This takes a
positional argument, the local port to forward. If you omit `--to`, the client defaults to
`https://brp.0912345.xyz`; pass `--to` or `BORE_SERVER` to override it.

```shell
bore local 5000
```

You can optionally pass in a `--port` option to pick a specific port on the remote to expose,
although the command will fail if this port is not available. To expose a different host on
your local area network besides the loopback address `localhost`, either pass
`--local-host`, or embed the host directly in the positional argument as `HOST:PORT` (same
syntax as `bore vhost`'s target):

```shell
bore local 10.10.16.138:5000
```

The two ways of specifying the host must agree: passing both `--local-host` and an embedded
`HOST:PORT` is fine as long as the hosts match, but a mismatch (e.g.
`bore local 10.10.16.138:5000 --local-host 192.168.1.1`) is rejected with a "conflicting
host" error instead of silently picking one.

```text
Starts a local proxy to the remote server

Usage: bore local [OPTIONS] <PORT>

Arguments:
  <PORT>  The local port to expose, or HOST:PORT to target a non-localhost
          service [env: BORE_LOCAL_PORT=]

Options:
  -l, --local-host <HOST>      The local host to expose (default: localhost;
                                must match PORT's embedded host if it has
                                one, else rejected as conflicting)
  -v, --verbose...              Increase log verbosity (-v debug, -vv trace; RUST_LOG overrides)
  -t, --to <ADDR>               Address of the remote server [env: BORE_SERVER=] [default: https://brp.0912345.xyz]
  -p, --port <PORT>             Optional port on the remote server to select [default: 0]
  -s, --secret <SECRET>         Optional secret for authentication [env: BORE_SECRET]
      --tcp-secret-id <ID>      Register as a named secret tunnel [env: BORE_TCP_SECRET_ID=]
      --insecure                Skip TLS certificate verification [env: BORE_INSECURE=]
      --https[=<off|on|redirect>]   Per-tunnel HTTPS policy; bare --https = on. off=plain/raw only; on=terminate TLS, serve HTTP+HTTPS; redirect=terminate TLS + 308 HTTP→https. Absent inherits the server default; a request without server TLS falls back to HTTP with a warning [env: BORE_HTTPS=]
      --force-https             Deprecated: use --https=redirect (kept as an alias) [env: BORE_FORCE_HTTPS=]
      --udp                     Prefer a direct UDP/QUIC data path (public: server→client QUIC; secret: hole-punched). Falls back to relay. [env: BORE_PREFER_UDP=]
      --stun-server <HOST:PORT> STUN server for the direct path [env: BORE_STUN_SERVER=]
      --upnp                    Acquire a managed router mapping (PCP first, UPnP-IGD fallback; renewed + released automatically) [env: BORE_UPNP=]
      --udp-candidate <IP:PORT> Manual public endpoint to advertise (repeatable / comma-separated) [env: BORE_UDP_CANDIDATES=]
      --udp-no-stun             Skip STUN discovery; manual/local/port-mapped candidates only [env: BORE_UDP_NO_STUN=]
      --try-port-prediction     Advertise predicted symmetric-NAT ports (opt-in, best-effort) [env: BORE_TRY_PORT_PREDICTION=]
      --nat-udp-preferred-port <PORT> Bind the UDP hole-punch socket to a fixed port (0=random) [env: BORE_NAT_UDP_PORT=]
      --nat-udp-release-timeout <SECS> Re-check interval when the NAT remapped the preferred UDP port (default 600s, 0=disable) [env: BORE_NAT_UDP_RELEASE_TIMEOUT=]
      --max-conns <N>           Max concurrent connections: direct UDP path (secret provider) / this tunnel's port on the server (public) (default 1024) [env: BORE_MAX_CONNS=]
      --basic-auth <USER:PASS>  Protect the tunnel with HTTP Basic auth [env: BORE_BASIC_AUTH]
      --notes <TEXT>            Note shown on the server's admin status page [env: BORE_NOTES=]
      --carriers <N>            Parallel TCP carrier connections for the data path (public tunnels; default 1) [env: BORE_CARRIERS=]
      --auto-reconnect          Reconnect automatically with backoff if the connection drops [env: BORE_AUTO_RECONNECT=]
      --webserver-log <DIR>     Write access logs in nginx-combined format to <DIR> [env: BORE_WEBSERVER_LOG=]
      --webserver-log-max-files <N> Max rotated log files per target (default 4) [env: BORE_WEBSERVER_LOG_MAX_FILES=]
      --webserver-log-max-file-size <MB> Max MiB per log file before rotation (default 100) [env: BORE_WEBSERVER_LOG_MAX_FILE_SIZE=]
  -h, --help                    Print help
```

```text
Connects to a named secret tunnel and exposes it on a local port

Usage: bore proxy [OPTIONS] --local-proxy-port <ADDR> --tcp-secret-id <ID>

Options:
      --local-proxy-port <ADDR>  Local address to listen on, e.g. ":5555" or "127.0.0.1:5555" [env: BORE_LOCAL_PROXY_PORT=]
  -v, --verbose...               Increase log verbosity (-v debug, -vv trace; RUST_LOG overrides)
  -t, --to <ADDR>                Address of the remote server [env: BORE_SERVER=] [default: https://brp.0912345.xyz]
  -s, --secret <SECRET>          Optional secret for authentication [env: BORE_SECRET]
      --tcp-secret-id <ID>       Identifier of the secret tunnel to connect to [env: BORE_TCP_SECRET_ID=]
      --insecure                 Skip TLS certificate verification [env: BORE_INSECURE=]
      --udp                      Prefer a direct UDP hole-punched path [env: BORE_PREFER_UDP=]
      --stun-server <HOST:PORT>  STUN server for the direct path [env: BORE_STUN_SERVER=]
      --upnp                     Acquire a managed router mapping (PCP first, UPnP-IGD fallback; renewed + released automatically) [env: BORE_UPNP=]
      --udp-candidate <IP:PORT>  Manual public endpoint to advertise (repeatable / comma-separated) [env: BORE_UDP_CANDIDATES=]
      --udp-no-stun              Skip STUN discovery; manual/local/port-mapped candidates only [env: BORE_UDP_NO_STUN=]
      --try-port-prediction      Advertise predicted symmetric-NAT ports (opt-in, best-effort) [env: BORE_TRY_PORT_PREDICTION=]
      --nat-udp-preferred-port <PORT> Bind the UDP hole-punch socket to a fixed port (0=random) [env: BORE_NAT_UDP_PORT=]
      --nat-udp-release-timeout <SECS> Re-check interval when the NAT remapped the preferred UDP port (default 600s) [env: BORE_NAT_UDP_RELEASE_TIMEOUT=]
      --notes <TEXT>             Note shown on the server's admin status page [env: BORE_NOTES=]
      --carriers <N>             Parallel TCP carrier connections for the relay data path (default 1) [env: BORE_CARRIERS=]
      --auto-reconnect           Reconnect automatically with backoff if the connection drops [env: BORE_AUTO_RECONNECT=]
  -h, --help                     Print help
```

### Parallel carriers (`--carriers`)

By default a public tunnel multiplexes **every** proxied connection over a **single** TCP
connection to the server. Under packet loss that causes cross-connection head-of-line
blocking (one flow's lost segment stalls all the others sharing the TCP), and every flow
shares one TCP congestion window.

`--carriers N` opens **N parallel TCP connections** and spreads proxied connections across
them (round-robin). A lost segment then only stalls the ~1/N flows on that carrier, and each
carrier gets its own congestion window:

```shell
bore local 8080 --to bore.tld -p 9000 -s mysecret --carriers 4
```

It applies to **every relay leg**, because the server is always in the relay data path:

- **Public tunnel** (`bore local --carriers`): the server→client leg.
- **Secret provider** (`bore local --tcp-secret-id --carriers`): the server→provider leg
  (the bottleneck shared by *all* consumers of that provider).
- **Secret consumer** (`bore proxy --carriers`): the consumer→server leg.

```shell
bore local 8080 --to bore.tld -p 9000 -s mysecret --carriers 4          # public
bore local 8080 --to bore.tld --tcp-secret-id app -s mysecret --carriers 4   # provider
bore proxy --to bore.tld --tcp-secret-id app -s mysecret --local-proxy-port :5555 --carriers 4
```

When it helps and when it doesn't:

- **Helps** concurrent workloads: parallel `rclone`/S3/WebDAV transfers, browsers (many
  requests), streaming — especially on a lossy or high-latency link to the server.
- **No change** for a single bulk transfer (one flow = one carrier). One carrier is one TCP
  connection, so it runs at most `window / RTT`, and the window is capped by the SENDING
  side's `net.ipv4.tcp_wmem` max (and the receiver's `tcp_rmem` max). The common kernel
  default of 4 MiB caps one carrier at ~610-720 Mbit/s at 35 ms RTT. Raise both ceilings on
  **both** ends; the server's leg matters for downloads, the client's for uploads:

  ```shell
  # client host (and the server host when it runs on the host network)
  printf '%s\n' 'net.ipv4.tcp_wmem = 4096 65536 16777216' \
    'net.ipv4.tcp_rmem = 4096 131072 16777216' 'net.ipv4.tcp_slow_start_after_idle = 0' \
    'net.core.rmem_max = 16777216' 'net.core.wmem_max = 16777216' \
    | sudo tee /etc/sysctl.d/99-bore.conf && sudo sysctl --system
  ```

  For a server in a **bridge-network container**, `net.ipv4.tcp_*` are per network
  namespace, so set them in compose (`sysctls:` with the same three keys);
  `net.core.*` are global and must stay on the host. Measured 2026-10-10 on a 1 Gbit,
  35 ms path (`IONOS_SERVER_VPC.md`): `--carriers 1` went from 527-733 to 930-938 Mbit/s
  downstream with the server tuned, and from 575-625 to 716-747 Mbit/s upstream with the
  client tuned too, which is line rate both ways with ONE carrier. These are ceilings, not
  reservations: autotuning still grows only the sockets that need it.
- **No change** either when the receiving end's last mile **loses packets** (Wi-Fi, 4G): there
  the single flow is capped by the sender's congestion controller, not by its window. The
  kernel default `cubic` reads every loss as congestion; measured 2026-10-11, one download
  through a vhost to a Wi-Fi client sat at 31.4 MB/s with `cubic` and reached 57.6 MB/s with
  `bbr` in the server's network namespace — the same on the relay and with `--udp`. The
  lever is the server's `net.ipv4.tcp_congestion_control`, not `--carriers`; see
  [Host tuning for bandwidth](#host-tuning-for-bandwidth).
- The server is always in the relay data path, so this does **not** add bandwidth or bypass
  the server — it removes the single-TCP bottleneck on the relay leg only.

The server caps `N` at its `--max-carriers` (default 16) for public tunnels and providers; a
larger request is clamped, and `--max-carriers 1` disables the pool (single connection). A
carrier that drops mid-session is re-dialed automatically; the tunnel never breaks (it just
runs with fewer carriers until the re-dial succeeds). Default `1` = unchanged behaviour.

**The UDP direct path needs no `--carriers` for secret tunnels and transfer.** When a secret
tunnel runs over a direct hole-punched path (`--udp`), each proxied connection already rides
its **own native QUIC stream**, which QUIC keeps independently loss-isolated — so there is no
single-stream head-of-line blocking to fix. `--carriers` widens the relay; `--udp` fixes the
direct path. They compose (the relay pool is used whenever a tunnel is on the relay
fallback).

**Exception — `bore vhost --udp` and `bore local --udp` (public tunnel):** there `--carriers
N` *also* sizes the QUIC direct path. The client/provider opens `N` parallel QUIC
**connections** and the server pools them and round-robins proxied connections across them,
parallelizing per-connection crypto/congestion across cores (capped at 32, not by
`--max-carriers`). Both need `bore server --udp`; both fall back to the TCP relay
per-connection when the direct path is unavailable. As always, a single flow over one
connection is not split — see
[`docs/campagna-2026-09-13/public/CARRIER_TUNING.md`](docs/campagna-2026-09-13/public/CARRIER_TUNING.md).

**Measured recommendation for `bore vhost` (staging, 2026-09-11).** There is no single
best carrier count; pick by workload:

| workload | setting | measured |
| --- | --- | --- |
| web app / file server: small requests alongside occasional bulk | `--carriers 8` | small-request p95 under one bulk transfer 14.06 → **4.92 ms**; 393 → **1162 req/s** under two; costs ~11 % of peak single-transfer bandwidth |
| one big transfer at a time | `--carriers 1` (default) | **59.10 MB/s** down / **93.67** up, against 52.55 / 72.17 at 8 — carriers split one flow's congestion window |
| unknown or mixed | `--carriers 0` (adaptive) | matches static 8 (median ratio 1.033) while holding one carrier; grows only when a small request actually contends with bulk |

On a clean idle path carriers still cost (median c4/c1 = 0.88), which is why `1` is the
default. **`--udp` is not a bandwidth upgrade**: against a real file server the TCP relay was
faster on small requests (93.93 vs 103.74 ms p50), equal or better on sustained bulk, about
half the CPU per GiB, and 36× cheaper in cloud-instance network allowance. Turn it on for
many simultaneously held connections (14 ms vs 1436 ms behind 512) or for lossy paths (2.7×).

**Measured recommendation for a PUBLIC tunnel (`bore local`), staging 2026-09-11.** The
numbers are NOT the same as vhost's above, and the difference is not noise — see
[`docs/campagna-2026-09-13/evidenze/PUBLIC_STAGING_EVIDENCE_2026-09-11.md`](docs/campagna-2026-09-13/evidenze/PUBLIC_STAGING_EVIDENCE_2026-09-11.md).

| workload | setting | measured |
| --- | --- | --- |
| several concurrent connections (a browser, parallel transfers) | `--carriers 4` | 4 concurrent transfers: **303.60 MB/s** down at 4 carriers against 210.25 at 1 (**1.44×**); upload peaks at 2 (**229.30** against 154.90, 1.48×) |
| one big transfer at a time | `--carriers 1` (default) | a single flow rides one carrier whatever N is; the extra sockets only cost |
| — | `--carriers 8` | worse than 4 in BOTH directions — the server's two vCPUs and the instance allowance become the bound |

Why the sign differs from vhost: the vhost ladder moved ONE bulk flow (one carrier used, the
rest idle overhead), the public ladder moves FOUR concurrent connections, which the server
actually spreads. Match the setting to the concurrency, not to the transport.

**`--udp` on a public tunnel is not a bandwidth upgrade either.** On a clean in-region path
the TCP relay won all ten paired runs — median **1.51×** on download, **1.34×** on upload —
and won the small-request tail as well (p95/p99 **6.23/8.77 ms** relay against 10.76/17.79 ms
direct). It pays off where the relay cannot compete: at 32 concurrent HTTP connections the
direct path took the tail (p95 3.48 vs 4.58 ms, p99 3.96 vs 7.27 ms), and on a lossy path it
is the one that keeps serving.
Full evidence:
[`docs/campagna-2026-09-13/evidenze/VHOST_STAGING_EVIDENCE_2026-09-10_DEV_RESULT.md`](docs/campagna-2026-09-13/evidenze/VHOST_STAGING_EVIDENCE_2026-09-10_DEV_RESULT.md),
and in Italian
[`docs/campagna-2026-09-13/vhost/final_vhost_perf_review.md`](docs/campagna-2026-09-13/vhost/final_vhost_perf_review.md) §12.

**Proxy copy buffer:** `BORE_PROXY_BUFFER_SIZE` (default 256 KiB; accepts a
`KB`/`MB`/`GiB`/... suffix, clamped `[4 KiB, 16 MiB]`) sets the per-direction relay/splice
buffer. Set it on the server (relay buffers) and/or a provider (local splice); a larger
buffer helps high-latency, high-BDP links, not single-stream throughput on a fast LAN.
The resolved value is reported as `proxy_buffer_size` by `GET /admin/api/v1/config` and in
the dashboard's Configuration panel, so a deployment can be checked against the default
rather than assumed.

**Mux transport buffer:** every yamux-muxed TCP connection (control, carriers, relay) is
read and written through a userspace buffer, and yamux frames are cut at the same size.
`BORE_MUX_BUFFER_SIZE` (default 256 KiB; accepts a `KB`/`MB`/... suffix, clamped
`[16 KiB, 1 MiB]` — 1 MiB is the largest frame a yamux peer accepts) sets both. Before
1.4.0 each 16 KiB frame cost two `write` syscalls (12-byte header, then body) and, over
TLS, two records; with the buffer a burst leaves in one write. Each side sizes only what it
*sends*, so a 1.4 peer interoperates with an older one in both directions. Memory is
touched only as data arrives: an idle connection costs a few pages, a connection that has
moved bulk data up to twice the buffer.

**Aborted downloads and the relay's window:** the yamux that bore ships (`crates/yamux`) carries two
fixes, described in [`crates/yamux/PATCH.md`](crates/yamux/PATCH.md). When a visitor aborts a
download, the connection to the origin is closed at once; before, it stayed open on the provider's
machine with up to 16 MiB of kernel memory each, until the provider exited. And one download on a
link of a fraction of a millisecond no longer stays at ~1.9 Gbit/s for its first seconds. Updating
the server is enough for public tunnels and vhosts; for a secret tunnel update the consumer
(`bore proxy`) too.

**Allocator:** the static `x86_64`/`aarch64` musl builds — the release binaries and the
Docker image — use [mimalloc](https://github.com/microsoft/mimalloc) (Cargo feature
`mimalloc`, on by default) instead of musl's `malloc`, which serializes every thread on one
lock. Freed memory is returned to the OS immediately (purge delay 0, set at start-up;
`MIMALLOC_PURGE_DELAY=<ms>` in the environment overrides it). Every other target (glibc,
macOS, Windows, Android, 32-bit musl) keeps the system allocator, with or without the
feature. `bore --version` is unchanged; to build without it use `--no-default-features
--features udp`.

**TLS handshake bound:** a TLS handshake on the control port or on the HTTPS vhost port
must complete within 10 s. A client that connects and never finishes it used to hold its
task (and, on the vhost port, a `--max-conns` permit) for as long as it kept the TCP
connection open.

**Direct-path QUIC liveness:** `BORE_DIRECT_QUIC_KEEPALIVE_MS` (default 3000) and
`BORE_DIRECT_QUIC_IDLE_MS` (default 10000, clamped `[1 s, 600 s]`) set the keep-alive
interval and idle timeout of a `--udp` direct connection. The idle timeout is also the
width of the window in which requests already committed to a direct stream are lost when
UDP stops working: with the peer silent, opening the stream and writing `STREAM_READY`
both succeed locally, so the request waits for the connection itself to time out before
the next one falls back to the warm TCP relay (which takes ~12 ms and is transparent).
Lowering the idle timeout shortens that window proportionally. The resolver keeps two
consecutive keep-alive losses survivable by **tightening the keep-alive** when the
requested pair would not (`max_idle >= 3 × keepalive`), and warns when it does — so the
value in force can differ from the value requested, and both `direct_quic_keepalive_ms`
and `direct_quic_idle_ms` are published on `GET /admin/api/v1/config`.

**VPN TUN transmit queue (`BORE_VPN_TUN_TXQUEUELEN`, default 128).**
A TUN device has **two** queues in series: the qdisc, and then the device's own skb
queue — bounded by `txqueuelen` — which the application reads from. The qdisc only
builds a backlog once the device queue is full, so a deep device queue makes the
`fq_codel` most systems install by default completely inert (`tc -s qdisc` duly reports
`backlog 0b 0p` while the path carries hundreds of milliseconds of traffic).

The bound counts **packets**, and the VPN runs with TUN offload, so one entry is a GSO
super-packet — measured at ~34 KB (603 MB carried in 17 827 entries). The kernel default
of 500 is therefore up to ~17 MB of buffering, or ~360 ms at 375 Mbit/s, and bore used to
leave it in place. Measured on a real path (workstation → AWS eu-south-1, one link held
across the ladder so only this value changed, inner TCP upload):

| `txqueuelen` | goodput | RTT under load |
|---:|---:|---:|
| 500 (kernel default) | 248.3 Mbit/s | 147.0 ms |
| 256 | 272.3 Mbit/s | 110.6 ms |
| 192 | 277.6 Mbit/s | 114.5 ms |
| **128 (bore default)** | **265.7 Mbit/s** | **97.0 ms** |
| 64 | 258.2 Mbit/s | 92.3 ms |

The kernel default is the worst rung on *both* axes. 128 rather than 64 because the
useful region has a cliff below it (32 → 91.5 Mbit/s, 8 → 5.6 Mbit/s), so the shipped
value sits in the middle of the good region and not at its edge. Set
`BORE_VPN_TUN_TXQUEUELEN=0` to leave the kernel's own value untouched; other values are
clamped to `[16, 500]`. Linux only; applying it is best effort, so a kernel that refuses
the write leaves a working tunnel rather than failing the link.

**Direct-path UDP socket send buffer (`BORE_DIRECT_UDP_SEND_BUF`, default 16 MiB).**
The *receive* buffer is a true buffer and must stay large — an untuned one caps a
congestion-controlled QUIC flow at roughly `buffer / RTT` (see the UDP socket buffer note
above). The *send* buffer is the opposite quantity: it is how much the sender may hand
the qdisc before being told to wait, so depth is experienced as latency. Lowering it
moved the direct carrier's own RTT from 89 ms to 35 ms but did **not** raise throughput
on its own, because the queue re-forms one stage earlier — the dominant queue was the TUN
device queue above. Clamped to `[256 KiB, 16 MiB]`; the receive buffer is unaffected.

**Direct-path congestion controller (`BORE_DIRECT_QUIC_CC`, default `bbr`).**
Accepts `bbr`, `cubic`, `newreno`; anything unrecognised is the default rather than a
panic or a silent third behaviour, because this is read on a data path where a typo must
not change how the tunnel congestion-controls. On a **lossless** bottleneck — a wireless
driver queue, or a shaper that delays rather than drops — a loss-based controller has no
signal to stop growing and a model-based one is only as good as its estimate: measured on
a 375 Mbit/s path with a ~940 KiB bandwidth-delay product, BBR settled on a congestion
window of 13–15 MiB with `lost_pct=0.00`.

MEASURED 2026-09-12, 4 interleaved repetitions, workstation → AWS eu-south-1 over the
direct path with the TUN queue already bounded (inner TCP upload, medians; bare control
423.3 Mbit/s sampled in the same repetitions):

| controller | goodput | % of bare | tunnel rtt avg | tunnel rtt **min** | cwnd |
|---|---:|---:|---:|---:|---:|
| `bbr` (default) | 272.0 Mbit/s | 64.3 % | 123.0 ms | 26.1 ms | 11 MB |
| `cubic` | 278.6 Mbit/s | 65.8 % | 116.0 ms | 26.8 ms | 37 MB |
| `newreno` | 280.9 Mbit/s | 66.4 % | 108.3 ms | 33.4 ms | 37 MB |

The default stays `bbr` even though it lost every paired sample (its best repetition,
273 Mbit/s, is below `newreno`'s worst, 281). Three reasons, in order: the gain is
**+3.3 %**, which does not touch the deficit this campaign is chasing; `newreno` pays for
it with a higher rtt **minimum** under load — the minimum is the standing queue, and a
controller that holds 37 MB in flight against a ~940 KiB BDP is being flattered by a
bottleneck that never drops; and a loss-based controller that is measured only on a
`lost_pct=0.00` link has not been measured on the case it is worst at. On a link you have
qualified as clean, `BORE_DIRECT_QUIC_CC=newreno` is worth the 3 %.

**The lossy-path measurement, 2026-10-11** (`IONOS_SERVER_VPC.md` §6.4): one QUIC stream over a
Wi-Fi last mile, 3 interleaved repetitions per arm, MB/s. Provider on Wi-Fi sending to the
server: `bbr` 58.2/60.1/61.2, `cubic` 60.6/47.1/52.9, `newreno` 59.7/62.3/59.9. Server sending
to a provider on Wi-Fi: `bbr` 61.4/49.2/65.1, `cubic` 63.8/63.2/47.3. No controller separates
from the Wi-Fi's own noise in either direction, so the default stays `bbr`; on that path the
bound that did move the result was the receiver's stream window
([above](#udp-memory-budget-on-wi-fi)).

**Direct-path segmentation offload (`BORE_DIRECT_QUIC_GSO`, default on).**
`BORE_DIRECT_QUIC_GSO=0` disables UDP GSO. GSO is what makes this path cheap (one
`sendmsg` carries many packets) at the cost of handing the driver a burst rather than a
paced stream. Measured: disabling it made throughput *worse* (251.1 vs 254.2 Mbit/s), so
it is left enabled and the knob exists to re-test the trade on a different link.

**Direct-path QUIC handshake and ACK policy (experiment knobs).**
`BORE_DIRECT_QUIC_INITIAL_RTT_MS` (default 100, clamped `[10 ms, 333 ms]`) replaces
RFC 9002's no-information initial RTT on a direct endpoint, which is only ever built
after an authenticated check exchange with that peer — underestimating costs one
duplicate Initial, overestimating costs a full probe timeout of silence.

`BORE_DIRECT_QUIC_ACK_THRESHOLD` and `BORE_DIRECT_QUIC_ACK_MAX_DELAY_MS` request the
QUIC ACK Frequency extension (draft-ietf-quic-ack-frequency-04) from the peer: at most
one ACK per `threshold + 1` ack-eliciting packets, and at most `max_ack_delay`
milliseconds of waiting when that count is not reached. **Both are required** — a
threshold set on its own is refused with a warning and the ACK policy is left at
Quinn's default, because a threshold alone leaves `max_ack_delay` at the peer's
transport parameter (25 ms), which on a direct path is hundreds of round trips.

Measured and **not recommended**: on an in-region direct path (`vm-vm`, 128 MiB over 4
connections, 5 paired arms) a threshold of 10 gave a median of **0.62×** the default's
throughput, with individual pairs ranging 0.02× to 1.04× — the knob makes throughput
bimodal rather than merely slower. Unset — the shipped default — leaves the ACK
behaviour byte-identical to Quinn's. Re-run it with
`TOPO=vm-vm ACK=10 scripts/perf/staging/sec/sec_ack.sh`.

**Reading what is actually in force:** `GET /admin/api/v1/config` derives the whole direct-UDP block from the tuning installed on the server rather than restating the CLI strings, because `--udp-memory-budget` computes the three windows from one number after startup. `udp_direct_slots` reports the aggregate admission bound the budget derived (`null` = no budget, the historical unbounded path) — the CONFIGURED total, which does not move with load; the live "how many are free right now" gauge is `udp_direct_slots_available` on `/admin/api/v1/metrics`.

For bulk transfers, the direct QUIC path is tuned in code with larger flow-control windows
than Quinn's defaults: `DIRECT_QUIC_STREAM_RECEIVE_WINDOW` (16 MiB),
`DIRECT_QUIC_CONNECTION_RECEIVE_WINDOW` (256 MiB), and `DIRECT_QUIC_SEND_WINDOW` (256 MiB) in
`src/shared.rs`. The same defaults can now be overridden on `bore server` with
`--udp-stream-receive-window`, `--udp-connection-receive-window`, `--udp-send-window`,
`--udp-socket-recv-buffer`, `--udp-socket-send-buffer`, and `--udp-max-streams` (or the
matching `BORE_...` env vars, see the [full server flag reference](#full-server-flag-reference));
the server brokers the chosen tuning to the direct-path peers. Bore also requests
`DIRECT_UDP_SOCKET_RECV_BUFFER` and `DIRECT_UDP_SOCKET_SEND_BUFFER` (16 MiB each), sets
`MAX_DIRECT_STREAMS` to 4096, keeps QUIC alive every 3s with a 10s idle timeout, and uses
`quinn::congestion::BbrConfig` for the direct path. If `bore test-udp --test-bandwidth` shows
UDP direct with lower latency but less throughput than TCP relay, that is not automatically a
bug: QUIC is reliable and congestion-controlled over UDP, while the relay uses highly
optimized kernel TCP and may sit close to one peer. Tune those constants only after measuring
both directions with a realistic quota.

**Which transport, and how much CPU it costs.** Measured on a fixed staging deployment
(AWS `t4g.micro`, 2 burstable Graviton2 vCPU, TLS, 1500 MTU) with paired A/B runs, because a
29 % drift in the control made unpaired comparisons meaningless:

- **On a clean, low-RTT path the TCP relay is the right transport, not `--udp`.** 8 of 8
  paired runs favoured the relay, **median 1.589×**. The relay also costs about half the
  client CPU, **2.5× less server CPU per byte**, and **4.5× less server memory** under
  concurrency.
- **`--udp` is a remedy for a lossy or long-RTT path**, and a good one: **2.8×** the relay
  at 1 % packet loss and **2.2×** at +40 ms RTT. On a clean path it is 25–110 % *slower*.
- **`--udp` is not a bandwidth transport.** It tops out at **0.96 Gbit/s** — below a 1 Gbit/s
  link — and **no flag moves it**: `--carriers 1→4` and 1→4 parallel streams take it from 99
  to 120 MB/s and no further. It also draws instance-level packet-rate throttling that the
  relay never triggers. Choose it for resilience, never for throughput.
- **Carriers default to 1 and that is correct** for an idle tunnel: the paired median
  `c=4/c=1` ratio is **0.941**. They earn their keep under loss (~1 MB/s per carrier at 1 %
  loss) and under concurrent bulk load (3× p50 at `c=8`) — which is what
  [`--carriers 0`](#adaptive-carriers-carriers-0) tracks automatically on a vhost.

**Sizing a relay deployment.** The transferable number is **CPU-seconds per GiB**, not MB/s:
absolute throughput is a property of one box and one link, while cost per byte survives a
change of hardware. Measured: **5.74 CPU-seconds per GiB** for the TCP relay under load, on
one Graviton2 core with TLS at 1500 MTU. Divide the target rate by it:

| target | relay cores needed |
| --- | --- |
| 1 Gbit/s | 0.67 |
| 2.68 Gbit/s | 1.90 (the measured ceiling on 2 burstable Graviton2 cores) |
| 5 Gbit/s | 3.34 |
| 10 Gbit/s | 6.7 |

So **a 5 Gbit/s deployment wants 6–8 vCPU and `--carriers 4`**: bore was measured using up to
3.61 cores, and 4 vCPU would leave no margin for TLS handshakes, the admin endpoint and the
OS. x86 should be cheaper per byte than Graviton2 at the same clock, so treat 3.34 as the
ceiling of the estimate rather than the middle of it. The three-script measurement sequence
that produces these numbers on any host is documented in `scripts/perf/README.md`.

**Re-running the whole staging campaign.** `scripts/perf/staging/` holds the complete
harness behind
[`docs/campagna-2026-09-13/evidenze/VHOST_STAGING_EVIDENCE_2026-09-10_DEV_RESULT.md`](docs/campagna-2026-09-13/evidenze/VHOST_STAGING_EVIDENCE_2026-09-10_DEV_RESULT.md)
(English evidence) and
[`docs/campagna-2026-09-13/vhost/final_vhost_perf_review.md`](docs/campagna-2026-09-13/vhost/final_vhost_perf_review.md)
(Italian review): a server host, a same-region measurement VM and a domestic consumer,
driven from one `env.sh` that never enters the repository. Copy
`scripts/perf/staging/env.sh.example`, fill in the coordinates of whichever deployment you
are measuring, run `scripts/perf/staging/provision.sh`, then follow
`scripts/perf/staging/README.md`. Nothing in the tree hardcodes a host, a domain, a key path
or a credential, so pointing it at a different (for example pre-production) server is a
config change, not a code change.

**The browser leg speaks HTTP/1.1, and that is a measured decision, not an omission.** The
vhost edge does not offer `h2` in its TLS ALPN list, so every browser falls back to HTTP/1.1
and opens its usual ~6 connections. Measured with a client at controlled RTT behind netem
(`scripts/vhost_h2_page_load.sh`), on a 31-asset page: **the tunnel contributes only 1–3 ms of
the page at every RTT from 2 ms to 100 ms** — page-load time is the browser's TLS round trips,
not bore's work. HTTP/2 would collapse those round trips and is **1.49–1.74× faster on
small assets alone**, but it loses **half the bulk throughput** (0.51× on a 2 MiB asset at
2 ms RTT) because every stream shares one connection. Net effect on a realistic mixed page:
**0.73× at 2 ms RTT, 1.07× at 21 ms, 1.45× at 100 ms.** So h2 would make a same-region page
slower and only pays for a distant audience serving small-asset pages. Full tables, the graft
study and the recommendation are in
`docs/campagna-2026-09-13/evidenze/VHOST_STAGING_EVIDENCE_2026-09-10.md` §10.

**Direct-path memory: the sizing rule.** The QUIC connection receive window is a
per-connection **ceiling, not a reservation** — a healthy tunnel buffers approximately
nothing. It only fills when the public reader stops draining, which is what a browser
pausing assets or a mobile client on a bad link does. The worst case is therefore:

```
tunnels x carriers x connection_receive_window   <=   available RAM
```

At the defaults that is 256 MiB per tunnel-carrier, so one `--udp --carriers 4` tunnel can
ask the server to hold 1 GiB, and ten tunnels have no bound at all. Measured on a 903 MiB
host: 32 slow readers on a *single* `--udp` tunnel took the server to 536.8 MiB, which timed
out two requests, failed a registration, and made an unrelated tunnel reconnect. It
recovered (no OOM kill, RSS back to 33.6 MB afterwards), but one client's behaviour had
degraded the whole server. The equivalent TCP relay load held 95.1 MiB.

`--udp-memory-budget <SIZE>` bounds it with one number instead of four that must stay in a
fixed ratio:

```shell
# A 2 GiB VPS: give the direct path at most 512 MiB, in windows sized for
# 4-carrier tunnels.
bore server --udp --max-carriers 4 --udp-memory-budget 512MiB
#   -> 128 MiB connection window, 8 MiB stream window, 4 admission slots
```

The connection window becomes `budget / --max-carriers`, so one tunnel at its full carrier
count fits inside the budget; the 16:1 connection-to-stream ratio is always preserved (see
below for why it is load-bearing), and the window is never inflated past the tested 256 MiB
default — a generous budget buys **concurrency** (more slots) rather than bigger windows.
Slots are then `budget / connection_window`, which is the exact aggregate bound.

A direct connection beyond the last slot is **refused, not failed**: that carrier stays on
the warm TCP relay, which F-8 measured as the faster transport on a clean path anyway. Each
refusal is logged and counted in `/admin/api/v1/metrics` as `direct_budget_refusals`. That
counter is history — how many carriers have been turned away since the server started — so
the same endpoint also publishes `udp_direct_slots_available`, the number of slots free
**right now** (`null` when no budget is configured). Read the two together: refusals rising
with the gauge at 0 means the budget is the bound; refusals rising with slots free means
they were taken and released. A slot is released when its direct connection closes, and
the server now closes a tunnel's direct carriers the moment that tunnel deregisters (P-15).
Servers up to v1.2.2 did not: the client's carriers outlived the session and kept each other
alive with keep-alives, so every re-registration of a `--udp` tunnel leaked its slots until
the gauge sat at 0 and every new direct carrier was refused — a server showing
`udp_direct_slots_available: 0` with far fewer live direct carriers than slots has that
leak, and a restart clears it until the fixed version is deployed. The CONFIGURED total is a separate thing and lives on
`/admin/api/v1/config` as `udp_direct_slots`, where it never moves with load. A
budget too small to hold every carrier is still honoured, and says so at startup with the
figure that would hold them all — note that the figure it names raises the BUDGET, and on a
small host the practical remedy is usually the other side of the same inequality, a lower
`--max-carriers`. The flag conflicts with `--udp-stream-receive-window`,
`--udp-connection-receive-window` and `--udp-send-window`, because honouring both would mean
silently discarding one.

**The budget buys concurrency out of single-stream bandwidth, and the server now says so.**
The derivation is `stream_window = budget / --max-carriers / 16`, clamped to
[1 MiB, 16 MiB], and `--max-carriers` is the *absolute ceiling* on the carriers one tunnel
may open — not the number any tunnel actually opens. A ceiling set generously for
concurrency therefore shrinks every tunnel's per-stream window:

| `--udp-memory-budget` | `--max-carriers` | stream window | one stream at 20 ms RTT | at 100 ms |
|---|---|---|---|---|
| (unset) | any | 16 MiB (default) | ~800 MB/s | ~160 MB/s |
| 4 GiB | 16 (default) | 16 MiB | ~800 MB/s | ~160 MB/s |
| 512 MiB | 16 (default) | 2 MiB | ~100 MB/s | ~20 MB/s |
| 512 MiB | 1024 | 1 MiB (floor) | ~50 MB/s | ~10 MB/s |

A congestion-controlled flow cannot have more than one receive window in flight, so its
ceiling is `window / RTT` no matter how much capacity the path has — the same arithmetic
P-13 applies to socket buffers, one layer up. **Concurrent streams each get their own
window**, so this bounds a single large transfer (one `scp`, one big download, one database
restore), not the tunnel's aggregate; a four-connection workload sees four times the figure
above. Measured on staging (1 MiB window, 19.13 ms RTT): `bore test-udp` benchmarked one
direct stream at 376.79 Mbit/s against the 438 Mbit/s the window allows, with quinn
reporting `loss 0 pkts` and a congestion window ten times the receive window — flow control,
not the network — and reported the direct path as *slower* than the TCP relay on the same
pair.

<a id="udp-memory-budget-on-wi-fi"></a>**On Wi-Fi the window binds at a much larger size, and on
the PROVIDER's leg.** When the provider sends over QUIC (every download from a `--udp` tunnel),
the server is the receiver, so it is the server's stream window that limits one connection,
and Wi-Fi raises the RTT under load to ~50 ms. Measured 2026-10-11 (`IONOS_SERVER_VPC.md`
§6.4), provider on a good Wi-Fi uplink, one stream, 6 interleaved repetitions per arm:

| server | stream window | slots | median |
|---|---|---|---|
| `--udp-memory-budget 512MiB --max-carriers 8` | 4 MiB | 8 | 51.2 MB/s |
| `--udp-memory-budget 512MiB --max-carriers 4` | 8 MiB | 4 | **67.8 MB/s** |
| no budget | 16 MiB | unbounded | 69.0 MB/s |

On the same path the server's CPU, the UDP buffers (zero `RcvbufErrors`/`SndbufErrors` at both
ends), the path MTU (1452-byte datagrams) and `BORE_DIRECT_QUIC_CC` (`bbr`, `cubic` and
`newreno` within noise, in both directions) were all ruled out. If providers sit on Wi-Fi,
keep `budget / --max-carriers` at 128 MiB or more (an 8 MiB stream window); because slots
equal `--max-carriers` until the window reaches its clamps, a budget buys EITHER more slots
OR bigger windows, and both at once cost memory: 16 slots of 128 MiB is a 2 GiB budget.

Whenever the derived stream window falls below the tested default, the server warns at
startup with the MB/s figures at both reference RTTs and three remedies: lower
`--max-carriers` to the carrier count tunnels actually use, raise the budget to
`--max-carriers x 256 MiB`, or drop `--udp-memory-budget` and set the three `--udp-*-window`
flags directly. `bore test-udp` prints the windows actually in force
(`UDP direct path tuning : stream recv ... (default ...)`), which is the fastest way to
check a running deployment.

Unset, the behaviour is unchanged: a per-connection ceiling with no aggregate bound. On a
host whose memory cannot hold even one tunnel's worst case, the server warns at startup with
the computed figure and this flag.

**Direct-path throughput on unprivileged hosts.** The 16 MiB UDP socket buffers above are
requested with `SO_{SND,RCV}BUFFORCE`, which bypasses the kernel's `net.core.{r,w}mem_max`
ceiling — but that needs `CAP_NET_ADMIN`. `bore vpn` runs privileged and gets it; an ordinary
`bore local --udp` / `bore proxy --udp` does **not**, so on a host with the stock `*mem_max`
(208 KiB on Ubuntu/Debian/AWS) the buffers are clamped and a single direct flow is capped at
roughly `buffer / RTT` (≈10 MB/s at 20 ms RTT) regardless of the QUIC windows. bore logs a
`warn!` with the remediation when this happens; raise the ceiling with:

```shell
sudo sysctl -w net.core.rmem_max=16777216 net.core.wmem_max=16777216
```

(and the matching `net.core.*mem_default` for it to take effect on new sockets).

**`--udp` selects a *transport*, it does not forward UDP application traffic.** `bore
local`/`bore proxy` forward **TCP** services only; `--udp` chooses a direct **QUIC** data
path for the tunnel itself, with automatic relay fallback. It works for:

- **secret tunnels** (`bore proxy`, `bore local --tcp-secret-id`): peer-to-peer hole-punched
  QUIC between consumer and provider;
- **public tunnels** (`bore local`, no `--tcp-secret-id`): a server→client QUIC path (the
  server is public, so no hole-punch is needed — same model as `bore vhost --udp`).
  `--carriers N` opens N independent QUIC connections (each its own BBR congestion
  controller), exactly like vhost. Requires `bore server --udp`; otherwise the tunnel
  transparently stays on the TCP relay.

The other direct-path flags (`--upnp`, `--stun-server`, `--try-port-prediction`,
`--nat-udp-*`) are hole-punch helpers and apply to **secret tunnels only**; on a public
tunnel they are inert and bore `warn!`s instead of silently ignoring them. To tunnel a **UDP
application** (DNS, game servers, WireGuard, …) use `bore vpn` (L3 overlay), not `bore
local`/`proxy`.

### Automatic reconnection

Both `bore local` and `bore proxy` accept `--auto-reconnect`. When the connection fails to
establish or drops, the client reconnects on its own with a capped exponential backoff of 1,
2, 4, 8 seconds, then every 8 seconds indefinitely; a successful connection resets the
backoff. The same backoff drives `bore vhost`, `bore vpn` and `bore transfer-link`; a VPN link
that had paired retries every 1 s for the first 60 s after it is lost, because its peer is
redialling too ([VPN links](#connection-liveness-and-outage-recovery)). How fast
a dead connection is *noticed* in the first place is described in
[Connection liveness and outage recovery](#connection-liveness-and-outage-recovery).

### Connection liveness and outage recovery

A short network outage — a Wi-Fi drop, an ISP that changes your public IP, a NAT box that
forgets its mapping — usually kills a TCP connection *silently*: no FIN, no RST, both ends
still see the socket as ESTABLISHED. Left to the kernel, such a connection is declared dead
only after `tcp_retries2`, about **15 minutes** on Linux, and until then the server keeps the
dead tunnel's subdomain, port or secret id, so even a client that reconnects is refused
"in use". bore therefore watches its connections at both ends:

| | Default | Effect |
|---|---|---|
| Server heartbeat | every 500 ms | the server writes to every client's control connection |
| Client heartbeat | every **2 s** | the client writes to the server and declares the interval |
| Client silence deadline | **15 s** | no byte from the server for 15 s ⇒ the client drops the connection (the main one and every `--carriers` connection) and `--auto-reconnect` reconnects |
| Server silence deadline | **15 s** (3 × the declared heartbeat, never less than 15 s) | no byte from a client for that long ⇒ the server releases the tunnel's subdomain, public port, secret id or jump alias at once |
| Reconnect backoff | 1, 2, 4, 8 s, then every 8 s | see [Automatic reconnection](#automatic-reconnection) |

Liveness counts **any** byte received on the connection, data included, so a tunnel busy
moving a large transfer is never mistaken for a dead one.

**What a 20 s outage costs.** The client gives up on the dead connection 15 s into the
outage and keeps retrying (each attempt gives up after a few seconds), and the server has released the
old registration by then, so the tunnel is back within one backoff step (at most 8 s) of
the network returning — not 15 minutes. Both `bore local`/`proxy` and `bore vhost`/`sshjhost`
providers behave this way. A public tunnel started with `--port 0` comes back on the
**same public port**: the reconnecting client asks for the port it held, and the server
only picks a new random one if somebody else took it in the meantime (a fixed `--port`
already names its port).

**Brief flicks cost nothing.** A blip shorter than the deadline disconnects nothing: TCP
retransmits what was lost and every tunnel and in-flight connection carries on. Linux
retransmits a lost segment after roughly 0.2, 0.6, 1.4, 3, 6 and 12.6 s, so a path that
comes back within about **12 s** is picked up by a retransmission before either deadline
fires.

**File transfer.** A `bore transfer listener` that is waiting for a sender registers again
after an outage instead of exiting, in both one-shot and `--persistent` mode. A sender, or
a transfer interrupted mid-way on the relay path, fails within about 15 s and keeps its resume state:
running the sender again resumes where it stopped.

**Secret tunnels on the direct path.** The direct UDP path runs between consumer and
provider without the server, so losing the server does not cost a working direct tunnel.
A consumer on the direct path keeps serving and reconnects only when the direct path itself
closes. A provider that loses the server reconnects, so new consumers can find it, while the
direct connections it already serves keep running until they end.

**VPN links.** `bore vpn listen`/`connect` follow the same rules on their control
connection: the client drops a server it has not heard from for 15 s and `--auto-reconnect`
rebuilds the link, and the server releases a silent side's link id (or hub) after 15 s. A
listener that is still **waiting** for its peer is watched too, so it registers again after
an outage instead of waiting on a dead connection. When one side of a link leaves the
server — reaped, exited or reconnecting — the server closes the other side as well, so both
reconnect and pair again instead of one end waiting on a peer that is gone; a hub that leaves
takes its spokes with it the same way. Because both ends are redialling, a link that had paired
retries every **1 s** for the first 60 s after it is lost (then 1, 2, 4, 8 s as usual), so the
end that comes back first is never asleep on a long backoff when its peer returns. A 1:1 link already on the **direct** path does not
cross the server, so a silent server alone does not end it: the link logs one warning and
keeps running, and reconnects when the direct path itself fails. A hub always reconnects,
because its spokes reach it through the server.

**Browser transfer rooms.** The `bore transfer web` CLI that holds a room watches its
connection the same way: it beats every 2 s, the server answers with its own heartbeat,
and each side gives up on 15 s of silence. A room whose owner lost its path to an IP change
is therefore released by the server and resumed by the owner — same URL, same room —
within a backoff step (at most 5 s) of the network returning, well inside the default 60 s
`--web-transfer-owner-grace`. Before, the dead connection outlived any grace and the room was
lost. Against an older server, which sends no heartbeat, the owner never arms its deadline.

The **browser tabs** in a room are watched in both directions too. The server sends a
WebSocket Ping every second; the browser answers it inside its network stack, without
running page script, so even a throttled background tab answers on time. A tab that has
answered once and then goes silent for **20 s** is closed and leaves the room, so the ghost
peer (and its offers) a tab leaves behind after an IP change is gone in seconds, not after
a minute. The page itself sends a `ping` every 5 s and, when nothing at all has come back
for 20 s, drops the socket and reconnects with backoff (250 ms up to 5 s) instead of
waiting for the browser to notice a dead TCP connection, which can take minutes. A
throttled background tab whose own timers stalled never counts that stall as silence.

**SSH gateway sessions.** A stock OpenSSH client (`ssh -R`/`-L`, autossh) cannot run bore's
heartbeat, so the gateway probes it instead: an SSH keepalive every **1 s**, and a session
that has answered nothing for **15 s** is closed and its subdomain, port, secret id or jump
alias released. On the client side use `ServerAliveInterval=2` and `ServerAliveCountMax=7`:
the client then drops a dead server after about 14 s and autossh (or systemd) reconnects,
and its own first probe after a flick still reaches the server before the 15 s deadline. A
longer interval, such as 5 s, would put the retransmission of a probe lost in a 12 s flick
*after* that deadline and turn a flick into a reconnect. The
[SSH gateway examples](#examples-for-every-mode) use exactly these options.

**Tuning.** Both knobs are environment variables of the *client* (`bore local`, `proxy`,
`vhost`, `sshjhost`, `vpn`), read for every connection, so they work unchanged in Docker Compose:

| Variable | Default | Meaning |
|---|---|---|
| `BORE_CTRL_SERVER_SILENCE_MS` | `15000` | client silence deadline; `0` disables it and leaves detection to the kernel (≈15 min) |
| `BORE_CTRL_HEARTBEAT_MS` | `2000` | client heartbeat; the server reaps after 3 × this (min 15 s), so raising it makes a dead tunnel's name take longer to free |

```yaml
services:
  bore:
    command: vhost 127.0.0.1:5000 --subdomain app --udp --auto-reconnect
    environment:
      BORE_CTRL_SERVER_SILENCE_MS: "15000"   # the default; shown for reference
```

**Upgrading.** The full behaviour needs both ends on this version. A newer client against an
older server still notices the dead connection within 15 s and reconnects, but the older
server releases the dead registration only after its own 60 s control timeout (servers
older still: when the kernel gives up), so a fixed subdomain or port is retried every 8 s
until then. An older client against a newer server keeps its old behaviour: it never
declared a heartbeat interval, so the server never applies the 15 s deadline to it — doing
so would reap healthy idle tunnels of clients that do not beat.

### HTTPS on the tunnel port

By default a tunnel port forwards raw TCP. With `--https`, the server terminates TLS on the
tunnel port using its certificate, so the exposed service is reachable over `https://` —
while plain `http://` and raw TCP keep working on the same port:

```shell
# Server has a certificate (see "Serving over HTTPS/HTTP" below).
bore local 8080 --to https://bore.tld -p 9000 -s mysecret --https
# -> https://bore.tld:9000   (TLS, terminated at the server)
# -> http://bore.tld:9000    (plain)
# -> bore.tld:9000           (raw TCP)
```

Add `--https=redirect` (alias `--force-https`) to redirect plain HTTP requests to `https://`
(raw TCP and `https://` keep working):

```shell
bore local 8080 --to https://bore.tld -p 9000 -s mysecret --https=redirect
# -> https://bore.tld:9000   (TLS)
# -> http://bore.tld:9000    (308 redirect to https://bore.tld:9000)
# -> bore.tld:9000           (raw TCP)
```

### WebSocket support

`bore` forwards standard WebSocket connections transparently:

- **Public tunnels** (`bore local`) support `ws://` and, with `--https`, `wss://`.
- **Secret tunnels** (`bore local --tcp-secret-id` + `bore proxy`) support WebSocket traffic
  on both the relay path and the direct UDP path.
- **Vhost** (`bore vhost`) supports standard HTTP/1.1 WebSocket upgrade on both the TCP relay
  and `bore vhost --udp`.

This works because bore only inspects the first bytes needed for routing / TLS / optional
HTTP handling, then switches to a full-duplex byte-stream splice. After the HTTP `101
Switching Protocols` response, WebSocket frames are forwarded unchanged.

Important caveats:

- The supported vhost/browser path is the classic **HTTP/1.1 `Upgrade: websocket`** flow.
  WebSocket over HTTP/2 extended CONNECT is not implemented.
- For `bore vhost --udp`, only the **server->provider** hop uses QUIC; the browser still
  talks HTTP/TLS to the server.
- If a live direct UDP/QUIC path drops, an already-open WebSocket on that path drops too;
  fallback applies to new connections, not migration of an in-flight stream.

End-to-end tests cover public tunnels, secret tunnels, and vhost WebSocket flows.

## Self-hosting

As mentioned in the startup instructions, the CLI defaults to the public server
`https://brp.0912345.xyz`. To self-host `bore` on your own network:

```shell
bore server
```

That's all it takes! After the server starts running at a given address, update the `bore
local` command with `--to <ADDRESS>` to forward a local port to this remote server.

It's possible to specify different IP addresses for the control server and for the tunnels.
This setup is useful for cases where you might want the control server to be on a private
network while allowing tunnel connections over a public interface, or vice versa.

The control port defaults to `7835` but is configurable with `--control-port`; clients then
connect with `--to host:port`.

The control port also serves the browser surface of
[`bore transfer web`](#browser-to-browser-transfer-bore-transfer-web) when the server is
started with `--web-transfer-base-url`; no additional port is bound for it. That stays
true when two browsers transfer **directly**: the WebRTC path runs between them and
needs outbound UDP from each, never an inbound port on the server.

### Host tuning for bandwidth

bore inherits the kernel's TCP behaviour: on each socket it sets only `TCP_NODELAY` and
keepalive, never buffer sizes (that would switch off the kernel's buffer autotuning) and
never the congestion controller. Two host settings decide how fast ONE connection goes, and
both were measured on a 2 vCPU / 1.8 GB VM (`IONOS_SERVER_VPC.md`):

| Setting | What it removes | Measured |
|---|---|---|
| `tcp_wmem`/`tcp_rmem` max 16 MiB, `tcp_slow_start_after_idle=0` | the **window** cap on a clean, high bandwidth-delay path (the 4 MiB kernel default caps one flow at `window / RTT`) | one carrier downstream 527–733 → **930–938 Mbit/s** (1 Gbit, 35 ms, wired client) |
| `tcp_congestion_control=bbr` | the **loss** cap when the receiving end's last mile drops packets (Wi-Fi, 4G); `cubic` reads every loss as congestion | to a Wi-Fi client, one connection: vhost relay 31.4 → **57.6 MB/s** (median of 7 interleaved pairs), vhost `--udp` 27.0 → **62.3**, public tunnel 32.7 → **69.2**; upload into a provider on Wi-Fi 32.1 → **81.4** |

A "download cap around 30 MB/s" that is the same on the relay and with `--udp`, and the same
on two different servers, is the second row: the server's `cubic` talking to a lossy client.

**Server in a bridge-network container** — `net.ipv4.tcp_*` is per network namespace, so the
container sets it for itself and nothing else on the host changes:

```yaml
    sysctls:
      net.ipv4.tcp_wmem: "4096 65536 16777216"
      net.ipv4.tcp_rmem: "4096 131072 16777216"
      net.ipv4.tcp_slow_start_after_idle: "0"
      net.ipv4.tcp_congestion_control: "bbr"
```

The kernel loads `tcp_bbr` on its own when Docker writes the sysctl. A kernel **without** bbr
refuses the write and the container does not start (`failed to write sysctl
net.ipv4.tcp_congestion_control`): check with `modinfo tcp_bbr` first, or drop that line.
The three server examples in `docker/` ship this block.

**Server on the host network or as a native binary** — Docker refuses `net.*` sysctls with
`network_mode: host`, so the same keys go on the host (and become the default for every
program on it), together with the UDP ceilings `--udp` needs, which are global and can never
be set from a container:

```shell
echo tcp_bbr | sudo tee /etc/modules-load.d/bbr.conf
sudo tee /etc/sysctl.d/99-bore.conf <<'EOF'
net.ipv4.tcp_wmem = 4096 65536 16777216
net.ipv4.tcp_rmem = 4096 131072 16777216
net.ipv4.tcp_slow_start_after_idle = 0
net.ipv4.tcp_congestion_control = bbr
net.core.rmem_max = 16777216
net.core.wmem_max = 16777216
EOF
sudo sysctl --system
```

**What `bbr` on the server covers.** A congestion controller acts only on the side that
SENDS, so the server's setting improves every TCP leg the server sends on, when the other end
is lossy: downloads from vhosts and public tunnels (relay and `--udp` alike — the downloader
always speaks TCP to the server), the server → provider leg of an upload into a home provider,
secret-tunnel relay legs, the SSH gateway and jump host toward the ssh client, fast-link and
`bore transfer` relay downloads, the web-transfer relay WebSocket and the VPN relay's outer
carrier. It does **not** touch QUIC direct paths (quinn has its own controller,
`BORE_DIRECT_QUIC_CC`), WebRTC, or anything a client sends toward the server; and on a clean
wired path `cubic` is already at line rate, so it changes nothing there.

**Clients.** Use the same buffer values (`docker/docker-compose.client.yml` explains where they
go). A client that only downloads never needs `bbr`. A provider whose own uplink loses packets
may set it: measured +4 % on a good Wi-Fi uplink, more expected on a worse one. A provider on
Wi-Fi using `--udp` depends instead on the **server's** QUIC stream window, see
[`--udp-memory-budget`](#udp-memory-budget-on-wi-fi).

### Nginx on ports 80/443

For a production VM where Nginx already owns TCP 80/443, use the complete
[Nginx deployment kit](nginx/README.md). It preserves native bore-over-TLS,
plain SSH and SSH-over-TLS, dynamic HTTP/HTTPS vhosts, WebSockets, admin and Web
Transfer on TCP 443 while bore owns UDP 443 for shared QUIC. The guide also
lists the separate STUN and public-tunnel firewall ports required to keep every
feature available; an HTTP reverse proxy alone cannot carry those protocols.

### Full server flag reference

```shell
bore server \
  --bind-domain bore.tld --control-port 443 \
  --cert-file /etc/bore/cert.pem --key-file /etc/bore/key.pem \
  --secret "$BORE_SECRET" --udp --admin-token "$(openssl rand -hex 24)" \
  --min-port 20000 --max-port 20100
```

```text
Runs the remote proxy server

Usage: bore server [OPTIONS]

Core:
      --min-port <PORT>          Minimum accepted TCP port number [env: BORE_MIN_PORT=] [default: 1024]
      --max-port <PORT>          Maximum accepted TCP port number [env: BORE_MAX_PORT=] [default: 65535]
  -s, --secret <SECRET>          Optional secret for client authentication [env: BORE_SECRET=]
      --max-conns <N>            Max concurrently proxied connections on this server [env: BORE_MAX_CONNS=] [default: 1024]
      --max-conns-per-tunnel <N> Cap the concurrent connections of each vhost and public tunnel; 0 = no cap [env: BORE_MAX_CONNS_PER_TUNNEL=] [default: 0]
      --max-conns-per-ip <N>     Cap the concurrent visitor connections of one source address (IPv6: one /64); 0 = no cap [env: BORE_MAX_CONNS_PER_IP=] [default: 0]
      --max-carriers <N>         Max parallel TCP carriers a public/provider/vhost tunnel may use (1 disables the pool). Does not cap bore proxy's own carriers. [env: BORE_MAX_CARRIERS=] [default: 16]

> **Per-tunnel cap.** The server's `--max-conns` is one budget shared by every tunnel. A
> public tunnel (`bore local <port>`) is additionally held to its own client's
> `--max-conns` (default 1024, never above the server's), so a flood on one public port
> cannot spend the whole budget; a connection refused for that reason is logged as
> `tunnel at its --max-conns, dropping` and counted in `conn_rejections`. An old client
> that does not declare the value gets no tunnel cap.
>
> **Server-side caps (`--max-conns-per-tunnel`, `--max-conns-per-ip`, both off by default).**
> `--max-conns-per-tunnel N` holds every vhost and every public tunnel (native and SSH) to `N`
> concurrent connections, whatever its client asked for: a vhost answers `503`, a public
> port drops the connection. `--max-conns-per-ip N` holds one source address (an IPv6
> source counts as its `/64`) to `N` concurrent visitor connections across all of them: a
> vhost answers `429`, a public port drops. Refusals are counted in `conn_rejections`.
> Secret and SSH-jump tunnels are not capped: their consumers are authenticated. Behind a
> NAT or a reverse proxy many visitors share one address, so size the per-address cap for
> that (browsers open several connections each).
>
> **What takes a `--max-conns` slot.** A vhost or fast-link connection takes one when its
> request has been read and routed, a session on `--ssh-port` when it has authenticated, a
> public-port connection when it is accepted. A peer that connects and says nothing takes
> none (see below). A vhost over the limit answers `503`.
>
> **`--max-conns` and the file-descriptor limit.** Each admitted connection
> costs one descriptor, so the bound can only refuse *gracefully* (one
> connection dropped, `conn_rejections` incremented, everything else still
> served) while `RLIMIT_NOFILE` covers it. Above the descriptor limit the
> kernel refuses first, with `EMFILE`, and `EMFILE` lands on `accept()` for
> **every** listener — so one tunnel's concurrency takes the admin API and
> every other tunnel down with it. At startup `bore server` therefore raises
> its own soft limit to `--max-conns + 512` when the hard limit allows
> (`raised the file-descriptor limit …` at `INFO`), and when the hard limit is
> itself too low it raises to the ceiling and **warns** with the remedy. If you
> see that warning, raise the limit for the process — Docker Compose
> `ulimits: { nofile: { soft: 65536, hard: 65536 } }`, systemd
> `LimitNOFILE=65536` — or lower `--max-conns`. Measured: a container with
> `--max-conns 1024` and a soft limit of 1024 stopped answering on its control
> port for ~30 s under ~976 held connections through one public tunnel, with
> `conn_rejections` still at 0.

> **Connections that have not identified themselves.** A connection to the control port,
> `--ssh-port` or a vhost port counts as pending until it authenticates (bore, SSH, a member
> of a web-transfer room) or its request is routed to a tunnel. Pages the server answers
> itself (admin, web-transfer assets, `404`) never leave that state, and must be read within
> 60 s. A bore client must open its control stream within 10 s (SSH peers have 30 s to
> authenticate). The number of pending connections is bounded — the descriptors left after
> `--max-conns` and 256 for the server itself, at least 256 and at most
> `max(--max-conns, 1024)` — and at the bound the **oldest** pending one is dropped to admit
> the new one (counted in `conn_rejections`), so a flood of silent sockets cannot lock
> clients out. Authenticated tunnels and routed requests are never dropped by it. No flag:
> it follows `--max-conns` and the descriptor limit.
      --control-port <PORT>      TCP port the control connection listens on [env: BORE_CONTROL_PORT=] [default: 7835]
      --bind-domain <DOMAIN>     Public domain advertised to clients (informational) [env: BORE_BIND_DOMAIN=]
      --cert-file <PATH>        TLS certificate chain (PEM); with --key-file, serves HTTPS [env: BORE_CERT_FILE=]
      --key-file <PATH>          TLS private key (PEM); with --cert-file, serves HTTPS [env: BORE_KEY_FILE=]
      --bind-addr <IP>           IP address to bind to, clients must reach this [default: 0.0.0.0]
      --bind-tunnels <IP>        IP address where tunnels listen, defaults to --bind-addr
      --control-hsts <VALUE|off> HSTS value on HTTPS control-port HTTP responses (admin page, vhost-miss 404); "off" disables [env: BORE_CONTROL_HSTS=] [default: "max-age=31536000; includeSubDomains"]
      --require-tls              Refuse plaintext HTTP and plaintext bore on the control port; needs --cert-file/--key-file [env: BORE_REQUIRE_TLS=]
      --admin-token <TOKEN>      Enable the admin status page at /admin/status (min 32 chars) [env: BORE_ADMIN_TOKEN=]
  -v, --verbose...               Increase log verbosity (-v debug, -vv trace; RUST_LOG overrides)
  -h, --help                     Print help

Direct UDP path (--features udp, on by default):
      --udp                                      Broker UDP direct (hole-punched) paths for secret tunnels + run a STUN responder on the control port [env: BORE_UDP=]
      --no-udp-adaptive-plan                     Kill switch: never compute server-side adaptive traversal plans (clients keep their default check rounds) [env: BORE_NO_UDP_ADAPTIVE_PLAN=]
      --udp-stream-receive-window <SIZE>         QUIC receive window per direct-UDP stream [env: BORE_UDP_STREAM_RECEIVE_WINDOW=] [default: 16MiB]
      --udp-connection-receive-window <SIZE>      Aggregate QUIC receive window per direct-UDP connection [env: BORE_UDP_CONNECTION_RECEIVE_WINDOW=] [default: 256MiB]
      --udp-send-window <SIZE>                    QUIC send window for the direct UDP path [env: BORE_UDP_SEND_WINDOW=] [default: 256MiB]
      --udp-socket-recv-buffer <SIZE>             UDP socket receive buffer requested for direct UDP [env: BORE_UDP_SOCKET_RECV_BUFFER=] [default: 16MiB]
      --udp-socket-send-buffer <SIZE>             UDP socket send buffer requested for direct UDP [env: BORE_UDP_SOCKET_SEND_BUFFER=] [default: 16MiB]
      --udp-max-streams <N>                        Max native QUIC bidi streams per direct UDP connection [env: BORE_UDP_MAX_STREAMS=] [default: 4096]
      --udp-memory-budget <SIZE>                  Worst-case direct-path receive memory for the WHOLE server; derives the windows and a server-wide admission limit. Conflicts with the three window flags [env: BORE_UDP_MEMORY_BUDGET=]
      --stun-alt-port <PORT>                      UDP port of the ALTERNATE STUN socket (RFC 5780 behaviour discovery). Lets clients measure NAT *filtering*, not just mapping. Unset/0 = ephemeral [env: BORE_STUN_ALT_PORT=]
        (SIZE accepts raw bytes or KB/MB/GB/KiB/MiB/GiB suffixes)

Vhost frontend (always available, no feature flag):
      --vhost-config <PATH>       Path to vhost.yml (optional; needed only for reservations/default headers) [env: BORE_VHOST_CONFIG=]
      --vhost-base-domain <DOMAIN> Base domain, e.g. bore.mydomain.com; enables vhost without a config file, overrides base_domain from the file [env: BORE_VHOST_BASE_DOMAIN=]
      --vhost-http-port <PORT>    Override http_port from vhost.yml (default 80) [env: BORE_VHOST_HTTP_PORT=]
      --vhost-https-port <PORT>   Override https_port from vhost.yml (default 443) [env: BORE_VHOST_HTTPS_PORT=]
      --vhost-quic-port <PORT>    Shared UDP port for vhost/public/SSH-jump direct QUIC (default: resolved vhost HTTPS port, on UDP) [env: BORE_VHOST_QUIC_PORT=]
      --vhost-mode <MODE>         Override mode from vhost.yml: http|https|both|redirect-https|auto [env: BORE_VHOST_MODE=]
      --vhost-cert-file <PATH>    TLS cert (PEM) for the vhost HTTPS frontend, overrides vhost.yml's cert_file [env: BORE_VHOST_CERT_FILE=]
      --vhost-key-file <PATH>     TLS key (PEM) for the vhost HTTPS frontend, overrides vhost.yml's key_file [env: BORE_VHOST_KEY_FILE=]

VPN broker (--features vpn):
      --vpn                       Enable VPN link brokering (client must be built with --features vpn) [env: BORE_VPN=]
      --vpn-pool <CIDR>           Overlay address pool for VPN links, e.g. 10.99.0.0/16 (required for pool-mode clients) [env: BORE_VPN_POOL=]
      --vpn-max-links <N>         Maximum concurrent VPN links [env: BORE_VPN_MAX_LINKS=] [default: 32]
      --vpn-hub-prefix <P>        Overlay subnet prefix /P allocated per hub from --vpn-pool [env: BORE_VPN_HUB_PREFIX=] [default: 24]

SSH ingress gateway (--features ssh-gateway; see "SSH ingress gateway" below):
      --ssh-gateway                          Enable the embedded SSH ingress gateway. Requires --ssh-authorized-keys-dir and/or --ssh-passwords-file [env: BORE_SSH_GATEWAY=]
      --ssh-jump-base-domain <DOMAIN>        Exact namespace for ProxyJump targets, e.g. ssh.bore.tld; requires --ssh-gateway [env: BORE_SSH_JUMP_BASE_DOMAIN=]
      --ssh-port <PORT>                      Bind a dedicated extra TCP listener for SSH (default: demuxed on the control port, no extra port to open) [env: BORE_SSH_PORT=]
      --ssh-host-key-file <PATH>             ed25519 host key (OpenSSH PEM); generated on first use if absent [env: BORE_SSH_HOST_KEY_FILE=] [default: bore_ssh_host_key.pem]
      --ssh-authorized-keys-dir <DIR>         Directory of authorized_keys-format files granting public-key auth (hot-reloaded every attempt) [env: BORE_SSH_AUTHORIZED_KEYS_DIR=]
      --ssh-passwords-file <PATH>             Argon2id password file granting password auth (generate lines with `bore hash-password`) [env: BORE_SSH_PASSWORDS_FILE=]
      --ssh-banner <TEXT>                     Banner text shown before authentication [env: BORE_SSH_BANNER=]
      --ssh-advertise-address <HOST>          Externally-reachable hostname, printed in informational banners (e.g. the secret-provider consumer command); placeholder if unset [env: BORE_SSH_ADVERTISE_ADDRESS=]
      --ssh-advertise-port <PORT>             Externally-reachable port, printed in the same banners; placeholder if unset [env: BORE_SSH_ADVERTISE_PORT=]
      --ssh-window-size <BYTES>               Per-channel SSH flow-control window; raise on high-latency links (costs memory per connection) [env: BORE_SSH_WINDOW_SIZE=] [default: 16777216 (16 MiB)]

Browser-to-browser transfer (always available; see "Browser-to-browser transfer" below):
      --web-transfer-base-url <URL>               Same-origin root enabling the `bore transfer web` browser surface (e.g. https://files.example.com; loopback http for development). Alone it enables the service; every other --web-transfer-* flag without it is rejected rather than silently ignored [env: BORE_WEB_TRANSFER_BASE_URL=]
      --web-transfer-stun <stun:HOST[:PORT]>      Custom STUN server for browser ICE. Repeatable / comma-separated; replaces the defaults. Conflicts with --web-transfer-no-stun. Never TURN [env: BORE_WEB_TRANSFER_STUN=]
      --web-transfer-no-stun                      Offer host candidates only (no STUN). Conflicts with --web-transfer-stun [env: BORE_WEB_TRANSFER_NO_STUN=]
      --web-transfer-max-rooms <N>                Maximum live web-transfer rooms on this server [env: BORE_WEB_TRANSFER_MAX_ROOMS=] [default: 1024]
      --web-transfer-max-peers <N>                Maximum web-transfer peers summed over all rooms [env: BORE_WEB_TRANSFER_MAX_PEERS=] [default: 4096]
      --web-transfer-max-peers-per-room <N>       Maximum web-transfer peers in one room [env: BORE_WEB_TRANSFER_MAX_PEERS_PER_ROOM=] [default: 32]
      --web-transfer-max-offers-per-peer <N>      Maximum offers published by one web-transfer peer [env: BORE_WEB_TRANSFER_MAX_OFFERS_PER_PEER=] [default: 64]
      --web-transfer-max-entries-per-offer <N>    Maximum manifest entries in one web-transfer offer [env: BORE_WEB_TRANSFER_MAX_ENTRIES_PER_OFFER=] [default: 10000]
      --web-transfer-max-offer-bytes <N>          Maximum logical bytes in one web-transfer offer [env: BORE_WEB_TRANSFER_MAX_OFFER_BYTES=] [default: 1099511627776 (1 TiB)]
      --web-transfer-max-metadata-per-room <N>    Maximum control/catalog metadata held for one web-transfer room [env: BORE_WEB_TRANSFER_MAX_METADATA_PER_ROOM=] [default: 16777216 (16 MiB)]
      --web-transfer-max-metadata-total <N>       Maximum control/catalog metadata held server-wide [env: BORE_WEB_TRANSFER_MAX_METADATA_TOTAL=] [default: 268435456 (256 MiB)]
      --web-transfer-max-transfers-per-peer <N>   Maximum concurrent web-transfers one peer takes part in [env: BORE_WEB_TRANSFER_MAX_TRANSFERS_PER_PEER=] [default: 8]
      --web-transfer-max-relays <N>               Maximum live opaque web-transfer relay pairs server-wide [env: BORE_WEB_TRANSFER_MAX_RELAYS=] [default: 256]
      --web-transfer-relay-rate <N>               Web-transfer relay throttle per room (bytes/s); 0 disables it [env: BORE_WEB_TRANSFER_RELAY_RATE=] [default: 104857600 (100 MiB/s)]
      --web-transfer-owner-grace <SECS>           Grace after abnormal web-transfer owner loss before the room dies; accepted range 5-600 [env: BORE_WEB_TRANSFER_OWNER_GRACE=] [default: 60]
      --web-transfer-direct-carriers <N>          Parallel WebRTC connections one direct web-transfer uses (1..=8) [env: BORE_WEB_TRANSFER_DIRECT_CARRIERS=] [default: 8]

Access logging (always available):
      --webserver-log <DIR>                   Write access logs in nginx-combined format to <DIR> (off by default) [env: BORE_WEBSERVER_LOG=]
      --webserver-log-max-files <N>            Max rotated log files retained per target [env: BORE_WEBSERVER_LOG_MAX_FILES=] [default: 4]
      --webserver-log-max-file-size <MB>       Max MiB per log file before rotation [env: BORE_WEBSERVER_LOG_MAX_FILE_SIZE=] [default: 100]

Firewall (always available; see "Firewall and WAF" below):
      --firewall-dir <DIR>       Directory with the rules: one YAML file for each vhost, port, dashboard, ... to protect. Not set: nothing is restricted [env: BORE_FIREWALL_DIR=]
      --firewall-log <DIR>       Directory for what the firewall remembers across a restart: firewall.log (what was refused, one JSON object a line), who came, who is banned and a year of daily totals. Requires --firewall-dir [env: BORE_FIREWALL_LOG=]
      --firewall-data <DIR>      Country database and address lists to use when --firewall-dir has none; the Docker image sets it to its own [env: BORE_FIREWALL_DATA=]
```

### Serving over HTTPS/HTTP

Pass a certificate and key to serve the control connection over TLS; clients connect with
`https://`:

```shell
# HTTPS (clients: --to https://bore.tld)
bore server --bind-domain bore.tld --cert-file /var/bore/cert.pem --key-file /var/bore/key.pem

# Plain HTTP addressing, no TLS (clients: --to http://bore.tld)
bore server --bind-domain bore.tld
```

A self-signed certificate requires `--insecure` on the client. `--cert-file` and `--key-file`
must be given **together**; the same certificate is reused for the optional TLS termination
on tunnel ports (`--https`) and for the vhost HTTPS frontend unless
`--vhost-cert-file`/`--vhost-key-file` override it.

**Renewal needs no restart.** The files are checked every 2 seconds: once both are replaced,
new connections get the new certificate on the control port, on `--https` tunnel ports and on
the SSH gateway's own TLS. Open connections are not touched. A pair that does not load
(half-written files, a new certificate next to the old key) is logged once and retried, and
the old certificate stays in use.

### Basic auth on tunnels

Any tunnel — public or secret — can be protected with HTTP Basic auth via `--basic-auth
"user:pass"` on `bore local`. HTTP requests without valid credentials get a `401`. Anything
shaped like an HTTP request line (`token SP ...`) is
treated as HTTP and gated, also in the forms only a lenient backend accepts (blanks or empty
lines before the method, a tab, a control character or a lone CR as separator, characters
that a method may not contain): **any** method (WebDAV `PROPFIND`/`MKCOL`/..., lowercase or
custom tokens) and the HTTP/2 prior-knowledge preface (`PRI * HTTP/2.0`) included — there is no
method allow-list. The gate is fail-closed: a connection that sends nothing (or only an
unclassifiable fragment) within ~3 s is closed, never forwarded, so it cannot idle past the
window and then speak HTTP to the service unauthenticated. Only bytes that positively are not
HTTP (TLS records, binary frames, a text line without `HTTP/` in it such as an `SSH-` banner,
`PING` or a line of JSON) are forwarded unprotected (Basic auth is HTTP-only), and only on
`bore local` tunnels: `bore vhost` carries HTTP by definition, so there **nothing** passes
without credentials. Consequences: a protocol where the *server*
speaks first, or a text protocol that never ends its first line, does not work behind
`--basic-auth`, and an **HTTPS backend** reached over a
plain (non-`--https`) tunnel is not protected, because its encrypted records are not HTTP the
gate can read — terminate TLS on the tunnel (`--https`) or at the backend's own auth. For a **public** tunnel the
server enforces it; for a **secret** tunnel the provider enforces it (covering both the relay
and the direct UDP path), so the credentials never leave the provider. Use it over TLS so the
credentials are not sent in the clear.

```shell
bore local 8080 --to https://bore.tld -p 9000 --https --basic-auth "admin:s3cr3t"
```

### Admin status page

Start the server with `--admin-token <TOKEN>` (at least 32 characters) to enable a read-only
status dashboard at **`/admin/status`** on the control port. It is served over the same
scheme as the control connection — `http://host:7835/admin/status`,
`https://bore.tld/admin/status`, etc. Without `--admin-token` the page is disabled and the
control port speaks only the bore protocol.

```shell
bore server --secret mysecret --admin-token "$(openssl rand -hex 24)"
# open http://your-server:7835/admin/status and paste the token
```

The page lists connected public tunnels, SSH jump hosts, VPN links, vhost providers and,
for secret tunnels, both the provider and all attached `bore proxy` consumers
(SSH-gateway originated tunnels included) — with their client address, options, `--notes`, live
connection count, and uptime. It is read-only, reflects what is connected right now, and reads
the data again by itself (every 30 seconds, the firewall every 5; the time of the last reading
is at the top right). The frontend is embedded in the binary; no external assets are fetched.

| Section | What it answers |
|---|---|
| **Overview** | which services are on, on which ports, and how many tunnels of each kind there are |
| **Public** | the ports in use, where each leads, its options, the path in use |
| **Secret** | one card for each id: who provides it, who uses it, and how |
| **Jump Hosts** | the machines reachable with `ssh -J` |
| **Vhost** | the sites, their options, the headers bore adds and when it adds them |
| **VPN** | one card for each link: the two sides, or a hub and the list of its clients, with every option they were started with |
| **Firewall** | rules, events, visitors, a year of history: see [Firewall and WAF](#firewall-and-waf) |
| **Certificates** | names, expiry, and what each certificate is used for |
| **Configuration** | every setting in force, by topic, with the option that sets it and what it is for |
| **Metrics** | traffic, connections, refusals and use of the direct path, each number marked *now* or *since start*, and two charts of the last 24 hours |

Click a row (or a side of a VPN) for its detail: client, options, path and traffic, by topic.
An operator's guide to every section, in Italian, is
[`docs/frontend/CONSOLE.md`](docs/frontend/CONSOLE.md).

**What the numbers mean.** A few that are easy to misread:

- **TX / RX** are seen by the server: TX is sent to visitors, RX received from them. For public
  tunnels, vhosts and jump hosts they cover both paths. For **secret tunnels and VPNs** the direct
  path goes from one side to the other without crossing the server, so what travels there is not
  known and not counted: `0 B` on a `direct` row is right.
- **A secret tunnel is one id**, however many consumers use it. That is what `secret_tunnels`
  counts, in `/admin/api/v1/summary` and `/metrics` (before 2.2.0 it counted both ends). The row of
  the provider adds up what all its consumers used.
- **Active connections** (`active_connections`) are those of visitors in all tunnels *and vhosts*.
  **Places taken** (`conn_slots_used` of `conn_slots_total`) are those of `--max-conns`: it may be a
  higher number, because each SSH and VPN client takes one too.
- **Path** `relay` in orange means that UDP was asked for and is not in use now: data goes over
  TCP, nothing is lost. In grey, that nobody asked for UDP. When it is this server that has no
  place left (`--udp-memory-budget`: one place for each UDP connection, so `--carriers 4` takes
  four), the label and the detail say it, and the API has it as `path_reason`.
- **Direct fallbacks** (`direct_fallbacks`) count connections that wanted UDP and were served over
  TCP, in public tunnels, vhosts and jump hosts; **Conn rejections** (`conn_rejections`) those turned
  away by a limit, in every kind of tunnel.

**The last 24 hours.** `GET /admin/api/v1/metrics` has them as `last_day`: one entry for each quarter
of an hour (`at`, `tx_bytes`, `rx_bytes`, `most_connections`), at most 96; a missing quarter is one in
which the server was not running. They are kept in memory, and with `--firewall-log DIR` also in
`DIR/last-day.json`, written every minute and when the server stops, so that a restart does not empty
the charts. No address is in that file.

**VPN options.** From 2.2.0 `bore vpn` clients also tell the server the options that concern only
them (`--auto-reconnect`, `--tun-queues`, `--no-route-manage`, `--stun-server`, `--upnp`,
`--try-port-prediction`, `--nat-udp-release-timeout`), to be shown in the detail and in `options` of
`/admin/api/v1/vpn`. The server uses them for nothing else. An older client works as before; its
`options` are `null` and the page says that it does not tell.

SSH jump hosts have a dedicated **Jump Hosts** panel and token-guarded
`/admin/api/v1/ssh-jump` endpoint. It reports operational metadata and counters only;
classic usernames, credential material, the bore secret and private keys are never exposed.

Every row also carries a **Client Version** column — Public, Secret (provider and each
consumer), Jump Hosts, Vhost, both sides of a VPN link and every spoke of a VPN hub — so a
fleet that is still on an old build is visible at a glance, without shell access to the
clients:

| What the column shows | When |
|---|---|
| `1.4.2` with `dev · 17b9091c` beneath | a bore client: the version, then the branch and commit it was built from (what `bore --version` prints on that machine) |
| the same, plus an **older** / **newer** tag | the client's version differs from this server's (SemVer precedence, so `1.5.0-rc.1` is older than `1.5.0`) |
| the same, plus an **other build** tag | same version as the server, different branch or commit |
| `OpenSSH_9.6p1` with `SSH-2.0 · Ubuntu-3ubuntu13.5` beneath | a tunnel opened through `--ssh-gateway`: the SSH client's identification string. It is never tagged older/newer — it is not a bore version |
| `—` *not reported* | a bore client older than this feature (≤ 1.4.2); it still works, it just does not say what it is |

Hover the cell for the full string as reported; the row's detail modal shows it uncut. The
API exposes the same two fields on every row of `/admin/api/v1/{tunnels,secret,vhost,ssh-jump,vpn}`
(and on `hub_peers[]`): `client_version` (string or `null`) and `client_version_status`
(`same` | `different-build` | `older` | `newer` | `ssh` | `unknown`), the verdict computed by
the server against its own build. Nothing to configure, no new flag: a client reports its
version on registration, and the two directions of a mixed-version pair keep working (an old
server ignores the field, an old client is shown as *not reported*).

The value is **declared by the client and is informational only** — it is not authenticated
and gates nothing. The server keeps printable ASCII only, at most 64 characters.

The Configuration panel — and `GET /admin/api/v1/config` — reports `server_version`, the
running binary's own build string (`<semver> - <branch> - <sha8>`, exactly what
`bore --version` prints). Use it to confirm a redeploy actually landed, and to name the
build in a bug report or a benchmark result, without shell access to the host.

A server started with `--web-transfer-base-url` also gets a **Web Transfer** section in the
Metrics panel, and the same numbers on `GET /admin/api/v1/metrics`: live rooms, peers,
offers, catalogue metadata bytes, active transfers, active relay pairs, free relay slots
(`web_transfer_relay_slots_available` — `0` free is the interesting value, so the panel
prints it and never hides it behind a "no data" dash) and the counters that only grow —
relayed ciphertext bytes, transfers committed to the direct path, transfers committed to
the relay, completed, cancelled and rejected. The configured ceilings sit beside them on
`GET /admin/api/v1/config` (`web_transfer_enabled`, the base origin, the thirteen limits
and the number of STUN servers offered — never their addresses' contents beyond a count).

Every one of those numbers is an **aggregate**. The admin surface answers "what did I
configure?" and "what is happening right now?", and it cannot answer "who is transferring
what": no room id, no room key, no member token, no peer name, no file name and no SDP is
exposed there, logged, or held anywhere the API can reach — the server does not have the
key, and the payload is ciphertext it never stores.

Annotate any tunnel with `--notes "..."` (on `bore local`/`bore proxy`/`bore vhost`, or
`notes=` via the SSH gateway) to label it on this page.

## Firewall and WAF

Decide **who may reach what**, with files on the server: a vhost, a public port, the dashboard,
a secret tunnel, a VPN, a jump host, the server itself. Block by address, network, country and
path, with exceptions; limit requests, ban who insists; stop common attacks on vhosts with the
three rule groups that AWS WAF turns on by default. Clients, native or SSH, need no change and no
update.

> **The complete manual is in Italian: [docs/firewall/MANUALE.md](docs/firewall/MANUALE.md)**
> — every key, every case, all 46 WAF rules, recipes ready for production. Its examples are run
> by the test suite. What follows is the short version.

**Everything is optional.** Without `--firewall-dir` nothing changes. With it, whatever has no
file has no restriction.

```text
firewall/
├── lists.yml              names for groups of addresses
├── control.yml            who may use the server: bore and SSH clients
├── admin.yml              the dashboard and its API
├── fastlink.yml           fast links
├── webtransfer.yml        browser-to-browser transfer
├── vhosts/<label>.yml     one vhost             vhosts/_default.yml: all the others
├── ports/<port>.yml       one public port       ports/_default.yml
├── secret/<id>.yml        who uses a secret tunnel
├── vpn/<id>.yml           who connects to a VPN
├── jump/<alias>.yml       who uses an SSH jump host
├── country.mmdb           countries             (the Docker image has its own)
└── reputation/*.txt       addresses of attackers, for the WAF (idem)
```

```yaml
# firewall/vhosts/shop.yml: protects shop.<base domain>
mode: monitor                  # refuse nobody, show who would be: remove it when it is right
allow: [country:IT, list:office, private]
deny: [203.0.113.66]           # wins over allow, on every path
paths:                         # the longest one applies
  - path: /admin
    allow: [list:office]       # replaces the general one
    status: 404
  - path: /login
    rate-limit: { requests: 10, per: 1m }
waf:                           # vhosts only
  ip-reputation: block         # block, count (only tell) or disabled
  known-bad-inputs: block
  core:
    action: block
    rules: { SizeRestrictions_BODY: count }   # or every upload over 8 KB is refused
ban: { after: 20, within: 10m, for: 1h }
```

```shell
bore server ... --firewall-dir /etc/bore/firewall --firewall-log /var/log/bore-firewall
```

| | |
|---|---|
| An edit | is in force within two seconds, no restart; open connections that are no longer allowed are closed |
| A mistake in a file | keeps the rules it had before; a file that was never right closes its service only (unless it says `mode: monitor`). Errors have a line number, in the log, in the dashboard and in `bore firewall check` |
| Who is refused | gets `403` (or `404`, or `429` past a limit) where there is HTTP; elsewhere the connection is closed |
| `_default.yml` | is **replaced** by the file of a single vhost or port, never added to it |
| A port with `paths` | takes HTTP only, and every request is judged. A port with its own file is never handed out at random |
| Behind a proxy or a CDN | list it in [`trusted_proxies`](#server-configuration-vhostyml): the visitor is then the one in `X-Forwarded-For` |
| A restart | forgets nothing with `--firewall-log DIR`: events and visitors (7 days), daily totals (a year) and bans are kept there, in `firewall.log`, `traffic.json` and `history.json`. The first two hold the IP addresses of visitors. Rate limits start again; a ban ends when its file, or `lists.yml`, is edited |
| Refining the rules | takes weeks of real use: [`scripts/firewall/monitor.py`](scripts/firewall/monitor.py) keeps events, visitors, bans and every version of the rules for 60 days, in a container next to bore that only reads its files (no network, no token), and `report` says which rules can go to `block` and who was stopped by mistake ([manual, §10.4](docs/firewall/MANUALE.md)) |
| The dashboard | has a **Firewall** section: rules, events in pages with country and rule, a summary with charts, bans and a "Who gets in?" test. **Vhosts** tells each site in depth: who comes, what the rules met, what `mode: enforce` would have refused, every WAF rule with its action, the file. **History** has a year of days, without addresses. Requests are shown decoded, with a guess at what they were after. Read-only. `GET /admin/api/v1/firewall`, `/events`, `/summary`, `/history`, `/vhosts`, `/detail`, `/check` give the same as JSON |

**Before publishing, ask.** The command uses the same function as the server:

```shell
bore firewall check ./firewall                                                  # are the files right?
bore firewall check ./firewall --vhost shop --ip 203.0.113.9 --path /admin      # would this visitor get in?
bore firewall check ./firewall --vhost shop --ip 203.0.113.9 --path '/?q=<script>' -H 'User-Agent: curl'
bore firewall rules                                                             # the WAF, rule by rule
```

**Countries and address lists.** The Docker image carries those of the day it was built, in
`/usr/share/bore` (`BORE_FIREWALL_DATA`), and every release has them in
`bore-firewall-data.tar.gz`. To keep them fresh, a server that is running takes the new files by
itself:

```shell
bore firewall update /etc/bore/firewall               # once; or from cron
bore firewall update /etc/bore/firewall --every 1d    # for ever: see the sidecar in docker/docker-compose.server.yml
```

Sources: [IP Geolocation by DB-IP](https://db-ip.com) (CC BY 4.0), [IPsum](https://github.com/stamparm/ipsum),
[Maltrail](https://github.com/stamparm/maltrail) and [Spamhaus DROP](https://www.spamhaus.org/drop/),
which may not be redistributed and is only downloaded by your server. A file that you put there
yourself is never overwritten. The attack patterns are from the
[OWASP Core Rule Set](https://coreruleset.org) (Apache 2.0) and are part of bore: see
[licenses/](licenses/README.md).

**What it costs.** Nothing without `--firewall-dir`; transfers run at the same speed with it. For
each request, on one PC: less than 1 µs for addresses, countries and paths, 3 µs with the whole WAF.
A server at the limit of its CPU serves 7% fewer small requests with the whole WAF.

## SSH jump hosts

> **Step-by-step operator guide (Italian):** [`docs/ssh-gateway/README-JUMP-HOST.md`](docs/ssh-gateway/README-JUMP-HOST.md)
> — server setup, binary startup, Docker wrapper startup and operator access, end to end.

`sshjhost` publishes an SSH daemon under an exact, separate hostname namespace. The
operator uses an unmodified OpenSSH client; the inner SSH session remains end-to-end between
the operator and the target `sshd`:

```text
operator OpenSSH -> bore SSH gateway:443 -> QUIC direct or warm TCP -> target sshd
```

For example, an alias `vm-test-01` under `ssh.bore.tld` is reached with:

```shell
ssh -J fabio@bore.tld:443 ubuntu@vm-test-01.ssh.bore.tld
```

No DNS record is required for every alias: only `bore.tld` must resolve. OpenSSH sends the
target hostname in its `direct-tcpip` request to the gateway. The target port is exact: for
an SSH daemon on 2222 use `ssh -p 2222 -J fabio@bore.tld:443 ...`.

### Server and Docker Compose on port 443

The server requires the existing SSH gateway plus one new namespace setting:

```shell
# UDP is a default feature; ssh-gateway is opt-in for source builds.
cargo build --release --features ssh-gateway
# Repository/release acceptance build:
cargo build --release --all-features
```

```shell
bore server \
  --control-port 7835 \
  --udp \
  --vhost-quic-port 443 \
  --ssh-gateway \
  --ssh-advertise-address bore.tld \
  --ssh-advertise-port 443 \
  --ssh-jump-base-domain ssh.bore.tld \
  --ssh-host-key-file /etc/bore/ssh/host_key.pem \
  --ssh-authorized-keys-dir /etc/bore/ssh/authorized_keys.d \
  --ssh-passwords-file /etc/bore/ssh/passwords
```

For the repository's bridge-network Compose, keep all existing mappings and add only the
environment variable shown below:

```yaml
ports:
  - "443:7835"       # existing TCP control/TLS/SSH demux
  - "7835:7835/udp"  # existing STUN socket
  - "443:443/udp"    # existing shared direct-QUIC socket
environment:
  - BORE_CONTROL_PORT=7835
  - BORE_UDP=true
  - BORE_VHOST_QUIC_PORT=443
  - BORE_SSH_GATEWAY=true
  - BORE_SSH_ADVERTISE_ADDRESS=bore.tld
  - BORE_SSH_ADVERTISE_PORT=443
  - BORE_SSH_JUMP_BASE_DOMAIN=ssh.bore.tld  # new
```

Do not add port 8443. TCP 443 and UDP 443 are distinct sockets; in this Compose they also
map to different container ports. Native `sshjhost --udp`, public `local --udp` and
`vhost --udp` authenticate into separate `jump:<alias>`, `port:<N>` and bare-vhost pools
through this single shared UDP endpoint. STUN stays on container UDP 7835.
For a bare binary with `--control-port 443`, do not also set
`--vhost-quic-port 443`: STUN already owns UDP 443. Use distinct internal UDP ports; the
no-8443 rule above is specific to this bridge-network Compose topology.

**Host networking (`network_mode: host`).** This is the faster deployment: no `docker-proxy`
and no bridge NAT between the NIC and bore (measured on a 1 Gbit/s VM pair: QUIC direct
2.2–2.4× the bridge figure, relay CPU per GiB down by a third; details and the full
replication procedure in [`OPTIMIZATION_NOVEMBER_2026.md`](OPTIMIZATION_NOVEMBER_2026.md)
§5). With no port mapping, the `443:7835` line has to be replaced by a kernel redirect —
bore itself still binds TCP 7835 and UDP 443, exactly as above:

```ini
# /etc/systemd/system/bore-443-redirect.service
[Unit]
Description=bore: redirect tcp/443 to the bore control port 7835
After=network-online.target
Wants=network-online.target

[Service]
Type=oneshot
RemainAfterExit=yes
ExecStart=/usr/sbin/iptables -w -t nat -A PREROUTING -p tcp -m addrtype --dst-type LOCAL --dport 443 -j REDIRECT --to-ports 7835
ExecStart=/usr/sbin/iptables -w -t nat -A OUTPUT -p tcp -m addrtype --dst-type LOCAL --dport 443 -j REDIRECT --to-ports 7835
ExecStop=/usr/sbin/iptables -w -t nat -D PREROUTING -p tcp -m addrtype --dst-type LOCAL --dport 443 -j REDIRECT --to-ports 7835
ExecStop=/usr/sbin/iptables -w -t nat -D OUTPUT -p tcp -m addrtype --dst-type LOCAL --dport 443 -j REDIRECT --to-ports 7835

[Install]
WantedBy=multi-user.target
```

```shell
sudo systemctl daemon-reload && sudo systemctl enable --now bore-443-redirect.service
```

`--dst-type LOCAL` limits the rule to packets addressed to this host, so traffic that other
containers send to a remote `:443` is never captured. In the Compose file drop `ports:` and
`sysctls:` (Docker rejects `net.*` sysctls in host mode — set them on the host, see
[Host tuning for bandwidth](#host-tuning-for-bandwidth)) and add `network_mode: host`.
Every other listener keeps the port it had inside the container, now bound on the host:
check for conflicts with `ss -ltnup` before switching.

Server option:

| Flag | Env | Description |
|---|---|---|
| `--ssh-jump-base-domain <DOMAIN>` | `BORE_SSH_JUMP_BASE_DOMAIN` | Enables exact `<alias>.<domain>` dispatch. Requires `--ssh-gateway` and a server built with `ssh-gateway`. |

### Native `bore sshjhost` provider

On the VM that owns the SSH daemon:

```shell
bore sshjhost localhost:22 \
  --subdomain vm-test-01 \
  --to https://bore.tld \
  --secret "$BORE_SECRET" \
  --notes "vm test AWS su zona eu-south-1" \
  --carriers 4 \
  --udp \
  --auto-reconnect
```

For a nonstandard target, the local and virtual ports are the same in v1:

```shell
bore sshjhost localhost:2222 --subdomain legacy-01 \
  --to https://bore.tld --secret "$BORE_SECRET" --auto-reconnect
ssh -p 2222 -J fabio@bore.tld:443 admin@legacy-01.ssh.bore.tld
```

The native provider authenticates to the bore control plane with the existing
`BORE_SECRET`; it does not use a gateway username. With `--udp`, the provider dials the
shared server QUIC endpoint: no STUN or hole-punch is needed. TCP carriers stay warm.
Each SSH connection uses one QUIC bidi stream; on missing/failed QUIC the same connection
immediately falls back to TCP. `--carriers N` requests N TCP carriers and N independent
QUIC connections (both server-capped); carrier loss renews only the QUIC shortfall.

Complete client reference:

| Argument/flag | Env | Meaning |
|---|---|---|
| `<TARGET>` | — | Required `HOST:PORT` or `[IPv6]:PORT`; the port is also the virtual target port. |
| `--subdomain <LABEL>` | `BORE_SSH_JUMP_SUBDOMAIN` | Required lowercase single DNS label. |
| `--to <ADDR>` | `BORE_SERVER` | Bore control endpoint; use `https://bore.tld` for external TCP 443. |
| `--secret <SECRET>` | `BORE_SECRET` | Existing bore HMAC secret. |
| `--insecure` | `BORE_INSECURE` | Accept a self-signed control TLS certificate. |
| `--notes <TEXT>` | `BORE_NOTES` | Bounded operational note. |
| `--carriers <N>` | `BORE_CARRIERS` | Requested warm TCP carriers and, with `--udp`, independent QUIC connections (default 1; both capped). |
| `--auto-reconnect` | `BORE_AUTO_RECONNECT` | Re-register with exponential backoff after a disconnect. |
| `--udp` | `BORE_PREFER_UDP` | Prefer server-direct QUIC; requires `bore server --udp`, uses `--vhost-quic-port`, always keeps TCP fallback warm. |

### Pure OpenSSH provider

A VM without the bore binary can publish the same kind of target through a reverse SSH
forward. The `jump/` prefix is mandatory:

```shell
ssh -T -p 443 -i ~/.ssh/id_ed25519_bore_provider \
  -o IdentitiesOnly=yes -o ExitOnForwardFailure=yes \
  -o ServerAliveInterval=2 -o ServerAliveCountMax=7 \
  -R 'jump/vm-test-01:22:localhost:22' \
  vm-provider@bore.tld -- 'notes="AWS eu-south-1"'
```

Password operation is interactive and keeps the password out of arguments and logs:

```shell
ssh -T -p 443 \
  -o PubkeyAuthentication=no -o PreferredAuthentications=password \
  -o ExitOnForwardFailure=yes \
  -R 'jump/vm-test-01:22:localhost:22' \
  vm-provider@bore.tld -- 'notes="interactive provider"'
```

This provider path is TCP-only and uses the gateway's classic public-key/password auth.
`udp=` and `carriers=` are reported as inapplicable. A reconnect using the same exact
username may replace its previous registration; another username, a native provider, or a
second native provider cannot take the alias. The old syntax remains unchanged:
`ssh -R 22:localhost:22 bore.tld` requests the existing public port 22 and does not register
a jump host.

### Limits, lifecycle and audit

Every jump alias has its own `--max-conns` semaphore. Native providers also use the
server-capped `--carriers` pool; opening a provider channel is bounded to 15 seconds and
retries another live carrier when one dies between selection and open. Permits, activity
counters and the single logical admin row are RAII-owned, so cancellation, timeout and
provider failure cannot leak capacity or duplicate dashboard rows.

For UDP-requesting native providers the gateway picks one QUIC connection round-robin per
SSH channel, writes `STREAM_READY`, then performs the same single-task half-close-safe
splice. A failed pick/open/readiness marker increments the fallback counter and opens the
same channel on warm TCP. Admin exposes live direct carriers, direct opens/fallbacks and
separate relay/direct byte totals. Pure-OpenSSH providers never advertise QUIC.

Native aliases are first-wins. Pure-OpenSSH reconnects may replace only a registration
owned by the same exact classic username; cross-user and cross-transport collisions are
rejected. Native providers heartbeat every 2 seconds and the server reaps a provider whose
connection has been silent for 15 seconds, checked on the 500 ms control tick; a pure
OpenSSH provider is probed with an SSH keepalive every second and reaped after the same
15 seconds (see [Connection liveness and outage recovery](#connection-liveness-and-outage-recovery)).

The server emits structured `allow`, `deny`, `open` and `close` events with the outer peer,
operator principal, alias, requested port, provider type/owner class and selected path.
Credentials are never logged; client-visible denials remain generic, detailed reasons stay
server-side, and repeated username-mismatch diagnostics are sampled to bounded logarithmic
volume.

### Classic authentication and key placement

Classic username binding applies only to the new jump publish/connect operations. Existing
SSH-gateway public, vhost and secret forwarding keeps its prior username-ignored behavior.
There is no jump ACL file: any correctly authenticated jump account may reach any registered
alias. A key's `permit=` does not limit jump operations either: with `--ssh-jump-base-domain`
set, give keys only to people who may reach every jump host.

For public keys, put the public key in a file whose basename is the exact, case-sensitive
gateway username (`fabio` or `fabio.pub`):

```text
/etc/bore/ssh/authorized_keys.d/fabio
```

The matching private key stays on the operator/provider host. For passwords, store only an
Argon2id line with the exact username label:

```shell
printf '%s' 'outer-password' | bore hash-password
# add: fabio:$argon2id$... to /etc/bore/ssh/passwords
```

Credential layers are independent:

| Material | Location | Purpose |
|---|---|---|
| Gateway host private key | Persistent bore server volume | Identifies `bore.tld` to OpenSSH. |
| Gateway account public key/hash | Bore server key directory/password file | Authenticates `fabio` or `vm-provider` to the outer gateway. |
| Gateway account private key/password | Operator or pure-provider VM | Opens the outer SSH connection; never copied to the bore server as plaintext. |
| Target host key and `authorized_keys` | Target VM's normal `sshd` paths | Normal inner SSH server identity and account authorization. |
| Target private key/password | Operator | Authenticates directly to target `sshd`; no agent forwarding is required. |

Recommended operator configuration, which also makes `ssh -J bore.tld ...` select port 443:

```sshconfig
Host bore.tld
    Port 443
    User fabio
    IdentityFile ~/.ssh/id_ed25519_bore_gateway
    IdentitiesOnly yes
    StrictHostKeyChecking yes
    ForwardAgent no

Host *.ssh.bore.tld
    IdentityFile ~/.ssh/id_ed25519_target
    IdentitiesOnly yes
    ForwardAgent no
```

Only `bore.tld` needs DNS. Alias names are carried inside the gateway's
`direct-tcpip` request, so wildcard DNS for `*.ssh.bore.tld` is optional and is
not consulted by this ProxyJump flow. Pin the gateway as `[bore.tld]:443`; each
target is pinned independently under its alias (and `[alias]:port` for a
nonstandard port). Reinstalling or rotating a target host key therefore changes
only that target entry. Verify the new fingerprint out of band before removing
the exact stale entry with `ssh-keygen -R <alias>` or
`ssh-keygen -R '[<alias>]:<port>'`. Never delete the whole `known_hosts` file.

Agent forwarding is unnecessary and discouraged: the local OpenSSH process
authenticates separately to the gateway and target. `ForwardAgent no` prevents
the target or an intermediate process from using the operator's agent.

### Native provider as a systemd service

Keep ordinary settings in an environment file and the shared secret in a
root-readable systemd credential. The secret never appears in `ExecStart` or
the process command line:

```ini
# /etc/bore/sshjhost.env (0640 root:bore)
BORE_SERVER=https://bore.tld
BORE_SSH_JUMP_SUBDOMAIN=vm-test-01
BORE_NOTES="vm-test-01 production"
BORE_CARRIERS=4
BORE_PREFER_UDP=true
BORE_AUTO_RECONNECT=true
```

```sh
#!/bin/sh
# /usr/local/libexec/bore-sshjhost (0755 root:root)
set -eu
export BORE_SECRET="$(cat "${CREDENTIALS_DIRECTORY}/bore-secret")"
exec /usr/local/bin/bore sshjhost 127.0.0.1:22
```

```ini
# /etc/systemd/system/bore-sshjhost.service
[Unit]
Description=Bore SSH jump-host provider
After=network-online.target
Wants=network-online.target

[Service]
User=bore
EnvironmentFile=/etc/bore/sshjhost.env
LoadCredential=bore-secret:/etc/bore/credentials/sshjhost.secret
ExecStart=/usr/local/libexec/bore-sshjhost
Restart=always
RestartSec=5s
NoNewPrivileges=yes
PrivateTmp=yes

[Install]
WantedBy=multi-user.target
```

Install `/etc/bore/credentials/sshjhost.secret` as `0600 root:root`, then use
`systemctl enable --now bore-sshjhost`. Do not put `--secret` in the unit or a
shell command. On older systemd without `LoadCredential=`, use a `0600`
`EnvironmentFile` containing `BORE_SECRET` and restrict access to the service
account.

### Trust boundary

The native provider uses the server-wide bore shared secret: any holder can
claim any currently free native alias. Any correctly username-bound classic
gateway account can connect to every registered jump alias; v1 has no per-alias
ACL. First-wins and cross-transport collision checks prevent accidental
takeover, but they do not create tenant isolation. Use separate bore servers or
separate trust domains when providers must not be able to squat each other's
names.

With password authentication, OpenSSH prompts separately for the outer gateway and inner
target credentials. The complete deployment/test matrix is also preserved in
[`examples_usage.md`](docs/plans/plan_SshJumpHost/examples_usage.md).

## SSH ingress gateway

`bore server --ssh-gateway` embeds an SSH server (via `russh`) directly in the relay server,
so a **stock OpenSSH client** (`ssh -R`/`-L`, or `autossh`) can create public, vhost, secret,
and `jump/<alias>` provider tunnels — **no `bore` binary on the client side at all**. Requires building with
`--features ssh-gateway` (included in `--all-features` and in every GitHub Release binary of
this fork).

From the accepted SSH channel inward, the gateway reuses the exact same registries, relay,
admin page, and access-logging data path as a native `bore` client — a native client and an
SSH client can coexist on the same tunnel namespace, and even relay to each other (e.g. a
secret provider that is a native `bore local --tcp-secret-id` and a consumer that is `ssh -L
...secret/<id>:1`).

**What is not available over the SSH leg:** `--udp`/QUIC direct path, `--carriers > 1`,
hole-punch flags (`--stun-server`/`--upnp`/`--try-port-prediction`/`--nat-udp-*`), and `bore
transfer` — these are native-`bore`-client-only features (SSH is TCP-only by protocol). A
client that names one of these via the exec string or `SetEnv` gets an explicit warning, never
a silent no-op. `--secret`/`--insecure` are replaced by SSH's own auth (keys/password) and
host-key pinning.

**Gains over the native client:** zero-install (any OS with OpenSSH ≥ 7.8, including
Windows/macOS/routers), per-identity auth with keys (vs. one shared `--secret`), per-key
restrictions (`permit=`), N tunnels over a single SSH session, `ssh -C` compression.

### Server setup

```shell
bore server \
  --control-port 7835 \
  --admin-token "$(openssl rand -hex 24)" \
  --vhost-base-domain bore.example.com --vhost-http-port 7835 \
  --ssh-gateway \
  --ssh-jump-base-domain ssh.bore.example.com \
  --ssh-host-key-file /etc/bore/ssh/host_key.pem \
  --ssh-authorized-keys-dir /etc/bore/ssh/authorized_keys.d \
  --ssh-passwords-file /etc/bore/ssh/passwords \
  --ssh-banner "Authorized use only"
```

Server flags (all `#[cfg(feature = "ssh-gateway")]`; also listed in the
[full server flag reference](#full-server-flag-reference)):

| Flag | Env | Required? | Description |
|---|---|---|---|
| `--ssh-gateway` | `BORE_SSH_GATEWAY` | yes (to activate) | Enables the gateway. Requires **at least one** of `--ssh-authorized-keys-dir`/`--ssh-passwords-file` (fails fast otherwise). |
| `--ssh-jump-base-domain <DOMAIN>` | `BORE_SSH_JUMP_BASE_DOMAIN` | no | Enables exact `<alias>.<domain>` ProxyJump dispatch. Requires `--ssh-gateway`. |
| `--ssh-port <PORT>` | `BORE_SSH_PORT` | no | Extra dedicated SSH port. Without it, SSH is demuxed on the **same** control/vhost port (443/7835) — no extra port to open. |
| `--ssh-host-key-file <PATH>` | `BORE_SSH_HOST_KEY_FILE` | no (default `bore_ssh_host_key.pem`) | ed25519 host key, generated on first run if absent. **Persist it on a volume** — otherwise the fingerprint changes on every restart and breaks every `autossh` client pinned with `StrictHostKeyChecking`. Prefer ed25519; an operator-supplied RSA host key also works (`rsa` 0.10.0 fixes RUSTSEC-2023-0071, the Marvin timing side-channel). |
| `--ssh-authorized-keys-dir <DIR>` | `BORE_SSH_AUTHORIZED_KEYS_DIR` | one of two | Directory of `authorized_keys`-format files (one or more), re-read on **every** auth attempt — free hot-reload. |
| `--ssh-passwords-file <PATH>` | `BORE_SSH_PASSWORDS_FILE` | one of two | `label:$argon2id$...` lines, one credential per line. Generate with `bore hash-password`. |
| `--ssh-banner <TEXT>` | `BORE_SSH_BANNER` | no | Text shown before authentication. |
| `--ssh-advertise-address <HOST>` | `BORE_SSH_ADVERTISE_ADDRESS` | no | Public hostname of the gateway (e.g. behind a front proxy); used in informational banners (ready-to-copy consumer command). Without it: placeholder. |
| `--ssh-advertise-port <PORT>` | `BORE_SSH_ADVERTISE_PORT` | no | Public port of the gateway (e.g. `443` when a front proxy terminates 443 onto the control port). Without it: placeholder. |
| `--ssh-window-size <BYTES>` | `BORE_SSH_WINDOW_SIZE` | no (default 16 MiB) | Per-channel SSH flow-control window; raise for high-latency links. |

Without `--ssh-gateway`, behaviour is 100% unchanged bore-native.

**Per-connection hardening (always on):** a connection is disconnected after 6 rejected
authentication requests (`SSH_MAX_AUTH_ATTEMPTS`, OpenSSH's `MaxAuthTries` default; the
initial `none` probe and each unauthorized key a client offers count), a wrong credential is
answered after a 1 s delay, an offered public-key blob nested deeper than 8 certificate layers
is refused, and at most 64 `env` requests per connection are kept. A client carrying many
identities in its agent should add `-o IdentitiesOnly=yes -i <key>` so it does not exhaust the
cap before the right key is tried. For an internet-facing gateway keep it behind a firewall or
rate limiter anyway: the cap bounds one connection, not the number of connections.

#### Plaintext on a TLS port (`--require-tls`)

With `--ssh-gateway` the control port is demultiplexed before TLS, so a port that has a
certificate **also accepts plaintext**: plain HTTP (vhost and admin included) and `bore`
clients dialing without `https://`. Without the gateway a TLS control port refuses both.
Pass `--require-tls` (env `BORE_REQUIRE_TLS`) to refuse them with the gateway too:

```shell
sudo bore server \
  --control-port 443 --cert-file /certs/fullchain.pem --key-file /certs/privkey.pem \
  --require-tls \
  --ssh-gateway --ssh-authorized-keys-dir /etc/bore/ssh/authorized_keys.d
```

- Plaintext HTTP gets `308` to `https://` (nothing is served, the admin API included).
- A plaintext `bore` client is closed and reports a wrong `--to` scheme: use
  `--to https://host[:port]`. Check every client before turning this on.
- SSH (direct and SSH-over-TLS), TLS clients and HTTPS are unaffected.
- The server refuses to start if `--require-tls` is set without `--cert-file`/`--key-file`.
- It does not concern the vhost frontend on its own port 80: that is `--vhost-mode`
  (`redirect-https`).

### Provisioning credentials

**Public keys (recommended default):**

```shell
ssh-keygen -t ed25519 -N '' -f ~/.ssh/id_ed25519_bore -C "laptop"
```

Copy the public key into a file inside `--ssh-authorized-keys-dir` (one file per
operator/team):

```
# /etc/bore/ssh/authorized_keys.d/laptop
ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIOM1XMK7LrZvfZ+evuz//FtdfjgeVCphVmy1d95Ze0Ov laptop
```

The trailing comment (`laptop`) becomes the **identity** (shown as owner in the admin
dashboard, and the key for same-identity takeover — see below). Per-key options go before the
key, space-separated:

For jump-only classic binding, the file basename must instead equal the login username
exactly (`fabio` or `fabio.pub`); the comment remains the legacy-mode identity.

```
permit="vhost/laptop-*,secret/ci-*,port/9000-9100",max-conns=50,notes="dev laptop" ssh-ed25519 AAAA... laptop
```

| Per-key option | Effect |
|---|---|
| `permit="pattern1,pattern2,..."` | Whitelist of names this key may request: `vhost/<glob>`, `secret/<glob>`, `port/<N>` or `port/<N1>-<N2>`. `secret/<glob>` covers both publishing a secret tunnel (`-R`) and, since 1.7.1, connecting to one (`-L`): before, `-L` ignored `permit=`. Without `permit=`, the key may request any free name. It does **not** limit [SSH jump hosts](#classic-authentication-and-key-placement): any account that may use them reaches every alias. |
| `max-conns=<N>` | Cap on concurrent connections per tunnel — **always wins** over a `max-conns=` passed via exec/env by the client (admin policy beats client request). |
| `notes=<text>` | Fixed notes shown in the admin page — also wins over the client's exec/env value. |

**Passwords (alternative/additional):**

```shell
$ echo -n 'correct-horse-battery-staple' | bore hash-password
$argon2id$v=19$m=19456,t=2,p=1$aiFZvnWxcXKlASwnEMrDwQ$SG8n3dO+w9RDJv9poqlI+kGkLfLQVt5dsuxwURkvPno
add to the passwords file as: <label>:$argon2id$v=19$...
```

```
# /etc/bore/ssh/passwords
ci-runner:$argon2id$v=19$m=19456,t=2,p=1$aiFZvnWxcXKlASwnEMrDwQ$SG8n3dO+w9RDJv9poqlI+kGkLfLQVt5dsuxwURkvPno
fabio:$argon2id$...
```

Only Argon2id hashes live on disk, never plaintext. Multiple lines can be valid at once; the
`label` of the winning line becomes the identity. The SSH username (`user@host`) remains
free/ignored for existing public/vhost/secret modes. Jump publish/connect additionally
requires that username to equal the winning password label exactly.

```shell
sshpass -p 'correct-horse-battery-staple' ssh -p 7835 -R 9998:localhost:8080 alice@bore.example.com
```

Unattended `autossh` + password requires `sshpass`/`SSH_ASKPASS` (the password ends up in
env/a file) — **keys remain the recommended default** for automated tunnels.

### Naming heuristic (`-R <bind_address>:<port>`)

Heuristic, plus explicit prefixes that always disambiguate (any port):

| `bind_address:port` | Mode | Explicit prefix equivalent |
|---|---|---|
| `<N>` (numeric port, no label) | **public** — public port `N` (`0` = server-assigned) | — |
| `<label>:80` or `<label>:443` | **vhost** — subdomain `<label>.<base-domain>` | `vhost/<label>:<any port>` |
| `<label>:0` | **secret provider** — registers id `<label>` | `secret/<label>:0` |
| — | **SSH jump provider** — exact nonzero target port | `jump/<alias>:<port>` |
| `<label>:<other port>` | ambiguous → **rejected** | use `vhost/`/`secret/` |

Secret consumer (`-L`, always secret; the trailing port is an ignored placeholder — OpenSSH's
`-L` doesn't accept literal `:0`, so use `:1` or any nonzero):

```
-L <local_port>:<id>:1        # or secret/<id>:1
```

### Examples for every mode

> **⚠️ Never use `-N`, with or without parameters, for any mode below** (vhost, public,
> secret provider, secret consumer). `-N` (`SessionType=none`) stops OpenSSH from ever
> opening a session channel, so the gateway has **no channel** to write warnings or the
> tunnel-info banner to — the terminal just stays silent. Without `-N`, OpenSSH still opens a
> channel and requests an interactive shell by default; the gateway accepts it silently and
> uses it as a status channel (no prompt, no shell, never closes the connection over it).

Common stability options (client-side OpenSSH, all "free" on the gateway):

```shell
OPTS='-o ExitOnForwardFailure=yes -o ServerAliveInterval=2 -o ServerAliveCountMax=7
      -o ConnectTimeout=10 -o TCPKeepAlive=yes'
```

The gateway probes every session with an SSH keepalive every second and closes one that has
answered nothing for 15 s, releasing its name. `ServerAliveInterval=2`/`ServerAliveCountMax=7`
is the matching client side: a dead server is dropped after about 14 s, so autossh reconnects
promptly after an outage or an IP change, while a flick of up to about 12 s is repaired by TCP
without a reconnect. Do not raise `ServerAliveInterval` to 5 s or more: a probe lost in a
flick would then be retransmitted only after the gateway's 15 s deadline.

**VHOST** — `mysub.bore.example.com` → `localhost:8080`:

```shell
ssh $OPTS -p 443 -R vhost/mysub:0:localhost:8080 bore.example.com

# with parameters
ssh $OPTS -p 443 -R vhost/mysub:0:localhost:8080 bore.example.com -- \
    'notes="api prod" max-conns=512 basic-auth=user:pass webserver-log=on'

# autossh
AUTOSSH_GATETIME=0 autossh -M0 $OPTS -p 443 -R vhost/mysub:0:localhost:8080 \
    bore.example.com -- 'notes="api prod"'
```

**PUBLIC** — public port 9005 → `localhost:8080`:

```shell
ssh $OPTS -p 443 -R 9005:localhost:8080 bore.example.com

# server-assigned port
ssh $OPTS -p 443 -R 0:localhost:8080 bore.example.com
# OpenSSH prints: "Allocated port NNNNN for remote forward to localhost:8080"

# with parameters
ssh $OPTS -p 443 -R 9005:localhost:8080 bore.example.com -- 'notes="staging" max-conns=200'

# autossh
AUTOSSH_GATETIME=0 autossh -M0 $OPTS -p 443 -R 9005:localhost:8080 bore.example.com
```

**SECRET provider** — registers id `tcp-secret-id` → `localhost:8080`:

```shell
ssh $OPTS -p 443 -R secret/tcp-secret-id:0:localhost:8080 bore.example.com -- \
    'notes="db-primary" max-conns=64'

# autossh
AUTOSSH_GATETIME=0 autossh -M0 $OPTS -p 443 -R secret/tcp-secret-id:0:localhost:8080 \
    bore.example.com -- 'notes="db-primary"'
```

**SECRET consumer** — `localhost:8899` → provider `tcp-secret-id`:

```shell
ssh $OPTS -p 443 -L 8899:secret/tcp-secret-id:1 bore.example.com

# autossh
AUTOSSH_GATETIME=0 autossh -M0 $OPTS -p 443 -L 8899:secret/tcp-secret-id:1 bore.example.com
```

> An SSH consumer can talk to a **native bore** provider and vice versa — provider and
> consumer can be on different transports; the server-side relay is indifferent. The only
> feature lost is the peer-to-peer direct path (QUIC), which requires the native `bore`
> client on **both** sides.

### Tunnel-info banner

Once the forward is established, the gateway writes a status report to the session channel
(the same channel an interactive shell would have used — hence never using `-N`). Every line
reports only facts the server actually knows for certain: **never** the local `host:port` of
your `-R`/`-L` (that never travels over the SSH protocol; RFC4254's `tcpip-forward`/
`direct-tcpip` have no field for it). The real value can take a few seconds to appear
(admin registration + parameter resolution), not instant.

```text
Vhost tunnel established
  Public URL:       http://mysub.bore.example.com
  Mode:             HTTP only
  Identity:         laptop
  Notes:            (none)
  Basic-auth:       disabled
  Webserver-log:    disabled
  Max-conns:        n/a for vhost (server-wide --max-conns applies; no per-tunnel cap)
```

```text
Public tunnel established
  Public port:      9005
  Identity:         laptop
  Notes:            staging
  Max-conns:        200 (requested)
  Basic-auth:       disabled
  HTTPS:            disabled
  Force-HTTPS:      disabled
  Webserver-log:    disabled
```

**Secret provider** — note the ready-to-use consumer command. By default it uses explicit
placeholders (`<same-port>`/`<same-host>`) instead of a guessed value: the gateway can't be
certain of its own public hostname (a front proxy like Docker/nginx rewrites the port, and
SSH has no Host/SNI equivalent), and a wrong guess would be worse than an honest placeholder.
With `--ssh-advertise-address` + `--ssh-advertise-port` set, the operator declares the public
endpoint and the command comes out ready to copy (each flag independent — the one left unset
stays a placeholder):

```text
Secret provider tunnel established
  Secret ID:        tcp-secret-id
  Identity:         laptop
  Notes:            db-primary
  Max-conns:        n/a for secret provider (not enforced per-tunnel)
  Basic-auth:       n/a for secret provider (opaque TCP, no HTTP layer)

Consumer command (run on the other side):
  ssh -T -p 443 -L <local-port>:secret/tcp-secret-id:1 bore.example.com
```

**Secret consumer** — shown once per session, not once per proxied connection:

```text
Attached to secret 'tcp-secret-id'
  Secret ID:        tcp-secret-id
  Identity:         laptop
  Notes:            (none)
  Provider identity: laptop
```

`Provider identity` reads `(unknown — provider may be a native bore client)` when the
provider isn't an SSH session on this gateway — the consumer still works, it's purely a
diagnostic detail unavailable in that case.

### Passing parameters (3 channels, priority: **key** > **exec** > **env**)

**Exec string** (after `--`, works with `autossh` too):

```shell
ssh $OPTS -p 443 -R vhost/mysub:0:localhost:8080 bore.example.com -- \
    'notes="two words" max-conns=512 basic-auth=user:pass webserver-log=on id=custom-id'
```

Space-separated `key=value` grammar, shell-style quoting for values with spaces
(`notes="two words"`). A token without `=` (e.g. `https:on` instead of `https=on`) produces
an explicit warning (`malformed parameter "https:on" (expected key=value); ignored`), never a
silent drop.

**Environment** (`~/.ssh/config`, static):

```
Host bore
  HostName bore.example.com
  Port 443
  SetEnv BORE_NOTES=api-prod BORE_MAX_CONNS=512 BORE_BASIC_AUTH=user:pass
```

Mapping: `BORE_<KEY>` → `<key>` (lowercase, `_`→`-`). No server-side `AcceptEnv` config
needed — the gateway reads them directly off the SSH `env` request; only client-side
`SendEnv`/`SetEnv` is required.

**Per-key options** (`authorized_keys`, wins over everything):

```
permit="vhost/mysub",max-conns=256,notes="ci runner" ssh-ed25519 AAAA... ci@runner
```

**Full parameter table:**

| Parameter | Channels | Applies to | Effect |
|---|---|---|---|
| `notes=<text>` | exec, env (`BORE_NOTES`), key | all | Free notes shown in the admin dashboard |
| `max-conns=<N>` | exec, env (`BORE_MAX_CONNS`), key | all | Cap on concurrent connections (gateway-side semaphore) |
| `basic-auth=<user:pass>` | exec, env (`BORE_BASIC_AUTH`) | vhost, public HTTP | Basic auth **enforced by the gateway** (server-side 401) — over SSH the gateway does it, not the provider as with the native client |
| `webserver-log=on` | exec, env (`BORE_WEBSERVER_LOG`) | vhost, public | Enables per-tunnel access logging (existing server-side weblog) |
| `id=<label>` | exec, env (`BORE_ID`) | all | Explicit override of the identity/id shown (default: key fingerprint/label) |
| `https=on` | exec, env (`BORE_HTTPS`) | **public** | Terminates TLS on the public tunnel port using the server's certificate (requires `--cert-file`/`--key-file`; without it, served as plain TCP with a warning). Reuses the same code path as the native client's `bore local --https` |
| `force-https=on` | exec, env (`BORE_FORCE_HTTPS`) | **public** | Redirects plain HTTP on the tunnel port to `https://`. Requires `https=on` on the same request — if absent, disabled with a warning instead of silently applied or ignored |
| `backend-tls=on` | exec, env (`BORE_BACKEND_TLS`) | **vhost** | Gateway originates TLS to a local HTTPS backend (self-signed cert accepted; verification skipped). Same as native `bore vhost --backend-tls`. On public/secret forwards it is inapplicable and warns |
| `backend-tls-sni=<name>` | exec, env (`BORE_BACKEND_TLS_SNI`) | **vhost** | SNI/hostname sent to the TLS backend (default `localhost`); only with `backend-tls=on` |

**Client-transport-only parameters — rejected with an explicit warning, never silence:**
`udp`, `carriers`, `stun-server`, `upnp`, `try-port-prediction`, `nat-udp-preferred-port`,
`auto-reconnect` (use `autossh`/systemd client-side instead — the correct equivalent). Any
other unrecognized key produces `<key>: unknown parameter`, never a silent no-op.

```shell
$ ssh -p 443 -R vhost/mysub:0:localhost:8080 bore.example.com -- 'udp=on carriers=4'
bore ssh-gateway: udp: not available via SSH ingress; use the native bore client
bore ssh-gateway: carriers: not available via SSH ingress; use the native bore client
```

**`https=on`/`force-https=on` — available for public tunnels; automatic for vhost.** Two
distinct cases, don't conflate them:

**VHOST**: HTTPS is governed **server-side** by `vhost.yml`/`--vhost-mode`
(`--vhost-mode http|https|both|redirect-https|auto`, `--vhost-cert-file`/`--vhost-key-file`).
An SSH-originated vhost tunnel automatically inherits the same HTTPS behavior as a native
tunnel on the same host — no per-tunnel parameter to pass. Passing `https=on`/
`force-https=on` (or `max-conns=`, equally inapplicable to vhost) anyway produces an explicit
warning on the channel instead of being silently ignored:

```text
bore ssh-gateway: https: not applicable to vhost tunnels; ignoring
bore ssh-gateway: force-https: not applicable to vhost tunnels; ignoring
```

Same for the **secret provider**: **no** parameter besides `notes=` has any effect there (no
HTTP layer on an opaque TCP relay) — `https=`/`force-https=`/`basic-auth=`/`webserver-log=`/
`max-conns=` each produce their own "not applicable to secret provider tunnels; ignoring"
warning, never a silent no-op.

**PUBLIC**: `https=on`/`force-https=on` **are** per-tunnel parameters over SSH (exactly like
the native client's `bore local --https`/`--force-https`), applied on the public port
assigned to that forward. Requires the server to have a certificate configured
(`--cert-file`/`--key-file` on the control port):

```shell
ssh $OPTS -p 443 -R 9443:localhost:8080 bore.example.com -- 'https=on'
# curl https://bore.example.com:9443/   → local service response, TLS terminated by the server

ssh $OPTS -p 443 -R 9444:localhost:8080 bore.example.com -- 'https=on force-https=on'
# curl http://bore.example.com:9444/    → 308 redirect to https://bore.example.com:9444/
```

Without a server certificate configured, `https=on` is served as plain TCP with an explicit
warning on the channel (`https: server has no TLS certificate configured; serving this tunnel
as plain TCP`) — never a silent failure or a rejected tunnel. `force-https=on` without
`https=on` is disabled with a warning instead of being applied or silently ignored.

### `~/.ssh/config` reference

```
Host bore
    HostName bore.example.com
    Port 443
    User tunnel
    IdentityFile ~/.ssh/id_ed25519_bore
    IdentitiesOnly yes
    ServerAliveInterval 2
    ServerAliveCountMax 7
    ConnectTimeout 10
    ExitOnForwardFailure yes
```

```shell
ssh -R vhost/myapp:0:localhost:8080 bore                       # vhost
ssh -R vhost/secureapp:0:localhost:3005 bore -- 'backend-tls=on' # vhost, HTTPS backend
ssh -R 9005:localhost:8080 bore                                 # public
ssh -R secret/tcp-id:0:localhost:8080 bore                       # secret provider
ssh -L 8899:secret/tcp-id:1 bore                                 # secret consumer
```

`ExitOnForwardFailure=yes` is **mandatory** with `autossh`: without it, a session whose
forward was rejected (name already taken) stays alive "empty" and autossh never restarts it.

### systemd (a robust alternative to autossh) — one template per mode

```ini
# /etc/systemd/system/bore-tunnel-vhost.service
[Unit]
Description=bore SSH tunnel (vhost myapp)
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
Environment=AUTOSSH_GATETIME=0
Environment=AUTOSSH_POLL=30
ExecStart=/usr/bin/autossh -M 0 \
    -o "ServerAliveInterval=2" -o "ServerAliveCountMax=7" \
    -o "ExitOnForwardFailure=yes" -o "StrictHostKeyChecking=yes" \
    -i /etc/bore/client_key -p 443 \
    -R vhost/myapp:0:localhost:8080 tunnel@bore.example.com -- 'notes="prod"'
Restart=always
RestartSec=5
User=bore-client

[Install]
WantedBy=multi-user.target
```

Swap the `-R`/`-L` line in `ExecStart` for one of the mode examples above (public/secret
provider/secret consumer) — the rest of the template is identical. `AUTOSSH_GATETIME=0`
matters: without it, autossh won't restart if the **first** attempt fails within 30s
(default "gate" period).

### SSH-over-TLS (DPI/firewalls that only permit outbound TLS)

```shell
ssh -o ProxyCommand='openssl s_client -quiet -verify_quiet -alpn ssh -connect bore.example.com:443' \
    -R vhost/myapp:0:localhost:8080 dummy-host
```

`-alpn ssh` is recommended: the demux classifies the ClientHello's ALPN and routes to the SSH
gateway immediately (without `-alpn` it still works — the server detects `SSH-` after the TLS
handshake, ~2s slower). The ALPN also keeps the SSH session cleanly separated from browser
traffic (`h2`/`http/1.1`) on the same port 443. Drop `-verify_quiet` in production with a
CA-issued certificate (it also accepts self-signed, handy for testing only).

### Same-identity takeover (deterministic reconnection)

A **new** session with the **same** key/identity that already holds a name evicts the
previous one instead of being rejected — this makes `autossh`/network-restart reconnects
deterministic (no flapping while waiting for the 15 s reaper to free the name):

```shell
$ ssh -i id_ed25519_bore -p 443 -R vhost/mysub:0:localhost:18080 bore.example.com
Allocated port 1 for remote forward to localhost:18080
```

A **different** identity on the same name ⇒ rejected (`subdomain '<label>' already in use`).
A name protected by `permit=` not in the whitelist ⇒ `remote port forwarding failed for
listen port 0`.

### Fingerprint pinning (production)

```shell
ssh-keygen -l -E sha256 -f /etc/bore/ssh/host_key.pem
# 256 SHA256:3a5zdjovpFe3Y/XtIiDSgigHLPvbB3OekBd1g7QdLJw (ED25519)
```

```shell
ssh-keyscan -p 443 bore.example.com >> ~/.ssh/known_hosts   # once, over a trusted channel
```

Every connection then verifies against the fixed `known_hosts` line instead of default TOFU —
use `StrictHostKeyChecking=yes` in production.

### Harmless client messages

**`PTY allocation request failed on channel 0`** — printed by the OpenSSH client when it
auto-requests an interactive PTY (any `ssh`/`autossh` without `-T`). The gateway is not a
shell, so it refuses the PTY. **The `-R`/`-L` forward runs on a separate channel and is
unaffected** — the tunnel works normally. Pass `-T` to silence it:

```shell
ssh -T -p 443 -R vhost/app:0:localhost:5000 bore.example.com
autossh -M0 -T -p 443 -R vhost/app:0:localhost:5000 bore.example.com
```

**Never use `-N`** (ever): it skips the session channel entirely, so you get neither the
tunnel-info banner nor inapplicable-parameter warnings — the terminal stays silent. Use `-T`
instead.

**`Allocated port 1 for remote forward to ...`** — OpenSSH's RFC4254 placeholder for a
vhost/secret-provider forward (`-R <label>:0:...`). Since vhost/secret don't have a real TCP
port, the server answers with a placeholder (usually `1`). Purely cosmetic, ignore it.

### Troubleshooting the SSH gateway

| Symptom | Cause | Fix |
|---|---|---|
| `remote port forwarding failed for listen port 0` | `permit=` doesn't cover the label, or the name is held by a different identity | Check `permit=`; pick another name, or use the holder's key for a legitimate takeover |
| `subdomain '<label>' already in use` / `tcp-secret-id '<id>' already in use` | Name registered by a different identity | Different name, or same key/label for a legitimate takeover |
| `Permission denied (publickey,hostbased,keyboard-interactive)` | Key not in the directory, or wrong password/hash format | Verify the pubkey is in the file; regenerate the hash with `bore hash-password` |
| `<flag>: not available via SSH ingress; use the native bore client` | Client-transport-only parameter passed via exec/env | Use the native bore client, or ignore if the default is fine |
| `<key>: unknown parameter` | Typo, or unsupported parameter | See the full parameter table above |
| Tunnel disappears after ~15 s of network silence | Keepalive reaper (expected behaviour, not a bug): the session answered no keepalive for 15 s | Run under autossh/systemd so it reconnects; use `ServerAliveInterval=2 ServerAliveCountMax=7` — a larger interval makes a brief flick cost a reconnect |
| `connect to host ... port 443: Connection refused` with `ProxyCommand openssl s_client` | Server has no TLS on that port, or `--ssh-gateway` disabled | Check `--cert-file`/`--key-file` and the control port |

Full architecture/analysis doc (including invariants I-SSH1..11):
[`docs/ssh-gateway/SSH_GATEWAY.md`](docs/ssh-gateway/SSH_GATEWAY.md).

## Secret tunnels (no public port)

Instead of exposing your service on a public port, you can publish it under a named _secret
id_ and reach it only through a dedicated `bore proxy`. No port is allocated on the server —
the entire path stays internal to the multiplexed connection.

There are three machines:

```shell
# Machine A — the server (optionally with a shared secret)
bore server --secret mysecret

# Machine B — the service to expose (e.g. on port 8080). Registers the id, no
# public port is opened on the server.
bore local 8080 --to bore.tld --secret mysecret --tcp-secret-id my-8080-secret-service

# Machine C — open the tunnel locally. Now localhost:5555 reaches B's service.
bore proxy --to bore.tld --local-proxy-port :5555 --secret mysecret --tcp-secret-id my-8080-secret-service
```

`--local-proxy-port :5555` binds all interfaces (so other machines on C's network can reach
it too); use `127.0.0.1:5555` to bind loopback only. The `--tcp-secret-id` on the proxy must
match the one used by the provider. Each id may have a single provider at a time; a second
registration of the same id is rejected — but an id may have **multiple concurrent
consumers** (multiple `bore proxy`/SSH consumers on the same id).

### Direct UDP path (hole-punching)

By default a secret tunnel relays all data through the server. With `--udp` on the server
**and** on both ends, `bore` instead tries to establish a **direct** peer-to-peer path
between the provider and the consumer using UDP hole-punching, with the server acting only as
rendezvous/signaling and stepping out of the data path (lower latency, no server bandwidth).
If the direct path can't be established (e.g. a symmetric NAT, UDP blocked), the tunnel
transparently falls back to the relay.

**Who the direct path talks to.** Every QUIC certificate bore uses is self-signed and
generated at process start. Its SHA-256 fingerprint travels on the control connection to the
side that dials, which refuses any other certificate (and any peer without the matching
private key). This covers vhost, public and SSH-jump `--udp` (the server's certificate),
secret tunnels and VPN (the provider's / listener's). The protection is as strong as the
control connection: use an `https://` `--to`, or a network you trust, since a plaintext
control connection can be rewritten in transit. Peers older than 1.6.1 announce no
fingerprint, and the direct path then behaves as before (token handshake only); upgrade
the server and both ends to get the check.

```shell
bore local 8080 --to https://bore.tld --secret mysecret --tcp-secret-id svc --udp
bore proxy --to https://bore.tld --local-proxy-port :5555 --secret mysecret --tcp-secret-id svc --udp
```

Notes:

- **Requires the `udp` feature**, which is **on by default**. Build `--no-default-features`
  to drop it (and the `quinn` dependency).
- **Reflexive discovery (STUN).** Each peer learns its public address from a STUN chain:
  Cloudflare on the standard `3478/udp` first, then Google, then the server's built-in STUN
  responder on the control port over **UDP** as the final fallback. Open **UDP** on the
  control port too (e.g. `7835/udp`) if you want that self-hosted fallback; override the
  whole chain with `--stun-server host:port`.
  For secret tunnels, the provider also advertises the STUN server that actually produced its
  reflexive candidate. A `bore proxy --udp` consumer asks the server for that
  provider-selected STUN and, when no explicit `--stun-server` override is set, tries it
  first before continuing with Cloudflare, Google, and the bore fallback. A bad or
  unreachable hint is non-blocking; the relay fallback remains available.
- **Authentication.** The direct path is authenticated by a token derived from `--secret` and
  a server-issued nonce, verified before any data flows.
- **Scope & limits.** Only secret tunnels are hole-punchable (not public-port tunnels).
  Reconnecting and multiple consumers are supported (the provider keeps a persistent QUIC
  listener and re-punches toward each one). Both peers behind a symmetric NAT → relay.
- To confirm the direct path is in use, look for `using direct udp path` / `direct udp
  carrier established (… token verified)` in the logs. For the full control-plane story, use
  `-vv` or `RUST_LOG=bore_cli=trace,bore=trace`.
- **Start-up never waits for a UDP that is not there.** `bore proxy --udp` first waits
  1.5 s for a sign that UDP leaves the network at all (the first STUN answer; immediate
  with `--udp-no-stun`). With that sign it waits up to 4 s more for the direct path, so
  where UDP works the consumer starts on the direct path as before. Without it (UDP
  dropped by the network), or when the negotiation outlasts those 4 s, the local listener
  opens on the relay — logged as `direct udp negotiation still running; serving on the
  relay meanwhile` — and the negotiation's verdict is adopted when it arrives, with no
  interruption to connections already flowing. Before 1.4.0 the listener stayed closed
  for the whole negotiation (measured 7.7 s on a UDP-blocked network, at every start and
  reconnect).
- **STUN name lookups are bounded.** The STUN chain's hostnames are resolved in parallel,
  2 s each at most; a name that does not resolve in time is skipped. With `--udp-no-stun`
  no STUN hostname is resolved at all.

**Hard NATs and firewalls.** Extra, opt-in candidate sources help with difficult networks
(the flags go on `bore local` and `bore proxy`, since both peers punch):

- `--upnp` — acquire a **managed router mapping** and advertise it as a candidate. Tries
  **PCP (RFC 6887 MAP)** against the default gateway first, then falls back to
  **UPnP-IGD**. The mapping is a live *lease*: renewed automatically at half-lifetime,
  retried with backoff on failure (the relay is never affected), re-announced with a fresh
  generation if the gateway reassigns the endpoint or reboots (detected via the PCP Epoch
  Time), and released best-effort on shutdown — bore never leaves a permanent orphan
  mapping behind. Helps strict home routers with a public WAN IP; **no effect behind
  carrier-grade NAT** (mobile/CGNAT).
- `--udp-candidate <IP:PORT>` — declare your own **public endpoint by hand** (repeatable,
  or comma-separated in `BORE_UDP_CANDIDATES`). For static port-forwards, machines with a
  public IP, or port-preserving NATs where you *know* the public mapping. Advertised first,
  alongside anything discovery finds. Pair it with `--nat-udp-preferred-port` so the local
  socket matches the forwarded port.
- `--udp-no-stun` — skip STUN discovery entirely and rely on manual/local/port-mapped
  candidates only (for networks where STUN is blocked by policy). With no `--udp-candidate`
  this almost certainly stays on the relay, and bore says so loudly.
- `--try-port-prediction` — for **symmetric** NATs, advertise a few ports past the
  STUN-observed one. **Strictly opt-in**, best-effort, and **may look like a port scan** to
  strict firewalls.
- `--nat-udp-preferred-port <PORT>` — bind the UDP hole-punch socket to a **fixed** port
  instead of a random one. Set the *same* value on both peers and open it for **egress** in a
  strict firewall. Tip: run `bore test-udp --nat-udp-preferred-port <PORT>` on each host
  first to confirm the port punches through.

Example — both peers know their public endpoints, STUN blocked by policy:

```shell
# provider (static forward 203.0.113.20:41641 → this host :41641)
bore local 8000 --to <server> --secret S --tcp-secret-id svc --udp \
  --udp-no-stun --nat-udp-preferred-port 41641 --udp-candidate 203.0.113.20:41641

# consumer (its own public endpoint, same idea)
bore proxy --to <server> --secret S --tcp-secret-id svc --local-proxy-port :5555 --udp \
  --udp-no-stun --nat-udp-preferred-port 41641 --udp-candidate 198.51.100.7:41641
```

For genuinely untraversable cases (e.g. CGNAT on both ends), the **server relay is the
reliable fallback** — `--udp` never makes a tunnel fail.

For the full theory and an exhaustive NAT/firewall matrix, see
[`docs/nat/NAT_TRAVERSAL.md`](docs/nat/NAT_TRAVERSAL.md) (in Italian).

## Secure file transfer (`bore transfer`)

`bore transfer` builds on the existing secret-tunnel transport: it registers a temporary
secret id, tries the direct UDP path by default, and falls back to the server relay
automatically. Filesystem transfers use a V2 chunked protocol with resume state on the
receiver, multiple worker streams, per-chunk BLAKE3 checks, and a final whole-transfer
verification before the staged tree is committed. The server never stores the payload; it
only brokers the rendezvous or relays the encrypted/plain byte streams when a direct path is
unavailable. If `--to` is omitted, both listener and sender default to
`https://brp.0912345.xyz`.

```shell
# Receiver
bore transfer listener --secret mysecret --transfer-id nightly-backup --dest-path /srv/inbox

# Sender: single file, with 4 parallel worker streams over 4 carriers
bore transfer sender --secret mysecret --transfer-id nightly-backup \
  --sources /home/alice/archive.tar.gz --parallel 4 --carriers 4
```

```shell
# Multiple files and directories in one transfer
bore transfer sender --secret mysecret --transfer-id nightly-backup \
  --sources /home/alice/report.pdf /home/alice/data/ /home/alice/notes.txt \
  --output bundle --parallel 4
```

```shell
# Source list from a file (lines with '#' are comments)
bore transfer sender --secret mysecret --transfer-id nightly-backup \
  --sources /home/alice/extra.tar.gz --source-files /home/alice/backup.list --output bundle
```

```shell
# Sender always prints the source list; --ask-confirm additionally waits for y/N
bore transfer sender --secret mysecret --transfer-id nightly-backup \
  --sources /home/alice/data/ --ask-confirm

# Receiver with --ask-confirm: shows the incoming file list and waits for y/N
bore transfer listener --secret mysecret --transfer-id nightly-backup \
  --dest-path ~/received/ --ask-confirm
```

```shell
# Directory (preserves the directory root and relative layout)
bore transfer sender --to https://bore.example.com --secret mysecret \
  --transfer-id nightly-backup --sources /home/alice/project --parallel 4 --symlinks include
```

```shell
# stdin stream (requires an explicit output file name)
tar -cvpzf - project | bore transfer sender --to https://bore.example.com --secret mysecret \
  --transfer-id nightly-backup --sources stdin --output project.tar.gz
```

```shell
# Persistent listener: stays up after each transfer, ready for the next sender
bore transfer listener --secret mysecret --transfer-id nightly-backup \
  --dest-path /srv/inbox --persistent
```

```shell
# Resume a filesystem transfer after an interruption: rerun the same pair with the
# same transfer id, destination root, and unchanged source manifest.
bore transfer listener --to https://bore.example.com --secret mysecret \
  --transfer-id nightly-backup --dest-path /srv/inbox
bore transfer sender --to https://bore.example.com --secret mysecret \
  --transfer-id nightly-backup --sources /home/alice/archive.tar.gz --parallel 4
```

```shell
# Force relay-only on both sides
bore transfer listener --to https://bore.example.com --secret mysecret \
  --transfer-id relay-only-copy --dest-path /srv/inbox --relay-only
bore transfer sender --to https://bore.example.com --secret mysecret \
  --transfer-id relay-only-copy --sources /home/alice/archive.tar.gz --relay-only --carriers 4
```

```shell
# Direct UDP path with explicit NAT knobs on both peers; relay is still the
# automatic fallback if hole-punching fails
bore transfer listener --to https://bore.example.com --secret mysecret \
  --transfer-id udp-copy --dest-path /srv/inbox \
  --stun-server stun.cloudflare.com:3478 --upnp --try-port-prediction \
  --nat-udp-preferred-port 41641 --nat-udp-release-timeout 120
bore transfer sender --to https://bore.example.com --secret mysecret \
  --transfer-id udp-copy --sources /home/alice/archive.tar.gz \
  --stun-server stun.cloudflare.com:3478 --upnp --try-port-prediction \
  --nat-udp-preferred-port 41641 --nat-udp-release-timeout 120
```

```shell
# Control-channel TLS with a self-signed certificate
bore transfer listener --to https://bore.example.com --secret mysecret \
  --transfer-id tls-copy --dest-path /srv/inbox --insecure
bore transfer sender --to https://bore.example.com --secret mysecret \
  --transfer-id tls-copy --sources /home/alice/archive.tar.gz --insecure
```

```shell
# Existing-destination collision policy lives on the listener
bore transfer listener --to https://bore.example.com --secret mysecret \
  --transfer-id collision-fail --dest-path /srv/inbox
bore transfer listener --to https://bore.example.com --secret mysecret \
  --transfer-id collision-overwrite --dest-path /srv/inbox --overwrite
bore transfer listener --to https://bore.example.com --secret mysecret \
  --transfer-id collision-rename --dest-path /srv/inbox --rename
```

```shell
# Liveness timeouts: reject if the sender doesn't confirm within 30s; abort stalled
# data within 20s on both sides
bore transfer listener --secret mysecret --transfer-id nightly-backup \
  --dest-path /srv/inbox --confirm-timeout 30 --stall-timeout 20
bore transfer sender --secret mysecret --transfer-id nightly-backup \
  --sources /home/alice/archive.tar.gz --stall-timeout 20
```

```shell
# Symlinks and Unix device files
bore transfer sender --to https://bore.example.com --secret mysecret \
  --transfer-id symlink-tree --sources /home/alice/project --symlinks include
bore transfer sender --to https://bore.example.com --secret mysecret \
  --transfer-id device-copy --sources /dev/null --devices include
```

What the transfer command guarantees in V2:

- **Chunked filesystem transfer with resume**: regular files are split into deterministic
  chunks, transferred over one or more worker streams, and can be resumed by re-running the
  same sender/listener pair with the same `--transfer-id` and unchanged manifest. `stdin`
  remains a single-stream, non-resumable byte stream by design.
- **End-to-end verification** with BLAKE3 at three levels: per chunk, per full file, and for
  the final aggregate transfer summary.
- **Staging + commit** on the receiver: files are written into a temporary tree under the
  destination root and published only after the hashes match.
- **Collision policy** is fail-safe by default. Use `--overwrite` or `--rename` on `bore
  transfer listener` to opt into replacement/renaming.
- **Idempotent re-completion** (content-based): if the link drops after the receiver has
  committed the data but before it can send the `Completed` acknowledgement, re-running the
  same sender with unchanged files is safe.
- **Parallel filesystem workers** via `--parallel N`. `--parallel 0` (default) is automatic:
  one worker per CPU core, floored at 4, capped at 32. On the relay path each worker rides
  its own TCP carrier — by default `--carriers 0` (auto) scales the carrier pool to match the
  worker count (capped at the server's `--max-carriers`). Set `--carriers 1` to force the old
  single-connection path, or a fixed `N` to pin it. On direct UDP, carriers are irrelevant:
  each transferred connection already uses an independent native QUIC stream.

  **Where the flag actually earns its keep**: on the *direct* (hole-punched) path. A single
  QUIC stream is bounded by `window / RTT`, so on a WAN one large file nearly doubles from
  `--parallel 1` to `8` (measured workstation → `eu-south-1` VM: 39.8 → 70.8 MB/s). The
  *relay* path is already at its ceiling with one stream — it rides the carrier pool over
  TCP with the kernel's own autotuning underneath — and 16 streams cost a little rather than
  buying anything (80.3 → 74.7 MB/s across the same sweep). The automatic default is right
  for both; raise it by hand only on a punched path with a high bandwidth-delay product.
- **Cross-platform path fidelity**: Unix raw-byte and Windows UTF-16 path components are
  preserved losslessly on the wire.
- **Live path visibility** in the logs: `direct-udp` or `relay`, plus `quic-encrypted`,
  `tls`, or `plain` transport security.

Notes:

- `--sources stdin` requires `--output`, always uses a single stream, and does not
  participate in chunk resume or `--parallel`.
- `--sources` accepts one or more paths (files or directories). `--source-files FILE…` reads
  additional paths from text files (lines containing `#` are comments). Both flags may be
  combined.
- `--ask-confirm` on the listener is ignored for stdin transfers (data starts right after the
  manifest; there's no safe pause point).
- `--confirm-timeout <secs>` (listener, default `120`, `0` = wait forever): how long to wait
  for `y`/`n` when `--ask-confirm` is active.
- `--stall-timeout <secs>` (both sides, default `60`, `0` = disabled): aborts the transfer if
  no progress is made within the window.
- `--persistent` (listener): stays alive after each transfer; per-transfer errors are logged
  but don't kill the listener.
- Losing the relay server (an outage, an IP change, a server restart) never ends a listener
  that is waiting for a sender, persistent or not: it notices within ~15 s, registers again
  with the reconnect backoff (1, 2, 4, 8 s, then every 8 s) and keeps waiting. A transfer
  already in progress fails instead (one-shot mode exits; `--persistent` waits for the next
  sender) and keeps its staging/resume state, so re-running the sender resumes it.
- `--no-fsync` (listener): skip the `fdatasync` that makes staged bytes durable before the
  resume journal records their chunks — and, with them, the journal's own. The two always
  move together: a durable record of non-durable bytes would claim chunks a crash never
  wrote, which is the one combination that turns a crash into a *failed* resume instead of a
  resumed one. **Integrity is unaffected either way** — a chunk written by an earlier run is
  always re-hashed before commit, so bytes lost to a machine crash fail verification; the
  run then errors, resets that file's resume state and the next run re-sends it. Nothing is
  silently accepted. Only a kernel panic or a power cut can reach those bytes at all; a
  Ctrl+C, a dropped link or a killed process cannot, because both the data and the journal
  are already in the kernel and resume works normally. What the flag trades is
  crash-recovery cost for throughput, and the price of the default is not small on transfers
  with many files:

  What it costs depends entirely on where the destination lives. On a tmpfs destination the
  two policies are indistinguishable (1374 vs 1365 MB/s at 5 000 files) — flushing a page
  that is already RAM costs nothing, so the price is the *device*, not bore. On real storage
  it is real, and it only bites once the file count is high enough that the network is no
  longer the constraint:

  | 512 MiB over a real link (`--parallel 8`, relay) | default | `--no-fsync` |
  | --- | --- | --- |
  | 1 000 files | 72.6 MB/s | 71.1 MB/s |
  | 5 000 files | 67.0 MB/s | 71.6 MB/s |
  | 20 000 files | 21.4 MB/s | 60.5 MB/s |

  rsync, rclone and croc all default to no per-file fsync. bore keeps the stricter default
  and lets you trade it; on a single large file the two are indistinguishable.
- Symlinks/devices are opt-in on the sender with `--symlinks include|exclude` and `--devices
  include|exclude`. Unix device transfer is meaningful only on Unix receivers and may need
  elevated privileges to recreate the device node.
- A sender decides what arrives, never where: the listener writes only inside its destination
  directory and refuses a transfer whose name is a path. Setuid and setgid bits are not applied.
  Before 1.7.0 a hostile sender (one that knows the `--transfer-id`, and the `--secret` where
  one is set) could write elsewhere: update the listeners.
- `bore transfer listener` also accepts the legacy `--tcp-secret-id` flag as an alias of
  `--transfer-id`.

### Public download link (`bore transfer link`)

**Guida italiana completa:** [`docs/transfer/TRANSFER_LINK.md`](docs/transfer/TRANSFER_LINK.md).

`bore transfer link` publishes a file, a directory, or a mixed selection through the
existing HTTPS vhost. The command prints one URL on stdout and remains in the foreground
until you interrupt it. The URL has the stable `transfer-` prefix followed by a random
16-character lowercase alphanumeric id, for example
`https://transfer-k3m8q1z7p4n6c2xd.bore.example.com/archive.tar`, and anyone who has that
URL can download it with an ordinary browser, `curl` or `wget`. A single regular file is
served byte-for-byte. Multiple paths or any directory are streamed as a ZIP archive named
`download.zip` by default. ZIP entries use the STORED method (no compression) and ZIP64 is
used when the size or entry count requires it. The server relays bytes and coordinates the
vhost registration; it does not write a copy of the payload to disk. HTTPS terminates at
the vhost, so the server operator can see the plaintext while it is relaying it.

The vhost must already have a DNS wildcard and a certificate that cover one subdomain of
the base domain. No certificate is issued for an individual transfer. A minimal server
configuration is:

```shell
bore server --control-port 7835 \
  --cert-file /etc/bore/control-cert.pem --key-file /etc/bore/control-key.pem \
  --vhost-base-domain bore.example.com --vhost-mode https \
  --vhost-cert-file /etc/bore/wildcard-bore.example.com.pem \
  --vhost-key-file /etc/bore/wildcard-bore.example.com.key \
  --udp --vhost-quic-port 443
```

Point `*.bore.example.com` at this server. The control certificate must match the host in
`--to`; the vhost certificate must match `*.bore.example.com`. The `--udp` server option
enables the preferred QUIC path from the publishing machine to bore. If QUIC cannot be
used, bore keeps an encrypted TCP/TLS relay available and selects it before the HTTP body
starts. `--relay-only` skips the QUIC attempt.

```shell
# One regular file: the original bytes are downloaded.
bore transfer link --to https://relay.example.net:7835 \
  --secret "$BORE_SECRET" --ca-cert /etc/bore/private-ca.pem \
  /srv/backup/archive.tar

# A directory and a file: download one uncompressed ZIP.
bore transfer link --filename backup.zip \
  /srv/backup/myfolder /srv/backup/manifest.txt
```

The source paths must remain stable for each download. The manifest is checked before and
after the stream; additions, removals, replacements, unreadable files, symlinks, special
files, non-UTF-8 names, path collisions and unsafe ZIP names fail the download. The link
does not create a snapshot, and the command must be run again after a source changes. A
manifest is limited to 100,000 entries, 32 MiB of encoded names and depth 256. ZIP restores
carry file contents and directory names, but do not promise Unix ownership, ACLs, xattrs or
hardlink identity.

The flags for this command are:

| Flag | Default / environment | Meaning |
| --- | --- | --- |
| `PATH...` | required unless `--stdin`/`--exec` | One path is byte-for-byte when it is a regular file; any directory or multiple paths produce a ZIP. |
| `--to ADDR` | `https://brp.0912345.xyz` / `BORE_SERVER` | HTTPS control endpoint used to register the vhost. |
| `--secret SECRET` | empty / `BORE_SECRET` | Optional server authentication secret. |
| `--ca-cert PATH` | bundled WebPKI roots / `BORE_CA_CERT` | Add PEM CA certificates while keeping hostname verification enabled. |
| `--relay-only` | off | Use the encrypted TCP relay and do not request QUIC. |
| `--carriers N` | `1` / `BORE_CARRIERS` | `0` selects adaptive carrier sizing; `1` through `32` fixes the number of independent backend carriers. |
| `--filename NAME` | source basename, or `download.zip` for an archive | Name used in the download URL and `Content-Disposition`; required for `--stdin` and `--exec`. |
| `--stdin` | off | Read one producer stream from bore's standard input. It is one-shot and has no replay buffer. |
| `--exec -- COMMAND ARG...` | off | Start one literal Unix argv vector on the first GET; no shell is inserted. The child stdout is the download and exit status must be zero. |
| `--max-downloads N` | `8` / `BORE_TRANSFER_MAX_DOWNLOADS` | Maximum simultaneous GET bodies for files/ZIPs; excess requests receive `503`. One-shot stdin/exec sources require `1`. |
| `--stats-interval SECS` | `1` / `BORE_TRANSFER_STATS_INTERVAL` | Progress log interval, from 1 through 60 seconds. |
| `-v`, `-vv` | normal logging | Increase diagnostic logging; `RUST_LOG` can override the filter. |

Copy the URL printed by the running command and download it. With a public CA no trust
override is needed; with the private CA from the example, pass the same CA to the client:

```shell
curl --fail --cacert /etc/bore/private-ca.pem -o archive.tar \
  'https://transfer-k3m8q1z7p4n6c2xd.bore.example.com/archive.tar'
wget --ca-certificate=/etc/bore/private-ca.pem -O archive-copy.tar \
  'https://transfer-k3m8q1z7p4n6c2xd.bore.example.com/archive.tar'
```

GET requests may be repeated and run concurrently until the publishing process receives
`Ctrl+C` (or `SIGTERM`; on Linux also `SIGHUP`, unless started under `nohup`). `HEAD` returns metadata without consuming the source. A `Range`
request is deliberately served as a complete `200` response; use `curl -o` or `wget -O`
for a complete copy. While each download is active, the sender emits timer-based progress
records with the request id, active download count, path, bytes, elapsed time and rate. The
completion record includes SHA-256 and means source validation finished and the HTTP
connection completed successfully; it cannot certify that the recipient flushed bytes to
stable storage. If a QUIC path is lost after a download
has started, that HTTP request fails; retry the same URL, or start the session with
`--relay-only` on networks where QUIC is unreliable.

#### Streaming stdin and supervised exec

For a producer that is already running, connect its stdout to bore. The producer can start
before the downloader and will pause naturally when the bounded pipe is full:

```shell
sudo tar -cpf - myfolder | bore transfer link --stdin --filename backup.tar \
  --to https://relay.example.net:7835 --secret "$BORE_SECRET"
```

`--stdin` accepts exactly one consuming GET. `HEAD` does not consume it; a simultaneous
second GET receives `409`, and after completion or interruption later requests receive
`410`. The stream is not spooled, so bytes already read cannot be replayed: after a failed
download, bore exits nonzero and you must rerun both the producer and bore command. An EOF from an external pipe only means
that the stream ended; bore cannot know whether that producer exited successfully.

For a backup whose producer exit status must be checked, let bore supervise it:

```shell
sudo bore transfer link --filename backup.tar --exec -- \
  tar -cpf - myfolder
```

The `--` separator protects tar options and filenames from bore's parser. `--exec` passes
the exact argv without a shell, starts the child only when the first GET claims the link,
drains and logs stderr, and requires exit status 0 before it emits a successful HTTP end.
`sudo` belongs around bore when tar must read root-only files; the child inherits bore's
UID/GID and supplementary privileges. GNU tar records ownership and modes while creating
the archive. At restore time, `-p` preserves permissions and `--same-owner` preserves
numeric ownership when extraction runs as root:

```shell
sudo tar --numeric-owner --same-owner -xpf backup.tar -C restore
```

`-p` is an extraction option; it is not a substitute for `--same-owner`. ACLs and xattrs
need tar's explicit ACL/xattr options on both creation and extraction. The sender's SHA-256
is logged after a successful producer completion and can be compared with `sha256sum` on
the receiver. It still proves bytes sent to the HTTP peer, not that the peer flushed them
to stable storage.

#### Docker client

The published `:client` image is a root Debian slim runtime built by
`docker/Dockerfile.client`. It contains GNU `tar`, `gzip`, `xz`, `zstd`, `lz4`
and CA certificates, so an `--exec` producer can run inside the image. Mount
source files read-only and use `--workdir` (Docker has no `--wd` option). `-i`
is required for stdin; do not add `-t`, because a pseudo-TTY can alter binary
bytes. `--privileged` is optional for correctness and gives the client
permission to request larger UDP socket buffers for the direct path:

```shell
docker run --pull always -i --rm --privileged --network host \
  -v "$PWD:/dir:ro" --workdir /dir \
  ghcr.io/manprint/bore:client-1.2.0-rc.8 \
  transfer link myfile myfolder --to https://relay.example.net:7835 \
  --ca-cert /dir/private-ca.pem

docker run --pull always -i --rm --privileged --network host \
  -v "$PWD:/dir:ro" --workdir /dir \
  ghcr.io/manprint/bore:client-1.2.0-rc.8 \
  transfer link --secret "$BORE_SECRET" --filename films.tar \
  --exec -- tar -cpf - myfolder

sudo tar -cpf - myfolder | docker run --pull always -i --rm --network host \
  ghcr.io/manprint/bore:client-1.2.0-rc.8 \
  transfer link --stdin --filename backup.tar \
  --to https://relay.example.net:7835
```

There are two producer modes:

| Mode | Producer and status | Use |
| --- | --- | --- |
| `--exec` | Bore starts the command on the first GET, streams stdout, drains stderr and requires exit status 0. The client image includes GNU `tar` and the requested compressors. | Recommended for backups: a failed producer fails the download. |
| `--stdin` | A shell process such as host `tar` writes into `docker run -i`; bore sees EOF but cannot receive that process's exit code. | Use when the producer must run outside the container or is already running. |

Both modes are one-shot and accept one consuming GET. If a download fails,
restart bore and the producer. For an uncompressed archive use `--filename
films.tar` with `tar -cpf -`; `.tar.gz` requires `tar -czpf -`, `.tar.xz`
requires `tar -cJpf -`, `.tar.zst` requires `tar --zstd -cpf -`, and `.tar.lz4`
requires `tar --use-compress-program=lz4 -cpf -`. The extension alone never
enables compression; extract LZ4 with `tar --use-compress-program=lz4 -xpf`.
A rootful Docker container can read root-only files from a
bind mount; rootless Docker and user namespaces still apply their normal UID
mapping. The native form `sudo bore ... --exec -- tar ...` remains available when
the producer must use the host's root environment.

### Browser-to-browser transfer (`bore transfer web`)

`bore transfer web` opens a **room**: a URL that any number of browsers open to publish
their own files and download each other's. The command selects no file and moves no
payload — the browsers do, end to end. The server relays ciphertext it cannot read and
stores nothing on disk.

> **What this release does.** One browser publishes **a file, a selection of files or
> a whole folder**, another browser downloads it — a single file as itself, and a
> folder or a multi-file selection as **one ZIP archive** or one of its files
> individually from the offer tree — and the bytes
> travel as AES-256-GCM ciphertext — **browser to
> browser over a WebRTC DataChannel** when the two ends can reach each other, and
> over an **opaque WebSocket relay** on the bore server when they cannot. One click
> covers both: every transfer tries the direct path first and falls back to the
> relay by itself, keeping what is already on disk. The row in the page says which
> one carried the bytes (`diretto` or `relay`), and it says so only once a chunk has
> actually been verified over it.
> Both kinds of download resume after an interruption, and every multi-entry offer can
> also be opened to download **one file out of it** rather than the whole archive.
> **Not yet included:** picking an arbitrary *subset* of a folder (several files at
> once, but not all of them) — that is the next milestone, not a hidden limitation.

#### Who does what

| Party | Does | Never does |
|---|---|---|
| `bore transfer web` (the CLI) | Creates the room, prints the link, holds the room alive until it exits | Read, select, send or receive a single byte of your files |
| The bore server | Registers the room, relays opaque frames between two browsers, enforces the limits | Learn the room key, decrypt anything, write payload to disk |
| Each browser in the room | Picks files, announces them, downloads someone else's on an explicit click, verifies and saves | Start a download, or resume one, without a click |

Two consequences worth stating plainly, because they surprise people who expect a
"file-sharing server":

- **"Uploading" a file only announces it.** The bytes stay in the tab that picked it.
  Nothing is sent until another peer clicks `Scarica` ("Download"), and the publishing tab
  must stay open for that to work — close it and the offer disappears from the room.
- **The room is symmetric.** Every browser holding the link can publish *and* download;
  there is no "sender side" and "receiver side" to set up.
- **A browser serves only what it published itself.** Downloading a folder does not make
  you a source for it: what you receive is yours to keep, and it appears in the room again
  only if you publish it yourself, as a new offer with your name on it. There is no
  room-wide "download everything" button either — every download control belongs to one
  offer and one publisher.

#### Server setup

The server must be started with a same-origin root for the browser surface. The surface is
served by the control port, so no extra port has to be opened:

```bash
bore server --control-port 7835 --web-transfer-base-url https://files.example.com
```

`--web-transfer-base-url` alone enables the feature; every other `--web-transfer-*` flag
without it is rejected rather than silently ignored. On a development box a loopback
`http://` origin is accepted (`--web-transfer-base-url http://127.0.0.1:7835/`).

| Server flag | Env | Default | Meaning |
|---|---|---|---|
| `--web-transfer-base-url <URL>` | `BORE_WEB_TRANSFER_BASE_URL` | *(off)* | Same-origin root; enables the feature |
| `--web-transfer-stun <stun:HOST[:PORT]>` | `BORE_WEB_TRANSFER_STUN` | public defaults | STUN servers offered to browsers (never TURN) |
| `--web-transfer-no-stun` | `BORE_WEB_TRANSFER_NO_STUN` | off | Host candidates only |
| `--web-transfer-max-rooms <N>` | `BORE_WEB_TRANSFER_MAX_ROOMS` | 1024 | Live rooms on this server |
| `--web-transfer-max-peers <N>` | `BORE_WEB_TRANSFER_MAX_PEERS` | 4096 | Peers summed over all rooms |
| `--web-transfer-max-peers-per-room <N>` | `BORE_WEB_TRANSFER_MAX_PEERS_PER_ROOM` | 32 | Peers in one room |
| `--web-transfer-max-offers-per-peer <N>` | `BORE_WEB_TRANSFER_MAX_OFFERS_PER_PEER` | 64 | Offers published by one peer |
| `--web-transfer-max-entries-per-offer <N>` | `BORE_WEB_TRANSFER_MAX_ENTRIES_PER_OFFER` | 10000 | Manifest entries in one offer |
| `--web-transfer-max-offer-bytes <N>` | `BORE_WEB_TRANSFER_MAX_OFFER_BYTES` | 1099511627776 (1 TiB) | Logical bytes in one offer |
| `--web-transfer-max-metadata-per-room <N>` | `BORE_WEB_TRANSFER_MAX_METADATA_PER_ROOM` | 16777216 (16 MiB) | Catalog metadata held for one room |
| `--web-transfer-max-metadata-total <N>` | `BORE_WEB_TRANSFER_MAX_METADATA_TOTAL` | 268435456 (256 MiB) | Catalog metadata held server-wide |
| `--web-transfer-max-transfers-per-peer <N>` | `BORE_WEB_TRANSFER_MAX_TRANSFERS_PER_PEER` | 8 | Concurrent transfers one peer takes part in |
| `--web-transfer-max-relays <N>` | `BORE_WEB_TRANSFER_MAX_RELAYS` | 256 | Live relay pairs server-wide |
| `--web-transfer-relay-rate <N>` | `BORE_WEB_TRANSFER_RELAY_RATE` | 104857600 (100 MiB/s) | Relay throttle per room in bytes/s |
| `--web-transfer-owner-grace <SECS>` | `BORE_WEB_TRANSFER_OWNER_GRACE` | 60 | Grace after an abnormal owner loss before the room dies |
| `--web-transfer-direct-carriers <N>` | `BORE_WEB_TRANSFER_DIRECT_CARRIERS` | 8 | Parallel WebRTC connections one direct transfer uses |

**What the server refuses at startup**, rather than accepting and behaving oddly later:

- any `--web-transfer-*` flag without `--web-transfer-base-url`;
- `--web-transfer-stun` together with `--web-transfer-no-stun` (they contradict);
- `--web-transfer-owner-grace` outside `5..=600` seconds
  (`--web-transfer-owner-grace must be 5..=600s`);
- `--web-transfer-direct-carriers` outside `1..=8`;
- a base URL whose scheme is neither `https://` nor a loopback `http://`.

`--web-transfer-relay-rate 0` means *unthrottled* — every other value is a per-room
ceiling in bytes per second. The throttle is per room, so two rooms on one server each get
their own budget.

**Behind a reverse proxy or a load balancer**, `--web-transfer-base-url` must be the URL
the *browser* uses, not the internal one, and the proxy must forward WebSocket upgrades on
that origin. The room link's fragment never reaches the proxy (see below), so no proxy
configuration can leak it — but a proxy that rewrites the path or the origin breaks the
same-origin requirement and the page will not load.

#### Opening a room

```bash
bore transfer web --to https://files.example.com
room: https://files.example.com/transfer/#YVCYDRDYkjNIIyoIIHIH_w
room active; press Ctrl+C to close
```

The printed URL is the complete room capability. The part after `#` is a 22-character
URL-safe seed; the browser derives the room ID, member token and room key locally from it.
The `#` is essential: URL fragments are not sent to bore, a reverse proxy, or a server
log. This is a hard cutover, so upgrade the server and CLI together; links from older
builds are not supported.

The browser requires native WebCrypto HKDF support. If it is unavailable, the page shows
`Browser non supportato: WebCrypto HKDF non disponibile` and stops before opening the
WebSocket; there is no JavaScript crypto fallback.

| Client flag | Env | Default | Meaning |
|---|---|---|---|
| `-t`, `--to <ADDR>` | `BORE_SERVER` | `https://brp.0912345.xyz` | Server hosting the room |
| `-s`, `--secret <SECRET>` | `BORE_SECRET` | none | Server authentication secret, when required |
| `--insecure` | `BORE_INSECURE` | off | Skip TLS verification (self-signed `https://`) |
| `--open` | — | off | Open the room URL in the default browser, after it is printed |
| `--relay-only` | — | off | Every transfer in this room goes through the encrypted relay; no peer ever negotiates the direct WebRTC path |

Exactly two lines go to stdout — the URL, then the ready line — so `bore transfer web | head
-1` is a valid way to script it. Everything else, including warnings, goes to stderr.
`--open` never changes that order: the URL is flushed to stdout *before* the browser is
launched, so a pipe reading stdout is never beaten by the browser.

- **`--relay-only` forces the relay, and the server is what enforces it.** A room opened
  with the flag never sends a peer the message that starts a direct attempt, so no browser
  in it builds an `RTCPeerConnection` and no ICE candidate — no local or reflexive address —
  ever leaves a participant's machine. Use it when the direct path is unwanted rather than
  merely unavailable: the bytes stay end-to-end encrypted either way (the server relays
  ciphertext it cannot read), but on the relay they travel through the server, which costs
  its bandwidth and its `--web-transfer-max-relays` budget. Each transfer's badge in the page
  reads `relay (imposto)` so nobody mistakes the policy for a failed direct attempt.
  **A server that predates the flag is refused, never silently obeyed:** the field is
  additive, so an old server would create an ordinary room and answer success; the CLI
  compares what it asked for with what the server confirms, closes the room it will not use
  and exits with an error naming the flag.
- **The room page is one column at every width, and that is a constraint rather than a
  style.** A gate asserts that the tab order is the visual order and never jumps backwards,
  which a multi-column layout cannot honour at every breakpoint, and that the three zones
  (room, offers, transfers) do not move while a transfer runs. Within that: fluid spacing,
  a light and a dark palette taken from the system preference, controls at least 44 px tall
  so a phone can hit them, and any name the page did not choose — a file name is the user's
  — wrapped mid-word rather than allowed to widen the page. Gated at 320, 360 and 414 px
  with a 121-character unbreakable file name, and at 1600 px, where the content stops
  widening and stays centred.
- **The path is chosen per transfer, and it is chosen twice.** A transfer starts by trying
  the direct WebRTC path and falls back to the relay when it cannot be built or when it
  breaks. Two things make the fall reliable rather than lucky. The recipient runs an
  **idle deadline** (20 s) on a direct attempt: a channel whose carriers go silent
  *without closing* — a path that black-holes rather than resets, which is what a sleeping
  laptop or a stateful firewall produces — used to leave the download waiting for ever,
  and now fails and falls back like any other dead path. And a transfer that ended up on
  the relay does not stay there: the server offers the direct path again on a finite grid
  (after 20 s, then 40 s, then 80 s, three attempts) by negotiating a **probe** *beside*
  the relay that is still delivering. A probe that fails costs nothing — it never touches
  the live transfer — and only when it succeeds does the transfer move, resuming from the
  chunks the relay already delivered rather than restarting. A room opened with
  `--relay-only` is never offered a probe.
- **Which path is FASTER is a measurement, and on a clean WAN it is the relay.** Between
  two real hosts 21 ms apart, **wired** (`scripts/perf/web_transfer_wan.sh`, 256 MiB per
  arm, three repetitions, arms alternated inside each repetition, every arm checked to
  have stayed on the transport it claims) the relay moved **44.0 MiB/s** while the direct
  path moved **5.9 / 12.98 / 21.57 / 31.45 MiB/s** at 1 / 2 / 4 / 8 carriers. A browser
  DataChannel is SCTP over DTLS over UDP implemented inside the tab, and one SCTP
  association sustains about 5–6 MiB/s at this RTT whatever you tune — carriers are the
  only lever. A relay leg is kernel TCP with the server applying backpressure. So choose
  the direct path because it spends no server bandwidth and puts the payload through
  nobody else — not because it is quicker. The numbers behind the current defaults are in
  `docs/transfer/WEB_TRANSFER_PERF.md` §7.6 and
  `docs/transfer/TRANSFER_LIMIT_DIRECT.md`.
- **`--web-transfer-direct-carriers` now defaults to 8, raised from 4.** Wired, 21 ms
  apart, three repetitions per rung with every arm checked against the transport it
  claims, the direct path completed **every** attempt at every carrier count: 5.9 / 12.98
  / 21.57 / 31.45 MiB/s at 1 / 2 / 4 / 8. The bound carriers work around is arithmetic —
  one SCTP association delivers at most its send buffer over the round-trip time, and no
  browser API reaches that buffer — so a *longer* path is bounded harder per association
  and carriers help more there, not less. The count is a room constant, so a small file
  pays it too: measured on 8 MiB, eight carriers cost **+15 ms** to the first byte and
  saved 1128 ms of transfer, with break-even near 110 KiB. Soaked wired, **twenty consecutive 1 GiB transfers
  at eight carriers all stayed direct**, 30.17 MiB/s median. Lower it
  with `--web-transfer-direct-carriers 4` if your recipients are memory-constrained: the
  reorder window's budget grows per carrier, so eight raise its worst case to 64 MiB per
  transfer (a ceiling, not a reservation — the measured peak on 1 GiB was 12–17 MB). The
  transfer stays correct either way: an aborted direct attempt resumes on the relay from
  the chunks the recipient has already verified.
- **A large transfer usually stays on the direct path now, and did not before.** Until
  this release the recipient abandoned a *healthy* direct path, because its reorder window
  was sized against one carrier's rate while the other N−1 filled it — so the fallback got
  more likely the more carriers a transfer used (at 8 carriers, every time). That is fixed
  (`docs/transfer/TRANSFER_LIMIT_DIRECT.md` §8). A second defect sat at the other end of
  the same wire: the sender killed a carrier for not having emptied its send queue within
  ten seconds, while that carrier was transmitting 28.3 MB at 2.4 MB/s — and the frames it
  had queued die with it, leaving a hole nobody resends. Its deadline now asks whether
  bytes MOVED rather than how full the queue is (§8.5). Measured wired, **1 GiB** is now a
  single `direct` commit in **3 of 3** repetitions at four carriers (22.30 MiB/s) and at
  eight (31.00 MiB/s), against 2 of 3 and 0 of 3 before. Either way the transfer is
  correct: every one of them arrived whole and hash-verified with no user action, and the
  direct path is the one that keeps the operator's bandwidth off the wire.
- **The fragment (`#YVCYDRDYkjNIIyoIIHIH_w`) is the capability.** It is a 22-character,
  unpadded Base64URL seed from which the browser derives the room ID, member token and room
  key. The `#` is required because a URL fragment is never sent to bore, a proxy, a log or
  the admin API. The fragment stays in the address bar and is copied with the complete URL;
  `Copia link room` copies the same capability and a refresh uses the same fragment. Share
  the whole link only with the people who may join, over a channel you trust. Anyone who
  has it can join the room.
- **Treat the link as a secret.** Browser history, screenshots and screen sharing can show
  the fragment. If it leaks, close that room with Ctrl+C and create a new one. The short-link
  format is a hard cutover: update the server and CLI together, and do not expect links from
  older builds to work.
- **Ctrl+C destroys the room immediately** — the page, the control sockets and any transfer
  in flight. So do `SIGTERM` (`docker stop`, systemd) and `SIGHUP` (the shell that started
  it going away). A second signal forces the process out without waiting.
- **A network drop is not a closed room.** The owner reconnects with backoff and keeps the
  same URL for up to `--web-transfer-owner-grace` seconds; it never prints a second URL and
  never silently creates a replacement room. Past the grace the room and its transfers are
  gone. Ctrl+C during a drop still ends the room: the owner makes ONE bounded (1 s) attempt
  to resume and close it; only when the server cannot be reached at all does the room live
  on until the grace runs out. A close is accepted only from the owner's own session, never
  as the first frame of a new connection. A drop the kernel never reports (the path died,
  the IP changed) is noticed within 15 s by the owner and within 20 s by every open tab,
  each of which then reconnects on its own — see "Browser transfer rooms" under
  [Connection liveness and outage recovery](#connection-liveness-and-outage-recovery).
- **A page whose room is gone says so.** While the owner is away the tab reconnects with
  backoff; once the room is really gone the tab stops and reports the room unavailable,
  instead of showing "reconnecting" about something that can never come back. Open the link
  again only after the owner has started a new room — the old URL is dead.
- **An offer the room did not sign never appears.** Every file announcement carries a tag
  computed from the room key, which only the browsers in the room hold — not the server.
  A browser drops an announcement whose tag does not verify, says so, and never requests a
  byte for it.
- A server without `--web-transfer-base-url`, or one too old to know the command, fails with
  `web transfer requires an upgraded server configured with --web-transfer-base-url`.

#### In the browser

The page is in Italian; the labels below are quoted verbatim with their meaning.

**What the page looks like.** Three zones, always in this order and always in the same
place: `La mia room` ("my room" — your name, the peers currently in the room and
`Copia link room`), `Offerte` ("offers" — the publish controls and the catalog, grouped by
the peer that published each one) and `Trasferimenti` ("transfers" — one row per transfer
with its progress, its path and its actions). **Nothing moves while a transfer runs:** a
row grows in place, so a button you are about to press does not travel out from under the
pointer. A zone with nothing in it says what would fill it — an empty catalog explains that
your bytes stay in the tab until somebody asks for them, and an empty transfer list says a
download only ever starts on a click.

Every control is reachable with the keyboard in the order it is read on the screen, the
focused control is always outlined, and a running transfer is a real progress bar for a
screen reader. The path badge carries a **shape as well as a word** — `◌ in connessione`,
`◆ diretto`, `▲ relay` — so it survives a colour-blind reader, a printout and a
high-contrast theme, and hovering it explains in one line what that transport means.
The badge only ever names a transport that has already delivered a **verified** byte, and
it is never taken back at the end: a data channel that closes right after the last frame
is how an ordinary transfer finishes, so that close completes the transfer — it does not
send the row back to `in connessione`, and it does not restart the file.

1. **Join.** Open the link. `Il tuo nome` ("your name") is the label other peers see — it
   is local, never authenticated, and can be changed at any time.
2. **Publish.** `Aggiungi file` ("add file"), `Aggiungi cartella` ("add folder") or drag
   and drop onto `Trascina qui file o cartelle`. The file is hashed locally and the
   announcement — name, size, per-chunk digests, all signed with the room key — goes to the
   room. `Ritira` ("withdraw") removes it again.
   A folder becomes **one** offer: every peer sees its tree — names, sizes and per-folder
   counts — read from the signed announcement alone, before anyone asks for a byte.
   Two browser limits are worth knowing, because they are the browser's and not bore's:
   an **empty directory** survives only where the engine exposes a directory picker
   (Chrome and Edge today); through the `webkitdirectory` fallback that Firefox and
   Safari use, an empty directory is invisible to the page and cannot be announced.
   Dragging a **folder** likewise needs an engine that hands over directory handles;
   where it does not, the page says so and points at `Aggiungi cartella` instead of
   silently publishing nothing.
   The drop target highlights while something is held over it, so the gesture is
   answered before it is completed, and a drop that arrives while the room is
   unavailable is **refused with a message** (`Room non disponibile: non è possibile
   pubblicare adesso`) rather than quietly ignored. A drop publishes an offer — like
   every other way of publishing, it sends nothing until somebody asks.
3. **Download.** Another peer's offer shows exactly one button, and which one it is
   follows from the offer: a single file shows `Scarica` ("download") and arrives as
   that file; a folder or a multi-file selection shows `Scarica ZIP` and arrives as one
   archive named after the offer. One click starts one transfer; nothing starts by
   itself. The row shows live progress, and `Annulla` ("cancel") stops it from either
   side.

   A folder offer's tree is also **clickable**: every file in it carries its own
   `Scarica` button, so one file can be pulled out of a published folder without
   downloading the whole archive. It arrives as that file, verified chunk by chunk
   against the same signed manifest, and it resumes independently of the archive —
   the two partials never mix.

   The archive is built **while it is being sent** — it is never assembled on the
   publishing side first, so publishing a 40 GiB folder costs the same memory as
   publishing a 4 MiB one, and the sending browser never writes a temporary copy. It is
   a stored (uncompressed) ZIP64: the transfer is not slowed down to re-compress data,
   the format does not change shape at 4 GiB, and empty directories survive wherever the
   page could see them in the first place (see the picker limit above). The same folder
   produces byte-identical archives every time, on every supported browser. While a ZIP
   download runs, its progress bar counts against an estimate — the archive's real size
   is known only when it ends — so a bar that sits at 100 % for a moment before the
   file is ready is the estimate being corrected, not a stall.
4. **Save.** A finished download — a file or an archive — is `Verificato, da salvare`
   ("verified, to be saved") and
   nothing has touched your Downloads folder yet. `Salva file verificato` ("save verified
   file") writes it out; `Scarta` ("discard") throws the staged bytes away.

**Staging, quota and the explicit save.** While a download runs, the bytes are staged in
the browser's own private storage (OPFS) by a dedicated worker — not in your Downloads
folder, and not anywhere another site can read. A browser without the worker's fast
storage API keeps the same behaviour on the page's own thread; nothing about the file,
the verification or the resume changes. Every 1 MiB chunk is verified against the signed manifest as it
arrives, and only a fully verified file becomes saveable. Before starting, the page asks
the browser for a storage estimate and refuses with `Spazio su disco insufficiente` ("not
enough disk space") when the file cannot fit, instead of failing at 90 %. Two practical
consequences: a download needs roughly the file's size **twice** at save time (staged copy
plus the saved copy), and a browser in private/incognito mode usually offers a much smaller
quota — sometimes none at all.

**Cancel and resume.** Cancelling from either side ends the transfer for both. What was
already verified is kept, and the offer then shows `Disponibile per ripresa` ("available to
resume") with a `Riprendi` ("resume") button: the resume re-checks every recorded chunk,
drops anything truncated or corrupt, and asks the source only for what is missing. Resume
is **click-only** — reconnecting, reloading the tab or coming back to the room never
restarts a transfer on its own. Resume state is per browser profile and per room: it
survives a reload of the same tab, not a different browser or a new room.

A **reconnect interrupts** whatever the tab had in flight. When the page's control
connection drops and comes back (a network change, a laptop waking up) the tab rejoins as a
new participant, and the server has already ended every transfer the old one took part in.
So the tab ends those rows at once — `Non riuscito`, announced as `Connessione persa:
trasferimento interrotto` — keeps what was verified, and the offer shows `Riprendi`; the
other side sees the transfer cancelled. One click resumes it.

A **ZIP download resumes too**, with one difference that follows from what an archive is:
a generated archive has no per-chunk fingerprint in any manifest, so only a *contiguous*
prefix of it can be resumed. The page keeps `[0, n)` verified chunks and the publishing
browser regenerates the archive from the start, re-reading (and re-hashing) the folder so
the whole-archive check still covers the part you already have, while sending only the
bytes past `n`. So a resumed ZIP saves network, not disk reads on the publishing side.
A file pulled out of a folder and the folder's own archive are separate partials and never
resume into each other.

**If the source changed under a paused download**, the publishing browser's files no longer
produce the archive the partial belongs to. The page detects it at the end of the attempt,
says `La sorgente è cambiata: la ripresa non è più valida` ("the source changed: the resume
is no longer valid"), and **keeps** what is on disk rather than deleting it. Nothing is
saved, because nothing verified as a whole. A `Riparti da zero` ("start over") button is
the only thing that discards those bytes and downloads the new content — one explicit
gesture, never automatic.

**Reloading the tab.** The fragment remains in the address bar and browser history; it is
never moved into page storage or scrubbed. Reloading the *same* tab therefore uses the same
capability, and opening the full copied URL in another tab or browser joins the same room.
Opening only `/transfer/` without the `#TOKEN` shows `Link incompleto` ("incomplete link").
Use the complete URL again, or `Copia link room` ("copy room link") from a tab that is
already in.

**Browsers.** The supported browser set is Chrome, Edge, Brave, Firefox and Safari. The
routine automated gate runs Playwright Chromium, Firefox and WebKit on Linux. Periodic or
manual branded smoke runs real Chrome, Edge and Brave with
`npm --prefix web/transfer run test:e2e:branded`. WebKit on Linux is an
engine-compatibility gate, not literal Safari; a real Safari smoke is a separate
macOS/manual release check. A transfer needs OPFS to stage the download — a browser
without it can still publish and send, and says so
(`Download non supportato da questo browser`) instead of failing silently. The engines
differ in how fast their own storage and crypto are, so the benchmark below reports each
one separately and never averages them.

**Performance.** The browser path is benchmarked like the rest of bore, not assumed:
`scripts/perf/web_transfer_bench.sh` measures three arms in the same run — the server's
relay with no application crypto, the shipped AES-GCM framing and chunk digest on their
own, and a real browser pair end to end — and prints every raw sample beside the median,
plus a per-stage breakdown taken inside the page. Method, the current baseline, the
before/after of every optimisation and what each arm bounds live in
[`docs/transfer/WEB_TRANSFER_PERF.md`](docs/transfer/WEB_TRANSFER_PERF.md). Rates are
machine-specific, so that file quotes ratios; the one knob an operator has is
`--web-transfer-relay-rate`, the per-room relay throttle (100 MiB/s by default) —
which bounds the relay path only, never a transfer the two browsers carry directly.
The harness also measures `direct / relay` as a ratio taken in the same repetition,
and the honest answer so far is that the badge says which path carried the bytes, not
which one was faster: on two browsers sitting on the same machine the relay is a
localhost hop and wins, while the direct path exists for the case the relay cannot be
— two peers far apart, with the server out of the data path entirely.

#### Direct or relay, and what decides it

Every transfer tries the **direct path first** and falls back to the relay by itself.
There is no flag for it on either side, and the fallback never costs a second click.

- **The default is direct.** When the recipient clicks `Scarica` or `Scarica ZIP`, the two browsers
  negotiate a WebRTC DataChannel through the room's control socket: the server forwards
  the offer, the answer and the ICE candidates, and never parses, stores or logs any of
  them. If the channel opens, the payload never reaches the server at all.
- **Anything that stops it ends on the relay, on the same click.** A pair that cannot
  reach each other, a browser with WebRTC disabled by policy, a network that drops UDP,
  or a channel that dies with the file half sent — each produces exactly one automatic
  replacement attempt over the encrypted WebSocket relay, on the same transfer.
- **A slow transfer is not a stopped one.** The server's 10 s deadline bounds the
  *negotiation* and nothing after it: once the channel is open and carrying, the transfer
  stays direct for as long as it takes, whether that is ten seconds or ten minutes. Until
  1.2.0-rc.3 that clock kept running, so every direct transfer longer than ten seconds was
  demoted to the relay mid-file — healthy channel, LAN, no error anywhere. If you saw a
  large download switch to `relay` at the ten-second mark, that was this. A
  failure in the middle keeps what the recipient has already **verified** and asks the
  source only for the rest, so a fallback near the end costs seconds, not the file.
- **The row says which path carried the bytes** — `diretto` or `relay` — and it says so
  only once a chunk has been verified over that path. Until then it reads
  `in connessione`: a path that has carried nothing is not yet a fact about the
  transfer, and the page never claims one it cannot prove.
- **Both paths are encrypted identically.** The relay is opaque — the server forwards
  AES-256-GCM frames it holds no key for — so falling back changes the route, not the
  guarantee.

**STUN, and why bore hands out no TURN.** The server gives each browser a STUN list so
the two peers can learn the addresses they are seen at. With neither STUN flag set, that
list is the server's own STUN responder first — only when `bore server --udp` gives it
one — followed by the same public chain the rest of bore uses:
`stun.cloudflare.com:3478`, `stun.l.google.com:19302`, `stun1.l.google.com:19302`.
`--web-transfer-stun stun:HOST[:PORT]` **replaces** that list (repeatable, or
comma-separated), and `--web-transfer-no-stun` offers host candidates only — the right
choice on a closed LAN, or inside a measurement that must not depend on a public
service, but on the open internet it sends nearly every pair to the relay. The two
flags contradict each other and the server refuses them together at startup.

**bore never hands out a TURN server, and the page never asks for one.** A TURN server
is a relay you would have to run, credential and trust — and bore already has a relay:
its own, on the port the room is already served from, carrying ciphertext it cannot
read. The pair TURN would rescue is exactly the pair the fallback already serves,
without a second service and without a second set of credentials.

**Ports and firewalls.** The server needs nothing beyond the control port that already
serves the room (HTTPS plus the WebSocket upgrade); the direct path binds no port on it.
What the direct path needs is **outbound UDP from both browsers** — to the STUN servers,
then to each other. No inbound port has to be opened anywhere: ICE works by both sides
sending out. A network that blocks outbound UDP, or a pair behind two strict NATs with
no TURN to bridge them, simply lands on the relay, which is TCP on the port that is
already open.

**When the direct path is impossible, nothing looks broken.** Same click, same file,
same hash; only the badge differs — and on the relay `--web-transfer-relay-rate` is what
bounds the result.

#### A complete run, three browsers

Nothing below needs a second tool: one server, one `bore transfer web`, three browsers.

1. **Open the room.** On the server host, `bore server --control-port 7835
   --web-transfer-base-url https://files.example.com`; anywhere with network access to it,
   `bore transfer web --to https://files.example.com`. The command prints the link and
   holds the room; it never reads a file.
2. **A joins and publishes a folder.** A opens the link, presses `Aggiungi cartella` (or
   drops the folder on `Trascina qui file o cartelle`) and picks a directory. The tab
   hashes it locally and announces it. The catalog now holds **one** offer with A's name
   on it, and a tree every other browser can expand — names, sizes and counts — without a
   single byte having moved.
3. **B joins and downloads the folder.** B opens the same link, expands the offer and
   presses `Scarica ZIP`. That one click starts one transfer: the row appears under
   `Trasferimenti`, reads `in connessione` at first and then `diretto` once the first
   chunk has been verified browser to browser. When it ends, `Salva file verificato`
   writes the archive out — until then nothing has touched B's Downloads folder.
4. **C joins from a network that blocks the direct path.** C presses the same button on
   the same offer. The direct attempt fails, one automatic replacement attempt takes over
   on the relay without a second click, and C's row reads `relay` — same file, same hash,
   same archive, only a different route. If C only wants one file out of the folder, the
   tree's own `Scarica` button next to that file is the shorter path.
5. **B publishes something of its own.** B presses `Aggiungi file`. Now the catalog holds
   two offers with two different publishers, and everyone — including A — can download
   either one. A downloading B's file does not turn A into a source for it.
6. **Somebody changes their mind.** Either side of a running transfer can press `Annulla`;
   the other side sees it stop. What was verified stays on disk, the offer shows
   `Riprendi`, and the transfer resumes on a click and never on its own — not on a reload,
   not on a reconnect.
7. **A closes the room.** Ctrl+C on `bore transfer web` (or `SIGTERM` from systemd or
   `docker stop`) destroys the room at once: every page says `Room non disponibile`,
   every transfer in flight stops, and the URL is dead. A new run prints a new link.

#### Troubleshooting a room

| Symptom | Cause | Fix |
|---|---|---|
| `web transfer requires an upgraded server configured with --web-transfer-base-url` | The server has the feature off, or is older than the command | Start the server with `--web-transfer-base-url`, and check `bore --version` on both sides |
| The room link 404s, or the page loads but never connects | `--web-transfer-base-url` is not the origin the browser actually uses, or a proxy is not forwarding the WebSocket upgrade | Set the base URL to the browser-facing origin; allow `Upgrade: websocket` on that path |
| `Link incompleto` ("incomplete link") | The URL was opened without its `#…` fragment, or it uses the removed legacy long format — for example only the `/transfer/` path was copied, or an older CLI/server link was reused | Upgrade the server and CLI together and create a new room; share the complete short link the CLI printed, or use `Copia link room` from a tab that is in the room |
| `Room non disponibile` ("room unavailable") | The `bore transfer web` process exited, or stayed away past `--web-transfer-owner-grace` | Start a new room; the old URL is dead by design. Raise the grace if flaky links are normal for you |
| `Spazio su disco insufficiente` ("not enough disk space") | The browser's storage estimate cannot hold the staged file | Free space, save/discard old staged downloads, or leave private/incognito mode — its quota is much smaller |
| `Download non supportato da questo browser` | No OPFS in this browser or context | Use an up-to-date Chrome/Firefox/Safari over HTTPS or loopback; publishing still works without OPFS |
| `Relay occupato: riprova tra poco` ("relay busy") | `--web-transfer-max-relays` reached server-wide: no relay slot freed up within 30 s | The row ends as `Non riuscito` and keeps what was verified; press `Riprendi` to resume it once a slot is free. Raise the limit if this is normal load |
| `Limite della room raggiunto` ("room limit reached") | A NEW transfer would exceed `--web-transfer-max-transfers-per-peer` for you or for the source (or a room/peer/offer budget was reached) | Wait for a running transfer to finish; retrying a transfer you already have is never refused by this budget |
| `Offerta non autentica: ignorata` ("offer not authentic") | An announcement arrived whose tag does not verify against the room key | Expected and correct — the offer is dropped. If it repeats, treat the room link as compromised and open a new room |
| Every transfer reads `relay`, even between two machines on the same LAN | Two different things, and they need different fixes. On one LAN the browsers normally pair on their **host** candidates and STUN is not involved at all, so `--web-transfer-no-stun` does **not** by itself force the relay — it only removes the reflexive candidates two machines on the same subnet were not going to need. What does force it here is the two machines being unable to send UDP to each other: client isolation ("AP isolation", "guest network") on the access point, a host firewall dropping inbound UDP, or the two devices being on different subnets/VLANs with no route between them | First read `Copia diagnostica percorso` on the receiving tab: it names the **type** of candidate pair that carried the bytes (`host`, `srflx`, `prflx`) and the reason the direct attempt ended. If it never pairs at all, test UDP between the two machines directly (for example `nc -u`), turn off client isolation on the access point, and allow UDP on both host firewalls. Only if the two are on **different** networks does STUN matter: drop `--web-transfer-no-stun` or point `--web-transfer-stun` at a server both browsers can reach. The direct path needs outbound UDP from **both** browsers and an inbound port from neither |
| A row changed from `diretto` to `relay` while it was running | The DataChannel died mid-transfer, or it stopped draining for 10 s (a path that is up but no longer moving bytes counts as dead); the replacement attempt took over | Nothing to do. The verified chunks were kept and only the rest was re-requested; the saved file is byte-identical either way. `Copia diagnostica percorso` says which of the two it was |
| A row sits on `in connessione` for a while before showing a path | No chunk has been verified on either path yet — ICE is still trying, or the first chunk is still arriving | Expected. The badge follows verified bytes, not intentions; a direct attempt gives up after 10 s and the relay takes over |
| A download is slower than the link, and the row reads `relay` | The relay is throttled per room, and the default is already **100 MiB/s** — so this explains a slow transfer only if you lowered it, or if the room's traffic is crossing a WAN link that is itself the limit. Both legs go through the server, so a relay transfer is bounded by the slower of the two peers' links to it, not by the link between the peers | Check the value actually in force on `/admin/api/v1/config` before changing it; raise or disable it with `--web-transfer-relay-rate` (`0` = unthrottled) only if it is the bound. If the server is remote, measure the two legs (for example `iperf3` from each peer to the server host) — a transfer between two machines in one room routed through a server on another continent pays that round trip twice |
| A download is slower than the link, and the row reads `diretto` | The direct path is **not** uniformly fast. Measured on Chromium, the DataChannel send path can freeze once per transfer for 1.3–1.7 s while the queue drains — long enough to cut an 8 MiB transfer to a fifth of its normal rate. It does not happen on Firefox on the same machine and same path, it is not packet loss, and nothing in the page can prevent it | Use `Copia diagnostica percorso`: `drain_longest` in the report is exactly this wait, and a value in the hundreds or thousands of milliseconds is the whole explanation. There is no setting to change — retry, or use Firefox for the transfer if it repeats. The full measurement is in `docs/transfer/WEB_TRANSFER_PERF.md` §4.6 |
| `Offerta con più file: scegli un file o scarica lo ZIP` | A raw (single-file) download was asked for an offer that holds more than one file — the card's own button asks for the ZIP, so this normally means the offer changed shape between the render and the click | Reload the catalogue and use `Scarica ZIP`, or open the folder and pick one file |
| `File modificato alla sorgente` ("file changed at the source") | The file on the publisher's disk changed after it was announced: the bytes no longer match the hashes the offer was signed with | Republish the file; a transfer already running stops rather than saving a mixture of two versions |
| `Sorgente non raggiungibile` ("source unreachable") | The publishing peer left the room, closed the tab or lost its connection while the transfer was running | Wait for that peer to come back and start the download again — verified chunks are kept, so it resumes rather than restarting |
| `Offerta cambiata: ripubblica il file` | The offer was replaced by a new announcement for the same ID while a download was being set up | Reload the catalogue and download the current offer |
| The page loads but behaves like an older build, or the console reports a module error right after a server upgrade | A proxy or CDN is serving `/transfer/assets/…` from its own cache. The bundle is compiled **into the binary**, so it changes with the binary, and the server itself answers every asset with `Cache-Control: no-cache` | Purge that path on the proxy (or stop it overriding `Cache-Control`) and reload; the bytes the server serves always match the running binary |
| `Versione non supportata: aggiorna la pagina` | An open tab is talking to a server that was replaced by a newer one while the tab stayed open | Reload the page. The room itself is gone with the old process, so the link has to be a new one |

#### Why a transfer ended up on the relay

A row that went from `diretto` to `relay` — or never reached `diretto` — has three very
different causes, and they used to look identical from outside: the ICE path never worked,
the DataChannel died, or the channel stopped draining and the queue was abandoned. The page
now keeps a small trace of its own for the last few direct attempts, and
**`Copia diagnostica percorso`** (under `Trasferimenti`) puts it on the clipboard:

- the fixed reason the attempt ended with (`ice-failed`, `channel-closed`, `send-error`,
  `timeout`, `unsupported`, `protocol`);
- the timeline of ICE and channel states, with milliseconds;
- the **type** of candidate pair the browser actually selected — `host` (the two devices
  reached each other directly on the LAN), `srflx` (through a NAT, via STUN) — which is the
  one thing "both on the same Wi-Fi" does not tell you;
- the transport counters `getStats()` publishes: round-trip time, congestion window, bytes
  and messages, and how long the send queue stayed above its high-water mark.

It carries **no address, no port, no candidate line, no SDP, no file name, no peer name and
no room secret** — numbers and short labels only — and it never leaves the page unless you
press that button.

On the server side the matching line is written when a browser reports its direct attempt
as failed:

```text
INFO web-transfer direct attempt failed transfer=<id> attempt=<id> reason=ice-failed verified_ranges=2
```

It carries the same fixed reason and the server's own opaque IDs, and nothing about the
peers. Read the two together: the server says *that* a path was abandoned and when, the
browser trace says *why*.

## Fast link transfer (`curl -T` → one-shot link)

Fast link transfer turns the server itself into a one-shot upload/download relay reachable
with nothing but `curl`, `wget` or a browser — no `bore` binary, no client-side setup. An
upload is streamed straight through to RAM buffers as it arrives; nothing is ever written
to disk. As soon as the request head is in, the server prints one download link back to the
uploader and waits. The moment (and only the moment) a single downloader connects, the
bytes are streamed from the uploader to that one downloader; the link stops working after
that transfer finishes. It is always relayed (uploader → server → downloader: with no
client software there is nothing to hole-punch), over one TLS hop per side and no
multiplexing layer.

The service is server-side only and disabled by default. It reuses the vhost frontend's
existing wildcard certificate and DNS, so it needs a dedicated subdomain label under the
vhost base domain (for example `fast.bore.example.com`) and requires HTTPS to already be
reachable there — either via the vhost frontend's own certificate or via the control port's
`--cert-file`/`--key-file` in the single-port topology. Enable it with:

| Flag | Environment | Default | Meaning |
| --- | --- | --- | --- |
| `--fast-link-transfer` | `BORE_FAST_LINK_TRANSFER_ENABLED` | off | Enable the service. |
| `--fast-link-transfer-vhost HOST` | `BORE_FAST_LINK_TRANSFER_VHOST` | none (required) | The dedicated subdomain, e.g. `fast.bore.example.com`. |
| `--fast-link-transfer-auth USER:PASS` | `BORE_FAST_LINK_TRANSFER_AUTH` | none (required) | Upload-only HTTP Basic credential; never logged, never published by the admin API, and its environment value is not echoed by `--help`. |
| `--fast-link-transfer-wait-timeout SECS` | `BORE_FAST_LINK_TRANSFER_WAIT_TIMEOUT` | `3600` (1 through 604800) | How long an upload waits for a downloader before the link expires. |
| `--fast-link-transfer-max-active N` | `BORE_FAST_LINK_TRANSFER_MAX_ACTIVE` | `32` (1 through 4096) | Maximum uploads waiting or streaming at once; beyond it a new upload gets `503`. |

```shell
docker run --pull always -d --network host \
  -e BORE_VHOST_BASE_DOMAIN=bore.example.com \
  -e BORE_VHOST_CERT_FILE=/etc/bore/wildcard-bore.example.com.pem \
  -e BORE_VHOST_KEY_FILE=/etc/bore/wildcard-bore.example.com.key \
  -e BORE_FAST_LINK_TRANSFER_ENABLED=true \
  -e BORE_FAST_LINK_TRANSFER_VHOST=fast.bore.example.com \
  -e BORE_FAST_LINK_TRANSFER_AUTH=uploader:a-strong-password \
  -v /etc/bore:/etc/bore:ro \
  ghcr.io/manprint/bore server --control-port 7835 \
  --cert-file /etc/bore/control-cert.pem --key-file /etc/bore/control-key.pem
```

The label of the fast host (`fast` above) is reserved the moment the service starts:
neither a native `bore vhost` client nor an SSH gateway `-R vhost/fast:...` forward can
register it (the SSH client is told why on its session channel).

### Uploading

```shell
curl -u uploader:a-strong-password -T myfile.tar https://fast.bore.example.com
```

`curl -T -` reads the upload from stdin, which is exactly what a live pipe (like `tar`)
needs. Because `curl` buffers its stdout when it is not a terminal, run it with `-N`
(`--no-buffer`) whenever the printed link is piped, redirected or run under a supervisor —
without it, the link only appears once the whole transfer has already finished, which
defeats the point of getting it immediately:

```shell
sudo tar -cpf - myfolder | curl -N -u uploader:a-strong-password \
  -T - https://fast.bore.example.com/myfolder.tar
```

The path segment after the host (`myfolder.tar` above) becomes both the download link's
path and the filename offered to the downloader (`Content-Disposition`); with `-T -` and no
path at all it defaults to `upload.bin`. The response streamed back to the uploader is a
sequence of plain-text status lines as they happen: the download link itself, a "waiting for
the download" notice with the expiry, a "download started" line once a downloader claims it,
and a final `# done: N bytes in S s (R MiB/s)` line on success. A failure (the downloader
disconnects too early to retry, the wait deadline elapses, or an internal error) is reported
with a `# failed: ...` line and the connection is closed WITHOUT the normal completion
marker, so a script watching for that marker can tell a truncated run from a real one.
`curl`'s own exit code follows: `0` on a fully successful transfer, `18` when the transfer
was cut short (including an expired or failed link) — a script only needs to check that one
code to know whether to retry.

### Downloading

```shell
curl -fO https://fast.bore.example.com/<id>/myfolder.tar
wget https://fast.bore.example.com/<id>/myfolder.tar
```

Or just open the link in a browser. The link is single-use: once a real download claims it
and the transfer finishes, the same URL answers `404` on any later request. A `HEAD`
request never consumes the link (it exists purely so a client can preflight the filename/
size without spending the one download), and neither does a request whose `User-Agent`
identifies a known link-preview bot (Slack, Discord, WhatsApp, and similar chat/social
unfurlers) — a link pasted into a chat is previewed safely without being burned; a `Range`
request other than `bytes=0-` is answered `416` for the same reason. If the DOWNLOADER
drops out before the upload has moved past its first 4 MiB, the same link re-arms
automatically (the uploader sees `# download interrupted before the first 4 MiB; the link
is still valid, waiting again`), because those bytes are still held in memory and are
replayed to the next downloader; past that point a dropped download is a final failure and
the upload must be restarted. If the UPLOADER drops out mid-stream, the downloader's
transfer ends without its completion marker (`curl` exits `18`). If nobody downloads before
`--fast-link-transfer-wait-timeout` elapses, the link expires and the uploader is told so.

A plain (non-TLS) request to the fast host is never served directly: a `GET`/`HEAD` gets a
`308` redirect to the `https://` URL (on the port that actually serves HTTPS), and any other
method (an upload attempt) gets `403` — the payload is never accepted in the clear.

### Restoring a piped archive

The download side is the mirror image of the streaming-stdin upload above — pipe the
printed link straight into `tar`, no credential needed (Basic auth is only checked on the
upload; see "Limits and security" below):

```shell
curl -fsS https://fast.bore.example.com/<id>/myfolder.tar \
  | sudo tar --numeric-owner --same-owner -xpf - -C /restore
```

### Limits and security

The download link is the only credential a downloader needs, so treat it like one: anyone
who has the URL can claim the one pending download. The upload side is gated by the
`USER:PASS` Basic credential, checked before anything else (before the `100 Continue`, before
a slot is even created), and is meant to keep uploads restricted to people you trust, not to
protect the payload's confidentiality end to end — HTTPS termination happens at the server,
same as ordinary vhost traffic. Nothing is ever written to disk on the server, and its logs
never carry the credential, the filename or the full link id (only the id's first four
characters, enough to correlate an upload with its download).

### Admin metrics

With `--admin-token` set, `/admin/api/v1/config` publishes a `fast_link` object (`host`,
`wait_timeout_seconds`, `max_active`, `replay_window_bytes`) and `/admin/api/v1/metrics`
publishes a `fast_link` object with live counters (`waiting`, `streaming`, `uploads_total`,
`completed_total`, `failed_total`, `expired_total`, `rearmed_total`,
`previews_blocked_total`, `auth_failures_total`, `rejected_busy_total`, `bytes_total`) —
`null` in both when the service is disabled, and neither ever includes the upload
credential. The admin dashboard's Metrics panel shows the same counters as a "Fast Link"
card whenever the service is enabled.

### Troubleshooting

| Symptom | Meaning |
| --- | --- |
| the link appears only when the transfer is over | `curl`'s stdout is not a terminal: add `-N` |
| `401` on upload | missing or wrong `-u USER:PASS` |
| `403` on upload | plain `http://`: uploads are HTTPS only |
| `404` on download | unknown id, already downloaded, expired, or the upload failed |
| `409` on download | another download of the same link is in progress |
| `416` on download | a `Range` request (resume is not supported: download from the start) |
| `503` on upload | the server's `--fast-link-transfer-max-active` uploads are all busy; retry later |
| uploader `curl` exits `18` | the transfer did not complete (`# failed:` / `# expired:` says why) |
| downloader `curl` exits `18` | the uploader went away mid-stream: the file is truncated |

Engineering reference (flow, state machine, limits, invariants and their tests):
[`docs/transfer/FAST_LINK.md`](docs/transfer/FAST_LINK.md). The acceptance scripts
`scripts/fast_link_e2e.sh` (real `curl`/`wget`, every case above) and
`scripts/fast_link_perf.sh` (bandwidth against the vhost relay, plus proof that nothing
touches the disk) run in CI.

## Diagnosing UDP / NAT (`bore test-udp`)

Before blaming the tunnel, find out what *your* network allows. `bore test-udp` opens no
tunnel — it probes public STUN servers and, by default, the bore STUN responder behind
`https://brp.0912345.xyz`. Pass `--to` to probe a different server instead, then classify
the NAT and print advice:

```shell
bore test-udp                                        # public STUN + default bore server
bore test-udp --to https://bore.example.com          # public STUN + another bore server
bore test-udp --stun-server stun.l.google.com:19302  # add an explicit STUN server
```

What it tells you:

- **UDP egress** — whether any STUN server answers at all.
- **NAT class** — `open` (public IP), `cone` (endpoint-independent mapping → hole-punching
  works), or `symmetric` (endpoint-dependent → needs the *other* peer to be cone/open, and
  possibly `--try-port-prediction`). For symmetric it also reports whether the ports look
  **sequential** (prediction has a chance) or random.
- **NAT filtering** — the *other* RFC 4787 axis, and the one that decides the hard cells.
  Two NATs with the same `cone` mapping behave differently depending on whether the filter
  keys on the peer's address only (`address dependent or open` → a symmetric peer CAN reach
  you) or on address *and* port (`address+port dependent` → it cannot). Measured with
  RFC 5780 behaviour discovery, so it needs a server that runs an alternate STUN socket:
  `bore server --udp` does, and `unknown` means nobody could answer the question — never
  that the NAT is restrictive. See [`docs/nat/NAT_TRAVERSAL.md` §19](docs/nat/NAT_TRAVERSAL.md).
- **Plan reason** (paired mode) — the server decides relay-first or direct-first from BOTH
  peers' profiles, and now says *why* with a stable code plus the concrete remedy
  (`peer-port-restricted`, `symmetric-strict-filtering`, `peer-blocked`, `no-candidates`).
  The same line is logged by `bore local`/`bore proxy` when a live tunnel falls back, so the
  machine that went to the relay is the machine that tells you what to change.
  `peer-port-restricted` is also the one cell that now gets an automatic escape — see
  **Sprayed escape** below.
- **Port preservation**, **CGNAT** (`100.64.0.0/10`) / double-NAT detection, and whether a
  **UPnP-IGD** router is present.
- A **co-location/hairpin** note when public STUN works but your own bore server's UDP does
  not.

Run it on **both** peers: a direct path needs each side to be punchable. For a real A↔B
check, run paired mode on two machines with the same id — the server pairs them, exchanges
candidates, tests the direct UDP/QUIC path, then tests the TCP relay fallback:

```shell
# Machine A
bore test-udp --secret mysecret --tcp-secret-id svc

# Machine B, same command/id
bore test-udp --secret mysecret --tcp-secret-id svc

# With bidirectional bandwidth tests (500 MB per direction and per path)
bore test-udp --secret mysecret --tcp-secret-id svc \
  --test-bandwidth --test-transfer-quota 500MB
```

Paired mode also accepts `--upnp`, `--try-port-prediction`, `--nat-udp-preferred-port`,
`--stun-server`, `--udp-candidate`, `--udp-no-stun`, and `--insecure`, mirroring the
direct-path options used by `local`/`proxy` (the standalone probe warns that the
manual-candidate flags only apply to paired mode).

**Retries are full rounds.** When a paired direct attempt fails, each retry binds a fresh
socket, re-runs candidate discovery and re-offers via the server, which waits for BOTH
peers' fresh offers, mints a new nonce, recomputes the adaptive plan, and restarts the
round with an incremented `generation` (shown in the report). Against an older server
that lacks this capability, retries are skipped with an explicit note instead of blindly
re-punching stale candidates from a dead socket.

**The diagnostic traverses exactly the way a tunnel does.** Paired mode runs the
**authenticated connectivity-check round** — HMAC frames, generation matching, planned
kind groups, peer-reflexive learning and the sprayed escape — through the same
`listener_checks_then_quic` / `dialer_checks_then_quic` entry points the secret and VPN
paths use. It did not always: until this was fixed it went straight to a blind punch, so
it could report `relay` for a pair a real tunnel connects directly, and could report
`direct` without exercising any of the machinery a real tunnel depends on. The report
names which round ran (`Candidate order : enforced …`) and prints the round's own result —
the nominated address and its timing, or `DRY` when no pair was proven and the attempt
fell through to dialing every candidate.

Two deliberate limits. The round is gated on the **peer's** capability, advertised in its
pairing summary: against a peer built before this existed, both sides use the legacy blind
punch and the report says so, because a round the other end cannot answer is
indistinguishable from a network that ate the frames — a false negative, which is the one
thing a diagnostic must not manufacture. And the **winning-pair cache is deliberately not
consulted**: every run measures a cold pair, because the speed and success of a pair that
was recalled rather than found is not the number an operator running this tool needs.

**Sprayed escape (birthday-paradox rendezvous).** One cell of the measured NAT matrix
cannot be won by an ordinary check round: an endpoint-independent side that filters per
address+port, facing a symmetric peer whose source port nobody can predict
(`reason_code=peer-port-restricted` — the common "home router + mobile/CGNAT" pair). For
that cell only, and only after a check round came back dry, bore runs a rendezvous: the
stable side sprays an authenticated probe at many destination ports of the peer's IP
(each one opening its OWN filter for that peer port, which is the blocked direction),
while the symmetric side opens auxiliary sockets, each buying one more external port in
the draw. One collision opens both directions at once. Shipped sizing is 3 × 256 sprayed
ports against 256 sockets — `p = 1 − (1 − 768/64512)^256 ≈ 95%` — for ~2 300 datagrams of
60 bytes across both sides; measured on a kernel NAT harness, the rendezvous closes in
**51 ms**.

It is deliberately narrow. The broker — the only party that sees both NAT profiles —
assigns the two halves, so they are always complementary; it does so only when BOTH peers
advertise the `spray-v1` capability; it never does so for a symmetric × symmetric pair
(there the same trick needs ~170 000 probes for 99.9%, which is a port scan, not a
connection); the relay stays warm throughout; a failed escape falls through to exactly
the fallback that would have run anyway; and the auxiliary sockets are capped at half the
process's remaining file descriptors. Server-side kill switch: `--no-udp-adaptive-plan`
(the role rides the plan). Sizing overrides for harnesses and hostile routers:
`BORE_UDP_SPRAY_PORTS` (256), `BORE_UDP_SPRAY_PASSES` (3), `BORE_UDP_SPRAY_SOCKETS` (256),
`BORE_UDP_SPRAY_PACE_US` (3000), `BORE_UDP_SPRAY_REPEAT_MS` (2500), `BORE_UDP_SPRAY_CAP_MS`
(6000; **0 disables**). Full write-up:
[`docs/nat/NAT_TRAVERSAL.md` §20](docs/nat/NAT_TRAVERSAL.md).

**Mapping classification without a second STUN server.** Classifying the NAT mapping needs
two observations from two different server addresses, and `--stun-server HOST:PORT` builds
a single-element chain by construction — so a private deployment reported `mapping:
unknown` and silently lost every policy that depends on it. bore now falls back to the
server's own RFC 5780 `OTHER-ADDRESS` for the second observation, inside the existing STUN
budget. It is conservative on purpose: a different reflexive proves the mapping is at
least port-dependent (symmetric), while an identical one does NOT prove
endpoint-independence, so this path can conclude "symmetric" and never "endpoint
independent".

**Candidate hardening.** Every candidate list — offered on the wire, brokered by the
server, or punched/dialed — is validated (no port 0/unspecified/multicast/broadcast;
private/CGNAT addresses stay valid for same-LAN), deduplicated, and capped at 16 entries
(`MAX_UDP_CANDIDATES`) before any allocation or per-candidate fan-out. Drops are logged
as one aggregate line. Traversal logs carry stable baseline metrics: `discovery_ms`,
`direct_ready_ms` + `winner`, and a `fallback_reason` enum
(`no-candidates` / `all-candidates-failed` / `budget-exhausted`).

**Budgeted STUN chain, single reader.** Candidate discovery runs on a single-owner
traversal socket: one internal task owns `recv_from` and demultiplexes STUN responses
by transaction id + full source address, so the whole STUN chain is probed concurrently
under ONE 4-second global budget (the old serial chain could burn ~12 s on unreachable
targets before falling back to the relay). The socket is handed to the QUIC stage only
after the reader task has stopped. Offers also carry an optional typed candidate model
v2 (kind/priority/generation/capabilities) alongside the legacy address list — fully
backward compatible; old/new peers interoperate unchanged.

**Authenticated connectivity checks (hole-punch v2).** When BOTH secret-tunnel peers
are new enough (capability-gated over the same brokered exchange), the blind punch is
replaced by paced HMAC-authenticated request/response probes on the punch socket:
an authenticated probe arriving from an un-offered source becomes a *peer-reflexive*
candidate (this is how a cone-side peer now reaches a **symmetric** peer whose real
per-destination port STUN can never see), the first bidirectionally-validated pair is
nominated, and QUIC dials it first. Unauthenticated probes are NEVER answered, and a
response is never larger than a request (no amplification). With any older peer the
legacy punch path runs byte-identical, and the TCP relay stays warm throughout either
way. Measured in the NAT lab: the cone(ADF)-dialer ↔ symmetric-listener profile flips
from relay to direct; symmetric↔symmetric correctly stays on the relay.

**Live adaptive traversal plan (Fase 3).** Each gather now also derives a structured
NAT self-profile with a second STUN observation (the first two chain targets launch
together; the first answer still picks the candidate, a bounded 400 ms confirm window
classifies the mapping as endpoint-independent vs symmetric) and attaches it to the
offer. When BOTH peers report a profile, the server computes a per-pair plan
(`direct-first` / `direct-with-retry` / `relay-first` / `relay-only`, with stable
reason codes in its logs) and delivers it in the punch: the client check round then
probes candidates in staggered kind groups (same-LAN local first, predicted last —
and no predicted probes at all unless predicted candidates were actually offered),
takes its window/retry budget from the plan (hard-capped at 3 s), paces with a
deterministic per-peer jitter that breaks the conntrack-crossfire lockstep of
masquerade routers, and skips the direct attempt entirely on `relay-only`. The
winning remote address is cached for 120 s per tunnel and probed first on
reconnect/upgrade (invalidated on the first failure). VPN 1:1 links adopt the same
offers/checks/plan (the multi-client hub keeps the legacy blind punch). Everything is
capability- and profile-gated: any legacy peer or server degrades field-by-field to
the previous behaviour. Server kill switch: `bore server --no-udp-adaptive-plan`
(env `BORE_NO_UDP_ADAPTIVE_PLAN`) disables plan computation while keeping candidate
exchange and checks active.

**Deterministic NAT lab.** `cargo test --test nat_traversal_test` (Linux) runs the real
traversal stack through userspace-emulated NATs (RFC 4787 mapping/filtering matrices,
port allocation policies) with a pinned per-profile baseline table
([`docs/test/TEST_UDP.md`](docs/test/TEST_UDP.md) §S11); a netns smoke with real kernel
NAT (double masquerade, random-port, UDP-blocked) lives in
`scripts/udp_nat_netns_test.sh` (run as `sudo -n /abs/path/scripts/udp_nat_netns_test.sh`
after `cargo build --release`).

**Web-transfer acceptance.** `scripts/web_transfer_e2e.sh` runs the whole browser slice
without root and without network namespaces — the feature is a server process, a browser
and loopback, so a harness that needed `sudo` would be gating something the product does
not do. Four stages, each skippable through `STAGES`: the browser peer's unit tests plus a
fresh bundle and its drift check, the debug binary built *after* that bundle (the binary
embeds it at compile time), the Rust web-transfer suite run serially (it binds real ports
and spawns real servers), and Playwright on chromium, firefox and webkit. Examples:
`scripts/web_transfer_e2e.sh`, `STAGES=rust scripts/web_transfer_e2e.sh`,
`ENGINES=chromium scripts/web_transfer_e2e.sh`. One of those browser legs runs the
server and room commands **copied out of this section**, so a documented command that
stopped working fails the acceptance run rather than a reader's evening.
The order is intentional: rebuild and verify the browser bundle first, then build/run the
Rust paths that embed it. The branded subset is
`npm --prefix web/transfer run test:e2e:branded`; it covers Chrome, Edge and Brave and
must fail clearly when one requested executable is unavailable, never report a silent skip
as success.

**Secret-tunnel resource gate.** `scripts/perf/secret_leak_hunt.sh` runs a server, a
`bore local --tcp-secret-id` provider and a `bore proxy` consumer inside a *rootless*
network namespace (`unshare -rn` — no sudo, no host port touched) and measures what a
correctness test cannot: descriptors and resident memory across 800–1 000 proxied
connections on both transports, a wedge probe (16 held connections plus bulk waves killed
mid-flight, then a timed fresh round-trip), the control-liveness reaper against a
SIGSTOPped consumer, the punch socket's real `rb`/`tb` from `ss -uapm`, and the
relay→direct upgrade being REPORTED to the server, plus the WORST-CASE time that upgrade
can take (`upgrade-late` holds the provider back for 90 s so the exponential backoff has
climbed, then asserts the tunnel leaves the relay within 75 s — the cap, `UDP_UPGRADE_MAX_SECS`,
is what that number measures). Arms: `all` (default), `churn-relay`,
`churn-direct`, `stall`, `stall-direct`, `reap`, `upgrade`, `upgrade-late`, `udpbuf`. Every
churn verdict is a rate over four identical phases, not a before/after pair — see
[`scripts/perf/README.md`](scripts/perf/README.md).

## VPN — point-to-point L3 tunnel

`bore vpn` establishes a **point-to-point Layer 3 virtual network interface** between two
machines, carrying real IP traffic over bore's NAT-traversing transport. Runs on **Linux**,
**macOS** (Apple Silicon, macOS 13+), **Windows** (10/11, x86_64/i686), and **Android**
(host-only, no gateway mode); the data plane is identical, only the host edge (TUN/WinTun
device + routes/NAT) differs. Requires **root** (`CAP_NET_ADMIN` on Linux; `sudo` on macOS;
an elevated/Administrator shell on Windows), built with `--features vpn`.

On macOS the kernel assigns the interface name (`utunN`) so `--tun-name` is advisory;
`--tun-queues > 1` and the UDP hole-punch helper flags (`--upnp`/`--stun-server`/
`--try-port-prediction`/`--nat-udp-*`) warn and are ignored/advisory (utun has no multi-queue/
offload). Host config uses a per-link PF anchor `bore_vpn/<id>` + `sysctl
net.inet.ip.forwarding` instead of nft/iptables. See
[docs/vpn/VPN_MACOS.md](docs/vpn/VPN_MACOS.md).

On Windows the TUN device is [WinTun](https://www.wintun.net/) (`wintun.dll`, bundled in the
release download); `--tun-queues > 1` warns and is ignored. Host config uses `netsh`/
PowerShell instead of nft/iptables/PF. Overlapping-subnet `real@virtual` netmap and hub-mode
spoke isolation are not yet implemented on Windows. See
[docs/vpn/VPN_WINDOWS.md](docs/vpn/VPN_WINDOWS.md) and
[docs/vpn/VPN_WINDOWS_ACCEPTANCE.md](docs/vpn/VPN_WINDOWS_ACCEPTANCE.md).

On Android, `bore vpn` is **host-only** — no `--advertise`, no `--nat-masquerade`, no
`--forward-accept`, no hub mode, no multi-queue TUN. Enforced by a fail-fast CLI guard. See
[docs/platform/ANDROID.md](docs/platform/ANDROID.md).

### Requirements

- **Linux** (kernel TUN/TAP), **macOS** (Apple Silicon, macOS 13+; utun + PF), **Windows**
  (10/11; WinTun), or **Android** (host-only)
- **Root** (`CAP_NET_ADMIN` on Linux; `sudo` on macOS; elevated shell on Windows)
- Build: `cargo build --release --features vpn`
- **Server:** started with `--vpn --vpn-pool <CIDR>`
- **Shared secret:** `--secret` mandatory (required for E2E encryption on the relay fallback
  path)

### Three topologies

**Host ↔ Host** — neither peer advertises a subnet; each side forwards only its own traffic.

```bash
# Machine A (listener)
sudo bore vpn listen --to bore.example.com --secret S3cret --id mylink

# Machine B (connector)
sudo bore vpn connect --to bore.example.com --secret S3cret --id mylink
```

Both get a `/30` overlay address from the server pool. Ping works immediately. No routes or
IP forwarding involved.

**Site ↔ Host (gateway + roaming client):**

```bash
# Machine A: gateway of LAN 192.168.50.0/24
sudo bore vpn listen --to bore.example.com --secret S3cret --id site \
  --advertise 192.168.50.0/24

# Machine B: roaming client
sudo bore vpn connect --to bore.example.com --secret S3cret --id site
```

Machine B can reach A's LAN. A enables IP forwarding, installs masquerade and MSS-clamp rules
automatically.

**Site ↔ Site (both gateways):**

```bash
# Site A gateway (LAN 192.168.50.0/24)
sudo bore vpn listen --to bore.example.com --secret S3cret --id s2s \
  --advertise 192.168.50.0/24

# Site B gateway (LAN 192.168.60.0/24)
sudo bore vpn connect --to bore.example.com --secret S3cret --id s2s \
  --advertise 192.168.60.0/24
```

Each gateway installs IP forwarding, NAT, and MSS rules. LAN-to-LAN routing requires each
LAN's router to have a route via its bore gateway.

### Security model

- **Direct path:** QUIC datagrams, QUIC-TLS 1.3 end-to-end. Server not in the data path.
- **Relay fallback:** packets sealed with ChaCha20-Poly1305 (key = `HKDF-SHA256(secret,
  nonce)`). Server splices opaque ciphertext — never sees plaintext IP headers. Each
  link/peer derives keys from a fresh per-session CSPRNG nonce with its own monotonic
  counter, so a `(key, nonce)` pair is never reused.
- **Relay replay (known limit):** the relay carries opaque ciphertext and cannot read or
  forge it, but the receiver has no replay window, so a malicious relay could *replay*
  captured frames. Use the direct path (default) for full end-to-end protection.

### Server configuration

```bash
bore server \
  --secret S3cret \
  --vpn --vpn-pool 10.99.0.0/16 --vpn-max-links 32 \
  --webserver-log /var/log/bore
```

- `--vpn`: enable VPN brokering (server must be built with `--features vpn`).
- `--vpn-pool <CIDR>`: allocate `/30` overlay blocks from this pool (required for pool-mode
  clients).
- `--vpn-max-links <N>`: limit concurrent VPN links (default `32`).
- `--vpn-hub-prefix <P>`: overlay subnet prefix `/P` allocated per hub (default `24`).
- `--webserver-log <DIR>`: write access logs (off by default).

### Client options

**Core flags (`listen` and `connect`):**

| Flag | Env var | Default | Description |
|------|---------|---------|-------------|
| `-t, --to <ADDR>` | `BORE_SERVER` | `brp.0912345.xyz` | Server address |
| `-s, --secret <SECRET>` | `BORE_SECRET` | **required** | Shared secret |
| `--id <ID>` | `BORE_VPN_ID` | **required** | Link identifier |
| `--advertise <CIDRs>` | `BORE_VPN_ADVERTISE` | — | Subnets to expose (comma-sep); enables gateway mode |
| `--vpn-addr <IP/PREFIX>` | `BORE_VPN_ADDR` | — | Static overlay address (pool mode if omitted) |
| `--vpn-peer-addr <IP>` | `BORE_VPN_PEER_ADDR` | — | Static peer address (requires `--vpn-addr`) |
| `--tun-name <NAME>` | — | `auto` | TUN interface name; `auto` picks the first free `boreN` |
| `--mtu <N>` | — | `1350` | TUN interface MTU |
| `--pin-mtu` | — | — | Keep `--mtu` fixed; the direct PMTU monitor only warns, never resizes |
| `--no-route-manage` | — | — | Print route/NAT commands instead of running them |
| `--auto-reconnect` | `BORE_AUTO_RECONNECT` | — | Reconnect with exponential backoff |
| `--relay-only` | `BORE_VPN_RELAY_ONLY` | — | Never attempt the direct UDP path; stay on the relay |
| `--carriers <N>` | — | `1` | Parallel carriers (1–16); flow-pinned, rarely helps a VPN |
| `--tun-queues <N>` | — | `1` | Linux TUN queues (`IFF_MULTI_QUEUE`, 1–8) |
| `--insecure` | `BORE_INSECURE` | — | Skip TLS cert verification |
| `--notes <TEXT>` | `BORE_NOTES` | — | Operator note (logged on link-up) |
| `--max-clients <N>` | `BORE_VPN_MAX_CLIENTS` | `1` | Max concurrent connectors in hub mode (listener side); `1` = legacy 1:1 path |
| `--accept-routes <CIDRs>` | `BORE_VPN_ACCEPT_ROUTES` | — | Install only the peer-advertised routes these CIDRs cover (`connect`: default none; `listen`: default all) |
| `--accept-all-routes` | `BORE_VPN_ACCEPT_ALL_ROUTES` | — | Accept every peer-advertised route (`connect` only; a 1:1 `listen` already does) |
| `--refuse-routes <CIDRs>` | `BORE_VPN_REFUSE_ROUTES` | — | Subtract routes from the accepted set |
| `--refuse-all-routes` | `BORE_VPN_REFUSE_ALL_ROUTES` | — | Install no peer-advertised route |
| `--skip-split-tunneling` | — | — | Route ALL traffic through the tunnel, not just accept-listed routes (`connect` only) |
| `--nat-masquerade` | — | — | Masquerade NAT'd (`real@exposed`) subnets toward the LAN |
| `--forward-accept` | — | — | Punch an ACCEPT rule for the tun↔LAN pair into a default-deny FORWARD chain (also when the gateway is the LAN's `.1`; up to 2.2.0 it had no effect there) |

**NAT traversal flags (shared with `local`/`proxy`):**

| Flag | Env var | Default | Description |
|------|---------|---------|-------------|
| `--stun-server <HOST:PORT>` | `BORE_STUN_SERVER` | — | Additional STUN server |
| `--upnp` | `BORE_UPNP` | — | UPnP-IGD router-mapped UDP candidate |
| `--try-port-prediction` | `BORE_TRY_PORT_PREDICTION` | — | Predict symmetric-NAT ports |
| `--nat-udp-preferred-port <PORT>` | `BORE_NAT_UDP_PREFERRED_PORT` | `0` | Fixed UDP hole-punch port |
| `--nat-udp-release-timeout <SECS>` | `BORE_NAT_UDP_RELEASE_TIMEOUT` | `0` | Wait before retrying preferred port |

### Which peer routes get installed

A peer's `--advertise` list is a request, not an order. Each side decides what it installs:

- **`connect` is default-deny.** Without `--accept-all-routes` or `--accept-routes` it
  reaches the peer's overlay address only.
- **A 1:1 `listen` installs every route the connector advertises**, unless told otherwise:

  ```bash
  # Listener that takes only one of the connector's subnets
  sudo bore vpn listen --to bore.example.com --secret S3cret --id s2s \
    --advertise 192.168.50.0/24 --accept-routes 192.168.60.0/24

  # Listener that takes none (the connector still reaches 192.168.50.0/24)
  sudo bore vpn listen --to bore.example.com --secret S3cret --id s2s \
    --advertise 192.168.50.0/24 --refuse-all-routes
  ```

Two routes are never installed, whatever the flags say. Both are logged at `WARN` with the
route and the reason, and the rest of the link comes up normally:

- **A route that covers the bore server's address** (a `0.0.0.0/0`, a split default, or
  simply the server's own subnet). It would send the control connection into the tunnel it
  carries, and the link would flap forever.
- **On Linux, a prefix this host already routes through another interface** — its own LAN,
  a static route. bore installs routes with `ip route replace`, which would overwrite the
  host's route, and removing the tunnel route afterwards does not bring the original back.
  When both sites use the same subnet, remap one of them instead:
  `--advertise 192.168.1.0/24@10.50.1.0/24` (next section).

### Overlapping-subnet NAT and multi-client hub

- `--advertise real@exposed` (e.g. `192.168.1.0/24@10.50.1.0/24`) lets two sites with
  identical real LANs coexist: only the exposed CIDR travels on the wire, mapped 1:1
  (host-bits preserved) to the real subnet locally. See
  [docs/vpn/VPN_NAT_PLAN.md](docs/vpn/VPN_NAT_PLAN.md).
- `--max-clients N>1` on the listener turns it into a hub-and-spoke server for up to `N`
  connectors, each getting its own overlay address and (optionally) its own accepted routes.
  `--max-clients 1` (default) is byte-for-byte the legacy 1:1 path. See
  [docs/vpn/VPN_MULTI_CLIENT.md](docs/vpn/VPN_MULTI_CLIENT.md).
- **Spokes never reach each other through the hub.** On Linux the hub always installs the
  isolation rule, also when it advertises nothing: `nft` table `inet bore_vpn_<id>`, or
  with iptables a chain `bore_<id>_iso` jumped from `FORWARD`. With `--no-route-manage` the
  commands are printed for you to run. macOS and Windows hubs that advertise nothing are
  not isolated yet: keep IP forwarding off there.
- **One slow spoke does not slow the others.** The hub never waits for a spoke whose relay
  queue is full; it drops that spoke's packets (counted in the periodic stats line) and
  keeps serving the rest. A 1:1 link is different: it applies backpressure and does not
  drop.
- **The admin `current_path` of a hub is an aggregate:** `direct` while at least one spoke
  is on the direct path, `relay` when none is.
- **A hub takes all the direct carriers of a spoke, or stays on its relay.** Update a 2.2.0 hub
  whose spokes use `--carriers` above 1: it took one connection of the N the spoke opens, and its
  traffic toward that spoke was lost for 8 s at every attempt. On 2.2.0 use `--carriers 1` on the
  spokes, or `--relay-only`.

### Performance

TUN I/O uses batch read/write with GSO/GRO offload when the kernel supports `IFF_VNET_HDR`.
Auto-detects on startup; falls back to single-packet if unavailable. Measured iperf3
baseline over loopback: **~13,500 Mbps** (single-packet) → **~14,000 Mbps** (GSO/GRO).
`--tun-queues N` (Linux multi-queue TUN) adds an uplink pump per queue on high-pps links. The
direct path raises the TUN MTU automatically (dynamic PMTU) once QUIC MTU discovery settles. It
lowers it at once when a direct connection falls back to 1200 bytes, which QUIC does after a burst
of losses; up to 2.2.0 that stopped large transfers on the direct path for a few seconds at a time.

### Tuning VPN throughput

On a clean LAN/loopback the direct path runs at multi-Gbps and these knobs do nothing. On a
**real Internet path** (RTT + a little loss + a sub-1500 MTU) the dominant limit is almost
always **one inner TCP flow**, not bore. A single TCP connection over any lossy link is
bounded by `≈ MSS / (RTT · √loss)` (Mathis): e.g. at 40 ms RTT and 0.2% loss one flow tops out
near ~25 Mbit regardless of the link rate, while **8 parallel flows over the same tunnel
reach ~170 Mbit** (netns emulation, 250 Mbit cap). So:

- **Parallelise the workload, not the tunnel.** Use a multi-stream tool (`iperf3 -P 8`,
  `rclone --transfers`, parallel `rsync`, multi-connection HTTP). Quick check: `iperf3 -c
  <overlay-ip> -P 8`.
- **`--carriers` rarely helps a VPN — leave it at `1` (default).** bore flow-pins each inner
  connection to one carrier (a single flow is never reordered) on the direct path and on the
  relay, but a single bulk flow still rides a single carrier. On the relay the carriers
  share one TCP connection, so they add no capacity there. Raise only with **many concurrent heavy flows on a clean,
  high-BDP path**, and measure.
- **`--tun-queues N`** helps only when a single uplink task is CPU-bound at very high packet
  rates.
- **Don't fight the MTU.** For a stable benchmark, pin it: `--mtu 1280 --pin-mtu`.
- **Diagnostics:** run both ends with `RUST_LOG=info,bore_cli::vpn=debug,
  bore_cli::holepunch=debug`. Reproduce locally with `scripts/vpn_bench.sh` (netns + `tc
  netem` WAN emulation).

### Troubleshooting

- **Link pairs but no ping:** check `path=` in logs. If `relay`, run `bore test-udp` to
  diagnose NAT type.
- **Ping ok, TCP slow:** try `--mtu 1280`; verify the MSS-clamp rule: `nft list table inet
  bore_vpn_<id>`.
- **Works from gateway, not from LAN hosts:** the LAN's router needs a route to the peer's
  LAN via the bore gateway.
- **`peer route … NOT installed` in the log:** the route covers the bore server or a prefix
  this host already routes; see [Which peer routes get installed](#which-peer-routes-get-installed).
- **`at capacity`, `pool exhausted`, `vpn-max-links reached`, `connection limit reached`:**
  the server is full right now. With `--auto-reconnect` the client keeps retrying with
  backoff (a slot frees up to 15 s after its previous holder went away); without it the
  command exits.
- **TUN read/write errors in the log:** a single failed packet is dropped and counted. Only
  16 consecutive failures over 3 s end the link, which `--auto-reconnect` then rebuilds.

### Running multiple VPN instances on one host

`--tun-name` auto-selects the first available interface name (`bore0`, then `bore1`,
`bore2`, …), so multiple `bore vpn listen`/`connect` instances can coexist on one host with
no manual configuration or collision:

```bash
# Terminal 1: first connector to listener A
sudo bore vpn connect --to bore.example.com --secret S3cret --id linkA

# Terminal 2: second connector to listener B (same host)
sudo bore vpn connect --to bore.example.com --secret S3cret --id linkB
```

The first instance gets `bore0`, the second `bore1`. To force a specific name, pass
`--tun-name myname`.

### Cleanup

`Ctrl-C` triggers graceful cleanup: routes deleted, IP forwarding restored, nft table
dropped, TUN interface removed. State after exit is identical to before the link started.
`SIGTERM` does the same, and on Linux so does `SIGHUP` (a closed terminal, a dropped SSH
session) — except under `nohup`, where the hangup stays ignored and the link keeps running.
The same holds for every other `bore` command on Linux: a hangup now ends it with the same
orderly shutdown as `SIGTERM` instead of killing it outright.
A `SIGKILL` leaves stale state; the next `bore vpn --id <same>` reclaims it automatically.

If setup fails halfway (a missing kernel module, a rejected rule), what was already
installed is removed before the command exits. Each `ip`/`nft`/`iptables` command bore runs
is given 30 s; one that hangs fails the setup with its command line in the error.

When several gateway links run on the **same host**, `ip_forward` is reference-counted
(`/run/bore-vpn-*.fwdref`): each link restores it only once the last gateway link exits, so
tearing one link down never disables forwarding under another still-running one. A server
the client has not heard from for 15 s — a broken socket, a silently dropped path after an
IP change, or a wedged-but-connected server — ends the link, and `--auto-reconnect`
re-establishes it with its forwarding/routes intact (see
[Connection liveness and outage recovery](#connection-liveness-and-outage-recovery) for the
direct-path and pairing rules).

See **[`docs/vpn/VPN_USER_FULL_GUIDE.md`](docs/vpn/VPN_USER_FULL_GUIDE.md)** for the complete
flag reference and use-case guide, and
**[`docs/vpn/VPN.md`](docs/vpn/VPN.md)** for the operator reference and security model.

## Vhost — subdomain reverse proxy

`bore vhost` exposes a local HTTP(S) service at a public subdomain without allocating a
dedicated TCP port:

```shell
bore vhost 127.0.0.1:8080 \
  --subdomain myapp \
  --id client-id \
  --to bore.mydomain.com
# → http://myapp.bore.mydomain.com   (or https:// when a wildcard cert is configured)
```

All subdomains share ports 80 and 443 on the server. The server reads the `Host` header
(after optional TLS termination) and routes each connection to the registered provider for
that subdomain.

### DNS prerequisite

Point a wildcard `A`/`AAAA` record at the server:

```
*.bore.mydomain.com  →  <server IP>
  bore.mydomain.com  →  <server IP>
```

### Server configuration (`vhost.yml`)

Enable the vhost frontend by passing `--vhost-config <path>` to `bore server` (or skip the
file entirely and use `--vhost-base-domain`, see the [full server flag reference](#full-server-flag-reference)):

```yaml
base_domain: bore.mydomain.com

# Frontend mode: http | https | both | redirect-https | auto (default)
# 'auto' selects 'http' when no cert is provided, 'both' when one is.
mode: auto

http_port: 80     # default
https_port: 443   # default

# Optional TLS for HTTPS. Use a wildcard certificate (*.bore.mydomain.com).
cert_file: /etc/bore/wildcard.crt
key_file:  /etc/bore/wildcard.key

# Optional: proxies in front of bore (addresses or networks). What they say about the
# visitor is believed; what a visitor says about itself never is. Default: none.
trusted_proxies: [10.0.0.0/8]

# Optional: tell the application who the visitor is (X-Forwarded-For/-Proto/-Host and
# X-Real-IP). Default: true.
forwarded_headers: true

# Optional default headers injected on every routed request.
default_headers:
  X-App-Env: production

# Optional default headers injected on every routed response. A header here REPLACES the
# one the application sends; with a leading `?` it is added only when the application
# sends none (the right form for a Content-Security-Policy).
default_response_headers:
  X-Frame-Options: DENY
  "?Content-Security-Policy": "object-src 'self'; base-uri 'self'; frame-ancestors 'self'"

# Optional reservations: lock a subdomain to a specific client id.
reservations:
  - subdomain: myapp
    client_id:  my-client-id
    key: "a-long-random-secret-for-myapp"  # optional: proof for native providers
    headers:
      X-App-Name: myapp   # merged over default_headers (this key wins)
    response_headers:
      X-Cache: bypass     # merged over default_response_headers
```

**Reservation keys.** `client_id` is whatever a native provider says (`--id`), so on its own
it only prevents accidents between providers that already share `--secret`. Add `key:` to
make the label require proof: the provider passes it with `--reservation-key` (env
`BORE_RESERVATION_KEY`, preferred over the command line), and the server challenges it
before registering the label. Labels are case-insensitive, in the file too. The key is never
logged (a parse error of the file names the line, not its text) or shown by the admin API (which
reports only `keyed: true`); use at least 16 random characters. SSH providers need no key:
their `client_id` is already the identity proven by the SSH login. A provider older than
1.6.1 cannot register a keyed label. The server also refuses to register a label equal to
its own `--bind-domain` hostname.

**Which messages get the headers.** *Response* headers are set on **every** final response of
a connection, keep-alive included (interim `1xx` responses other than `101` pass through,
and everything after a `101` or a `CONNECT` is opaque). If a response cannot be delimited
with certainty (contradictory framing, a head over 64 KiB), the rest of that connection is
forwarded untouched rather than guessed at. *Request* headers are set on **every request**
(since 1.7.0; only on the first one before). The visitor's own copy of an injected header is
dropped in every spelling a backend may read as the same one (letter case, `_` for `-`), and
a CR inside a line becomes a space.

**Every request is checked (1.7.0).** Not only the first one of a connection:

| Request | Answer |
|---|---|
| `Host`, or the host of an absolute URL, is not the site the connection was opened for | `421 Misdirected Request` |
| Missing or repeated `Host`; contradictory, repeated or misspelled `Content-Length` / `Transfer-Encoding`; a folded header line; not HTTP/1.x | `400 Bad Request` |
| Head over 64 KiB | `431 Request Header Fields Too Large` |

The connection is then closed, and the refused request never reaches the application. An
upgrade to HTTP/2 without TLS (`Upgrade: h2c`) is not passed on; WebSocket is.

**Who the visitor is.** The application receives the visitor's address in `X-Forwarded-For`
and `X-Real-IP`, the scheme in `X-Forwarded-Proto` and the name in `X-Forwarded-Host`. The
visitor cannot choose them: its own `Forwarded`, `X-Real-IP` and `X-Forwarded-*` headers are
removed. If another proxy (a CDN, a load balancer) stands in front of bore, list it in
`trusted_proxies`: its headers are then kept, and its address is added at the end of
`X-Forwarded-For`. **Without that, the application sees the proxy's address as the
visitor's.** A header of the same name in `default_headers` or in a reservation wins.
`forwarded_headers: false` sets none of them; the visitor's are removed all the same.

**A visitor cannot hold a connection for ever.** It is closed after 5 minutes in which
only the visitor could have moved it on: no new request, a request left half sent, or a
response it does not read. Once the application has closed, the visitor has 10 s. A slow
answer, a stream of events and an open WebSocket are never timed.

**Replace or fill in.** An injected header replaces the application's header of the same name,
on every response: a permissive `Content-Security-Policy` or `X-Frame-Options` here would
weaken a stricter one set by the application. Prefix the name with `?` (quote it in YAML) to
add it only when it is missing. The prefix works in all four header maps; a reservation's
`X-A` or `?X-A` wins over either form in the defaults. A server older than 1.6.2 does not
know the prefix and would send the name with the `?` in it.

**Browser security headers.** A set that is safe for most applications and satisfies the usual
scanners:

```yaml
default_response_headers:
  Strict-Transport-Security: "max-age=31536000; includeSubDomains"
  X-Content-Type-Options: "nosniff"
  "?X-Frame-Options": "SAMEORIGIN"
  "?Referrer-Policy": "strict-origin-when-cross-origin"
  "?Permissions-Policy": "geolocation=(self), microphone=(self), camera=(self)"
  "?Content-Security-Policy": "object-src 'self'; base-uri 'self'; frame-ancestors 'self'"
```

That `Content-Security-Policy` blocks third-party plugins, `<base>` hijacking and framing by other
sites (`object-src 'none'` is stricter, but may stop a browser from showing a PDF it is served on). It
does not restrict scripts, so it is not a defence against XSS: only the application can define
one that is.

The whole merged result — this file with the `--vhost-*` flags applied over it —
is readable at `/admin/api/v1/config` as `vhost_default_request_headers`,
`vhost_default_response_headers` and `vhost_reservations`, and in the
Configuration panel of `/admin/status`. Those fields are **derived from the live
configuration on every read**, so a [hot reload](#hot-reload) is reflected
immediately; the endpoint previously reported the response headers as absent
while the SSH gateway printed all of them to a connecting client.

```shell
bore server --vhost-config /etc/bore/vhost.yml
```

### Frontend modes

| Mode | HTTP (port 80) | HTTPS (port 443) | Cert required |
|---|---|---|---|
| `http` | serves | — | no |
| `https` | — | serves | yes |
| `both` | serves | serves | yes |
| `redirect-https` | 308 → https | serves | yes |
| `auto` | serves | serves if cert present | no |

### Hot reload

The server polls `vhost.yml`, `cert_file`, and `key_file` every 2 seconds. On a detected
mtime change it reloads atomically — in-flight connections are unaffected. Header maps and
reservations are resolved when a provider registers: a changed header reaches a tunnel that is
already connected only when its provider reconnects (or the server restarts). The control port,
which also serves vhosts when they share port 443, follows `--cert-file`/`--key-file` the same
way.

Values given as flags or environment variables (`--vhost-base-domain`, `--vhost-mode`,
`--vhost-http-port`, `--vhost-https-port`, `--vhost-cert-file`, `--vhost-key-file`) win over
the file, at startup and on every reload. Mode and ports still need a restart to change the
listeners.

### `bore vhost` flags

| Flag | Description |
|---|---|
| `<TARGET>` | Local `host:port` to forward to (e.g. `127.0.0.1:8080`) |
| `--subdomain` | Subdomain label to register |
| `--id` | Client identifier for reservation matching |
| `--reservation-key KEY` | Secret of a reservation that has a `key:` (env `BORE_RESERVATION_KEY`, preferred) |
| `--to` | bore server address |
| `--secret` | Optional server secret |
| `--insecure` | Skip TLS cert verification on `https://` servers |
| `--backend-tls` | Connect to the local backend over TLS — use when the tunnelled service is itself HTTPS (e.g. `https://localhost:3005`). The server originates a TLS session to the backend; a self-signed backend cert is accepted (verification skipped) |
| `--backend-tls-sni NAME` | SNI/hostname sent to the TLS backend (default `localhost`). Only meaningful with `--backend-tls` |
| `--https[=off\|on\|redirect]` | Per-subdomain HTTPS policy (bare = on). Absent inherits the server `--vhost-mode`; falls back to HTTP with a warning if the server has no vhost cert |
| `--carriers N` | Parallel relay connections (default 1). `0` = auto: the server sizes the pool on demand — see [Adaptive carriers](#adaptive-carriers-carriers-0) |
| `--udp` | Try QUIC direct path for the server→provider hop; falls back silently to the TCP relay |
| `--basic-auth user:pass` | Tell the admin page this provider enforces Basic auth |
| `--notes TEXT` | Free-form note on the admin status page |
| `--auto-reconnect` | Reconnect automatically with backoff on disconnect |
| `--webserver-log <DIR>` | Write access logs in nginx-combined format to `<DIR>` |
| `--webserver-log-max-files <N>` | Max rotated log files per target (default 4) |
| `--webserver-log-max-file-size <MB>` | Max MiB per log file before rotation (default 100) |

```shell
# Basic
bore vhost localhost:8080 --subdomain myapp --id myapp

# With explicit server, HTTPS, basic auth, notes, and high concurrency
bore vhost localhost:8080 --subdomain myapp --id myapp --to https://bore.example.com \
  --https on --basic-auth user:password --notes "production api" --carriers 4

# With UDP direct path and authentication secret
bore vhost localhost:8080 --subdomain myapp --id myapp --secret mysecret --udp --to https://bore.example.com

# Reservation (fixed subdomain via ID)
bore vhost localhost:8080 --id myreserved --to https://bore.example.com --subdomain api-reserved

# Plaintext HTTP backend (default) — no flag needed
bore vhost localhost:3000 --subdomain plainapp --id plainapp --to https://bore.example.com

# HTTPS backend with a self-signed cert — the server originates TLS to it
bore vhost localhost:3005 --subdomain secureapp --id secureapp --backend-tls --to https://bore.example.com

# HTTPS backend expecting a specific SNI
bore vhost localhost:3005 --subdomain secureapp --id secureapp --backend-tls --backend-tls-sni app.internal \
  --to https://bore.example.com
```

> **Backend TLS (`--backend-tls`).** By default `bore vhost` sends plain HTTP to
> the local backend, so a backend that only speaks HTTPS (a dev server started
> with a self-signed certificate on `https://localhost:3005`) would reset the
> connection. Add `--backend-tls` and the bore server establishes a TLS session
> to the backend on your behalf (the server is the TLS client), decrypting the
> response so subdomain routing and header injection still work. The same flag
> works with the SSH gateway (`backend-tls=on`, see the SSH gateway section).
>
> **Security:** backend certificate verification is intentionally skipped
> (any certificate is accepted). This is safe for a trusted local backend on
> `localhost`, which is the intended use. Certificate pinning / CA validation
> for the backend leg is not yet supported.

**Server example:**

```shell
# Base domain only, no config file needed
bore server --vhost-base-domain bore.example.com \
  --vhost-cert-file /etc/bore/cert.pem --vhost-key-file /etc/bore/key.pem

# Config file + flag overrides
bore server --vhost-config /etc/bore/vhost.yml --vhost-mode redirect-https
```

### Adaptive carriers (`--carriers 0`)

`bore vhost --carriers 0` hands the carrier count to the server instead of fixing it.
The pool **starts at one** connection and the server adds one, up to **4** and never
past its own `--max-carriers`, when it observes the condition that carriers actually
help with:

> a proxied connection has to be placed on a carrier that is *already* carrying a bulk
> transfer — i.e. every carrier in the pool is occupied.

"Bulk" is decided by **bytes moved**, not by URL, method or content type: a connection
that has moved more than 512 KiB counts as bulk for as long as it is open, and releases
its slot when it closes. Ordinary page assets never trip it.

Why not simply default to a higher `--carriers`? Because on a clean, uncontended path
extra carriers measurably *cost* a little (a paired A/B measured a median `c=4/c=1`
throughput ratio of 0.941), while under concurrent bulk load they are the lever that
spreads work across CPU cores. The right count is regime-dependent, so `0` tracks the
regime and a fixed `N` is still there when you know your own workload.

**Measured** (netns client + provider at 2.1 ms synthetic RTT, private server, two
concurrent bulk transfers on the same tunnel, `scripts/vhost_bulk_isolation.sh`):

| carriers | small-request p50 | small-request p95 | pool |
| --- | --- | --- | --- |
| `1` (default) | 5.92 ms | **15.0–23.5 ms** | 1 |
| `4` (fixed) | 4.41 ms | 5.4–5.6 ms | 4 |
| `0` (auto) | 4.45 ms | 5.4–5.6 ms | **1 → 2 → 3, as the bulk arrived** |

Unloaded, all three sit at p50 4.3 ms / p95 4.5 ms. So the single carrier's tail is
what the feature removes, and the adaptive pool buys it while running the smallest
pool that does.

Three properties worth knowing before you turn it on:

- **It is a ceiling, not a reservation.** Growth stops at 4 or at the server's
  `--max-carriers`, whichever is lower, and an explicit `--carriers N` is never touched
  by any of this.
- **It decays, but it never tears down.** After a quiet minute the server lowers the
  target by one step at a time. Lowering the target only stops the provider from
  *replacing* a carrier that dies; an established carrier is never closed, because a
  proxied connection is pinned to its carrier for its whole life and closing one would
  break live traffic. The pool therefore returns to 1 on the provider's next reconnect.
- **It needs a server that knows about it.** The count is negotiated at registration.
  Against an older server, `--carriers 0` fails immediately with a message telling you
  to use `--carriers N` or upgrade the server — it does not silently run degraded.

With `--udp`, adaptive growth applies to the **TCP relay** pool. On the QUIC direct path
carriers were measured *not* to help (contention there is between streams inside one
connection, not between connections), so that path instead demotes a bulk-classified
stream in the connection's own send scheduler once it passes 512 KiB, so a small request
opened later is not queued behind a large in-flight burst. Neither QUIC receive window
changes — see [Direct-path memory: the sizing rule](#parallel-carriers---carriers).

### Origin failures and path failures

Two failures that used to be silent now say what happened.

**A dead origin answers 502.** When the tunnelled backend is down, its port is
closed, or the provider cannot otherwise reach it, the server synthesizes:

```
HTTP/1.1 502 Bad Gateway
Content-Type: text/plain; charset=utf-8
Content-Length: 43
Connection: close

bore: the tunnelled origin is unreachable.
```

Previously the connection was simply closed with no status line (`curl` reports
`000`), which is indistinguishable from "the tunnel is gone", "the server is down"
and "the network broke". An unknown subdomain still returns **404**, and a
restored origin still serves **200** on the same tunnel — a 502 never poisons the
registration. A failure that happens *mid-response* still closes the connection:
the response head has already been sent, so no status can be substituted.

The same 502 answers a request whose connection to the provider is **lost** before the
first byte of the response (since 2.2.0). Typically a direct UDP path that goes dark under
a request already sent: it is given up after 10 s without a sign of life, and the
requests that follow use TCP.

**A stalled QUIC direct open falls back within 3 seconds.** With `--udp`, opening
the direct stream for a proxied request is bounded; on expiry that **same**
request is served over the warm TCP relay instead. Before this bound a total UDP
blackout destroyed the first request after ~10 s while every subsequent request
was served perfectly — one broken request plus a healthy-looking tunnel, the worst
combination for diagnosis. The deadline is deliberately below the direct path's own
10 s idle timeout, and an *answered* failure (the origin restarting, say) is not
treated as a stalled path.

**The admin page says which path a tunnel is on right now.** `/admin/api/v1/vhost`
and `/admin/api/v1/tunnels` both carry `current_path` (`direct` / `relay` /
`unknown`), `direct_fallbacks`, `direct_stream_opens` and `direct_pool`, and both
the Vhost and the Public Tunnels tables show a **Path** column that reads
`relay (7 fallbacks)` for a `--udp` tunnel currently serving over the relay.
`direct_stream_opens` counts **successful** opens only — as an attempt counter it
climbed during a total UDP blackout, which is precisely when an operator needs it
to be honest. It is a running total since the client registered: it only ever grows,
and it grows on a tunnel nobody is "using" if some program polls the origin (a RustDesk
client left running sends a heartbeat every 15 s). The dashboard therefore keeps it out of
the tables and shows it in the row's detail as **Total Connections Over UDP**; the
**Connections** column is the number open right now. The per-tunnel `direct_fallbacks` matters because the server-wide
metric of the same name cannot answer the question an operator actually asks,
which is whether *this* tunnel is degraded. A tunnel that did **not** ask for
`--udp` reads `relay`, not `unknown`: it has exactly one possible path and the
server knows it. `unknown` means one thing only — a `--udp` tunnel that has not
proxied a connection yet.

**The same 3-second bound applies to a public `--udp` tunnel.** `bore local --udp`
opens the direct stream for each inbound connection under the same deadline and
falls back to the warm TCP relay in place, and a public tunnel that loses its
direct path now re-requests an offer and recovers it without reconnecting. Before
that, a public tunnel whose direct path died stayed relay-only for the whole life
of the control connection — measured still degraded 100 seconds after the path had
healed, against 5 seconds now.

### Control liveness (abandoned registration reaper)

Native `bore local` (public), `bore vhost`, `bore proxy` and `bore sshjhost` clients all
send a control heartbeat every 2 seconds on their control substream and declare that
interval. Checked on its own 500 ms control tick, the server drops a registration whose
connection has carried no byte for 15 seconds (3 × the declared interval, never less than
15 s) — freeing the **subdomain** for a vhost provider and the **public port** for a
`bore local` tunnel. The older 60-second check on control frames stays in place as a
backstop. The client applies the mirror-image deadline to the server; both are described in
[Connection liveness and outage recovery](#connection-liveness-and-outage-recovery).

This matters because the control substream is multiplexed over the tunnel's TCP
connection: a client whose host was suspended, whose process is wedged, or whose
network went away without closing the socket stays *invisibly* alive — the server's
`send` buffers into the muxer and its `recv` blocks forever. Without the deadline the
subdomain, or the public port, stayed occupied by a dead client until the server was
restarted. For a public tunnel that is the more painful of the two when the server runs
a narrow `--min-port`/`--max-port` range, because a handful of zombies exhaust it.

Two consequences worth knowing:

- **A healthy but idle tunnel is never reaped.** The heartbeat interval (2 s) is far
  below the deadline (15 s), so a tunnel that simply carries no traffic keeps its
  subdomain or port.
- **A client older than this feature is never reaped.** The capability is declared on
  the wire during registration; a client that does not declare it keeps the previous
  heartbeat-free behaviour, because reaping a client that *cannot* heartbeat would kill a
  healthy tunnel every 60 seconds. A stuck subdomain or port held by such an old client
  still needs the client to be restarted manually — upgrade the client to get automatic
  recovery. (Public tunnels gained the capability after vhost and secret tunnels did, so
  an older `bore local` is exactly this case.)

Providers registered through the SSH gateway (`ssh -R vhost/...`) are not covered by this
reaper and do not need to be: the gateway probes each session with an SSH keepalive every
second and closes one that has answered nothing for 15 seconds, and a peer that keeps its TCP
connection alive while ignoring channel opens is evicted after two timed-out opens.

**Mixed versions are safe in both directions.** The heartbeat write itself is bounded
(10 seconds, `BORE_CTRL_HEARTBEAT_SEND_TIMEOUT_MS`). A *new* client talking to a server old
enough not to read the control substream would otherwise fill that substream's flow-control
window and stop serving while still appearing registered; instead the client logs a warning
naming the cause, stands its heartbeat down for the rest of the session and keeps forwarding
traffic on the legacy heartbeat-free path. The remedy in that case is to upgrade the server —
the warning says so explicitly.

## Access logging

Access logs record HTTP requests and raw TCP connections in nginx "combined" format, with
real caller IPs, optional size-based rotation, and **zero bandwidth overhead** (logging taps
in-flight bytes without copying, drops records under disk pressure, never blocks the data
path).

| Flag | Default | Description |
|------|---------|--------------|
| `--webserver-log <DIR>` | off | Write logs to this directory |
| `--webserver-log-max-files <N>` | 4 | Rotated log files retained per target |
| `--webserver-log-max-file-size <MB>` | 100 | File size (MiB) before rotation |

Rotation flags without `--webserver-log` are ignored with a warning.

**File naming and layout:**

- Client-side vhost: `<DIR>/<subdomain>.log`. Client-side public tunnel: `<DIR>/<port>.log`.
- Server-side vhost: `<DIR>/<subdomain>/<subdomain>.<domain>.<tld>.log`. Server-side public
  tunnel: `<DIR>/<port>.log`. The vhost name is the registered label under the configured
  base domain, whatever the request's `Host` looks like (port suffix, letter case): one
  file per subdomain.
- The caller IP is the real one on every vhost frontend, including a vhost served on the
  control port.

**HTTP vs raw/TLS:** HTTP traffic (including keep-alive) is logged per-request in nginx
combined format:

```
IP - - [timestamp] "METHOD PATH HTTP/x.y" status_code bytes "referer" "user-agent"
```

Every request of a connection gets one line, with or without injected headers; `bytes` is
the response body, also when only the end of the connection delimits it. A malformed request
that the server forwarded is logged like any other (control characters are written `\xNN`). A
download cut short shows the bytes sent; a request whose connection ended before any answer has
status `499`. Interim `1xx` answers are not lines of their own. After a `101 Switching
Protocols` the connection is opaque and closes with one connection-level line.

What cannot be read as HTTP (TLS, other protocols, contradictory message framing) is logged at
connection level:

```
IP - - [timestamp] "-" - bytes_received/bytes_sent "-" "raw"
```

For **vhost HTTPS**, the server terminates TLS, so per-request logging works. For a public
`local` tunnel carrying TLS end-to-end, the server sees only ciphertext and can only log at
the connection level — a known limitation.

**Real caller IP:** server-side comes directly from the inbound `accept()` address;
client-side is forwarded from the server via a negotiated readiness header
(backward-compatible).

**Examples:**

```bash
# Public tunnel with logging
bore server --webserver-log /var/log/bore
bore local 8080 --to bore.example.com --port 9000 --webserver-log /tmp/bore-logs
# Server: /var/log/bore/9000.log — Client: /tmp/bore-logs/9000.log

# Vhost with logging
bore server --vhost-config /etc/bore/vhost.yml --webserver-log /var/log/bore
bore vhost 127.0.0.1:3000 --subdomain api --to bore.example.com --webserver-log /tmp/bore-logs
# Server: /var/log/bore/api/api.example.com.log — Client: /tmp/bore-logs/api.log
```

```
# Sample log line (HTTP request to a public tunnel)
203.0.113.45 - - [19/Jun/2026:14:23:01 +0000] "GET /path HTTP/1.1" 200 1024 "-" "Mozilla/5.0"
```

## End-to-end deployment recipes

Each recipe below is a **complete, runnable** server + client(s) combination — the "combinatorial"
walkthrough for anyone deploying from scratch. All secrets in these examples are placeholders;
generate real ones with `openssl rand -hex 24`.

### 1. Simplest — plain TCP, no auth (trusted network / testing only)

```shell
# Server
bore server
# Open on the server firewall: control port 7835/tcp + tunnel range 1024-65535/tcp
# (or narrow it: --min-port 20000 --max-port 20100)

# Client — public tunnel, server picks the port
bore local 8080 --to bore.tld

# Client — public tunnel, fixed port
bore local 8080 --to bore.tld --port 9000

# Secret-tunnel provider (no public port opened)
bore local 8080 --to bore.tld --tcp-secret-id my-web

# Consumer (on any other machine)
bore proxy --to bore.tld --tcp-secret-id my-web --local-proxy-port :5555
```

### 2. Authenticated (`--secret`)

```shell
bore server --secret hunter2

bore local 8080 --to bore.tld --port 9000 --secret hunter2
bore local 8080 --to bore.tld --tcp-secret-id my-web --secret hunter2
bore proxy --to bore.tld --tcp-secret-id my-web --local-proxy-port :5555 --secret hunter2

# Prefer BORE_SECRET over --secret so it never lands in shell history/process list:
export BORE_SECRET=hunter2
bore local 8080 --to bore.tld --port 9000
```

### 3. Clean HTTP addressing on port 80 (still plaintext)

```shell
# Server listens directly on 80 (needs privileges on ports < 1024), or keep 7835
# and forward 80->7835 externally (e.g. Docker `ports: ["80:7835"]`).
sudo bore server --bind-domain bore.tld --control-port 80

bore local 8080 --to http://bore.tld --port 9000
# -> http://bore.tld:9000
```

### 4. TLS/HTTPS (recommended for anything on the public Internet)

```shell
sudo bore server \
  --bind-domain bore.tld --control-port 443 \
  --cert-file /etc/bore/cert.pem --key-file /etc/bore/key.pem \
  --secret hunter2

# Control connection over TLS
bore local 8080 --to https://bore.tld --port 9000 --secret hunter2

# Terminate TLS on the tunnel port too (https/http/raw all work on :9000)
bore local 8080 --to https://bore.tld --port 9000 --secret hunter2 --https

# ...and force HTTP -> HTTPS redirect
bore local 8080 --to https://bore.tld --port 9000 --secret hunter2 --https=redirect

# Self-signed cert: add --insecure on client/proxy
bore local 8080 --to https://bore.tld --port 9000 --secret hunter2 --insecure
```

### 5. Direct UDP path for secret tunnels (`--udp` on all three)

```shell
sudo bore server --secret hunter2 --udp
# Also open the control port in UDP (7835/udp) for the self-hosted STUN fallback.

bore local 8080 --to bore.tld --tcp-secret-id my-web --secret hunter2 --udp
bore proxy --to bore.tld --tcp-secret-id my-web --local-proxy-port :5555 --secret hunter2 --udp
```

### 6. Admin dashboard

```shell
bore server --secret hunter2 --admin-token "$(openssl rand -hex 24)"
# open http://your-server:7835/admin/status and paste the token

bore local 8080 --to bore.tld --port 9000 --secret hunter2 --notes "staging web - node A"
```

### 7. Full production (TLS + secret + UDP + admin)

```shell
sudo bore server \
  --bind-domain bore.tld --control-port 443 \
  --cert-file /etc/bore/cert.pem --key-file /etc/bore/key.pem \
  --secret "$BORE_SECRET" --udp \
  --admin-token "$BORE_ADMIN_TOKEN" \
  --min-port 20000 --max-port 20100
# Firewall: 443/tcp + 443/udp (STUN responder on the control port) + 20000-20100/tcp

bore local 8080 --to https://bore.tld --tcp-secret-id my-web \
  --secret "$BORE_SECRET" --udp --notes "internal app - node A" --auto-reconnect

bore local 8080 --to https://bore.tld --port 20001 --secret "$BORE_SECRET" \
  --https=redirect --basic-auth "admin:$WEB_PASS" --notes "protected public dashboard" \
  --auto-reconnect

bore proxy --to https://bore.tld --tcp-secret-id my-web --local-proxy-port 127.0.0.1:5555 \
  --secret "$BORE_SECRET" --udp --notes "office consumer" --auto-reconnect
```

### 8. High-concurrency public/secret tunnel (`--carriers`)

```shell
bore server --secret hunter2 --max-carriers 16

bore local 8080 --to bore.tld --port 9000 --secret hunter2 --carriers 8 --auto-reconnect
# -> http://bore.tld:9000 — flows spread across the 8 carriers

bore server --secret hunter2 --udp --max-carriers 16
bore local 8080 --to bore.tld --tcp-secret-id app --secret hunter2 --carriers 8 --udp --auto-reconnect
bore proxy --to bore.tld --tcp-secret-id app --secret hunter2 --local-proxy-port :5555 --carriers 8 --udp --auto-reconnect
```

### 9. Non-HTTP raw TCP service (e.g. SSH) over a public tunnel

```shell
bore server --secret hunter2
bore local 22 --to bore.tld --port 22000 --secret hunter2 --auto-reconnect

ssh -p 22000 user@bore.tld
```

`--basic-auth` doesn't protect non-HTTP traffic (passed through unchanged) and a
server-speaks-first service (SSH sends its banner first) simply times out behind it: rely on
`--secret` server-side and/or a **secret** tunnel to restrict access.

### 10. SSH ingress gateway, end-to-end (no `bore` binary on the client)

```shell
sudo bore server \
  --control-port 443 --cert-file /etc/bore/cert.pem --key-file /etc/bore/key.pem \
  --vhost-base-domain bore.tld \
  --ssh-gateway --ssh-host-key-file /etc/bore/ssh/host_key.pem \
  --ssh-jump-base-domain ssh.bore.tld \
  --ssh-authorized-keys-dir /etc/bore/ssh/authorized_keys.d \
  --admin-token "$(openssl rand -hex 24)"

# Client machine (only needs OpenSSH):
ssh -T -p 443 -R vhost/myapp:0:localhost:8080 bore.tld

# VM SSH provider (native bore path):
bore sshjhost localhost:22 --subdomain vm-test-01 \
  --to https://bore.tld --secret "$BORE_SECRET" --auto-reconnect

# Operator (gateway account key file is named authorized_keys.d/fabio):
ssh -J fabio@bore.tld:443 ubuntu@vm-test-01.ssh.bore.tld
```

See [SSH jump hosts](#ssh-jump-hosts) and [SSH ingress gateway](#ssh-ingress-gateway) above
for every mode, parameters, `autossh`/systemd templates, and troubleshooting.

### 11. VPN site-to-site, encrypted relay + direct QUIC fallback path

```shell
bore server --secret S3cret --vpn --vpn-pool 10.99.0.0/16 --udp --bind-addr 0.0.0.0

sudo bore vpn listen --to bore.example.com --secret S3cret --id s2s \
  --advertise 192.168.50.0/24
sudo bore vpn connect --to bore.example.com --secret S3cret --id s2s \
  --advertise 192.168.60.0/24
```

See [VPN](#vpn--point-to-point-l3-tunnel) above for host↔host and site↔host topologies, hub
mode, and NAT'd overlapping subnets.

### 12. Browser-to-browser transfer room over HTTPS

The browser surface is same-origin and rides the control port, so the only new requirement
is that the control port is the one the browser reaches, over TLS:

```shell
# On the server (443 needs the capability or root, like the recipes above)
sudo bore server --secret S3cret \
  --control-port 443 --bind-domain files.example.com \
  --cert-file /etc/bore/cert.pem --key-file /etc/bore/key.pem \
  --web-transfer-base-url https://files.example.com \
  --web-transfer-relay-rate 52428800

# Anywhere — hold a room and print its link
bore transfer web --to https://files.example.com --secret S3cret --open
```

Docker Compose, with the same two values:

```yaml
services:
  bore:
    image: ghcr.io/manprint/bore:latest
    command: >
      server --secret ${BORE_SECRET}
      --control-port 443 --bind-domain files.example.com
      --cert-file /etc/bore/cert.pem --key-file /etc/bore/key.pem
      --web-transfer-base-url https://files.example.com
    ports: ["443:443"]
    volumes: ["/etc/bore:/etc/bore:ro"]
    ulimits: { nofile: { soft: 65536, hard: 65536 } }
```

The service needs **no writable volume and no extra port**: it stores no payload, so the
only mount above is the read-only certificate directory, and the container runs with a
read-only root filesystem (`read_only: true`, or `docker run --read-only`) exactly as it
is tested. The commented `BORE_WEB_TRANSFER_*` block in
[`docker/docker-compose.server.yml`](docker/docker-compose.server.yml) lists every
capacity variable with its shipped default; without `BORE_WEB_TRANSFER_BASE_URL` the
feature stays off and the rest of the server is unaffected.

Nothing above configures the direct path: two browsers that can reach each other use a
WebRTC DataChannel and the bytes never enter this server, while a pair that cannot falls
back to the relay bounded by `--web-transfer-relay-rate`. On a closed network with no
route to a public STUN server, add `--web-transfer-no-stun` so the browsers stop waiting
for one and use host candidates.

Share the printed link — fragment included — only with the people who may join; `Ctrl+C`
ends the room. See
[Browser-to-browser transfer](#browser-to-browser-transfer-bore-transfer-web) for the flags,
the browser flow and the troubleshooting table.

## Protocol

There is a _control port_, `7835` by default (configurable with `--control-port`). The
client opens a single connection to it — plain TCP, or TLS when reached via `https://` — and
[multiplexes](https://github.com/hashicorp/yamux/blob/master/spec.md) everything over that
one connection. At initialization, the client opens a control stream and sends a "Hello"
message asking to proxy a selected remote port. The server responds with an acknowledgement
and begins listening for external TCP connections.

Whenever the server obtains a connection on the remote port, it opens a new multiplexed
stream to the client over the existing connection, and proxies the external connection over
it. This avoids a fresh TCP (and authentication) handshake per proxied connection. The number
of concurrently proxied connections per client is bounded by `--max-conns`.

With `--carriers N` (public tunnels), the client opens `N` connections instead of one: after
the "Hello" the server returns a `CarrierToken`, the client opens `N-1` more connections that
present it (`JoinCarrier`), and the server round-robins each external connection's
multiplexed stream across the pool. The server clamps `N` to `--max-carriers`.

Secret tunnels reuse the same machinery without a public port. A provider (`bore local
--tcp-secret-id`) registers its connection under the id; a consumer (`bore proxy`) opens a
stream per local connection, and the server relays each one to the provider over a freshly
opened stream — splicing the two multiplexed streams together internally.

When a tunnel sets `--https`, the server inspects the first bytes of each connection on the
tunnel port: a TLS `ClientHello` is terminated with the server's certificate (and the
decrypted stream forwarded), a plain HTTP request is redirected to `https://` if
`--https=redirect` is set, and anything else is forwarded as raw TCP.

The SSH ingress gateway demuxes the same control port by peeking the ClientHello ALPN
(`ssh` vs. browser/native-client ALPNs) or, absent ALPN, by a short silence-then-`SSH-`
timeout — see [SSH ingress gateway](#ssh-ingress-gateway) for the full demux story. The
browser surface of [`bore transfer web`](#browser-to-browser-transfer-bore-transfer-web)
is on the HTTP side of that same demux, so `--ssh-gateway` and `--web-transfer-base-url`
run together on one port with no extra configuration.

## Authentication

On a custom deployment of `bore server`, you can optionally require a _secret_ to prevent the
server from being used by others. The client verifies possession of the secret once, when
establishing the connection, by answering a random challenge in the form of an HMAC code.
(This secret is only used for the initial handshake, and no further traffic is encrypted by
default — use `--cert-file`/`--key-file` for that.)

```shell
# on the server
bore server --secret my_secret_string

# on the client
bore local <LOCAL_PORT> --to <TO> --secret my_secret_string
```

If a secret is not present in the arguments, `bore` will also attempt to read from the
`BORE_SECRET` environment variable.

The SSH ingress gateway replaces this with SSH's own authentication (public keys or Argon2id
passwords) and host-key pinning. Jump operations additionally bind the SSH username to the
matching credential label; existing gateway modes remain username-agnostic. See
[SSH jump hosts](#ssh-jump-hosts) and [SSH ingress gateway](#ssh-ingress-gateway).

## Troubleshooting

| Symptom | Likely cause | Fix |
|---------|--------------|-----|
| `connection closed before authentication — wrong --to scheme?` | `--to host:port` (plain) against a TLS server | Use `https://host[:port]`. |
| The same, with the right address | `control.yml` of the server's [firewall](#firewall-and-waf) does not let this machine in: it closes before saying anything | Look at the events of `control` in the dashboard, and add the address to its `allow`. |
| Client connects but the tunnel doesn't respond from outside | Tunnel port not open on the server's firewall | Open the `--min-port..--max-port` range (or the chosen `--port`). |
| `https://bore.tld` won't connect | The control port isn't 443 | Start the server with `--control-port 443`, forward `443->7835`, or use `https://bore.tld:7835`. |
| Certificate error on a self-signed cert | Cert not trusted | Add `--insecure` on client/proxy. |
| Direct UDP path never comes up, always relay | NAT/firewall, STUN unreachable, `--udp` missing on one side | Run `bore test-udp` on both; ensure `--udp` on server, provider, and proxy, and open `control-port/udp`. See [`docs/nat/NAT_TRAVERSAL.md`](docs/nat/NAT_TRAVERSAL.md). |
| `/admin/status` doesn't respond | `--admin-token` unset or < 32 chars, or wrong port/scheme | Set a token ≥ 32 chars; use the right scheme (`http`/`https`) and control port. |
| Admin token rejected by the page | Wrong token | Re-enter the exact value passed to `--admin-token`. |
| `--carriers N` doesn't seem to open N connections | Server's `--max-carriers` is lower (applies to public tunnels and providers) | Raise `--max-carriers` on the server. The consumer (`bore proxy`) opens its own, not capped by the server. |
| `--carriers` doesn't speed up a single download | One flow uses one carrier (the pool helps concurrency, not a single stream) | Raise the TCP buffer ceilings on the sending side; for a lossy client see the next row. [Host tuning for bandwidth](#host-tuning-for-bandwidth). |
| One download to a Wi-Fi/4G client stops around 30 MB/s, the same on the relay and with `--udp`, while uploads are fine | The server's TCP congestion controller (`cubic`) halves its window on every loss of the client's last mile | Set `net.ipv4.tcp_congestion_control=bbr` for the server (compose `sysctls:` or host `/etc/sysctl.d`). Measured 31.4 → 57.6 MB/s. Nothing to change on the downloading client. [Host tuning for bandwidth](#host-tuning-for-bandwidth). |
| A `--udp` provider on Wi-Fi uploads slower than the relay | `--udp-memory-budget` divided by `--max-carriers` gave the server a small stream window (the startup warning names it) | Keep `budget / --max-carriers` ≥ 128 MiB, or lower `--max-carriers`. Measured 51.2 → 67.8 MB/s from 4 to 8 MiB. [Details](#udp-memory-budget-on-wi-fi). |
| `tcp-secret-id '<id>' already in use` | A provider with that id already exists | An id has one provider at a time: pick a different id or stop the existing provider (multiple **consumers** are fine). |
| Basic-auth credentials travel in the clear | Tunnel/control not encrypted | Use a TLS server and `--https` on the public tunnel. |
| Connections refused under load | `--max-conns` reached | Raise `--max-conns` (server and/or provider). |
| Tunnel down for minutes after a network drop or an IP change, then comes back on its own | Client or server older than the liveness change: a silently dead connection lived until the kernel gave up (~15 min) and the server kept the old subdomain/port/id meanwhile | Upgrade the server **and** the clients, and run the clients with `--auto-reconnect`; every mode is then back within a few seconds of the network returning, and about 15-20 s after an instant IP change (the 15 s are the time it takes to tell a dead connection from a quiet one). For OpenSSH clients use `ServerAliveInterval=2 ServerAliveCountMax=7` under autossh. See [Connection liveness and outage recovery](#connection-liveness-and-outage-recovery). |
| SSH gateway issues | — | See [Troubleshooting the SSH gateway](#troubleshooting-the-ssh-gateway) above. |
| Browser-to-browser room issues (`Link incompleto`, `Room non disponibile`, quota, relay busy) | — | See [Troubleshooting a room](#troubleshooting-a-room). |

*For NAT/firewall theory, see [`docs/nat/NAT_TRAVERSAL.md`](docs/nat/NAT_TRAVERSAL.md).*

## Acknowledgements

Forked from [ekzhang/bore](https://github.com/ekzhang/bore), created by Eric Zhang
([@ekzhang1](https://twitter.com/ekzhang1)). Licensed under the MIT license.

The author would like to thank the contributors and maintainers of the
[Tokio](https://tokio.rs/) project for making it possible to write ergonomic and efficient
network services in Rust.
