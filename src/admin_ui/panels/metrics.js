/**
 * Metrics panel: the numbers of the server, by topic, each with what it means and
 * when it is of: now, or since the server started.
 *
 * A number that is 0 is always shown: no free place, or no refusal, is what one
 * comes here to see (P-11). One that is not there, `null` or missing, is of a
 * service that is off, and has no row.
 */

import { fmtBytes, fmtDuration, escapeHtml } from '../ui.js';
import { DEFAULT_REFRESH_MS } from '../poller.js';
import { node, number } from '../firewall/pieces.js';
import { chart } from '../firewall/chart.js';

const NOW = 'now';
const START = 'since start';

const perSecond = (value) => `${fmtBytes(value)}/s`;

/** `[key, label, when, meaning, how it is written]`; `key` may read the whole answer. */
const SECTIONS = [
    { title: 'Server', rows: [
        ['uptime_secs', 'Uptime', '', 'Since the server started. What is marked “since start” began from zero then.', fmtDuration],
        ['mem_rss_bytes', 'Memory', NOW, 'Used by bore alone, not by the other programs of this machine.', fmtBytes],
    ] },
    { title: 'Traffic', about: 'Between this server and visitors. The network card moves about twice as much: each byte also travels to, or from, the client that holds the tunnel.', rows: [
        ['rate_tx_bps', 'Rate TX', NOW, 'Sent to visitors each second: pages, downloads.', perSecond],
        ['rate_rx_bps', 'Rate RX', NOW, 'Received from visitors each second: requests, uploads.', perSecond],
        ['bandwidth_tx_bytes', 'Total TX', START, 'All that was sent to visitors.', fmtBytes],
        ['bandwidth_rx_bytes', 'Total RX', START, 'All that was received from visitors.', fmtBytes],
    ] },
    { title: 'Connections', rows: [
        ['active_connections', 'Active Connections', NOW, 'Of visitors, open in all the tunnels and vhosts. A browser opens several for one page.'],
        [({ conn_slots_used: used, conn_slots_total: all }) => (all ? `${number(used)} of ${number(all)}` : null),
            'Places Taken', NOW, 'Of those of --max-conns. When all are taken, newcomers are turned away. SSH and VPN clients take a place too.', String],
    ] },
    { title: 'Refused', about: 'What the firewall refuses is not here: it has a section of its own.', rows: [
        ['auth_failures', 'Auth Failures', START, 'bore clients with a wrong secret or reservation key. Wrong SSH passwords and dashboard tokens are among the events of the firewall.'],
        ['conn_rejections', 'Conn Rejections', START, 'Turned away because a limit was reached, or because too many were waiting without having sent a request.'],
    ] },
    { title: 'Tunnels', about: 'Who is connected now. Each kind has a section of its own.', rows: [
        ['public_tunnels', 'Public Tunnels', NOW, 'A port of this server that leads to a program of a client.'],
        ['secret_tunnels', 'Secret Tunnels', NOW, 'Reached only by those who know their id. One for each id, however many use it.'],
        ['vhost_domains', 'Vhost Domains', NOW, 'Sites under a name of their own.'],
        ['ssh_jump_hosts', 'Jump Hosts', NOW, 'Machines reached with ssh -J.'],
        ['vpn_links', 'VPN Links', NOW, 'Private networks between machines.'],
        ['ssh_tunnels', 'SSH Tunnels', NOW, 'How many of the above were opened with a plain ssh command.'],
        { subtitle: 'Transport Breakdown', about: 'Connected programs. A secret tunnel or a VPN has one at each end.' },
        ['transport_bore', 'Bore', NOW, 'The bore program.'],
        ['transport_ssh', 'OpenSSH', NOW, 'Plain ssh, through the gateway.'],
    ] },
    { title: 'Direct UDP Path', about: 'With --udp the data goes over UDP, which is quicker on bad links. Where UDP does not work bore uses TCP by itself, and nobody notices.', rows: [
        [({ udp_tunnels: all, udp_tunnels_direct: direct }) => (all === undefined ? null : `${number(direct)} of ${number(all)}`),
            'Tunnels On UDP', NOW, 'Of the tunnels and VPNs that asked for it.', String],
        ['direct_fallbacks', 'Direct Fallbacks', START, 'Connections that wanted UDP and went over TCP. They worked all the same; if this grows fast, UDP is blocked or unsteady somewhere.'],
        ['udp_direct_slots_available', 'Direct Slots Free', NOW, 'UDP connections that still fit in --udp-memory-budget. At 0 the next ones use TCP.'],
        [({ direct_budget_refusals: refused, udp_direct_slots_available: free }) => (refused || free != null ? refused : null),
            'Direct Budget Refusals', START, 'UDP connections that did not fit, and used TCP.'],
    ] },
    { title: 'Web Transfer', isOn: (data) => data.web_transfer_rooms_current != null, about: 'Files exchanged between browsers.', rows: [
        ['web_transfer_rooms_current', 'Rooms', NOW, 'Open now.'],
        ['web_transfer_peers_current', 'Peers', NOW, 'Browsers in them.'],
        ['web_transfer_offers_current', 'Offers', NOW, 'Files and folders offered in them.'],
        ['web_transfer_metadata_bytes_current', 'Catalog Metadata', NOW, 'Memory taken by their names and sizes, never by the files.', fmtBytes],
        ['web_transfer_transfers_active', 'Transfers Active', NOW, 'Going on.'],
        ['web_transfer_relays_active', 'Relays Active', NOW, 'Of those, the ones through this server: the two browsers cannot reach each other.'],
        ['web_transfer_relay_slots_available', 'Relay Slots Free', NOW, 'How many more may go through this server. At 0 the next ones wait.'],
        ['web_transfer_relay_ciphertext_bytes_total', 'Relay Ciphertext', START, 'Passed through this server, encrypted: it cannot read it.', fmtBytes],
        ['web_transfer_direct_commits_total', 'Direct Commits', START, 'Transfers from browser to browser.'],
        ['web_transfer_relay_commits_total', 'Relay Commits', START, 'Transfers through this server.'],
        ['web_transfer_completed_total', 'Completed', START, 'Ended well.'],
        ['web_transfer_cancelled_total', 'Cancelled', START, 'Stopped by one of the two.'],
        ['web_transfer_rejected_total', 'Rejected', START, 'Not started: a limit was reached.'],
    ] },
    { title: 'Fast Link', isOn: (data) => data.fast_link != null, of: (data) => data.fast_link, about: 'One upload with curl, one download with a link.', rows: [
        ['waiting', 'Waiting', NOW, 'Uploads waiting for someone to download them.'],
        ['streaming', 'Streaming', NOW, 'Being downloaded.'],
        ['uploads_total', 'Uploads', START, 'Started.'],
        ['completed_total', 'Completed', START, 'Downloaded to the end.'],
        ['failed_total', 'Failed', START, 'Broken off for good.'],
        ['expired_total', 'Expired', START, 'Nobody downloaded them in time.'],
        ['rearmed_total', 'Re-armed', START, 'Downloads that broke at the beginning, and could start again.'],
        ['previews_blocked_total', 'Previews Blocked', START, 'Chat programs that opened the link to show a preview: the one download was not spent on them.'],
        ['auth_failures_total', 'Auth Failures', START, 'Uploads with a wrong user or password.'],
        ['rejected_busy_total', 'Rejected (Busy)', START, 'Uploads refused: too many at the same time.'],
        ['bytes_total', 'Bytes', START, 'Passed from uploads to downloads.', fmtBytes],
    ] },
];

