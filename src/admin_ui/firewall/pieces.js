/**
 * What every tab of the firewall section is made of.
 *
 * Paths, names and addresses are chosen by whoever knocks at the server. They
 * reach the page as text nodes only, through `node()`.
 */

import { LOCALE, badge, table, fmtDuration } from '../ui.js';
import { openModal } from '../modal.js';
import { purpose, readable, shortened } from './request.js';

export const API = '/admin/api/v1/firewall';

/** Each component: what one is called, and what comes to it. */
export const KINDS = {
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

export const STATES = {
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

/** In the order they are drawn, from the bottom of a bar. */
export const OUTCOMES = {
    blocked: {
        key: 'blocked', label: 'blocked', kind: 'danger',
        hint: 'Refused: it never reached the service.',
    },
    'would-block': {
        key: 'would_block', label: 'would be blocked', kind: 'warning',
        hint: 'It got in. The rules would refuse it, but the file says mode: monitor.',
    },
    counted: {
        key: 'counted', label: 'counted', kind: 'default',
        hint: 'It got in. A WAF rule that only counts was met, or a password was wrong.',
    },
    closed: {
        key: 'closed', label: 'closed', kind: 'primary',
        hint: 'It was open already when a change of the rules put it out.',
    },
};

export const PERIODS = [['1', 'Last hour'], ['24', 'Last 24 hours'], ['168', 'Last 7 days']];

/** Rows of a page. */
export const PAGE = 40;

/** An element with a class and, as plain text or as children, its content. */
export function node(tag, className, ...content) {
    const el = document.createElement(tag);
    if (className) el.className = className;
    for (const part of content) {
        if (part == null || part === false) continue;
        el.appendChild(part instanceof HTMLElement ? part : text(part));
    }
    return el;
}

export function text(value) {
    const span = document.createElement('span');
    span.textContent = String(value);
    return span;
}

/** The same element, with a word of explanation where the pointer stops. */
export function hinted(el, hint) {
    if (hint) el.setAttribute('title', hint);
    return el;
}

export function replace(el, ...content) {
    el.textContent = '';
    content.filter(Boolean).forEach((part) => el.appendChild(part));
}

export function button(label, className, onClick) {
    const el = node('button', className, label);
    el.type = 'button';
    el.addEventListener('click', onClick);
    return el;
}

export function select(options, value, onChange, label) {
    const el = document.createElement('select');
    for (const [key, name] of options) {
        const option = document.createElement('option');
        option.value = key;
        option.textContent = name;
        el.appendChild(option);
    }
    el.value = value;
    if (label) el.setAttribute('aria-label', label);
    el.addEventListener('change', () => onChange(el.value));
    return el;
}

export function input(placeholder, value, onInput) {
    const el = document.createElement('input');
    el.type = 'text';
    el.setAttribute('placeholder', placeholder);
    el.setAttribute('aria-label', placeholder);
    el.value = value;
    el.addEventListener('input', () => onInput(el.value));
    return el;
}

// ─── Words ───────────────────────────────────────────────────────────────────

export function number(value) {
    return Number(value ?? 0).toLocaleString('en');
}

/** `1 request`, `2 requests`, `1,204 requests`. */
export function many(count, one, more = `${one}s`) {
    return `${number(count)} ${count === 1 ? one : more}`;
}

export function percent(part, whole) {
    if (!whole || !part) return '0%';
    const share = (part / whole) * 100;
    if (share < 0.1) return 'less than 0.1%';
    return `${share < 10 ? share.toFixed(1) : Math.round(share)}%`;
}

/** `30 Dec 2026, 18:55:59`. */
export function when(secs) {
    return secs ? new Date(secs * 1000).toLocaleString(LOCALE, {
        day: 'numeric', month: 'short', year: 'numeric', hour: '2-digit', minute: '2-digit', second: '2-digit',
    }) : 'N/A';
}

export function ago(secs) {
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

/** A row of a list of countries. A private address has none, and neither has one the database does not know. */
export function countryRow({ what }) {
    return what ? country(what) : 'local or unknown';
}

/** What a file, or an event, is about. `name` is null for a `_default.yml`. */
export function target(kind, name) {
    const known = KINDS[kind];
    if (!known) return kind == null ? 'named lists' : `${kind} ${name ?? ''}`.trim();
    if (!known.named) return known.one;
    return name == null ? `every other ${known.one}` : `${known.one} ${name}`;
}

/** What the rules met, in words: `12 blocked, 1 closed`. */
export function countsText(counts) {
    const parts = Object.values(OUTCOMES).map(({ key, label }) => [counts?.[key], label]);
    return parts.filter(([n]) => n).map(([n, what]) => `${number(n)} ${what}`).join(', ') || 'nothing';
}

// ─── Small pieces ────────────────────────────────────────────────────────────

export function stateBadge(state) {
    const { label, kind, hint } = STATES[state] ?? { label: state, kind: 'default' };
    return hinted(badge(label, kind), hint);
}

export function outcomeBadge(outcome) {
    const { label, kind, hint } = OUTCOMES[outcome] ?? { label: outcome, kind: 'default' };
    return hinted(badge(label, kind), hint);
}

export function lines(all) {
    return node('div', 'fw-lines', ...all.map((line) => node('div', '', line)));
}

/** A request in a table: what it is after, and its path as a person reads it. */
export function requestCell(request) {
    if (!request) return text('—');
    const { method, path } = readable(request);
    const why = purpose(request);
    return node('div', 'fw-request',
        why && hinted(node('span', 'fw-purpose', why.label), why.about),
        node('span', 'fw-gist', shortened([method, path].filter(Boolean).join(' '))));
}

/** All there is to say about a request, for a detail. */
function requestRows(request) {
    if (!request) return [{ label: 'Request', value: text('—') }];
    const { method, path, changed } = readable(request);
    const why = purpose(request);
    return [
        { label: 'Request', value: node('div', 'fw-text', [method, path].filter(Boolean).join(' ')) },
        why && { label: 'Looks Like', value: text(`${why.label}. ${why.about}`) },
        changed && { label: 'As Received', value: node('div', 'fw-text fw-raw', request) },
    ].filter(Boolean);
}

export function eventDetail(event) {
    openModal('Firewall event', [
        { label: 'Outcome', value: node('span', '', outcomeBadge(event.outcome), ` ${OUTCOMES[event.outcome]?.hint ?? ''}`) },
        { label: 'Address', value: text(event.ip ?? 'many') },
        { label: 'Country', value: text(country(event.country)) },
        { label: 'Target', value: text(target(event.kind, event.name)) },
        ...requestRows(event.request),
        { label: 'Rule', value: text(event.rule) },
        { label: 'Times', value: text(number(event.count)) },
        { label: 'First', value: text(when(event.first)) },
        { label: 'Last', value: text(when(event.last)) },
    ]);
}

/** Rows that open something: with the mouse and with the keyboard. */
export function clickable(tbl, items, open) {
    const body = tbl.querySelector('tbody');
    (body?.querySelectorAll('tr') ?? []).forEach((tr, i) => {
        tr.classList.add('fw-clickable');
        tr.setAttribute('tabindex', '0');
        tr.addEventListener('click', () => open(items[i]));
        tr.addEventListener('keydown', (event) => {
            if (event.key === 'Enter') open(items[i]);
        });
    });
    return tbl;
}

/** A table that scrolls on its own when the page is narrower than it. */
export function wide(tbl) {
    return node('div', 'fw-wide', tbl);
}

export { LOCALE, badge, table };

/** Numbers in boxes: `[label, value, hint]`. */
export function cards(entries) {
    return node('div', 'card-grid', ...entries.filter(Boolean).map(([label, value, hint]) => (
        node('div', 'card-item',
            node('div', 'card-item-label', label),
            node('div', 'card-item-value', typeof value === 'number' ? number(value) : value),
            hint && node('div', 'fw-card-hint', hint)))));
}

/** A list of the most frequent, each with a bar as long as its share. */
export function topList(title, entries, name, { hint, open } = {}) {
    const list = node('div', 'card', node('h2', 'fw-top-title', title));
    if (hint) list.appendChild(node('p', 'fw-hint', hint));
    if (entries.length === 0) list.appendChild(node('p', 'fw-hint', 'Nothing.'));
    const most = Math.max(1, ...entries.map((entry) => entry.count));
    for (const entry of entries) {
        const share = node('div', 'fw-share');
        share.style.width = `${(entry.count / most) * 100}%`;
        const row = node('div', 'fw-top',
            node('div', 'count-row',
                node('span', 'count-label fw-gist', name(entry)),
                node('span', 'count-value', number(entry.count))),
            share);
        if (open) {
            row.classList.add('fw-clickable');
            row.addEventListener('click', () => open(entry));
        }
        list.appendChild(row);
    }
    return list;
}

/** Where one is among `found` rows, and how to move. Nothing for a single page. */
export function pager(page, found, go, size = PAGE) {
    const last = Math.max(0, Math.ceil(found / size) - 1);
    if (last === 0) return null;
    const step = (label, to, name) => {
        const el = hinted(button(label, 'fw-page', () => go(to)), name);
        el.disabled = to < 0 || to > last || to === page;
        return el;
    };
    return node('div', 'fw-pager',
        step('«', 0, 'First page'),
        step('‹ Newer', page - 1, 'Previous page'),
        node('span', 'fw-page-now', `Page ${page + 1} of ${last + 1}`),
        step('Older ›', page + 1, 'Next page'),
        step('»', last, 'Last page'));
}
