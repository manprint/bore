/** T-MET24: the last 24 hours, and the words of the metrics. */
import test from 'node:test';
import assert from 'node:assert/strict';
import './dom-stub.js';
import { byClass, deepText, fieldsOf } from './read.js';
import metricsPanel, { KNOWN, roundTopOfBytes } from '../../src/admin_ui/panels/metrics.js';

async function draw(data) {
    const el = document.createElement('div');
    await metricsPanel.render(el, data);
    return el;
}

const NOW = Math.floor(Date.now() / 1000 / 900) * 900;
const quarter = (ago, more) => ({ at: NOW - ago * 900, tx_bytes: 0, rx_bytes: 0, most_connections: 0, ...more });

test('T-MET24: 96 bars of a quarter of an hour, with what is not known told apart', async () => {
    const el = await draw({ last_day: [
        quarter(3, { tx_bytes: 3 * 1024 ** 2, rx_bytes: 1024 ** 2, most_connections: 7 }), quarter(2), quarter(1), quarter(0, { tx_bytes: 1024 ** 2, most_connections: 4 }),
    ] });
    const [traffic, connections] = byClass(el, 'fw-chart');
    const bars = byClass(traffic, 'fw-column');
    assert.equal(bars.length, 96);
    assert.equal(bars.filter((bar) => bar.classList.contains('fw-unknown')).length, 92, 'before the server was counting');
    assert.match(bars[92].attributes['aria-label'], /3\.00 MB sent, 1\.00 MB received|3 MB sent, 1 MB received/);
    assert.match(bars[93].attributes['aria-label'], /no traffic/);
    assert.match(deepText(traffic), /sent: 4\.00 MB/);
    assert.match(deepText(traffic), /Each bar is 15 minutes/);
    assert.match(deepText(connections), /open at the same time, at most: 7/, 'the highest, not the sum');
    const axis = deepText(byClass(traffic, 'fw-axis')[0]);
    assert.equal(axis, '4 MB2 MB0 B', 'half of the top is a round number too');
});

test('T-MET24: a server that keeps nothing has no charts', async () => {
    assert.equal(byClass(await draw({ uptime_secs: 5 }), 'fw-chart').length, 0);
    assert.equal(byClass(await draw({ uptime_secs: 5, last_day: [] }), 'fw-chart').length, 0);
});

test('T-MET24: the top of an axis of bytes is a power of two that holds the highest', () => {
    assert.equal(roundTopOfBytes(1), 2);
    assert.equal(roundTopOfBytes(1024), 1024);
    assert.equal(roundTopOfBytes(1025), 2048);
    assert.equal(roundTopOfBytes(700 * 1024 ** 2), 1024 ** 3);
});

test('T-MET-WORDS: every number the server sends has a name and an explanation', async () => {
    // Told with others, or by a chart; `ts` by the top of the page.
    const elsewhere = ['ts', 'last_day', 'fast_link', 'conn_slots_used', 'conn_slots_total', 'udp_tunnels', 'udp_tunnels_direct', 'direct_budget_refusals'];
    const sent = await fieldsOf('MetricsView');
    assert.ok(sent.length > 20, 'the fields were read');
    assert.deepEqual(sent.filter((field) => !KNOWN.includes(field) && !elsewhere.includes(field)), []);
});

test('T-MET-WORDS: each number says if it is of now or since the server started', async () => {
    const el = await draw({ uptime_secs: 60, active_connections: 3, conn_slots_used: 9, conn_slots_total: 1024, auth_failures: 0, udp_tunnels: 4, udp_tunnels_direct: 1 });
    const rows = Object.fromEntries(byClass(el, 'metric-row').map(({ _html: html }) => {
        const part = (name) => html.match(new RegExp(`metric-${name}">([^<]*)<`))[1];
        return [part('name'), [part('value'), part('when')]];
    }));
    assert.deepEqual(rows, {
        Uptime: ['1m', ''], 'Active Connections': ['3', 'now'], 'Places Taken': ['9 of 1,024', 'now'],
        'Auth Failures': ['0', 'since start'], 'Tunnels On UDP': ['1 of 4', 'now'],
    });
});
