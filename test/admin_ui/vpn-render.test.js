/**
 * T-VPNRENDER: VPN panel render test — verifies the grouped card structure
 * (header with mode and path, one box per side), flags, uptime, and hub roster.
 *
 * The panel groups listener + connector(s) by link id; each side is a
 * `.vpn-side` block inside `.vpn-link-sides`, and the mode badge lives in the
 * `.vpn-link-header`. Role grouping keys on the backend's lowercase role
 * strings ("vpnlistener"/"vpnconnector").
 */
import test from 'node:test';
import assert from 'node:assert/strict';
import './dom-stub.js';
import { byClass, deepText, pairs, rowsOf } from './read.js';
import { closeModal } from '../../src/admin_ui/modal.js';
import vpnPanel from '../../src/admin_ui/panels/vpn.js';

function cardOf(el) {
    const container = el.children[0];
    assert.ok(container, 'container rendered');
    const card = container.children[0];
    assert.ok(card.classList.contains('vpn-link-card'), 'card has vpn-link-card class');
    return card;
}

test('T-VPNRENDER: vpn panel renders path badge and mode with uptime', async () => {
    const data = {
        links: [
            {
                id: 1,
                link_id: 'site-a',
                role: 'vpnlistener',
                peer: '192.168.1.100:50000',
                overlay: '10.99.0.1/32',
                advertised: ['10.0.0.0/8'],
                carriers: 1,
                direct: true,
                path: 'direct',
                relay_tx_bytes: 1024,
                relay_rx_bytes: 2048,
                uptime_secs: 3600,
                mode: '1:1',
                auto_reconnect: true,
                relay_only: false,
                pin_mtu: false,
                forward_accept: false,
                nat_masquerade: false,
                route_policy: null
            }
        ]
    };

    const el = document.createElement('div');
    await vpnPanel.render(el, data);

    const card = cardOf(el);

    // Header carries the link id + the mode badge.
    const header = card.children[0];
    assert.ok(header.classList.contains('vpn-link-header'), 'header has correct class');
    assert.ok(header.innerHTML.includes('site-a'), 'link id in header');
    assert.ok(header.innerHTML.includes('1:1'), 'mode badge in header');
    // Nobody has connected: there is no path yet, whatever the row says.
    assert.ok(deepText(header).includes('waiting for the other side'));

    const body = card.children[1];
    assert.ok(body.classList.contains('vpn-link-sides'), 'sides container present');
    const side = body.children[0];
    assert.ok(side.classList.contains('vpn-side'), 'side block present');
    assert.equal(pairs(side).get('Uptime'), '1h');
    assert.equal(pairs(side).get('Exposes'), '10.0.0.0/8');
    assert.ok(deepText(side).startsWith('Listener10.99.0.1'), 'its address, without the prefix');
});

test('T-VPNRENDER: vpn panel renders connector flags when set', async () => {
    const data = {
        links: [
            {
                id: 1,
                link_id: 'site-a',
                role: 'vpnconnector',
                peer: '10.0.0.1:50001',
                overlay: '10.99.0.2/32',
                advertised: ['192.168.0.0/24'],
                carriers: 2,
                direct: false,
                path: 'relay',
                relay_tx_bytes: 5000,
                relay_rx_bytes: 10000,
                uptime_secs: 7200,
                mode: '1:1',
                auto_reconnect: true,
                relay_only: true,
                pin_mtu: true,
                mtu: 1350,
                forward_accept: true,
                nat_masquerade: true,
                route_policy: 'accept-all'
            }
        ]
    };

    const el = document.createElement('div');
    await vpnPanel.render(el, data);

    const side = cardOf(el).children[1].children[0];
    assert.equal(pairs(side).get('Flags'), 'Relay-Only Pin-MTU Forward-Accept NAT-Masquerade Auto-reconnect x2 carriers');
    assert.equal(pairs(side).get('MTU'), '1350, fixed');
});

