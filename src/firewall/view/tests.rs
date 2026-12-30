use std::path::Path;
use std::sync::Arc;

use serde_json::{json, Value};

use super::super::events::Attempt;
use super::super::test_db;
use super::*;

const PLACES: [(&str, u8, &str, &str); 2] =
    [("198.51.0.0", 16, "IT", "EU"), ("6.6.0.0", 16, "US", "NA")];

fn firewall(dir: &Path, files: &[(&str, &str)]) -> Firewall {
    std::fs::write(dir.join("country.mmdb"), test_db::country_db(&PLACES)).unwrap();
    Firewall::still(dir, files)
}

fn record(firewall: &Firewall, ip: &str, target: Target, request: &str, outcome: Outcome) {
    let source = firewall.rules().source(ip.parse().unwrap());
    firewall.events.record(Attempt {
        ip: Some(source.ip),
        country: source.place.country,
        target,
        request: request.into(),
        rule: "not in allow".into(),
        outcome,
    });
}

fn vhost(name: &str) -> Target {
    Target::new(Kind::Vhost, name)
}

fn json(value: impl Serialize) -> Value {
    serde_json::to_value(value).unwrap()
}

const FILES: [(&str, &str); 6] = [
    (
        "lists.yml",
        "office: [198.51.100.9, list:rest]\nrest: [10.0.0.0/8]",
    ),
    (
        "vhosts/avic.yml",
        "\
status: 404
allow: [country:IT, list:office]
deny: ['198.51.1.0/24']
paths:
  - { path: /Admin/, allow: [list:office], status: 403 }
  - { path: /login, rate-limit: { requests: 10, per: 60s } }
  - { path: /upload, waf: { core: count } }
waf: { core: { action: block, rules: { NoUserAgent_HEADER: count } }, except: [private] }
rate-limit: { requests: 600, per: 1m, except: [private] }
ban: { after: 5, within: 1m, for: 1h, except: [list:office] }
",
    ),
    ("vhosts/_default.yml", "mode: monitor\nallow: [country:IT]"),
    ("ports/3500.yml", "alow: [any]"),
    ("secret/db.yml", "deny: [any]"),
    ("notes.txt", "hello"),
];

