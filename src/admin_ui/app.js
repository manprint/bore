/**
 * Bootstrap: build sidebar from registry, init router, wire login.
 * Panel-agnostic; imports only registry, router, store, api.
 */

import registry from './registry.js';
import { setupRouter, refreshCurrent } from './router.js';
import { createPoller } from './poller.js';
import { getToken, setToken, clearToken } from './store.js';

// One poller for the whole app; it re-fetches + repaints the active panel.
const poller = createPoller(() => refreshCurrent());

function buildSidebar() {
    const menu = document.getElementById('menu');
    menu.innerHTML = '';
    const brand = document.createElement('div');
    brand.className = 'brand';
    brand.textContent = 'bore';
    menu.appendChild(brand);

    registry.forEach(panel => {
        const a = document.createElement('a');
        a.href = `#/${panel.route}`;
        a.textContent = panel.title;
        menu.appendChild(a);
    });
}

function setupLoginOverlay() {
    const overlay = document.getElementById('login-overlay');
    const form = document.getElementById('login-form');
    const input = document.getElementById('token-input');
    const said = document.getElementById('login-said');

    if (!getToken()) {
        overlay.classList.remove('hidden');
    }

    form.addEventListener('submit', (e) => {
        e.preventDefault();
        const token = input.value.trim();
        if (token) {
            setToken(token);
            input.value = '';
            said.textContent = '';
            overlay.classList.add('hidden');
            refreshCurrent();
        }
    });

    // `refused`: a token was sent, and it is not the right one (any more).
    document.addEventListener('bore:unauthorized', (event) => {
        clearToken();
        if (event.detail?.refused) said.textContent = 'This token is not the one of the server.';
        overlay.classList.remove('hidden');
        input.focus?.();
    });
}

function setupPolling() {
    const activePanel = registry.find(p => p.route === (window.location.hash.slice(1).split('/')[1] || 'overview'));
    // (Re)arm the poller for the active panel; refreshMs<=0 (or no panel) stops it.
    poller.start(activePanel && activePanel.refreshMs > 0 ? activePanel.refreshMs : 0);
}

window.addEventListener('hashchange', setupPolling);

buildSidebar();
setupLoginOverlay();
setupRouter(registry);
setupPolling();
