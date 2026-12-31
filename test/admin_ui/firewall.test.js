/**
 * The Firewall panel: what it shows of the rules and of the events, that
 * nothing a visitor sends becomes HTML, and that a refresh does not disturb who
 * is using it.
 */
import './dom-stub.js';
import test from 'node:test';
import assert from 'node:assert/strict';
import registry from '../../src/admin_ui/registry.js';
import panel, {
    bars, country, createFirewallView, gist, target, verdictText,
} from '../../src/admin_ui/panels/firewall.js';
import { countryRow } from '../../src/admin_ui/firewall/pieces.js';
import { flagBadges } from '../../src/admin_ui/ui.js';
import jumpPanel from '../../src/admin_ui/panels/ssh-jump.js';
import vpnPanel from '../../src/admin_ui/panels/vpn.js';

const HOSTILE = '<img src=x onerror=alert(1)>&"\'';
const NOTHING = { blocked: 0, would_block: 0, counted: 0, closed: 0 };

function rules(change = {}) {
    return {
        enabled: true,
        dir: '/firewall',
        files: [
            {
                file: 'vhosts/avic.yml', kind: 'vhost', name: 'avic', state: 'active',
                loaded: 1_796_000_000, in_use: true,
                last_24h: { ...NOTHING, blocked: 12, closed: 1 },
                rules: {
                    mode: 'enforce', status: 403, allow: ['country:IT', 'list:office'],
                    paths: [{ path: '/admin', allow: ['list:office'] }],
                    waf: { core: { action: 'block', rules: { NoUserAgent_HEADER: 'count' } } },
                    waf_except: ['private'],
                },
            },
            {
                file: 'vhosts/_default.yml', kind: 'vhost', name: null, state: 'monitoring',
                loaded: 1_796_000_000, in_use: false, last_24h: NOTHING,
                rules: { mode: 'monitor', status: 403, deny: ['country:US'] },
            },
            { file: 'lists.yml', kind: null, name: null, state: 'active', in_use: true, last_24h: NOTHING },
        ],
        lists: [{ name: 'office', entries: ['198.51.100.9'] }],
        unused: [],
        data: [
            { what: 'countries', file: '/data/country.mmdb', kind: 'DBIP', made: Math.floor(Date.now() / 1000) },
            { what: 'attackers', file: '/data/attackers.txt', kind: '9 networks', made: Math.floor(Date.now() / 1000) },
            { what: 'scanners', file: null, kind: '', made: null },
        ],
        patterns: 'OWASP CRS 4.32.0',
        ...change,
    };
}

const EVENT = {
    ip: '203.0.113.7', country: 'US', kind: 'vhost', name: 'avic', request: `GET /${HOSTILE}`,
    rule: 'not in allow', outcome: 'blocked', first: 1_796_000_000, last: 1_796_000_100, count: 3,
};

/** Every element under `el`, itself included. */
function all(el) {
    return [el, ...el.children.flatMap(all)];
}

function words(el) {
    return all(el).map((e) => e.textContent).filter(Boolean).join(' ');
}

function find(el, tag, label) {
    return all(el).find((e) => e.tagName === tag && (label == null || words(e) === label));
}

/** A view whose questions to the server are answered by `answers`. */
function open(answers = {}) {
    const asked = [];
    const view = createFirewallView(async (url) => {
        asked.push(url);
        const page = url.split('?')[0].split('/').pop();
        const answer = answers[page];
        return typeof answer === 'function' ? answer(url) : answer;
    });
    return { view, asked, root: view.root };
}

const settle = () => new Promise((resolve) => setTimeout(resolve, 0));

test('the panel is in the menu and refreshes often', () => {
    assert.ok(registry.includes(panel));
    assert.equal(panel.endpoint, '/admin/api/v1/firewall');
    assert.equal(panel.refreshMs, 5000);
    assert.equal(panel.keepsView, true);
});

test('without a firewall it says what that means', async () => {
    const el = document.createElement('div');
    await panel.render(el, { enabled: false });
    assert.match(words(el), /everyone may reach everything/);
    assert.match(words(el), /--firewall-dir/);
});

