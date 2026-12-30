/** A visitor that may not exist: what the rules in force would do with it. */

import { API, KINDS, badge, button, country, input, lines, node, replace, select, text } from './pieces.js';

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

/** `about`: `{ kind, name }` when only one component is asked about. */
export function tester(ask, about = null) {
    const question = { kind: 'vhost', name: '', ip: '', path: '', ...about };
    const answer = node('div', 'fw-answer');
    const kinds = Object.entries(KINDS).map(([kind, { one }]) => [kind, one]);
    const form = document.createElement('form');
    form.className = 'fw-toolbar';
    const send = button('Try', 'fw-button', () => {});
    send.type = 'submit';
    const fields = [
        !about && select(kinds, question.kind, (value) => { question.kind = value; }, 'Component'),
        !about && input('name (shop, 3500, …)', '', (value) => { question.name = value; }),
        input('address (203.0.113.7)', '', (value) => { question.ip = value; }),
        input('path (/admin)', '', (value) => { question.path = value; }),
        send,
    ];
    fields.filter(Boolean).forEach((el) => form.appendChild(el));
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