/// The dashboard shows the rules in the words of the files.
#[test]
fn rules_are_shown_as_they_are_written() {
    let dir = tempfile::tempdir().unwrap();
    let firewall = firewall(dir.path(), &FILES);
    for _ in 0..3 {
        record(
            &firewall,
            "6.6.6.6",
            vhost("avic"),
            "GET /",
            Outcome::Blocked,
        );
    }
    record(
        &firewall,
        "6.6.6.6",
        vhost("other"),
        "GET /",
        Outcome::WouldBlock,
    );
    let mut active = Active::new();
    active.insert(Kind::Vhost, vec!["avic".into()]);
    let view = json(firewall.rules_view(&active));
    assert_eq!(view["enabled"], true);
    assert_eq!(view["dir"], dir.path().display().to_string());
    assert_eq!(view["problem"], Value::Null);
    let files = view["files"].as_array().unwrap();
    let file = |name: &str| files.iter().find(|file| file["file"] == name).unwrap();

    let avic = file("vhosts/avic.yml");
    assert_eq!(avic["kind"], "vhost");
    assert_eq!(avic["name"], "avic");
    assert_eq!(avic["state"], "active");
    assert_eq!(avic["in_use"], true);
    assert_eq!(avic["last_24h"]["blocked"], 3);
    assert!(avic["loaded"].as_u64().unwrap() + 60 > now());
    assert_eq!(
        avic["rules"],
        json!({
            "mode": "enforce",
            "status": 404,
            "allow": ["country:IT", "list:office"],
            "deny": ["198.51.1.0/24"],
            "paths": [
                { "path": "/Admin/", "allow": ["list:office"], "status": 403 },
                { "path": "/login", "rate_limit": "10 per 1m" },
                { "path": "/upload", "waf": { "core": { "action": "count" } } },
            ],
            "waf": {
                "core": { "action": "block", "rules": { "NoUserAgent_HEADER": "count" } },
            },
            "waf_except": ["private"],
            "rate_limit": "600 per 1m, except private",
            "ban": "for 1h after 5 in 1m, except list:office",
        })
    );

    // A default is about the others: here there are none now.
    let rest = file("vhosts/_default.yml");
    assert_eq!(rest["name"], Value::Null);
    assert_eq!(rest["state"], "monitoring");
    assert_eq!(rest["in_use"], false);
    assert_eq!(rest["last_24h"]["would_block"], 1);
    assert_eq!(rest["last_24h"]["blocked"], 0, "those are of avic");

    let port = file("ports/3500.yml");
    assert_eq!(port["state"], "closed");
    assert!(port["error"].as_str().unwrap().contains("allow"));
    assert_eq!(port["rules"], Value::Null);

    assert_eq!(file("lists.yml")["kind"], Value::Null);
    assert_eq!(
        view["lists"],
        json!([
            { "name": "office", "entries": ["198.51.100.9", "list:rest"] },
            { "name": "rest", "entries": ["10.0.0.0/8"] },
        ])
    );
    assert_eq!(view["unused"][0]["file"], "notes.txt");
    assert_eq!(view["data"][0]["what"], "countries");
    assert_eq!(view["data"][0]["kind"], "Test-Country");
    assert_eq!(view["data"][0]["made"], 1_796_000_000);
    let data = view["data"].as_array().unwrap().iter();
    let data: Vec<_> = data.map(|data| data["what"].as_str().unwrap()).collect();
    assert_eq!(data, ["countries", "attackers", "scanners", "ddos"]);
    let patterns = view["patterns"].as_str().unwrap();
    assert!(patterns.starts_with("OWASP CRS 4."), "{patterns}");
}

#[test]
fn each_row_of_the_other_sections_names_its_file() {
    let dir = tempfile::tempdir().unwrap();
    let firewall = firewall(dir.path(), &FILES);
    let rules = firewall.rules();
    let shielded = |kind, name: &str| {
        json(Shielded {
            row: json!({ "row": name }),
            shield: rules.shield(kind, name),
        })
    };
    assert_eq!(
        shielded(Kind::Vhost, "avic"),
        json!({ "row": "avic", "firewall": "vhosts/avic.yml", "firewall_state": "active" })
    );
    assert_eq!(
        shielded(Kind::Vhost, "rd"),
        json!({ "row": "rd", "firewall": "vhosts/_default.yml", "firewall_state": "monitoring" })
    );
    assert_eq!(
        shielded(Kind::Port, "3500"),
        json!({ "row": "3500", "firewall": "ports/3500.yml", "firewall_state": "closed" })
    );
    assert_eq!(shielded(Kind::Port, "3501"), json!({ "row": "3501" }));
    assert_eq!(shielded(Kind::Secret, "DB"), json!({ "row": "DB" }));
}

