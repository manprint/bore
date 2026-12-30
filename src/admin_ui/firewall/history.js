/**
 * A year of days: how many came, how many were refused, from where. Events and
 * addresses are kept for a week; this is what stays of them.
 */

import {
    API, KINDS, cards, country, hinted, input, many, node, number, percent, replace, select, table,
    target, text, topList, when, wide, LOCALE,
} from './pieces.js';
import { cameChart, metChart } from './chart.js';

const PERIODS = [['30', 'Last 30 days'], ['92', 'Last 3 months'], ['366', 'Last 12 months']];

/** The days put together by month, the latest first. */
export function months(days) {
    const all = new Map();
    for (const day of days) {
        const month = new Date(day.at * 1000).toISOString().slice(0, 7);
        const sum = all.get(month) ?? { month, at: day.at, came: 0, refused: 0, blocked: 0, would_block: 0, counted: 0, closed: 0 };
        for (const key of ['came', 'refused', 'blocked', 'would_block', 'counted', 'closed']) sum[key] += day[key] ?? 0;
        all.set(month, sum);
    }
    return [...all.values()].reverse();
}

function monthsTable(days) {
    const rows = months(days).map((month) => ({
        'Month': text(new Date(month.at * 1000).toLocaleDateString(LOCALE, { month: 'long', year: 'numeric', timeZone: 'UTC' })),
        'Arrived': text(number(month.came)),
        'Refused, or Would Be': text(month.refused ? `${number(month.refused)} (${percent(month.refused, month.came)})` : '0'),
        'Blocked': text(number(month.blocked)),
        'Would Be Blocked': text(number(month.would_block)),
        'Counted': text(number(month.counted)),
        'Closed': text(number(month.closed)),
    }));
    return wide(table(['Month', 'Arrived', 'Refused, or Would Be', 'Blocked', 'Would Be Blocked', 'Counted', 'Closed'], rows));
}

function shown(view, days, isAboutOne) {
    if (view.days.length === 0) {
        return [node('p', 'empty-state', 'Nothing in these days.')];
    }
    const chart = { days: true, most: days > 92 ? 60 : 92 };
    const { totals } = view;
    return [
        node('p', 'fw-hint',
            view.counting_since > view.since ? `Who comes is counted since ${when(view.counting_since)}. ` : null,
            'Kept for a year, without addresses and requests.'),
        cards([
            ['Arrived', view.came, many(view.days.length, 'day', 'days') + ' with something'],
            ['Refused, or would be', view.refused, percent(view.refused, view.came)],
            ['Blocked', totals.blocked],
            ['Would be blocked', totals.would_block],
            ['Counted', totals.counted],
        ]),
        cameChart({ ...view, hours: view.days }, null, 'Who arrived', ['arrival', 'arrivals'], chart),
        metChart({ ...view, hours: view.days }, null, chart),
        node('h2', '', 'Month by month'),
        monthsTable(view.days),
        node('div', 'fw-tops',
            topList('Countries', view.countries.slice(0, 15).map(({ country: code, came }) => ({ what: code, count: came })),
                (entry) => country(entry.what), { hint: 'Everything that arrived.' }),
            topList('Countries of who was refused, or would be', view.countries.filter(({ refused }) => refused > 0)
                .map(({ country: code, refused }) => ({ what: code, count: refused }))
                .sort((a, b) => b.count - a.count).slice(0, 15),
            (entry) => country(entry.what)),
            topList('Rules met', view.rules, (entry) => entry.what),
            isAboutOne ? null : topList('Where they went', view.targets.slice(0, 15).map(({ what, came }) => ({ what, count: came }))
                .sort((a, b) => b.count - a.count),
            (entry) => hinted(text(target(entry.what.kind, entry.what.name)), 'Everything that arrived.'))),
    ];
}

/** `about`: `{ kind, name }` when it is the history of one component. */
export function createHistory(ask, about = null) {
    const filter = { days: '30', kind: '', name: '', ...about };
    let turn = 0;
    let waiting = null;
    let said = null;
    const content = node('div', '', node('p', 'fw-hint', 'Loading…'));
    const pick = (key) => (value) => {
        filter[key] = value;
        return show();
    };
    const kinds = Object.entries(KINDS).map(([kind, { one }]) => [kind, one]);
    const root = node('div', '',
        node('div', 'fw-toolbar',
            select(PERIODS, filter.days, pick('days'), 'Period'),
            about ? null : select([['', 'Everything'], ...kinds], '', pick('kind'), 'Component'),
            about ? null : input('name (shop, 3500, …)', '', (value) => {
                filter.name = value.trim();
                clearTimeout(waiting);
                waiting = setTimeout(show, 300);
            })),
        content);

    async function show() {
        // An answer that arrives after another question is about nothing.
        const mine = ++turn;
        const filled = Object.entries(filter).filter(([, value]) => value);
        try {
            const view = await ask(`${API}/history?${new URLSearchParams(filled)}`);
            const now = JSON.stringify(view);
            if (mine !== turn || now === said) return;
            said = now;
            replace(content, ...shown(view, Number(filter.days), about !== null));
        } catch (err) {
            if (mine !== turn) return;
            said = null;
            replace(content, node('p', 'error-message', err.reason ?? err.message));
        }
    }

    return { root, show };
}
