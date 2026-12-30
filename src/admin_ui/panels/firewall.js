/**
 * Firewall panel: the rules in force, what they refused, and a way to try them.
 * Read only: rules are files on the server (docs/firewall/).
 *
 * Paths, names and addresses are chosen by whoever knocks at the server. They
 * reach the page as text nodes only, through `node()`.
 */

import { badge, table, fmtDuration } from '../ui.js';
import { apiGet } from '../api.js';
import { openModal } from '../modal.js';

const API = '/admin/api/v1/firewall';

/** Each component: what one is called, and what all of them are. */
const KINDS = {
    control: { one: 'bore and SSH clients' },
    admin: { one: 'this dashboard' },
    fastlink: { one: 'fast link' },
    webtransfer: { one: 'web transfer' },
    vhost: { one: 'vhost', named: true },
    port: { one: 'port', named: true },
    secret: { one: 'secret tunnel', named: true },
    vpn: { one: 'VPN', named: true },
    jump: { one: 'jump host', named: true },
};

const STATES = {
    active: { label: 'active', kind: 'success' },
    monitoring: {
        label: 'monitor',
        kind: 'warning',
        hint: 'It refuses nobody: it only tells what it would refuse.',
    },
    outdated: {
        label: 'old rules',
        kind: 'warning',
        hint: 'The file has a mistake. The rules it had before stay in force.',
    },
    closed: {
        label: 'closed',
        kind: 'danger',
        hint: 'The file has never been valid. Nobody gets in until it is fixed.',
    },
    ignored: {
        label: 'not applied',
        kind: 'danger',
        hint: 'The file has never been valid. It asks to only watch, so nobody is refused.',
    },
};

const OUTCOMES = {
    blocked: { label: 'blocked', kind: 'danger' },
    'would-block': { label: 'would be blocked', kind: 'warning' },
    counted: { label: 'counted', kind: 'default' },
    closed: { label: 'closed', kind: 'primary' },
};

const PERIODS = [['1', 'Last hour'], ['24', 'Last 24 hours'], ['168', 'Last 7 days']];

/** The data files, and after how many days they are too old. */
const DATA = {
    countries: { label: 'Countries', days: 62 },
    attackers: { label: 'Addresses of attackers', days: 30 },
    scanners: { label: 'Addresses of scanners', days: 30 },
    ddos: { label: 'Addresses of DDoS', days: 30 },
};

// ─── Small pieces ────────────────────────────────────────────────────────────

/** An element with a class and, as plain text or as children, its content. */
function node(tag, className, ...content) {
    const el = document.createElement(tag);
    if (className) el.className = className;
    for (const part of content) {
        if (part == null) continue;
        el.appendChild(part instanceof HTMLElement ? part : text(part));
    }
    return el;
}

function text(value) {
    const span = document.createElement('span');
    span.textContent = String(value);
    return span;
}

function replace(el, ...content) {
    el.textContent = '';
    content.filter(Boolean).forEach((part) => el.appendChild(part));
}

function stateBadge(state) {
    const { label, kind, hint } = STATES[state] ?? { label: state, kind: 'default' };
    const el = badge(label, kind);
    if (hint) el.setAttribute('title', hint);
    return el;
}

function outcomeBadge(outcome) {
    const { label, kind } = OUTCOMES[outcome] ?? { label: outcome, kind: 'default' };
    return badge(label, kind);
}

function select(options, value, onChange) {
    const el = document.createElement('select');
    for (const [key, label] of options) {
        const option = document.createElement('option');
        option.value = key;
        option.textContent = label;
        el.appendChild(option);
    }
    el.value = value;
    el.addEventListener('change', () => onChange(el.value));
    return el;
}

function input(placeholder, value, onInput) {
    const el = document.createElement('input');
    el.type = 'text';
    el.setAttribute('placeholder', placeholder);
    el.setAttribute('aria-label', placeholder);
    el.value = value;
    el.addEventListener('input', () => onInput(el.value));
    return el;
}

function when(secs) {
    return secs ? new Date(secs * 1000).toLocaleString() : 'N/A';
}

function ago(secs) {
    const age = Math.max(0, Math.floor(Date.now() / 1000) - secs);
    // One unit is enough: `3d`, not `3d 4h 12m 9s`.
    return `${fmtDuration(age).split(' ')[0]} ago`;
}

let regions;
/** `IT Italy`, or the code alone where the browser has no names. */
export function country(code) {
    if (!code) return '—';
    try {
        regions ??= new Intl.DisplayNames(['en'], { type: 'region' });
        const name = regions.of(code);
        return name && name !== code ? `${code} ${name}` : code;
    } catch {
        return code;
    }
}

