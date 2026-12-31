/**
 * T-CFGNULL: Config panel null-label rendering test.
 */
import test from 'node:test';
import assert from 'node:assert/strict';
import { readFile } from 'node:fs/promises';
import './dom-stub.js';
import { deepText, fieldsOf, settings } from './read.js';
import configPanel, { KNOWN } from '../../src/admin_ui/panels/config.js';

test('T-CFGNULL: null udp_socket_send_buffer renders as "auto (OS default)"', async () => {
    const data = {
        udp_socket_send_buffer: null,
        control_port: 7835,
    };

    const el = document.createElement('div');
    await configPanel.render(el, data);

    assert.equal(settings(el)['Direct UDP Path']['Socket Send Buffer'].textContent, 'auto (OS default)', 'null buffer shows friendly label');
});

test('T-CFGNULL: null udp_socket_recv_buffer renders as "auto (OS default)"', async () => {
    const data = {
        udp_socket_recv_buffer: null,
        control_port: 7835,
    };

    const el = document.createElement('div');
    await configPanel.render(el, data);

    assert.equal(settings(el)['Direct UDP Path']['Socket Receive Buffer'].textContent, 'auto (OS default)', 'null recv buffer shows friendly label');
});

test('T-CFGNULL: numeric buffer values render humanized in MiB', async () => {
    const data = {
        udp_socket_send_buffer: 16777216,
        control_port: 7835,
    };

    const el = document.createElement('div');
    await configPanel.render(el, data);

    // As the udp_*_window values beside it: 16777216 is "16 MiB".
    assert.equal(settings(el)['Direct UDP Path']['Socket Send Buffer'].textContent, '16 MiB', 'numeric buffer humanized to MiB');
});

test('T-CFG-SSH: config panel handles SSH keys without error', async () => {
    const data = {
        control_port: 7835,
        version: '0.5.0',
        ssh_gateway: true,
        ssh_port: 2222,
        ssh_advertise_address: 'ssh.example.com',
        ssh_auth_pubkey: true,
        ssh_auth_password: false
    };

    const el = document.createElement('div');
    await configPanel.render(el, data);

    // Config should render successfully with SSH keys
    assert.ok(el.children.length > 0, 'config panel renders');
});

test('T-CFG-SSH: SSH section keeps labels and values paired', async () => {
    const data = {
        control_port: 7835,
        ssh_gateway: true,
        ssh_auth_pubkey: true,
        ssh_auth_password: false
    };

    const el = document.createElement('div');
    await configPanel.render(el, data);

    const sections = settings(el);
    assert.deepEqual(Object.keys(sections), ['Server', 'SSH Gateway'], 'only the sections with something in them');
    const values = Object.fromEntries(Object.entries(sections['SSH Gateway']).map(([label, value]) => [label, deepText(value)]));
    assert.deepEqual(values, { 'SSH Gateway': 'Yes', 'Public-Key Auth': 'Yes', 'Password Auth': 'No' });
});

test('T-CFG-SSH: a heading spans all the config columns', async () => {
    const css = await readFile(new URL('../../src/admin_ui/style.css', import.meta.url), 'utf8');
    assert.match(css, /\.config-header\s*\{[^}]*grid-column:\s*1\s*\/\s*-1;/s);
});

test('T-CFG-LAYOUT: config cells share a uniform grid row height', async () => {
    const css = await readFile(new URL('../../src/admin_ui/style.css', import.meta.url), 'utf8');

    assert.match(css, /\.config-container\s*\{[^}]*grid-auto-rows:\s*minmax\(3rem,\s*auto\);/s);
    assert.match(css, /\.config-key,\s*\.config-value\s*\{[^}]*align-self:\s*stretch;[^}]*align-items:\s*center;/s);
});

