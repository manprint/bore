/**
 * Config panel: how the server was started (sanitized), by topic, each setting with
 * its option and what it is for. A setting that has no words here is still shown,
 * under `Other`.
 */

import { badge, fmtBytes, fmtDuration } from '../ui.js';
import { headerLines } from '../headers.js';
import { many, number } from '../firewall/pieces.js';

// ─── How a value is written ──────────────────────────────────────────────────

const count = (value) => number(value);
/** `0` is no limit, not a limit of zero. */
const limit = (value) => (value === 0 ? 'no limit' : number(value));
const bytes = (value) => fmtBytes(value).replace('.00', '');
const seconds = (value) => fmtDuration(value);
const millis = (value) => `${number(value / 1000)} s`;
/** `8MiB`, as the server writes it. */
const size = (value) => String(value).replace(/(\d)([KMGT]iB)$/, '$1 $2');
const socket = (value) => (value === null ? 'auto (OS default)' : fmtMiB(value));

/** Byte count as MiB: 12582912 is `12 MiB`, 13107200 `12.5 MiB`. */
function fmtMiB(value) {
    const mib = value / (1024 * 1024);
    return `${Number.isInteger(mib) ? mib : mib.toFixed(2).replace(/\.?0+$/, '')} MiB`;
}

/**
 * A header map, one line for each. An empty one reads `none`: "no headers" is not
 * "the server does not say" (F-6).
 */
function headers(map, cell) {
    const pairs = Object.entries(map ?? {});
    if (pairs.length === 0) return 'none';
    return stacked(cell, headerLines(pairs, 'config-subvalue'));
}

/** Who may take which name, one line for each. */
function reservations(list, cell) {
    if (!Array.isArray(list) || list.length === 0) return 'none';
    return stacked(cell, list.map((one) => {
        const sizes = [one.headers, one.response_headers].map((map) => Object.keys(map ?? {}).length);
        return line(`${one.subdomain} \u2192 ${one.client_id}${one.keyed ? ', with a key' : ''} (${sizes[0]} req / ${sizes[1]} resp headers)`);
    }));
}

/** The four settings of the fast links, one line for each. */
function fastLink(view, cell) {
    if (!view) return 'off';
    return stacked(cell, [
        `at https://${view.host}`,
        `an upload waits ${fmtDuration(view.wait_timeout_seconds)} for someone to download it (--fast-link-transfer-wait-timeout)`,
        `${many(view.max_active, 'upload')} at the same time (--fast-link-transfer-max-active)`,
        `${bytes(view.replay_window_bytes)} kept in memory for each, to restart a download that broke at the beginning`,
    ].map(line));
}

function line(text) {
    const el = document.createElement('div');
    el.className = 'config-subvalue';
    el.textContent = text;
    return el;
}

function stacked(cell, lines) {
    cell.className = 'config-value config-value-stack';
    lines.forEach((one) => cell.appendChild(one));
    return null;
}

// ─── The settings ────────────────────────────────────────────────────────────

/**
 * `key: [label, option, what it is for, how it is written]`. `on`: the key that says
 * whether the service of the section is there: when it is not, the rest is not told.
 */