function rowOf(data, entry) {
    if (entry.subtitle) {
        return node('div', 'metric-subtitle', node('strong', '', entry.subtitle), node('div', 'metric-hint', entry.about));
    }
    const [key, label, when, meaning, write = number] = entry;
    const value = typeof key === 'function' ? key(data) : data[key];
    if (value === undefined || value === null) return null;
    const el = document.createElement('div');
    el.className = 'metric-row';
    el.innerHTML = `<div class="metric-name">${escapeHtml(label)}</div>`
        + `<div class="metric-value">${escapeHtml(write(value))}</div>`
        + `<div class="metric-hint">${escapeHtml(meaning)}</div>`
        + `<div class="metric-when">${escapeHtml(when)}</div>`;
    return el;
}

function sectionCard(data, { title, about, rows, isOn, of }) {
    if (isOn && !isOn(data)) return null;
    const from = of ? of(data) : data;
    const all = rows.map((entry) => rowOf(from, entry));
    // A subtitle with nothing under it.
    const shown = all.filter((el, i) => el && !(rows[i].subtitle && !all.slice(i + 1).some(Boolean)));
    if (!shown.some((el) => el.classList.contains('metric-row'))) return null;
    return node('section', 'card metric-section',
        node('h2', 'fw-top-title', title),
        about && node('p', 'metric-about', about),
        ...shown);
}

