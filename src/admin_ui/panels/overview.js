/**
 * Overview panel: how the server is and what is on it now, at a glance.
 */

import { badge, fmtDuration, escapeHtml } from '../ui.js';
import { DEFAULT_REFRESH_MS } from '../poller.js';
import { node } from '../firewall/pieces.js';

/** The ports the server listens on: `[label, value, what for]`. */
function portsOf(data) {
    const isVhost = data.vhost_enabled;
    return [
        ['Control', data.control_port, 'clients, this dashboard and, when the ports are the same, sites'],
        ['Port Range', data.port_range, 'given to public tunnels'],
        ['Tunnel Bind', data.bind_tunnels, 'address where public tunnels are open; 0.0.0.0 is all of them'],
        isVhost && ['Vhost HTTP', data.vhost_http_port, 'sites over http://'],
        isVhost && ['Vhost HTTPS', data.vhost_https_port, 'sites over https://'],
        isVhost && ['Vhost QUIC', data.vhost_quic_port, 'UDP: the direct path of vhosts, public tunnels and jump hosts'],
    ].filter((row) => row && row[1]);
}

export default {
    id: 'overview',
    title: 'Overview',
    about: 'What is on this server now. Click a box to see the tunnels in it.',
    route: 'overview',
    endpoint: '/admin/api/v1/summary',
    refreshMs: DEFAULT_REFRESH_MS,

    async render(el, data) {
        if (!data) {
            el.innerHTML = '<p>No data</p>';
            return;
        }

        const count = (value) => String(value || 0);
        const boxes = [
            { label: 'Version', value: data.version || 'N/A' },
            { label: 'Uptime', value: fmtDuration(data.uptime_secs) },
            { label: 'Public Tunnels', value: count(data.public_tunnels), route: 'tunnels' },
            { label: 'Secret Tunnels', value: count(data.secret_tunnels), route: 'secret' },
            { label: 'Jump Hosts', value: count(data.ssh_jump_hosts), route: 'ssh-jump' },
            { label: 'Vhost', value: count(data.vhost_domains), route: 'vhost' },
            data.vpn_enabled && { label: 'VPN Links', value: count(data.vpn_links), route: 'vpn' },
        ].filter(Boolean);
        if (data.ssh_gateway) {
            const address = data.ssh_advertise_address
                ? `ssh -p ${data.ssh_advertise_port || data.control_port} ${data.ssh_advertise_address}`
                : 'address not set';
            boxes.push({
                label: 'SSH Gateway',
                value: count(data.ssh_tunnels),
                hint: `tunnels opened with ssh: ${address}`,
            });
        }

        const grid = document.createElement('div');
        grid.className = 'card-grid';
        for (const { label, value, route, hint } of boxes) {
            const card = document.createElement(route ? 'a' : 'div');
            card.className = 'card-item';
            if (route) card.href = `#/${route}`;
            card.innerHTML = `
                <div class="card-item-label">${escapeHtml(label)}</div>
                <div class="card-item-value${label === 'Version' ? ' card-item-text' : ''}">${escapeHtml(value)}</div>
                ${hint ? `<div class="fw-card-hint">${escapeHtml(hint)}</div>` : ''}
            `;
            grid.appendChild(card);
        }
        el.appendChild(grid);

        const features = [
            ['TLS', data.tls, 'the control port speaks TLS'],
            ['UDP', data.udp, 'tunnels may use the direct path'],
            ['Vhost', data.vhost_enabled, 'sites under a name of their own'],
            ['VPN', data.vpn_enabled, 'private networks'],
            ['SSH', data.ssh_gateway, 'tunnels with a plain ssh command'],
        ];
        const pair = node('div', 'card-pair');
        pair.appendChild(node('div', 'card',
            node('h2', 'fw-top-title', 'Features'),
            node('dl', 'fields', ...features.flatMap(([label, isOn, what]) => [
                node('dt', '', label),
                node('dd', '', badge(isOn ? 'on' : 'off', isOn ? 'success' : 'default'), node('span', 'fw-hint', ` ${what}`)),
            ]))));

        const ports = document.createElement('div');
        ports.className = 'card';
        ports.innerHTML = `<h2 class="fw-top-title">Listeners &amp; Ports</h2><dl class="fields">${
            portsOf(data).map(([label, value, what]) => (
                `<dt>${escapeHtml(label)}</dt><dd>${escapeHtml(String(value))}<span class="fw-hint"> ${escapeHtml(what)}</span></dd>`)).join('')
        }</dl>`;
        pair.appendChild(ports);
        el.appendChild(pair);
    },
};