test('the rules are shown with what they did', async () => {
    const { view, root } = open();
    await view.update(rules());
    const said = words(root);
    assert.match(said, /vhost avic/);
    assert.match(said, /every other vhost/);
    assert.match(said, /only country:IT, list:office · 1 path · WAF/);
    assert.match(said, /12 blocked, 1 closed/);
    assert.match(said, /everyone · not country:US/);
    assert.match(said, /office 198\.51\.100\.9/);
    assert.doesNotMatch(said, /lists\.yml/, 'its lists have a table of their own');
    const idle = all(root).filter((e) => e.classList.contains('fw-idle'));
    assert.equal(words(idle[0]), 'every other vhost');
});

test('mistakes come first, with what they mean', async () => {
    const { view, root } = open();
    const broken = rules({ problem: 'permission denied' });
    broken.files[0].state = 'closed';
    broken.files[0].error = `line 3: ${HOSTILE}`;
    broken.unused = [{ file: 'avic.yml', why: 'rules of a vhost go in vhosts/' }];
    broken.data[0].error = 'country.mmdb is damaged';
    await view.update(broken);
    const cards = all(root).filter((e) => e.classList.contains('fw-problem'));
    assert.equal(cards.length, 3);
    assert.match(words(cards[0]), /permission denied.*stay in force/);
    assert.ok(words(cards[1]).includes(`line 3: ${HOSTILE}`));
    assert.match(words(cards[1]), /Nobody gets in/);
    assert.match(words(cards[2]), /damaged/);
    assert.match(words(root), /rules of a vhost go in vhosts\//);
});

test('a click on a file shows all of it', async () => {
    const { view, root } = open();
    await view.update(rules());
    const row = find(root, 'TBODY').children[0];
    row.dispatch('click');
    const modal = document.body.children.at(-1);
    const said = words(modal);
    assert.match(said, /vhosts\/avic\.yml/);
    assert.match(said, /Path \/admin allow: list:office/);
    assert.match(said, /WAF core: block \(NoUserAgent_HEADER: count\)/);
    assert.match(said, /WAF not for: private/);
    assert.match(said, /refused with 403/);
    document.dispatch('keydown', { key: 'Escape' });
});

test('the data in use is shown, and what is old is pointed out', async () => {
    const { view, root } = open();
    const old = rules();
    await view.update(old);
    assert.match(words(root), /Addresses of attackers: 9 networks/);
    assert.match(words(root), /Addresses of scanners: none/);
    assert.match(words(root), /OWASP CRS 4\.32\.0/);
    const isOld = () => (words(root).match(/old: bore firewall update/g) ?? []).length;
    assert.equal(isOld(), 0);
    for (const data of old.data) data.made &&= data.made - 40 * 86400;
    await view.update(old);
    assert.equal(isOld(), 1, 'addresses change sooner than countries');
    for (const data of old.data) data.made &&= data.made - 40 * 86400;
    await view.update(old);
    assert.equal(isOld(), 2);
});

test('nothing that a visitor sends becomes HTML', async () => {
    const summary = {
        since: Math.floor(Date.now() / 1000) - 3600, totals: { ...NOTHING, blocked: 3 }, hours: [],
        ips: [{ what: '203.0.113.7', country: 'US', count: 3 }],
        countries: [{ what: null, count: 3 }],
        targets: [{ what: { kind: 'jump', name: HOSTILE }, count: 3 }],
        requests: [{ what: `GET /${HOSTILE}`, count: 3 }],
        rules: [{ what: HOSTILE, count: 3 }],
    };
    const hostile = { ...EVENT, name: HOSTILE, rule: HOSTILE };
    const { view, root } = open({
        events: { found: 1, attempts: 3, rows: [hostile] },
        summary,
        check: () => { throw Object.assign(new Error('HTTP 400'), { reason: `'${HOSTILE}' is not an address` }); },
    });
    await view.update(rules());
    for (const tab of ['Events', 'Summary']) {
        find(root, 'BUTTON', tab).dispatch('click');
        await settle();
        const holding = all(root).filter((e) => e.textContent.includes('onerror'));
        assert.ok(holding.length > 0, `${tab} shows it`);
        assert.ok(holding.some((e) => e.textContent.includes(HOSTILE)), 'as it was sent');
    }
    find(root, 'FORM').dispatch('submit');
    await settle();
    assert.ok(words(root).includes(`'${HOSTILE}' is not an address`));
    for (const el of all(root)) assert.ok(!el._html.includes('<'), el._html);
});

test('events are asked for with the filters in use', async () => {
    const { view, root, asked } = open({
        events: { found: 700, attempts: 9000, rows: [EVENT] },
    });
    await view.update(rules());
    find(root, 'BUTTON', 'Events').dispatch('click');
    await settle();
    assert.equal(asked.at(-1), '/admin/api/v1/firewall/events?hours=24&limit=40');
    assert.match(words(root), /1–1 of 700 rows, 9,000 attempts in all/);
    assert.match(words(root), /US United States/);

    const [period, outcome] = all(root).filter((e) => e.tagName === 'SELECT');
    period.value = '168';
    period.dispatch('change');
    outcome.value = 'would-block';
    outcome.dispatch('change');
    await settle();
    assert.equal(asked.at(-1), '/admin/api/v1/firewall/events?hours=168&outcome=would-block&limit=40');
});

test('a refresh keeps the tab and what is being written', async () => {
    const { view, root } = open({ events: { found: 0, attempts: 0, rows: [] } });
    await view.update(rules());
    find(root, 'BUTTON', 'Events').dispatch('click');
    await settle();
    const field = find(root, 'INPUT');
    field.value = '203.0';
    await view.update(rules());
    assert.equal(find(root, 'INPUT'), field, 'the same field, not a new one');
    assert.equal(field.value, '203.0');
    assert.ok(find(root, 'BUTTON', 'Events').classList.contains('active'));
    assert.match(words(root), /Nothing refused/);
});

test('a late answer does not replace a newer one', async () => {
    let release;
    const slow = new Promise((resolve) => { release = resolve; });
    const { view, root } = open({ events: () => slow });
    await view.update(rules());
    find(root, 'BUTTON', 'Events').dispatch('click');
    assert.doesNotMatch(words(root), /every other vhost/, 'those were the rules');
    find(root, 'BUTTON', 'Rules').dispatch('click');
    release({ found: 1, attempts: 1, rows: [EVENT] });
    await settle();
    assert.match(words(root), /every other vhost/);
    assert.doesNotMatch(words(root), /203\.0\.113\.7/);
});

test('an error of the server is shown and does not stop the panel', async () => {
    let fails = true;
    const { view, root } = open({
        events: () => {
            if (fails) throw new Error('HTTP 503');
            return { found: 0, attempts: 0, rows: [] };
        },
    });
    await view.update(rules());
    find(root, 'BUTTON', 'Events').dispatch('click');
    await settle();
    assert.match(words(root), /HTTP 503/);
    fails = false;
    await view.update(rules());
    assert.match(words(root), /Nothing refused/);
});

test('a try asks for what is filled in and tells the answer', async () => {
    const summary = {
        since: Math.floor(Date.now() / 1000) - 3600, totals: NOTHING, hours: [],
        ips: [], countries: [], targets: [], requests: [], rules: [],
    };
    const check = {
        verdict: 'refused', file: 'vhosts/avic.yml', state: 'active', country: 'US',
        continent: 'NA', rule: '/admin not in allow', status: 403,
    };
    const { view, root, asked } = open({ summary, check });
    await view.update(rules());
    find(root, 'BUTTON', 'Summary').dispatch('click');
    await settle();
    const [name, ip, path] = all(root).filter((e) => e.tagName === 'INPUT');
    for (const [field, value] of [[name, 'avic'], [ip, '203.0.113.7'], [path, '/admin?a=b&c']]) {
        field.value = value;
        field.dispatch('input');
    }
    find(root, 'FORM').dispatch('submit');
    await settle();
    assert.equal(asked.at(-1),
        '/admin/api/v1/firewall/check?kind=vhost&name=avic&ip=203.0.113.7&path=%2Fadmin%3Fa%3Db%26c');
    assert.match(words(root), /is refused.*vhosts\/avic\.yml: \/admin not in allow, answer 403\./);
});

test('who is banned is shown, and for how long', async () => {
    const summary = {
        since: Math.floor(Date.now() / 1000) - 3600, totals: NOTHING, hours: [],
        ips: [], countries: [], targets: [], requests: [], rules: [],
        bans: [
            { source: '203.0.113.7', country: 'US', target: { kind: 'vhost', name: 'avic' }, left: 3599 },
            { source: '2001:db8::/64', target: { kind: 'port', name: '3500' }, left: 9, monitoring: true },
        ],
    };
    const { view, root } = open({ summary });
    await view.update(rules());
    find(root, 'BUTTON', 'Summary').dispatch('click');
    await settle();
    assert.match(words(root), /Banned now .*203\.0\.113\.7 US United States vhost avic 59m 59s/);
    assert.match(words(root), /2001:db8::\/64 — port 3500 9s monitor/);
    summary.bans = [];
    await view.update(rules());
    assert.doesNotMatch(words(root), /Banned now/);
});

test('a try tells every rule of the WAF that the request meets', async () => {
    const check = {
        verdict: 'allowed', file: 'vhosts/avic.yml', state: 'active', country: 'IT', continent: 'EU',
        waf: [
            { rule: 'CrossSiteScripting_QUERYARGUMENTS', action: 'count', crs: 941110, found: HOSTILE },
            { rule: 'NoUserAgent_HEADER', action: 'count', found: '' },
        ],
    };
    const { view, root } = open({ check });
    await view.update(rules());
    find(root, 'BUTTON', 'Summary').dispatch('click');
    find(root, 'FORM').dispatch('submit');
    await settle();
    assert.ok(words(root).includes(
        `WAF count: CrossSiteScripting_QUERYARGUMENTS “${HOSTILE}”, CRS 941110`));
    assert.match(words(root), /WAF count: NoUserAgent_HEADER/);
    for (const el of all(root)) assert.ok(!el._html.includes('<'), el._html);
});

test('verdicts, targets and rules read like sentences', () => {
    assert.equal(
        verdictText({ verdict: 'allowed', file: null, country: null, continent: null }),
        'no rules about it. The address has no country.');
    assert.equal(target('port', '3500'), 'port 3500');
    assert.equal(target('port', null), 'every other port');
    assert.equal(target('control', ''), 'bore and SSH clients');
    assert.equal(target(null, null), 'named lists');
    assert.equal(target('new-kind', 'x'), 'new-kind x');
    assert.equal(gist(undefined), '—');
    assert.equal(gist({ rate_limit: '10 per 1m', ban: 'for 1h' }), 'everyone · rate limit · ban');
    assert.equal(country(null), '—');
    assert.match(country('IT'), /^IT/);
    // In a list of countries a dash would read as a fault.
    assert.equal(countryRow({ what: null }), 'local or unknown');
    assert.equal(countryRow({ what: 'IT' }), country('IT'));
});

test('bars cover the whole period and lose nothing', () => {
    const HOUR = 3600;
    const now = 500_000 * HOUR + 1200;
    const hours = [
        { at: (500_000 - 167) * HOUR, ...NOTHING, blocked: 1 },
        { at: (500_000 - 30) * HOUR, ...NOTHING, would_block: 2, counted: 3 },
        { at: 500_000 * HOUR, ...NOTHING, closed: 4 },
    ];
    for (const [period, most] of [[1, 84], [24, 84], [168, 84], [168, 10]]) {
        const since = now - period * HOUR;
        const wanted = hours.filter((hour) => hour.at >= Math.floor(since / HOUR) * HOUR);
        const all = bars(wanted, since, now, most);
        assert.ok(all.length <= most, `${all.length} bars for ${period} h`);
        const sum = all.reduce((total, bar) => total + bar.total, 0);
        const total = wanted.reduce((n, h) => n + h.blocked + h.would_block + h.counted + h.closed, 0);
        assert.equal(sum, total, `${period} h`);
        assert.ok(all.at(-1).total >= 4, 'now is the last one');
    }
});

test('the other sections show what is protected, and how', async () => {
    const shield = (state) => flagBadges({ firewall: 'vhosts/avic.yml', firewall_state: state })
        .map((b) => `${b.label}:${b.kind}`);
    assert.deepEqual(shield('active'), ['🛡 Firewall:success']);
    assert.deepEqual(shield('monitoring'), ['🛡 monitor:warning']);
    assert.deepEqual(shield('closed'), ['🛡 closed:danger']);
    assert.deepEqual(flagBadges({ carriers: 1 }), []);

    const protection = { firewall: 'jump/_default.yml', firewall_state: 'active' };
    const jump = document.createElement('div');
    await jumpPanel.render(jump, [{ hostname: 'a.ssh', ...protection }, { hostname: 'b.ssh' }]);
    const shields = all(jump).filter((e) => e.textContent === '🛡 Firewall');
    assert.equal(shields.length, 1);

    const vpn = document.createElement('div');
    await vpnPanel.render(vpn, { links: [{ id: 1, link_id: 'lab', role: 'vpnlistener', ...protection }] });
    assert.ok(all(vpn).some((e) => e.innerHTML.includes('🛡 Firewall')));
});