// ─── The last 24 hours ───────────────────────────────────────────────────────

const QUARTER = 0.25;

/** The first power of two that holds it: half of it is a round number as well. */
export function roundTopOfBytes(highest) {
    return 2 ** Math.max(1, Math.ceil(Math.log2(highest)));
}

const exact = (value) => fmtBytes(value).replace('.00', '');

/** `last_day`: quarters of an hour, `{ at, tx_bytes, rx_bytes, most_connections }`. */
function charts(quarters) {
    if (!quarters?.length) return [];
    const common = {
        hours: quarters,
        since: Math.floor(Date.now() / 1000) - 24 * 3600 + 900,
        knownSince: quarters[0].at,
        size: QUARTER,
        most: 100,
    };
    const total = (values) => values.reduce((a, b) => a + b, 0);
    return [
        chart({
            ...common,
            title: 'Traffic in the last 24 hours',
            hint: 'Data sent to visitors and received from them.',
            unit: ['byte', 'traffic'],
            series: [
                { key: 'tx_bytes', label: 'sent', className: 'metric-c-tx' },
                { key: 'rx_bytes', label: 'received', className: 'metric-c-rx' },
            ],
            measure: { write: exact, top: roundTopOfBytes, sum: (values) => fmtBytes(total(values)) },
        }),
        chart({
            ...common,
            title: 'Connections in the last 24 hours',
            hint: 'The most that were open at the same time.',
            unit: ['connection', 'connections'],
            series: [{ key: 'most_connections', label: 'open at the same time, at most', className: 'metric-c-tx' }],
            measure: { write: number, top: undefined, sum: (values) => number(Math.max(...values)) },
        }),
    ];
}

// ─── The panel ───────────────────────────────────────────────────────────────

export default {
    id: 'metrics',
    title: 'Metrics',
    about: 'How much this server is used, and what it turned away.',
    route: 'metrics',
    endpoint: '/admin/api/v1/metrics',
    refreshMs: DEFAULT_REFRESH_MS,

    async render(el, data) {
        if (!data) {
            el.innerHTML = '<p class="empty-state">No metrics</p>';
            return;
        }
        const cards = SECTIONS.map((section) => sectionCard(data, section));
        const isMain = (i) => i < 4;
        el.appendChild(node('div', 'metric-sections', ...cards.filter((_, i) => isMain(i))));
        el.appendChild(node('div', 'metric-charts', ...charts(data.last_day)));
        el.appendChild(node('div', 'metric-sections', ...cards.filter((_, i) => !isMain(i))));
    },
};

/** The numbers that have their words, for the test that compares them with the server. */
export const KNOWN = SECTIONS.flatMap(({ rows }) => rows.map((entry) => entry[0])).filter((key) => typeof key === 'string');
