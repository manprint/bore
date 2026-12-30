/**
 * The vhosts, one by one and in depth: what protects each, who comes, what the
 * rules met and, before a file goes from monitor to enforce, what would change.
 */

import { detailRows } from '../modal.js';
import { fmtDuration } from '../ui.js';
import {
    API, PERIODS, badge, button, cards, clickable, country, countsText, hinted, many,
    node, number, pager, percent, replace, select, stateBadge, STATES, table, text, topList, when,
    ago, wide,
} from './pieces.js';
import { cameChart, metChart } from './chart.js';
import { createEvents } from './events.js';
import { createHistory } from './history.js';
import { byPurpose } from './request.js';
import { tester } from './try.js';

const VISITORS_PAGE = 20;

/** Who is out for a while, because of a `ban`. */
export function bansTable(bans) {
    if (!bans?.length) return [];
    const rows = bans.map((ban) => ({
        'Address': node('code', '', ban.source),
        'Country': text(country(ban.country)),
        'From': text(ban.target.name ? `${ban.target.kind} ${ban.target.name}` : ban.target.kind),
        'Still For': text(fmtDuration(ban.left)),
        '': ban.monitoring ? stateBadge('monitoring') : text(''),
    }));
    return [
        node('h2', '', 'Banned now'),
        wide(table(['Address', 'Country', 'From', 'Still For', ''], rows)),
        node('p', 'fw-hint', 'To let someone back in, edit the file or add an exception to it.'),
    ];
}

/** What was asked for, put together by purpose. */
export function purposes(requests, open) {
    const groups = byPurpose(requests).slice(0, 10);
    return topList('What they were after', groups, (group) => {
        const forms = group.different > 1 ? ` (${group.different} forms)` : '';
        return hinted(text(`${group.label}${forms}`), group.about ?? group.label);
    }, { hint: 'A guess from the requests that a rule was met for.', open });
}

// ─── All of them ─────────────────────────────────────────────────────────────

/** `31 block, 15 count`. */
function wafText(waf) {
    if (!waf || waf.block + waf.count === 0) return 'off';
    const parts = [[waf.block, 'block'], [waf.count, 'count'], [waf.disabled, 'off']];
    return parts.filter(([n]) => n).map(([n, what]) => `${n} ${what}`).join(', ');
}

function listTable(view, open) {
    const all = view.components;
    if (all.length === 0) {
        return [node('p', 'empty-state', 'No vhost has come up yet.')];
    }
    const rows = all.map((one) => ({
        'Vhost': node('span', one.here ? '' : 'fw-idle', node('strong', '', one.name), one.here ? null : ' (not connected)'),
        'Rules': one.file
            ? node('span', '', node('code', '', one.file), one.own_file ? null : hinted(node('span', 'fw-idle', ' shared'),
                'It has no file of its own: these are the rules of every vhost without one.'))
            : hinted(badge('none', 'danger'), 'No rules are about it: everyone gets in.'),
        'State': one.state ? stateBadge(one.state) : text('—'),
        'Requests': text(number(one.came)),
        'Addresses': text(number(one.visitors)),
        'Refused': hinted(text(one.refused ? `${number(one.refused)} (${percent(one.refused, one.came)})` : '0'),
            one.state === 'monitoring' ? 'They would be: the file says mode: monitor.' : 'Requests that did not get in.'),
        'Rules Met': text(countsText(one.met)),
        'Last': one.last ? hinted(text(ago(one.last)), when(one.last)) : text('—'),
        'WAF': text(wafText(one.waf)),
        'Banned': text(number(one.banned)),
    }));
    const headers = ['Vhost', 'Rules', 'State', 'Requests', 'Addresses', 'Refused', 'Rules Met', 'Last', 'WAF', 'Banned'];
    return [
        node('p', 'fw-hint', 'Click a vhost for everything about it.'),
        wide(clickable(table(headers, rows), all, (one) => open(one.name))),
        node('p', 'fw-hint', sinceText(view)),
    ];
}

function sinceText(view) {
    return view.counting_since > view.since
        ? `Requests and addresses are counted since ${when(view.counting_since)}. What the rules met before is known from the log.`
        : `Since ${when(view.since)}.`;
}

