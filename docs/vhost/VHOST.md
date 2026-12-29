# VHOST — Subdomain Reverse Proxy

`bore vhost` adds a subdomain-routed HTTP(S) reverse proxy to the bore server. All
subdomains share ports 80 and 443; the server reads the `Host` header and routes
each connection to the registered local service.

---

## Quick start

```shell
# 1. Create a vhost.yml on the server
cat > /etc/bore/vhost.yml <<'EOF'
base_domain: bore.mydomain.com
mode: auto
cert_file: /etc/bore/wildcard.crt
key_file:  /etc/bore/wildcard.key
reservations:
  - subdomain: myapp
    client_id: my-id
EOF

# 2. Start the server
bore server --vhost-config /etc/bore/vhost.yml

# 3. On the client machine
bore vhost 127.0.0.1:8080 --subdomain myapp --id my-id --to bore.mydomain.com
# → https://myapp.bore.mydomain.com
```

---

## `vhost.yml` reference

```yaml
# Required. Base domain for the vhost frontend.
base_domain: bore.mydomain.com

# Frontend mode. Default: auto.
#   http           — HTTP only (port 80). No cert required.
#   https          — HTTPS only (port 443). Cert required.
#   both           — HTTP + HTTPS. Cert required.
#   redirect-https — HTTP redirects (308) to HTTPS. Cert required.
#   auto           — 'http' when no cert, 'both' when cert present.
mode: auto

# HTTP frontend port. Default: 80.
http_port: 80

# HTTPS frontend port. Default: 443.
https_port: 443

# TLS certificate chain (PEM). Required for https/both/redirect-https modes.
# Use a wildcard certificate covering *.bore.mydomain.com and bore.mydomain.com.
# cert_file: /path/to/fullchain.pem
# key_file:  /path/to/privkey.pem

# Proxies in front of bore, as addresses or networks. Only they may say who the
# visitor is (X-Forwarded-*, X-Real-IP, Forwarded). Default: none.
# trusted_proxies: [10.0.0.0/8, "2001:db8::/32"]

# Set X-Forwarded-For, X-Forwarded-Proto, X-Forwarded-Host and X-Real-IP. Default: true.
# forwarded_headers: true

# Default request headers injected on every routed request.
# default_headers:
#   X-App-Env: production

# Default response headers injected on every routed response (every response of
# a keep-alive connection). Use this for browser-visible security headers. A header
# here replaces the application's; with a leading `?` it is added only if missing.
# default_response_headers:
#   Strict-Transport-Security: max-age=31536000; includeSubDomains
#   "?X-Frame-Options": SAMEORIGIN
#   "?Content-Security-Policy": "object-src 'self'; base-uri 'self'; frame-ancestors 'self'"

# Static subdomain reservations. An unlisted subdomain is accepted if free.
# If a subdomain is listed, only the matching client_id may register it.
reservations:
  - subdomain: myapp          # DNS label, e.g. myapp.bore.mydomain.com
    client_id: my-client-id  # must match --id on the bore vhost command
    # key: "a-long-random-secret"  # optional: native providers must prove it
    headers:                  # per-subdomain request headers override default_headers
      X-App-Name: myapp
    response_headers:         # per-subdomain response headers override default_response_headers
      X-Frame-Options: SAMEORIGIN
```

---

## Frontend modes

| Mode | HTTP (80) | HTTPS (443) | Cert required |
|---|---|---|---|
| `http` | serves | — | no |
| `https` | — | serves | yes |
| `both` | serves | serves | yes |
| `redirect-https` | 308 → https | serves | yes |
| `auto` | serves | serves if cert present | no |

The server hard-errors at startup if `https`/`both`/`redirect-https` is set but no cert
is configured. It never silently downgrades the mode.

---

## Header injection

Headers are merged at registration time:

1. `default_headers` from the config root apply to every routed request head.
2. Per-reservation `headers` override `default_headers` (same key → reservation wins).
3. `default_response_headers` from the config root apply to every routed response head.
4. Per-reservation `response_headers` override `default_response_headers`.
   In any of the four maps a name with a leading `?` is a default: it is added only when the
   message carries no header of that name. Without it, the configured header replaces the
   message's own. `X-A` and `?X-A` are the same header for the merge.

