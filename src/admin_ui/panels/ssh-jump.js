/**
 * SSH jump-host providers. Credential material and classic usernames are
 * intentionally absent from the API backing this panel.
 */

import { table, notesCell, fmtBytes, fmtDuration, escapeHtml, badgeCell, pathBadge, shieldBadges, versionCell } from '../ui.js';
import { DEFAULT_REFRESH_MS } from '../poller.js';
import { openModal } from '../modal.js';
import { tunnelDetail } from '../detail.js';

/** The same names that the other tunnels have for their path. */
function asTunnel(entry) {
    return {
        ...entry,
        udp: entry.udp_requested,
        current_path: entry.udp_active ? 'direct' : 'relay',
    };
}

export default {
    id: 'ssh-jump',
    title: 'Jump Hosts',
    about: 'Machines reached with ssh -J through this server: bore sshjhost. Click a row for all its details.',
    route: 'ssh-jump',
    endpoint: '/admin/api/v1/ssh-jump',
    refreshMs: DEFAULT_REFRESH_MS,

    async render(el, data) {
        if (!data || !Array.isArray(data)) {
            el.innerHTML = '<p class="empty-state">No SSH jump-host data</p>';
            return;
        }
        if (data.length === 0) {
            el.innerHTML = '<p class="empty-state">No SSH jump hosts active</p>';
            return;
        }

        const rows = data.map(entry => ({
            // A name has nothing to escape, and never shows anything else.
            'Hostname': escapeHtml(entry.hostname ?? 'N/A'),
            'Port': String(entry.ssh_port ?? 'N/A'),
            'Provider': badgeCell([
                { label: entry.provider_type === 'ssh' ? 'OpenSSH' : 'Bore', kind: 'default' },
                ...shieldBadges(entry)
            ]),
            'Peer': entry.peer ?? 'N/A',
            'Client Version': versionCell(entry),
            'Path': pathBadge(asTunnel(entry)),
            'Carriers': `${entry.effective_carriers ?? 0}/${entry.requested_carriers ?? 0}`,
            'Connections': String(entry.active_connections ?? 0),
            'Uptime': fmtDuration(entry.uptime_secs),
            'TX': fmtBytes((entry.relay_tx_bytes ?? 0) + (entry.direct_tx_bytes ?? 0)),
            'RX': fmtBytes((entry.relay_rx_bytes ?? 0) + (entry.direct_rx_bytes ?? 0)),
            'Notes': notesCell(entry.notes, 40),
            _entry: entry
        }));
        const headers = [
            'Hostname', 'Port', 'Provider', 'Peer', 'Client Version', 'Path', 'Carriers',
            'Connections', 'Uptime', 'TX', 'RX', 'Notes'
        ];
        const tbl = table(headers, rows);
        const tbody = tbl.querySelector('tbody');
        if (tbody) {
            tbody.querySelectorAll('tr').forEach((tr, index) => {
                tr.style.cursor = 'pointer';
                tr.addEventListener('click', (event) => {
                    if (event.target.closest('.notes-cell')) return;
                    const entry = rows[index]._entry;
                    openModal(`Jump host ${entry.hostname}`, tunnelDetail('jump', asTunnel(entry)));
                });
            });
        }
        el.appendChild(tbl);
    }
};