#[test]
fn events_are_filtered_by_what_is_asked() {
    let dir = tempfile::tempdir().unwrap();
    let firewall = firewall(dir.path(), &[]);
    let port = Target::new(Kind::Port, "3500");
    for _ in 0..4 {
        record(
            &firewall,
            "6.6.6.6",
            vhost("avic"),
            "GET /admin",
            Outcome::Blocked,
        );
    }
    record(
        &firewall,
        "198.51.100.9",
        vhost("rd"),
        "GET /x",
        Outcome::WouldBlock,
    );
    record(&firewall, "10.1.2.3", port, "", Outcome::Closed);
    let found = |query: &str| {
        let view = firewall.events_view(&Filter::parse(query).unwrap());
        let mut names: Vec<_> = view
            .rows
            .iter()
            .map(|row| row.attempt.target.name.to_string())
            .collect();
        names.sort();
        (names.join(" "), view.attempts)
    };
    for (query, names, attempts) in [
        ("", "3500 avic rd", 6),
        ("outcome=blocked", "avic", 4),
        ("outcome=would-block&hours=1", "rd", 1),
        ("kind=vhost", "avic rd", 5),
        ("kind=vhost&name=rd", "rd", 1),
        ("kind=port&name=rd", "", 0),
        ("text=6.6.6", "avic", 4),
        ("text=ADMIN", "avic", 4),
        ("text=it", "rd", 1),
        ("text=not+in", "3500 avic rd", 6),
        ("text=3500", "3500", 1),
        // A field left empty in the dashboard.
        ("outcome=&kind=&text=", "3500 avic rd", 6),
    ] {
        assert_eq!(found(query), (names.into(), attempts), "{query}");
    }
    let few = firewall.events_view(&Filter::parse("limit=1").unwrap());
    assert_eq!((few.rows.len(), few.found, few.attempts), (1, 3, 6));

    for (query, why) in [
        ("hours=many", "'many' is not a value of 'hours'"),
        ("outcome=gone", "'gone' is not a value of 'outcome'"),
        ("kind=site", "'site' is not a value of 'kind'"),
        ("color=red", "there is no 'color' to filter by"),
    ] {
        assert_eq!(Filter::parse(query).unwrap_err(), why);
    }
}

/// Neither an overflow nor more than what is remembered.
#[test]
fn a_period_is_kept_within_what_is_remembered() {
    let since = |query: &str| now() - Filter::parse(query).unwrap().since();
    for (query, seconds) in [
        ("", 24 * HOUR),
        ("hours=0", HOUR),
        ("hours=2", 2 * HOUR),
        ("hours=18446744073709551615", REMEMBERED),
    ] {
        assert!(since(query).abs_diff(seconds) <= 1, "{query}");
    }
}

#[test]
fn the_summary_puts_the_most_frequent_first() {
    let dir = tempfile::tempdir().unwrap();
    let firewall = firewall(dir.path(), &[]);
    for n in 0..12 {
        for _ in 0..=n {
            let ip = format!("6.6.0.{n}");
            record(
                &firewall,
                &ip,
                vhost("avic"),
                &format!("GET /{n}"),
                Outcome::Blocked,
            );
        }
    }
    record(&firewall, "10.0.0.1", vhost("rd"), "", Outcome::WouldBlock);
    let view = json(firewall.summary_view(&Filter::default()));
    assert_eq!(view["totals"]["blocked"], 78);
    assert_eq!(view["totals"]["would_block"], 1);
    let ips = view["ips"].as_array().unwrap();
    assert_eq!(ips.len(), MAX_TOP);
    assert_eq!(
        ips[0],
        json!({ "what": "6.6.0.11", "country": "US", "count": 12 })
    );
    assert_eq!(
        view["countries"],
        json!([{ "what": "US", "count": 78 }, { "what": null, "count": 1 }])
    );
    assert_eq!(
        view["targets"][0]["what"],
        json!({ "kind": "vhost", "name": "avic" })
    );
    assert_eq!(view["requests"][0]["what"], "GET /11");
    assert_eq!(
        view["rules"],
        json!([{ "what": "not in allow", "count": 79 }])
    );
    let hours = view["hours"].as_array().unwrap();
    let blocked: u64 = hours
        .iter()
        .map(|hour| hour["blocked"].as_u64().unwrap())
        .sum();
    assert_eq!(blocked, 78);
}