Every connection goes through the same relay, with or without configured headers: only heads
are parsed, bodies are forwarded as they were read, so multi-GB transfers run at full speed.

### Response headers: every response

Every **final** response head of a connection is rewritten, keep-alive included (`src/http_inject.rs`).
To find the next head the server follows the framing of each response (`Content-Length`,
chunked, the bodiless `HEAD`/`204`/`304`) and the request methods going the other way.
Bodies are not copied or re-framed. Interim `1xx` responses pass through; after a `101` or
a successful `CONNECT` the connection is opaque. When the framing cannot be told for
certain (contradictory `Content-Length`/`Transfer-Encoding`, a head over 64 KiB), the rest of
the responses is forwarded untouched, without the headers. A head whose lines end with a bare LF
(CGI scripts, small devices) is rewritten with CRLF.

### Requests: every one is checked and rewritten

Since 1.7.0 (`src/http_requests.rs`). Before, only the first request of a connection was
looked at, and the following ones reached the application with any `Host`.

- **The site.** `Host`, and the host of an absolute target, must be the name the connection
  was routed by (letter case and port are free). Otherwise `421`.
- **One reading only.** A request that two servers could delimit or route differently is
  refused with `400`: missing or repeated `Host`; contradictory, repeated or misspelled
  `Content-Length` / `Transfer-Encoding`; both together; a chunked HTTP/1.0 request; folded
  lines. A head over 64 KiB gets `431`.
- **The visitor's identity.** `Forwarded`, `X-Real-IP` and every `X-Forwarded-*` sent by a
  visitor are dropped, then `X-Forwarded-For`, `X-Forwarded-Proto`, `X-Forwarded-Host` and
  `X-Real-IP` are set. From an address in `trusted_proxies` they are kept instead: the
  proxy's address is appended to `X-Forwarded-For`, and the other three are added only if missing.
  Configured headers of the same name win. `forwarded_headers: false` stops setting them, not
  dropping them.
- **Injected headers** replace every spelling of the visitor's own copy (letter case, `_` for
  `-`, as CGI and WSGI read them); a CR inside a line becomes a space.
- `Upgrade: h2c` is removed: requests over clear-text HTTP/2 could not be checked. What
  follows any other upgrade request waits for the answer, and is opaque only after `101`.

A refused request never reaches the application; the ones before it are answered first, then
the connection is closed.

### Time limits

| Situation | Limit |
|---|---|
| Only the visitor can move the connection on (idle keep-alive, half-sent request) | 5 min |
| The visitor does not read its response | 5 min without a byte taken |
| The application has closed, the visitor has not | 10 s |
| The application is slow to answer, sends events, or the connection is a WebSocket | none |

The limits stop a visitor from holding its place under `--max-conns*` for ever; how many
places it can take at once is what `--max-conns-per-ip` and `--max-conns-per-tunnel` decide.

---

## WebSocket support

`bore vhost` supports standard WebSocket upgrades over **HTTP/1.1**:

- `ws://` over the plain HTTP frontend
- `wss://` over the HTTPS frontend
- both the normal TCP relay path and `bore vhost --udp`

The upgrade request is checked and rewritten like any other. After the upstream returns
`101 Switching Protocols`, WebSocket frames flow as an opaque byte stream.

What is covered:

- browser/client -> server over HTTP or HTTPS
- server -> provider over relay TCP
- server -> provider over vhost QUIC (`--udp`)
- text, binary, ping/pong, and close frames

Important caveats:

- The browser-facing side stays **HTTP/TLS to the server** even when `--udp` is enabled.
  Only the server->provider hop switches to QUIC.
- Request-header injection applies only to the **first request head** on the connection,
  which is where a normal WebSocket upgrade happens. After the `101` nothing is rewritten.
- bore does **not** claim support for WebSocket over HTTP/2 extended CONNECT
  (`RFC 8441`). The supported path is the classic HTTP/1.1 `Upgrade: websocket` flow.
- If the vhost UDP direct path drops while a WebSocket is already open, that in-flight
  connection drops like any other live stream. New connections fall back automatically
  to the TCP relay.

The WebSocket paths are covered by end-to-end tests for HTTP relay, HTTPS relay, and
vhost UDP.

---

## DNS prerequisite

Point both a wildcard and an apex record at your server:

```
*.bore.mydomain.com  →  <server-public-IP>
  bore.mydomain.com  →  <server-public-IP>
```

