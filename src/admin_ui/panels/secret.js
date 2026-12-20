/**
 * Secret panel: secret tunnels grouped by secret_id into cards.
 * Each card shows providers and consumers, mirroring the VPN panel structure.
 *
 * `Path` (S-1) is the secret registry's answer to the question no counter can
 * reach: which transport this tunnel's data is ACTUALLY on. It arrives the only
 * way it can — the CONSUMER reports it (`ClientMessage::SecretPathReport`),
 * because a secret tunnel's direct path runs consumer↔provider and the server
 * is not one of its endpoints, unlike the vhost, public and ssh-jump paths
 * where the server is the far end and can simply look. A `--udp` PROVIDER
 * therefore reads `unknown` by construction; read the consumer row.
 */

import { badge, fmtBytes, fmtDuration, escapeHtml, flagBadges, badgeCell, versionCell } from '../ui.js';
import { DEFAULT_REFRESH_MS } from '../poller.js';
import { openModal, detailRows } from '../modal.js';

export default {
    id: 'secret',
    title: 'Secret',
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

        for (const group of groups.values()) {
            const card = document.createElement('div');
            card.className = 'secret-card';

            // Card header
            const header = document.createElement('div');
            header.className = 'secret-card-header';
            header.innerHTML = `<strong>Secret: ${escapeHtml(group.key)}</strong>`;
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
    ['Peer', 'Client Version', 'Local', 'Flags', 'Connections', 'Uptime', 'TX', 'RX', 'Path', 'Notes'].forEach(h => {
        const th = document.createElement('th');
        th.textContent = escapeHtml(h);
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
        peerCell.textContent = escapeHtml(entry.peer ?? 'N/A');
        tr.appendChild(peerCell);

        // Client Version (same cell as every other section: `versionCell`)
        const versionTd = document.createElement('td');
        versionTd.appendChild(versionCell(entry));
        tr.appendChild(versionTd);

        // Local (provider: local_host:local_port, consumer: local_proxy_port)
        const localCell = document.createElement('td');
        if (entry.role === 'secretprovider') {
            if (entry.local_host && entry.local_port) {
                localCell.textContent = escapeHtml(`${entry.local_host}:${entry.local_port}`);
            } else {
                localCell.textContent = 'N/A';
            }
        } else if (entry.role === 'secretconsumer') {
            if (entry.local_proxy_port) {
                localCell.textContent = escapeHtml(String(entry.local_proxy_port));
            } else {
                localCell.textContent = 'N/A';
            }
        }
        tr.appendChild(localCell);

        // Flags
        const flagsCell = document.createElement('td');
        flagsCell.appendChild(badgeCell(flagBadges(entry)));
        tr.appendChild(flagsCell);

        // Connections
        const connCell = document.createElement('td');
        connCell.textContent = escapeHtml(String(entry.active ?? 0));
        tr.appendChild(connCell);

        // Uptime
        const uptimeCell = document.createElement('td');
        uptimeCell.textContent = escapeHtml(fmtDuration(entry.uptime_secs));
        tr.appendChild(uptimeCell);

        // TX
        const txCell = document.createElement('td');
        txCell.textContent = escapeHtml(fmtBytes(entry.relay_tx_bytes));
        tr.appendChild(txCell);

        // RX
        const rxCell = document.createElement('td');
        rxCell.textContent = escapeHtml(fmtBytes(entry.relay_rx_bytes));
        tr.appendChild(rxCell);

        // Path. Same states, same colouring and the same label shape as the
        // Vhost panel, so an operator reads one column the same way in every
        // section. Absent fields are `??`-defaulted, never truthiness-tested:
        // an older server omits `current_path` and `direct_fallbacks`
        // entirely, and that must render "unknown" rather than throw.
        const pathCell = document.createElement('td');
        const path = entry.current_path ?? 'unknown';
        const fallbacks = entry.direct_fallbacks ?? 0;
        let pathKind = 'default';
        if (path === 'direct') pathKind = 'success';
        else if (path === 'relay') pathKind = entry.udp ? 'warning' : 'info';
        const pathLabel = (path === 'relay' && entry.udp && fallbacks > 0)
            ? `relay (${fallbacks} fallback${fallbacks === 1 ? '' : 's'})`
            : path;
        pathCell.appendChild(badge(pathLabel, pathKind));
        // The REASON is what makes a relay row actionable ("udp egress
        // blocked" vs "no udp-capable provider registered"), but it is a free
        // sentence and would wreck the column, so it rides as the cell's
        // tooltip and lives in full in the row's detail modal.
        if (entry.path_reason) pathCell.title = entry.path_reason;
        tr.appendChild(pathCell);

        // Notes
        const notesCell = document.createElement('td');
        notesCell.textContent = escapeHtml(entry.notes ?? '—');
        tr.appendChild(notesCell);

        // Click handler
        tr.addEventListener('click', () => {
            openModal(`Secret ${entry.secret_id || 'N/A'} — ${entry.peer}`, detailRows(entry));
        });

        tbody.appendChild(tr);
    });
    table.appendChild(tbody);

    return table;
}
