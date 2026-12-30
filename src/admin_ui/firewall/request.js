/**
 * A request as a person can read it, and what whoever sent it was probably after.
 * No DOM: these are texts, to be shown as text.
 */

const SHAPELESS = /[\u0000-\u001f\u007f-\u009f\u00ad\u061c\u200b-\u200f\u2028-\u202e\u2060-\u206f\ufeff]/g;

/** Characters that have no shape, or turn a text around: a sign in their place. */
function visible(text) {
    return text
        .replace(/\r\n|[\n\r\u2028\u2029]/g, ' ⏎ ')
        .replace(/\t/g, ' ')
        .replace(SHAPELESS, '·');
}

function decodeOnce(text) {
    // Runs of %XX are UTF-8, or not: what is not becomes U+FFFD, as in browsers.
    return text.replace(/(?:%[0-9a-f]{2})+/gi, (run) => {
        const bytes = Uint8Array.from(run.match(/[0-9a-f]{2}/gi), (hex) => parseInt(hex, 16));
        return new TextDecoder('utf-8', { ignoreBOM: true }).decode(bytes);
    });
}

/**
 * `GET /a%20b` → `{ method: 'GET', path: '/a b', changed: true }`. What is not a
 * request, as `ssh`, has no method. `changed`: it is not as it was received.
 */
export function readable(request) {
    const [, method, received] = /^([A-Z][A-Z-]*) (\S.*)$/s.exec(request ?? '')
        ?? [null, '', request ?? ''];
    // The server cuts long ones, sometimes in the middle of a %XX.
    let path = received.replace(/(?:%[0-9a-f]?)?…$/i, '…');
    // Some are encoded twice, to get past who decodes only once.
    for (let turn = 0; turn < 3 && /%[0-9a-f]{2}/i.test(path); turn += 1) {
        path = decodeOnce(path);
    }
    path = visible(path).replace(/\ufffd+…$/, '…');
    return { method, path, changed: path !== received };
}

