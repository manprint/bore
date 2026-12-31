/**
 * T-OVR: Overview panel test — verifies it reads the new field names.
 */
import test from 'node:test';
import assert from 'node:assert/strict';
import './dom-stub.js';
import { byTag, deepText, pairs } from './read.js';
import overviewPanel from '../../src/admin_ui/panels/overview.js';

test('T-OVR: overview renders the new summary field names', async () => {
    const data = {
        version: '0.5.0',
        control_port: 7835,
        uptime_secs: 3600,
        public_tunnels: 1,
        secret_tunnels: 2,
        ssh_jump_hosts: 4,
        vhost_domains: 1,
        vpn_enabled: true,
        vpn_links: 3,
        tls: true,
        udp: true,
        vhost_enabled: true,
    };

    const el = document.createElement('div');
    await overviewPanel.render(el, data);

    // Check that the card grid has the expected cards (innerHTML contains the field names)
    const grid = el.children[0];
    assert.ok(grid.classList.contains('card-grid'), 'card grid rendered');

    // HTML should contain the new field names (even though we can't parse it with the stub,
    // the _html property demonstrates that the right labels are being rendered)
    assert.ok(grid.children.length >= 6, 'at least 6 card divs present');

    // Check that innerHTML contains the actual field labels (this is a proxy test since the stub
    // doesn't parse innerHTML)
    let foundPublic = false, foundSecret = false, foundJump = false, foundVhost = false, foundVpn = false;
    for (const card of grid.children) {
        const html = card._html || '';
        if (html.includes('Public Tunnels')) foundPublic = true;
        if (html.includes('Secret Tunnels')) foundSecret = true;
        if (html.includes('Jump Hosts')) foundJump = true;
        if (html.includes('Vhost')) foundVhost = true;
        if (html.includes('VPN Links')) foundVpn = true;
    }
    assert.ok(foundPublic && foundSecret && foundJump && foundVhost && foundVpn, 'all expected field names present in rendered HTML');

    // Check features flag section
    const [features] = byTag(el, 'dl');
    const flags = Object.fromEntries([...pairs(features)].map(([name, value]) => [name, value.split(/(?<=^on|^off)/)[0]]));
    assert.deepEqual(flags, { TLS: 'on', UDP: 'on', Vhost: 'on', VPN: 'on', SSH: 'off' });
});

test('T-OVR: overview hides vpn_links card when vpn_enabled is false', async () => {
    const data = {
        version: '0.5.0',
        control_port: 7835,
        uptime_secs: 3600,
        public_tunnels: 1,
        secret_tunnels: 0,
        vhost_domains: 0,
        vpn_enabled: false,
        tls: true,
        udp: false,
        vhost_enabled: false,
    };

    const el = document.createElement('div');
    await overviewPanel.render(el, data);

    const grid = el.children[0];
    const cards = [];
    for (const child of grid.children) {
        if (child.classList && child.classList.contains('card-item')) {
            cards.push(child);
        }
    }
    const vpnCard = cards.find(c => c.children && c.children[0] && c.children[0].textContent === 'VPN Links');
    assert.ok(!vpnCard, 'VPN Links card not rendered when vpn_enabled is false');
});

test('T-OVR2: overview Listeners & Ports card renders vhost ports when enabled', async () => {
    const data = {
        version: '0.5.0',
        control_port: 7835,
        uptime_secs: 3600,
        public_tunnels: 1,
        secret_tunnels: 2,
        vhost_domains: 1,
        vpn_enabled: false,
        tls: true,
        udp: true,
        vhost_enabled: true,
        vhost_http_port: 80,
        vhost_https_port: 443,
        vhost_quic_port: 443,
        port_range: '8000-8999',
        bind_tunnels: '0.0.0.0:7835'
    };

    const el = document.createElement('div');
    await overviewPanel.render(el, data);

    const ports = deepText(el);
    for (const [name, value] of [
        ['Vhost HTTP', '80'], ['Vhost HTTPS', '443'], ['Vhost QUIC', '443'], ['Port Range', '8000-8999'], ['Tunnel Bind', '0.0.0.0:7835'],
    ]) {
        assert.ok(ports.includes(`<dt>${name}</dt><dd>${value}<`), `${name} rendered`);
    }
});

test('T-OVR2: overview Listeners & Ports card hidden when vhost disabled', async () => {
    const data = {
        version: '0.5.0',
        control_port: 7835,
        uptime_secs: 3600,
        public_tunnels: 1,
        secret_tunnels: 0,
        vhost_domains: 0,
        vpn_enabled: false,
        tls: true,
        udp: false,
        vhost_enabled: false
    };

    const el = document.createElement('div');
    await overviewPanel.render(el, data);

    const text = deepText(el);
    assert.ok(text.includes('<dt>Control</dt><dd>7835<'), 'the control port is there');
    for (const name of ['Vhost HTTP', 'Port Range', 'Tunnel Bind']) assert.ok(!text.includes(name), `${name} not shown`);
});

test('T-OVR-SSH: overview renders SSH Gateway card when ssh_gateway=true', async () => {
    const data = {
        version: '0.5.0',
        control_port: 7835,
        uptime_secs: 3600,
        public_tunnels: 1,
        secret_tunnels: 0,
        vhost_domains: 0,
        ssh_gateway: true,
        ssh_advertise_address: 'ssh.example.com',
        ssh_advertise_port: 2222,
        ssh_tunnels: 5,
        vpn_enabled: false,
        vpn_links: 0
    };

    const el = document.createElement('div');
    await overviewPanel.render(el, data);

    const grid = el.children[0];
    let foundSSH = false;
    for (const card of grid.children) {
        const html = card._html || '';
        if (html.includes('SSH Gateway')) {
            foundSSH = true;
            assert.ok(html.includes('ssh.example.com'), 'SSH address shown');
            assert.ok(html.includes('2222'), 'SSH port shown');
        }
    }
    assert.ok(foundSSH, 'SSH Gateway card present');
});

test('T-OVR-SSH: overview omits SSH Gateway card when ssh_gateway=false', async () => {
    const data = {
        version: '0.5.0',
        control_port: 7835,
        uptime_secs: 3600,
        public_tunnels: 1,
        secret_tunnels: 0,
        vhost_domains: 0,
        ssh_gateway: false
    };

    const el = document.createElement('div');
    await overviewPanel.render(el, data);

    const text = el.textContent || '';
    assert.ok(!text.includes('SSH Gateway'), 'SSH Gateway card not shown when disabled');
});

test('T-OVR: a box leads to its section, and what a server says is escaped', async () => {
    const el = document.createElement('div');
    await overviewPanel.render(el, { version: '<b>1</b>', control_port: 7835, uptime_secs: 5, vpn_enabled: true, vpn_links: 2 });
    const boxes = el.children[0].children;
    const links = boxes.filter((box) => box.tagName === 'A').map((box) => box.href);
    assert.deepEqual(links, ['#/tunnels', '#/secret', '#/ssh-jump', '#/vhost', '#/vpn']);
    assert.ok(boxes[0]._html.includes('&lt;b&gt;1&lt;/b&gt;'));
});
