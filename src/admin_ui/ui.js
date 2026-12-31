/**
 * UI helpers: HTML escaping, formatting, component builders.
 * CRITICAL: a value from outside is set with `textContent`, as it is, or goes
 * into `innerHTML` through `escapeHtml`. Never both: it would show `&#39;`.
 */

/**
 * Escape HTML special characters: &<>"'
 */
export function escapeHtml(text) {
    if (text == null) return '';
    return String(text)
        .replace(/&/g, '&amp;')
        .replace(/</g, '&lt;')
        .replace(/>/g, '&gt;')
        .replace(/"/g, '&quot;')
        .replace(/'/g, '&#39;');
}

/** The page is in English, wherever the browser is; the time is the one there. */
export const LOCALE = 'en-GB';

/**
 * Format bytes as human-readable: `85 B`, `2.86 MB`.
 */
export function fmtBytes(bytes) {
    if (bytes == null || bytes < 0) return 'N/A';
    const units = ['B', 'KB', 'MB', 'GB', 'TB'];
    let size = bytes;
    let unitIdx = 0;
    while (size >= 1024 && unitIdx < units.length - 1) {
        size /= 1024;
        unitIdx++;
    }
    return `${unitIdx === 0 ? size : size.toFixed(2)} ${units[unitIdx]}`;
}

/**
 * Format seconds as human-readable duration. Seconds are left out of days.
 */
export function fmtDuration(secs) {
    if (secs == null || secs < 0) return 'N/A';
    const d = Math.floor(secs / 86400);
    const h = Math.floor((secs % 86400) / 3600);
    const m = Math.floor((secs % 3600) / 60);
    const s = Math.floor(secs % 60);
    const parts = [];
    if (d > 0) parts.push(`${d}d`);
    if (h > 0) parts.push(`${h}h`);
    if (m > 0) parts.push(`${m}m`);
    if ((s > 0 && d === 0) || parts.length === 0) parts.push(`${s}s`);
    return parts.join(' ');
}

/**
 * Parse RFC3339 date and format as readable string: `30 Mar 2027, 22:49`.
 */
export function fmtDate(rfc3339) {
    if (!rfc3339) return 'N/A';
    try {
        const d = new Date(rfc3339);
        return d.toLocaleString(LOCALE, {
            day: 'numeric', month: 'short', year: 'numeric', hour: '2-digit', minute: '2-digit',
        });
    } catch {
        return escapeHtml(rfc3339);
    }
}

/**
 * Render a badge element.
 */
export function badge(text, kind = 'default') {
    const span = document.createElement('span');
    span.className = `badge badge-${kind}`;
    span.textContent = text;
    return span;
}

/**
 * Build the flag-badge specs for ANY live-tunnel entry (public, secret, vhost).
 * Pure (no DOM) so it is unit-testable; callers map specs through `badgeCell`.
 *
 * This is the SINGLE source of flag badges across the Tunnels/Secret/Vhost
 * sections (consistency by construction): each section passes its entry and gets
 * the same labels/kinds for the same flags. A flag absent from an entry simply
 * yields no badge. Both `https` (public) and `tls` (vhost) map to a TLS-class
 * badge so the concept reads identically across sections.
 *
 * Returns: [{ label: string, kind: string }, ...] using only CSS-defined kinds.
 */
export function flagBadges(e) {
    const b = [];
    if (e.transport === 'ssh') b.push({ label: 'SSH', kind: 'primary' });
    if (e.https) b.push({ label: 'HTTPS', kind: 'primary' });
    if (e.force_https) b.push({ label: 'Force-HTTPS', kind: 'primary' });
    if (e.tls) b.push({ label: 'TLS', kind: 'primary' });
    if (e.basic_auth) b.push({ label: 'Basic Auth', kind: 'warning' });
    if (e.udp) b.push({ label: 'UDP', kind: 'success' });
    if (e.carriers > 1) b.push({ label: `x${e.carriers} carriers`, kind: 'default' });
    if (e.auto_reconnect) b.push({ label: 'Auto-reconnect', kind: 'success' });
    if (e.webserver_log) b.push({ label: 'Weblog', kind: 'default' });
    if (e.upnp === true) b.push({ label: 'UPnP', kind: 'default' });
    if (e.try_port_prediction === true) b.push({ label: 'Port-Pred', kind: 'default' });
    if (e.nat_udp_preferred_port > 0) b.push({ label: `NAT:${e.nat_udp_preferred_port}`, kind: 'default' });
    if (e.max_conns && e.max_conns !== DEFAULT_MAX_CONNS) b.push({ label: `max-conns:${e.max_conns}`, kind: 'default' });
    if (e.stun_server) b.push({ label: `stun:${e.stun_server}`, kind: 'default' });
    b.push(...shieldBadges(e));
    return b;
}

/** What a client allows when it is not told `--max-conns`: nothing worth a badge. */
const DEFAULT_MAX_CONNS = 1024;

/** What a badge means, for the pointer that stops on it. */
const BADGE_HINTS = [
    [/^SSH$/, 'Opened with a plain ssh command, through the SSH gateway.'],
    [/^HTTPS$/, 'The server ends TLS here: visitors use https://.'],
    [/^Force-HTTPS$/, 'A visitor on http:// is sent to https://.'],
    [/^TLS$/, 'Visitors may use https://: the server has a certificate for it.'],
    [/^Basic Auth$/, 'Visitors are asked for a user name and a password.'],
    [/^UDP$/, 'It asked for the direct UDP path (--udp). Path says whether it is on it.'],
    [/^x\d+ carriers$/, 'Parallel TCP connections between this client and the server (--carriers).'],
    [/^Auto-reconnect$/, 'It comes back by itself when the connection drops.'],
    [/^Weblog$/, 'Every HTTP request is written in the access log (--webserver-log).'],
    [/^UPnP$/, 'It asks its router to open a port for the direct path.'],
    [/^Port-Pred$/, 'It also tries the ports a difficult router is likely to use.'],
    [/^NAT:/, 'The UDP port it uses for the direct path (--nat-udp-preferred-port).'],
    [/^max-conns:/, 'The most connections open together that this tunnel accepts.'],
    [/^stun:/, 'The server it asks for its own public address.'],
    [/Firewall$/, 'A file of rules of the firewall protects it.'],
    [/ monitor$/, 'It has a file of firewall rules, which only watches and refuses nobody.'],
];

const SHIELDS = {
    active: { label: '🛡 Firewall', kind: 'success' },
    monitoring: { label: '🛡 monitor', kind: 'warning' },
    outdated: { label: '🛡 old rules', kind: 'warning' },
    closed: { label: '🛡 closed', kind: 'danger' },
    ignored: { label: '🛡 not applied', kind: 'danger' },
};

/**
 * The badge of an entry that a firewall file protects; none for the others. The
 * file itself is in the detail modal (`firewall`).
 */
export function shieldBadges(e) {
    return e.firewall ? [SHIELDS[e.firewall_state] ?? SHIELDS.active] : [];
}

/** `SSH-2.0-` — the protocol prefix of an SSH identification string (RFC 4253 §4.2). */
const SSH_ID_PREFIX = /^SSH-(\d+\.\d+)-/;

/** What each server-computed `client_version_status` means, and how loud it is. */
const CLIENT_VERSION_STATUS = {
    'same': { tag: null, hint: 'Same build as this server.' },
    'different-build': {
        tag: { label: 'other build', kind: 'default' },
        hint: 'Same version as this server, built from a different branch or commit.',
    },
    'older': { tag: { label: 'older', kind: 'warning' }, hint: 'Older than this server.' },
    'newer': { tag: { label: 'newer', kind: 'primary' }, hint: 'Newer than this server.' },
    'unknown': { tag: null, hint: 'Not a version this server can compare; shown as reported.' },
};

/**
 * Describe an entry's client version for display. Pure (no DOM), so the rule is
 * unit-testable and is the SINGLE one behind the "Client Version" column of
 * every section, the VPN cards and the detail modal.
 *
 * The verdict (`older` / `newer` / …) is NOT computed here: the server sends it
 * as `client_version_status`, so the SPA and any other API consumer agree.
 *
 * Returns { state, main, build, tag, title }:
 *   state  'reported' | 'ssh' | 'unreported'  (drives the CSS modifier)
 *   main   the prominent part: `1.4.2`, `OpenSSH_9.6p1`, or an em dash
 *   build  the muted part: `dev · 17b9091a`, `SSH-2.0 · Ubuntu-3`, `not reported`
 *   tag    { label, kind } | null — only when the build differs from the server's
 *   title  the full string as reported plus a one-line explanation (tooltip)
 */
export function clientVersionInfo(entry) {
    const raw = typeof entry?.client_version === 'string' ? entry.client_version.trim() : '';
    if (!raw) {
        return {
            state: 'unreported',
            main: '—',
            build: 'not reported',
            tag: null,
            title: 'This client did not report a version (a bore release older than this column).',
        };
    }

    const ssh = raw.match(SSH_ID_PREFIX);
    if (entry.client_version_status === 'ssh' || ssh) {
        // "SSH-2.0-OpenSSH_9.6p1 Ubuntu-3ubuntu13.5" → software + optional comment.
        const rest = ssh ? raw.slice(ssh[0].length) : raw;
        const space = rest.indexOf(' ');
        const software = space === -1 ? rest : rest.slice(0, space);
        const comment = space === -1 ? '' : rest.slice(space + 1).trim();
        const proto = ssh ? `SSH-${ssh[1]}` : 'SSH';
        return {
            state: 'ssh',
            main: software || raw,
            build: comment ? `${proto} · ${comment}` : proto,
            tag: null,
            title: `${raw}\nSSH client identification string (not a bore version).`,
        };
    }

    // "1.4.2 - dev - 17b9091a" → version + build (branch · commit).
    const parts = raw.split(' - ').map(p => p.trim()).filter(Boolean);
    const status = CLIENT_VERSION_STATUS[entry.client_version_status] ?? CLIENT_VERSION_STATUS.unknown;
    return {
        state: 'reported',
        main: parts[0] ?? raw,
        build: parts.slice(1).join(' · '),
        tag: status.tag,
        title: `${raw}\n${status.hint}`,
    };
}

/**
 * Render an entry's client version: the version prominent, the build muted
 * beneath it (`inline: true` puts both on one line, for cards and the modal),
 * and a tag only when the client is not on the server's build. Everything is
 * set through `textContent`: the string is client-declared.
 */
export function versionCell(entry, { inline = false } = {}) {
    const info = clientVersionInfo(entry);
    const cell = document.createElement('span');
    cell.className = `client-version cv-${info.state}${inline ? ' cv-inline' : ''}`;
    cell.setAttribute('title', info.title);

    // Flat children in reading order (version, build, tag); the stacked layout
    // of a table cell is CSS grid placement, not DOM nesting.
    const main = document.createElement('span');
    main.className = 'cv-main';
    main.textContent = info.main;
    cell.appendChild(main);

    if (info.build) {
        cell.appendChild(document.createTextNode(' '));
        const build = document.createElement('span');
        build.className = 'cv-build';
        build.textContent = info.build;
        cell.appendChild(build);
    }

    if (info.tag) {
        cell.appendChild(document.createTextNode(' '));
        const tag = document.createElement('span');
        tag.className = `badge badge-${info.tag.kind} cv-tag`;
        tag.textContent = info.tag.label;
        cell.appendChild(tag);
    }
    return cell;
}

/**
 * The path a tunnel is on, by one rule for every section. A `--udp` tunnel that is
 * on the relay is the state to look at; one that never asked for UDP is simply on
 * the relay. `relay` is the server in between, over TCP; `direct` is UDP.
 */
export function pathBadge(entry) {
    const path = entry.current_path || 'unknown';
    const fallbacks = entry.direct_fallbacks ?? 0;
    const isMissed = path === 'relay' && !!entry.udp;
    const label = isMissed && fallbacks > 0
        ? `relay (${fallbacks} fallback${fallbacks === 1 ? '' : 's'})`
        : path;
    const el = badge(label, path === 'direct' ? 'success' : isMissed ? 'warning' : 'default');
    const why = entry.path_reason ? ` Why: ${entry.path_reason}.` : '';
    el.setAttribute('title', ({
        direct: 'The last connection went over UDP.',
        relay: isMissed
            ? 'It asked for UDP, but the last connection went over TCP. It worked all the same.'
            : 'Over TCP, through the server. It did not ask for UDP.',
    }[path] ?? 'It asked for UDP and has not served a connection yet.') + why);
    return el;
}

/**
 * Render an array of badge specs ({label, kind}) into a single span of
 * space-separated badges (used for the "Flags" column in every section).
 */
export function badgeCell(specs) {
    const cell = document.createElement('span');
    specs.forEach((spec, i) => {
        if (i > 0) cell.appendChild(document.createTextNode(' '));
        const el = badge(spec.label, spec.kind);
        const hint = BADGE_HINTS.find(([label]) => label.test(spec.label))?.[1];
        if (hint) el.setAttribute('title', hint);
        cell.appendChild(el);
    });
    return cell;
}

/** Columns of a quantity with its unit, or of a name: `2.86 MB` stays on one line. */
const ONE_LINE = new Set(['TX', 'RX', 'To It', 'From It', 'Uptime', 'Peer', 'Hostname', 'Last', 'Refused']);

/**
 * Render a table from headers and rows.
 * rows: array of objects with keys matching headers.
 */
export function table(headers, rows) {
    const tbl = document.createElement('table');
    const thead = document.createElement('thead');
    const tr = document.createElement('tr');
    headers.forEach(h => {
        const th = document.createElement('th');
        th.textContent = h;
        tr.appendChild(th);
    });
    thead.appendChild(tr);
    tbl.appendChild(thead);

    const tbody = document.createElement('tbody');
    rows.forEach(row => {
        const tr = document.createElement('tr');
        headers.forEach(h => {
            const td = document.createElement('td');
            if (ONE_LINE.has(h)) td.className = 'one-line';
            const val = row[h];
            if (val instanceof HTMLElement) {
                td.appendChild(val);
            } else {
                td.textContent = String(val ?? '');
            }
            tr.appendChild(td);
        });
        tbody.appendChild(tr);
    });
    tbl.appendChild(tbody);
    return tbl;
}

/**
 * Render a notes cell with click-to-expand behavior.
 * Truncates to maxLen characters, shows "..." and expands on click.
 */
export function notesCell(text, maxLen = 50) {
    const cell = document.createElement('span');

    // BUG-2: only notes long enough to be truncated get the clickable
    // (underlined, pointer) affordance + expand handler. Short/empty notes are
    // plain text — previously they carried the clickable class with no handler,
    // so they looked like a link but did nothing.
    if (!text || text.length <= maxLen) {
        cell.className = 'notes-plain';
        cell.textContent = text || ''; // textContent is auto-escaped by the DOM
        return cell;
    }

    cell.className = 'notes-cell';
    cell.setAttribute('title', text);
    const truncated = escapeHtml(text.substring(0, maxLen)) + '...';
    cell.innerHTML = truncated;

    cell.addEventListener('click', () => {
        if (cell.classList.contains('expanded')) {
            cell.classList.remove('expanded');
            cell.innerHTML = truncated;
        } else {
            cell.classList.add('expanded');
            cell.innerHTML = escapeHtml(text);
        }
    });

    return cell;
}