test('T-VPNRENDER: vpn panel omits flags section when all false', async () => {
    const data = {
        links: [
            {
                id: 1,
                link_id: 'site-a',
                role: 'vpnconnector',
                peer: '10.0.0.1:50001',
                overlay: '10.99.0.2/32',
                advertised: [],
                carriers: 1,
                direct: false,
                path: 'relay',
                relay_tx_bytes: 0,
                relay_rx_bytes: 0,
                uptime_secs: 100,
                mode: '1:1',
                auto_reconnect: false,
                relay_only: false,
                pin_mtu: false,
                mtu: null,
                forward_accept: false,
                nat_masquerade: false,
                route_policy: null
            }
        ]
    };

    const el = document.createElement('div');
    await vpnPanel.render(el, data);

    const side = cardOf(el).children[1].children[0];
    assert.ok(!pairs(side).has('Flags'), 'Flags section omitted when all false');
});

test('T-VPNRENDER: vpn panel handles hub mode', async () => {
    const data = {
        links: [
            {
                id: 1,
                link_id: 'hub-a',
                role: 'vpnlistener',
                peer: '192.168.1.100:50000',
                overlay: '10.99.0.1/32',
                advertised: [],
                carriers: 1,
                direct: true,
                path: 'direct',
                relay_tx_bytes: 0,
                relay_rx_bytes: 0,
                uptime_secs: 50,
                mode: 'hub',
                auto_reconnect: true,
                relay_only: false,
                pin_mtu: false,
                forward_accept: false,
                nat_masquerade: false,
                route_policy: null,
                hub_peers: [
                    {
                        peer_id: 1,
                        overlay: '10.99.0.2/32',
                        peer: '10.0.0.2:50001',
                        advertised: ['10.1.0.0/16']
                    }
                ]
            }
        ]
    };

    const el = document.createElement('div');
    await vpnPanel.render(el, data);

    const card = cardOf(el);
    // Mode badge shows "hub" in the header.
    assert.ok(card.children[0].innerHTML.includes('hub'), 'hub mode rendered in header');
    // Its clients are told by their own rows, not by the list of the listener.
    assert.ok(deepText(card).includes('no client yet'));
});

test('T-VPNRENDER: vpn panel handles missing path field (fallback to direct bool)', async () => {
    const data = {
        links: [
            {
                id: 1,
                link_id: 'site-a',
                role: 'vpnconnector',
                peer: '10.0.0.1:50001',
                overlay: null,
                advertised: [],
                carriers: 1,
                direct: true,
                // path field is missing — should fall back to direct bool
                relay_tx_bytes: 0,
                relay_rx_bytes: 0,
                uptime_secs: 10,
                mode: '1:1',
                auto_reconnect: false,
                relay_only: false,
                pin_mtu: false,
                forward_accept: false,
                nat_masquerade: false,
                route_policy: null
            }
        ]
    };

    const el = document.createElement('div');
    await vpnPanel.render(el, data);

    assert.ok(deepText(cardOf(el).children[0]).includes('direct'), 'fallback to direct bool works');
});

test('T-VPNRENDER: vpn panel with empty links shows empty state', async () => {
    const data = { links: [] };

    const el = document.createElement('div');
    await vpnPanel.render(el, data);

    assert.ok(el.innerHTML.includes('No VPN links active'), 'empty state message shown');
});

// ─── Links as the server sends them ──────────────────────────────────────────

const ROW = {
    peer: '192.0.2.1:50000', advertised: [], carriers: 1, direct: false, path: 'relay', mode: '1:1',
    relay_tx_bytes: 0, relay_rx_bytes: 0, uptime_secs: 60, mtu: 1350, notes: null, route_policy: null,
    client_version: '2.2.0 - main - 17b9091a', client_version_status: 'same',
};
const listener = (id, more) => ({ ...ROW, id: 1, link_id: id, role: 'vpnlistener', overlay: '10.99.0.1/30', ...more });
const connector = (id, more) => ({ ...ROW, id: 2, link_id: id, role: 'vpnconnector', overlay: '10.99.0.2/30', ...more });

