#!/usr/bin/env python3
"""Keeps what the firewall of bore writes, to refine its rules after weeks of real use.

  monitor.py run                 collect, for ever (the command of the container)
  monitor.py report [--days N]   a summary to read (15 days by default)
  monitor.py status              since when it collects, how much it takes
  monitor.py healthy             exit 0 if it is collecting (the health check)
  monitor.py sql "SELECT ..."    a question to the database, read-only

It only reads: the events (firewall.log), who comes (traffic.json), the files of the rules and,
for the report alone, the logs of the sites. No network and no token. Times are UTC.
The manual is docs/firewall/MANUALE.md, section 10.4.
"""

import argparse
import collections
import datetime as dt
import glob
import hashlib
import json
import os
import re
import signal
import sqlite3
import sys
import time

LOG = os.environ.get("FIREWALL_LOG", "/firewall-log")
RULES = os.environ.get("FIREWALL_DIR", "/firewall")
SITES = os.environ.get("SITE_LOGS", "/logs")
DATA = os.environ.get("DATA_DIR", "/data")
DAYS = int(os.environ.get("RETENTION_DAYS", "60"))
MAX_MB = int(os.environ.get("MAX_MB", "300"))
# Where honest visitors come from ("IT ES"): the report points out who was stopped from there.
HOME = os.environ.get("HOME_COUNTRIES", "").replace(",", " ").upper().split()
EVERY = 30
# bore writes traffic.json again every minute: older than this, bore is not running.
STALE = 180

DB = os.path.join(DATA, "firewall.db")
ALIVE = os.path.join(DATA, "alive")

SCHEMA = """
CREATE TABLE IF NOT EXISTS files(mark TEXT PRIMARY KEY, offset INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS events(
  id INTEGER PRIMARY KEY, time INTEGER NOT NULL, ip TEXT, country TEXT, kind TEXT NOT NULL,
  name TEXT NOT NULL, request TEXT NOT NULL, rule TEXT NOT NULL, outcome TEXT NOT NULL,
  count INTEGER NOT NULL);
CREATE INDEX IF NOT EXISTS events_time ON events(time);
CREATE TABLE IF NOT EXISTS hours(
  hour INTEGER, kind TEXT, name TEXT, country TEXT, came INTEGER, refused INTEGER,
  PRIMARY KEY(hour, kind, name, country)) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS visitors(
  day INTEGER, kind TEXT, name TEXT, ip TEXT, country TEXT, came INTEGER, refused INTEGER,
  peak INTEGER, first INTEGER, last INTEGER, PRIMARY KEY(day, kind, name, ip)) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS seen(
  kind TEXT, name TEXT, ip TEXT, first INTEGER, came INTEGER, refused INTEGER,
  PRIMARY KEY(kind, name, ip)) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS bans(
  kind TEXT, name TEXT, ip TEXT, until INTEGER, noticed INTEGER,
  PRIMARY KEY(kind, name, ip, until)) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS rules(
  id INTEGER PRIMARY KEY, time INTEGER NOT NULL, file TEXT NOT NULL, text TEXT);
CREATE TABLE IF NOT EXISTS minutes(minute INTEGER PRIMARY KEY, fresh INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS meta(key TEXT PRIMARY KEY, value TEXT);
"""


def say(text):
    print(f"{dt.datetime.now(dt.timezone.utc):%Y-%m-%dT%H:%M:%SZ} {text}", flush=True)


def seconds(text):
    return int(dt.datetime.fromisoformat(text.replace("Z", "+00:00")).timestamp())


def clean(text, most=200):
    """Some of the text comes from attackers: no control characters, no endless lines."""
    text = "".join(c if c.isprintable() else "?" for c in str(text))
    return text if len(text) <= most else text[: most - 1] + "…"


# ─── Collecting ──────────────────────────────────────────────────────────────