---

## TLS: wildcard certificate

Obtain a wildcard certificate for `*.bore.mydomain.com` (e.g. via Let's Encrypt with
the DNS-01 challenge). The same certificate serves every subdomain — no SNI-based
multi-certificate selection is needed (or supported; that is future work).

---

## Deployment topology (which port serves vhost)

The vhost reverse proxy can be reached two ways. Pick one.

### A) Unified single port (recommended for one public IP)

When vhost is enabled, the **control port itself also serves vhost**: after TLS
termination it inspects each connection — the bore protocol (tunnels) and the admin
page work as before, and an HTTP request whose `Host` is `<sub>.<base-domain>` is
routed to that provider. So a single public `443` serves tunnels + admin + every
subdomain, and clients keep using the default `https://<base-domain>`.

Requirements:
- Expose the control port on 443 (`-p 443:7835`, or run the server with
  `--control-port 443`).
- `BORE_CERT_FILE` / `--secret`'s TLS cert must be a **wildcard** covering
  `*.<base-domain>` **and** the apex `<base-domain>`, since browsers TLS-handshake
  against the control-port certificate for `app.<base-domain>`.
- Set `BORE_VHOST_BASE_DOMAIN` (no separate frontend ports needed).

This is the topology a single-IP Docker host wants; it is exactly what the unified
control port was built for.

### B) Dedicated frontend ports

Keep the control port on its own port (e.g. 7835) and let vhost bind standalone
HTTP/HTTPS frontend listeners on `BORE_VHOST_HTTP_PORT` / `BORE_VHOST_HTTPS_PORT`
(default 80 / 443). Publish those ports. Clients then connect to the control port
explicitly (`--to <host>:7835`). Use this when 443 must stay reserved for the raw
bore protocol, or to serve plain HTTP on 80. The frontend HTTPS listener uses
`BORE_VHOST_CERT_FILE` (also a wildcard cert).

> Do **not** map host `443` to the control port *and* also publish a `443:443`
> vhost frontend — only one service can own a host port. In topology A the control
> port does both jobs; in topology B the frontend port does the HTTP job.

---

## Hot reload (zero downtime)

The server polls `vhost.yml`, `cert_file`, and `key_file` every 2 seconds. When an
mtime change is detected:

- **Config changed:** yaml is re-parsed and the in-memory config is atomically swapped.
  In-flight connections keep their captured `Arc`; new registrations see the new rules.
  On parse failure, the old config is kept and an error is logged (no crash, no downtime).
- **Cert/key changed:** a new `TlsAcceptor` is built and atomically swapped. New
  connections see the new certificate; in-flight TLS streams are unaffected. This fires
  both when the file *contents* change (mtime) **and** when the config repoints
  `cert_file`/`key_file` to a different path. The control port follows its own
  `--cert-file`/`--key-file` in the same way, so a vhost served on it (unified port, or 443
  redirected to it) gets a renewed certificate without a restart too.

**Restart required for `mode` and ports.** The frontend listener set (which of
HTTP/HTTPS is bound, and on which ports) is fixed when the server starts. Changing
`mode`, `http_port`, or `https_port` in `vhost.yml` updates the in-memory config and is
logged with a warning, but the running listeners are **not** rebound — restart `bore
server` to apply. (Example: starting with `mode: auto` and no cert binds HTTP only; adding
a cert later reloads the TLS material but does not start an HTTPS listener until restart.)

---

## `bore vhost` CLI flags