// ─── One of them ─────────────────────────────────────────────────────────────

/** Some of its requests are refused and some are not: it may be an honest one. */
export function mayBeHonest(visitor) {
    return visitor.refused > 0 && visitor.came > visitor.refused && !visitor.kept_out && !visitor.listed;
}

/**
 * What matters most about a vhost, in sentences: `[{ text, kind }]`. `kind` is
 * `danger`, `warning`, `success` or nothing.
 */
export function inShort(view) {
    const { file, name } = view;
    if (!file) {
        return [{
            kind: 'danger',
            text: `No rules are about this vhost: everyone gets in, and nothing is watched. Write vhosts/${name}.yml, or vhosts/_default.yml for every vhost without a file.`,
        }];
    }
    const all = [];
    if (file.error) {
        all.push({ kind: 'danger', text: `${file.file}: ${file.error}. ${STATES[file.state]?.hint ?? ''}` });
    }
    const isMonitor = file.state === 'monitoring' || file.rules?.mode === 'monitor';
    const period = view.counting_since > view.since ? `since ${when(view.counting_since)}` : 'in this period';
    const share = `${many(view.refused, 'request')} out of ${number(view.came)} (${percent(view.refused, view.came)})`;
    if (isMonitor) {
        all.push({
            kind: 'warning',
            text: 'Monitor: nobody is refused. '
                + (view.came === 0 ? `Nobody came ${period}.`
                    : view.refused === 0 ? `With mode: enforce nothing would have changed for the ${many(view.came, 'request')} that came ${period}.`
                        : `With mode: enforce it would have refused ${share}, ${period}.`),
        });
    } else if (file.state === 'active') {
        all.push({
            kind: 'success',
            text: view.came === 0 ? `The rules are applied. Nobody came ${period}.` : `The rules are applied: they refused ${share}, ${period}.`,
        });
    }
    const honest = view.visitors.filter(mayBeHonest);
    if (honest.length > 0) {
        all.push({
            kind: 'warning',
            text: `${honest.length === 1 ? '1 address was' : `${number(honest.length)} addresses were`} stopped by the rules for some requests and not for others: look at ${honest.length === 1 ? 'it' : 'them'} in Visitors${isMonitor ? ' before going to enforce' : ''}, they may be honest visitors.`,
        });
    }
    const listed = view.visitors.filter((one) => one.listed);
    if (listed.length > 0) {
        all.push({ text: `${many(listed.length, 'address', 'addresses')} of those that came ${listed.length === 1 ? 'is' : 'are'} in the lists of attackers or scanners.` });
    }
    const whole = view.zones[0];
    if (whole && !whole.allow && whole.deny.length === 0) {
        const isOff = whole.waf.block + whole.waf.count === 0;
        all.push(isOff && !whole.rate_limits.length
            ? { kind: 'danger', text: 'The file restricts nothing on the whole site: neither who may come, nor what they may ask.' }
            : { text: 'Everyone may come, from every country. What they ask for goes through the WAF.' });
    } else if (whole && whole.waf.block + whole.waf.count === 0) {
        all.push({ text: 'The WAF is off: who gets in may ask for anything.' });
    }
    if (!file.own_file) {
        all.push({ text: `It has no file of its own: ${file.file} applies, as to every vhost without one. To give it rules of its own, write vhosts/${name}.yml, which replaces that file and does not add to it.` });
    }
    return all;
}