async function draw(...links) {
    const el = document.createElement('div');
    await vpnPanel.render(el, { links });
    return byClass(el, 'vpn-link-card');
}

const head = (card) => deepText(byClass(card, 'vpn-link-header')[0]);

test('T-VPNRENDER: the traffic is that of the connector, and says what is not in it', async () => {
    const both = { relay_tx_bytes: 100 * 1024, relay_rx_bytes: 50 * 1024 };
    const [relayed] = await draw(listener('a', both), connector('a', both));
    const said = (card) => deepText(byClass(card, 'vpn-traffic')[0]);
    assert.equal(said(relayed).trim(), 'Through the server: 100.00 KB to the connector, 50.00 KB from it.');
    const [direct] = await draw(listener('a', { path: 'direct' }), connector('a', { path: 'direct' }));
    assert.match(said(direct), /over the direct path does not pass through the server/);
    const [alone] = await draw(listener('a'));
    assert.equal(byClass(alone, 'vpn-traffic').length, 0, 'nobody to talk to');
});

test('T-VPNRENDER: a relay that nobody asked for stands out, one that was asked for does not', async () => {
    const colour = async (...links) => {
        const [card] = await draw(...links);
        return byClass(card, 'badge').find((el) => deepText(el) === 'relay').className;
    };
    assert.match(await colour(listener('a'), connector('a')), /badge-warning/);
    assert.match(await colour(listener('a'), connector('a', { relay_only: true })), /badge-default/);
    assert.match(await colour(listener('a', { relay_only: true }), connector('a')), /badge-default/, 'the other side asked');
});

test('T-VPNRENDER: a hub has one box for itself and a line for each client', async () => {
    const hub = listener('h', {
        mode: 'hub', overlay: '10.99.1.1/24', advertised: ['10.70.0.0/24'], max_clients: 5,
        hub_peers: [{ peer_id: 7, overlay: '10.99.1.3' }, { peer_id: 4, overlay: '10.99.1.2' }],
    });
    const [card] = await draw(
        hub,
        connector('h', { id: 2, mode: 'hub', overlay: '10.99.1.2/24', path: 'direct', relay_rx_bytes: 80 }),
        connector('h', { id: 3, mode: 'hub', overlay: '10.99.1.3/24', relay_tx_bytes: 2048, route_policy: 'refuse-all', notes: 'spoke' }),
    );
    assert.equal(head(card), 'hhub1 of 2 direct2 of 5 clients');
    assert.equal(byClass(card, 'vpn-side').length, 1);
    const [first, second] = rowsOf(card).map((row) => Object.fromEntries(Object.entries(row).map(([name, cell]) => [name, deepText(cell)])));
    assert.deepEqual([first['#'], first.Address, first.Path, first['From It']], ['4', '10.99.1.2', 'direct', '80 B']);
    assert.deepEqual([second['#'], second.Address, second.Path, second['To It'], second.Notes], ['7', '10.99.1.3', 'relay', '2.00 KB', 'spoke']);
    assert.equal(second.Takes, 'none, as asked');
});

test('T-VPNRENDER: links are in the order of their id, each with its two sides', async () => {
    const cards = await draw(connector('b'), listener('c'), listener('b'), connector('a', { overlay: null }));
    assert.deepEqual(cards.map(head), ['a1:1relay1 side', 'b1:1relay2 sides', 'c1:1waiting for the other side1 side']);
    const roles = byClass(cards[1], 'vpn-role').map(deepText);
    assert.deepEqual(roles, ['Listener', 'Connector']);
    assert.ok(deepText(cards[0]).includes('no address yet'));
});