/** The most specific come first. Each is tried on the readable path. */
const PURPOSES = [
    [/HttpContext|Response\.Write|runat\s*=|<%|\(X\(\w+\)\)\//i,
        'ASP.NET code injection', 'It tries to run its own code on a Windows server with ASP.NET.'],
    [/\$\{\s*(jndi|lower|upper|env|::-)/i,
        'Log4Shell', 'It tries to have a Java server load code from elsewhere (CVE-2021-44228).'],
    [/allow_url_include|auto_prepend_file|php:\/\/|phpunit|eval-stdin|think\\?(app|php)|invokefunction/i,
        'PHP code injection', 'It tries to run its own code through a known hole of PHP software.'],
    [/\/bin\/(ba)?sh|;\s*(wget|curl|cat|id|sh)\b|java\.lang\.|\x60|\$\(|\|\s*(sh|bash)\b/i,
        'command injection', 'It tries to run commands on the machine, as on badly made routers.'],
    [/\.\.[/\\]|\/etc\/(passwd|shadow|hosts)|\/proc\/self|win\.ini/i,
        'files of the system', 'It tries to read files outside the site, as /etc/passwd.'],
    [/<script|javascript:|onerror\s*=|alert\(/i,
        'script injection', 'It tries to have a script run in the browser of someone else.'],
    [/union[\s+/*]+(all[\s+/*]+)?select|'\s*or\s*'?1|sleep\(\d|information_schema/i,
        'SQL injection', 'It tries to reach the database through the site.'],
    [/\/@(vite|id|fs|react-refresh)\b|__vite/i,
        'Vite development server', 'It looks for a development server left open, which gives away the source code.'],
    [/\/\.(env|git|svn|hg|aws|ssh|docker|kube|npmrc|htpasswd|htaccess|vscode|DS_Store|bash_history)|id_(rsa|ed25519)|\benv\.(js|json|bak)|secrets?\.(json|ya?ml)|credentials|config\.(ya?ml|php|inc)|application\.(ya?ml|properties)|\/server-status/i,
        'passwords and keys', 'It looks for files with secrets, left by mistake among those of the site.'],
    [/\.(sql|bak|old|swp|dump)(\.\w+)?$|\/(backup|dump|site|www|db|database)s?\.\w+(\.\w+)?$/i,
        'backups', 'It looks for copies of the site or of its database.'],
    [/\/wp-|wordpress|xmlrpc\.php|wlwmanifest/i,
        'WordPress', 'It looks for a WordPress site, to try its known holes.'],
    [/phpmyadmin|\/pma\b|adminer|mysqladmin/i,
        'database administration', 'It looks for phpMyAdmin and the like.'],
    [/\/(owa|ecp|autodiscover|mapi|EWS)\b|\/remote\/(login|logincheck|fgt)|\/(dana-na|global-protect|sslvpn|vpnsvc|CSCOE|\+CSCOE\+)|\/_layouts\//i,
        'mail server or VPN', 'It looks for Exchange, SharePoint or a company VPN with known holes.'],
    [/\/(actuator|jolokia|solr|struts|manager\/html|jenkins|hudson|invoker|geoserver|nacos|druid|WEB-INF)\b/i,
        'Java server', 'It looks for the administration of Java software: Spring, Tomcat, Jenkins, Solr.'],
    [/\/(HNAP1|boaform|boafrm|GponForm|setup\.cgi|goform|ubus|upnp|apply\.cgi|SDK\/web|onvif|cgi|cgi-bin|luci|userRpm|webfig|ISAPI|picsdesc|tmUnblock|menu\.html|device\.rsp)\b/i,
        'routers and cameras', 'It looks for the page of a router, a camera or a recorder.'],
    [/\/(v2\/_catalog|containers\/|_all_dbs|_cat\/|_cluster|api\/v1\/(pods|nodes)|v1\.\d+\/)/i,
        'Docker, Kubernetes or a database', 'It looks for a service of the infrastructure, open to everyone.'],
    [/\/(v1\/(models|chat|completions)|api\/(tags|generate)|mcp|ollama|gradio|comfyui)\b/i,
        'AI server', 'It looks for a language model to use for free.'],
    [/(swagger|openapi|api-docs|graphql|graphiql)/i,
        'description of an API', 'It looks for what the site can do, to try it afterwards.'],
    [/\/(xwiki|confluence|jira|gitlab|zabbix|nagios|grafana|kibana|drupal|joomla|magento|moodle|glpi|roundcube|webmail)\b/i,
        'known software', 'It looks for software with known holes that is probably not here.'],
    [/\.(php\d?|phtml|asp|aspx|ashx|jsp|jspa|do|action|cfm|cgi|pl)(\/|$)/i,
        'known pages', 'It asks for a page of software that is probably not here.'],
    [/^\/(robots\.txt|sitemap[\w-]*\.xml|ads\.txt|security\.txt|\.well-known\/.*|humans\.txt|llms\.txt)$/i,
        'crawler', 'What search engines and other honest programs ask for.'],
    [/^\/(favicon\.ico|apple-touch-icon[\w-]*\.png|browserconfig\.xml)$/i,
        'browser', 'What a browser asks for on its own.'],
];

/**
 * What a request is probably after, guessed from its path: `{ label, about }`, or
 * null. Only for who reads: no rule goes by it.
 */
export function purpose(request) {
    const { method, path } = readable(request);
    if (!method) return null;
    const found = PURPOSES.find(([pattern]) => pattern.test(path));
    if (found) return { label: found[1], about: found[2] };
    if (method === 'PROPFIND' || method === 'CONNECT' || method === 'TRACE') {
        return { label: `${method} request`, about: 'A method that browsers do not use.' };
    }
    return null;
}

/** No more than `most` characters, for a table. */
export function shortened(text, most = 140) {
    const all = [...text];
    return all.length <= most ? text : `${all.slice(0, most - 1).join('')}…`;
}

/**
 * Requests with the same purpose put together, most frequent first: attackers
 * change a detail each time. `entries`: `[{ what, count }]`.
 */
export function byPurpose(entries) {
    const groups = new Map();
    for (const { what, count } of entries) {
        const why = purpose(what);
        const { method, path } = readable(what);
        const label = why?.label ?? shortened([method, path].filter(Boolean).join(' '), 90);
        const group = groups.get(label) ?? { label, about: why?.about ?? null, count: 0, different: 0, example: what };
        group.count += count;
        group.different += 1;
        groups.set(label, group);
    }
    return [...groups.values()].sort((a, b) => b.count - a.count);
}
