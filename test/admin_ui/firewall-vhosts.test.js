/**
 * The pages of the firewall section that go in depth: the charts, the events a
 * page at a time and everything about one vhost.
 */
import './dom-stub.js';
import test from 'node:test';
import assert from 'node:assert/strict';
import { createFirewallView } from '../../src/admin_ui/panels/firewall.js';
import { MET, bars, chart, roundTop, spanOfDays, ticks } from '../../src/admin_ui/firewall/chart.js';
import { createEvents } from '../../src/admin_ui/firewall/events.js';
import { inShort, mayBeHonest } from '../../src/admin_ui/firewall/vhosts.js';
import { months } from '../../src/admin_ui/firewall/history.js';
import { badge, table } from '../../src/admin_ui/ui.js';
import { openModal, detailRows } from '../../src/admin_ui/modal.js';

const HOUR = 3600;
const HOSTILE = '<img src=x onerror=alert(1)>&"\'';
const NOTHING = { blocked: 0, would_block: 0, counted: 0, closed: 0 };
const settle = () => new Promise((resolve) => setTimeout(resolve, 0));

function all(el) {
    return [el, ...el.children.flatMap(all)];
}

const words = (el) => all(el).map((e) => e.textContent).filter(Boolean).join(' ');
const having = (el, name) => all(el).filter((e) => e.classList.contains(name));
const find = (el, tag, label) => all(el).find((e) => e.tagName === tag && words(e) === label);

// ─── Charts ──────────────────────────────────────────────────────────────────

test('the axis ends at a round number whose half is whole', () => {
    for (const [highest, top] of [[0, 2], [1, 2], [2, 2], [3, 4], [5, 6], [9, 10], [11, 20], [77, 80], [110, 200], [1204, 2000]]) {
        assert.equal(roundTop(highest), top);
    }
});

test('a chart says what it shows, with a legend, numbers and hours', () => {
    const now = Math.floor(Date.now() / 1000);
    const hour = Math.floor(now / HOUR) * HOUR;
    let opened = null;
    const figure = chart({
        title: 'What the rules met', hint: 'So many.', since: hour - 23 * HOUR, unit: ['attempt', 'attempts'], series: MET,
        hours: [
            { at: hour - 5 * HOUR, ...NOTHING, would_block: 60, counted: 17 },
            { at: hour, ...NOTHING, blocked: 3 },
        ],
        open: (from, to) => { opened = [from, to]; },
    });
    const said = words(figure);
    assert.match(said, /What the rules met So many\. Each bar is one hour, in your time zone\./);
    assert.match(said, /blocked:\s+3 would be blocked:\s+60 counted:\s+17 closed:\s+0/);
    assert.match(said, /attempts 80 40 0 /);
    const columns = having(figure, 'fw-column');
    assert.equal(columns.length, 24);
    const [first, last] = [columns[18], columns[23]];
    assert.match(first.getAttribute('title'), /^\w{3},? \d+ \w+, \d\d:\d\d – \d\d:\d\d: 60 would be blocked, 17 counted$/);
    assert.match(last.getAttribute('title'), /– now: 3 blocked$/);
    assert.deepEqual(having(first, 'fw-part').map((part) => part.style.height), ['75%', '21.25%']);
    first.dispatch('mouseenter');
    assert.match(words(having(figure, 'fw-readout')[0]), /60 would be blocked, 17 counted/);
    first.dispatch('click');
    assert.deepEqual(opened, [hour - 5 * HOUR, hour - 4 * HOUR]);
    assert.equal(columns[3].hasListener('click'), false, 'nothing to see there');
});

test('what nobody counted is not shown as zero', () => {
    const hour = Math.floor(Date.now() / 1000 / HOUR) * HOUR;
    const options = {
        title: 'Requests', hint: '', since: hour - 3 * HOUR, unit: ['request', 'requests'],
        series: [{ key: 'passed', label: 'fine', className: '' }], hours: [],
    };
    const some = chart({ ...options, knownSince: hour - HOUR + 60 });
    assert.equal(having(some, 'fw-column').filter((c) => c.classList.contains('fw-unknown')).length, 2);
    assert.match(words(some), /not known/);
    const none = chart(options);
    assert.match(words(none), /No requests in this period/);
    assert.equal(having(none, 'fw-column').length, 0);
});