| Flag | Env var | Default | Description |
|---|---|---|---|
| `<TARGET>` | — | — | Local `host:port` (`127.0.0.1:8080`, `localhost:8080`, `:8080`, `[::1]:8080`) |
| `--subdomain` | `BORE_VHOST_SUBDOMAIN` | — | Subdomain label to register |
| `--id` | `BORE_VHOST_ID` | — | Client id for reservation matching |
| `--to` | `BORE_SERVER` | `https://brp.0912345.xyz` | bore server address |
| `--secret` | `BORE_SECRET` | — | Server authentication secret |
| `--insecure` | `BORE_INSECURE` | false | Skip TLS cert verification |
| `--https[=off\|on\|redirect]` | `BORE_HTTPS` | inherit `--vhost-mode` | Per-subdomain HTTPS policy (bare = `on`): `off` = HTTP only, no redirect (opt out of a global `redirect-https`); `on` = served over HTTPS via the server wildcard cert; `redirect` = 308 HTTP→HTTPS for this subdomain. Overrides the server default but falls back to HTTP with a warning if the server has no vhost cert. See the caveat below and the applicability matrix. |
| `--carriers N` | `BORE_CARRIERS` | 1 | Parallel relay TCP connections (see note below) |
| `--udp` | `BORE_VHOST_UDP` | false | Try a QUIC direct path for the server→provider hop; fall back silently to TCP relay |
| `--basic-auth user:pass` | — | — | Reports Basic auth to admin page (display only) |
| `--notes TEXT` | `BORE_NOTES` | — | Free-form note on the admin page |
| `--auto-reconnect` | `BORE_AUTO_RECONNECT` | false | Reconnect with backoff on disconnect |

---

## Server-side vhost flags

These flags extend `bore server`:

| Flag | Env var | Default | Description |
|---|---|---|---|
| `--vhost-config <path>` | `BORE_VHOST_CONFIG` | — | Path to `vhost.yml` (optional) |
| `--vhost-base-domain <d>` | `BORE_VHOST_BASE_DOMAIN` | — | Base domain; enables vhost without a file |
| `--vhost-http-port N` | `BORE_VHOST_HTTP_PORT` | (from config / 80) | Override `http_port` |
| `--vhost-https-port N` | `BORE_VHOST_HTTPS_PORT` | (from config / 443) | Override `https_port` |
| `--vhost-quic-port N` | `BORE_VHOST_QUIC_PORT` | (active vhost frontend port, UDP) | UDP port for the vhost QUIC direct path |
| `--vhost-mode <mode>` | `BORE_VHOST_MODE` | (from config / auto) | Override `mode` |
| `--vhost-cert-file <path>` | `BORE_VHOST_CERT_FILE` | (from config) | Override `cert_file` |
| `--vhost-key-file <path>` | `BORE_VHOST_KEY_FILE` | (from config) | Override `key_file` |

**The vhost frontend is enabled by either `--vhost-config` *or* `--vhost-base-domain`.**
A config file is only needed for `reservations` and `default_headers`; everything else
(base domain, mode, ports, cert/key) is fully env-configurable, so a Docker/compose
deployment needs no mounted file for the common case:

```bash
bore server \
  --vhost-base-domain bore.mydomain.com \
  --vhost-cert-file /certs/fullchain.pem \
  --vhost-key-file  /certs/privkey.pem
# or purely via env: BORE_VHOST_BASE_DOMAIN, BORE_VHOST_CERT_FILE, BORE_VHOST_KEY_FILE, ...
```

When both a file and flags/env are set, the flags/env **override** the file's
`base_domain`, ports, `mode`, and cert/key (yaml defaults: `http_port` 80, `https_port`
443, `mode` auto). The `vhost.yml` is still hot-reloaded; env/flag overrides are applied
once at startup.

---

## UDP / QUIC data path

`bore vhost --udp` opportunistically upgrades only the **server→provider** data hop
from yamux-over-TCP to **native QUIC streams**. The browser-facing side is unchanged:

```text
browser -- TCP/TLS --> bore server -- QUIC (optional) --> bore vhost provider -- TCP --> local app
```

What it does:

| Scenario | Effect |
|---|---|
| Many concurrent requests through one provider | Better throughput and tail latency: each proxied request gets its own QUIC bidi stream |
| Lossy / high-RTT provider uplink | Usually better than one yamux-over-TCP carrier because QUIC avoids the single TCP congestion window / HOL issue |
| Server FD pressure | Lower: one QUIC connection can carry many proxied requests |
| Single clean bulk flow | Usually little to no gain over tuned TCP |
| Browser RTT baseline | No change; the browser still talks plain HTTP/TLS to the server |
| Server bandwidth offload | No change; the server still relays every byte |

Important constraints:

- The **server stays in the data path**. This is not the peer-to-peer secret-tunnel `--udp` mode.
- There is **no STUN or hole-punching** for vhost UDP. The provider dials the server's public UDP port directly.
- The endpoint is shared with public-tunnel and native SSH-jump direct paths. Bare
  vhost labels, `port:<N>` and `jump:<alias>` are disjoint authenticated key
  namespaces feeding separate pools; the server still binds only one socket.