const SECTIONS = [
    { title: 'Server', rows: {
        server_version: ['Server Version', '', 'The build that is running: version, branch and commit.'],
        bind_domain: ['Public Name', '--bind-domain', 'The name clients use for this server.'],
        control_port: ['Control Port', '--control-port', 'Where clients connect, and this dashboard answers.'],
        bind_addr: ['Control Address', '--bind-addr', 'The address the control port listens on. 0.0.0.0 is all of them.'],
        tls: ['TLS On The Control Port', '--cert-file', 'Clients and this dashboard talk over an encrypted connection.'],
        control_hsts: ['HSTS', '--control-hsts', 'Tells browsers to use only https:// for this dashboard.'],
    } },
    { title: 'Limits', rows: {
        max_conns: ['Connections', '--max-conns', 'At the same time, on the whole server. Beyond it new ones are turned away.', count],
        max_conns_per_tunnel: ['Connections Per Tunnel', '--max-conns-per-tunnel', 'So that a single vhost or public tunnel cannot take all of them.', limit],
        max_conns_per_ip: ['Connections Per Address', '--max-conns-per-ip', 'So that a single visitor cannot take all of them.', limit],
        max_carriers: ['Carriers Per Tunnel', '--max-carriers', 'Parallel connections a client may open to the server for one tunnel.', count],
        proxy_buffer_size: ['Copy Buffer', 'BORE_PROXY_BUFFER_SIZE', 'Memory used to pass on data, for each connection and direction.', size],
    } },
    { title: 'Public Tunnels', rows: {
        port_range: ['Port Range', '--min-port, --max-port', 'The ports that may be given to public tunnels.'],
        bind_tunnels: ['Address', '--bind-tunnels', 'Where those ports are open. 0.0.0.0 is all the addresses of this machine.'],
    } },
    { title: 'Direct UDP Path', on: 'udp', rows: {
        udp: ['Direct UDP Path', '--udp', 'Tunnels started with --udp may use it, instead of TCP through the server.'],
        udp_direct_slots: ['Places In The Memory Budget', '--udp-memory-budget', 'UDP connections that fit in it. The next ones go over TCP.', (value) => (value === null ? 'no budget set' : count(value))],
        udp_stream_receive_window: ['Window Of A Transfer', '--udp-stream-receive-window', 'How much one transfer may have on its way: the larger, the faster on far links.', size],
        udp_connection_receive_window: ['Window Of A Connection', '--udp-connection-receive-window', 'The same, for all the transfers of a connection together.', size],
        udp_send_window: ['Send Window', '--udp-send-window', 'What may be sent before the other side confirms it.', size],
        udp_socket_send_buffer: ['Socket Send Buffer', '--udp-socket-send-buffer', 'Asked of the operating system, for sending.', socket],
        udp_socket_recv_buffer: ['Socket Receive Buffer', '--udp-socket-recv-buffer', 'Asked of the operating system, for receiving.', socket],
        udp_max_streams: ['Transfers Per Connection', '--udp-max-streams', 'At the same time, in one UDP connection.', count],
        direct_quic_keepalive_ms: ['Sign Of Life Every', 'BORE_DIRECT_QUIC_KEEPALIVE_MS', 'So that routers keep the path open, and a dead one is noticed.', millis],
        direct_quic_idle_ms: ['Given Up After', 'BORE_DIRECT_QUIC_IDLE_MS', 'Without a sign of life for this long, the path is dropped and TCP takes its place.', millis],
        stun_alt_port: ['Second STUN Port', '--stun-alt-port', 'Helps clients find out how their router behaves.', (value) => (value === 0 ? 'any free one' : String(value))],
    } },
    { title: 'Vhosts', on: 'vhost_enabled', rows: {
        vhost_enabled: ['Vhosts', '--vhost-base-domain', 'Sites under a name of their own.'],
        vhost_base_domain: ['Base Domain', '--vhost-base-domain', 'A site is a name under it.'],
        vhost_mode: ['Mode', '--vhost-mode', 'Whether sites answer over http, https or both. redirect-https sends http to https.'],
        vhost_http_port: ['HTTP Port', '--vhost-http-port', 'Sites over http://. It may be the control port, which then serves both.'],
        vhost_https_port: ['HTTPS Port', '--vhost-https-port', 'Sites over https://. It may be the control port, which then serves both.'],
        vhost_quic_port: ['UDP Port', '--vhost-quic-port', 'The direct path of vhosts, public tunnels and jump hosts.'],
        vhost_config: ['File', '--vhost-config', 'Read again by itself when it changes.'],
        vhost_cert_file: ['Certificate', '--vhost-cert-file', 'The one visitors see.'],
        vhost_default_request_headers: ['Vhost Default Request Headers', 'default_headers', 'Added to what every site receives.', headers],
        vhost_default_response_headers: ['Vhost Default Response Headers', 'default_response_headers', 'Added to what visitors of every site receive.', headers],
        vhost_reservations: ['Vhost Reservations', 'reservations', 'Names that only one client may take, each with headers of its own.', reservations],
    } },
    { title: 'SSH Gateway', on: 'ssh_gateway', rows: {
        ssh_gateway: ['SSH Gateway', '--ssh-gateway', 'Tunnels opened with a plain ssh command.'],
        ssh_port: ['SSH Port', '--ssh-port', 'A port of its own. Without it SSH answers on the control port.'],
        ssh_advertise_address: ['Advertise Address', '--ssh-advertise-address', 'The name written in the commands that clients are shown.'],
        ssh_advertise_port: ['Advertise Port', '--ssh-advertise-port', 'The port written in those commands.'],
        ssh_auth_pubkey: ['Public-Key Auth', '--ssh-authorized-keys-dir', 'Clients may log in with a key.'],
        ssh_auth_password: ['Password Auth', '--ssh-passwords-file', 'Clients may log in with a password.'],
        ssh_banner: ['Banner', '--ssh-banner', 'A text shown before the login.'],
        ssh_host_key_file: ['Host Key File', '--ssh-host-key-file', 'How clients recognise this server. If it changes, ssh warns them.'],
        ssh_jump_enabled: ['Jump Hosts Enabled', '--ssh-jump-base-domain', 'Machines reached with ssh -J through this server.'],
        ssh_jump_base_domain: ['Jump Base Domain', '--ssh-jump-base-domain', 'A machine is a name under it.'],
        ssh_jump_classic_auth_required: ['Jump Classic Auth Required', '', 'Whoever jumps must also log in to the gateway.'],
        ssh_jump_direct_quic_port: ['Jump Direct QUIC Port', '--vhost-quic-port', 'UDP: the direct path of jump hosts.'],
    } },
    { title: 'VPN', on: 'vpn_enabled', rows: {
        vpn_enabled: ['VPN', '--vpn', 'Private networks between machines.'],
        vpn_pool: ['Addresses', '--vpn-pool', 'Given to the links that do not choose their own.'],
        vpn_max_links: ['Links', '--vpn-max-links', 'At the same time.', count],
        vpn_hub_prefix: ['Size Of A Hub', '--vpn-hub-prefix', 'The network each hub takes from the addresses above: /24 is up to 253 clients.', (value) => `/${value}`],
        vpn_punch_timeout: ['Direct Path Within', '', 'How long the two sides wait for each other when they try UDP.', seconds],
    } },
    { title: 'Fast Links', rows: {
        fast_link: ['Fast Links', '--fast-link-transfer', 'One upload with curl, one download with a link: nothing is stored.', fastLink],
    } },
    { title: 'Web Transfer', on: 'web_transfer_enabled', rows: {
        web_transfer_enabled: ['Web Transfer', '--web-transfer-base-url', 'Files exchanged between browsers.'],
        web_transfer_base_origin: ['Address', '--web-transfer-base-url', 'Where the page is.'],
        web_transfer_max_rooms: ['Rooms', '--web-transfer-max-rooms', 'At the same time.', count],
        web_transfer_max_peers: ['Browsers', '--web-transfer-max-peers', 'In all the rooms.', count],
        web_transfer_max_peers_per_room: ['Browsers Per Room', '--web-transfer-max-peers-per-room', 'In one room.', count],
        web_transfer_max_offers_per_peer: ['Offers Per Browser', '--web-transfer-max-offers-per-peer', 'Files or folders one browser may offer.', count],
        web_transfer_max_entries_per_offer: ['Files Per Offer', '--web-transfer-max-entries-per-offer', 'In one folder offered, those inside its folders included.', count],
        web_transfer_max_offer_bytes: ['Size Of An Offer', '--web-transfer-max-offer-bytes', 'All its files together.', bytes],
        web_transfer_max_transfers_per_peer: ['Transfers Per Browser', '--web-transfer-max-transfers-per-peer', 'At the same time.', count],
        web_transfer_max_relays: ['Transfers Through The Server', '--web-transfer-max-relays', 'For browsers that cannot reach each other: how many at the same time.', count],
        web_transfer_relay_rate_bytes_per_second: ['Speed Of Those', '--web-transfer-relay-rate', 'For each room.', (value) => (value === 0 ? 'no limit' : `${bytes(value)}/s`)],
        web_transfer_owner_grace_seconds: ['Room Kept For', '--web-transfer-owner-grace', 'After its owner has gone, in case they come back.', seconds],
        web_transfer_max_metadata_per_room: ['Lists Of Files Per Room', '--web-transfer-max-metadata-per-room', 'Memory for names and sizes, never for the files.', bytes],
        web_transfer_max_metadata_total: ['Lists Of Files In All', '--web-transfer-max-metadata-total', 'The same, for all the rooms.', bytes],
        web_transfer_stun_count: ['STUN Servers', '--web-transfer-stun', 'Given to browsers, to find a way to each other.', count],
    } },
];

