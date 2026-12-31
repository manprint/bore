/**
 * The detail of a tunnel, for the modal: what the API says of it, by topic and in
 * words, each value only where it means something. A field that is not known here
 * is never lost: it ends up in `Other`, under its own name.
 */

import { badge, fmtBytes, fmtDuration, pathBadge, shieldBadges, versionCell, badgeCell } from './ui.js';
import { node, number, text } from './firewall/pieces.js';
import { headersTable } from './headers.js';
import { detailRows } from './modal.js';

const yesNo = (value) => badge(value ? 'Yes' : 'No', value ? 'success' : 'default');
/** A value with a line of explanation under it. */
const told = (value, about) => node('div', '', value, node('div', 'modal-hint', about));

/**
 * How each field is shown: its label and `show(entry)`, which gives nothing where
 * there is nothing to say. `uses`: the fields of the API it tells about.
 */
const ROWS = {
    // Who
    peer: { label: 'Peer', show: (e) => e.peer },
    version: {
        label: 'Client Version', uses: ['client_version', 'client_version_status'],
        show: (e) => versionCell(e, { inline: true }),
    },
    program: {
        label: 'Opened With', uses: ['transport', 'provider_type'],
        show: (e) => ((e.transport ?? e.provider_type) === 'ssh' ? 'a plain ssh command' : 'the bore program'),
    },
    identity: { label: 'SSH Identity', show: (e) => e.identity },
    uptime: { label: 'Connected For', uses: ['uptime_secs'], show: (e) => fmtDuration(e.uptime_secs) },
    reconnect: { label: 'Auto Reconnect', uses: ['auto_reconnect'], show: (e) => yesNo(e.auto_reconnect) },
    notes: { label: 'Notes', show: (e) => e.notes },
    // What it exposes
    port: { label: 'Public Port', uses: ['public_port'], show: (e) => e.public_port },
    secret: { label: 'Secret Id', uses: ['secret_id'], show: (e) => e.secret_id },
    hostname: { label: 'Hostname', show: (e) => e.hostname },
    sshPort: { label: 'SSH Port', uses: ['ssh_port'], show: (e) => e.ssh_port },
    leadsTo: {
        label: 'Leads To', uses: ['local_host', 'local_port'],
        show: (e) => (e.local_port && e.local_host !== '<ssh-client>'
            ? told(`${e.local_host ?? 'localhost'}:${e.local_port}`, 'as the client sees it')
            : (e.transport ?? e.provider_type) === 'ssh' && 'chosen in the ssh command: the server is not told'),
    },
    proxyPort: {
        label: 'Listens On', uses: ['local_proxy_port'],
        show: (e) => e.local_proxy_port && told(String(e.local_proxy_port), 'a port of the machine of the client'),
    },
    // Who gets in, and how
    https: { label: 'HTTPS', uses: ['https'], show: (e) => yesNo(e.https) },
    forceHttps: { label: 'http:// Sent To https://', uses: ['force_https'], show: (e) => yesNo(e.force_https) },
    tls: { label: 'HTTPS', uses: ['tls'], show: (e) => yesNo(e.tls) },
    basicAuth: { label: 'Asks For A Password', uses: ['basic_auth'], show: (e) => yesNo(e.basic_auth) },
    weblog: { label: 'Access Log', uses: ['webserver_log'], show: (e) => yesNo(e.webserver_log) },
    maxConns: { label: 'Most Connections', uses: ['max_conns'], show: (e) => e.max_conns && number(e.max_conns) },
    firewall: {
        label: 'Firewall Rules', uses: ['firewall', 'firewall_state'],
        show: (e) => e.firewall && node('span', '', badgeCell(shieldBadges(e)), text(` ${e.firewall}`)),
    },
    // How the data travels
    path: {
        label: 'Path In Use', uses: ['current_path', 'path_reason'],
        show: (e) => e.current_path && (e.path_reason ? told(pathBadge(e), e.path_reason) : pathBadge(e)),
    },
    // A provider has none: it is of who uses it.
    paths: {
        label: 'Path In Use', uses: ['current_path', 'path_reason', 'direct_fallbacks', 'local_proxy_port'],
        show: () => 'each consumer has its own',
    },
    udp: { label: 'Asked For UDP', uses: ['udp', 'udp_requested'], show: (e) => yesNo(e.udp ?? e.udp_requested) },
    carriers: {
        label: 'Carriers', uses: ['carriers', 'carrier_target', 'requested_carriers', 'effective_carriers'],
        show: (e) => {
            const [now, wanted] = [e.effective_carriers ?? e.carriers, e.requested_carriers ?? e.carrier_target];
            if (!now) return null;
            const count = wanted && wanted !== now ? `${now}, ${wanted} wanted` : `${now}`;
            return told(count, 'TCP connections between this client and the server');
        },
    },
    direct: {
        label: 'UDP Connections Open', uses: ['direct_pool', 'direct_carriers', 'udp_active'],
        show: (e) => (e.udp ?? e.udp_requested) && String(e.direct_pool ?? e.direct_carriers ?? 0),
    },
    opens: {
        label: 'Total Connections Over UDP', uses: ['direct_stream_opens'],
        show: (e) => (e.udp ?? e.udp_requested)
            && told(number(e.direct_stream_opens), 'of visitors, since this client connected'),
    },
    fallbacks: {
        label: 'Fallbacks To TCP', uses: ['direct_fallbacks'],
        show: (e) => (e.udp ?? e.udp_requested)
            && told(number(e.direct_fallbacks), 'wanted UDP and went over TCP: they worked all the same'),
    },
    natPort: { label: 'NAT UDP Preferred Port', uses: ['nat_udp_preferred_port'], show: (e) => e.nat_udp_preferred_port },
    natRelease: {
        label: 'Tries That Port Again', uses: ['nat_udp_release_timeout'],
        show: (e) => e.nat_udp_preferred_port && e.nat_udp_release_timeout
            && `after ${fmtDuration(e.nat_udp_release_timeout)}, when a router has changed it`,
    },
    stun: { label: 'STUN Server', uses: ['stun_server'], show: (e) => e.stun_server },
    upnp: { label: 'UPnP', show: (e) => e.udp && yesNo(e.upnp) },
    prediction: { label: 'Port Prediction', uses: ['try_port_prediction'], show: (e) => e.udp && yesNo(e.try_port_prediction) },
    // How much
    active: {
        label: 'Connections Open Now', uses: ['active', 'active_connections'],
        show: (e) => number(e.active ?? e.active_connections),
    },
    sent: {
        label: 'Sent To Visitors', uses: ['relay_tx_bytes', 'direct_tx_bytes'],
        show: (e) => bytes(e, 'relay_tx_bytes', 'direct_tx_bytes'),
    },
    received: {
        label: 'Received From Visitors', uses: ['relay_rx_bytes', 'direct_rx_bytes'],
        show: (e) => bytes(e, 'relay_rx_bytes', 'direct_rx_bytes'),
    },
};

