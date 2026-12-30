import importlib.util, json, os, pathlib, shutil, sqlite3, subprocess, sys, tempfile, time, unittest, contextlib, io

HERE = pathlib.Path(__file__).parent


class T(unittest.TestCase):
    def setUp(self):
        self.dir = pathlib.Path(tempfile.mkdtemp())
        for d in ("log", "rules/vhosts", "sites/cloud", "data"):
            (self.dir / d).mkdir(parents=True)
        os.environ.update(
            FIREWALL_LOG=str(self.dir / "log"),
            FIREWALL_DIR=str(self.dir / "rules"),
            SITE_LOGS=str(self.dir / "sites"),
            DATA_DIR=str(self.dir / "data"),
            RETENTION_DAYS="60",
            MAX_MB="300",
        )
        spec = importlib.util.spec_from_file_location("monitor", HERE / "monitor.py")
        self.m = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(self.m)
        self.db = self.m.open_db()
        self.now = int(time.time())
        self.n = 0

    def tearDown(self):
        self.db.close()
        shutil.rmtree(self.dir)

    def line(self, count=1, at=None, **more):
        self.n += 1
        t = time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(at or self.now))
        e = dict(
            time=t,
            ip="203.0.113.7",
            country="IT",
            kind="vhost",
            name="cloud",
            request=f"GET /{self.n}",
            rule="ExploitablePaths_URIPATH",
            outcome="counted",
            count=count,
        )
        e.update(more)
        return json.dumps(e) + "\n"

    def log(self, name="firewall.log"):
        return self.dir / "log" / name

    def add(self, text, name="firewall.log"):
        with open(self.log(name), "a") as f:
            f.write(text)

    def requests(self):
        return [r for (r,) in self.db.execute("SELECT request FROM events ORDER BY id")]

    def take(self):
        return self.m.collect_events(self.db, self.now)

    def rotate(self):
        for k in (3, 2, 1):
            if self.log(f"firewall.log.{k}").exists():
                self.log(f"firewall.log.{k}").rename(self.log(f"firewall.log.{k + 1}"))
        self.log().rename(self.log("firewall.log.1"))

    def test_each_line_once_whatever_happens_to_the_files(self):
        self.assertEqual(self.take(), 0)
        self.add(self.line(), "firewall.log.2")
        self.add(self.line(), "firewall.log.1")
        self.add(self.line())
        self.assertEqual(self.take(), 3)
        self.assertEqual(self.requests(), ["GET /1", "GET /2", "GET /3"])
        self.assertEqual(self.take(), 0)
        half = self.line()
        self.add(self.line() + half[:20])
        self.assertEqual(self.take(), 1)
        self.add(half[20:])
        self.assertEqual(self.take(), 1)
        # Written right before the rotation, and then in the new file.
        self.add(self.line())
        self.rotate()
        self.add(self.line())
        self.assertEqual(self.take(), 2)
        # Two rotations between one round and the next.
        self.add(self.line())
        self.rotate()
        self.add(self.line())
        self.rotate()
        self.add(self.line())
        self.assertEqual(self.take(), 3)
        self.assertEqual(self.take(), 0)
        self.assertEqual(len(set(self.requests())), len(self.requests()))
        self.assertEqual(len(self.requests()), self.n)
        # All deleted, and started again.
        for f in (self.dir / "log").iterdir():
            f.unlink()
        self.add(self.line())
        self.assertEqual(self.take(), 1)
        self.assertEqual(self.db.execute("SELECT count(*) FROM files").fetchone()[0], 1)

    def test_bad_lines_are_skipped_and_the_rest_is_kept(self):
        self.add(
            self.line()
            + "not json\n{}\n"
            + self.line(at=self.now - 61 * 86400)
            + self.line(ip=None, country=None)
            + self.line(request="", kind="port", name="30037")
        )
        with contextlib.redirect_stdout(io.StringIO()) as out:
            self.assertEqual(self.take(), 3)
        self.assertEqual(out.getvalue().count("line not understood"), 2)

    def test_many_lines(self):
        self.add("".join(self.line() for _ in range(20000)))
        self.assertEqual(self.take(), 20000)
        self.assertEqual(self.requests()[0], "GET /1")
        self.assertEqual(self.requests()[-1], "GET /20000")

    def test_a_failure_in_the_middle_changes_nothing(self):
        self.add(self.line())
        self.db.execute("ALTER TABLE files RENAME TO away")
        self.db.execute(
            "CREATE TABLE files(mark TEXT PRIMARY KEY, offset INTEGER CHECK(offset < 0))"
        )
        with self.assertRaises(sqlite3.IntegrityError):
            self.take()
        self.assertEqual(self.requests(), [])
        self.db.execute("DROP TABLE files")
        self.db.execute("ALTER TABLE away RENAME TO files")
        self.assertEqual(self.take(), 1)

    def traffic(
        self, came, refused=0, first=None, hour=None, at=None, bans=(), ip="203.0.113.7", version=1
    ):
        at = at or self.now
        v = dict(country="IT", came=came, refused=refused, first=first or self.now, last=int(at))
        t = dict(
            version=version,
            since=self.now,
            bans=list(bans),
            components=[
                dict(
                    kind="vhost",
                    name="cloud",
                    hours={
                        str(hour or at // 3600 * 3600): {"IT": dict(came=came, refused=refused)}
                    },
                    visitors={ip: v},
                )
            ],
        )
        p = self.log("traffic.json")
        p.write_text(json.dumps(t))
        os.utime(p, (at, at))

    def visitor(self):
        return self.db.execute("SELECT sum(came), sum(refused), max(peak) FROM visitors").fetchone()

    def test_growing_totals_become_daily_numbers(self):
        s = {}
        noon = self.now // 86400 * 86400 - 86400 + 43200
        self.now = noon
        go = lambda at: self.m.collect_traffic(self.db, s, at + 5)
        self.traffic(100, 1, at=noon)
        self.assertTrue(go(noon))
        self.assertEqual(self.visitor(), (100, 1, 0))
        self.traffic(130, 1, at=noon + 60)
        go(noon + 60)
        self.assertEqual(self.visitor(), (130, 1, 30))
        go(noon + 60)
        self.assertEqual(self.visitor(), (130, 1, 30))
        # An hour without collecting: no false peak, and all the numbers.
        s.clear()
        self.traffic(500, 3, at=noon + 3660)
        go(noon + 3660)
        self.assertEqual(self.visitor(), (500, 3, 30))
        # bore has forgotten the address, and meets it again.
        self.traffic(7, 0, first=noon + 3700, at=noon + 3720)
        go(noon + 3720)
        self.assertEqual(self.visitor(), (507, 3, 30))
        # The day after is another row.
        self.traffic(9, 0, first=noon + 3700, at=noon + 86400)
        go(noon + 86400)
        self.assertEqual(
            [r[0] for r in self.db.execute("SELECT came FROM visitors ORDER BY day")], [507, 2]
        )
        # bore is not running: it is known.
        self.assertFalse(self.m.collect_traffic(self.db, s, noon + 86400 + 400))

    def test_odd_traffic_files(self):
        with contextlib.redirect_stdout(io.StringIO()):
            self.assertFalse(self.m.collect_traffic(self.db, {}, self.now))
            self.log("traffic.json").write_text("{half")
            self.assertFalse(self.m.collect_traffic(self.db, {}, self.now))
            self.traffic(1, version=2)
            self.assertFalse(self.m.collect_traffic(self.db, {}, self.now))
        ban = dict(kind="admin", name="", ip="198.51.100.9", until=self.now + 3600, rules="x")
        for at in (self.now, self.now + 60):
            self.traffic(1, at=at, bans=[ban])
            self.m.collect_traffic(self.db, {}, at)
        self.assertEqual(self.db.execute("SELECT count(*) FROM bans").fetchone()[0], 1)

    def test_every_version_of_the_rules(self):
        r = self.dir / "rules"
        with contextlib.redirect_stdout(io.StringIO()):
            (r / "admin.yml").write_text("allow: [country:IT]\n")
            (r / "vhosts/cloud.yml").write_text("waf: count\n")
            self.m.collect_rules(self.db, self.now)
            self.m.collect_rules(self.db, self.now)
            (r / "admin.yml").write_text("allow: [any]\n")
            self.m.collect_rules(self.db, self.now)
            (r / "vhosts/cloud.yml").unlink()
            self.m.collect_rules(self.db, self.now)
            self.m.collect_rules(self.db, self.now)
        rows = self.db.execute("SELECT file, text FROM rules ORDER BY id").fetchall()
        self.assertEqual(
            sorted(rows[:2]),
            [("admin.yml", "allow: [country:IT]\n"), ("vhosts/cloud.yml", "waf: count\n")],
        )
        self.assertEqual(rows[2:], [("admin.yml", "allow: [any]\n"), ("vhosts/cloud.yml", None)])

    def test_sixty_days_and_no_more(self):
        d = 86400
        for age in (75, 61, 59):
            at = self.now - age * d
            self.db.execute(
                "INSERT INTO events(time,kind,name,request,rule,outcome,count) VALUES(?,?,?,?,?,?,1)",
                (at, "admin", "", str(age), "r", "blocked"),
            )
            self.db.execute(
                "INSERT INTO hours VALUES(?,?,?,?,1,1)", (at // 3600 * 3600, "admin", "", "US")
            )
            self.db.execute(
                "INSERT INTO visitors VALUES(?,?,?,?,?,1,1,1,1,1)",
                (at // d, "admin", "", "198.51.100.1", "US"),
            )
            self.db.execute("INSERT INTO minutes VALUES(?,1)", (at // 60,))
            self.db.execute(
                "INSERT INTO rules(time,file,text) VALUES(?,?,?)", (at, "admin.yml", str(age))
            )
            self.db.execute("INSERT INTO bans VALUES('admin','','198.51.100.1',?,?)", (at, at))
        self.db.execute(
            "INSERT INTO rules(time,file,text) VALUES(?,?,?)",
            (self.now - 90 * d, "old.yml", "still in force"),
        )
        self.m.prune(self.db, self.now)
        for t in ("events", "hours", "visitors", "minutes", "bans"):
            self.assertEqual(self.db.execute(f"SELECT count(*) FROM {t}").fetchone()[0], 1, t)
        self.assertEqual(
            [r[0] for r in self.db.execute("SELECT text FROM rules ORDER BY file")],
            ["59", "still in force"],
        )

    def test_never_over_the_size(self):
        self.m.MAX_MB = 3
        big = "x" * 1000
        with self.m.Together(self.db):
            for age in range(20):
                self.db.executemany(
                    "INSERT INTO events(time,kind,name,request,rule,outcome,count) VALUES(?,?,?,?,?,?,1)",
                    [(self.now - age * 86400 - 5, "admin", "", big, "r", "blocked")] * 400,
                )
        before = self.m.size_mb(self.db)
        self.assertGreater(before, 7)
        with contextlib.redirect_stdout(io.StringIO()):
            self.m.prune(self.db, self.now)
        self.assertLessEqual(self.m.size_mb(self.db), 3)
        self.assertLess(os.path.getsize(self.m.DB), 4 << 20)
        self.assertGreater(
            self.db.execute(
                "SELECT count(*) FROM events WHERE time > ?", (self.now - 2 * 86400,)
            ).fetchone()[0],
            0,
        )

    def test_the_report_says_what_matters(self):
        at = self.now - 60
        self.add(
            self.line(request="GET /seafhttp/x.ini", count=4)
            + self.line(request="GET /\x1b[31mred", rule="CrossSiteScripting_BODY")
            + self.line(
                kind="admin",
                name="",
                ip="198.51.100.9",
                country="US",
                request="GET /.env",
                rule="not in allow",
                outcome="blocked",
                count=9,
            )
            + self.line(
                kind="control",
                name="",
                request="ssh",
                rule="not in allow",
                outcome="blocked",
                ip="203.0.113.99",
                country="IT",
            )
            + self.line(kind="control", name="", request="bore client", rule="failed login")
        )
        self.take()
        self.traffic(50)
        self.m.collect_traffic(self.db, {}, self.now)
        when = time.strftime("%d/%m/%Y:%H:%M:%S", time.gmtime(at))
        (self.dir / "sites/cloud/cloud.example.log").write_text(
            f'203.0.113.7 - - [{when} 0000] "GET /seafhttp/x.ini?a=1 HTTP/1.1" 200 0 "-" "Seafile \\"9\\""\n'
            * 4
            + "garbage\n"
            f'203.0.113.8 - - [{when} 0000] "GET /seafhttp/x.ini HTTP/1.1" 500 0 "-" "x"\n'
        )
        (self.dir / "rules/admin.yml").write_text("allow: [country:IT]\n")
        with contextlib.redirect_stdout(io.StringIO()) as out:
            self.m.collect_rules(self.db, self.now)
            self.db.execute("INSERT INTO minutes VALUES(?,1)", (self.now // 60,))
            pathlib.Path(self.m.ALIVE).write_text("x")
            self.m.report(15, ["IT"])
            self.m.status()
            self.m.report(15, [])
        said = out.getvalue()
        self.assertIn("ExploitablePaths_URIPATH [counted]: times 4, addresses 1, requests 1", said)
        self.assertIn("answers 200×4  Seafile", said)
        self.assertNotIn("\x1b", said)
        self.assertNotIn("500", said.split("## WAF")[1].split("## Refused")[0])
        looks = [part.split("##")[0] for part in said.split("TO LOOK AT")[1:]]
        self.assertIn("203.0.113.99", looks[0])
        self.assertNotIn("198.51.100.9", looks[0])
        self.assertNotIn("203.0.113.99", looks[1])
        self.assertIn("allow: [country:IT]", said)

    def test_the_program_runs_stops_and_goes_on(self):
        self.db.close()
        self.add(self.line())
        for turn in (1, 2):
            p = subprocess.Popen(
                [sys.executable, HERE / "monitor.py", "run"], stdout=subprocess.PIPE, text=True
            )
            alive = self.dir / "data/alive"
            for _ in range(100):
                if alive.exists():
                    break
                time.sleep(0.1)
            self.assertEqual(
                subprocess.run([sys.executable, HERE / "monitor.py", "healthy"]).returncode, 0
            )
            p.terminate()
            out, _ = p.communicate(timeout=5)
            self.assertEqual(p.returncode, 0)
            self.assertIn("stopped", out)
            alive.unlink()
            got = subprocess.run(
                [sys.executable, HERE / "monitor.py", "sql", "SELECT count(*) FROM events"],
                capture_output=True,
                text=True,
            ).stdout
            self.assertEqual(got.strip(), "1")
        bad = subprocess.run(
            [sys.executable, HERE / "monitor.py", "sql", "DELETE FROM events"],
            capture_output=True,
            text=True,
        )
        self.assertIn("readonly", bad.stderr)
        self.db = sqlite3.connect(self.m.DB)


if __name__ == "__main__":
    unittest.main()
