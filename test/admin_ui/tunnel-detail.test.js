/** T-TUNDETAIL: the detail of a tunnel, by topic and in words. */
import test from 'node:test';
import assert from 'node:assert/strict';
import './dom-stub.js';
import { byClass, byTag, deepText, fieldsOf, pairs } from './read.js';
import { tunnelDetail } from '../../src/admin_ui/detail.js';
import { closeModal, openModal } from '../../src/admin_ui/modal.js';

function draw(kind, entry) {
    closeModal();
    openModal('x', tunnelDetail(kind, entry));
    const modal = document.body.children.at(-1);
    const seen = {
        rows: pairs(modal),
        headings: byClass(modal, 'modal-heading').map(deepText),
        text: deepText(modal),
        tables: byTag(modal, 'table'),
    };
    closeModal();
    return seen;
}

const VHOST = {
    subdomain: 'shop', peer: '192.0.2.1:50000', transport: 'bore', tls: true, udp: true, current_path: 'direct',
    basic_auth: false, webserver_log: true, carriers: 2, carrier_target: 4, direct_pool: 2, direct_stream_opens: 1234,
    direct_fallbacks: 3, active: 5, uptime_secs: 61, relay_tx_bytes: 1024, relay_rx_bytes: 76, local_host: 'localhost',
    local_port: 8000, notes: null, identity: null, firewall: 'vhosts/shop.yml', firewall_state: 'monitoring',
    request_headers: ['X-From'], response_headers: ['X-Env', '?X-Frame-Options'],
    request_header_pairs: [['X-From', 'bore']], response_header_pairs: [['?X-Frame-Options', 'DENY'], ['X-Env', 'prod']],
};

test('T-TUNDETAIL: a vhost, by topic, with each header once', () => {
    const { rows, headings, text, tables } = draw('vhost', VHOST);
    assert.deepEqual(headings, [
        'Client', 'Site', 'Path', 'Traffic', 'Headers Added To Requests, For The Site', 'Headers Added To Answers, For The Visitor',
    ]);
    const expected = {
        'Leads To': 'localhost:8000', HTTPS: 'Yes', 'Asks For A Password': 'No', 'Access Log': 'Yes', 'Path In Use': 'direct',
        'UDP Connections Open': '2', 'Total Connections Over UDP': '1,234', 'Fallbacks To TCP': '3', Carriers: '2, 4 wanted',
        'Connections Open Now': '5', 'Sent To Visitors': '1.00 KB', 'Received From Visitors': '76 B', 'Connected For': '1m 1s',
    };
    for (const [label, value] of Object.entries(expected)) assert.equal(rows.get(label), value, label);
    assert.equal(tables.length, 2);
    assert.equal(text.match(/X-Frame-Options/g).length, 1);
    assert.ok(!text.includes('?X-Frame-Options'));
});

test('T-TUNDETAIL: what a tunnel does not have is not told as zero or No', () => {
    const { rows } = draw('public', {
        id: 3, public_port: 20001, peer: '192.0.2.1:1', transport: 'ssh', udp: false, current_path: 'relay', carriers: 1,
        relay_tx_bytes: 0, relay_rx_bytes: 0, active: 0, uptime_secs: 1, direct_fallbacks: 0, direct_stream_opens: 0,
        local_host: '<ssh-client>', local_port: 80,
    });
    for (const label of ['UDP Connections Open', 'Fallbacks To TCP', 'Total Connections Over UDP', 'Notes', 'Firewall Rules', 'Other']) {
        assert.ok(!rows.has(label), label);
    }
    assert.equal(rows.get('Opened With'), 'a plain ssh command');
    assert.match(rows.get('Leads To'), /the server is not told/, 'not the placeholder of the gateway');
    assert.equal(rows.get('Sent To Visitors'), '0 B', 'a zero that was measured is told');
});

test('T-TUNDETAIL: the direct part of the traffic is in the total, and told apart', () => {
    const { rows, text } = draw('jump', {
        hostname: 'vm.ssh.example.com', ssh_port: 22, peer: '192.0.2.1:1', provider_type: 'native', udp_requested: true,
        relay_tx_bytes: 1024, direct_tx_bytes: 2048, relay_rx_bytes: 0, direct_rx_bytes: 0, active_connections: 2, uptime_secs: 5,
    });
    assert.equal(rows.get('Sent To Visitors'), '3.00 KB');
    assert.match(text, /2\.00 KB over UDP/);
    assert.equal(rows.get('Connections Open Now'), '2');
});

test('T-TUNDETAIL: a provider says where its path is, and has no leftovers', () => {
    const { rows, headings } = draw('provider', {
        id: 1, role: 'secretprovider', secret_id: 'db', peer: 'a', udp: true, current_path: 'unknown', direct_fallbacks: 0,
        path_reason: null, local_proxy_port: null, local_host: 'localhost', local_port: 5432, carriers: 1, active: 0, uptime_secs: 1,
        relay_tx_bytes: 0, relay_rx_bytes: 0, upnp: false, try_port_prediction: false, nat_udp_preferred_port: 0, nat_udp_release_timeout: 600,
    });
    assert.equal(rows.get('Path In Use'), 'each consumer has its own');
    assert.ok(!headings.includes('Other'));
    assert.ok(!rows.has('NAT UDP Preferred Port'), '0 is any port');
    assert.ok(!rows.has('Tries That Port Again'), 'a default that has no effect');
});

test('T-TUNDETAIL: a field without words is shown under Other, never lost', () => {
    const { rows, headings } = draw('public', { public_port: 1, peer: 'a', brand_new: 7, brand_empty: 0 });
    assert.equal(headings.at(-1), 'Other');
    assert.equal(rows.get('Brand New'), '7');
    assert.ok(!rows.has('Brand Empty'));
});

test('T-TUNDETAIL: every field the server sends for a tunnel has its words', async () => {
    const sent = [['public', 'TunnelView'], ['provider', 'SecretView'], ['consumer', 'SecretView'], ['jump', 'SshJumpView'], ['vhost', 'VhostView']];
    for (const [kind, struct] of sent) {
        const fields = await fieldsOf(struct);
        assert.ok(fields.length > 10, struct);
        const entry = Object.fromEntries(fields.map((field) => [field, field.endsWith('_pairs') ? [['A', 'b']] : 1]));
        const rows = tunnelDetail(kind, entry);
        const other = rows.findIndex((row) => row.heading === 'Other');
        const left = other < 0 ? [] : rows.slice(other + 1).map((row) => row.label);
        // A consumer leads nowhere by itself: the server never fills these in.
        const never = kind === 'consumer' ? ['Basic Auth', 'Webserver Log', 'Local Host', 'Local Port', 'Max Conns'] : [];
        assert.deepEqual(left.filter((label) => !never.includes(label)), [], kind);
    }
});
