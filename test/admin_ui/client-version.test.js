/**
 * T-CLIENTVER: the "Client Version" column.
 *
 * One rule (`clientVersionInfo`) and one renderer (`versionCell`) serve every
 * section, the VPN cards and the detail modal — the tests below pin the rule
 * once and then check that each surface actually goes through it, so a section
 * cannot drift into its own formatting.
 *
 * The verdict itself (`older`, `newer`, …) is the server's
 * (`client_version_status`); the SPA only chooses how loud to be about it.
 */
import test from 'node:test';
import assert from 'node:assert/strict';
import './dom-stub.js';
import { clientVersionInfo, versionCell } from '../../src/admin_ui/ui.js';
import { detailRows } from '../../src/admin_ui/modal.js';
import tunnelsPanel from '../../src/admin_ui/panels/tunnels.js';
import vhostPanel from '../../src/admin_ui/panels/vhost.js';
import secretPanel from '../../src/admin_ui/panels/secret.js';
import sshJumpPanel from '../../src/admin_ui/panels/ssh-jump.js';
import vpnPanel from '../../src/admin_ui/panels/vpn.js';

const SAME = { client_version: '1.5.0 - main - 0123abcd', client_version_status: 'same' };
const OLDER = { client_version: '1.4.2 - dev - 17b9091a', client_version_status: 'older' };
const NEWER = { client_version: '1.6.0-rc.1 - dev - feedbeef', client_version_status: 'newer' };
const OTHER_BUILD = { client_version: '1.5.0 - dev - 89abcdef', client_version_status: 'different-build' };
const SSH = { client_version: 'SSH-2.0-OpenSSH_9.6p1 Ubuntu-3ubuntu13.5', client_version_status: 'ssh', transport: 'ssh' };
const LEGACY = { client_version: null, client_version_status: 'unknown' };

function deepText(node) {
    let t = node.textContent || '';
    if (node.children) for (const c of node.children) t += deepText(c);
    return t;
}

/** Elements carrying `cls` anywhere under `node` (the stub has no selector engine). */
function byClass(node, cls, out = []) {
    if (node.classList && node.classList.contains(cls)) out.push(node);
    if (node.children) for (const c of node.children) byClass(c, cls, out);
    return out;
}

// ---------------------------------------------------------------------------
// The rule
// ---------------------------------------------------------------------------

test('T-CLIENTVER: a bore version splits into version and build', () => {
    const info = clientVersionInfo(SAME);
    assert.equal(info.state, 'reported');
    assert.equal(info.main, '1.5.0');
    assert.equal(info.build, 'main · 0123abcd');
    assert.equal(info.tag, null, 'the server\'s own build is not flagged');
    assert.ok(info.title.startsWith(SAME.client_version), 'tooltip leads with the string as reported');
});

test('T-CLIENTVER: only a build that differs from the server is tagged', () => {
    assert.deepEqual(clientVersionInfo(OLDER).tag, { label: 'older', kind: 'warning' });
    assert.deepEqual(clientVersionInfo(NEWER).tag, { label: 'newer', kind: 'primary' });
    assert.deepEqual(clientVersionInfo(OTHER_BUILD).tag, { label: 'other build', kind: 'default' });
    assert.equal(clientVersionInfo(SAME).tag, null);
    // A pre-release keeps its suffix in the prominent part.
    assert.equal(clientVersionInfo(NEWER).main, '1.6.0-rc.1');
});

test('T-CLIENTVER: tag kinds are ones the stylesheet defines', async () => {
    const { readFile } = await import('node:fs/promises');
    const css = await readFile(new URL('../../src/admin_ui/style.css', import.meta.url), 'utf8');
    for (const entry of [OLDER, NEWER, OTHER_BUILD]) {
        const { kind } = clientVersionInfo(entry).tag;
        assert.ok(css.includes(`.badge-${kind} {`), `.badge-${kind} is styled`);
    }
    for (const cls of ['.client-version {', '.cv-main {', '.cv-build {', '.cv-tag {', '.client-version.cv-inline {', '.client-version.cv-unreported .cv-main {']) {
        assert.ok(css.includes(cls), `${cls} is styled`);
    }
});