test('a week has a word for each day, a day one every three hours', () => {
    const now = 500_000 * HOUR;
    const week = ticks(bars([], now - 167 * HOUR, now)).filter(Boolean);
    assert.ok(week.length >= 6 && week.length <= 8, week.join());
    const day = ticks(bars([], now - 23 * HOUR, now)).filter(Boolean);
    assert.ok(day.length >= 7 && day.length <= 9, day.join());
    assert.equal(ticks(bars([], now - HOUR, now)).filter(Boolean).length, 2);
});

// ─── Events, a page at a time ────────────────────────────────────────────────

function event(n) {
    return {
        ip: `203.0.113.${n % 250}`, country: 'US', kind: 'vhost', name: 'avic', request: `GET /${n}`,
        rule: 'not in allow', outcome: 'blocked', first: 1_796_000_000, last: 1_796_000_100, count: 1,
    };
}

/** As the server does it, with `found()` rows. */
function server(found) {
    const asked = [];
    const ask = async (url) => {
        const query = new URL(url, 'http://x').searchParams;
        asked.push(Object.fromEntries(query));
        const [offset, limit] = [Number(query.get('offset') ?? 0), Number(query.get('limit'))];
        const rows = Array.from({ length: found() }, (_, n) => event(n)).slice(offset, offset + limit);
        return { since: 0, found: found(), attempts: found(), rows };
    };
    return { ask, asked };
}

test('events come forty at a time', async () => {
    const { ask, asked } = server(() => 95);
    const { root, show } = createEvents(ask);
    await show();
    assert.match(words(root), /1–40 of 95 rows.*Page 1 of 3/);
    assert.equal(find(root, 'BUTTON', '‹ Newer').disabled, true);
    find(root, 'BUTTON', 'Older ›').dispatch('click');
    await settle();
    assert.deepEqual(asked.at(-1), { hours: '24', limit: '40', offset: '40' });
    assert.match(words(root), /41–80 of 95 rows.*Page 2 of 3/);
    await show();
    assert.equal(asked.at(-1).offset, '40', 'a refresh stays on the page');
    find(root, 'BUTTON', '»').dispatch('click');
    await settle();
    assert.match(words(root), /81–95 of 95 rows.*Page 3 of 3/);
    assert.equal(find(root, 'BUTTON', 'Older ›').disabled, true);
    // Another question starts from its first page.
    const outcome = all(root).filter((e) => e.tagName === 'SELECT')[1];
    outcome.value = 'blocked';
    outcome.dispatch('change');
    await settle();
    assert.deepEqual(asked.at(-1), { hours: '24', outcome: 'blocked', limit: '40' });
});

test('a page that no longer exists gives way to the last one', async () => {
    let found = 95;
    const { ask } = server(() => found);
    const { root, show } = createEvents(ask);
    await show();
    find(root, 'BUTTON', '»').dispatch('click');
    await settle();
    found = 50;
    await show();
    assert.match(words(root), /41–50 of 50 rows.*Page 2 of 2/);
    found = 12;
    await show();
    assert.match(words(root), /1–12 of 12 rows/);
    assert.doesNotMatch(words(root), /Page/, 'one page needs no buttons');
});

test('what comes from a click replaces the filters, and they say so', async () => {
    const { ask, asked } = server(() => 3);
    const events = createEvents(ask);
    const [hours, outcome] = all(events.root).filter((e) => e.tagName === 'SELECT');
    outcome.value = 'closed';
    outcome.dispatch('change');
    events.period('168');
    events.openHours(7200, 10800);
    await events.show();
    assert.deepEqual(asked.at(-1), { since: '7200', until: '10800', limit: '40' });
    assert.equal(outcome.value, '');
    assert.equal(hours.value, '168');
    events.openText('203.0.113.7');
    await events.show();
    assert.deepEqual(asked.at(-1), { hours: '168', text: '203.0.113.7', limit: '40' });
    assert.equal(find(events.root, 'BUTTON', 'Show the whole period'), undefined);
});

// ─── A vhost ─────────────────────────────────────────────────────────────────

const RULE = { set: 'core', place: 'path', about: 'a file', action: 'block', met: NOTHING };

