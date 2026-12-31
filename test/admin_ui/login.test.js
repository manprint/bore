/** T-LOGIN: the login of the page, with the real app.js, router and api. */
import test from 'node:test';
import assert from 'node:assert/strict';
import { document } from './dom-stub.js';
import { deepText } from './read.js';

const els = Object.fromEntries(['menu', 'view', 'login-overlay', 'login-form', 'token-input', 'login-said']
    .map((id) => [id, document.createElement('div')]));
els['login-overlay'].classList.add('hidden');
document.getElementById = (id) => els[id] ?? null;
document.dispatchEvent = (event) => document.dispatch(event.type, event);
globalThis.CustomEvent = class { constructor(type, init) { this.type = type; this.detail = init?.detail; } };
globalThis.window = { location: { hash: '#/tunnels' }, addEventListener() {} };
const store = new Map();
globalThis.sessionStorage = {
    getItem: (key) => store.get(key) ?? null, setItem: (key, value) => store.set(key, value), removeItem: (key) => store.delete(key),
};
const RIGHT = 'the-right-token';
const asked = [];
globalThis.fetch = async (url, { headers }) => {
    asked.push(headers.Authorization);
    const isRight = headers.Authorization === `Bearer ${RIGHT}`;
    return { status: isRight ? 200 : 401, ok: isRight, json: async () => [] };
};

const settle = () => new Promise((resolve) => setTimeout(resolve, 5));
const isAsking = () => !els['login-overlay'].classList.contains('hidden');
async function enter(token) {
    els['token-input'].value = token;
    els['login-form'].dispatch('submit');
    await settle();
}

test('T-LOGIN: asked for at once, told when it is wrong, and then the page is there', async () => {
    const realInterval = globalThis.setInterval;
    globalThis.setInterval = () => 0;
    try {
        await import('../../src/admin_ui/app.js');
        await settle();
        assert.ok(isAsking());
        assert.deepEqual(asked, [], 'without a token there is nothing to ask');
        assert.equal(els['login-said'].textContent, '', 'nobody has tried yet');

        await enter('wrong');
        assert.ok(isAsking(), 'asked again');
        assert.match(els['login-said'].textContent, /not the one/);
        assert.equal(store.size, 0, 'a wrong token is not kept');

        await enter(RIGHT);
        assert.ok(!isAsking());
        assert.equal(els['login-said'].textContent, '');
        // The address had not changed: the page has to be read again all the same.
        assert.deepEqual(asked, ['Bearer wrong', `Bearer ${RIGHT}`]);
        assert.match(deepText(els.view), /No public tunnels active/);
        assert.equal(document.title, 'Public - bore');
    } finally {
        globalThis.setInterval = realInterval;
    }
});