test('T-CLIENTVER: an SSH identification string is shown as the SSH client it is', () => {
    const info = clientVersionInfo(SSH);
    assert.equal(info.state, 'ssh');
    assert.equal(info.main, 'OpenSSH_9.6p1');
    assert.equal(info.build, 'SSH-2.0 · Ubuntu-3ubuntu13.5');
    assert.equal(info.tag, null, 'an SSH client is never older/newer than a bore server');

    const bare = clientVersionInfo({ client_version: 'SSH-2.0-PuTTY_Release_0.81', client_version_status: 'ssh' });
    assert.equal(bare.main, 'PuTTY_Release_0.81');
    assert.equal(bare.build, 'SSH-2.0');
});

test('T-CLIENTVER: a client that reports nothing reads "not reported", never blank', () => {
    for (const entry of [LEGACY, {}, { client_version: '   ' }, { client_version: undefined }]) {
        const info = clientVersionInfo(entry);
        assert.equal(info.state, 'unreported');
        assert.equal(info.main, '—');
        assert.equal(info.build, 'not reported');
        assert.equal(info.tag, null);
    }
});

test('T-CLIENTVER: an unrecognised status degrades to "shown as reported"', () => {
    const info = clientVersionInfo({ client_version: 'banana', client_version_status: 'something-new' });
    assert.equal(info.state, 'reported');
    assert.equal(info.main, 'banana');
    assert.equal(info.build, '');
    assert.equal(info.tag, null);
});

// ---------------------------------------------------------------------------
// The renderer
// ---------------------------------------------------------------------------

test('T-CLIENTVER: versionCell lays out version, build, tag — in reading order', () => {
    const cell = versionCell(OLDER);
    assert.ok(cell.classList.contains('client-version'));
    assert.ok(cell.classList.contains('cv-reported'));
    assert.ok(!cell.classList.contains('cv-inline'), 'stacked by default');
    const parts = cell.children.filter(c => c.tagName === 'SPAN');
    assert.deepEqual(parts.map(p => p.textContent), ['1.4.2', 'dev · 17b9091a', 'older']);
    assert.ok(parts[0].classList.contains('cv-main'));
    assert.ok(parts[1].classList.contains('cv-build'));
    assert.ok(parts[2].classList.contains('cv-tag') && parts[2].classList.contains('badge-warning'));
    assert.ok(cell.getAttribute('title').includes(OLDER.client_version));

    assert.ok(versionCell(OLDER, { inline: true }).classList.contains('cv-inline'));
    assert.ok(versionCell(LEGACY).classList.contains('cv-unreported'));
    assert.ok(versionCell(SSH).classList.contains('cv-ssh'));
    assert.equal(byClass(versionCell(SAME), 'cv-tag').length, 0, 'no tag on the server\'s own build');
});

test('T-CLIENTVER: a hostile version string is text, never markup', () => {
    const hostile = { client_version: '<img src=x onerror=alert(1)> - <b>dev</b>', client_version_status: 'unknown' };
    const cell = versionCell(hostile);
    for (const part of cell.children) {
        assert.equal(part._html, '', 'set through textContent, not innerHTML');
    }
    assert.equal(byClass(cell, 'cv-main')[0].textContent, '<img src=x onerror=alert(1)>');
});

// ---------------------------------------------------------------------------
// Every surface goes through it
// ---------------------------------------------------------------------------

/** { headers, cells } of the first data row of the first <table> under `el`. */
function firstTable(node) {
    if (node.tagName === 'TABLE') return node;
    for (const c of node.children || []) {
        const t = firstTable(c);
        if (t) return t;
    }
    return null;
}

function versionColumn(el) {
    const table = firstTable(el);
    assert.ok(table, 'panel rendered a table');
    const headers = Array.from(table.children[0].children[0].children).map(th => th.textContent);
    const idx = headers.indexOf('Client Version');
    assert.ok(idx >= 0, `"Client Version" header present in [${headers.join(', ')}]`);
    assert.equal(headers[idx - 1], 'Peer', 'the version sits next to the peer it describes');
    const row = table.children[1].children[0];
    assert.equal(row.children.length, headers.length, 'one cell per header');
    return row.children[idx];
}