function overview(view, { openHours, search }) {
    const isMonitor = view.file?.state === 'monitoring' || view.file?.rules?.mode === 'monitor';
    const honest = view.visitors.filter(mayBeHonest).length;
    const parts = inShort(view).map(({ kind, text: said }) => (
        node('div', `fw-note${kind ? ` fw-note-${kind}` : ''}`, said)));
    parts.push(cards([
        ['Requests', view.came, 'everything that arrived'],
        [isMonitor ? 'Would be refused' : 'Refused', view.refused, percent(view.refused, view.came)],
        ['Addresses', view.visitors_found, honest ? `${number(honest)} to look at` : null],
        ['Met by the WAF', view.waf.reduce((n, { met }) => n + met.blocked + met.would_block + met.counted, 0),
            'every rule counts on its own'],
        ['Banned now', view.bans.length, view.file?.rules?.ban ? null : 'no ban in its file'],
    ]));
    parts.push(cameChart(view, isMonitor, 'Requests', ['request', 'requests']));
    parts.push(metChart(view, openHours));
    parts.push(...bansTable(view.bans));
    parts.push(node('p', 'fw-hint', sinceText(view)));
    parts.push(node('div', 'fw-tops',
        topList('Rules met', view.rules, (entry) => entry.what, { open: (entry) => search(entry.what) }),
        purposes(view.requests),
        topList('Addresses that met a rule', view.ips,
            (entry) => `${entry.what ?? 'many'}${entry.country ? ` · ${country(entry.country)}` : ''}`,
            { open: (entry) => entry.what && search(entry.what) }),
        topList('Where they came from', view.countries.slice(0, 10).map(({ country: code, came }) => ({ what: code, count: came })),
            (entry) => country(entry.what), { hint: 'Every request, refused or not.' })));
    return parts;
}

function visitorNotes(one) {
    const notes = [];
    if (mayBeHonest(one)) {
        notes.push(hinted(badge('look at it', 'warning'), 'Some of its requests meet a rule and others do not: it may be an honest visitor.'));
    }
    for (const list of one.listed ?? []) {
        notes.push(hinted(badge(list, 'danger'), `It is in reputation/${list}.txt`));
    }
    if (one.kept_out) {
        notes.push(hinted(badge('kept out', 'danger'), `Whatever it asks for: ${one.kept_out}`));
    }
    return node('span', 'fw-notes', ...notes);
}

function visitors(view, { page, go, search }) {
    if (view.visitors.length === 0) {
        return [node('p', 'empty-state', 'Nobody came in this period.'), node('p', 'fw-hint', sinceText(view))];
    }
    const isMonitor = view.file?.state === 'monitoring';
    const refused = isMonitor ? 'Would Be Refused' : 'Refused';
    const shown = view.visitors.slice(page * VISITORS_PAGE, (page + 1) * VISITORS_PAGE);
    const rows = shown.map((one) => ({
        'Address': node('code', '', one.ip),
        'Country': text(country(one.country)),
        'Requests': text(number(one.came)),
        [refused]: text(one.refused ? `${number(one.refused)} (${percent(one.refused, one.came)})` : '0'),
        'First': text(when(one.first)),
        'Last': text(when(one.last)),
        'Notes': visitorNotes(one),
    }));
    const some = view.visitors_found > view.visitors.length
        ? ` The ${number(view.visitors.length)} that matter most, of ${number(view.visitors_found)}.` : '';
    const countries = view.countries.map((one) => ({
        'Country': text(country(one.country)),
        'Requests': text(number(one.came)),
        [refused]: text(one.refused ? `${number(one.refused)} (${percent(one.refused, one.came)})` : '0'),
    }));
    return [
        node('h2', '', 'Addresses'),
        node('p', 'fw-hint', `First those with something refused, then by requests. The numbers of an address are since it first came. Click one for its events.${some}`),
        wide(clickable(table(['Address', 'Country', 'Requests', refused, 'First', 'Last', 'Notes'], rows), shown, (one) => search(one.ip))),
        pager(page, view.visitors.length, go, VISITORS_PAGE),
        node('h2', '', 'Countries'),
        wide(table(['Country', 'Requests', refused], countries)),
        node('p', 'fw-hint', sinceText(view)),
    ].filter(Boolean);
}

const WAF_FILTERS = [
    ['', 'All the rules'], ['met', 'Met in this period'], ['block', 'That block'], ['count', 'That count'], ['disabled', 'Off'],
];
const ACTIONS = { block: 'danger', count: 'primary', disabled: 'default' };