- If UDP is blocked or the QUIC path drops, bore **falls back automatically and silently** to the existing TCP carrier relay.
- `--carriers` still matters for the TCP fallback path; QUIC is only used when the direct server→provider hop is up.

### Firewall / port requirements

If you enable any server-direct vhost, public or native SSH-jump path, open the
shared UDP port on the server:

- `BORE_VHOST_QUIC_PORT` / `--vhost-quic-port`
- default: the active vhost frontend port on **UDP**: `https_port` when the resolved mode serves HTTPS, otherwise `http_port`
- distinct from the secret-tunnel STUN responder on `BORE_CONTROL_PORT/udp`

Examples:

- no cert / `mode: auto|http`: `80/tcp` for HTTP frontend + `80/udp` for vhost QUIC
- dedicated frontend: `443/tcp` for HTTPS frontend + `443/udp` for vhost QUIC
- custom QUIC port: `8443/tcp` for HTTPS frontend + `9443/udp` for vhost QUIC

### Authentication model

The direct QUIC path uses the same self-signed-cert + shared-secret model as the
existing direct UDP stack:

- the server sends a per-session nonce on the authenticated control channel
- server and provider derive the same HMAC token from `nonce + --secret`
- the provider authenticates the QUIC connection with that token before any data streams are trusted

Weak-auth caveat: if the control channel itself is plain TCP and the server has **no**
`--secret`, the vhost QUIC auth is correspondingly weak, exactly like the existing
direct-UDP modes. Use `https://...` control and a shared `--secret` in production.

---

## Throughput: `--carriers`, `--udp`, and buffers

The data path multiplexes every proxied connection over the provider's tunnel.
With the default `--carriers 1`, all concurrent requests share a single TCP
connection's congestion window and are subject to yamux head-of-line blocking.
Raise `--carriers N` on `bore vhost` to spread proxied connections round-robin
across `N` parallel carriers, isolating congestion windows and removing HOL
blocking. `1` preserves the single-connection path byte-for-byte.

`--carriers` sizes **both** transports:

- **TCP relay:** `N` parallel TCP carrier connections, capped by the server's
  `--max-carriers`.
- **`--udp` direct path:** the provider opens `N` parallel **QUIC connections**;
  the server pools them and round-robins proxied requests across them, so
  per-connection AEAD/congestion work parallelizes across cores instead of
  funneling through a single QUIC connection (capped at 32 per subdomain).

> **One transfer = one connection.** Carriers parallelize *across* concurrent
> proxied connections, never *within* one. A single large file fetched over a
> single HTTP connection rides exactly one carrier/QUIC stream and is bounded by
> single-stream throughput no matter how high `--carriers` is. To saturate a link
> with one file, split it across many connections (e.g. `aria2c -x16`, ranged
> requests) — or use `bore transfer --parallel N` for native multi-stream file
> transfer.

### Proxy copy buffer: `BORE_PROXY_BUFFER_SIZE`

Each relay hop copies bytes through a per-direction buffer (default **256 KiB**,
tuned for large files on high-latency links). Override it with the
`BORE_PROXY_BUFFER_SIZE` environment variable (raw bytes or a
`KB`/`MB`/`GB`/`KiB`/`MiB`/`GiB` suffix), clamped to `[4 KiB, 16 MiB]`:

- Set it on the **server** to size the relay-side buffers (server↔provider and
  server↔visitor copies, shared with public and secret tunnels).
- Set it on the **`bore vhost` provider** to size that side's local-service splice.

```bash
# server: 1 MiB relay buffers
BORE_PROXY_BUFFER_SIZE=1MiB bore server --vhost-base-domain bore.example.com ...
# provider: match it for the local splice
BORE_PROXY_BUFFER_SIZE=1MiB bore vhost 127.0.0.1:8383 --subdomain upload --id up-1 ...
```

A larger buffer trades memory (≈ `size × 2 directions × concurrent connections`)
for fewer wakeups on high-throughput, high-latency paths. It does **not** raise
single-stream throughput on a low-latency link — see the one-transfer note above.

The variable is read once into a `OnceLock` and logged only at `trace`, so the
resolved value is published as **`proxy_buffer_size`** on
`GET /admin/api/v1/config` (derived on every read, never a startup literal).
Check it there rather than inferring it from the environment.

