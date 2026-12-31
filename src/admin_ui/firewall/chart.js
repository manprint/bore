/**
 * Bars over time, each a pile of parts: with a legend, two axes and, for the bar
 * under the pointer, its numbers in words.
 */

import { LOCALE, OUTCOMES, hinted, many, node, number, replace } from './pieces.js';

const HOUR = 3600;
/** More bars than this are too thin to be told apart. */
const MOST = 84;

function total(hour) {
    return (hour.blocked ?? 0) + (hour.would_block ?? 0) + (hour.counted ?? 0) + (hour.closed ?? 0);
}

/**
 * One bar for each hour or, when they are many, for each few hours. `size`: how
 * many hours each of `hours` is, as 24 when they are days.
 */
export function bars(hours, since, now, most = MOST, size = 1) {
    const unit = size * HOUR;
    const first = Math.floor(since / unit);
    const count = Math.floor(now / unit) - first + 1;
    const step = Math.max(1, Math.ceil(count / most));
    const all = Array.from({ length: Math.ceil(count / step) }, (_, i) => ({
        at: (first + i * step) * unit,
        hours: step * size,
        total: 0,
        parts: {},
    }));
    for (const hour of hours) {
        const bar = all[Math.floor((hour.at / unit - first) / step)];
        if (!bar) continue;
        bar.total += total(hour);
        for (const [key, value] of Object.entries(hour)) {
            if (key !== 'at') bar.parts[key] = (bar.parts[key] ?? 0) + value;
        }
    }
    return all;
}

/** The top of the axis: a round number, whose half is a whole one. */
export function roundTop(highest) {
    for (let unit = 1; ; unit *= 10) {
        const found = [2, 4, 6, 8, 10].find((n) => n * unit >= highest);
        if (found) return found * unit;
    }
}

const clock = (date) => date.toLocaleTimeString(LOCALE, { hour: '2-digit', minute: '2-digit' });
const day = (date) => date.toLocaleDateString(LOCALE, { weekday: 'short', day: 'numeric', month: 'short' });
/** Days are those of UTC: elsewhere the same moment may be another date. */
const dayOfUtc = (secs) => new Date(secs * 1000).toLocaleDateString(LOCALE, { day: 'numeric', month: 'short', timeZone: 'UTC' });

/** `Wed 30 Dec, 15:00 – 16:00`, in the time of who reads. */
export function span(at, hours, now = Infinity) {
    const from = new Date(at * 1000);
    const to = new Date((at + hours * HOUR) * 1000);
    const end = at + hours * HOUR > now ? 'now' : clock(to);
    return `${day(from)}, ${clock(from)} – ${end}`;
}

/** `30 Dec`, or `30 Dec – 5 Jan` when a bar is many days. */
export function spanOfDays(at, hours, now = Infinity) {
    const last = Math.min(at + hours * HOUR - 1, now);
    const [from, to] = [dayOfUtc(at), dayOfUtc(last)];
    return from === to ? from : `${from} – ${to}`;
}

/** What is written under each bar: only some, or they would not fit. */
export function ticks(all) {
    if ((all[0]?.hours ?? 1) >= 24) {
        const every = Math.max(1, Math.ceil(all.length / 8));
        return all.map((bar, i) => (i % every === 0 ? dayOfUtc(bar.at) : ''));
    }
    if (all.length <= 6) return all.map((bar) => clock(new Date(bar.at * 1000)));
    let before = null;
    const long = all.length * (all[0]?.hours ?? 1) > 48;
    return all.map((bar) => {
        const date = new Date(bar.at * 1000);
        const isNewDay = before !== null && date.getDate() !== before;
        before = date.getDate();
        if (isNewDay) return day(date);
        // Not so close to the change of day that the two would meet.
        const hour = date.getHours();
        // With more bars in an hour, under the first of them.
        const isWhole = date.getMinutes() === 0;
        return !long && isWhole && hour % 3 === 0 && hour !== 0 ? clock(date) : '';
    });
}

/**
 * `series`: `[{ key, label, className, hint }]`, from the bottom of a bar. `unit`: what
 * is counted, one and many. `knownSince`: before that nobody was counting.
 * `open(from, to)`: a click on a bar. `size`: how many hours each of `hours` is, 24
 * when they are days, and `most` how many bars at most.
 *
 * `measure`: what is measured instead of counted, `{ write, top, sum }`: how a value
 * is written, the top of the axis over the highest, and what the legend says of all
 * the values of a series.
 */