def open_db():
    os.makedirs(DATA, exist_ok=True)
    fresh = not os.path.exists(DB)
    db = sqlite3.connect(DB, timeout=30, isolation_level=None)
    if fresh:
        db.execute("PRAGMA auto_vacuum = INCREMENTAL")
    db.execute("PRAGMA journal_mode = WAL")
    db.execute("PRAGMA synchronous = NORMAL")
    db.execute("PRAGMA journal_size_limit = 4194304")
    db.executescript(SCHEMA)
    db.execute("INSERT OR IGNORE INTO meta VALUES('since', ?)", (int(time.time()),))
    return db


class Together:
    """All or nothing: a stop in the middle neither loses nor counts anything twice."""

    def __init__(self, db):
        self.db = db

    def __enter__(self):
        self.db.execute("BEGIN IMMEDIATE")

    def __exit__(self, kind, *_):
        self.db.execute("ROLLBACK" if kind else "COMMIT")


def log_files():
    """From the oldest: firewall.log.4 ... firewall.log.1, firewall.log."""
    old = glob.glob(os.path.join(LOG, "firewall.log.[0-9]*"))
    old = [f for f in old if f.rsplit(".", 1)[1].isdigit()]
    old.sort(key=lambda f: -int(f.rsplit(".", 1)[1]))
    return old + [os.path.join(LOG, "firewall.log")]


def collect_events(db, now):
    """The new lines. A file is known by its first line: its name changes when it rotates."""
    here, taken = set(), 0
    for name in log_files():
        try:
            file = open(name, "rb")
        except FileNotFoundError:
            continue
        with file:
            first = file.readline()
            if not first.endswith(b"\n"):
                continue
            mark = hashlib.sha256(first).hexdigest()
            here.add(mark)
            row = db.execute("SELECT offset FROM files WHERE mark = ?", (mark,)).fetchone()
            offset = row[0] if row else 0
            while True:
                file.seek(offset)
                part = file.read(1 << 20)
                end = part.rfind(b"\n") + 1
                if end == 0:
                    break
                rows = []
                for line in part[:end].splitlines():
                    try:
                        e = json.loads(line)
                        at = seconds(e["time"])
                        rows.append(
                            (
                                at,
                                e.get("ip"),
                                e.get("country"),
                                e["kind"],
                                e.get("name") or "",
                                e.get("request") or "",
                                e["rule"],
                                e["outcome"],
                                int(e["count"]),
                            )
                        )
                    except (ValueError, KeyError, TypeError):
                        say(f"line not understood in {name}: {clean(line[:120])}")
                rows = [r for r in rows if r[0] >= now - DAYS * 86400]
                offset += end
                with Together(db):
                    db.executemany(
                        "INSERT INTO events(time, ip, country, kind, name, request, rule, outcome,"
                        " count) VALUES(?,?,?,?,?,?,?,?,?)",
                        rows,
                    )
                    db.execute("INSERT OR REPLACE INTO files VALUES(?, ?)", (mark, offset))
                taken += len(rows)
    if here:
        gone = [(m,) for (m,) in db.execute("SELECT mark FROM files") if m not in here]
        db.executemany("DELETE FROM files WHERE mark = ?", gone)
    return taken


