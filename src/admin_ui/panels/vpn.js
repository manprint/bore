/**
 * VPN panel: one card for each link, with its two sides one beside the other; of a
 * hub, the listener and a table of the clients connected to it.
 *
 * The server sees only what goes through it: over the direct path the two sides talk
 * to each other, and neither the traffic nor its amount passes here.
 */

import { badge, badgeCell, fmtBytes, fmtDuration, notesCell, shieldBadges, table, versionCell } from '../ui.js';
import { DEFAULT_REFRESH_MS } from '../poller.js';
import { openModal } from '../modal.js';
import { clickable, hinted, many, node, wide } from '../firewall/pieces.js';

const ROLES = { vpnlistener: 'Listener', vpnconnector: 'Connector' };
const roleOf = (link) => ROLES[link.role] ?? link.role;
const isListener = (link) => link.role === 'vpnlistener';
/** The address alone: how large the network is stands in the detail. */
const addressOf = (link) => String(link.overlay ?? '').split('/')[0];

// ─── In words ────────────────────────────────────────────────────────────────

const isDirect = (link) => (link.path ? link.path === 'direct' : !!link.direct);

/** `isAsked`: one of the two sides was started with `--relay-only`. */
function pathOf(link, isAsked = link.relay_only) {
    if (isDirect(link)) return hinted(badge('direct', 'success'), 'Over UDP, from one side to the other: the server is not in between.');
    return isAsked
        ? hinted(badge('relay', 'default'), 'Through the server, as asked with --relay-only.')
        : hinted(badge('relay', 'warning'), 'Through the server. The direct path does not work now: bore tries it again every 30 seconds.');
}

/** Which of the networks the other side exposes this one installs. */
function routesTaken(link) {
    if (isListener(link) && link.mode === 'hub') return 'none: a hub takes no networks from its clients';
    const policy = link.route_policy;
    if (policy === 'accept-all') return 'all those the other side exposes';
    if (policy === 'refuse-all') return 'none, as asked';
    if (policy) {
        const [, accepted] = policy.match(/accept:(\d+)/) ?? [];
        const [, refused] = policy.match(/refuse:(\d+)/) ?? [];
        return [
            accepted && `only those in its list of ${many(Number(accepted), 'network')}`,
            refused && `not those in its list of ${many(Number(refused), 'refused network')}`,
        ].filter(Boolean).join(', ');
    }
    // A connector takes none unless told so; a listener that says nothing is old.
    return isListener(link) ? 'not reported by this version' : 'none: it was not told to';
}

function mtuOf(link) {
    if (!link.mtu) return null;
    return link.pin_mtu ? `${link.mtu}, fixed` : `${link.mtu} at first, then as the direct path allows`;
}

const exposed = (link) => (link.advertised?.length ? link.advertised.join(', ') : 'nothing: only this machine');

/** The options worth a badge. */
function badgesOf(link) {
    const all = [];
    if (link.relay_only) all.push({ label: 'Relay-Only', kind: 'warning' });
    if (link.pin_mtu) all.push({ label: 'Pin-MTU', kind: 'default' });
    if (link.forward_accept) all.push({ label: 'Forward-Accept', kind: 'primary' });
    if (link.nat_masquerade) all.push({ label: 'NAT-Masquerade', kind: 'primary' });
    if (link.auto_reconnect) all.push({ label: 'Auto-reconnect', kind: 'success' });
    if (link.carriers > 1) all.push({ label: `x${link.carriers} carriers`, kind: 'default' });
    if (link.options?.tun_queues > 1) all.push({ label: `x${link.options.tun_queues} queues`, kind: 'default' });
    if (link.options?.no_route_manage) all.push({ label: 'Routes by hand', kind: 'warning' });
    return [...all, ...shieldBadges(link)];
}

// ─── The detail ──────────────────────────────────────────────────────────────

const yesNo = (value) => badge(value ? 'Yes' : 'No', value ? 'success' : 'default');

