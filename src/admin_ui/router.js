/**
 * Hash router: listen to #/<route> and dispatch to the appropriate panel.
 */

import { LOCALE } from './ui.js';

// Set by setupRouter; re-renders the currently active route. Used by the poll
// timer (BUG-0) so auto-refresh actually re-fetches + repaints the live panel.
let _refresh = null;

/** The top of a page: what it is, in a line, and when it was read. */
function headOf(panel) {
    const head = document.createElement('header');
    head.className = 'page-head';
    const title = document.createElement('h1');
    title.textContent = panel.title;
    const about = document.createElement('p');
    about.className = 'page-about';
    about.textContent = panel.about ?? '';
    const read = document.createElement('p');
    read.className = 'page-read';
    for (const part of [title, read, about]) head.appendChild(part);
    return { head, read };
}

export function setupRouter(registry) {
    // The page that is shown: its panel, and where the panel draws.
    let shown = null;
    // Which request is the last: an answer to another is of a page already left.
    let turn = 0;

    function getRoute() {
        const hash = window.location.hash.slice(1); // Remove #
        if (hash.startsWith('/')) {
            return hash.slice(1); // Remove leading /
        }
        return '';
    }

    function findPanel(route) {
        if (!route) return registry[0]; // Default to first
        return registry.find(p => p.route === route) || registry[0];
    }

    /** Put `body` in the page of `panel`, where the last one was. */
    function show(panel, body) {
        const view = document.getElementById('view');
        body.className = 'page-body';
        if (shown?.panel !== panel) {
            const { head, read } = headOf(panel);
            view.innerHTML = '';
            view.appendChild(head);
            shown = { panel, head, read, body: null };
        }
        if (shown.body !== body) {
            const { scrollTop } = view;
            view.innerHTML = '';
            view.appendChild(shown.head);
            view.appendChild(body);
            view.scrollTop = scrollTop;
            shown.body = body;
        }
    }

    async function renderPanel(route) {
        const mine = ++turn;
        const panel = findPanel(route);
        // Another page: its name at once, without waiting for the answer.
        if (shown?.panel !== panel) show(panel, document.createElement('div'));

        document.title = `${panel.title} - bore`;

        // Update sidebar active state
        document.querySelectorAll('#menu a').forEach(a => {
            a.classList.remove('active');
            if (a.getAttribute('href') === `#/${panel.route}`) {
                a.classList.add('active');
            }
        });

        // A panel that keeps its view updates it in place. Of the others, the new
        // page takes the place of the old one when it is ready: no blank, no jump.
        const body = panel.keepsView ? shown.body : document.createElement('div');
        try {
            const ctx = { route, panel };
            let data = null;
            if (panel.endpoint) {
                const { apiGet } = await import('./api.js');
                data = await apiGet(panel.endpoint);
            }
            if (mine !== turn) return;
            await panel.render(body, data, ctx);
            if (mine !== turn) return;
            show(panel, body);
            const now = new Date().toLocaleTimeString(LOCALE);
            shown.read.textContent = panel.refreshMs > 0
                ? `Read at ${now}, again every ${panel.refreshMs / 1000} seconds`
                : `Read at ${now}`;
        } catch (err) {
            if (mine !== turn) return;
            const why = document.createElement('p');
            why.className = 'error-message';
            why.textContent = `Error loading panel: ${err.message}`;
            const instead = document.createElement('div');
            instead.appendChild(why);
            show(panel, instead);
        }
    }

    // Expose a refresh hook for the poll timer (re-fetch + repaint current route).
    _refresh = () => renderPanel(getRoute());

    // Handle hash change
    window.addEventListener('hashchange', () => {
        renderPanel(getRoute());
    });

    // Initial render
    renderPanel(getRoute());
}

/**
 * Re-fetch and re-render the currently active route. No-op until setupRouter has
 * run. This is what the polling timer calls every `refreshMs`.
 */
export function refreshCurrent() {
    if (_refresh) return _refresh();
}