function waf(view, { only, pick, search }) {
    const total = (met) => met.blocked + met.would_block + met.counted + met.closed;
    const wanted = view.waf.filter((rule) => (
        !only || (only === 'met' ? total(rule.met) > 0 : rule.action === only)));
    // Those that were met first; the others in their order.
    wanted.sort((a, b) => total(b.met) - total(a.met));
    const rows = wanted.map((rule) => ({
        'Rule': node('code', 'fw-gist', rule.rule),
        'Group': text(rule.set),
        'Looks In': text(rule.place),
        'For': text(rule.about),
        'Action': node('span', 'fw-notes', badge(rule.action === 'disabled' ? 'off' : rule.action, ACTIONS[rule.action] ?? 'default'),
            rule.count_by_default && rule.action === 'count'
                ? hinted(node('span', 'fw-idle', 'as AWS'), 'block on the whole group leaves this rule in count, as AWS does. Name it to make it block.') : null),
        'Met': text(countsText(rule.met)),
        'Last': rule.last ? text(when(rule.last)) : text('—'),
    }));
    const changes = view.zones.slice(1).filter((zone) => Object.keys(zone.waf_changes).length > 0);
    const isMonitor = view.file?.state === 'monitoring';
    return [
        node('div', 'fw-toolbar', select(WAF_FILTERS, only, pick, 'Which rules')),
        node('p', 'fw-hint',
            `On the whole site: ${wafText(view.zones[0]?.waf)}.${isMonitor ? ' The file is in monitor: also the rules that block only tell.' : ''}`),
        rows.length
            ? wide(clickable(table(['Rule', 'Group', 'Looks In', 'For', 'Action', 'Met', 'Last'], rows), wanted, (rule) => search(rule.rule)))
            : node('p', 'empty-state', 'No rule here.'),
        ...changes.map((zone) => node('div', 'fw-lines',
            node('h2', '', `Under ${zone.path}`),
            ...Object.entries(zone.waf_changes).map(([rule, action]) => (
                node('div', '', node('code', '', rule), `: ${action === 'disabled' ? 'off' : action}`))))),
    ];
}

/** The text of a file with its line numbers, and the line of a mistake marked. */
function fileText(file) {
    const wrong = Number(/^line (\d+)/.exec(file.error ?? '')?.[1] ?? 0);
    const all = file.text.replace(/\n$/, '').split('\n');
    return node('div', 'fw-file', ...all.map((line, i) => (
        node('div', i + 1 === wrong ? 'fw-line fw-wrong' : 'fw-line',
            node('span', 'fw-line-number', i + 1),
            node('span', 'fw-line-text', line)))));
}

function rules(view, lists) {
    const { file } = view;
    if (!file) return inShort(view).map(({ text: said }) => node('div', 'fw-note fw-note-danger', said));
    const zones = view.zones.map((zone) => ({
        'Path': zone.path ? node('code', 'fw-gist', zone.path) : text('the whole site'),
        'Who Gets In': node('span', 'fw-gist', zone.allow ? `only ${zone.allow.join(', ')}` : 'everyone'),
        'Who Does Not': node('span', 'fw-gist', zone.deny.join(', ') || 'nobody'),
        'At Most': node('span', 'fw-gist', zone.rate_limits.join('; ') || 'no limit'),
        'WAF': node('span', 'fw-gist', wafText(zone.waf) + (zone.waf_except.length ? `, not for ${zone.waf_except.join(', ')}` : '')),
        'Answer to Who Is Refused': text(zone.status),
    }));
    // The lists that the file names, and those that these name.
    const named = new Map();
    const follow = (entries) => {
        for (const entry of entries ?? []) {
            const name = /^list:(.*)$/.exec(entry)?.[1];
            const list = name && !named.has(name) && lists.find((one) => one.name === name);
            if (list) {
                named.set(name, list.entries);
                follow(list.entries);
            }
        }
    };
    for (const zone of view.zones) [zone.allow, zone.deny, zone.waf_except].forEach(follow);
    return [
        node('p', 'fw-hint', node('code', '', file.file), ' ', stateBadge(file.state),
            file.loaded ? ` in force since ${when(file.loaded)}` : null),
        file.error && node('div', 'fw-note fw-note-danger', file.error),
        zones.length > 0 && node('h2', '', 'What applies, path by path'),
        zones.length > 0 && wide(table(['Path', 'Who Gets In', 'Who Does Not', 'At Most', 'WAF', 'Answer to Who Is Refused'], zones)),
        zones.length > 0 && node('p', 'fw-hint', 'With what each path takes from those above it. The longest path that covers a request is the one that counts.'),
        file.rules && node('p', '', node('strong', '', 'Ban: '), file.rules.ban ?? 'none: who is refused may try again at once'),
        named.size > 0 && node('h2', '', 'Named lists it uses'),
        named.size > 0 && table(['Name', 'Entries'], [...named].map(([name, entries]) => ({
            'Name': text(name),
            'Entries': node('span', 'fw-gist', entries.join(', ')),
        }))),
        file.text != null && node('h2', '', 'The file'),
        file.text != null && fileText(file),
    ].filter(Boolean);
}