function bytes(entry, relay, direct) {
    const [viaTcp, viaUdp] = [entry[relay] ?? 0, entry[direct] ?? 0];
    const all = fmtBytes(viaTcp + viaUdp);
    return viaUdp ? told(all, `${fmtBytes(viaUdp)} over UDP`) : all;
}

const WHO = ['peer', 'version', 'program', 'identity', 'uptime', 'reconnect', 'notes'];
const TRAFFIC = ['active', 'sent', 'received'];
const NAT = ['natPort', 'natRelease', 'stun', 'upnp', 'prediction'];

/** Not for the reader: numbers of the server, or fields of another section. */
const NOT_SHOWN = new Set(['id', 'role', 'subdomain', 'overlay', 'vpn_direct', 'request_headers', 'response_headers']);

const PLANS = {
    public: [
        ['Client', WHO],
        ['Tunnel', ['port', 'leadsTo', 'https', 'forceHttps', 'basicAuth', 'weblog', 'maxConns', 'firewall']],
        ['Path', ['path', 'udp', 'direct', 'opens', 'fallbacks', 'carriers']],
        ['Traffic', TRAFFIC],
    ],
    provider: [
        ['Client', WHO],
        ['Tunnel', ['secret', 'leadsTo', 'basicAuth', 'weblog', 'maxConns', 'firewall']],
        ['Path', ['paths', 'udp', 'carriers', ...NAT]],
        ['Traffic Through The Server', TRAFFIC],
    ],
    consumer: [
        ['Client', WHO],
        ['Tunnel', ['secret', 'proxyPort', 'firewall']],
        ['Path', ['path', 'udp', 'fallbacks', 'carriers', ...NAT]],
        ['Traffic Through The Server', TRAFFIC],
    ],
    jump: [
        ['Client', WHO],
        ['Jump Host', ['hostname', 'sshPort', 'leadsTo', 'maxConns', 'firewall']],
        ['Path', ['path', 'udp', 'direct', 'opens', 'fallbacks', 'carriers']],
        ['Traffic', TRAFFIC],
    ],
    vhost: [
        ['Client', WHO],
        ['Site', ['leadsTo', 'tls', 'basicAuth', 'weblog', 'firewall']],
        ['Path', ['path', 'udp', 'direct', 'opens', 'fallbacks', 'carriers']],
        ['Traffic', TRAFFIC],
    ],
};

/** The rows for `openModal`. `kind`: one of `PLANS`. */
export function tunnelDetail(kind, entry) {
    const told = new Set(NOT_SHOWN);
    const rows = [];
    for (const [heading, keys] of PLANS[kind]) {
        const group = [];
        for (const key of keys) {
            const { label, uses = [key], show } = ROWS[key];
            uses.forEach((field) => told.add(field));
            if (uses.every((field) => entry[field] === undefined)) continue;
            const value = show(entry);
            // A zero that means something is written, and arrives here as text.
            if (!value) continue;
            group.push({ label, value });
        }
        if (group.length > 0) rows.push({ heading }, ...group);
    }
    if (kind === 'vhost') {
        ['request_header_pairs', 'response_header_pairs'].forEach((field) => told.add(field));
        rows.push(
            { heading: 'Headers Added To Requests, For The Site' },
            { block: headersTable(entry.request_header_pairs, 'the visitor') },
            { heading: 'Headers Added To Answers, For The Visitor' },
            { block: headersTable(entry.response_header_pairs, 'the site') },
        );
    }
    const rest = Object.entries(entry).filter(([field, value]) => (
        !told.has(field) && !field.startsWith('_') && value !== null && value !== undefined));
    // Known fields that this kind of tunnel has no words for.
    const isEmpty = (value) => value === false || value === 0 || value === '' || value.length === 0;
    const other = rest.filter(([, value]) => !isEmpty(value));
    if (other.length > 0) rows.push({ heading: 'Other' }, ...detailRows(Object.fromEntries(other)));
    return rows;
}