function detail(change = {}) {
    const now = Math.floor(Date.now() / 1000);
    return {
        kind: 'vhost', name: 'avic', since: now - 86400, counting_since: now - 90000,
        file: {
            file: 'vhosts/avic.yml', own_file: true, state: 'monitoring', loaded: now - 500,
            rules: { mode: 'monitor', status: 403 },
            text: `# ours ${HOSTILE}\nmode: monitor\n`,
        },
        zones: [
            { path: '', status: 403, allow: null, deny: [], rate_limits: [], waf_except: [], waf: { block: 36, count: 10, disabled: 0 }, waf_changes: {} },
            {
                path: '/admin', status: 404, allow: ['list:office'], deny: ['country:US'], rate_limits: ['5 per 1m'],
                waf_except: ['private'], waf: { block: 35, count: 10, disabled: 1 }, waf_changes: { NoUserAgent_HEADER: 'disabled' },
            },
        ],
        waf: [
            { ...RULE, rule: 'NoUserAgent_HEADER', action: 'count' },
            { ...RULE, rule: 'GenericLFI_URIPATH', met: { ...NOTHING, would_block: 4 }, last: now - 60 },
            { ...RULE, rule: 'PROPFIND_METHOD', action: 'disabled' },
        ],
        came: 400, refused: 4, met: { ...NOTHING, would_block: 4 },
        hours: [{ at: Math.floor(now / HOUR) * HOUR, came: 400, refused: 4, ...NOTHING, would_block: 4 }],
        countries: [{ country: 'IT', came: 397, refused: 1 }, { country: 'US', came: 3, refused: 3 }],
        visitors_found: 2,
        visitors: [
            { ip: '6.6.6.6', country: 'US', came: 3, refused: 3, first: now - 60, last: now - 50, listed: ['attackers'], kept_out: 'deny country:US' },
            { ip: '203.0.113.7', country: 'IT', came: 397, refused: 1, first: now - 600, last: now - 5 },
        ],
        ips: [{ what: '6.6.6.6', country: 'US', count: 3 }], requests: [{ what: `GET /${HOSTILE}`, count: 3 }],
        rules: [{ what: 'GenericLFI_URIPATH', count: 4 }], bans: [],
        provider: { subdomain: 'avic', peer: '203.0.113.1:5', notes: HOSTILE, udp: true, response_header_pairs: [['?X-A', "it's"]] },
        ...change,
    };
}

const LISTED = {
    name: 'avic', here: true, file: 'vhosts/_default.yml', own_file: false, state: 'monitoring', came: 400, refused: 4,
    visitors: 2, met: { ...NOTHING, would_block: 4 }, last: 1_796_000_000, waf: { block: 36, count: 10, disabled: 0 }, banned: 0,
};

async function open(answers) {
    const asked = [];
    const { root, update } = createFirewallView(async (url) => {
        asked.push(url);
        return answers[url.split('?')[0].split('/').pop()];
    });
    await update({
        enabled: true, dir: '/firewall', files: [], unused: [], data: [], patterns: '',
        lists: [{ name: 'office', entries: ['198.51.100.9', 'list:home'] }, { name: 'home', entries: ['10.0.0.1'] }, { name: 'other', entries: [] }],
    });
    find(root, 'BUTTON', 'Vhosts').dispatch('click');
    await settle();
    const go = async (label) => {
        find(root, 'BUTTON', label).dispatch('click');
        await settle();
        return words(root);
    };
    return { root, asked, update, go };
}

test('every vhost has a line, and a click opens it', async () => {
    const vhosts = {
        since: 0, counting_since: 0,
        components: [LISTED, { ...LISTED, name: 'old', here: false, file: null, state: null, waf: null }],
    };
    const { root, asked, go } = await open({ vhosts, detail: detail(), config: { vhost_base_domain: 'example.com' } });
    assert.match(words(root), /avic vhosts\/_default\.yml\s+shared monitor 400 2 4 \(1\.0%\) 4 would be blocked/);
    assert.match(words(root), /old\s+\(not connected\) none/);
    having(root, 'fw-clickable')[0].dispatch('click');
    await settle();
    assert.equal(asked.at(-1), '/admin/api/v1/firewall/detail?kind=vhost&name=avic&hours=24');
    assert.match(words(root), /With mode: enforce it would have refused 4 requests out of 400 \(1\.0%\), in this period\./);
    assert.match(await go('‹ All the vhosts'), /not connected/);
});