/** What a file, or an event, is about. `name` is null for a `_default.yml`. */
export function target(kind, name) {
    const known = KINDS[kind];
    if (!known) return kind == null ? 'named lists' : `${kind} ${name ?? ''}`.trim();
    if (!known.named) return known.one;
    return name == null ? `every other ${known.one}` : `${known.one} ${name}`;
}

// ─── Rules ───────────────────────────────────────────────────────────────────

/** The groups of WAF rules, as `core: block (NoUserAgent_HEADER: count)`. */
function wafLines(waf) {
    return Object.entries(waf ?? {}).map(([set, { action, rules }]) => {
        const single = Object.entries(rules ?? {}).map(([rule, what]) => `${rule}: ${what}`);
        return `${set}: ${action ?? 'as above'}${single.length ? ` (${single.join(', ')})` : ''}`;
    });
}

/** Everything that one scope says: the top of a file, or one of its paths. */
function scopeLines(scope) {
    return [
        scope.allow && `allow: ${scope.allow.join(', ')}`,
        scope.deny && `deny: ${scope.deny.join(', ')}`,
        ...wafLines(scope.waf).map((line) => `WAF ${line}`),
        scope.waf_except && `WAF not for: ${scope.waf_except.join(', ')}`,
        scope.rate_limit && `at most ${scope.rate_limit}`,
        scope.ban && `ban ${scope.ban}`,
        scope.status && `refused with ${scope.status}`,
    ].filter(Boolean);
}

function lines(all) {
    return node('div', 'fw-lines', ...all.map((line) => node('div', '', line)));
}

function fileDetail(file) {
    const rules = file.rules;
    const rows = [
        { label: 'Applies To', value: text(target(file.kind, file.name)) },
        { label: 'State', value: stateBadge(file.state) },
        file.error && { label: 'Mistake', value: text(file.error) },
        { label: 'Rules Read', value: text(`${when(file.loaded)} (${ago(file.loaded ?? 0)})`) },
        { label: 'In Use Now', value: badge(file.in_use ? 'Yes' : 'No', file.in_use ? 'success' : 'default') },
        rules && { label: 'Rules', value: lines(scopeLines(rules)) },
        ...(rules?.paths ?? []).map((path) => ({
            label: `Path ${path.path}`,
            value: lines(scopeLines(path)),
        })),
        { label: 'Last 24 Hours', value: text(countsText(file.last_24h)) },
    ];
    openModal(file.file, rows.filter(Boolean));
}

function countsText(counts) {
    const parts = [
        [counts?.blocked, 'blocked'],
        [counts?.would_block, 'would be blocked'],
        [counts?.counted, 'counted'],
        [counts?.closed, 'closed'],
    ];
    return parts.filter(([n]) => n).map(([n, what]) => `${n} ${what}`).join(', ') || 'nothing';
}

/** The few words about a file that fit in a table. */
export function gist(rules) {
    if (!rules) return '—';
    const parts = [
        rules.allow ? `only ${rules.allow.join(', ')}` : 'everyone',
        rules.deny && `not ${rules.deny.join(', ')}`,
        rules.paths && `${rules.paths.length} path${rules.paths.length === 1 ? '' : 's'}`,
        rules.waf && 'WAF',
        rules.rate_limit && 'rate limit',
        rules.ban && 'ban',
    ];
    return parts.filter(Boolean).join(' · ');
}

/** What needs the attention of the operator, above everything else. */
function problems(view) {
    const cards = [];
    if (view.problem) {
        cards.push(node('div', 'card fw-problem', `${view.dir}: ${view.problem}. The last rules read stay in force.`));
    }
    for (const file of view.files.filter((f) => f.error)) {
        cards.push(node('div', 'card fw-problem',
            node('strong', '', file.file), text(' '), stateBadge(file.state),
            node('div', '', file.error),
            node('div', 'fw-hint', STATES[file.state]?.hint ?? '')));
    }
    for (const data of view.data.filter((d) => d.error)) {
        cards.push(node('div', 'card fw-problem', data.error));
    }
    return cards;
}

function clickable(tbl, items, open) {
    const body = tbl.querySelector('tbody');
    (body?.querySelectorAll('tr') ?? []).forEach((tr, i) => {
        tr.style.cursor = 'pointer';
        tr.addEventListener('click', () => open(items[i]));
    });
    return tbl;
}

