/**
 * Panel registry: imports each panel and exports an ordered array.
 * This is THE ONLY file that imports panel modules (I-6).
 *
 * Panel contract:
 * {
 *   id: string (unique identifier),
 *   title: string (displayed in sidebar, and at the top of the page),
 *   about: string (a line under the title: what the page is about),
 *   route: string (hash route, e.g., 'tunnels'),
 *   endpoint: string (API endpoint, or null if no data fetch),
 *   refreshMs: number (polling interval, 0 = no polling),
 *   keepsView: boolean (optional: a refresh does not clear the page first),
 *   render(el, data, ctx): void (async render function)
 * }
 */

import overview from './panels/overview.js';
import tunnels from './panels/tunnels.js';
import secret from './panels/secret.js';
import sshJump from './panels/ssh-jump.js';
import vhost from './panels/vhost.js';
import vpn from './panels/vpn.js';
import firewall from './panels/firewall.js';
import certs from './panels/certs.js';
import config from './panels/config.js';
import metrics from './panels/metrics.js';

export default [
    overview,
    tunnels,
    secret,
    sshJump,
    vhost,
    vpn,
    firewall,
    certs,
    config,
    metrics,
];