### Direct-path QUIC liveness: `BORE_DIRECT_QUIC_KEEPALIVE_MS` / `BORE_DIRECT_QUIC_IDLE_MS`

A `--udp` direct connection is kept alive with a keep-alive ping every **3 s**
and declared dead after **10 s** idle. Both are overridable in milliseconds:

```bash
# faster detection of a vanished UDP path, at one ping per second per quiet connection
BORE_DIRECT_QUIC_KEEPALIVE_MS=1000 BORE_DIRECT_QUIC_IDLE_MS=4000 bore server --udp ...
```

**Why an operator would touch this.** The fallback from QUIC direct to the warm
TCP relay is transparent and costs ~12 ms — but only from the *second* request
onward. The first request issued after UDP stops working is lost, because with
the peer silent both `open_bi` and the `STREAM_READY` write succeed locally (no
round trip is needed for either), so the request is already committed to that
stream and waits for the connection itself to time out. That wait is exactly the
idle timeout. Lowering it shortens the loss window proportionally; raising it
widens it.

Bounds and the one policy rule:

- Idle timeout clamped to `[1 s, 600 s]`, keep-alive to a `200 ms` floor.
- The resolved pair always satisfies `max_idle >= 3 × keepalive`, so two
  consecutive lost pings never kill a healthy connection. If the requested pair
  does not, the **keep-alive is tightened** (never the idle timeout relaxed —
  the operator asked for faster detection) and a `warn!` reports the pair
  actually installed.
- Both resolved values are published as `direct_quic_keepalive_ms` and
  `direct_quic_idle_ms` on `GET /admin/api/v1/config`. Read them there: because
  the resolver can tighten the keep-alive, the environment is not authoritative.

Cost of a shorter idle timeout is a spuriously torn-down direct connection on a
path with heavy sustained loss; the connection then falls back to the warm relay,
which on a clean path is the faster transport anyway (see the table below).

### Measured: TCP vs `--udp` (single `curl`, 1 GiB)

| Direction | Transport | Throughput |
|---|---|---:|
| Upload, fast link | **TCP relay** | ~110 MB/s (saturates) |
| Upload, fast link | **`--udp` QUIC** | ~53 MB/s (~half) |
| Download, ~600 Mbps link | TCP / `--udp` | ~75 MB/s (both link-capped) |

- A single **TCP** (yamux) stream **saturates the link** — it uses kernel
  segmentation offload (TSO/GSO).
- A single **QUIC** connection is **send-capped at ~50–75 MB/s**: userspace AEAD +
  BBR pacing on one core, no kernel offload. This is a property of userspace QUIC
  (quinn), not a bore bug; `BORE_PROXY_BUFFER_SIZE` does not change it.
- When the link is slower than the QUIC ceiling, TCP and UDP look identical (network
  is the bottleneck). When it is faster, the QUIC per-connection ceiling shows.

**Therefore: for maximum throughput, prefer TCP — omit `--udp`.** The QUIC direct
path is for NAT/firewall traversal and latency, not for higher single-stream
bandwidth. To exceed the per-connection QUIC ceiling, drive **many concurrent
connections** (a parallel client) so the multi-carrier QUIC pool (`--carriers N
--udp`) spreads them across connections/cores; a single `curl` will not benefit.

---

## Reservation semantics

| State | Result |
|---|---|
| Subdomain reserved for this `client_id` | Accepted |
| Subdomain reserved for a different `client_id` | Rejected: `"subdomain 'x' is reserved"` |
| Subdomain not in `reservations` | Accepted if currently free |
| Subdomain already live (another connected client) | Rejected: `"subdomain 'x' in use"` |
| Reservation with `key:`, native provider without it or with a wrong one | Rejected, counted in `auth_failures` |
| Label equal to the server's `--bind-domain` hostname | Rejected, reserved or not |

`client_id` is declared by a native provider, so only `key:` proves it. The SSH gateway
compares `client_id` with the identity of the SSH login, which is already proven, and needs
no key. A key added by a hot reload applies to the next registration; it does not evict a
provider already holding the label.

A subdomain is freed within milliseconds when the client connection drops (RAII drop
guard removes the registry entry synchronously).

---

## MVP limitations and future work

