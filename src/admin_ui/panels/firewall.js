/**
 * Firewall panel: the rules in force, what they refused, each vhost in depth and
 * a way to try the rules. Read only: rules are files on the server
 * (docs/firewall/). The pieces are in `../firewall/`.
 */

import { closeModal, openModal } from '../modal.js';
import { apiGet } from '../api.js';
import {
    API, PERIODS, STATES, ago, badge, button, cards, clickable, country, countsText, hinted, lines,
    many, node, number, replace, select, stateBadge, table, target, text, topList, when, wide,
} from '../firewall/pieces.js';
import { createEvents } from '../firewall/events.js';
import { createHistory } from '../firewall/history.js';
import { tester } from '../firewall/try.js';
import { cameChart, metChart } from '../firewall/chart.js';
import { bansTable, createVhosts, purposes } from '../firewall/vhosts.js';

export { country, target };
export { bars } from '../firewall/chart.js';
export { verdictText, wafText } from '../firewall/try.js';

/** The data files, and after how many days they are too old. */
const DATA = {
    countries: { label: 'Countries', days: 62 },
    attackers: { label: 'Addresses of attackers', days: 30 },
    scanners: { label: 'Addresses of scanners', days: 30 },
    ddos: {
        label: 'Addresses seen in DDoS attacks',
        days: 30,
        without: 'no list, as nobody publishes a reliable one. It is optional, and it is not what protects from DDoS (manual, section 16)',
    },
};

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

/** `openVhost(name)` shows the page of a vhost. */
function fileDetail(file, openVhost) {
    const rules = file.rules;
    const more = file.kind === 'vhost' ? (file.name == null ? file.protects ?? [] : [file.name]) : [];
    const rows = [
        { label: 'Applies To', value: text(appliesTo(file)) },
        { label: 'State', value: stateBadge(file.state) },
        file.error && { label: 'Mistake', value: text(file.error) },
        { label: 'Rules Read', value: text(file.loaded ? `${when(file.loaded)} (${ago(file.loaded)})` : 'never') },
        { label: 'In Use Now', value: badge(file.in_use ? 'Yes' : 'No', file.in_use ? 'success' : 'default') },
        rules && { label: 'Rules', value: lines(scopeLines(rules)) },
        ...(rules?.paths ?? []).map((path) => ({
            label: `Path ${path.path}`,
            value: lines(scopeLines(path)),
        })),
        { label: 'Last 24 Hours', value: text(countsText(file.last_24h)) },
        more.length > 0 && {
            label: 'In Depth',
            value: node('span', 'fw-notes', ...more.map((name) => button(name, 'fw-link', () => {
                closeModal();
                openVhost(name);
            }))),
        },
    ];
    openModal(file.file, rows.filter(Boolean));
}