test('T-CFGVER: server_version renders under a readable label', async () => {
    // An operator checking "did my redeploy land?" reads this row. The raw key
    // is machine-shaped; the panel must show the pretty label and the build
    // string verbatim (no truncation, no badge — it is neither boolean nor
    // a byte count).
    const data = { server_version: '1.0.0 - main - d3660eb6', control_port: 7835 };

    const el = document.createElement('div');
    await configPanel.render(el, data);

    assert.equal(settings(el).Server['Server Version'].textContent, '1.0.0 - main - d3660eb6');
});

test('T-CFG-WORDS: every setting the server sends has a name and an explanation', async () => {
    const known = new Set(KNOWN);
    const sent = await fieldsOf('ConfigView');
    assert.ok(sent.length > 50, 'the fields were read');
    assert.deepEqual(sent.filter((field) => !known.has(field)), [], 'without words');
    assert.deepEqual(KNOWN.filter((field) => !sent.includes(field)), [], 'words for something that is not sent');
});

test('T-CFG-WORDS: a setting without words is shown all the same', async () => {
    const el = document.createElement('div');
    await configPanel.render(el, { control_port: 7835, brand_new: 5, another: { a: 1 } });
    const { Other } = settings(el);
    assert.equal(Other.brand_new.textContent, '5');
    assert.equal(Other.another.textContent, '{"a":1}');
});

test('T-CFG-OFF: of a service that is off only that is told', async () => {
    const el = document.createElement('div');
    await configPanel.render(el, {
        udp: true, vpn_enabled: false, vpn_pool: '10.99.0.0/16', vpn_max_links: 32, vhost_enabled: true, vhost_base_domain: null,
    });
    const { VPN, Vhosts } = settings(el);
    assert.deepEqual(Object.keys(VPN), ['VPN']);
    assert.equal(deepText(VPN.VPN), 'No');
    assert.equal(Vhosts['Base Domain'].textContent, '\u2014', 'on, but not set');
});

test('T-CFG-UNITS: zero is no limit, and sizes and times have their unit', async () => {
    const el = document.createElement('div');
    await configPanel.render(el, {
        max_conns: 1024, max_conns_per_tunnel: 0, max_conns_per_ip: 60, udp_direct_slots: null,
        udp_stream_receive_window: '16MiB', direct_quic_keepalive_ms: 3000, vpn_punch_timeout: 10, vpn_hub_prefix: 24,
        web_transfer_enabled: true, web_transfer_relay_rate_bytes_per_second: 0, web_transfer_max_offer_bytes: 1024 ** 4,
    });
    const all = Object.assign({}, ...Object.values(settings(el)));
    const said = Object.fromEntries(Object.entries(all).map(([label, value]) => [label, deepText(value)]));
    assert.equal(said.Connections, '1,024');
    assert.equal(said['Connections Per Tunnel'], 'no limit');
    assert.equal(said['Connections Per Address'], '60');
    assert.equal(said['Places In The Memory Budget'], 'no budget set');
    assert.equal(said['Window Of A Transfer'], '16 MiB');
    assert.equal(said['Sign Of Life Every'], '3 s');
    assert.equal(said['Direct Path Within'], '10s');
    assert.equal(said['Size Of A Hub'], '/24');
    assert.equal(said['Speed Of Those'], 'no limit');
    assert.equal(said['Size Of An Offer'], '1 TB');
});

test('T-CFG-FASTLINK: the fast links are told in words, never as an object', async () => {
    const draw = async (fast_link) => {
        const el = document.createElement('div');
        await configPanel.render(el, { fast_link });
        return settings(el)['Fast Links']['Fast Links'];
    };
    const on = await draw({ host: 'fast.example.com', wait_timeout_seconds: 3600, max_active: 1, replay_window_bytes: 4 * 1024 ** 2 });
    assert.equal(on.children.length, 4, 'one line for each');
    const said = deepText(on);
    for (const words of ['https://fast.example.com', 'waits 1h', '1 upload at', '4 MB']) assert.ok(said.includes(words), words);
    assert.equal(deepText(await draw(null)), 'off');
});