- **Single label only:** nested subdomains (`a.b.bore.mydomain.com`) are rejected.
  Future: allow configurable nesting depth.
- **WebSocket support is HTTP/1.1 Upgrade based.** HTTP/2 extended CONNECT is not
  implemented.
- **SNI-based multi-certificate:** not implemented. All subdomains share one wildcard cert.
  Future: SNI dispatch with per-subdomain certificates.
- **Multi-map per command:** one `--subdomain` per `bore vhost` invocation.
  Future: `--map sub1=host:port --map sub2=host:port`.
- **Vhost QUIC is only the server→provider hop.** The browser-facing side is still
  HTTP/TLS to the server, and the server still relays every byte.
- **Per-client distinct secrets:** reservation identity is by `client_id` string only.
  Future: per-reservation secrets or mTLS.

---

## Parameter applicability matrix

The following table documents which client parameters are applicable to each tunnel type and transport:

| Parameter | `bore local` | `bore vhost` | `bore proxy` / Secret consumer | SSH public | SSH vhost | SSH secret provider |
|---|---|---|---|---|---|---|
| **HTTPS policy** | | | | | | |
| `--https=off\|on\|redirect` | yes | yes | n/a | yes | yes (D10) | n/a (opaque TCP) |
| `--force-https` | yes (deprecated→redirect) | not in CLI (prevented by clap) | n/a | yes (deprecated) | n/a on vhost (warns) | n/a (warns) |
| **HTTP layer** | | | | | | |
| `--basic-auth=USER:PASS` | yes (display-only) | yes | n/a (opaque relay) | yes (public only) | n/a (warns) | n/a (warns) |
| `--webserver-log=DIR` | yes | yes | n/a | yes (public, vhost only) | yes (native vhost only) | n/a (warns) |
| `--max-conns=N` | yes | yes | yes (native secret consumer) | yes | n/a (warns; server-wide cap only) | n/a (warns; no per-tunnel cap) |
| **Data path / transport** | | | | | | |
| `--carriers=N` | yes | yes | yes | transport-only (SSH warns) | transport-only (warns) | transport-only (warns) |
| `--udp` | yes (public: server→client QUIC; secret: p2p hole-punch) | yes (server→provider QUIC) | yes (secret consumer: p2p) | transport-only (warns) | transport-only (warns) | transport-only (warns) |
| `--stun-server=HOST:PORT` | yes (secret only; warns if public) | n/a | yes (secret consumer) | transport-only (warns) | transport-only (warns) | transport-only (warns) |
| `--upnp` | yes (secret only; warns if public) | n/a | yes (secret consumer) | transport-only (warns) | transport-only (warns) | transport-only (warns) |
| `--try-port-prediction` | yes (secret only; warns if public) | n/a | yes (secret consumer) | transport-only (warns) | transport-only (warns) | transport-only (warns) |
| `--nat-udp-preferred-port=PORT` | yes (secret only; warns if public) | n/a | yes (secret consumer) | transport-only (warns) | transport-only (warns) | transport-only (warns) |
| `--auto-reconnect` | yes | yes | yes (consumer) | transport-only (use autossh instead) | transport-only (warns) | transport-only (warns) |
| **Metadata** | | | | | | |
| `--notes=TEXT` | yes | yes | yes | yes | yes | yes |

**Notes on per-tunnel HTTPS:**

- **D10 (vhost `--https=off` caveat):** A vhost request arriving over HTTPS for an `off`-marked subdomain is still **served over HTTPS** (TLS is terminated globally at the frontend before the subdomain is known, and cannot be un-terminated per-subdomain). `off` means "HTTP is served + never force-redirect", not "refuse HTTPS connections". This is an honest limitation of the shared :80/:443 architecture — the public tunnel family (dedicated port per tunnel) does not have this constraint.

- **Transport-only params via SSH:** Parameters marked `transport-only` (`--udp`, `--carriers`, `--stun-server`, `--upnp`, `--try-port-prediction`, `--nat-udp-preferred-port`, `--auto-reconnect`) are native-client features (direct QUIC paths, multi-connection, UDP hole-punching, automatic reconnection). SSH carries only a single TCP relay connection and does not support these. When passed via SSH exec params or environment, they produce an explicit warning message on the session channel (`<param>: not available via SSH ingress; use the native bore client`), never a silent no-op.