/** Of a default, also which ones they are now. */
function appliesTo(file) {
    const what = target(file.kind, file.name);
    return file.protects?.length ? `${what}: ${file.protects.join(', ')}` : what;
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

function rulesTab(view, openVhost) {
    const files = view.files.filter((file) => file.kind != null);
    const parts = problems(view);
    const watching = files.filter((file) => file.state === 'monitoring').length;
    if (watching > 0) {
        const all = watching === files.length ? 'Every file is' : `${number(watching)} of ${many(files.length, 'file')} ${watching === 1 ? 'is' : 'are'}`;
        parts.push(node('div', 'fw-note fw-note-warning',
            `${all} in monitor: what they would refuse gets in, and is told here. To apply a file, take mode: monitor out of it.`));
    }
    if (files.length === 0) {
        parts.push(node('p', 'empty-state', `No rules in ${view.dir}: nothing is restricted.`));
    } else {
        const rows = files.map((file) => ({
            'Applies To': node('span', file.in_use ? '' : 'fw-idle', appliesTo(file)),
            'State': stateBadge(file.state),
            'Rules': node('span', 'fw-gist', gist(file.rules)),
            'Last 24 Hours': text(countsText(file.last_24h)),
            'File': node('code', '', file.file),
        }));
        const headers = ['Applies To', 'State', 'Rules', 'Last 24 Hours', 'File'];
        parts.push(node('p', 'fw-hint', `The files in ${view.dir}. Click one for all of it; in Vhosts each vhost is told in depth.`));
        parts.push(wide(clickable(table(headers, rows), files, (file) => fileDetail(file, openVhost))));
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
    const { label, days, without } = DATA[data.what] ?? { label: data.what, days: Infinity };
    if (!data.file) return node('p', 'fw-hint', `${label}: ${without ?? 'none'}`);
    const age = Math.floor(Date.now() / 1000) - (data.made ?? 0);
    const old = data.made && age > days * 86400;
    return node('p', 'fw-hint',
        `${label}: ${data.kind}, of ${data.made ? `${when(data.made)}, ${ago(data.made)}` : 'unknown date'} (${data.file}) `,
        old ? badge('old: bore firewall update', 'warning') : null);
}

// ─── Summary ─────────────────────────────────────────────────────────────────

function summaryTab(view, { openHours, search }) {
    const { totals } = view;
    const address = (entry) => `${entry.what ?? 'many'}${entry.country ? ` · ${country(entry.country)}` : ''}`;
    const since = view.counting_since > view.since
        ? `counted since ${when(view.counting_since)}`
        : 'requests or, where there are none, connections';
    return [
        node('p', 'fw-hint', `Since ${when(view.since)}: whole hours. Everything here is about this period, for every file together.`),
        cards([
            ['Arrived', view.came ?? 0, since],
            ['Blocked', totals.blocked, 'never reached the service'],
            ['Would be blocked', totals.would_block, 'got in: mode: monitor'],
            ['Counted', totals.counted, 'got in: a WAF rule in count, or a wrong password'],
            ['Closed', totals.closed, 'put out by a change of the rules'],
        ]),
        metChart(view, openHours),
        view.came == null ? null : cameChart(view, null, 'Who arrived', ['arrival', 'arrivals']),
        ...bansTable(view.bans),
        node('div', 'fw-tops',
            topList('Addresses', view.ips, address, { open: (entry) => entry.what && search(entry.what) }),
            topList('Countries', view.countries, (entry) => country(entry.what)),
            topList('Targets', view.targets, (entry) => target(entry.what.kind, entry.what.name)),
            purposes(view.requests),
            topList('Rules', view.rules, (entry) => entry.what, { open: (entry) => search(entry.what) })),
    ].filter(Boolean);
}

// ─── The panel ───────────────────────────────────────────────────────────────

const TABS = [['rules', 'Rules'], ['vhosts', 'Vhosts'], ['events', 'Events'], ['summary', 'Summary'], ['history', 'History']];

/**
 * One instance of the panel. The page keeps it while it is refreshed, so that a
 * filter being written is not lost; `ask` fetches JSON.
 */
export function createFirewallView(ask) {
    const state = { tab: 'rules', rules: null, turn: 0, said: null };
    const period = { hours: '24' };

    const goTo = (tab) => {
        state.tab = tab;
        return show();
    };
    const events = createEvents(ask);
    const history = createHistory(ask);
    const vhosts = createVhosts(ask, () => state.rules?.lists ?? []);
    const rules = node('div', '');
    const summary = node('div', '', node('p', 'fw-hint', 'Loading…'));
    const pages = {
        rules,
        vhosts: vhosts.root,
        events: events.root,
        summary: node('div', '',
            node('div', 'fw-toolbar', select(PERIODS, period.hours, (value) => {
                period.hours = value;
                return show();
            }, 'Period')),
            summary,
            tester(ask)),
        history: history.root,
    };
    const openVhost = (name) => {
        vhosts.open(name);
        return goTo('vhosts');
    };
    const actions = {
        openHours: (from, to) => {
            events.period(period.hours);
            events.openHours(from, to);
            return goTo('events');
        },
        search: (value) => {
            events.period(period.hours);
            events.openText(value);
            return goTo('events');
        },
    };

    const tabs = TABS.map(([id, label]) => [id, button(label, 'fw-tab', () => goTo(id))]);
    const content = node('div', '');
    const root = node('div', 'fw', node('div', 'fw-tabs', ...tabs.map(([, el]) => el)), content);

    async function showSummary() {
        // An answer that arrives after another question is about nothing.
        const turn = ++state.turn;
        try {
            const view = await ask(`${API}/summary?${new URLSearchParams(period)}`);
            const said = JSON.stringify(view);
            // What has not changed stays as it is: a selected text, an open hint.
            if (turn !== state.turn || said === state.said) return;
            state.said = said;
            replace(summary, ...summaryTab(view, actions));
        } catch (err) {
            if (turn !== state.turn) return;
            state.said = null;
            replace(summary, node('p', 'error-message', err.reason ?? err.message));
        }
    }

    async function show() {
        for (const [id, el] of tabs) {
            el.classList[id === state.tab ? 'add' : 'remove']('active');
        }
        const page = pages[state.tab];
        if (content.children[0] !== page) replace(content, page);
        if (state.tab === 'vhosts') await vhosts.show();
        else if (state.tab === 'events') await events.show();
        else if (state.tab === 'summary') await showSummary();
        else if (state.tab === 'history') await history.show();
        else if (state.rules) replace(rules, ...rulesTab(state.rules, openVhost));
    }

    return {
        root,
        update(given) {
            state.rules = given;
            return show();
        },
    };
}

let view = null;

export default {
    id: 'firewall',
    title: 'Firewall',
    about: 'Who may enter where, and who was refused. Read only: the rules are files on the server.',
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
