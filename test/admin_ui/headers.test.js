/** T-HEADERS: the headers that bore adds, in words. */
import test from 'node:test';
import assert from 'node:assert/strict';
import './dom-stub.js';
import { byClass, deepText, rowsOf } from './read.js';
import { headersTable, readHeader, readHeaders } from '../../src/admin_ui/headers.js';

test('T-HEADERS: a leading ? is a rule, never a part of the name', () => {
    assert.deepEqual(readHeader(['?X-Frame-Options', 'DENY']), { name: 'X-Frame-Options', value: 'DENY', isDefault: true });
    assert.deepEqual(readHeader(['X-Env', '?']), { name: 'X-Env', value: '?', isDefault: false });
    assert.deepEqual(readHeaders(undefined), []);
});

test('T-HEADERS: the table is in order of name, and says when each is added', () => {
    const table = headersTable([['X-B', '2'], ['?X-A', '1']], 'the site');
    const rows = rowsOf(table).map((row) => Object.values(row).map(deepText));
    assert.deepEqual(rows, [['X-A', '1', 'if the site sends none'], ['X-B', '2', 'always']]);
    assert.equal(deepText(headersTable([], 'the site')), 'None.');
});

test('T-HEADERS: names and values are never read as HTML', () => {
    const table = headersTable([['X-A', '<script>alert(1)</script>']], 'the site');
    const [value] = byClass(table, 'hd-value');
    assert.equal(value._html, '');
    assert.equal(deepText(value), '<script>alert(1)</script>');
});