test('T-VPNRENDER: the networks taken are said in words', async () => {
    const taken = async (route_policy, role = connector) => {
        const [card] = await draw(listener('a', { advertised: ['10.1.0.0/24'], route_policy: role === listener ? route_policy : null }),
            connector('a', { advertised: ['10.2.0.0/24'], route_policy: role === connector ? route_policy : null }));
        return pairs(byClass(card, 'vpn-side')[role === listener ? 0 : 1]).get('Takes');
    };
    assert.equal(await taken('accept-all'), 'all those the other side exposes');
    assert.equal(await taken('refuse-all'), 'none, as asked');
    assert.equal(await taken('accept:2'), 'only those in its list of 2 networks');
    assert.equal(await taken('accept:1,refuse:1'), 'only those in its list of 1 network, not those in its list of 1 refused network');
    assert.equal(await taken(null), 'none: it was not told to', 'a connector takes nothing by itself');
    assert.equal(await taken(null, listener), 'not reported by this version', 'a listener takes everything by itself');
});

test('T-VPNRENDER: the detail has every option, and says when a client is too old to tell', async () => {
    const detail = async (link) => {
        closeModal();
        const [card] = await draw(link);
        byClass(card, 'vpn-side')[0].dispatch('click');
        const modal = document.body.children.at(-1);
        const found = { rows: pairs(modal), text: deepText(modal) };
        closeModal();
        return found;
    };
    const full = await detail(connector('a', {
        nat_udp_port: 42000, forward_accept: true, firewall: 'vpn/a.yml', firewall_state: 'active',
        options: {
            auto_reconnect: true, tun_queues: 4, no_route_manage: true, stun_server: 'stun.example.com:3478',
            upnp: true, try_port_prediction: false, nat_udp_release_timeout: 90,
        },
    }));
    const expected = {
        'Auto Reconnect': 'Yes', 'TUN Queues': '4', 'Routes Managed By': 'hand: --no-route-manage', 'Forward Accept': 'Yes',
        'STUN Server': 'stun.example.com:3478', 'UPnP': 'Yes', 'Port Prediction': 'No', 'NAT UDP Preferred Port': '42000',
        'Tries That Port Again': 'after 1m 30s, when a router has changed it', 'Path In Use': 'relay', 'Carriers': '1',
    };
    for (const [label, value] of Object.entries(expected)) assert.equal(full.rows.get(label), value, label);
    assert.match(full.rows.get('Firewall Rules'), /vpn\/a\.yml$/);

    const old = await detail(connector('a', { options: null }));
    assert.ok(!old.rows.has('UPnP') && !old.rows.has('Auto Reconnect'), 'not told is not No');
    assert.match(old.text, /older than 2\.2\.0/);
});

test('T-VPNRENDER: the detail of a listener does not make up a path', async () => {
    const pathOf = async (...links) => {
        closeModal();
        const [card] = await draw(...links);
        byClass(card, 'vpn-side')[0].dispatch('click');
        const rows = pairs(document.body.children.at(-1));
        closeModal();
        return [rows.get('Path In Use'), rows.get('Takes')];
    };
    const hub = { mode: 'hub', max_clients: 3, route_policy: 'accept-all' };
    assert.deepEqual(await pathOf(listener('a', { route_policy: 'accept-all' })), ['none: nobody has connected', 'all those the other side exposes']);
    assert.deepEqual(await pathOf(listener('a', hub), connector('a', { mode: 'hub' })), ['each client has its own', 'none: a hub takes no networks from its clients']);
    assert.equal((await pathOf(listener('a'), connector('a', { path: 'direct' })))[0], 'direct', 'one path, whichever side is asked');
});

test('T-VPNRENDER: the text of a client is never read as HTML', async () => {
    const evil = '<img src=x onerror=alert(1)>';
    const [card] = await draw(listener('a', { notes: evil }), connector(evil, { notes: evil }));
    const parsed = [];
    const walk = (node) => { if (node._html) parsed.push(node._html); node.children.forEach(walk); };
    walk(card);
    assert.ok(parsed.every((html) => !html.includes('<img')), parsed.join());
});