/// Equal numbers keep one order, or lines would change places at every look.
#[test]
fn equal_ones_are_always_in_the_same_order() {
    let dir = tempfile::tempdir().unwrap();
    let rules = "deny: [country:US]\nban: {after: 1, within: 1m, for: 1h}";
    let firewall = firewall(dir.path(), &[("vhosts/avic.yml", rules)]);
    let rules = firewall.rules();
    let policy = rules.of(Kind::Vhost, "avic").unwrap();
    let ips: Vec<String> = (1..=9).map(|n| format!("6.6.0.{n}")).collect();
    for ip in ips.iter().rev() {
        let source = rules.source(ip.parse().unwrap());
        let _ = firewall.judge(policy, &vhost("avic"), &source, Some(b"/"));
        record(&firewall, ip, vhost("avic"), "GET /", Outcome::Blocked);
    }
    let view = json(firewall.summary_view(&Filter::default()));
    let shown: Vec<&Value> = view["ips"].as_array().unwrap().iter().collect();
    assert_eq!(
        shown.iter().map(|ip| &ip["what"]).collect::<Vec<_>>(),
        ips.iter().collect::<Vec<_>>()
    );
    let bans = view["bans"].as_array().unwrap();
    assert_eq!(bans.len(), 9);
    // Those that end within the same second: it may turn while they are made.
    for two in bans.windows(2) {
        let key = |ban: &Value| {
            let left = ban["left"].as_u64().unwrap();
            (std::cmp::Reverse(left), ban["source"].to_string())
        };
        assert!(key(&two[0]) < key(&two[1]), "{bans:?}");
    }
}

/// Pages are parts of one order, and what is asked for by the hour adds up.
#[test]
fn events_come_in_pages() {
    let dir = tempfile::tempdir().unwrap();
    let firewall = firewall(dir.path(), &[]);
    for n in 0..95 {
        let ip = format!("6.6.0.{n}");
        record(&firewall, &ip, vhost("avic"), "GET /", Outcome::Blocked);
    }
    let page = |query: &str| json(firewall.events_view(&Filter::parse(query).unwrap()));
    let ips = |page: &Value| -> Vec<String> {
        let rows = page["rows"].as_array().unwrap().iter();
        rows.map(|row| row["ip"].as_str().unwrap().to_string())
            .collect()
    };
    let mut all = Vec::new();
    for (offset, rows) in [(0, 40), (40, 40), (80, 15), (120, 0)] {
        let page = page(&format!("limit=40&offset={offset}"));
        assert_eq!(page["found"], 95);
        assert_eq!(page["attempts"], 95);
        assert_eq!(ips(&page).len(), rows);
        all.extend(ips(&page));
    }
    assert_eq!(all, ips(&page("")), "the same order, whole");
    // The hours of a bar of the chart, and those before it.
    let hour = now() / HOUR * HOUR;
    let of = |query: String| page(&query)["found"].as_u64().unwrap();
    let now = of(format!("since={hour}"));
    let before = of(format!("since=0&until={hour}"));
    assert_eq!(now + before, 95);
    assert_eq!(page("hours=1")["since"].as_u64().unwrap() % HOUR, 0);
}

#[test]
fn a_request_is_found_as_it_is_shown() {
    let dir = tempfile::tempdir().unwrap();
    let firewall = firewall(dir.path(), &[]);
    let request = "GET /(X(A))/x:%E2%80%9D,1)%E2%80%A8%23If%20P=0";
    record(
        &firewall,
        "6.6.6.6",
        vhost("avic"),
        request,
        Outcome::Blocked,
    );
    for (text, found) in [
        ("%23if%20p", 1),
        ("%23If+P", 1),
        ("%2523If", 1),
        ("if p=1", 0),
    ] {
        let filter = Filter::parse(&format!("text={text}")).unwrap();
        assert_eq!(firewall.events_view(&filter).found, found, "{text}");
    }
}