const TABLE_PANELS = [
    ['Public', tunnelsPanel, { id: 1, public_port: 9000, peer: '203.0.113.7:5000', active: 0, carriers: 1 }],
    ['Vhost', vhostPanel, { subdomain: 'app', peer: '203.0.113.7:5000', active: 0, carriers: 1 }],
    ['Secret', secretPanel, { id: 1, role: 'secretprovider', secret_id: 'db', peer: '203.0.113.7:5000' }],
    ['Jump Hosts', sshJumpPanel, { id: 1, hostname: 'vm.ssh.example', ssh_port: 22, peer: '203.0.113.7:5000' }],
];

for (const [name, panel, base] of TABLE_PANELS) {
    test(`T-CLIENTVER: ${name} table has the column, rendered by versionCell`, async () => {
        const el = document.createElement('div');
        await panel.render(el, [{ ...base, ...OLDER }]);
        const cell = versionColumn(el);
        const rendered = byClass(cell, 'client-version');
        assert.equal(rendered.length, 1, 'exactly one version element in the cell');
        assert.equal(deepText(cell).replace(/\s+/g, ' ').trim(), '1.4.2 dev · 17b9091a older');
    });

    test(`T-CLIENTVER: ${name} row from a client that reports nothing still renders`, async () => {
        const el = document.createElement('div');
        await panel.render(el, [{ ...base }]); // an entry with neither field
        const cell = versionColumn(el);
        assert.ok(byClass(cell, 'cv-unreported').length === 1);
        assert.ok(deepText(cell).includes('not reported'));
    });
}

test('T-CLIENTVER: VPN sides and hub peers show their own client version', async () => {
    const el = document.createElement('div');
    await vpnPanel.render(el, {
        links: [
            {
                id: 1, link_id: 'site-a', role: 'vpnlistener', peer: '203.0.113.7:5000', overlay: '10.99.0.1/25',
                mode: 'hub', path: 'relay', ...SAME,
                hub_peers: [{ peer_id: 1, overlay: '10.99.0.2/32', peer: '198.51.100.9:4000', advertised: [], ...OLDER }],
            },
            { id: 2, link_id: 'site-a', role: 'vpnconnector', peer: '198.51.100.9:4000', overlay: '10.99.0.2/32', path: 'relay', ...OLDER },
        ],
    });
    const sides = byClass(el, 'vpn-side');
    assert.equal(sides.length, 2);
    assert.ok(sides[0].innerHTML.includes('Client Version:'), 'labelled on the side');
    assert.ok(sides[0].innerHTML.includes('1.5.0'), 'listener shows its own version');
    assert.ok(sides[1].innerHTML.includes('1.4.2') && sides[1].innerHTML.includes('older'), 'connector shows its own');
    assert.ok(sides[0].innerHTML.includes('cv-inline'), 'one-line variant inside a card');

    const peers = byClass(el, 'vpn-peer-row');
    assert.equal(peers.length, 1);
    assert.ok(peers[0].innerHTML.includes('vpn-peer-version'));
    assert.ok(peers[0].innerHTML.includes('1.4.2'), 'hub roster shows the spoke\'s version');
});

test('T-CLIENTVER: the detail modal folds version + status into one row', () => {
    // The API appends the two keys last; the row belongs under "Peer".
    const rows = detailRows({ id: 7, peer: '203.0.113.7:5000', notes: null, ...OLDER });
    const labels = rows.map(r => r.label);
    assert.deepEqual(labels, ['Id', 'Peer', 'Client Version', 'Notes']);
    assert.ok(!labels.includes('Client Version Status'), 'the raw status key gets no row');
    const value = rows[2].value;
    assert.ok(value.classList.contains('client-version') && value.classList.contains('cv-inline'));
    assert.equal(deepText(value).replace(/\s+/g, ' ').trim(), '1.4.2 dev · 17b9091a older');

    // An entry from a client that reports nothing: the row is there and says so.
    const legacy = detailRows({ ...LEGACY });
    assert.deepEqual(legacy.map(r => r.label), ['Client Version']);
    assert.ok(deepText(legacy[0].value).includes('not reported'));
});
