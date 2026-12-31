/**
 * Secret panel: secret tunnels grouped by secret_id into cards.
 * Each card shows providers and consumers, mirroring the VPN panel structure.
 *
 * `Path` (S-1) is the secret registry's answer to the question no counter can
 * reach: which transport this tunnel's data is ACTUALLY on. It arrives the only
 * way it can — the CONSUMER reports it (`ClientMessage::SecretPathReport`),
 * because a secret tunnel's direct path runs consumer↔provider and the server
 * is not one of its endpoints, unlike the vhost, public and ssh-jump paths
 * where the server is the far end and can simply look. A provider has no path of
 * its own: each of its consumers has one.
 */

import { fmtBytes, fmtDuration, escapeHtml, flagBadges, badgeCell, notesCell as notesOf, pathBadge, versionCell } from '../ui.js';
import { DEFAULT_REFRESH_MS } from '../poller.js';
import { openModal } from '../modal.js';
import { tunnelDetail } from '../detail.js';
import { many, node, text } from '../firewall/pieces.js';

export default {
    id: 'secret',
    title: 'Secret',
    about: 'Tunnels reached only by those who know their id. The provider offers a service (bore local --tcp-secret-id), consumers use it (bore proxy). What goes over the direct path does not pass through the server and is not in TX and RX. Click a row for all its details.',
    route: 'secret',
    endpoint: '/admin/api/v1/secret',
    refreshMs: DEFAULT_REFRESH_MS,

    async render(el, data) {
        if (!data || !Array.isArray(data)) {
            el.innerHTML = '<p class="empty-state">No secret tunnels</p>';
            return;
        }

        if (data.length === 0) {
            el.innerHTML = '<p class="empty-state">No secret tunnels active</p>';
            return;
        }

        // Group by secret_id; null/missing → fallback to #<id>
        const groups = new Map();
        for (const entry of data) {
            const key = entry.secret_id || `#${entry.id}`;
            if (!groups.has(key)) {
                groups.set(key, { key, providers: [], consumers: [] });
            }
            const g = groups.get(key);
            if (entry.role === 'secretprovider') g.providers.push(entry);
            else if (entry.role === 'secretconsumer') g.consumers.push(entry);
        }

        const container = document.createElement('div');

        for (const group of [...groups.values()].sort((a, b) => a.key.localeCompare(b.key))) {
            const card = document.createElement('div');
            card.className = 'secret-card';

            // Card header
            const header = document.createElement('div');
            header.className = 'secret-card-header';
            const users = dedupeConsumers(group.consumers).length;
            header.innerHTML = `<strong>${escapeHtml(group.key)}</strong>`;
            header.appendChild(node('span', 'link-summary', users > 0 ? many(users, 'consumer') : 'nobody uses it now'));
            card.appendChild(header);

            // Card body
            const body = document.createElement('div');
            body.className = 'secret-card-body';

            // Render providers
            if (group.providers.length > 0) {
                const provSection = document.createElement('div');
                provSection.className = 'secret-role-section';
                const provLabel = document.createElement('div');
                provLabel.className = 'secret-role-label';
                provLabel.innerHTML = `<strong>Provider${group.providers.length > 1 ? 's' : ''}</strong>`;
                provSection.appendChild(provLabel);

                const provTable = renderEntryTable(group.providers);
                provSection.appendChild(provTable);
                body.appendChild(provSection);
            }

            // Render consumers. Dedup carrier rows defensively (D4): the backend
            // already prevents an extra relay carrier from registering its own
            // entry, but an OLDER server may still emit one row per carrier — fold
            // those (port-less rows sharing a real consumer's peer IP) away so the
            // UI shows one row per logical consumer regardless of server version.
            const consumers = dedupeConsumers(group.consumers);
            if (consumers.length > 0) {
                const consSection = document.createElement('div');
                consSection.className = 'secret-role-section';
                const consLabel = document.createElement('div');
                consLabel.className = 'secret-role-label';
                consLabel.innerHTML = `<strong>Consumer${consumers.length > 1 ? 's' : ''}</strong>`;
                consSection.appendChild(consLabel);

                const consTable = renderEntryTable(consumers);
                consSection.appendChild(consTable);
                body.appendChild(consSection);
            }

            card.appendChild(body);
            container.appendChild(card);
        }

        el.appendChild(container);
    }
};

/**
 * The IP part of a "host:port" peer string (strips the trailing :port, IPv6-safe).
 */
function peerIp(peer) {
    if (!peer) return '';
    const i = peer.lastIndexOf(':');
    return i === -1 ? peer : peer.slice(0, i);
}

