/**
 * How the tests read what a panel drew: by what is written, not by which element is
 * inside which.
 */

import { readFile } from 'node:fs/promises';

/** The names of the fields of a struct of `src/admin_views.rs`, as the API sends them. */
export async function fieldsOf(struct) {
    const source = await readFile(new URL('../../src/admin_views.rs', import.meta.url), 'utf8');
    const body = source.match(new RegExp(`pub struct ${struct} \\{\\n([\\s\\S]*?)\\n\\}`))[1];
    return [...body.matchAll(/^    pub ([a-z0-9_]+):/gm)].map(([, name]) => name);
}

/** All the text under `node`, in order. */
export function deepText(node) {
    if (!node) return '';
    return (node.textContent || node._html || '') + (node.children ?? []).map(deepText).join('');
}

/** The elements of class `name` anywhere under `node` (the stub has no selectors). */
export function byClass(node, name, out = []) {
    if (node.classList?.contains(name)) out.push(node);
    (node.children ?? []).forEach((child) => byClass(child, name, out));
    return out;
}

/** The elements `tag` anywhere under `node`. */
export function byTag(node, tag, out = []) {
    if (node.tagName === tag.toUpperCase()) out.push(node);
    (node.children ?? []).forEach((child) => byTag(child, tag, out));
    return out;
}

/** The names and values of the lists `<dl>` under `node`: name → value, without its explanation. */
export function pairs(node) {
    const said = (el) => (el.classList?.contains('modal-hint') ? '' : (el.textContent || '') + (el.children ?? []).map(said).join(''));
    const terms = byTag(node, 'dt');
    const values = byTag(node, 'dd').filter((el) => !el.classList.contains('modal-block'));
    const named = terms.filter((el) => !el.classList.contains('modal-heading'));
    return new Map(named.map((el, i) => [deepText(el), said(values[i]).trim()]));
}

/** The first table under `node`, a list of `{ header: cell }`. */
export function rowsOf(node) {
    const [head, body] = byTag(node, 'table')[0].children;
    const names = head.children[0].children.map(deepText);
    return body.children.map((tr) => Object.fromEntries(names.map((name, i) => [name, tr.children[i]])));
}

/** The Configuration page: `{ section: { label: value element } }`. */
export function settings(el) {
    const sections = {};
    let current;
    for (const child of el.children[0].children) {
        if (child.classList.contains('config-header')) current = sections[child.textContent] = {};
        else current[child.children[0].textContent] = child.children[1];
    }
    return sections;
}