test('each page of a vhost tells its part', async () => {
    const { root, asked, go } = await open({
        vhosts: { since: 0, counting_since: 0, components: [LISTED] },
        detail: detail(), events: { since: 0, found: 1, attempts: 1, rows: [event(1)] },
        config: { vhost_base_domain: 'example.com', max_conns: 1024, max_conns_per_ip: 0 },
    });
    having(root, 'fw-clickable')[0].dispatch('click');
    await settle();

    const visitors = await go('Visitors');
    assert.match(visitors, /6\.6\.6\.6 US United States 3 3 \(100%\).*attackers kept out 203\.0\.113\.7 IT Italy 397 1 \(0\.3%\).*look at it/);

    // The tab of the whole section has the same name.
    having(root, 'fw-subtab').find((e) => words(e) === 'Events').dispatch('click');
    await settle();
    assert.equal(asked.at(-1), '/admin/api/v1/firewall/events?hours=24&kind=vhost&name=avic&limit=40');
});

test('the rules of a vhost: what applies where, the lists, the file as written', async () => {
    const { root } = await open({
        vhosts: { since: 0, counting_since: 0, components: [LISTED] },
        detail: detail(), config: { vhost_base_domain: 'example.com', max_conns: 1024, max_conns_per_ip: 0 },
    });
    having(root, 'fw-clickable')[0].dispatch('click');
    await settle();
    const page = async (label) => {
        having(root, 'fw-subtab').find((e) => words(e) === label).dispatch('click');
        await settle();
        return words(root);
    };
    const rules = await page('Rules');
    assert.match(rules, /the whole site everyone nobody no limit 36 block, 10 count 403/);
    assert.match(rules, /\/admin only list:office country:US 5 per 1m 35 block, 10 count, 1 off, not for private 404/);
    assert.match(rules, /office 198\.51\.100\.9, list:home home 10\.0\.0\.1/, 'lists of lists too');
    assert.doesNotMatch(rules, /other/);
    assert.ok(rules.includes(`1 # ours ${HOSTILE} 2 mode: monitor`));

    const waf = await page('WAF');
    assert.ok(waf.indexOf('GenericLFI_URIPATH') < waf.indexOf('NoUserAgent_HEADER'), 'what was met first');
    assert.match(waf, /Under \/admin NoUserAgent_HEADER : off/);
    const only = all(root).filter((e) => e.tagName === 'SELECT').at(-1);
    only.value = 'met';
    only.dispatch('change');
    assert.equal(all(root).filter((e) => e.tagName === 'TBODY').at(-1).children.length, 1);

    const site = await page('Site');
    assert.match(site, /Name avic\.example\.com/);
    assert.match(site, /For Each Address no limit/);
    assert.ok(site.includes(`Notes ${HOSTILE}`) && site.includes("?X-A it's"));
    for (const el of all(root)) assert.equal(el._html, '');
});

test('in short: what matters most, and what to do', () => {
    const said = (change) => inShort(detail(change)).map(({ kind, text }) => `${kind ?? '-'}: ${text}`).join('\n');
    assert.match(said(), /^warning: Monitor: nobody is refused/);
    assert.match(said(), /warning: 1 address was stopped by the rules for some requests and not for others/);
    assert.match(said(), /-: 1 address of those that came is in the lists/);
    assert.match(said({ file: null }), /^danger: No rules are about this vhost.*vhosts\/avic\.yml/);
    assert.match(said({ refused: 0 }), /nothing would have changed for the 400 requests/);
    assert.match(said({ came: 0, refused: 0, counting_since: 9e9 }), /Nobody came since \d+ \w+ \d{4}, /);
    const { file } = detail();
    assert.match(said({ file: { ...file, own_file: false } }), /It has no file of its own/);
    assert.match(said({ file: { ...file, state: 'active', rules: { mode: 'enforce' } } }), /^success: The rules are applied: they refused 4 requests/);
    const broken = said({ file: { ...file, state: 'closed', rules: undefined, error: 'line 2: what is this' }, zones: [] });
    assert.match(broken, /^danger: vhosts\/avic\.yml: line 2: what is this\. The file has never been valid\. Nobody gets in/);
    assert.doesNotMatch(broken, /applied|Monitor/);
});

test('who is only partly refused may be honest, who is known is not', () => {
    assert.equal(mayBeHonest({ came: 9, refused: 1 }), true);
    assert.equal(mayBeHonest({ came: 9, refused: 9 }), false);
    assert.equal(mayBeHonest({ came: 9, refused: 0 }), false);
    assert.equal(mayBeHonest({ came: 9, refused: 1, listed: ['attackers'] }), false);
    assert.equal(mayBeHonest({ came: 9, refused: 1, kept_out: 'deny any' }), false);
});

// ─── A year of days ──────────────────────────────────────────────────────────

