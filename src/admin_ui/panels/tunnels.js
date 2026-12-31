/**
 * Tunnels panel: public tunnels table.
 */

import { table, notesCell, fmtBytes, fmtDuration, flagBadges, badgeCell, pathBadge, versionCell } from '../ui.js';
import { DEFAULT_REFRESH_MS } from '../poller.js';
import { openModal } from '../modal.js';
import { tunnelDetail } from '../detail.js';

/**
 * Flag badges for a public tunnel. Thin alias over the shared `flagBadges`
 * (D5: ONE flag-badge code path across Tunnels/Secret/Vhost). Kept exported for
 * backward compatibility with existing unit tests.
 */
export const tunnelBadges = flagBadges;

export default {
    id: 'tunnels',
    title: 'Public',
    about: 'Ports of this server that lead to a program of a client: bore local. Click a row for all its details.',
    route: 'tunnels',
    endpoint: '/admin/api/v1/tunnels',
    refreshMs: DEFAULT_REFRESH_MS,

    async render(el, data) {
        if (!data || !Array.isArray(data)) {
            el.innerHTML = '<p class="empty-state">No public tunnels</p>';
            return;
        }

        if (data.length === 0) {
            el.innerHTML = '<p class="empty-state">No public tunnels active</p>';
            return;
        }

        const byPort = [...data].sort((a, b) => (a.public_port ?? 0) - (b.public_port ?? 0));
        const rows = byPort.map(tunnel => {
            const row = {
                'Port': String(tunnel.public_port ?? 'N/A'),
                'Peer': tunnel.peer ?? 'N/A',
                'Client Version': versionCell(tunnel),
                'Flags': badgeCell(flagBadges(tunnel)),
                'Path': pathBadge(tunnel),
                'Connections': String(tunnel.active ?? 0),
                'Uptime': fmtDuration(tunnel.uptime_secs),
                'TX': fmtBytes(tunnel.relay_tx_bytes),
                'RX': fmtBytes(tunnel.relay_rx_bytes),
                'Notes': notesCell(tunnel.notes, 40),
                _entry: tunnel
            };
            return row;
        });

        const tbl = table(
            ['Port', 'Peer', 'Client Version', 'Flags', 'Path', 'Connections', 'Uptime', 'TX', 'RX', 'Notes'],
            rows
        );

        // Make rows clickable to open detail modal
        const tbody = tbl.querySelector('tbody');
        if (tbody) {
            const trList = tbody.querySelectorAll('tr');
            trList.forEach((tr, idx) => {
                tr.style.cursor = 'pointer';
                tr.addEventListener('click', (e) => {
                    // Don't open modal if click was on a nested expander (notes cell)
                    if (e.target.closest('.notes-cell')) return;
                    const tunnel = rows[idx]._entry;
                    openModal(`Public tunnel on port ${tunnel.public_port}`, tunnelDetail('public', tunnel));
                });
            });
        }

        el.appendChild(tbl);
    }
};