/// The detail of a vhost: its file, what applies where, and what happened.
#[test]
fn a_vhost_is_told_in_depth() {
    let dir = tempfile::tempdir().unwrap();
    let text = "# note\nmode: monitor\ndeny: [country:US]\nrate-limit: 100/1m\n\
                waf: {known-bad-inputs: block, core: count}\n\
                paths:\n\
                \x20 - { path: /admin/deep/, deny: [198.51.100.9], waf: {core: block} }\n\
                \x20 - { path: /admin, allow: [private], status: 404, rate-limit: 5/1m }\n";
    let text = text.replace("100/1m", "{requests: 100, per: 1m}");
    let text = text.replace("5/1m", "{requests: 5, per: 1m}");
    let firewall = Arc::new(firewall(
        dir.path(),
        &[
            ("vhosts/avic.yml", &text),
            ("vhosts/_default.yml", "waf: count"),
        ],
    ));
    let ask = |ip: &str, path: &str| {
        let peer = std::net::SocketAddr::new(ip.parse().unwrap(), 1);
        let head = format!("GET {path} HTTP/1.1\r\nHost: a\r\nUser-Agent: Mozilla\r\n\r\n");
        let read = head.as_bytes();
        assert!(crate::firewall::admit(Some(&firewall), vhost("avic"), peer, None, read).is_ok());
    };
    ask("10.0.0.1", "/");
    ask("10.0.0.1", "/admin");
    ask("198.51.100.9", "/");
    ask("198.51.100.9", "/admin");
    ask("6.6.6.6", "/");
    // One request that meets two rules, and is one.
    ask("10.0.0.1", "/WEB-INF/x.log");

    let filter = Filter::parse("kind=vhost&name=AVIC").unwrap();
    let view = json(firewall.detail_view(&filter.target().unwrap(), &filter));
    assert_eq!(view["came"], 6);
    assert_eq!(view["refused"], 3);
    assert_eq!(view["file"]["file"], "vhosts/avic.yml");
    assert_eq!(view["file"]["own_file"], true);
    assert_eq!(view["file"]["state"], "monitoring");
    assert_eq!(view["file"]["text"], text);

    let zone = |at: usize| {
        let zone = &view["zones"][at];
        let keys = ["path", "status", "allow", "deny", "rate_limits"];
        keys.map(|key| zone[key].clone())
    };
    let limits = ["100 per 1m", "5 per 1m"];
    assert_eq!(
        zone(0),
        [
            json!(""),
            json!(403),
            json!(null),
            json!(["country:US"]),
            json!(limits[..1])
        ]
    );
    assert_eq!(
        zone(1),
        [
            json!("/admin"),
            json!(404),
            json!(["private"]),
            json!(["country:US"]),
            json!(limits)
        ]
    );
    assert_eq!(
        zone(2),
        [
            json!("/admin/deep/"),
            json!(404),
            json!(["private"]),
            json!(["country:US", "198.51.100.9"]),
            json!(limits)
        ]
    );
    assert_eq!(view["zones"][1]["waf_changes"], json!({}));
    assert_eq!(
        view["zones"][2]["waf_changes"]["NoUserAgent_HEADER"],
        "block"
    );
    let rules = view["waf"].as_array().unwrap();
    assert_eq!(rules.len(), RuleId::all().count());
    let rule = |name: &str| rules.iter().find(|rule| rule["rule"] == name).unwrap();
    let path = rule("ExploitablePaths_URIPATH");
    assert_eq!(path["action"], "block");
    assert_eq!(path["met"]["would_block"], 1);
    let extension = rule("RestrictedExtensions_URIPATH");
    assert_eq!(extension["action"], "count");
    assert_eq!(extension["met"]["counted"], 1);
    assert_eq!(rule("AWSManagedIPReputationList")["action"], "disabled");

    // Who has something to be looked at comes first.
    let visitors = view["visitors"].as_array().unwrap();
    let ips: Vec<_> = visitors.iter().map(|one| one["ip"].clone()).collect();
    assert_eq!(ips, ["10.0.0.1", "198.51.100.9", "6.6.6.6"]);
    assert_eq!(visitors[0]["came"], 3);
    assert_eq!(visitors[0]["refused"], 1);
    assert_eq!(visitors[0].get("kept_out"), None);
    assert_eq!(visitors[2]["kept_out"], "deny country:US");
    assert_eq!(
        view["countries"],
        json!([
            { "country": null, "came": 3, "refused": 1 },
            { "country": "IT", "came": 2, "refused": 1 },
            { "country": "US", "came": 1, "refused": 1 },
        ])
    );
    let hours = view["hours"].as_array().unwrap().iter();
    let came: u64 = hours.map(|hour| hour["came"].as_u64().unwrap()).sum();
    assert_eq!(came, 6);

    // The rest of the vhosts, in a line each.
    record(
        &firewall,
        "6.6.6.6",
        vhost("gone"),
        "GET /",
        Outcome::Blocked,
    );
    let here = ["rd".to_string()];
    let filter = Filter::default();
    let all = json(firewall.components_view(Kind::Vhost, &filter, &here));
    let all = all["components"].as_array().unwrap();
    let names: Vec<_> = all.iter().map(|one| one["name"].clone()).collect();
    assert_eq!(names, ["rd", "avic", "gone"]);
    assert_eq!(all[0]["file"], "vhosts/_default.yml");
    assert_eq!(all[0]["own_file"], false);
    assert_eq!(all[0]["here"], true);
    assert_eq!(all[1]["came"], 6);
    assert_eq!(all[1]["visitors"], 3);
    assert_eq!(all[1]["met"]["would_block"], 3);
    assert!(all[2]["last"].is_u64());
    let summary = json(firewall.summary_view(&filter));
    assert_eq!(summary["came"], 6);
    assert_eq!(summary["refused"], 3);
}