function definitions(rows) {
    const dl = node('dl', 'fw-definitions');
    for (const { label, value } of rows) {
        dl.appendChild(node('dt', '', label));
        dl.appendChild(node('dd', 'fw-gist', value));
    }
    return dl;
}

const SITE_FIRST = [
    'subdomain', 'notes', 'peer', 'client_version', 'local_host', 'local_port', 'uptime_secs', 'current_path',
    'udp', 'tls', 'basic_auth', 'active', 'relay_tx_bytes', 'relay_rx_bytes',
];

const SITE_LABELS = {
    Udp: 'UDP', Tls: 'TLS', Active: 'Connections Now', 'Uptime Secs': 'Connected For',
    'Relay Tx Bytes': 'Sent to It by Relay', 'Relay Rx Bytes': 'Received from It by Relay',
};

function site(view, config) {
    const parts = [];
    const { provider } = view;
    if (provider) {
        const { request_headers, response_headers, request_header_pairs, response_header_pairs, ...rest } = provider;
        // What matters first; then all the rest, as it comes.
        const first = Object.fromEntries(SITE_FIRST.filter((key) => key in rest).map((key) => [key, rest[key]]));
        parts.push(node('h2', '', 'The bore client that serves it'), definitions(
            detailRows({ ...first, ...rest }).map(({ label, value }) => ({ label: SITE_LABELS[label] ?? label, value }))));
        for (const [title, pairs] of [
            ['Headers added to requests', request_header_pairs],
            ['Headers added to answers', response_header_pairs],
        ]) {
            if (!pairs?.length) continue;
            parts.push(node('h2', '', title), wide(table(['Name', 'Value'], pairs.map(([name, value]) => ({
                'Name': node('code', '', name),
                'Value': node('span', 'fw-gist', value),
            })))));
        }
        if ([request_header_pairs, response_header_pairs].flat().some((pair) => pair?.[0]?.startsWith('?'))) {
            parts.push(node('p', 'fw-hint', 'A name that starts with ? is added only when the application does not send that header.'));
        }
    } else {
        parts.push(node('div', 'fw-note fw-note-warning', 'No bore client is serving this vhost now.'));
    }
    if (config) {
        const limit = (n) => (n ? number(n) : 'no limit');
        parts.push(node('h2', '', 'What the server says about every vhost'), definitions([
            { label: 'Name', value: config.vhost_base_domain ? `${view.name}.${config.vhost_base_domain}` : view.name },
            { label: 'HTTP and HTTPS', value: config.vhost_mode ?? '—' },
            { label: 'Connections at the Same Time', value: limit(config.max_conns) },
            { label: 'For Each Tunnel', value: limit(config.max_conns_per_tunnel) },
            { label: 'For Each Address', value: limit(config.max_conns_per_ip) },
        ]));
    }
    return parts;
}

const PAGES = [
    ['overview', 'Overview'], ['visitors', 'Visitors'], ['events', 'Events'], ['waf', 'WAF'],
    ['rules', 'Rules'], ['history', 'History'], ['site', 'Site'], ['try', 'Try'],
];

