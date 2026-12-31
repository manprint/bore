/**
 * Vhost panel: vhost providers table.
 *
 * Structurally identical to the Tunnels panel (same columns/logic): `Subdomain`
 * takes the place of `Port`, flags render through the SHARED `flagBadges` helper,
 * and the row-click detail modal shows every field. One vhost-only trailing
 * column is retained — a `Headers` count badge — while the full header pairs /
 * direct pool live in the modal (see docs/frontend/ADMIN_VHOST_PARITY_PLAN.md).
 *
 * `direct_stream_opens` is in the modal only. It is a running total that never
 * goes down, so in the table, beside live figures, an idle tunnel whose clients
 * poll the origin looked like it was leaking connections.
 *
 * `Path` (phase 05.3) answers the question no counter can: which transport the
 * most recent proxied connection ACTUALLY used. A tunnel that negotiated the
 * QUIC direct path and has since fallen back for every connection is otherwise
 * indistinguishable from a healthy direct one — measured, during a total UDP
 * blackout, as an opens counter that kept climbing while the fallback counter
 * stayed at zero.
 */

import { table, badge, notesCell, fmtBytes, fmtDuration, flagBadges, badgeCell, pathBadge, versionCell } from '../ui.js';
import { DEFAULT_REFRESH_MS } from '../poller.js';
import { openModal } from '../modal.js';
import { tunnelDetail } from '../detail.js';

export default {
    id: 'vhost',
    title: 'Vhost',
    about: 'Sites published under a name of their own: bore vhost. Click a row for all its details, headers included.',
    route: 'vhost',
    endpoint: '/admin/api/v1/vhost',
    refreshMs: DEFAULT_REFRESH_MS,

    async render(el, data) {
        if (!data || !Array.isArray(data)) {
            el.innerHTML = '<p class="empty-state">No vhost providers</p>';
            return;
        }

        if (data.length === 0) {
            el.innerHTML = '<p class="empty-state">No vhost providers active</p>';
            return;
        }

        const rows = data.map(vhost => {
            // Header count badge (vhost-only): total request + response headers.
            const reqCount = vhost.request_headers ? vhost.request_headers.length : 0;
            const respCount = vhost.response_headers ? vhost.response_headers.length : 0;
            const headerCountBadge = badge(`${reqCount} req / ${respCount} resp`, 'default');
            headerCountBadge.setAttribute('title', 'Headers that bore adds to requests and to answers.');

            const row = {
                'Subdomain': vhost.subdomain ?? 'N/A',
                'Peer': vhost.peer ?? 'N/A',
                'Client Version': versionCell(vhost),
                'Flags': badgeCell(flagBadges(vhost)),
                'Connections': String(vhost.active ?? 0),
                'Uptime': fmtDuration(vhost.uptime_secs),
                'TX': fmtBytes(vhost.relay_tx_bytes),
                'RX': fmtBytes(vhost.relay_rx_bytes),
                'Notes': notesCell(vhost.notes, 40),
                'Path': pathBadge(vhost),
                'Headers': headerCountBadge,
                _entry: vhost
            };
            return row;
        });

        const tbl = table(
            ['Subdomain', 'Peer', 'Client Version', 'Flags', 'Connections', 'Uptime', 'TX', 'RX', 'Notes', 'Path', 'Headers'],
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
                    const vhost = rows[idx]._entry;
                    openModal(`Vhost ${vhost.subdomain}`, tunnelDetail('vhost', vhost));
                });
            });
        }

        el.appendChild(tbl);
    }
};