/// Without rules, or with a file that has never been right.
#[test]
fn a_vhost_without_rules_has_a_detail_too() {
    let dir = tempfile::tempdir().unwrap();
    let firewall = firewall(dir.path(), &[("vhosts/avic.yml", "deny: [country:")]);
    let detail = |query: &str| {
        let filter = Filter::parse(query).unwrap();
        json(firewall.detail_view(&filter.target().unwrap(), &filter))
    };
    let none = detail("kind=vhost&name=rd");
    assert_eq!(none["file"], json!(null));
    assert_eq!(none["zones"], json!([]));
    assert_eq!(none["came"], 0);
    let broken = detail("kind=vhost&name=avic");
    assert_eq!(broken["file"]["state"], "closed");
    assert_eq!(broken["file"]["text"], "deny: [country:");
    assert!(broken["file"]["error"].is_string());
    assert_eq!(broken["zones"], json!([]));
    for (query, why) in [
        ("name=rd", "say which component"),
        ("kind=vhost", "its name is missing"),
        ("kind=admin&name=x", "it has no name"),
    ] {
        let filter = Filter::parse(query).unwrap();
        assert!(filter.target().unwrap_err().contains(why), "{query}");
    }
}

/// Who is banned is in the summary, longest first, and in the answers.
#[test]
fn bans_are_shown_for_as_long_as_they_last() {
    let dir = tempfile::tempdir().unwrap();
    let ban = |lasts| format!("deny: [country:US]\nban: {{after: 2, within: 1m, for: {lasts}}}");
    let watched = format!("mode: monitor\n{}", ban("2h"));
    let firewall = firewall(
        dir.path(),
        &[
            ("vhosts/avic.yml", &ban("1h")),
            ("vhosts/_default.yml", &watched),
        ],
    );
    let bans = || json(firewall.summary_view(&Filter::default()))["bans"].clone();
    assert_eq!(bans(), json!([]));
    let rules = firewall.rules();
    let refuse = |ip: &str, target: Target| {
        let source = rules.source(ip.parse().unwrap());
        let policy = rules.of(target.kind, &target.name).unwrap();
        for _ in 0..2 {
            let _ = firewall.judge(policy, &target, &source, Some(b"/"));
        }
    };
    refuse("6.6.6.6", vhost("avic"));
    refuse("6.6.6.7", vhost("rd"));
    refuse("198.51.100.9", vhost("avic"));
    let mut bans = bans();
    for (at, lasts) in [(0, 7200), (1, 3600)] {
        let left = bans[at]["left"].take().as_u64().unwrap();
        assert!((lasts - 5..=lasts).contains(&left), "{left}");
    }
    assert_eq!(
        bans,
        json!([
            {
                "source": "6.6.6.7", "country": "US", "left": null, "monitoring": true,
                "target": { "kind": "vhost", "name": "rd" },
            },
            {
                "source": "6.6.6.6", "country": "US", "left": null,
                "target": { "kind": "vhost", "name": "avic" },
            },
        ])
    );
    for (name, ip, verdict, rule) in [
        ("avic", "6.6.6.6", "refused", "ban for 1h after 2 in 1m"),
        ("avic", "6.6.6.7", "refused", "deny country:US"),
        (
            "rd",
            "6.6.6.7",
            "would-be-refused",
            "ban for 2h after 2 in 1m",
        ),
    ] {
        let question = Question::parse(&format!("kind=vhost&name={name}&ip={ip}&path=/"));
        let answer = json(firewall.answer(&question.unwrap()));
        assert_eq!(
            (&answer["verdict"], &answer["rule"]),
            (&json!(verdict), &json!(rule))
        );
    }
}

