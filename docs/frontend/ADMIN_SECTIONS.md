# Admin Dashboard — Tunnel / Secret / SSH Jump / Vhost Sections

## Purpose

Public, Secret and Vhost share a unified column layout and logic. The "Tunnels" section has been renamed "Public" for clarity (route slug `#/tunnels` unchanged for back-compat). Vhost is structurally identical to Public, with Subdomain replacing Port and vhost-only fields isolated in dedicated columns. These three sections display SSH transport visibility (`transport` badge and `identity` field). SSH Jump is intentionally separate: one logical alias row, sanitized ownership, path and carrier state.

## Column Layout

| Section  | Columns |
|----------|---------|
| **Tunnels** | Port \| Peer \| Client Version \| Flags \| Connections \| Uptime \| TX \| RX \| Notes (modal also: Local target, Max-conns) |
| **Secret** | **Grouped by `secret_id` into cards** (mirrors VPN). Each card has a Provider block and a Consumer block; rows: Peer \| Client Version \| Local \| Flags \| Connections \| Uptime \| TX \| RX \| Notes |
| **SSH Jump** | Hostname \| Port \| Provider \| Peer \| Client Version \| Path \| Connections \| Carriers \| Uptime \| Relay TX \| Relay RX \| Notes (modal: local target, limits, direct counters) |
| **Vhost** | Subdomain \| Peer \| Client Version \| Flags \| Connections \| Uptime \| TX \| RX \| Notes \| Path \| Headers (modal also: Local target, Total Connections Over UDP) |

Every row is clickable and opens a detail modal listing all fields—a catch-all for vhost-only data (direct_pool, request/response header pairs) and any field without a dedicated column.

`direct_stream_opens` appears only in the modal, as **Total Connections Over UDP**. It is a running total since the client registered and never goes down, so as a Vhost table column ("Direct Opens") it read as a connection leak on idle tunnels. **Connections** is the live figure and **Path** says which transport is in use.

### Client Version column

Every section shows which build each client runs, next to the peer it describes. The VPN
cards carry it as a `Client Version:` line on each side and as a column of the hub peer
roster; the detail modal folds it into one row placed right under `Peer`.

**Data.** Two fields on every row view (`TunnelView`, `SecretView`, `VhostView`,
`SshJumpView`, `VpnLinkView`, `VpnPeerView`):

| Field | Value |
|---|---|
| `client_version` | `string \| null`. A bore client sends `FULL_VERSION` (`<semver> - <branch> - <sha8>`) in its registering message (`TunnelOptions`, `HelloSecret`, `ConnectSecret`, `HelloVhost`, `HelloSshJump`, `HelloVpn`, `ConnectVpn`); an SSH-gateway row carries the client's SSH identification string (`Session::remote_sshid()`). `null` = not reported (a client that predates the field). |
| `client_version_status` | `same` \| `different-build` \| `older` \| `newer` \| `ssh` \| `unknown` — computed by the SERVER (`admin::client_version_status`) against its own `FULL_VERSION`, SemVer 2.0.0 precedence. `ssh` for every `transport = ssh` row; `unknown` when nothing was reported or the string does not parse. |

**Rendering.** One rule and one renderer in `src/admin_ui/ui.js`, used by every surface —
a section must not format the version itself:

- `clientVersionInfo(entry)` — pure; returns `{ state, main, build, tag, title }`.
- `versionCell(entry, { inline })` — the element. Stacked by default (version + tag, build
  beneath) to keep the table column narrow; `inline: true` for cards and the modal.

| Reported | Prominent | Muted line | Tag |
|---|---|---|---|
| `1.4.2 - dev - 17b9091c`, status `same` | `1.4.2` | `dev · 17b9091c` | — |
| …status `older` / `newer` | `1.3.9` | `main · 0a1b2c3d` | `older` (warning) / `newer` (primary) |
| …status `different-build` | `1.4.2` | `feature/x · 89abcdef` | `other build` (default) |
| `SSH-2.0-OpenSSH_9.6p1 Ubuntu-3ubuntu13.5` | `OpenSSH_9.6p1` | `SSH-2.0 · Ubuntu-3ubuntu13.5` | — (never ordered against a bore version) |
| `null` | `—` | *not reported* | — |