def collect_traffic(db, state, now):
    """Who comes. bore writes totals that grow: what is kept is the difference, day by day."""
    path = os.path.join(LOG, "traffic.json")
    try:
        written = os.stat(path).st_mtime
        if written == state.get("written"):
            return now - written <= STALE
        with open(path, encoding="utf-8") as file:
            traffic = json.load(file)
    except (FileNotFoundError, ValueError) as err:
        say(f"traffic.json: {err}")
        return False
    if traffic.get("version") != 1:
        say(f"traffic.json: unknown version {traffic.get('version')}, skipped")
        return False
    before = {
        (k, n, ip): (first, came, refused)
        for k, n, ip, first, came, refused in db.execute(
            "SELECT kind, name, ip, first, came, refused FROM seen"
        )
    }
    # A peak per minute needs two snapshots about a minute apart.
    gap = written - float(
        (db.execute("SELECT value FROM meta WHERE key = 'written'").fetchone() or [0])[0]
    )
    is_minute = 0 < gap <= 100
    seen, visitors, hours = [], [], []
    for part in traffic["components"]:
        kind, name = part["kind"], part.get("name") or ""
        for hour, countries in part["hours"].items():
            for country, n in countries.items():
                hours.append((int(hour), kind, name, country, n["came"], n["refused"]))
        for ip, v in part["visitors"].items():
            seen.append((kind, name, ip, v["first"], v["came"], v["refused"]))
            first, came, refused = before.get((kind, name, ip), (None, 0, 0))
            if first != v["first"] or v["came"] < came:
                came = refused = 0
            came, refused = v["came"] - came, max(0, v["refused"] - refused)
            if came > 0:
                visitors.append(
                    (
                        v["last"] // 86400,
                        kind,
                        name,
                        ip,
                        v["country"],
                        came,
                        refused,
                        came if is_minute else 0,
                        v["first"],
                        v["last"],
                    )
                )
    bans = [
        (b["kind"], b.get("name") or "", b["ip"], b["until"], int(now))
        for b in traffic.get("bans", [])
    ]
    with Together(db):
        db.executemany(
            "INSERT INTO hours VALUES(?,?,?,?,?,?) ON CONFLICT DO UPDATE SET"
            " came = max(came, excluded.came), refused = max(refused, excluded.refused)",
            hours,
        )
        db.executemany(
            "INSERT INTO visitors VALUES(?,?,?,?,?,?,?,?,?,?) ON CONFLICT DO UPDATE SET"
            " country = excluded.country, came = came + excluded.came,"
            " refused = refused + excluded.refused, peak = max(peak, excluded.peak),"
            " first = min(first, excluded.first), last = max(last, excluded.last)",
            visitors,
        )
        db.execute("DELETE FROM seen")
        db.executemany("INSERT INTO seen VALUES(?,?,?,?,?,?)", seen)
        db.executemany("INSERT OR IGNORE INTO bans VALUES(?,?,?,?,?)", bans)
        db.execute("INSERT OR REPLACE INTO meta VALUES('written', ?)", (written,))
    state["written"] = written
    return now - written <= STALE


def collect_rules(db, now):
    """Every version of the files: an event means something only next to its rule of then."""
    here = {}
    for pattern in ("*.y*ml", "*/*.y*ml"):
        for path in glob.glob(os.path.join(RULES, pattern)):
            try:
                with open(path, encoding="utf-8", errors="replace") as file:
                    here[os.path.relpath(path, RULES)] = file.read(1 << 20)
            except OSError:
                pass
    if not here:
        return
    last = dict(
        db.execute(
            "SELECT file, text FROM rules WHERE id IN (SELECT max(id) FROM rules GROUP BY file)"
        )
    )
    new = [(int(now), f, t) for f, t in here.items() if last.get(f) != t]
    new += [(int(now), f, None) for f, t in last.items() if t is not None and f not in here]
    if new:
        with Together(db):
            db.executemany("INSERT INTO rules(time, file, text) VALUES(?,?,?)", new)
        say("rules new or changed: " + ", ".join(sorted(f for _, f, _ in new)))


def size_mb(db):
    page, count, free = (
        db.execute(f"PRAGMA {p}").fetchone()[0]
        for p in ("page_size", "page_count", "freelist_count")
    )
    return page * (count - free) / 1048576