/** `path`: what is said of it, for a side that has none of its own. */
function detail(link, path) {
    const { options } = link;
    const rows = [
        { heading: 'Client' },
        { label: 'Peer', value: link.peer },
        { label: 'Client Version', value: versionCell(link, { inline: true }) },
        { label: 'Connected For', value: fmtDuration(link.uptime_secs) },
        options && { label: 'Auto Reconnect', value: yesNo(options.auto_reconnect) },
        link.notes && { label: 'Notes', value: link.notes },
        { heading: 'Network' },
        { label: 'Link Id', value: link.link_id },
        { label: 'Role', value: `${roleOf(link)}${link.mode === 'hub' ? ' of a hub' : ''}` },
        link.max_clients && { label: 'Most Clients', value: String(link.max_clients) },
        // Of the client of a hub the server knows the address alone, and says it as /32.
        { label: 'Address In The VPN', value: link.overlay?.replace(/\/32$/, '') ?? 'given when the other side comes' },
        { label: 'Exposes', value: exposed(link) },
        { label: 'Takes', value: routesTaken(link) },
        { label: 'Forward Accept', value: yesNo(link.forward_accept) },
        { label: 'NAT Masquerade', value: yesNo(link.nat_masquerade) },
        options && { label: 'Routes Managed By', value: options.no_route_manage ? 'hand: --no-route-manage' : 'bore' },
        { label: 'MTU', value: mtuOf(link) },
        options && { label: 'TUN Queues', value: String(options.tun_queues || 1) },
        link.firewall && { label: 'Firewall Rules', value: node('span', '', badgeCell(shieldBadges(link)), ` ${link.firewall}`) },
        { heading: 'Path' },
        { label: 'Path In Use', value: path },
        { label: 'Relay Only', value: yesNo(link.relay_only) },
        { label: 'Carriers', value: String(link.carriers ?? 1) },
        link.nat_udp_port && { label: 'NAT UDP Preferred Port', value: String(link.nat_udp_port) },
        link.nat_udp_port && options?.nat_udp_release_timeout > 0 && {
            label: 'Tries That Port Again', value: `after ${fmtDuration(options.nat_udp_release_timeout)}, when a router has changed it`,
        },
        options?.stun_server && { label: 'STUN Server', value: options.stun_server },
        options && { label: 'UPnP', value: yesNo(options.upnp) },
        options && { label: 'Port Prediction', value: yesNo(options.try_port_prediction) },
        { heading: 'Traffic Through The Server' },
        { label: 'Sent To It', value: fmtBytes(link.relay_tx_bytes) },
        { label: 'Received From It', value: fmtBytes(link.relay_rx_bytes) },
        { block: node('p', 'modal-hint', UNSEEN) },
        !options && { block: node('p', 'modal-hint', 'This client is older than 2.2.0: it does not say all of its options.') },
    ];
    return rows.filter(Boolean);
}

const UNSEEN = 'What goes over the direct path does not pass through the server, and is not counted.';

const open = (link, path) => openModal(`VPN ${link.link_id}: ${roleOf(link).toLowerCase()} ${addressOf(link) || link.peer}`, detail(link, path));

// ─── The cards ───────────────────────────────────────────────────────────────

function fields(...pairs) {
    return node('dl', 'fields', ...pairs.filter(Boolean).flatMap(([label, value]) => [
        node('dt', '', label), node('dd', '', value),
    ]));
}

/** One side. `other`: what the other side exposes, if anything. `path`: a function. */
function side(link, other, path) {
    const badges = badgesOf(link);
    const el = node('div', 'vpn-side',
        node('div', 'vpn-side-head',
            node('span', 'vpn-role', roleOf(link)),
            node('strong', 'vpn-address', addressOf(link) || 'no address yet')),
        fields(
            ['Peer', link.peer],
            ['Client Version', versionCell(link, { inline: true })],
            ['Exposes', exposed(link)],
            other?.length > 0 && ['Takes', routesTaken(link)],
            ['MTU', mtuOf(link) ?? 'N/A'],
            link.nat_udp_port && ['UDP Port', String(link.nat_udp_port)],
            ['Uptime', fmtDuration(link.uptime_secs)],
            link.notes && ['Notes', link.notes],
            badges.length > 0 && ['Flags', badgeCell(badges)],
        ));
    el.setAttribute('tabindex', '0');
    el.addEventListener('click', () => open(link, path()));
    el.addEventListener('keydown', (event) => event.key === 'Enter' && open(link, path()));
    return el;
}