function createDetail(ask, name, hours, lists, back) {
    const about = { kind: 'vhost', name };
    const state = { page: 'overview', hours, visitors: 0, waf: '', view: null, config: null, turn: 0, said: null };
    const events = createEvents(ask, about);
    const history = createHistory(ask, about);
    const trying = tester(ask, about);
    const content = node('div', '', node('p', 'fw-hint', 'Loading…'));
    const badges = node('span', '');

    const goTo = (page) => {
        state.page = page;
        state.said = null;
        return show();
    };
    const search = (value) => {
        events.openText(value);
        return goTo('events');
    };
    const openHours = (from, to) => {
        events.openHours(from, to);
        return goTo('events');
    };
    const tabs = PAGES.map(([id, label]) => [id, button(label, 'fw-tab fw-subtab', () => goTo(id))]);
    const period = select(PERIODS, hours, (value) => {
        state.hours = value;
        state.visitors = 0;
        state.said = null;
        return show();
    }, 'Period');
    const root = node('div', '',
        node('div', 'fw-toolbar fw-head',
            button('‹ All the vhosts', 'fw-link', back),
            node('h2', 'fw-name', name), badges, period),
        node('div', 'fw-tabs', ...tabs.map(([, el]) => el)), content);

    function paint() {
        const { view, page } = state;
        const again = (change) => {
            Object.assign(state, change);
            replace(content, ...paint());
        };
        switch (page) {
            case 'visitors': return visitors(view, { page: state.visitors, go: (to) => again({ visitors: to }), search });
            case 'waf': return waf(view, { only: state.waf, pick: (only) => again({ waf: only }), search });
            case 'rules': return rules(view, lists());
            case 'site': return site(view, state.config);
            default: return overview(view, { openHours, search });
        }
    }

    async function show() {
        const turn = ++state.turn;
        for (const [id, el] of tabs) el.classList[id === state.page ? 'add' : 'remove']('active');
        events.period(state.hours);
        period.hidden = !['overview', 'visitors', 'events', 'waf'].includes(state.page);
        // These look after themselves.
        const kept = { events, history, try: { root: trying } }[state.page];
        if (kept) {
            if (content.children[0] !== kept.root) replace(content, kept.root);
            state.said = null;
            await kept.show?.();
            return;
        }
        try {
            const wanted = new URLSearchParams({ ...about, hours: state.hours });
            const [view, config] = await Promise.all([
                ask(`${API}/detail?${wanted}`),
                state.page === 'site' ? ask('/admin/api/v1/config') : state.config,
            ]);
            if (turn !== state.turn) return;
            const said = JSON.stringify([state.page, view, config]);
            if (said === state.said) return;
            Object.assign(state, { view, config, said });
            state.visitors = Math.min(state.visitors, Math.max(0, Math.ceil(view.visitors.length / VISITORS_PAGE) - 1));
            replace(badges, view.file ? stateBadge(view.file.state) : badge('no rules', 'danger'),
                view.provider ? null : badge('not connected', 'default'));
            replace(content, ...paint());
        } catch (err) {
            if (turn !== state.turn) return;
            state.said = null;
            replace(content, node('p', 'error-message', err.reason ?? err.message));
        }
    }

    return { root, show };
}

/** The tab: all the vhosts, or the one that was clicked. `lists`: the named ones. */
export function createVhosts(ask, lists) {
    let hours = '24';
    let detail = null;
    let turn = 0;
    let said = null;
    const content = node('div', '', node('p', 'fw-hint', 'Loading…'));
    const list = node('div', '',
        node('div', 'fw-toolbar', select(PERIODS, hours, (value) => {
            hours = value;
            return show();
        }, 'Period')), content);
    const root = node('div', '', list);

    const open = (name) => {
        detail = createDetail(ask, name, hours, lists, () => {
            detail = null;
            replace(root, list);
            return show();
        });
        replace(root, detail.root);
        return detail.show();
    };

    async function show() {
        if (detail) return detail.show();
        const mine = ++turn;
        try {
            const view = await ask(`${API}/vhosts?${new URLSearchParams({ hours })}`);
            if (mine !== turn || detail) return;
            // `3m ago` changes on its own.
            const now = JSON.stringify([view, Math.floor(Date.now() / 60000)]);
            if (now === said) return;
            said = now;
            replace(content, ...listTable(view, open));
        } catch (err) {
            if (mine !== turn || detail) return;
            said = null;
            replace(content, node('p', 'error-message', err.reason ?? err.message));
        }
    }

    return { root, show, open };
}