function rulesTab(view) {
    const files = view.files.filter((file) => file.kind != null);
    const parts = problems(view);
    if (files.length === 0) {
        parts.push(node('p', 'empty-state', `No rules in ${view.dir}: nothing is restricted.`));
    } else {
        const rows = files.map((file) => ({
            'Applies To': node('span', file.in_use ? '' : 'fw-idle', target(file.kind, file.name)),
            'State': stateBadge(file.state),
            'Rules': node('span', 'fw-gist', gist(file.rules)),
            'Last 24 Hours': text(countsText(file.last_24h)),
            'File': node('code', '', file.file),
        }));
        const headers = ['Applies To', 'State', 'Rules', 'Last 24 Hours', 'File'];
        parts.push(clickable(table(headers, rows), files, fileDetail));
    }
    if (view.lists.length > 0) {
        parts.push(node('h2', '', 'Named lists'));
        parts.push(table(['Name', 'Entries'], view.lists.map((list) => ({
            'Name': text(list.name),
            'Entries': node('span', 'fw-gist', list.entries.join(', ')),
        }))));
    }
    if (view.unused.length > 0) {
        parts.push(node('h2', '', 'Files without effect'));
        parts.push(table(['File', 'Why'], view.unused.map((file) => ({
            'File': node('code', '', file.file),
            'Why': text(file.why),
        }))));
    }
    parts.push(node('h2', '', 'Data'));
    parts.push(...view.data.map(dataLine));
    parts.push(node('p', 'fw-hint', `Attack patterns: ${view.patterns}, part of this version of bore`));
    return parts;
}

function dataLine(data) {
    const { label, days } = DATA[data.what] ?? { label: data.what, days: Infinity };
    if (!data.file) return node('p', 'fw-hint', `${label}: none`);
    const age = Math.floor(Date.now() / 1000) - (data.made ?? 0);
    const old = data.made && age > days * 86400;
    return node('p', 'fw-hint',
        `${label}: ${data.kind}, of ${data.made ? when(data.made) : 'unknown date'} (${data.file}) `,
        old ? badge('old: bore firewall update', 'warning') : null);
}

// ─── Events ──────────────────────────────────────────────────────────────────

function eventDetail(event) {
    openModal('Firewall event', [
        { label: 'Outcome', value: outcomeBadge(event.outcome) },
        { label: 'Address', value: text(event.ip ?? 'many') },
        { label: 'Country', value: text(country(event.country)) },
        { label: 'Target', value: text(target(event.kind, event.name)) },
        { label: 'Request', value: text(event.request || '—') },
        { label: 'Rule', value: text(event.rule) },
        { label: 'Times', value: text(event.count) },
        { label: 'First', value: text(when(event.first)) },
        { label: 'Last', value: text(when(event.last)) },
    ]);
}

function eventsTab(view) {
    if (view.rows.length === 0) {
        return [node('p', 'empty-state', 'Nothing refused.')];
    }
    const rows = view.rows.map((event) => ({
        'Last': text(when(event.last)),
        'Outcome': outcomeBadge(event.outcome),
        'Address': node('code', '', event.ip ?? 'many'),
        'Country': text(country(event.country)),
        'Target': text(target(event.kind, event.name)),
        'Request': node('span', 'fw-gist', event.request || '—'),
        'Rule': node('span', 'fw-gist', event.rule),
        'Times': text(event.count),
    }));
    const headers = ['Last', 'Outcome', 'Address', 'Country', 'Target', 'Request', 'Rule', 'Times'];
    const more = view.found > view.rows.length ? `, of which the latest ${view.rows.length} are here` : '';
    return [
        node('p', 'fw-hint', `${view.attempts} attempts in ${view.found} rows${more}.`),
        clickable(table(headers, rows), view.rows, eventDetail),
    ];
}

// ─── Summary ─────────────────────────────────────────────────────────────────

function total(counts) {
    return counts.blocked + counts.would_block + counts.counted + counts.closed;
}

/** One bar for each hour or, when they are many, for each few hours. */
export function bars(hours, since, now, most = 84) {
    const HOUR = 3600;
    const first = Math.floor(since / HOUR);
    const count = Math.floor(now / HOUR) - first + 1;
    const step = Math.max(1, Math.ceil(count / most));
    const all = Array.from({ length: Math.ceil(count / step) }, (_, i) => ({
        at: (first + i * step) * HOUR,
        hours: step,
        total: 0,
    }));
    for (const hour of hours) {
        const bar = all[Math.floor((hour.at / HOUR - first) / step)];
        if (bar) bar.total += total(hour);
    }
    return all;
}