// ─── The page ────────────────────────────────────────────────────────────────

function cell(className, text) {
    const el = document.createElement('div');
    el.className = className;
    if (text !== undefined) el.textContent = text;
    return el;
}

function row(key, value, [label, option, about, format] = [key, '', '']) {
    const el = cell('config-row');
    const keyEl = cell('config-key', label);
    if (option) keyEl.appendChild(cell('config-option', option));
    const valEl = cell('config-value');
    // `null` is told by those that know what it means; for the others it is nothing.
    const isTold = value !== null || [socket, headers, reservations, fastLink].includes(format) || key === 'udp_direct_slots';
    if (!isTold) {
        valEl.textContent = '\u2014';
    } else if (format) {
        const text = format(value, valEl);
        if (text !== null) valEl.textContent = text;
    } else if (typeof value === 'boolean') {
        valEl.appendChild(badge(value ? 'Yes' : 'No', value ? 'success' : 'default'));
    } else {
        valEl.textContent = typeof value === 'object' ? JSON.stringify(value) : String(value);
    }
    [keyEl, valEl, cell('config-about', about)].forEach((part) => el.appendChild(part));
    return el;
}

export default {
    id: 'config',
    title: 'Configuration',
    about: 'How this server was started. Read only: under each name is the option that sets it, and a change needs a restart. Only the vhost file is read again by itself.',
    route: 'config',
    endpoint: '/admin/api/v1/config',
    refreshMs: 0, // no polling

    async render(el, data) {
        if (!data || typeof data !== 'object') {
            el.innerHTML = '<p class="empty-state">No configuration data</p>';
            return;
        }

        const container = cell('config-container');
        const known = new Set();
        const section = (title, rows) => {
            if (rows.length === 0) return;
            container.appendChild(cell('config-header', title));
            rows.forEach((one) => container.appendChild(one));
        };
        for (const { title, on, rows } of SECTIONS) {
            const keys = Object.keys(rows);
            keys.forEach((key) => known.add(key));
            const isOff = data[on] === false;
            const shown = keys.filter((key) => data[key] !== undefined && (!isOff || key === on));
            section(title, shown.map((key) => row(key, data[key], rows[key])));
        }
        const others = Object.keys(data).filter((key) => !known.has(key)).sort();
        section('Other', others.map((key) => row(key, data[key])));

        el.appendChild(container);
    },
};

/** The settings that have their words, for the test that compares them with the server. */
export const KNOWN = SECTIONS.flatMap(({ rows }) => Object.keys(rows));