const DAY = 24 * HOUR;

test('days are bars of days, a year fits, and nothing is lost', () => {
    const today = Math.floor(Date.now() / 1000 / DAY) * DAY;
    const now = today + 5 * HOUR;
    const month = bars([{ at: today, came: 3 }, { at: today - 29 * DAY, came: 4 }], today - 29 * DAY, now, 92, 24);
    assert.equal(month.length, 30);
    assert.deepEqual([month[0].parts.came, month[29].parts.came, month[0].hours], [4, 3, 24]);
    const days = Array.from({ length: 366 }, (_, n) => ({ at: today - n * DAY, came: 1 }));
    const year = bars(days, today - 365 * DAY, now, 60, 24);
    assert.equal(year.length, 53);
    assert.equal(year[0].hours, 7 * 24);
    assert.equal(year.reduce((sum, bar) => sum + bar.parts.came, 0), 366);
    assert.ok(ticks(year).filter(Boolean).length <= 8);
    // By the days of UTC, wherever this runs.
    assert.equal(spanOfDays(Date.UTC(2026, 11, 30) / 1000, 24), '30 Dec');
    assert.equal(spanOfDays(Date.UTC(2026, 11, 30) / 1000, 7 * 24), '30 Dec – 5 Jan');
});

test('days are put together by month', () => {
    const at = (month, day) => Date.UTC(2026, month, day) / 1000;
    const all = months([
        { at: at(10, 30), came: 5, refused: 1, blocked: 1 },
        { at: at(11, 1), came: 7, refused: 0, would_block: 2 },
        { at: at(11, 31), came: 1, refused: 1, blocked: 4 },
    ]);
    assert.deepEqual(all.map((m) => [m.month, m.came, m.refused, m.blocked, m.would_block]), [
        ['2026-12', 8, 1, 4, 2], ['2026-11', 5, 1, 1, 0],
    ]);
});

test('the history is asked by days, of everything or of one vhost', async () => {
    const today = Math.floor(Date.now() / 1000 / DAY) * DAY;
    const history = {
        since: today - 29 * DAY, counting_since: today - DAY, came: 1200, refused: 12,
        totals: { ...NOTHING, blocked: 14 },
        days: [{ at: today - DAY, came: 1200, refused: 12, ...NOTHING, blocked: 14 }],
        countries: [{ country: 'IT', came: 1100, refused: 0 }, { country: 'US', came: 100, refused: 12 }],
        rules: [{ what: HOSTILE, count: 14 }],
        targets: [{ what: { kind: 'vhost', name: HOSTILE }, came: 1200, refused: 12, met: NOTHING }],
    };
    const { root, asked, go } = await open({
        vhosts: { since: 0, counting_since: 0, components: [LISTED] }, detail: detail(), history,
    });
    const said = await go('History');
    assert.equal(asked.at(-1), '/admin/api/v1/firewall/history?days=30');
    assert.match(said, /Who comes is counted since/);
    assert.match(said, /Each bar is one day, days of UTC\./);
    assert.match(said, /\w+ \d{4} 1,200 12 \(1\.0%\) 14 0 0 0/);
    assert.match(said, /Countries of who was refused, or would be US United States 12/);
    assert.ok(said.includes(HOSTILE));
    for (const el of all(root)) assert.equal(el._html, '');

    find(root, 'BUTTON', 'Vhosts').dispatch('click');
    await settle();
    having(root, 'fw-clickable')[0].dispatch('click');
    await settle();
    having(root, 'fw-subtab').find((e) => words(e) === 'History').dispatch('click');
    await settle();
    assert.equal(asked.at(-1), '/admin/api/v1/firewall/history?days=30&kind=vhost&name=avic');
    assert.doesNotMatch(words(root), /Where they went/);
});

// ─── The rest of the dashboard ───────────────────────────────────────────────

test('text is shown as it is, not with the signs of HTML', () => {
    const value = "object-src 'self' & <b>";
    assert.equal(badge(value).textContent, value);
    assert.equal(table(['A'], [{ A: value }]).children[1].children[0].children[0].textContent, value);
    openModal(value, detailRows({ notes: value, pairs: [['X', value]], list: [value] }));
    const said = words(document.body.children.at(-1));
    assert.equal(said.split(value).length - 1, 4, said);
    assert.doesNotMatch(said, /&(amp|lt|#39);/);
    document.dispatch('keydown', { key: 'Escape' });
});