export function chart({ title, hint, hours, since, series, unit, knownSince = 0, open, size = 1, most, measure }) {
    const now = Math.floor(Date.now() / 1000);
    const all = bars(hours, since, now, most, size);
    const heights = all.map((bar) => series.reduce((sum, { key }) => sum + (bar.parts[key] ?? 0), 0));
    const sum = heights.reduce((a, b) => a + b, 0);
    const write = measure?.write ?? number;
    const top = (measure?.top ?? roundTop)(Math.max(...heights, 1));
    const wide = (all[0]?.hours ?? size) / size;
    const every = size < 1
        ? `Each bar is ${Math.round((all[0]?.hours ?? size) * 60)} minutes`
        : `Each bar is ${wide === 1 ? 'one' : wide} ${size === 24 ? 'day' : 'hour'}${wide === 1 ? '' : 's'}`;
    const zone = size === 24 ? 'days of UTC' : 'in your time zone';
    const name = size === 24 ? spanOfDays : span;

    const legend = node('div', 'fw-legend', ...series.map(({ key, label, className, hint: why }) => {
        const values = all.map((bar) => bar.parts[key] ?? 0);
        const count = measure ? measure.sum(values) : number(values.reduce((a, b) => a + b, 0));
        return hinted(node('span', 'fw-legend-item',
            node('span', `fw-swatch ${className}`), `${label}: `, node('strong', '', count)), why);
    }));
    const isBefore = (bar) => bar.at + bar.hours * HOUR <= knownSince;
    const hasUnknown = all.some((bar, i) => isBefore(bar) && heights[i] === 0);
    if (hasUnknown) {
        legend.appendChild(hinted(
            node('span', 'fw-legend-item', node('span', 'fw-swatch fw-unknown'), 'not known'),
            'bore was not counting yet.'));
    }

    const frame = node('figure', 'card fw-chart',
        node('figcaption', '',
            node('h2', 'fw-top-title', title),
            node('p', 'fw-hint', `${hint} ${every}, ${zone}.`)),
        legend);
    if (sum === 0 && !hasUnknown) {
        frame.appendChild(node('p', 'empty-state', `No ${unit[1]} in this period.`));
        return frame;
    }

    const rest = open ? 'Point at a bar to read it, click it to see its events.' : 'Point at a bar to read it.';
    const readout = node('div', 'fw-readout', rest);
    const labels = ticks(all);
    // A label near the right edge is written towards the left, where the one before
    // it may be.
    const edge = all.length > 20 ? Math.floor(all.length * 0.92) : all.length;
    const last = labels.findLastIndex(Boolean);
    if (last >= edge) labels.fill('', Math.floor(last - all.length * 0.16), last);
    const columns = all.map((bar, i) => {
        const isUnknown = isBefore(bar) && heights[i] === 0;
        const said = series.filter(({ key }) => bar.parts[key])
            .map(({ key, label }) => `${write(bar.parts[key])} ${label}`);
        const what = isUnknown ? 'not known' : (said.join(', ') || `no ${unit[1]}`);
        const words = `${name(bar.at, bar.hours, now)}: ${what}`;
        const pile = node('div', 'fw-pile', ...series.filter(({ key }) => bar.parts[key]).map(({ key, className }) => {
            const part = node('div', `fw-part ${className}`);
            part.style.height = `${(bar.parts[key] / top) * 100}%`;
            return part;
        }));
        const column = node('div', `fw-column${isUnknown ? ' fw-unknown' : ''}`, pile,
            labels[i] ? node('span', i >= edge ? 'fw-tick fw-tick-end' : 'fw-tick', labels[i]) : null);
        hinted(column, words);
        column.setAttribute('aria-label', words);
        column.addEventListener('mouseenter', () => replace(readout, node('strong', '', words)));
        column.addEventListener('mouseleave', () => replace(readout, node('span', '', rest)));
        if (open && heights[i] > 0) {
            column.classList.add('fw-clickable');
            column.addEventListener('click', () => open(bar.at, bar.at + bar.hours * HOUR));
        }
        return column;
    });
    const axis = node('div', 'fw-axis', ...[top, top / 2, 0].map((n) => node('span', '', write(n))));
    frame.appendChild(node('div', 'fw-axis-name', unit[1]));
    frame.appendChild(node('div', 'fw-plot', axis, node('div', 'fw-columns', ...columns)));
    frame.appendChild(readout);
    frame.setAttribute('aria-label', measure ? title : `${title}: ${many(sum, ...unit)}`);
    return frame;
}

// ─── The two charts of the section ───────────────────────────────────────────

/** What the charts tell apart. */
export const MET = Object.values(OUTCOMES).map(({ key, label, hint }) => ({
    key, label, hint, className: `fw-c-${key}`,
}));

/** `days`: the bars are made of days, `most` of them. */
const ofDays = ({ days, most } = {}) => (days ? { size: 24, most } : {});

/** Who came, with those that the rules refuse on top. */
export function cameChart(view, isMonitor, title, unit, options) {
    const refused = isMonitor == null ? 'refused, or would be' : isMonitor ? 'would be refused' : 'refused';
    return chart({
        title,
        hint: 'Everything that arrived, whatever was decided about it.',
        hours: view.hours.map(({ at, came = 0, refused: no = 0 }) => ({ at, passed: Math.max(0, came - no), refused: no })),
        since: view.since,
        knownSince: view.counting_since,
        unit,
        ...ofDays(options),
        series: [
            { key: 'passed', label: 'fine for the rules', className: 'fw-c-passed' },
            { key: 'refused', label: refused, className: isMonitor === false ? 'fw-c-blocked' : 'fw-c-would_block' },
        ],
    });
}

export function metChart(view, open, options) {
    return chart({
        title: 'What the rules met',
        hint: 'A request that meets two rules counts twice here.',
        hours: view.hours,
        since: view.since,
        unit: ['attempt', 'attempts'],
        series: MET,
        open,
        ...ofDays(options),
    });
}