/** The clients of a hub: one line each, there may be many. */
function clients(connectors, hub) {
    const pathOfClient = (link) => pathOf(link, link.relay_only || hub?.relay_only);
    const ids = new Map((hub?.hub_peers ?? []).map((peer) => [addressOf(peer), peer.peer_id]));
    const rows = connectors.map((link) => ({
        '#': String(ids.get(addressOf(link)) ?? ''),
        'Address': addressOf(link),
        'Peer': link.peer,
        'Client Version': versionCell(link),
        'Path': pathOfClient(link),
        'Takes': routesTaken(link),
        'Flags': badgeCell(badgesOf(link)),
        'Uptime': fmtDuration(link.uptime_secs),
        'To It': fmtBytes(link.relay_tx_bytes),
        'From It': fmtBytes(link.relay_rx_bytes),
        'Notes': notesCell(link.notes, 40),
    }));
    const el = table(['#', 'Address', 'Peer', 'Client Version', 'Path', 'Takes', 'Flags', 'Uptime', 'To It', 'From It', 'Notes'], rows);
    return wide(clickable(el, connectors, (link) => open(link, pathOfClient(link))));
}

/** On which path the link is, for the head of its card. */
function state(connectors, isHub, isAsked) {
    if (connectors.length === 0) {
        return hinted(badge(isHub ? 'no client yet' : 'waiting for the other side', 'default'), 'The listener is ready: nobody has connected.');
    }
    if (!isHub) return pathOf(connectors[0], isAsked);
    const direct = connectors.filter(isDirect).length;
    return hinted(
        badge(`${direct} of ${connectors.length} direct`, direct === connectors.length ? 'success' : direct > 0 ? 'primary' : 'warning'),
        'Clients that talk to the hub over UDP, without the server in between.');
}

function trafficOf(connectors) {
    const sum = (field) => connectors.reduce((total, link) => total + (link[field] ?? 0), 0);
    const [toThem, fromThem] = [sum('relay_tx_bytes'), sum('relay_rx_bytes')];
    const who = connectors.length === 1 ? 'the connector' : 'the clients';
    return node('p', 'vpn-traffic',
        `Through the server: ${fmtBytes(toThem)} to ${who}, ${fmtBytes(fromThem)} from ${connectors.length === 1 ? 'it' : 'them'}. `,
        connectors.some(isDirect) && node('span', 'fw-hint', UNSEEN));
}

function card({ key, listeners, connectors }) {
    const all = [...listeners, ...connectors];
    const isHub = all.some((link) => link.mode === 'hub');
    const listener = listeners[0];
    const taken = `${connectors.length} of ${listener?.max_clients ?? '?'} clients`;
    const el = node('div', 'vpn-link-card',
        node('div', 'vpn-link-header',
            node('strong', '', key),
            badge(isHub ? 'hub' : '1:1', 'default'),
            state(connectors, isHub, all.some((link) => link.relay_only)),
            node('span', 'link-summary', isHub && listener ? taken : many(all.length, 'side'))));
    const sides = isHub ? listeners : all;
    const isAsked = all.some((link) => link.relay_only);
    const path = () => {
        if (connectors.length === 0) return 'none: nobody has connected';
        return isHub ? 'each client has its own' : pathOf(connectors[0], isAsked);
    };
    el.appendChild(node('div', 'vpn-link-sides', ...sides.map((link) => (
        side(link, (isListener(link) ? connectors : listeners).flatMap((other) => other.advertised ?? []), path)))));
    if (isHub && connectors.length > 0) el.appendChild(clients(connectors, listener));
    if (connectors.length > 0) el.appendChild(trafficOf(connectors));
    return el;
}

/** The links by their id. A malformed entry stands on its own. */
function grouped(links) {
    const groups = new Map();
    for (const link of links) {
        const key = link.link_id || `#${link.id}`;
        if (!groups.has(key)) groups.set(key, { key, listeners: [], connectors: [] });
        groups.get(key)[isListener(link) ? 'listeners' : 'connectors'].push(link);
    }
    return [...groups.values()].sort((a, b) => a.key.localeCompare(b.key));
}

export default {
    id: 'vpn',
    title: 'VPN',
    about: 'Private networks between two machines or, with a hub, among many: bore vpn listen and bore vpn connect. Click a side for all of its options.',
    route: 'vpn',
    endpoint: '/admin/api/v1/vpn',
    refreshMs: DEFAULT_REFRESH_MS,

    async render(el, data) {
        const links = data?.links ?? [];
        if (links.length === 0) {
            el.innerHTML = '<p class="empty-state">No VPN links active</p>';
            return;
        }
        el.appendChild(node('div', '', ...grouped(links).map(card)));
    },
};
