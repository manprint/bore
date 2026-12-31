/**
 * Certs panel: TLS certificate expiry tracking.
 */

import { badge, fmtDate } from '../ui.js';
import { many, node } from '../firewall/pieces.js';

/** What each certificate is for: the labels of the server. */
const USES = {
    control: 'clients, this dashboard and jump hosts',
    vhost: 'the sites of the vhosts',
};

/** `control+vhost`: one file for both. */
function usesOf(label) {
    return String(label ?? '').split('+').map((use) => USES[use] ?? use).join('; ');
}

function field(label, value) {
    return [node('dt', '', label), node('dd', '', value)];
}

function left(days) {
    if (days === undefined) return 'N/A';
    return days < 0 ? `${many(-days, 'day')} ago` : `in ${many(days, 'day')}`;
}

export default {
    id: 'certs',
    title: 'Certificates',
    about: 'The TLS certificates that visitors and clients see. bore reads a renewed file by itself: nothing to restart.',
    route: 'certs',
    endpoint: '/admin/api/v1/certs',
    refreshMs: 60000,

    async render(el, data) {
        if (!data || !Array.isArray(data)) {
            el.innerHTML = '<p class="empty-state">No certificates</p>';
            return;
        }

        if (data.length === 0) {
            el.innerHTML = '<p class="empty-state">No certificates configured</p>';
            return;
        }

        const container = document.createElement('div');

        data.forEach(cert => {
            const card = document.createElement('div');
            card.className = 'cert-card';

            // Color badge based on expiry status
            let statusKind = 'success';
            let statusText = 'Valid';
            if (cert.error) {
                statusKind = 'danger';
                statusText = 'Error';
            } else if (cert.days_remaining < 0) {
                statusKind = 'danger';
                statusText = 'Expired';
            } else if (cert.days_remaining <= 30) {
                statusKind = 'warning';
                statusText = 'Expiring';
            }

            const statusBadge = badge(statusText, statusKind);

            const header = node('div', 'cert-header', node('strong', '', cert.subject ?? cert.label), statusBadge);
            const details = cert.error
                ? node('div', 'error-message', cert.error)
                : node('dl', 'fields',
                    ...field('Used For', usesOf(cert.label)),
                    ...field('Names It Covers', (cert.sans ?? []).join(', ') || 'none'),
                    ...field('Valid From', fmtDate(cert.not_before)),
                    ...field('Expires', `${fmtDate(cert.not_after)}, ${left(cert.days_remaining)}`),
                    ...field('File', cert.path ?? 'N/A'));

            card.appendChild(header);
            card.appendChild(details);
            container.appendChild(card);
        });

        el.appendChild(container);
    }
};