/// The answer has every rule of the WAF that a request meets, whatever it does.
#[test]
fn a_question_can_be_a_whole_request() {
    let dir = tempfile::tempdir().unwrap();
    let files = [
        (
            "vhosts/avic.yml",
            "waf: {core: {action: block, rules: {GenericLFI_QUERYARGUMENTS: count}}}\n\
             paths: [{path: /upload, status: 404, waf: {core: count}}]",
        ),
        ("vhosts/rd.yml", "mode: monitor\nwaf: {core: block}"),
    ];
    let firewall = firewall(dir.path(), &files);
    let ask = |query: &str, change: fn(&mut Question)| {
        let mut question = Question::parse(query).unwrap();
        change(&mut question);
        json(firewall.answer(&question))
    };
    let as_is = |_: &mut Question| {};
    let avic = "kind=vhost&name=avic&ip=6.6.6.6&path=/";
    let honest = ask(avic, as_is);
    assert_eq!(honest["verdict"], "allowed", "{honest}");
    assert_eq!(honest["waf"], Value::Null);

    let attack = ask(&format!("{avic}?f=../x%26q=%3Cscript%3E"), as_is);
    assert_eq!(attack["verdict"], "refused");
    assert_eq!(attack["rule"], "CrossSiteScripting_QUERYARGUMENTS");
    assert_eq!(attack["status"], 403);
    let met = attack["waf"].as_array().unwrap();
    let find = |rule: &str| met.iter().find(|one| one["rule"] == rule).unwrap();
    let counted = find("GenericLFI_QUERYARGUMENTS");
    assert_eq!(counted["action"], "count");
    let refused = find("CrossSiteScripting_QUERYARGUMENTS");
    assert_eq!(refused["action"], "block");
    assert!(refused["crs"].as_u64().unwrap() > 941_000, "{refused}");
    assert!(refused["found"].as_str().unwrap().contains("<script"));

    let post = |question: &mut Question| {
        question.method = "POST".into();
        question.headers = vec![
            "Content-Type: application/json".into(),
            "user-agent: ".into(),
        ];
        question.body = br#"{"a":"<script>alert(1)</script>"}"#.to_vec();
    };
    for (query, verdict, rule, status) in [
        (avic, "refused", json!("NoUserAgent_HEADER"), json!(403)),
        (
            "kind=vhost&name=avic&ip=6.6.6.6&path=/upload/1",
            "allowed",
            Value::Null,
            Value::Null,
        ),
        (
            "kind=vhost&name=rd&ip=6.6.6.6&path=/",
            "would-be-refused",
            json!("NoUserAgent_HEADER"),
            json!(403),
        ),
    ] {
        let answer = ask(query, post);
        assert_eq!(answer["verdict"], verdict, "{query}");
        assert_eq!(answer["rule"], rule, "{query}");
        assert_eq!(answer["status"], status, "{query}");
        let met = answer["waf"].as_array().unwrap();
        for rule in ["NoUserAgent_HEADER", "CrossSiteScripting_BODY"] {
            assert!(
                met.iter().any(|one| one["rule"] == rule),
                "{query}: {met:?}"
            );
        }
    }
    // Only the beginning of a body is looked at.
    let long = ask(avic, |question| question.body = vec![b'a'; 9000]);
    assert_eq!(long["rule"], "SizeRestrictions_BODY");
}