The server's own build gets NO tag: in a healthy fleet the column is quiet and only the
exceptions carry colour. The muted line is capped at `10rem` with an ellipsis in tables
(a branch name or an SSH comment can be long); the tooltip and the modal show the full
string. All text goes through `textContent` — the value is client-declared.

**Layout budget.** The table gutter went from `1rem` to `0.625rem` when the column was
added, so that Vhost (12 columns) still fits a 1440px window and Public a 1280px one with
no horizontal scrollbar, as they did before. Adding another column means re-measuring that.

Tests: `test/admin_ui/client-version.test.js` (rule, renderer, every surface),
`admin::tests::client_version_*`, `shared::client_version_is_additive_on_every_registering_message`,
`tests/admin_test.rs::t_client_version_reported_end_to_end`.

### Secret grouping (flag-parity)

The Secret section groups entries by `--tcp-secret-id` into one card each
(`src/admin_ui/panels/secret.js`, mirroring `panels/vpn.js`). Provider rows show
the local target `local_host:local_port`; consumer rows show `--local-proxy-port`.
Both roles now surface every applicable flag because the consumer wire message
(`ConnectSecret`) and provider message (`HelloSecret`) carry them — see the
flag table below and `docs/frontend/ADMIN_FLAG_PARITY_PLAN.md`.

## Flags

All three sections use a single shared helper `flagBadges(entry)` in `src/admin_ui/ui.js` for consistency. Badges are shown when the flag is set:

| Flag | Public | Secret | Vhost | Badge |
|------|--------|--------|-------|-------|
| transport | ✓ | ✓ | ✓ | SSH (when transport='ssh') |
| identity | ✓ | ✓ | ✓ | (shown in detail modal; SSH identity string) |
| https | ✓ | — | — | HTTPS |
| force_https | ✓ | — | — | Force-HTTPS |
| tls | — | — | ✓ | TLS |
| basic_auth | ✓ | ✓ | ✓ | Basic Auth |
| udp | ✓ | ✓ | ✓ | UDP |
| carriers > 1 | ✓ | ✓ | ✓ | x{N} carriers |
| max_conns | ✓ | ✓ | — | max:{N} |
| auto_reconnect | ✓ | ✓ | ✓ | Auto-reconnect |
| webserver_log | ✓ | ✓ (provider) | ✓ | Weblog |
| upnp | — | ✓ | — | UPnP |
| try_port_prediction | — | ✓ | — | Port-Pred |
| stun_server | — | ✓ | — | stun:{host} |
| nat_udp_preferred_port > 0 | — | ✓ | — | NAT:{port} |

Non-badge display fields surfaced in the modal: `local_host`/`local_port`
(provider local target), `local_proxy_port` (consumer), `max_conns`,
`nat_udp_release_timeout`, `stun_server`. Holepunch flags (`upnp`,
`try_port_prediction`, `nat_udp_*`, `stun_server`) are **secret-tunnel only** —
public tunnels warn-and-ignore them (D4), so they never appear in the Tunnels
section. Secret tunnels have no public port, so `https`/`force_https` do not apply.

## Data Sources

**Public & Secret:** Serialized from the admin registry (`EntryView` → `TunnelView`/`SecretView` in `src/admin_views.rs`). As of Phase 6, both include `transport` (enum: Bore|Ssh) and `identity` (Option<String>).

**Vhost:** Serialized from `VhostEntry` (in `src/vhost.rs`), which is now self-sufficient: carries peer, since, notes, basic_auth, udp, auto_reconnect, webserver_log, and as of Phase 6, `transport` and `identity`. Per-subdomain TX/RX counters are incremented in `relay_vhost` and require no admin-registry join.

**SSH Jump:** `/admin/api/v1/ssh-jump` joins the `Role::SshJumpHost` admin row with
the live `SshJumpRegistry` alias. Shared atomics make active connections and relay bytes
exact. Phase 4 adds live direct carrier count, successful direct stream opens, warm-TCP
fallbacks and separate direct byte counters. The view omits classic username, credential
identity, secrets and key material by contract.
Phase 5 production acceptance uses these counters as proof: UDP-blocked sessions increase
fallbacks, restored reachability replenishes direct carriers, and the next ProxyJump
increments direct opens without creating another logical row.

## Known Gap

SSH Jump, VPN and Config have separate panels (`ssh-jump.js`, `vpn.js`, `config.js`) and are **not** part of the Public/Secret/Vhost parity refactor.