function chart(view) {
    const all = bars(view.hours, view.since, Math.floor(Date.now() / 1000));
    const highest = Math.max(1, ...all.map((bar) => bar.total));
    const el = node('div', 'card fw-chart');
    for (const bar of all) {
        const column = node('div', 'fw-bar');
        column.style.height = `${Math.max(bar.total ? 2 : 0, (bar.total / highest) * 100)}%`;
        column.setAttribute('title', `${when(bar.at)}: ${bar.total}`);
        el.appendChild(column);
    }
    return el;
}

function topList(title, entries, name) {
    const list = node('div', 'card', node('h2', 'fw-top-title', title));
    if (entries.length === 0) list.appendChild(node('p', 'fw-hint', 'Nothing.'));
    for (const entry of entries) {
        list.appendChild(node('div', 'count-row',
            node('span', 'count-label fw-gist', name(entry)),
            node('span', 'count-value', entry.count)));
    }
    return list;
}

/** Who is out for a while, because of a `ban`. */
function bansTable(bans) {
    if (!bans?.length) return [];
    const rows = bans.map((ban) => ({
        'Address': node('code', '', ban.source),
        'Country': text(country(ban.country)),
        'From': text(target(ban.target.kind, ban.target.name)),
        'Still For': text(fmtDuration(ban.left)),
        '': ban.monitoring ? stateBadge('monitoring') : text(''),
    }));
    return [
        node('h2', '', 'Banned now'),
        table(['Address', 'Country', 'From', 'Still For', ''], rows),
        node('p', 'fw-hint', 'To let someone back in, edit the file or add an exception to it.'),
    ];
}

function summaryTab(view) {
    const cards = node('div', 'card-grid');
    for (const [key, label] of [
        ['blocked', 'Blocked'],
        ['would_block', 'Would be blocked'],
        ['counted', 'Counted by the WAF'],
        ['closed', 'Closed by new rules'],
    ]) {
        cards.appendChild(node('div', 'card-item',
            node('div', 'card-item-label', label),
            node('div', 'card-item-value', view.totals[key])));
    }
    const address = (entry) => `${entry.what ?? 'many'}${entry.country ? ` · ${country(entry.country)}` : ''}`;
    return [
        cards,
        chart(view),
        ...bansTable(view.bans),
        node('div', 'fw-tops',
            topList('Addresses', view.ips, address),
            topList('Countries', view.countries, (entry) => country(entry.what)),
            topList('Targets', view.targets, (entry) => target(entry.what.kind, entry.what.name)),
            topList('Requests', view.requests, (entry) => entry.what),
            topList('Rules', view.rules, (entry) => entry.what)),
    ];
}

// ─── A try ───────────────────────────────────────────────────────────────────

const VERDICTS = {
    allowed: { label: 'gets in', kind: 'success' },
    refused: { label: 'is refused', kind: 'danger' },
    'would-be-refused': { label: 'gets in, but only because of monitor', kind: 'warning' },
};

export function verdictText(answer) {
    const where = [answer.country && country(answer.country), answer.continent].filter(Boolean).join(', ');
    const from = answer.file ? `${answer.file}` : 'no rules about it';
    const rule = answer.rule ? `: ${answer.rule}` : '';
    const status = answer.status ? `, answer ${answer.status}` : '';
    return `${from}${rule}${status}. ${where ? `The address is in ${where}.` : 'The address has no country.'}`;
}

/** The WAF rules that a request meets, and why. */
export function wafText(met) {
    const why = met.crs ? `, CRS ${met.crs}` : '';
    const found = met.found ? ` “${met.found}”` : '';
    return `WAF ${met.action}: ${met.rule}${found}${why}`;
}

function tester(ask) {
    const question = { kind: 'vhost', name: '', ip: '', path: '' };
    const answer = node('div', 'fw-answer');
    const kinds = Object.entries(KINDS).map(([kind, { one }]) => [kind, one]);
    const form = document.createElement('form');
    form.className = 'fw-toolbar';
    const button = node('button', 'fw-button', 'Try');
    button.type = 'submit';
    [
        select(kinds, question.kind, (value) => { question.kind = value; }),
        input('name (shop, 3500, …)', '', (value) => { question.name = value; }),
        input('address (203.0.113.7)', '', (value) => { question.ip = value; }),
        input('path (/admin)', '', (value) => { question.path = value; }),
        button,
    ].forEach((el) => form.appendChild(el));
    form.addEventListener('submit', async (event) => {
        event.preventDefault();
        const filled = Object.entries(question).filter(([, value]) => value.trim());
        try {
            const got = await ask(`${API}/check?${new URLSearchParams(filled)}`);
            const { label, kind } = VERDICTS[got.verdict] ?? { label: got.verdict, kind: 'default' };
            replace(answer, badge(label, kind), text(` ${verdictText(got)}`),
                got.waf && lines(got.waf.map(wafText)));
        } catch (err) {
            replace(answer, node('span', 'error-message', err.reason ?? err.message));
        }
    });
    return node('div', 'card',
        node('h2', 'fw-top-title', 'Who gets in?'),
        node('p', 'fw-hint', 'What the rules in force would do with a visitor. Nothing is sent and nothing is recorded.'),
        form, answer);
}