/**
 * Collapse extra relay carriers into their logical consumer (D4, defense-in-depth).
 * A primary consumer always advertises a real `local_proxy_port`; an extra relay
 * carrier (from an older server) has none. Drop port-less rows whose peer IP
 * matches a primary consumer in the same group — they are that consumer's carriers.
 * Two distinct consumers from the same host (both with real ports) are both kept.
 */
function dedupeConsumers(consumers) {
    const primaryIps = new Set(
        consumers.filter(c => c.local_proxy_port).map(c => peerIp(c.peer))
    );
    return consumers.filter(c => {
        if (c.local_proxy_port) return true; // a primary consumer
        return !primaryIps.has(peerIp(c.peer)); // keep only if not a known carrier
    });
}

/**
 * Render a table of entries with role-specific columns.
 */
function renderEntryTable(entries) {
    const table = document.createElement('table');
    table.className = 'secret-entry-table';

    const thead = document.createElement('thead');
    const headerRow = document.createElement('tr');
    const local = entries[0]?.role === 'secretconsumer' ? 'Listens On' : 'Leads To';
    ['Peer', 'Client Version', local, 'Flags', 'Connections', 'Uptime', 'TX', 'RX', 'Path', 'Notes'].forEach(h => {
        const th = document.createElement('th');
        th.textContent = h;
        headerRow.appendChild(th);
    });
    thead.appendChild(headerRow);
    table.appendChild(thead);

    const tbody = document.createElement('tbody');
    entries.forEach(entry => {
        const tr = document.createElement('tr');
        tr.style.cursor = 'pointer';

        // Peer
        const peerCell = document.createElement('td');
        peerCell.className = 'one-line';
        peerCell.textContent = entry.peer ?? 'N/A';
        tr.appendChild(peerCell);

        // Client Version (same cell as every other section: `versionCell`)
        const versionTd = document.createElement('td');
        versionTd.appendChild(versionCell(entry));
        tr.appendChild(versionTd);

        // Local (provider: local_host:local_port, consumer: local_proxy_port)
        const localCell = document.createElement('td');
        if (entry.role === 'secretprovider') {
            if (entry.local_host && entry.local_port) {
                localCell.textContent = `${entry.local_host}:${entry.local_port}`;
            } else {
                localCell.textContent = '—';
            }
        } else if (entry.role === 'secretconsumer') {
            if (entry.local_proxy_port) {
                localCell.textContent = String(entry.local_proxy_port);
            } else {
                localCell.textContent = '—';
            }
        }
        tr.appendChild(localCell);

        // Flags
        const flagsCell = document.createElement('td');
        flagsCell.appendChild(badgeCell(flagBadges(entry)));
        tr.appendChild(flagsCell);

        // Connections
        const connCell = document.createElement('td');
        connCell.textContent = String(entry.active ?? 0);
        tr.appendChild(connCell);

        // Uptime
        const uptimeCell = document.createElement('td');
        uptimeCell.className = 'one-line';
        uptimeCell.textContent = fmtDuration(entry.uptime_secs);
        tr.appendChild(uptimeCell);

        // TX
        const txCell = document.createElement('td');
        txCell.className = 'one-line';
        txCell.textContent = fmtBytes(entry.relay_tx_bytes);
        tr.appendChild(txCell);

        // RX
        const rxCell = document.createElement('td');
        rxCell.className = 'one-line';
        rxCell.textContent = fmtBytes(entry.relay_rx_bytes);
        tr.appendChild(rxCell);

        // Path: the same badge as in every section. The REASON is what makes a
        // relay row actionable ("udp egress blocked" vs "no udp-capable provider
        // registered"), but it is a free sentence and would wreck the column, so
        // it rides as the cell's tooltip and lives in full in the detail modal.
        const pathCell = document.createElement('td');
        if (entry.role === 'secretprovider') {
            pathCell.appendChild(text('—'));
            pathCell.title = 'Each consumer has its own path.';
        } else {
            pathCell.appendChild(pathBadge(entry));
            if (entry.path_reason) pathCell.title = entry.path_reason;
        }
        tr.appendChild(pathCell);

        // Notes
        const notesCell = document.createElement('td');
        notesCell.appendChild(notesOf(entry.notes, 40));
        tr.appendChild(notesCell);

        // Click handler
        tr.addEventListener('click', (event) => {
            if (event.target?.closest?.('.notes-cell')) return;
            const kind = entry.role === 'secretprovider' ? 'provider' : 'consumer';
            openModal(`Secret ${entry.secret_id || 'N/A'} — ${kind} ${entry.peer}`, tunnelDetail(kind, entry));
        });

        tbody.appendChild(tr);
    });
    table.appendChild(tbody);

    return table;
}
