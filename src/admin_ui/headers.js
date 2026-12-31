/**
 * HTTP headers that bore adds, as a table. In the configuration a name that starts
 * with `?` is added only when the message has none of its own: here it is told in
 * words. Names and values are shown as text.
 */

import { badge, node, table, text } from './firewall/pieces.js';

const ONLY_IF_MISSING = '?';

/** `{ name, value, isDefault }`; `isDefault`: added only when it is missing. */
export function readHeader([name, value]) {
    const isDefault = name.startsWith(ONLY_IF_MISSING);
    return { name: isDefault ? name.replace(/^\?+/, '') : name, value, isDefault };
}

/** The headers of `pairs`, `[name, value]` each, in the order of their names. */
export function readHeaders(pairs) {
    return (pairs ?? []).map(readHeader).sort((a, b) => a.name.localeCompare(b.name));
}

/** `whose`: who may send its own, as `the site`. */
export function headersTable(pairs, whose) {
    const all = readHeaders(pairs);
    if (all.length === 0) return node('p', 'fw-hint', 'None.');
    const rows = all.map(({ name, value, isDefault }) => ({
        'Name': node('code', 'hd-name', name),
        'Value': node('span', 'hd-value', value),
        'Added': isDefault ? text(`if ${whose} sends none`) : badge('always', 'primary'),
    }));
    const el = table(['Name', 'Value', 'Added'], rows);
    el.className = 'hd-table';
    return el;
}

/** The same in one line each, `Name: value`, for a cell. */
export function headerLines(pairs, className) {
    return readHeaders(pairs).map(({ name, value, isDefault }) => {
        const line = document.createElement('div');
        line.className = className;
        line.textContent = `${name}: ${value}`;
        if (isDefault) line.appendChild(node('span', 'hd-default', ' only if missing'));
        return line;
    });
}