/// The test in the dashboard says what the server does.
#[test]
fn a_question_is_answered_with_the_rules_in_force() {
    let dir = tempfile::tempdir().unwrap();
    let firewall = firewall(dir.path(), &FILES);
    let ask = |query: &str| json(firewall.answer(&Question::parse(query).unwrap()));
    assert_eq!(
        ask("kind=vhost&name=AVIC&ip=198.51.100.8&path=/admin/x"),
        json!({
            "verdict": "refused",
            "file": "vhosts/avic.yml",
            "state": "active",
            "country": "IT",
            "continent": "EU",
            "rule": "/admin not in allow",
            "status": 403,
        })
    );
    for (query, verdict, file, status) in [
        (
            "kind=vhost&name=avic&ip=198.51.100.8",
            "allowed",
            "vhosts/avic.yml",
            Value::Null,
        ),
        (
            "kind=vhost&name=avic&ip=6.6.6.6",
            "refused",
            "vhosts/avic.yml",
            404.into(),
        ),
        (
            "kind=vhost&name=avic&ip=198.51.1.1",
            "refused",
            "vhosts/avic.yml",
            404.into(),
        ),
        (
            "kind=vhost&name=avic&ip=10.1.1.1&path=/admin",
            "allowed",
            "vhosts/avic.yml",
            Value::Null,
        ),
        (
            "kind=vhost&name=rd&ip=6.6.6.6",
            "would-be-refused",
            "vhosts/_default.yml",
            403.into(),
        ),
        (
            "kind=port&name=3500&ip=198.51.100.9",
            "refused",
            "ports/3500.yml",
            Value::Null,
        ),
        (
            "kind=secret&name=db&ip=198.51.100.9",
            "refused",
            "secret/db.yml",
            Value::Null,
        ),
    ] {
        let answer = ask(query);
        assert_eq!(answer["verdict"], verdict, "{query}");
        assert_eq!(answer["file"], file, "{query}");
        assert_eq!(answer["status"], status, "{query}");
    }
    let free = ask("kind=port&name=22&ip=6.6.6.6");
    assert_eq!(
        (&free["verdict"], &free["file"]),
        (&json!("allowed"), &Value::Null)
    );
    assert_eq!(ask("kind=control&ip=6.6.6.6")["verdict"], "allowed");

    for (query, why) in [
        (
            "name=avic&ip=1.1.1.1",
            "say which component: kind=vhost, port, ...",
        ),
        ("kind=site&ip=1.1.1.1", "there is no component 'site'"),
        (
            "kind=vhost&ip=1.1.1.1",
            "say which one: its name is missing",
        ),
        (
            "kind=admin&name=x&ip=1.1.1.1",
            "there is only one of these: it has no name",
        ),
        ("kind=admin", "say who: ip=1.2.3.4"),
        ("kind=admin&ip=here", "'here' is not an address"),
        ("kind=admin&ip=1.1.1.1&path=x", "a path starts with '/'"),
        (
            "kind=admin&ip=1.1.1.1&color=x",
            "'color' is not part of a question",
        ),
    ] {
        assert_eq!(Question::parse(query).unwrap_err(), why, "{query}");
    }
}
