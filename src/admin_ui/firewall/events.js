/**
 * The events, a page at a time: everything that a rule was met for.
 */

import {
    API, KINDS, OUTCOMES, PAGE, PERIODS, clickable, button, country, eventDetail, input, many, node,
    number, outcomeBadge, pager, replace, requestCell, select, table, target, text, when, wide,
} from './pieces.js';
import { span } from './chart.js';

const HOUR = 3600;

function eventsTable(rows, isAboutOne) {
    const cells = rows.map((event) => ({
        'Last': node('span', 'fw-when', when(event.last)),
        'Outcome': outcomeBadge(event.outcome),
        'Address': node('code', '', event.ip ?? 'many'),
        'Country': text(country(event.country)),
        'Target': text(target(event.kind, event.name)),
        'Request': requestCell(event.request),
        'Rule': node('div', 'fw-rule', event.rule),
        'Times': text(number(event.count)),
    }));
    const headers = ['Last', 'Outcome', 'Address', 'Country', 'Target', 'Request', 'Rule', 'Times']
        .filter((header) => !(isAboutOne && header === 'Target'));
    return wide(clickable(table(headers, cells), rows, eventDetail));
}

/**
 * The table with its filters. It is kept while the page is refreshed, so that
 * what is being written is not lost. `about`: `{ kind, name }` of the one component
 * whose events are shown, which also decides the period.
 */
export function createEvents(ask, about = null) {
    const filter = { hours: '24', outcome: '', kind: '', text: '' };
    let page = 0;
    /** A few hours only, from a click on a chart: `[from, to]`. */
    let only = null;
    let turn = 0;
    let waiting = null;
    let said = null;

    const content = node('div', '', node('p', 'fw-hint', 'Loading…'));
    const restart = () => {
        page = 0;
        return show();
    };
    const pick = (key) => (value) => {
        filter[key] = value;
        if (key === 'hours') limit(null);
        return restart();
    };
    const kinds = Object.entries(KINDS).map(([kind, { one }]) => [kind, one]);
    const outcomes = Object.entries(OUTCOMES).map(([outcome, { label }]) => [outcome, label]);
    const field = input('address, country, path, rule…', '', (value) => {
        filter.text = value;
        clearTimeout(waiting);
        waiting = setTimeout(restart, 300);
    });
    const fields = {
        hours: select(PERIODS, filter.hours, pick('hours'), 'Period'),
        outcome: select([['', 'Any outcome'], ...outcomes], '', pick('outcome'), 'Outcome'),
        kind: select([['', 'Everything'], ...kinds], '', pick('kind'), 'Component'),
        text: field,
    };
    const toolbar = node('div', 'fw-toolbar',
        ...Object.values(about ? { outcome: fields.outcome, text: field } : fields));
    /** What the fields say too. */
    const set = (values) => {
        for (const [key, value] of Object.entries(values)) {
            filter[key] = value;
            fields[key].value = value;
        }
    };
    const chosen = node('div', '');
    const root = node('div', '', toolbar, chosen, content);

    function query() {
        const asked = { ...filter, ...about };
        if (only) {
            delete asked.hours;
            [asked.since, asked.until] = only.map(String);
        }
        const filled = Object.entries(asked).filter(([, value]) => String(value).trim());
        const params = new URLSearchParams(filled);
        params.set('limit', PAGE);
        if (page > 0) params.set('offset', page * PAGE);
        return params;
    }

    function shown(view) {
        if (view.found === 0) {
            const any = filter.outcome || filter.text || filter.kind || only;
            return [node('p', 'empty-state', any ? 'Nothing that matches.' : 'Nothing refused.')];
        }
        const first = page * PAGE + 1;
        const go = (to) => {
            page = to;
            return show();
        };
        return [
            node('p', 'fw-hint',
                `${number(first)}–${number(first + view.rows.length - 1)} of ${many(view.found, 'row')}, `
                + `${many(view.attempts, 'attempt')} in all. The same attempt, repeated, is one row.`),
            eventsTable(view.rows, about !== null),
            pager(page, view.found, go),
        ];
    }

    async function show() {
        // An answer that arrives after another question is about nothing.
        const mine = ++turn;
        try {
            const view = await ask(`${API}/events?${query()}`);
            if (mine !== turn) return;
            if (view.rows.length === 0 && view.found > 0 && page > 0) {
                // The last page has emptied meanwhile.
                page = Math.ceil(view.found / PAGE) - 1;
                await show();
                return;
            }
            // What has not changed stays as it is: a selected text, an open hint.
            const now = JSON.stringify([page, view]);
            if (now === said) return;
            said = now;
            replace(content, ...shown(view));
        } catch (err) {
            if (mine !== turn) return;
            said = null;
            replace(content, node('p', 'error-message', err.reason ?? err.message));
        }
    }

    /** Only these hours; `null`: the whole period again. */
    function limit(from, to) {
        only = from == null ? null : [from, to];
        page = 0;
        replace(chosen, only && node('div', 'fw-chosen',
            `Only ${span(from, (to - from) / HOUR)} `,
            button('Show the whole period', 'fw-link', () => {
                limit(null);
                return show();
            })));
    }

    return {
        root,
        show,
        /** From elsewhere: these hours, whatever was filtered before. */
        openHours(from, to) {
            set({ outcome: '', kind: '', text: '' });
            limit(from, to);
        },
        /** From elsewhere: the rows with this text, whatever was filtered before. */
        openText(value) {
            set({ outcome: '', kind: '', text: value });
            limit(null);
        },
        /** The period of the page it is in. */
        period(hours) {
            if (hours === filter.hours) return;
            set({ hours });
            limit(null);
        },
    };
}