def forget(db, before):
    """Drops what is older. The last version of each file of rules always stays."""
    with Together(db):
        db.execute("DELETE FROM events WHERE time < ?", (before,))
        db.execute("DELETE FROM hours WHERE hour < ?", (before - 3600,))
        db.execute("DELETE FROM visitors WHERE day < ?", (before // 86400,))
        db.execute("DELETE FROM bans WHERE until < ?", (before,))
        db.execute("DELETE FROM minutes WHERE minute < ?", (before // 60,))
        db.execute(
            "DELETE FROM rules WHERE time < ? AND id NOT IN"
            " (SELECT max(id) FROM rules GROUP BY file)",
            (before,),
        )


def prune(db, now):
    limit = int(now) - DAYS * 86400
    forget(db, limit)
    while size_mb(db) > MAX_MB and limit < now - 86400:
        limit += 86400
        forget(db, limit)
        say(f"over {MAX_MB} MB: dropped the days before {day(limit // 86400)}")
    db.execute("PRAGMA incremental_vacuum").fetchall()
    db.execute("PRAGMA wal_checkpoint(TRUNCATE)").fetchall()


def run():
    stop = []
    for sig in (signal.SIGTERM, signal.SIGINT):
        signal.signal(sig, lambda *_: stop.append(1))
    db = open_db()
    state, pruned, failing = {}, 0, None
    say(f"collecting: {DAYS} days, {MAX_MB} MB at most; the database takes {size_mb(db):.1f} MB")
    while not stop:
        now = time.time()
        try:
            collect_rules(db, now)
            collect_events(db, now)
            fresh = collect_traffic(db, state, now)
            db.execute(
                "INSERT INTO minutes VALUES(?, ?) ON CONFLICT DO UPDATE SET"
                " fresh = max(fresh, excluded.fresh)",
                (int(now) // 60, int(fresh)),
            )
            if now - pruned >= 3600:
                prune(db, now)
                pruned = now
            with open(ALIVE, "w", encoding="ascii") as file:
                file.write(str(int(now)))
            if failing:
                say("working again")
            failing = None
        except Exception as err:  # tried again at the next round: nothing is lost
            if str(err) != failing:
                failing = str(err)
                say(f"error: {type(err).__name__}: {err}")
        end = now + EVERY
        while not stop and time.time() < end:
            time.sleep(0.5)
    db.close()
    say("stopped")


# ─── The report ──────────────────────────────────────────────────────────────

KINDS = {
    "admin": "dashboard",
    "control": "bore/SSH clients",
    "vhost": "site",
    "port": "port",
    "secret": "secret tunnel",
    "vpn": "VPN",
    "jump": "jump host",
    "fastlink": "fast link",
    "webtransfer": "web transfer",
}


def day(n):
    return f"{dt.datetime.fromtimestamp(n * 86400, dt.timezone.utc):%Y-%m-%d}"


def moment(at):
    return f"{dt.datetime.fromtimestamp(at, dt.timezone.utc):%m-%d %H:%M}"


def what(kind, name):
    return clean(f"{KINDS.get(kind, kind)} {name}".strip(), 40)


def reader():
    if not os.path.exists(DB):
        sys.exit("no database: nothing has been collected yet")
    return sqlite3.connect(f"file:{DB}?mode=ro", uri=True, timeout=30)


def table(head, rows):
    rows = [[clean(c, 110) for c in row] for row in rows]
    if not rows:
        print("  nothing")
        return
    wide = [max(len(str(r[i])) for r in [head] + rows) for i in range(len(head))]
    for row in [head, ["-" * w for w in wide]] + rows:
        print("  " + "  ".join(str(c).ljust(w) for c, w in zip(row, wide)).rstrip())


def title(text, note=""):
    print(f"\n## {text}" + (f"\n{note}" if note else ""))


SITE_LINE = re.compile(
    r'^(\S+) - \S+ \[(\d+)/(\d+)/(\d+):(\d+):(\d+):(\d+) [^\]]*\] "(\S+) (\S+)[^"]*" (\d+) \S+ '
    r'"(?:[^"\\]|\\.)*" "((?:[^"\\]|\\.)*)"'
)


def answers(site, wanted, since):
    """How the site answered the marked requests, and to which program: from its log."""
    found = collections.defaultdict(lambda: (collections.Counter(), collections.Counter()))
    ips = {ip for ip, _ in wanted}
    if "/" in site or site.startswith("."):
        return found
    for path in glob.glob(os.path.join(glob.escape(os.path.join(SITES, site)), "*.log*")):
        try:
            if os.stat(path).st_mtime < since:
                continue
            with open(path, encoding="utf-8", errors="replace") as file:
                for line in file:
                    if line.split(" ", 1)[0] not in ips:
                        continue
                    m = SITE_LINE.match(line)
                    if not m:
                        continue
                    ip, d, mo, y, h, mi, s, method, target, code, agent = m.groups()
                    key = (ip, f"{method} {target.split('?', 1)[0]}")
                    if key not in wanted:
                        continue
                    at = dt.datetime(
                        int(y), int(mo), int(d), int(h), int(mi), int(s), tzinfo=dt.timezone.utc
                    ).timestamp()
                    if at >= since:
                        found[key][0][code] += 1
                        found[key][1][agent] += 1
        except OSError:
            continue
    return found


def report(days, home):
    db = reader()
    now = int(time.time())
    since = now - days * 86400
    q = lambda text, *args: db.execute(text, args).fetchall()

    began = int(q("SELECT value FROM meta WHERE key = 'since'")[0][0])
    print(f"# Firewall of bore, last {days} days (UTC, until {moment(now)})")
    start = max(since, began)
    total, fresh = q(
        "SELECT count(*), coalesce(sum(fresh), 0) FROM minutes WHERE minute >= ?", start // 60
    )[0]
    due = max(1, (now - start) // 60 + 1)
    print(
        f"Collecting since {moment(began)}. Minutes watched: {min(100, 100 * total / due):.1f}%, "
        f"with bore running {min(100, 100 * fresh / due):.1f}%."
    )
    print("On a site the WAF only looks at who has passed `allow` and `deny`.")

    title("Who came")
    table(
        ["where", "came", "refused", "%", "countries", "addresses"],
        [
            (
                what(k, n),
                came,
                no,
                f"{100 * no / came:.1f}" if came else "-",
                nc,
                q(
                    "SELECT count(DISTINCT ip) FROM visitors WHERE kind=? AND name=? AND day>=?",
                    k,
                    n,
                    since // 86400,
                )[0][0],
            )
            for k, n, came, no, nc in q(
                "SELECT kind, name, sum(came), sum(refused), count(DISTINCT country) FROM hours"
                " WHERE hour >= ? GROUP BY kind, name ORDER BY 3 DESC LIMIT 40",
                since - 3600,
            )
        ],
    )

    title(
        "TO LOOK AT: stopped, but maybe honest",
        "Addresses that are mostly let in"
        + (f", or that come from {', '.join(home)}." if home else "."),
    )
    own = {
        ip
        for (ip,) in q(
            "SELECT DISTINCT ip FROM visitors WHERE day >= ? AND came > refused", since // 86400
        )
    }
    rows = q(
        "SELECT ip, country, kind, name, rule, outcome, sum(count), min(time), max(time),"
        " min(request) FROM events WHERE time >= ? AND outcome != 'counted'"
        " AND ip IS NOT NULL GROUP BY ip, kind, name, rule, outcome ORDER BY 7 DESC",
        since,
    )
    table(
        ["address", "", "where", "rule", "outcome", "times", "from", "to", "example"],
        [
            (ip, c or "-", what(k, n), rule, out, times, moment(a), moment(b), req)
            for ip, c, k, n, rule, out, times, a, b, req in rows
            if c in home or ip in own
        ][:40],
    )

    title("Wrong passwords, tokens and secrets")
    table(
        ["address", "", "where", "times", "last"],
        [
            (ip or "many", c or "-", what(k, n), times, moment(last))
            for ip, c, k, n, times, last in q(
                "SELECT ip, country, kind, name, sum(count), max(time) FROM events WHERE time >= ?"
                " AND rule = 'failed login' GROUP BY ip, kind, name ORDER BY 5 DESC LIMIT 20",
                since,
            )
        ],
    )

    title(
        "WAF: what it marked, site by site",
        "An honest request that the site answered well (2xx, 3xx) would be lost with this rule in "
        "`block`.",
    )
    waf = q(
        "SELECT name, rule, outcome, ip, country, request, sum(count) FROM events WHERE"
        " time >= ? AND kind = 'vhost' AND rule GLOB '*_*' AND rule NOT GLOB '* *'"
        " GROUP BY name, rule, outcome, ip, request",
        since,
    )
    sites = collections.defaultdict(list)
    for row in waf:
        sites[row[0]].append(row)
    if not sites:
        print("  nothing")
    for site, rows in sorted(sites.items()):
        known = answers(site, {(r[3], r[5].split("?", 1)[0]) for r in rows if r[3]}, since)
        print(f"\n### {clean(site)}")
        rules = collections.defaultdict(list)
        for row in rows:
            rules[(row[1], row[2])].append(row)
        for (rule, out), hits in sorted(rules.items(), key=lambda x: -sum(h[6] for h in x[1])):
            hits.sort(key=lambda h: -h[6])
            print(
                f"- {clean(rule)} [{clean(out)}]: times {sum(h[6] for h in hits)}, addresses "
                f"{len({h[3] for h in hits})}, requests {len({h[5] for h in hits})}"
            )
            for _, _, _, ip, country, request, times in hits[:6]:
                codes, agents = known.get((ip, request.split("?", 1)[0]), ({}, {}))
                codes = ", ".join(f"{c}×{n}" for c, n in sorted(codes.items())) or "not in its log"
                agent = max(agents, key=agents.get) if agents else ""
                print(
                    f"    {times}× {clean(request, 90)}  from {ip or 'many'} ({country or '-'})  "
                    f"answers {codes}  {clean(agent, 60)}".rstrip()
                )

    title("Refused, by country")
    table(
        ["country", "times", "addresses"],
        [
            (c or "-", n, ips)
            for c, n, ips in q(
                "SELECT country, sum(count), count(DISTINCT ip) FROM events WHERE time >= ? AND outcome"
                " IN ('blocked', 'would-block') GROUP BY country ORDER BY 2 DESC LIMIT 15",
                since,
            )
        ],
    )

    title("Who insists most")
    table(
        ["address", "", "where", "times", "days", "last", "example"],
        [
            (ip, c or "-", what(k, n), times, d, moment(last), req)
            for ip, c, k, n, times, d, last, req in q(
                "SELECT ip, country, kind, name, sum(count), count(DISTINCT time / 86400), max(time),"
                " max(request) FROM events WHERE time >= ? AND outcome IN ('blocked', 'would-block')"
                " AND ip IS NOT NULL GROUP BY ip, kind, name ORDER BY 5 DESC LIMIT 20",
                since,
            )
        ],
    )

    title("What they were after (refused)")
    table(
        ["request", "where", "times", "addresses"],
        [
            (req, what(k, n), times, ips)
            for req, k, n, times, ips in q(
                "SELECT request, kind, name, sum(count), count(DISTINCT ip) FROM events WHERE time >= ?"
                " AND outcome IN ('blocked', 'would-block') AND request != ''"
                " GROUP BY request, kind, name ORDER BY 4 DESC LIMIT 25",
                since,
            )
        ],
    )

    title(
        "How fast come those who are let in (to choose a `rate-limit`)",
        "The most requests, or connections, of one address in about a minute.",
    )
    table(
        ["where", "address", "", "peak/min", "came", "days"],
        [
            (what(k, n), ip, c or "-", peak, came, d)
            for k, n, ip, c, peak, came, d in q(
                "SELECT kind, name, ip, max(country), max(peak), sum(came), count(*) FROM visitors WHERE"
                " day >= ? AND came > refused GROUP BY kind, name, ip ORDER BY 1, 2, 5 DESC",
                since // 86400,
            )
        ][:60],
    )

    title("Bans")
    table(
        ["address", "where", "times", "last until"],
        [
            (ip, what(k, n), times, moment(until))
            for ip, k, n, times, until in q(
                "SELECT ip, kind, name, count(*), max(until) FROM bans WHERE until >= ?"
                " GROUP BY ip, kind, name ORDER BY 4 DESC, 5 DESC LIMIT 25",
                since,
            )
        ],
    )

    title("Day by day")
    table(
        ["day", "came", "refused", "events", "marked by the WAF"],
        [
            (
                day(d),
                came,
                no,
                *q(
                    "SELECT coalesce(sum(count), 0), coalesce(sum(CASE WHEN kind = 'vhost' AND rule GLOB"
                    " '*_*' AND rule NOT GLOB '* *' THEN count END), 0) FROM events"
                    " WHERE time >= ? AND time < ?",
                    d * 86400,
                    (d + 1) * 86400,
                )[0],
            )
            for d, came, no in q(
                "SELECT hour / 86400, sum(came), sum(refused) FROM hours WHERE hour >= ?"
                " GROUP BY 1 ORDER BY 1",
                since - 3600,
            )
        ],
    )

    title("Rules changed in these days")
    table(
        ["when", "file", ""],
        [
            (moment(at), file, "removed" if gone else "new or changed")
            for at, file, gone in q(
                "SELECT time, file, text IS NULL FROM rules WHERE time >= ? ORDER BY id", since
            )
        ][-40:],
    )

    title("Rules in force now")
    for file, text in q(
        "SELECT file, text FROM rules WHERE id IN (SELECT max(id) FROM rules GROUP"
        " BY file) AND text IS NOT NULL ORDER BY file"
    ):
        print(f"\n### {clean(file)}")
        print("\n".join("    " + clean(line, 300) for line in text.splitlines()))


def status():
    db = reader()
    q = lambda text: db.execute(text).fetchone()[0]
    began = int(q("SELECT value FROM meta WHERE key = 'since'"))
    print(f"collecting since {moment(began)} UTC; kept for {DAYS} days, {MAX_MB} MB at most")
    print(f"space taken: {size_mb(db):.1f} MB")
    for name, text in (
        ("events", "events"),
        ("hours", "hours"),
        ("visitors, by day", "visitors"),
        ("bans", "bans"),
        ("versions of the rules", "rules"),
        ("minutes watched", "minutes"),
    ):
        print(f"{name}: {q('SELECT count(*) FROM ' + text)}")
    last = q("SELECT max(time) FROM events")
    print(f"last event: {moment(last) if last else 'none'}")
    print(f"last round: {int(time.time() - os.stat(ALIVE).st_mtime)} seconds ago")


def healthy():
    sys.exit(0 if time.time() - os.stat(ALIVE).st_mtime < 180 else 1)


def main():
    parser = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    does = parser.add_subparsers(dest="does", required=True)
    does.add_parser("run")
    asks = does.add_parser("report")
    asks.add_argument("--days", type=int, default=15)
    asks.add_argument(
        "--home",
        default=" ".join(HOME),
        metavar="COUNTRIES",
        help="where honest visitors come from, as in 'IT ES' [env: HOME_COUNTRIES]",
    )
    does.add_parser("status")
    does.add_parser("healthy")
    does.add_parser("sql").add_argument("query")
    args = parser.parse_args()
    if args.does == "run":
        run()
    elif args.does == "report":
        report(max(1, args.days), args.home.replace(",", " ").upper().split())
    elif args.does == "status":
        status()
    elif args.does == "healthy":
        healthy()
    else:
        for row in reader().execute(args.query):
            print("\t".join(clean(c, 2000) for c in row))


if __name__ == "__main__":
    try:
        main()
    except BrokenPipeError:
        pass