// ─── The panel ───────────────────────────────────────────────────────────────

const TABS = [['rules', 'Rules'], ['events', 'Events'], ['summary', 'Summary']];

/**
 * One instance of the panel. The page keeps it while it is refreshed, so that a
 * filter being written is not lost; `ask` fetches JSON.
 */
export function createFirewallView(ask) {
    const state = { tab: 'rules', rules: null, turn: 0, waiting: null };
    const filter = { hours: '24', outcome: '', kind: '', text: '' };
    const period = { hours: '24' };

    const content = node('div', '');
    const buttons = TABS.map(([id, label]) => {
        const button = node('button', 'fw-tab', label);
        button.addEventListener('click', () => {
            state.tab = id;
            replace(content, node('p', 'fw-hint', 'Loading…'));
            return show();
        });
        return [id, button];
    });

    const later = () => {
        clearTimeout(state.waiting);
        state.waiting = setTimeout(show, 300);
    };
    const pick = (what, key) => (value) => {
        what[key] = value;
        return show();
    };
    const kinds = Object.entries(KINDS).map(([kind, { one }]) => [kind, one]);
    const outcomes = Object.entries(OUTCOMES).map(([outcome, { label }]) => [outcome, label]);
    const tools = {
        rules: null,
        events: node('div', 'fw-toolbar',
            select(PERIODS, filter.hours, pick(filter, 'hours')),
            select([['', 'Any outcome'], ...outcomes], '', pick(filter, 'outcome')),
            select([['', 'Everything'], ...kinds], '', pick(filter, 'kind')),
            input('address, country, path, rule…', '', (value) => {
                filter.text = value;
                later();
            })),
        summary: node('div', '',
            tester(ask),
            node('div', 'fw-toolbar', select(PERIODS, period.hours, pick(period, 'hours')))),
    };
    const toolbar = node('div', '');
    const root = node('div', 'fw', node('div', 'fw-tabs', ...buttons.map(([, b]) => b)), toolbar, content);

    async function show() {
        // An answer that arrives after another question is about nothing.
        const turn = ++state.turn;
        for (const [id, button] of buttons) {
            button.classList[id === state.tab ? 'add' : 'remove']('active');
        }
        if (toolbar.children[0] !== (tools[state.tab] ?? undefined)) {
            replace(toolbar, tools[state.tab]);
        }
        try {
            let parts;
            if (state.tab === 'events') {
                const filled = Object.entries(filter).filter(([, value]) => value.trim());
                parts = eventsTab(await ask(`${API}/events?${new URLSearchParams(filled)}`));
            } else if (state.tab === 'summary') {
                parts = summaryTab(await ask(`${API}/summary?${new URLSearchParams(period)}`));
            } else {
                parts = rulesTab(state.rules);
            }
            if (turn === state.turn) replace(content, ...parts);
        } catch (err) {
            if (turn === state.turn) {
                replace(content, node('p', 'error-message', err.reason ?? err.message));
            }
        }
    }

    return {
        root,
        update(rules) {
            state.rules = rules;
            return show();
        },
    };
}

let view = null;

export default {
    id: 'firewall',
    title: 'Firewall',
    route: 'firewall',
    endpoint: API,
    refreshMs: 5000,
    // The router leaves the page as it is between one refresh and the next.
    keepsView: true,

    async render(el, data) {
        if (!data?.enabled) {
            view = null;
            replace(el, node('div', 'empty-state',
                node('p', '', 'The firewall is off: everyone may reach everything this server exposes.'),
                node('p', '', 'It is turned on with --firewall-dir, a directory with the rules.')));
            return;
        }
        view ??= createFirewallView(apiGet);
        if (el.children[0] !== view.root) replace(el, view.root);
        await view.update(data);
    },
};
