//! The firewall seen from outside: who gets in through each door of a running
//! server, what the operator reads about it, and what happens to who is already
//! inside when the files change.
//!
//! Not on macOS, whose loopback has the address 127.0.0.1 only.
#![cfg(not(target_os = "macos"))]

use anyhow::{Context, Result};
use bore_cli::client::Client;
use bore_cli::firewall::{Firewall, FirewallConfig};
use bore_cli::holepunch::GatherOptions;
use bore_cli::secret::Proxy;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[path = "support/firewall.rs"]
mod support;

use support::*;

const SHOP: &str = "shop.bore.local";
const CHAT: &str = "chat.bore.local";

// ─── Vhosts ──────────────────────────────────────────────────────────────────

/// The same answers whichever way the visitor comes in.
#[tokio::test]
async fn a_vhost_lets_in_only_who_its_file_allows() -> Result<()> {
    let bench = Bench::start(&[
        ("lists.yml", "office: [127.3.0.0/16]"),
        (
            "vhosts/shop.yml",
            "allow: [country:IT, list:office]
paths:
  - { path: /admin, allow: [list:office] }
  - { path: /.git, deny: [any], status: 404 }
",
        ),
    ])
    .await?;
    let seen = bench.vhost("shop").await?;
    bench.vhost("other").await?;

    for door in DOORS {
        for (from, path, status) in [
            (ITALY, "/", 200),
            (ITALY, "/admin", 403),
            (ITALY, "/ADMIN/users?x=/", 403),
            (ITALY, "//admin", 403),
            (ITALY, "/a/../admin", 403),
            (ITALY, "/%61dmin", 403),
            (ITALY, "/administrator", 200),
            (ITALY, "/.git/config", 404),
            (ITALY, "/a%00b", 400),
            (AMERICA, "/admin", 200),
            (AMERICA, "/.git/config", 404),
            (FRANCE, "/", 403),
            (FRANCE, "/admin", 403),
            (HOME, "/", 403),
        ] {
            let got = bench.status(from, door, "shop", path).await?;
            assert_eq!(got, status, "{door:?} {from} {path}");
        }
        // No rules about this one.
        assert_eq!(bench.status(FRANCE, door, "other", "/admin").await?, 200);
        let allowed = [
            "GET / HTTP/1.1",
            "GET /administrator HTTP/1.1",
            "GET /admin HTTP/1.1",
        ];
        assert_eq!(
            taken(&seen),
            allowed,
            "{door:?}: only these get to the site"
        );
    }

    let event = bench.event("name=shop&text=/users").await?;
    for (key, value) in [
        ("ip", ITALY),
        ("country", "IT"),
        ("request", "GET /ADMIN/users"),
        ("rule", "/admin not in allow"),
        ("outcome", "blocked"),
    ] {
        assert_eq!(event[key], value, "{event}");
    }
    assert_eq!(event["count"], DOORS.len());
    assert_eq!(event["kind"], "vhost");
    Ok(())
}

/// However the name of a site is written, it is the same site.
#[tokio::test]
async fn a_name_written_in_another_way_has_the_same_rules() -> Result<()> {
    let bench = Bench::start(&[("vhosts/Shop.yml", "allow: [country:IT]")]).await?;
    let seen = bench.vhost("shop").await?;
    for door in DOORS {
        for (host, is_served) in [
            ("SHOP.Bore.LOCAL", true),
            ("shop.bore.local:8080", true),
            ("\tshop.bore.local ", true),
            ("shop.bore.local.", false),
            ("shop.bore.local.:80", false),
            ("shop.bore.local, x", false),
            (".shop.bore.local", false),
            ("x@shop.bore.local", false),
        ] {
            let request = get(host, "/");
            let mut stream = bench.knock(FRANCE, door, SHOP).await?;
            let status = ask(&mut stream, &request).await?.status;
            assert_eq!(status == 403, is_served, "{door:?} {host:?}: {status}");
            assert!(taken(&seen).is_empty(), "{door:?} {host:?}");
            let mut stream = bench.knock(ITALY, door, SHOP).await?;
            let status = ask(&mut stream, &request).await?.status;
            assert_eq!(status == 200, is_served, "{door:?} {host:?}: {status}");
            assert_eq!(
                taken(&seen).len(),
                usize::from(is_served),
                "{door:?} {host:?}"
            );
        }
    }
    Ok(())
}

/// A connection is asked about at every request, not only when it opens.
#[tokio::test]
async fn every_request_of_a_connection_is_judged() -> Result<()> {
    let rules = "paths: [{ path: /admin, deny: [any] }]";
    let bench = Bench::start(&[("vhosts/shop.yml", rules)]).await?;
    let seen = bench.vhost("shop").await?;
    for door in DOORS {
        let mut stream = bench.knock(ITALY, door, SHOP).await?;
        for _ in 0..3 {
            assert_eq!(ask(&mut stream, &get(SHOP, "/")).await?.status, 200);
        }
        assert_eq!(ask(&mut stream, &get(SHOP, "/admin")).await?.status, 403);
        assert!(closes(&mut stream).await);
        assert_eq!(taken(&seen).len(), 3);

        // Not even when they come all together, or after a body.
        let mut stream = bench.knock(ITALY, door, SHOP).await?;
        let requests = format!(
            "POST / HTTP/1.1\r\nHost: {SHOP}\r\nContent-Length: 7\r\n\r\nGET /x {}{}",
            get(SHOP, "/admin"),
            get(SHOP, "/after"),
        );
        assert_eq!(ask(&mut stream, &requests).await?.status, 200);
        assert_eq!(answer(&mut stream).await?.status, 403);
        assert!(closes(&mut stream).await);
        assert_eq!(taken(&seen), ["POST / HTTP/1.1"]);
    }
    let count = bench.event("text=/admin").await?["count"].clone();
    assert_eq!(count, 2 * DOORS.len(), "each refusal counts once");
    Ok(())
}

#[tokio::test]
async fn monitor_refuses_nothing_and_tells_what_it_would_refuse() -> Result<()> {
    let rules = "mode: monitor\nallow: [country:IT]";
    let bench = Bench::start(&[("vhosts/_default.yml", rules)]).await?;
    bench.vhost("shop").await?;
    for door in DOORS {
        assert_eq!(bench.status(FRANCE, door, "shop", "/x?token=1").await?, 200);
        assert_eq!(bench.status(ITALY, door, "shop", "/x").await?, 200);
    }
    let event = bench.event("").await?;
    assert_eq!(event["outcome"], "would-block");
    assert_eq!(event["rule"], "not in allow");
    assert_eq!(event["request"], "GET /x", "a query may hold secrets");
    assert_eq!(event["count"], DOORS.len());
    Ok(())
}

/// Files change under a running server: what they no longer allow ends, also
/// when it is in the middle of something, and the rest goes on.
#[tokio::test]
async fn an_edit_closes_only_what_it_no_longer_allows() -> Result<()> {
    let bench = Bench::start(&[]).await?;
    bench.vhost("chat").await?;
    let mut open = Vec::new();
    for door in DOORS {
        for from in [ITALY, FRANCE] {
            let mut socket = bench.knock(from, door, CHAT).await?;
            let switched = ask(&mut socket, &upgrade(CHAT, "/live?room=1")).await?;
            assert_eq!(switched.status, 101);
            assert!(echoes(&mut socket).await);
            let mut idle = bench.knock(from, door, CHAT).await?;
            assert_eq!(ask(&mut idle, &get(CHAT, "/")).await?.status, 200);
            open.push((from, door, socket, idle));
        }
    }

    bench.edit("vhosts/chat.yml", "allow: [country:IT]").await?;
    for (from, door, socket, idle) in &mut open {
        if *from == ITALY {
            assert!(echoes(socket).await, "{door:?}");
            assert_eq!(ask(idle, &get(CHAT, "/")).await?.status, 200, "{door:?}");
        } else {
            assert!(closes(socket).await, "{door:?}");
            assert!(closes(idle).await, "{door:?}");
        }
    }
    let event = bench.event("outcome=closed&text=/live").await?;
    assert_eq!(event["ip"], FRANCE);
    assert_eq!(event["request"], "GET /live");
    assert_eq!(event["count"], DOORS.len());

    // Rules about paths too: only the socket asked for this one.
    let rules = "paths: [{ path: /live, deny: [any] }]";
    bench.edit("vhosts/chat.yml", rules).await?;
    for (from, door, socket, idle) in &mut open {
        if *from == ITALY {
            assert!(closes(socket).await, "{door:?}");
            assert_eq!(ask(idle, &get(CHAT, "/")).await?.status, 200, "{door:?}");
        }
    }

    // Without its file, everyone is back.
    bench.remove("vhosts/chat.yml").await?;
    assert_eq!(
        bench.status(FRANCE, Door::Http, "chat", "/live").await?,
        200
    );
    Ok(())
}

/// Behind a proxy everyone has the address of the proxy: who they are is in the
/// header that it adds, and only a trusted one is believed.
#[tokio::test]
async fn behind_a_trusted_proxy_the_visitor_is_judged() -> Result<()> {
    const PROXY: &str = "127.9.0.1";
    let rules = [("vhosts/shop.yml", "allow: [country:IT]")];
    let bench = Bench::start_with(&rules, |setup| {
        let config = setup.vhost.as_mut().expect("a vhost server");
        config.trusted_proxies = serde_json::from_value(serde_json::json!([PROXY])).unwrap();
    })
    .await?;
    bench.vhost("shop").await?;
    let on_behalf = |who: &str| {
        format!("GET / HTTP/1.1\r\nHost: {SHOP}\r\nX-Forwarded-For: 127.1.7.7, {who}\r\n\r\n")
    };
    for door in DOORS {
        // Many visitors on one connection.
        let mut stream = bench.knock(PROXY, door, SHOP).await?;
        for who in [ITALY, "127.1.0.2", ITALY] {
            assert_eq!(ask(&mut stream, &on_behalf(who)).await?.status, 200);
        }
        assert_eq!(ask(&mut stream, &on_behalf(FRANCE)).await?.status, 403);
        // Anybody else speaks for itself only.
        let mut stream = bench.knock(FRANCE, door, SHOP).await?;
        assert_eq!(ask(&mut stream, &on_behalf(ITALY)).await?.status, 403);
        let mut stream = bench.knock(ITALY, door, SHOP).await?;
        assert_eq!(ask(&mut stream, &on_behalf(FRANCE)).await?.status, 200);
    }
    let event = bench.event("").await?;
    assert_eq!(event["ip"], FRANCE, "not the address of the proxy");
    assert_eq!(event["count"], 2 * DOORS.len());
    Ok(())
}

/// What comes with a head is no part of it: a body cannot speak for a proxy.
#[tokio::test]
async fn a_body_does_not_say_who_the_visitor_is() -> Result<()> {
    const PROXY: &str = "127.9.0.1";
    let rules = [
        ("vhosts/shop.yml", "allow: [country:IT]"),
        ("admin.yml", "allow: [country:IT, private]"),
    ];
    let bench = Bench::start_with(&rules, |setup| {
        let config = setup.vhost.as_mut().expect("a vhost server");
        config.trusted_proxies = serde_json::from_value(serde_json::json!([PROXY])).unwrap();
    })
    .await?;
    let seen = bench.vhost("shop").await?;
    let post = |who: &str, body: &str| {
        let length = body.len();
        format!(
            "POST / HTTP/1.1\r\nHost: {SHOP}\r\nX-Forwarded-For: {who}\r\n\
             Content-Length: {length}\r\n\r\n{body}"
        )
    };
    let italian = format!("a=1\r\nX-Forwarded-For: {ITALY}\r\n\r\n");
    let american = format!("a=1\r\nX-Forwarded-For: {AMERICA}\r\n\r\n");
    for door in DOORS {
        let mut stream = bench.knock(PROXY, door, SHOP).await?;
        let answer = ask(&mut stream, &post(AMERICA, &italian)).await?;
        assert_eq!(answer.status, 403, "{door:?}");
        let mut stream = bench.knock(PROXY, door, SHOP).await?;
        let answer = ask(&mut stream, &post(ITALY, &american)).await?;
        assert_eq!(answer.status, 200, "{door:?}");
        assert!(answer.head.contains(&got(american.as_bytes())), "{door:?}");
    }
    assert_eq!(taken(&seen).len(), DOORS.len());

    // The same for what bore answers by itself.
    for (who, body, let_in) in [(AMERICA, &italian, false), (ITALY, &american, true)] {
        let mut stream = connect(PROXY, bench.control).await?;
        let request = post(who, body).replace("POST / ", "POST /admin/status ");
        let status = ask(&mut stream, &request).await?.status;
        assert_eq!(status != 403, let_in, "{who}: {status}");
    }
    Ok(())
}

/// A head that does not fit in the first read is judged all the same.
#[tokio::test]
async fn a_long_head_does_not_get_around_the_rules() -> Result<()> {
    let bench = Bench::start(&[("vhosts/shop.yml", "allow: [country:IT]")]).await?;
    let seen = bench.vhost("shop").await?;
    let long = format!(
        "GET / HTTP/1.1\r\nHost: {SHOP}\r\nCookie: {}\r\n\r\n",
        "a=1; ".repeat(6000)
    );
    for door in DOORS {
        let mut stream = bench.knock(FRANCE, door, SHOP).await?;
        assert_eq!(ask(&mut stream, &long).await?.status, 403, "{door:?}");
        assert!(taken(&seen).is_empty());
        let mut stream = bench.knock(ITALY, door, SHOP).await?;
        assert_eq!(ask(&mut stream, &long).await?.status, 200, "{door:?}");
        assert_eq!(taken(&seen).len(), 1);
    }
    Ok(())
}

// ─── The WAF ─────────────────────────────────────────────────────────────────

const WAF: &str = "waf: {core: block, known-bad-inputs: block}";
const SCRIPT: &str = "<script>alert(1)</script>";

/// A request as a browser makes it.
fn browse(line: &str, headers: &str, body: &str) -> String {
    let start = format!("{line} HTTP/1.1\r\nHost: {SHOP}\r\nUser-Agent: Mozilla/5.0\r\n");
    let length = match body {
        "" => String::new(),
        body => format!("Content-Length: {}\r\n", body.len()),
    };
    format!("{start}{headers}{length}\r\n{body}")
}

fn in_chunks(line: &str, chunks: &[&str]) -> String {
    let mut request = browse(line, "Transfer-Encoding: chunked\r\n", "");
    for chunk in chunks.iter().chain([&""]) {
        request += &format!("{:x}\r\n{chunk}\r\n", chunk.len());
    }
    request
}

/// What the WAF refuses never gets to the site, whatever door it comes from,
/// and what it lets in gets there as it was.
#[tokio::test]
async fn the_waf_stops_the_attacks_and_nothing_else() -> Result<()> {
    let bench = Bench::start(&[("vhosts/shop.yml", WAF)]).await?;
    let seen = bench.vhost("shop").await?;
    let long = "a".repeat(8193);
    let form = "Content-Type: application/x-www-form-urlencoded\r\n";
    let attack = format!("q={SCRIPT}");
    let attacks = [
        (
            browse("GET /?q=%3Cscript%3Ealert(1)", "", ""),
            "CrossSiteScripting_QUERYARGUMENTS",
        ),
        (browse("GET /.env", "", ""), "ExploitablePaths_URIPATH"),
        (get(SHOP, "/"), "NoUserAgent_HEADER"),
        (
            browse("GET /", "X-Api: ${jndi:ldap://a.example/x}\r\n", ""),
            "Log4JRCE_HEADER",
        ),
        (
            browse("GET /", &format!("Cookie: a={SCRIPT}\r\n"), ""),
            "CrossSiteScripting_COOKIE",
        ),
        (browse("PROPFIND /", "", ""), "PROPFIND_METHOD"),
        (browse("POST /", form, &attack), "CrossSiteScripting_BODY"),
        (
            in_chunks("POST /", &["q=<scr", "ipt>alert(1)</script>"]),
            "CrossSiteScripting_BODY",
        ),
        (browse("POST /", form, &long), "SizeRestrictions_BODY"),
        (
            in_chunks("POST /", &[&long[..5000], &long[5000..]]),
            "SizeRestrictions_BODY",
        ),
    ];
    let most = "a".repeat(8192);
    for door in DOORS {
        for (request, rule) in &attacks {
            let mut stream = bench.knock(ITALY, door, SHOP).await?;
            let answer = ask(&mut stream, request).await?;
            assert_eq!(answer.status, 403, "{door:?} {rule}");
            assert!(closes(&mut stream).await);
        }
        assert_eq!(taken(&seen), [""; 0], "{door:?}: the site knows nothing");

        // All on the same connection, and then an attack.
        let mut stream = bench.knock(ITALY, door, SHOP).await?;
        for (request, body) in [
            (browse("GET /search?q=hello+world", "", ""), ""),
            (browse("POST /", form, "q=hello+world"), "q=hello+world"),
            (browse("POST /", "", &most), &most),
            (in_chunks("POST /", &["hello", " ", "world"]), "hello world"),
            (in_chunks("POST /", &[]), ""),
            (browse("GET /", "", ""), ""),
        ] {
            let answer = ask(&mut stream, &request).await?;
            assert_eq!(answer.status, 200, "{door:?} {request}");
            assert!(answer.head.contains(&got(body.as_bytes())), "{door:?}");
        }
        assert_eq!(taken(&seen).len(), 6);
        let last = ask(&mut stream, &browse("POST /", form, &attack)).await?;
        assert_eq!(last.status, 403, "{door:?}");
        assert!(closes(&mut stream).await);
        assert_eq!(taken(&seen), [""; 0], "{door:?}");
    }
    for (_, rule) in &attacks {
        let rows = bench.events(&format!("name=shop&text={rule}")).await?;
        assert!(!rows.is_empty(), "{rule}");
        for row in rows {
            assert_eq!(row["rule"], *rule, "{row}");
            assert_eq!(row["outcome"], "blocked", "{row}");
            assert_eq!(row["ip"], ITALY, "{row}");
            // Never what comes after the path.
            let request = row["request"].as_str().context("request")?;
            assert!(!request.contains("script"), "{row}");
        }
    }
    Ok(())
}

/// `count` and `mode: monitor` are for looking before stopping anybody.
#[tokio::test]
async fn a_waf_can_count_before_it_blocks() -> Result<()> {
    let bench = Bench::start(&[
        ("vhosts/shop.yml", "waf: {core: count}"),
        ("vhosts/chat.yml", "mode: monitor\nwaf: {core: block}"),
    ])
    .await?;
    let (shop, chat) = (bench.vhost("shop").await?, bench.vhost("chat").await?);
    for (label, seen, outcome) in [("shop", shop, "counted"), ("chat", chat, "would-block")] {
        let host = format!("{label}.{DOMAIN}");
        let mut stream = bench.knock(ITALY, Door::Https, &host).await?;
        let line = format!("POST /?q={SCRIPT}");
        for request in [
            browse(&line, "", SCRIPT),
            in_chunks(&line, &["<script>", "alert(1)</script>"]),
        ] {
            let request = request.replace(SHOP, &host);
            let answer = ask(&mut stream, &request).await?;
            assert_eq!(answer.status, 200, "{label}");
            assert!(answer.head.contains(&got(SCRIPT.as_bytes())), "{label}");
        }
        assert_eq!(taken(&seen).len(), 2, "{label}");
        for rule in [
            "CrossSiteScripting_QUERYARGUMENTS",
            "CrossSiteScripting_BODY",
        ] {
            let event = bench.event(&format!("name={label}&text={rule}")).await?;
            assert_eq!(event["outcome"], outcome, "{event}");
            assert_eq!(event["count"], 2, "{event}");
            assert_eq!(event["request"], "POST /", "{event}");
        }
    }
    Ok(())
}

/// Only what is looked at is held, and not for long.
#[tokio::test]
async fn bodies_that_are_long_or_slow_go_through() -> Result<()> {
    let rules = "waf: {core: {action: block, rules: {SizeRestrictions_BODY: count}}}";
    let bench = Bench::start(&[("vhosts/shop.yml", rules)]).await?;
    let seen = bench.vhost("shop").await?;
    let lots: String = (0..2_000_000)
        .map(|n| char::from(b'a' + (n % 23) as u8))
        .collect();
    for door in DOORS {
        let mut stream = bench.knock(ITALY, door, SHOP).await?;
        for request in [
            browse("PUT /file", "", &lots),
            in_chunks(
                "PUT /file",
                &[&lots[..1], &lots[1..100_000], &lots[100_000..]],
            ),
        ] {
            let answer = ask(&mut stream, &request).await?;
            assert_eq!(answer.status, 200, "{door:?}");
            assert!(answer.head.contains(&got(lots.as_bytes())), "{door:?}");
        }
        assert_eq!(taken(&seen).len(), 2);

        // The site is told about a request that is slow to come,
        for (end, status) in [("hello", 200), ("script>alert(1)</script>", 403)] {
            let request = browse("POST /slow", "", &format!("q=<{end}"));
            let (start, rest) = request.split_at(request.len() - end.len());
            stream.write_all(start.as_bytes()).await?;
            stream.flush().await?;
            bench
                .wait_for(|| async { Ok(seen.lock().unwrap().len() == 1) })
                .await?;
            assert_eq!(taken(&seen), ["POST /slow HTTP/1.1"]);
            // but does not have it all before the WAF does.
            assert_eq!(ask(&mut stream, rest).await?.status, status, "{door:?}");
        }
        assert!(closes(&mut stream).await);

        // Whoever waits for a word of the site gets it.
        let mut stream = bench.knock(ITALY, door, SHOP).await?;
        let request = browse("POST /big", "Expect: 100-continue\r\n", SCRIPT);
        let (head, body) = request.split_at(request.len() - SCRIPT.len());
        stream.write_all(head.as_bytes()).await?;
        stream.flush().await?;
        let mut word = [0; 25];
        stream.read_exact(&mut word).await?;
        assert_eq!(&word, b"HTTP/1.1 100 Continue\r\n\r\n");
        assert_eq!(ask(&mut stream, body).await?.status, 403, "{door:?}");
        assert_eq!(taken(&seen).len(), 1);
    }
    Ok(())
}

/// The visitor, and not the proxy it comes through, is looked up in the lists;
/// `except` leaves out who may do as it likes.
#[tokio::test]
async fn the_waf_knows_who_is_asking() -> Result<()> {
    let rules = "waf:
  core: block
  ip-reputation: block
  except: [7.7.7.0/24]
paths:
  - { path: /open, waf: { ip-reputation: disabled } }
  - { path: /hooks, waf: { except: [any] } }";
    let files = [
        ("vhosts/shop.yml", rules),
        (
            "reputation/attackers.txt",
            "# from somewhere\n5.6.7.8\n7.7.7.7\n",
        ),
    ];
    let bench = Bench::start_with(&files, |setup| {
        let config = setup.vhost.as_mut().expect("a vhost server");
        config.trusted_proxies = serde_json::from_value(serde_json::json!([HOME])).unwrap();
    })
    .await?;
    let seen = bench.vhost("shop").await?;
    let mut allowed = 0;
    for (from, ip, line, status) in [
        (HOME, "5.6.7.8", "GET /", 403),
        (HOME, "5.6.7.8", "GET /open", 200),
        (HOME, "5.6.7.9", "GET /", 200),
        (HOME, "5.6.7.9", "GET /open?q=<script>", 403),
        (HOME, "7.7.7.7", "GET /", 200),
        (HOME, "7.7.7.7", "GET /?q=<script>", 200),
        (HOME, "5.6.7.8", "GET /hooks/1?q=<script>", 200),
        // The strictest reading of a path counts.
        (HOME, "5.6.7.8", "GET /hooks/..;/x", 403),
        // Not a proxy: what it says is not believed.
        (ITALY, "5.6.7.8", "GET /", 200),
        (ITALY, "7.7.7.7", "GET /?q=<script>", 403),
    ] {
        let mut stream = bench.knock(from, Door::Http, SHOP).await?;
        let request = browse(line, &format!("X-Forwarded-For: {ip}\r\n"), "");
        let answer = ask(&mut stream, &request).await?;
        assert_eq!(answer.status, status, "{from} {ip} {line}");
        allowed += usize::from(status == 200);
    }
    assert_eq!(taken(&seen).len(), allowed);
    let events = bench.events("text=AWSManagedIPReputationList").await?;
    let mut refused: Vec<_> = events
        .iter()
        .filter_map(|one| Some((one["ip"].as_str()?, one["request"].as_str()?)))
        .collect();
    refused.sort();
    let expected = [("5.6.7.8", "GET /"), ("5.6.7.8", "GET /hooks/..;/x")];
    assert_eq!(refused, expected);
    Ok(())
}

/// The frames of a WebSocket are not requests.
#[tokio::test]
async fn the_waf_does_not_look_into_a_websocket() -> Result<()> {
    let bench = Bench::start(&[("vhosts/chat.yml", WAF)]).await?;
    bench.vhost("chat").await?;
    let request = |path: &str| {
        let agent = "\r\nUser-Agent: x\r\n\r\n";
        upgrade(CHAT, path).replace("\r\n\r\n", agent)
    };
    for door in DOORS {
        let mut stream = bench.knock(ITALY, door, CHAT).await?;
        let refused = ask(&mut stream, &request("/?q=<script>")).await?;
        assert_eq!(refused.status, 403, "{door:?}");
        let mut stream = bench.knock(ITALY, door, CHAT).await?;
        assert_eq!(ask(&mut stream, &request("/")).await?.status, 101);
        stream.write_all(SCRIPT.as_bytes()).await?;
        stream.flush().await?;
        let mut back = vec![0; SCRIPT.len()];
        stream.read_exact(&mut back).await?;
        assert_eq!(back, SCRIPT.as_bytes(), "{door:?}");
    }
    Ok(())
}

// ─── Public ports ────────────────────────────────────────────────────────────

#[tokio::test]
async fn a_port_lets_in_only_who_its_file_allows() -> Result<()> {
    let (guarded, free) = (free_port().await?, free_port().await?);
    let file = format!("ports/{guarded}.yml");
    let bench = Bench::start(&[(&file, "allow: [country:IT]")]).await?;
    let service = echo_service().await?;
    for port in [guarded, free] {
        tokio::spawn(bench.client(service, port).await?.listen());
        web::wait_port(port, true).await;
    }

    let mut italian = connect(ITALY, guarded).await?;
    assert!(echoes(&mut italian).await);
    let mut french = connect(FRANCE, guarded).await?;
    assert!(closes(&mut french).await && !echoes(&mut french).await);
    let mut french = connect(FRANCE, free).await?;
    assert!(echoes(&mut french).await);
    let event = bench.event(&format!("text={FRANCE}")).await?;
    assert_eq!(event["name"], guarded.to_string());
    assert_eq!(event["rule"], "not in allow");

    // Who is in stays in only as long as the file says so.
    bench.edit(&file, "allow: [country:FR]").await?;
    assert!(closes(&mut italian).await);
    assert!(echoes(&mut french).await);
    let mut french = connect(FRANCE, guarded).await?;
    assert!(echoes(&mut french).await);
    bench.edit("ports/_default.yml", "deny: [any]").await?;
    assert!(echoes(&mut french).await, "it has a file of its own");
    bench.remove(&file).await?;
    assert!(closes(&mut french).await, "and now it is like the others");
    Ok(())
}

/// Rules are written for one service: another one that asks for any port must
/// not end up behind them.
#[tokio::test]
async fn a_port_with_its_own_file_is_given_only_to_who_asks_for_it() -> Result<()> {
    let first = loop {
        let port = free_port().await?;
        if free_port().await? == port + 1 && free_port().await? == port + 2 {
            break port;
        }
    };
    let (one, two) = (
        format!("ports/{first}.yml"),
        format!("ports/{}.yaml", first + 1),
    );
    let files = [(&*one, "allow: [any]"), (&*two, "allow: [any]")];
    let bench = Bench::start_with(&files, |setup| setup.range = first..=first + 2).await?;
    let service = echo_service().await?;
    let any = bench.client(service, 0).await?;
    assert_eq!(any.remote_port(), first + 2);
    assert!(bench.client(service, 0).await.is_err(), "no other is free");
    assert_eq!(bench.client(service, first).await?.remote_port(), first);
    Ok(())
}

const PATHS: &str = "allow: [country:IT]
paths:
  - { path: /admin, allow: [country:US], status: 404 }
  - { path: /webhook, allow: [any] }";

/// With `paths` a port takes HTTP only, and every request is judged.
#[tokio::test]
async fn a_port_with_paths_is_judged_request_by_request() -> Result<()> {
    let port = free_port().await?;
    let file = format!("ports/{port}.yml");
    let bench = Bench::start(&[(&file, PATHS)]).await?;
    let seen = bench.site_on(port).await?;
    // Whatever the host: a port has no name.
    let request = |path: &str| get("203.0.113.7:3500", path);
    for (from, path, status) in [
        (ITALY, "/", 200),
        (ITALY, "/admin", 404),
        (ITALY, "/x/../%61dmin/users", 404),
        (AMERICA, "/admin", 200),
        (AMERICA, "/", 403),
        (FRANCE, "/webhook/1", 200),
        (FRANCE, "/", 403),
        (ITALY, "http://elsewhere.example/admin", 404),
        (ITALY, "http://elsewhere.example/", 200),
    ] {
        let mut stream = connect(from, port).await?;
        let answer = ask(&mut stream, &request(path)).await?;
        assert_eq!(answer.status, status, "{from} {path}");
        if status != 200 {
            assert!(closes(&mut stream).await, "{from} {path}");
        }
    }
    taken(&seen);

    // On an open connection, one after the other or all together.
    let mut stream = connect(ITALY, port).await?;
    for _ in 0..3 {
        assert_eq!(ask(&mut stream, &request("/")).await?.status, 200);
    }
    let body = "x".repeat(300_000);
    let post = format!(
        "POST /form HTTP/1.1\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    let answer = ask(&mut stream, &post).await?;
    assert!(answer.head.contains(&got(body.as_bytes())), "{answer:?}");
    let two = request("/last") + &request("/admin");
    assert_eq!(ask(&mut stream, &two).await?.status, 200);
    assert_eq!(answer_of(&mut stream).await?, 404);
    assert!(closes(&mut stream).await);
    let paths = ["/", "/", "/", "/form", "/last"];
    let reached: Vec<_> = taken(&seen);
    let reached: Vec<_> = reached.iter().filter_map(|l| l.split(' ').nth(1)).collect();
    assert_eq!(reached, paths);

    // Empty lines before a request are no part of it, the first one included.
    for blank in ["\r\n", "\n", "\r\n\r\n", "\n\n\r\n"] {
        let mut stream = connect(ITALY, port).await?;
        let spaced = |path: &str| blank.to_string() + &request(path);
        assert_eq!(ask(&mut stream, &spaced("/admin")).await?.status, 404);
        let mut stream = connect(ITALY, port).await?;
        for _ in 0..2 {
            assert_eq!(ask(&mut stream, &spaced("/")).await?.status, 200);
        }
        assert_eq!(ask(&mut stream, &spaced("/admin")).await?.status, 404);
        assert_eq!(taken(&seen).len(), 2, "{blank:?}");
    }

    // A WebSocket is a request, and then anything.
    let mut stream = connect(ITALY, port).await?;
    assert_eq!(ask(&mut stream, &upgrade("a", "/ws")).await?.status, 101);
    assert!(echoes(&mut stream).await);
    let mut other = connect(ITALY, port).await?;
    assert_eq!(ask(&mut other, &upgrade("a", "/admin")).await?.status, 404);

    // What is not HTTP has no path to be judged by.
    for said in [
        &b"\x16\x03\x01\x02\0\x01\0"[..],
        b"\0\0\0\x08",
        b"EHLO there\r\n",
    ] {
        let mut stream = connect(ITALY, port).await?;
        stream.write_all(said).await?;
        assert!(closes(&mut stream).await, "{said:?}");
    }
    let rows = bench.events("text=HTTP+requests+only").await?;
    assert_eq!(rows.len(), 1, "{rows:#?}");
    assert_eq!(rows[0]["count"], 3);
    assert_eq!(rows[0]["request"], "not HTTP");
    let event = bench.event(&format!("text={FRANCE}")).await?;
    assert_eq!(event["request"], "GET /");
    assert_eq!(event["rule"], "not in allow");

    // The WebSocket goes on for as long as its address may ask for `/ws`.
    bench.edit(&file, &PATHS.replace("IT", "FR")).await?;
    assert!(closes(&mut stream).await);
    Ok(())
}

async fn answer_of(stream: &mut (impl Wire + ?Sized)) -> Result<u16> {
    Ok(answer(stream).await?.status)
}

/// The same when bore undoes the TLS of the port: what it then finds is HTTP.
#[tokio::test]
async fn a_port_with_tls_is_judged_by_what_is_inside() -> Result<()> {
    let port = free_port().await?;
    let bench = Bench::start_with(&[(&format!("ports/{port}.yml"), PATHS)], |setup| {
        let vhost = setup.vhost.as_ref().expect("a vhost server");
        let files = (vhost.cert_file.clone(), vhost.key_file.clone());
        setup.server = Box::new(|server| {
            let (certificate, key) = (files.0.unwrap(), files.1.unwrap());
            server.set_tls_files(certificate, key).unwrap();
        });
    })
    .await?;
    let (service, seen) = site().await?;
    let server = format!("https://{HOME}:{}", bench.control);
    let options = bore_cli::shared::TunnelOptions {
        https: true,
        ..Default::default()
    };
    let client = Client::new(HOME, service, &server, port, None, true, options, None).await?;
    tokio::spawn(client.listen());
    web::wait_port(port, true).await;
    for (path, status) in [("/", 200), ("/admin", 404)] {
        let mut stream = bench.tls(connect(ITALY, port).await?, SHOP).await?;
        let answer = ask(&mut stream, &get(SHOP, path)).await?;
        assert_eq!(answer.status, status, "{path}");
    }
    assert_eq!(taken(&seen).len(), 1);
    Ok(())
}

/// `mode: monitor` breaks nothing, not even what is not HTTP.
#[tokio::test]
async fn a_port_that_is_only_watched_carries_anything() -> Result<()> {
    let (web, raw) = (free_port().await?, free_port().await?);
    let rules = format!("mode: monitor\n{PATHS}");
    let files = [web, raw].map(|port| format!("ports/{port}.yml"));
    let bench = Bench::start(&[(&files[0], &rules), (&files[1], &rules)]).await?;
    let seen = bench.site_on(web).await?;
    let echo = echo_service().await?;
    tokio::spawn(bench.client(echo, raw).await?.listen());
    web::wait_port(raw, true).await;

    let mut stream = connect(FRANCE, web).await?;
    for path in ["/", "/admin"] {
        assert_eq!(ask(&mut stream, &get("a", path)).await?.status, 200);
    }
    // Two lengths: refused where it matters which one is right.
    let odd = "GET /odd HTTP/1.1\r\nContent-Length: 0\r\nContent-Length: 0\r\n\r\n";
    assert_eq!(ask(&mut stream, odd).await?.status, 200);
    assert_eq!(taken(&seen).len(), 3);
    for rule in ["not in allow", "/admin"] {
        let query = format!("outcome=would-block&kind=port&name={web}");
        let rows = bench.events(&query).await?;
        let found = rows
            .iter()
            .any(|row| row["rule"].as_str().unwrap_or("").contains(rule));
        assert!(found, "{rule}: {rows:#?}");
    }

    let mut stream = connect(ITALY, raw).await?;
    stream.write_all(b"\x16\x03\x01 not HTTP").await?;
    let mut back = [0; 12];
    stream.read_exact(&mut back).await?;
    assert_eq!(&back, b"\x16\x03\x01 not HTTP");
    assert!(echoes(&mut stream).await);
    let rows = bench.events(&format!("name={raw}")).await?;
    assert_eq!(rows[0]["outcome"], "would-block", "{rows:#?}");

    // Once the rules are for real, it has to go.
    bench.edit(&files[1], PATHS).await?;
    assert!(closes(&mut stream).await);
    Ok(())
}

/// A connection that nobody can say what it asks for does not outlive the day
/// when that matters.
#[tokio::test]
async fn a_port_that_gets_paths_closes_what_it_cannot_judge() -> Result<()> {
    let port = free_port().await?;
    let file = format!("ports/{port}.yml");
    let bench = Bench::start(&[(&file, "allow: [country:IT]")]).await?;
    let service = echo_service().await?;
    tokio::spawn(bench.client(service, port).await?.listen());
    web::wait_port(port, true).await;
    let mut stream = connect(ITALY, port).await?;
    assert!(echoes(&mut stream).await);
    bench.edit(&file, PATHS).await?;
    assert!(closes(&mut stream).await);
    Ok(())
}

/// The direct path of `--udp` is one more way to the same provider.
#[cfg(feature = "udp")]
#[tokio::test]
async fn a_port_with_paths_is_judged_on_the_direct_path_too() -> Result<()> {
    let (port, quic) = (free_port().await?, free_port().await?);
    let bench = Bench::start_with(&[(&format!("ports/{port}.yml"), PATHS)], |setup| {
        setup.server = Box::new(move |server| {
            server.set_udp(true);
            server.set_vhost_quic_port(quic);
        });
    })
    .await?;
    let (service, seen) = site().await?;
    let server = format!("{HOME}:{}", bench.control);
    let options = bore_cli::shared::TunnelOptions {
        udp: true,
        ..Default::default()
    };
    let client = Client::new(HOME, service, &server, port, None, false, options, None).await?;
    tokio::spawn(client.listen());
    let direct = || async {
        let mut stream = connect(ITALY, port).await?;
        assert_eq!(ask(&mut stream, &get("a", "/")).await?.status, 200);
        assert_eq!(ask(&mut stream, &get("a", "/admin")).await?.status, 404);
        let tunnels = bench.api("tunnels").await?;
        let row = tunnels.as_array().and_then(|rows| rows.first());
        Ok(row.context("a tunnel")?["current_path"] == "direct")
    };
    web::wait_port(port, true).await;
    bench.wait_for(direct).await?;
    assert!(taken(&seen).iter().all(|line| line == "GET / HTTP/1.1"));
    Ok(())
}

// ─── Limits and bans ─────────────────────────────────────────────────────────

/// Past the limit the answer is `429`, with how long to wait.
#[tokio::test]
async fn a_vhost_takes_as_many_requests_as_its_file_says() -> Result<()> {
    let rules = "rate-limit: { requests: 5, per: 1h, except: [country:US] }
paths:
  - { path: /login, rate-limit: { requests: 2, per: 1h } }";
    let bench = Bench::start(&[("vhosts/shop.yml", rules)]).await?;
    let seen = bench.vhost("shop").await?;
    let mut stream = bench.knock(ITALY, Door::Https, SHOP).await?;
    for (path, status) in [("/login", 200), ("/login", 200), ("/", 200)] {
        assert_eq!(ask(&mut stream, &get(SHOP, path)).await?.status, status);
    }
    let refused = ask(&mut stream, &get(SHOP, "/login")).await?;
    assert_eq!(refused.status, 429);
    assert!(
        refused.head.contains("\r\nRetry-After: 1800\r\n"),
        "{refused:?}"
    );
    assert!(closes(&mut stream).await);
    // Refused requests are not counted; every door counts for the same limit.
    for (from, door, path, status) in [
        (ITALY, Door::Http, "/", 200),
        (ITALY, Door::Control, "/", 200),
        (ITALY, Door::Https, "/", 429),
        (ITALY, Door::Http, "/login", 429),
        (FRANCE, Door::Http, "/login", 200),
        (AMERICA, Door::Http, "/login", 200),
        (AMERICA, Door::Http, "/login", 200),
        (AMERICA, Door::Http, "/login", 429),
    ] {
        let got = bench.status(from, door, "shop", path).await?;
        assert_eq!(got, status, "{from} {door:?} {path}");
    }
    for _ in 0..10 {
        assert_eq!(bench.status(AMERICA, Door::Http, "shop", "/").await?, 200);
    }
    assert_eq!(taken(&seen).len(), 18);
    let event = bench.event(&format!("text={AMERICA}")).await?;
    assert_eq!(event["rule"], "/login rate-limit 2 per 1h", "{event}");

    // A file that is read again counts from the beginning.
    bench
        .edit("vhosts/shop.yml", &format!("{rules}\n# again"))
        .await?;
    assert_eq!(
        bench.status(ITALY, Door::Http, "shop", "/login").await?,
        200
    );
    Ok(())
}

/// Where there are no requests, connections are counted.
#[tokio::test]
async fn a_port_takes_as_many_connections_as_its_file_says() -> Result<()> {
    let port = free_port().await?;
    let rules = "rate-limit: { requests: 2, per: 1h }\nban: { after: 3, within: 1m, for: 1h }";
    let bench = Bench::start(&[(&format!("ports/{port}.yml"), rules)]).await?;
    let service = echo_service().await?;
    tokio::spawn(bench.client(service, port).await?.listen());
    web::wait_port(port, true).await;
    let mut open = Vec::new();
    for _ in 0..2 {
        let mut stream = connect(ITALY, port).await?;
        assert!(echoes(&mut stream).await);
        open.push(stream);
    }
    for _ in 0..4 {
        assert!(closes(&mut connect(ITALY, port).await?).await);
    }
    // Who is in stays in.
    assert!(echoes(&mut open[0]).await);
    assert!(echoes(&mut connect(FRANCE, port).await?).await);
    let rows = bench.events(&format!("text={ITALY}")).await?;
    let mut rules: Vec<_> = rows.iter().filter_map(|row| row["rule"].as_str()).collect();
    rules.sort();
    assert_eq!(rules, ["ban for 1h after 3 in 1m", "rate-limit 2 per 1h"]);
    Ok(())
}

/// Who is refused too often is out, whatever it asks for then.
#[tokio::test]
async fn an_attacker_is_banned() -> Result<()> {
    let rules = "status: 404
waf: { core: { action: block, rules: { NoUserAgent_HEADER: disabled } } }
paths: [{ path: /private, deny: [any] }]
ban: { after: 3, within: 1m, for: 1h, except: [country:US] }";
    let bench = Bench::start(&[("vhosts/shop.yml", rules)]).await?;
    let seen = bench.vhost("shop").await?;
    let attacks = ["/?q=<script>", "/private", "/?f=../../etc/passwd"];
    for from in [ITALY, AMERICA] {
        for path in attacks {
            assert_eq!(bench.status(from, Door::Http, "shop", path).await?, 404);
        }
    }
    taken(&seen);
    for door in DOORS {
        assert_eq!(bench.status(ITALY, door, "shop", "/").await?, 404);
        assert_eq!(bench.status(AMERICA, door, "shop", "/").await?, 200);
        assert_eq!(bench.status(FRANCE, door, "shop", "/").await?, 200);
    }
    assert_eq!(taken(&seen).len(), 6);
    let event = bench.event("text=ban&name=shop").await?;
    assert_eq!(event["ip"], ITALY);
    assert_eq!(event["rule"], "ban for 1h after 3 in 1m");

    let summary = bench.api("firewall/summary").await?;
    let bans = summary["bans"].as_array().context("bans")?;
    assert_eq!(bans.len(), 1, "{summary}");
    assert_eq!(bans[0]["source"], ITALY);
    assert_eq!(bans[0]["country"], "IT");
    assert_eq!(bans[0]["target"]["name"], "shop");
    assert!((3500..=3600).contains(&bans[0]["left"].as_u64().unwrap_or(0)));
    let check = format!("firewall/check?kind=vhost&name=shop&ip={ITALY}&path=/");
    let check = bench.api(&check).await?;
    assert_eq!(check["verdict"], "refused");
    assert_eq!(check["rule"], "ban for 1h after 3 in 1m");

    // It is let back in with an edit, or by time.
    bench
        .edit("vhosts/shop.yml", &rules.replace("1h", "1s"))
        .await?;
    assert_eq!(bench.status(ITALY, Door::Http, "shop", "/").await?, 200);
    for path in attacks {
        assert_eq!(bench.status(ITALY, Door::Http, "shop", path).await?, 404);
    }
    let out = bench.status(ITALY, Door::Http, "shop", "/").await?;
    assert!(out == 404 || out == 200, "a second may have passed: {out}");
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    assert_eq!(bench.status(ITALY, Door::Http, "shop", "/").await?, 200);
    Ok(())
}

/// `mode: monitor` counts as it would, and refuses nobody.
#[tokio::test]
async fn limits_and_bans_can_be_tried_first() -> Result<()> {
    let rules = "mode: monitor
rate-limit: { requests: 1, per: 1h }
ban: { after: 2, within: 1m, for: 1h }";
    let bench = Bench::start(&[("vhosts/shop.yml", rules)]).await?;
    bench.vhost("shop").await?;
    for _ in 0..5 {
        assert_eq!(bench.status(ITALY, Door::Http, "shop", "/").await?, 200);
    }
    for (rule, count) in [("rate-limit 1 per 1h", 2), ("ban for 1h after 2 in 1m", 2)] {
        let rows = bench.events("outcome=would-block").await?;
        let row = rows.iter().find(|row| row["rule"] == rule);
        assert_eq!(
            row.with_context(|| format!("{rows:#?}"))?["count"],
            count,
            "{rule}"
        );
    }
    let summary = bench.api("firewall/summary").await?;
    assert_eq!(summary["bans"][0]["monitoring"], true, "{summary}");
    Ok(())
}

/// A password that is not the right one is one more reason for a ban.
#[tokio::test]
async fn guessing_passwords_leads_to_a_ban() -> Result<()> {
    let ban = "ban: { after: 3, within: 1m, for: 1h, except: [127.0.0.1] }";
    let files = [
        ("admin.yml", ban),
        ("control.yml", "ban: { after: 2, within: 1m, for: 1h }"),
    ];
    let bench = Bench::start_with(&files, |setup| {
        setup.secret = Some("right");
    })
    .await?;
    let login = |token: &'static str| {
        let bench = &bench;
        async move {
            let mut stream = connect(ITALY, bench.control).await?;
            let request = format!(
                "GET /admin/api/v1/summary HTTP/1.1\r\nHost: a\r\n{token}Connection: close\r\n\r\n"
            );
            anyhow::Ok(ask(&mut stream, &request).await?.status)
        }
    };
    let right = "Authorization: Bearer firewall-test-token\r\n";
    // The page asks before it has a token.
    for _ in 0..5 {
        assert_eq!(login("").await?, 401);
    }
    assert_eq!(login("Authorization: Bearer wrong\r\n").await?, 401);
    assert_eq!(login("X-Admin-Token: wrong\r\n").await?, 401);
    assert_eq!(login(right).await?, 200);
    assert_eq!(login("Authorization: Bearer wrong\r\n").await?, 401);
    assert_eq!(login(right).await?, 403, "it is out");
    let event = bench.event("kind=admin&outcome=counted").await?;
    assert_eq!(
        (&event["rule"], &event["count"]),
        (&"failed login".into(), &3.into())
    );

    // bore clients, which all come from here.
    let service = echo_service().await?;
    let server = format!("{HOME}:{}", bench.control);
    let expose = |secret: &'static str| {
        let (server, options) = (server.clone(), Default::default());
        async move {
            Client::new(
                HOME,
                service,
                &server,
                0,
                Some(secret),
                false,
                options,
                None,
            )
            .await
        }
    };
    failure(expose("wrong").await)?;
    drop(expose("right").await?);
    failure(expose("wrong").await)?;
    failure(expose("right").await)?;
    let event = bench.event("kind=control&outcome=counted").await?;
    assert_eq!(event["request"], "bore client", "{event}");
    assert_eq!(event["count"], 2);
    Ok(())
}

// ─── bore clients ────────────────────────────────────────────────────────────

/// `control.yml` is about who uses bore, not about who visits a site that is
/// served on the same port.
#[tokio::test]
async fn control_decides_who_may_use_bore() -> Result<()> {
    let bench = Bench::start(&[]).await?;
    bench.vhost("shop").await?;
    let service = echo_service().await?;
    let client = bench.client(service, 0).await?;
    let port = client.remote_port();
    let client = tokio::spawn(client.listen());
    let mut visitor = connect(HOME, port).await?;
    assert!(echoes(&mut visitor).await);

    bench.edit("control.yml", "deny: [127.0.0.1]").await?;
    // Everything the client had is gone with it.
    assert!(closes(&mut visitor).await);
    let ended = tokio::time::timeout(PATIENCE, client).await;
    assert!(ended.is_ok(), "the client knows that it was cut");
    web::wait_port(port, false).await;
    assert!(bench.client(service, 0).await.is_err());
    let event = bench.event("kind=control&outcome=blocked").await?;
    assert_eq!(event["rule"], "deny 127.0.0.1");
    assert_eq!(event["request"], "bore client");
    // The site had its client from the same address.
    assert_eq!(bench.status(ITALY, Door::Http, "shop", "/").await?, 502);

    bench.edit("control.yml", "allow: [127.0.0.0/16]").await?;
    bench.vhost("shop").await?;
    for from in [HOME, FRANCE] {
        let status = bench.status(from, Door::Control, "shop", "/").await?;
        assert_eq!(status, 200, "a visitor is not a client");
    }
    tokio::spawn(bench.client(service, 0).await?.listen());
    // From elsewhere, the connection is closed before anything is said.
    let mut stranger = connect(FRANCE, bench.control).await?;
    stranger.write_all(&[0; 12]).await?;
    let mut said = Vec::new();
    let _ = stranger.read_to_end(&mut said).await;
    assert!(said.is_empty(), "{said:?}");
    Ok(())
}

/// Before restricting it for real, the operator sees who would be cut off, and
/// from what.
#[tokio::test]
async fn control_in_monitor_tells_what_each_client_does() -> Result<()> {
    let rules = "mode: monitor\nallow: [country:IT]";
    let bench = Bench::start(&[("control.yml", rules)]).await?;
    let service = echo_service().await?;
    let port = free_port().await?;
    tokio::spawn(bench.client(service, port).await?.listen());
    bench.vhost("shop").await?;
    let provider = secret_provider(&bench, "db", service).await?;
    tokio::spawn(provider.listen());
    tokio::spawn(secret_proxy(&bench, "db").await?.listen());
    // Nobody offers this one.
    let _none = secret_proxy(&bench, "none").await;

    let mut seen: Vec<String> = Vec::new();
    for event in bench.events("kind=control").await? {
        assert_eq!(event["outcome"], "would-block");
        assert_eq!(event["ip"], HOME);
        seen.push(event["request"].as_str().context("request")?.to_string());
    }
    seen.sort();
    let local = format!("bore local, port {port}");
    let expected = [
        &*local,
        "bore local, secret 'db'",
        "bore proxy, secret 'db'",
        "bore proxy, secret 'none'",
        "bore vhost, 'shop'",
    ];
    assert_eq!(seen, expected);
    Ok(())
}

async fn secret_provider(bench: &Bench, id: &str, service: u16) -> Result<Client> {
    let server = format!("{HOME}:{}", bench.control);
    let gather = GatherOptions::from_flags(false, false);
    let meta = Default::default();
    Client::new_secret_provider(
        HOME, service, &server, id, None, false, false, None, gather, 0, 0, 64, 1, meta, None,
    )
    .await
}

async fn secret_proxy(bench: &Bench, id: &str) -> Result<Proxy> {
    let server = format!("{HOME}:{}", bench.control);
    let gather = GatherOptions::from_flags(false, false);
    let here = format!("{HOME}:0").parse()?;
    Proxy::new(
        &server, here, id, None, false, false, None, gather, 0, 0, 1, None, false,
    )
    .await
}

/// A secret tunnel asks who comes to use it, not who offers it.
#[tokio::test]
async fn a_secret_tunnel_lets_in_only_who_its_file_allows() -> Result<()> {
    let bench = Bench::start(&[
        ("secret/db.yml", "deny: [127.0.0.1]"),
        ("secret/_default.yml", "allow: [127.0.0.1]"),
    ])
    .await?;
    let service = echo_service().await?;
    for id in ["db", "DB"] {
        let provider = secret_provider(&bench, id, service).await?;
        tokio::spawn(provider.listen());
    }
    let refused = failure(secret_proxy(&bench, "db").await)?;
    assert!(
        refused.contains("the firewall of this server does not let you reach 'db'"),
        "{refused}"
    );
    let event = bench.event("kind=secret").await?;
    assert_eq!(event["name"], "db");
    assert_eq!(event["request"], "bore proxy");

    // Names of secret tunnels are told apart by case.
    let proxy = secret_proxy(&bench, "DB").await?;
    let port = proxy.local_addr()?.port();
    let proxy = tokio::spawn(proxy.listen());
    let mut stream = connect(HOME, port).await?;
    assert!(echoes(&mut stream).await);
    bench.edit("secret/_default.yml", "deny: [any]").await?;
    assert!(closes(&mut stream).await);
    let ended = tokio::time::timeout(PATIENCE, proxy).await;
    assert!(ended.is_ok(), "the proxy knows that it was cut");
    assert!(secret_proxy(&bench, "DB").await.is_err());

    bench.edit("secret/db.yml", "allow: [127.0.0.1]").await?;
    let port = {
        let proxy = secret_proxy(&bench, "db").await?;
        let port = proxy.local_addr()?.port();
        tokio::spawn(proxy.listen());
        port
    };
    assert!(echoes(&mut connect(HOME, port).await?).await);
    Ok(())
}

#[cfg(feature = "vpn")]
#[tokio::test]
async fn a_vpn_lets_in_only_who_its_file_allows() -> Result<()> {
    use bore_cli::mux;
    use bore_cli::shared::{ClientMessage, Delimited, ServerMessage, VpnAddrRequest};

    async fn say(from: &str, port: u16, what: ClientMessage) -> Result<Delimited<mux::Stream>> {
        let (opener, acceptor) = mux::client(connect(from, port).await?);
        let mut control = Delimited::new(opener.open().await?);
        control.send(what).await?;
        tokio::spawn(async move {
            // Kept for as long as the connection lives.
            let _keep = (opener, acceptor);
            tokio::time::sleep(PATIENCE * 2).await;
        });
        Ok(control)
    }
    let offer = || ClientMessage::HelloVpn {
        options: None,
        quic_cert: None,
        max_clients: 0,
        id: "lab".to_string(),
        advertised: vec![],
        addr: VpnAddrRequest::Pool,
        notes: None,
        carriers: 1,
        relay_only: true,
        pin_mtu: false,
        mtu: None,
        forward_accept: false,
        nat_masquerade: false,
        route_policy: None,
        nat_udp_preferred_port: 0,
        ctrl_heartbeat_ms: 0,
        client_version: String::new(),
    };
    let join = || ClientMessage::ConnectVpn {
        options: None,
        id: "lab".to_string(),
        advertised: vec![],
        addr: VpnAddrRequest::Pool,
        notes: None,
        carriers: 1,
        relay_only: true,
        pin_mtu: false,
        mtu: None,
        forward_accept: false,
        nat_masquerade: false,
        route_policy: None,
        nat_udp_preferred_port: 0,
        ctrl_heartbeat_ms: 0,
        client_version: String::new(),
    };
    let setup = |setup: &mut Setup| {
        setup.server = Box::new(|server| {
            server.set_vpn(true);
            server
                .set_vpn_pool("10.99.0.0/24".parse().unwrap())
                .unwrap();
        });
    };
    let files = [("vpn/lab.yml", "allow: [country:IT]")];
    let bench = Bench::start_with(&files, setup).await?;
    // Who offers a VPN is not asked about.
    let mut listener = say(FRANCE, bench.control, offer()).await?;
    let mut stranger = say(FRANCE, bench.control, join()).await?;
    match stranger.recv_timeout().await? {
        Some(ServerMessage::VpnError(why)) => assert!(why.contains("firewall"), "{why}"),
        other => panic!("{other:?}"),
    }
    let event = bench.event("kind=vpn").await?;
    assert_eq!(event["request"], "bore vpn connect");
    let mut friend = say(ITALY, bench.control, join()).await?;
    for end in [&mut friend, &mut listener] {
        let paired = end.recv_timeout().await?;
        assert!(
            matches!(paired, Some(ServerMessage::VpnReady { .. })),
            "{paired:?}"
        );
    }

    bench.edit("vpn/lab.yml", "allow: [country:US]").await?;
    let cut = async { while let Ok(Some(_)) = friend.recv::<ServerMessage>().await {} };
    let ended = tokio::time::timeout(PATIENCE, cut).await;
    assert!(ended.is_ok(), "the link is cut");
    Ok(())
}

// ─── What bore itself serves ─────────────────────────────────────────────────

/// With and without vhosts, which are looked up first on that port.
#[tokio::test]
async fn the_dashboard_can_be_kept_for_a_few() -> Result<()> {
    let files = [("admin.yml", "allow: [127.0.0.1, country:IT]\nstatus: 404")];
    for with_vhosts in [true, false] {
        let bench = Bench::start_with(&files, |setup| {
            setup.vhost.take_if(|_| !with_vhosts);
        })
        .await?;
        for (from, status) in [(HOME, 200), (ITALY, 200), (FRANCE, 404)] {
            let answer = bench.api_from(from, "summary").await?;
            assert_eq!(answer.status, status, "{from}: {answer:?}");
        }
        for path in ["/admin/status", "/", "/admin/assets/app.js"] {
            let mut stream = connect(FRANCE, bench.control).await?;
            let answer = ask(&mut stream, &get("dashboard", path)).await?;
            assert_eq!((answer.status, &*answer.body), (404, ""), "{path}");
        }
        let event = bench.event("kind=admin&text=summary").await?;
        assert_eq!(event["request"], "GET /admin/api/v1/summary");
        assert_eq!(event["name"], "");
        // bore clients come in by the same port and are not visitors.
        assert!(bench.client(1, 0).await.is_ok());
    }
    Ok(())
}

#[tokio::test]
async fn the_fast_link_can_be_kept_for_a_few() -> Result<()> {
    use bore_cli::fast_link::{resolve_server_config, FastLinkServerArgs};
    const FAST: &str = "fast.bore.local";
    let files = [("fastlink.yml", "allow: [country:IT]")];
    let bench = Bench::start_with(&files, |setup| {
        setup.server = Box::new(|server| {
            let args = FastLinkServerArgs {
                enabled: true,
                vhost: Some(FAST.to_string()),
                auth: Some("user:password".to_string()),
                wait_timeout_secs: 60,
                max_active: 4,
            };
            let domain = server.vhost_base_domain();
            let resolved = resolve_server_config(&args, domain.as_deref()).unwrap();
            server.set_fast_link(resolved.config.unwrap()).unwrap();
        });
    })
    .await?;
    let put = format!(
        "PUT /big.bin HTTP/1.1\r\nHost: {FAST}\r\nContent-Length: 1000000000\r\n\
         Authorization: Basic dXNlcjpwYXNzd29yZA==\r\n\r\n"
    );
    for door in DOORS {
        let mut stream = bench.knock(FRANCE, door, FAST).await?;
        assert_eq!(ask(&mut stream, &put).await?.status, 403, "{door:?}");
        assert_eq!(taken_by(&bench, FRANCE).await?["request"], "PUT /big.bin");
    }

    // A transfer in progress ends when its rules change, for whom they change.
    let mut upload = bench.knock(ITALY, Door::Https, FAST).await?;
    upload.write_all(put.as_bytes()).await?;
    let mut text = String::new();
    let link = loop {
        text.push(upload.read_u8().await? as char);
        let link = text.lines().find(|line| line.starts_with("https://"));
        if let (Some(link), true) = (link, text.ends_with('\n')) {
            break link.to_string();
        }
    };
    let path = link.split(FAST).nth(1).context("a path")?;
    let path = &path[path.find('/').context("a path")?..];
    let mut refused = bench.knock(FRANCE, Door::Https, FAST).await?;
    assert_eq!(ask(&mut refused, &get(FAST, path)).await?.status, 403);
    let mut download = bench.knock("127.1.0.2", Door::Https, FAST).await?;
    download.write_all(get(FAST, path).as_bytes()).await?;
    let mut start = [0; 12];
    download.read_exact(&mut start).await?;
    assert_eq!(&start, b"HTTP/1.1 200");
    tokio::spawn(async move {
        while upload.write_all(&[0; 1000]).await.is_ok() {
            let _ = upload.flush().await;
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    });
    bench.edit("fastlink.yml", "allow: [127.1.0.1]").await?;
    assert!(closes(&mut download).await);
    let event = bench.event("kind=fastlink&outcome=closed").await?;
    assert_eq!(event["ip"], "127.1.0.2");
    Ok(())
}

async fn taken_by(bench: &Bench, ip: &str) -> Result<serde_json::Value> {
    bench.event(&format!("text={ip}")).await
}

#[tokio::test]
async fn the_web_transfer_can_be_kept_for_a_few() -> Result<()> {
    let port = free_port().await?;
    let files = [("webtransfer.yml", "allow: [country:IT]")];
    let bench = Bench::start_with(&files, |setup| {
        setup.server = Box::new(move |server| {
            let mut args = web::enabled_args();
            args.base_url = Some(format!("http://127.0.0.1:{port}/"));
            let config = bore_cli::web_transfer::resolve_server_config(&args, false, port);
            server.set_web_transfer(config.unwrap().unwrap()).unwrap();
        });
    })
    .await?;
    let host = format!("127.0.0.1:{port}");
    for path in ["/transfer/", "/transfer/assets/app.js"] {
        for (from, status) in [(ITALY, 200), (FRANCE, 403), (HOME, 403)] {
            let mut stream = connect(from, bench.control).await?;
            let answer = ask(&mut stream, &get(&host, path)).await?;
            assert_eq!(answer.status, status, "{from} {path}");
        }
    }
    let events = bench.events("kind=webtransfer&text=app.js").await?;
    assert_eq!(events.len(), 2, "one for each address: {events:#?}");
    // The dashboard, on the same port, has its own rules: none.
    assert_eq!(bench.api_from(FRANCE, "summary").await?.status, 200);
    Ok(())
}

/// What the firewall knows is for who has the token, like the rest.
#[tokio::test]
async fn the_dashboard_tells_about_the_firewall() -> Result<()> {
    let files = [
        ("vhosts/shop.yml", "allow: [country:IT]"),
        ("ports/_default.yml", "mode: monitor\ndeny: [any]"),
    ];
    let bench = Bench::start(&files).await?;
    bench.vhost("shop").await?;
    let service = echo_service().await?;
    tokio::spawn(bench.client(service, 0).await?.listen());
    tokio::spawn(secret_provider(&bench, "db", service).await?.listen());
    assert_eq!(bench.status(FRANCE, Door::Http, "shop", "/a").await?, 403);

    let row = |rows: serde_json::Value| rows[0].clone();
    let shop = row(bench.api("vhost").await?);
    assert_eq!(shop["firewall"], "vhosts/shop.yml");
    assert_eq!(shop["firewall_state"], "active");
    let port = row(bench.api("tunnels").await?);
    assert_eq!(port["firewall"], "ports/_default.yml");
    assert_eq!(port["firewall_state"], "monitoring");
    let secret = row(bench.api("secret").await?);
    assert_eq!(secret["secret_id"], "db");
    assert!(secret.get("firewall").is_none(), "{secret}");

    for file in bench.api("firewall").await?["files"].as_array().unwrap() {
        assert_eq!(file["in_use"], true, "{file}");
    }
    let summary = bench.api("firewall/summary?hours=1").await?;
    assert_eq!(summary["totals"]["blocked"], 1);
    assert_eq!(summary["ips"][0]["what"], FRANCE);
    let check = format!("firewall/check?kind=vhost&name=shop&ip={FRANCE}&path=/");
    assert_eq!(bench.api(&check).await?["verdict"], "refused");

    for (path, status) in [
        ("firewall/check?kind=vhost", 400),
        ("firewall/events?hours=x", 400),
        ("firewall/rules", 404),
        ("firewalls", 404),
    ] {
        assert_eq!(bench.api_from(HOME, path).await?.status, status, "{path}");
    }
    for path in ["firewall", "firewall/events", "firewall/summary"] {
        let mut stream = connect(HOME, bench.control).await?;
        let request = get("dashboard", &format!("/admin/api/v1/{path}"));
        assert_eq!(ask(&mut stream, &request).await?.status, 401, "{path}");
    }
    Ok(())
}

/// Everything that comes is counted once, whichever door it takes and whatever
/// rules it meets: that is what the refusals are compared with.
#[tokio::test]
async fn everything_that_comes_is_counted() -> Result<()> {
    let shop = "# ours\n\
                mode: monitor\n\
                deny: [country:FR]\n\
                waf:\n\
                \x20 core: {action: block, rules: {NoUserAgent_HEADER: disabled}}\n\
                \x20 known-bad-inputs: block\n";
    let files = [
        ("vhosts/shop.yml", shop),
        ("vhosts/_default.yml", "allow: [country:IT]"),
        ("ports/_default.yml", "allow: [country:IT]"),
    ];
    let bench = Bench::start(&files).await?;
    let seen = bench.vhost("shop").await?;
    bench.vhost("blog").await?;
    for door in DOORS {
        // Three requests on one connection, each of them counted.
        let mut stream = bench.knock(ITALY, door, SHOP).await?;
        for path in ["/", "/WEB-INF/x.log"] {
            let answer = ask(&mut stream, &get(SHOP, path)).await?;
            assert_eq!(answer.status, 200, "{door:?} {path}");
        }
        // Its head and its body both meet rules: still one request.
        let body = "x=../../../etc/passwd";
        let form = format!(
            "POST /WEB-INF/x HTTP/1.1\r\nHost: {SHOP}\r\nUser-Agent: a\r\n\
             Content-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        assert_eq!(ask(&mut stream, &form).await?.status, 200, "{door:?}");
        assert_eq!(bench.status(FRANCE, door, "shop", "/").await?, 200);
        assert_eq!(bench.status(FRANCE, door, "blog", "/").await?, 403);
    }
    assert_eq!(taken(&seen).len(), 4 * DOORS.len());
    let doors = DOORS.len() as u64;

    let vhosts = bench.api("firewall/vhosts?hours=1").await?;
    let of = |name: &str| {
        let all = vhosts["components"].as_array().unwrap().iter();
        all.clone().find(|one| one["name"] == name).cloned()
    };
    let (shop_line, blog) = (of("shop").unwrap(), of("blog").unwrap());
    assert_eq!(shop_line["came"], 4 * doors);
    assert_eq!(shop_line["refused"], 3 * doors);
    assert_eq!(shop_line["visitors"], 2);
    assert_eq!(shop_line["here"], true);
    assert_eq!(blog["file"], "vhosts/_default.yml");
    assert_eq!(blog["own_file"], false);
    assert_eq!(blog["refused"], doors);

    let detail = bench
        .api("firewall/detail?kind=vhost&name=shop&hours=1")
        .await?;
    assert_eq!(detail["came"], 4 * doors);
    assert_eq!(detail["refused"], 3 * doors);
    assert_eq!(detail["file"]["text"], shop);
    assert_eq!(detail["provider"]["subdomain"], "shop");
    let of_body = "kind=vhost&name=shop&text=GenericLFI_BODY";
    assert_eq!(bench.event(of_body).await?["count"], doors);
    // A site that is not there now can be asked about too.
    let gone = bench.api("firewall/detail?kind=vhost&name=gone").await?;
    assert_eq!(gone["file"]["file"], "vhosts/_default.yml");
    assert!(gone.get("provider").is_none(), "{gone}");
    assert_eq!(
        bench.api_from(HOME, "firewall/detail").await?.status,
        400,
        "which one?"
    );

    // Connections, where nobody tells requests apart.
    let echo = echo_service().await?;
    let client = bench.client(echo, 0).await?;
    let port = client.remote_port();
    tokio::spawn(client.listen());
    assert!(echoes(&mut connect(ITALY, port).await?).await);
    assert!(closes(&mut connect(FRANCE, port).await?).await);
    let detail = bench
        .api(&format!("firewall/detail?kind=port&name={port}"))
        .await?;
    assert_eq!(
        (&detail["came"], &detail["refused"]),
        (&2.into(), &1.into())
    );

    let rules = bench.api("firewall").await?;
    let files = rules["files"].as_array().unwrap().iter();
    let protects: Vec<_> = files.filter_map(|file| file.get("protects")).collect();
    let port = port.to_string();
    assert_eq!(
        protects,
        [&serde_json::json!(["blog"]), &serde_json::json!([port])]
    );
    Ok(())
}

#[tokio::test]
async fn a_server_without_a_firewall_says_so() -> Result<()> {
    let bench = Bench::start_with(&[], |setup| setup.firewall = false).await?;
    bench.vhost("shop").await?;
    for path in [
        "firewall",
        "firewall/events",
        "firewall/summary",
        "firewall/history",
        "firewall/vhosts",
        "firewall/detail",
    ] {
        let view = bench.api(path).await?;
        assert_eq!(view, serde_json::json!({ "enabled": false }), "{path}");
    }
    let rows = bench.api("vhost").await?;
    assert!(rows[0].get("firewall").is_none(), "{rows}");
    Ok(())
}

// ─── The files ───────────────────────────────────────────────────────────────

#[tokio::test]
async fn a_server_does_not_start_without_the_directory_it_is_told() -> Result<()> {
    let missing = tempfile::tempdir()?.path().join("firewall");
    let started = Firewall::start(FirewallConfig {
        dir: missing.clone(),
        data: None,
        log: None,
    });
    let why = failure(started.await)?;
    assert!(why.contains("--firewall-dir"), "{why}");
    assert!(why.contains(&missing.display().to_string()), "{why}");
    Ok(())
}

/// A mistake must not open a door that was closed, nor close one that was open.
#[tokio::test]
async fn a_mistake_in_a_file_changes_nothing_and_is_shown() -> Result<()> {
    let files = [
        ("vhosts/shop.yml", "allow: [country:IT]"),
        ("vhosts/chat.yml", "alow: [country:IT]"),
    ];
    let bench = Bench::start(&files).await?;
    bench.vhost("shop").await?;
    bench.vhost("chat").await?;
    bench.vhost("free").await?;
    // This one has never been right: nobody enters.
    assert_eq!(bench.status(ITALY, Door::Http, "chat", "/").await?, 403);
    let file = bench.find_file("vhosts/chat.yml").await?;
    assert_eq!(file["state"], "closed");
    let error = file["error"].as_str().context("error")?;
    assert!(
        error.contains("line 1") && error.contains("allow"),
        "{error}"
    );

    bench.edit("vhosts/shop.yml", "allow: [country:XX]").await?;
    let file = bench.find_file("vhosts/shop.yml").await?;
    assert_eq!(file["state"], "outdated");
    assert_eq!(file["rules"]["allow"][0], "country:IT", "still in force");
    assert_eq!(bench.status(ITALY, Door::Http, "shop", "/").await?, 200);
    assert_eq!(bench.status(FRANCE, Door::Http, "shop", "/").await?, 403);
    assert_eq!(bench.status(FRANCE, Door::Http, "free", "/").await?, 200);

    bench.edit("vhosts/shop.yml", "allow: [country:FR]").await?;
    let file = bench.find_file("vhosts/shop.yml").await?;
    assert_eq!(
        (&file["state"], &file["error"]),
        (&"active".into(), &serde_json::Value::Null)
    );
    assert_eq!(bench.status(FRANCE, Door::Http, "shop", "/").await?, 200);
    Ok(())
}

/// What was blocked is not forgotten with a restart, when there is a log.
#[tokio::test]
async fn the_log_brings_events_back_after_a_restart() -> Result<()> {
    let logs = tempfile::tempdir()?;
    let dir = logs.path().to_path_buf();
    let files = [("vhosts/shop.yml", "deny: [country:FR]")];
    let bench = Bench::start_with(&files, |setup| setup.log = Some(dir.clone())).await?;
    bench.vhost("shop").await?;
    for _ in 0..3 {
        assert_eq!(bench.status(FRANCE, Door::Http, "shop", "/a").await?, 403);
    }
    let log = dir.join("firewall.log");
    let written = || async { Ok(std::fs::read_to_string(&log).is_ok_and(|t| t.contains(FRANCE))) };
    bench.wait_for(written).await?;

    let again = Bench::start_with(&[], |setup| setup.log = Some(dir.clone())).await?;
    let event = again.event("name=shop").await?;
    assert_eq!(event["request"], "GET /a");
    assert_eq!(event["count"], 3);
    Ok(())
}

/// `docker stop`: what came in the last minute is there when the server is back.
#[cfg(unix)]
#[tokio::test]
async fn a_server_that_is_told_to_stop_writes_what_it_knows() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (rules, log) = (dir.path().join("rules"), dir.path().join("log"));
    std::fs::create_dir(&rules)?;
    std::fs::write(rules.join("admin.yml"), "mode: monitor\ndeny: [any]\n")?;
    for came in [3, 6] {
        let port = free_port().await?;
        let mut server = std::process::Command::new(env!("CARGO_BIN_EXE_bore"))
            .args(["server", "--bind-addr", HOME, "--bind-tunnels", HOME])
            .args(["--control-port", &port.to_string()])
            .args(["--admin-token", "a-token-that-is-long-enough-for-bore"])
            .arg("--firewall-dir")
            .arg(&rules)
            .arg("--firewall-log")
            .arg(&log)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()?;
        web::wait_port(port, true).await;
        for _ in 0..3 {
            let mut stream = connect(HOME, port).await?;
            let answer = ask(&mut stream, &get("dashboard", "/admin/status")).await?;
            assert_eq!(answer.status, 200);
        }
        let told = std::process::Command::new("kill")
            .args(["-TERM", &server.id().to_string()])
            .status()?;
        assert!(told.success());
        let ended = tokio::task::spawn_blocking(move || server.wait()).await??;
        assert!(ended.success(), "{ended}");

        let saved = std::fs::read(log.join("traffic.json"))?;
        let saved: serde_json::Value = serde_json::from_slice(&saved)?;
        let admin = &saved["components"][0];
        assert_eq!(admin["kind"], "admin", "{saved}");
        assert_eq!(admin["visitors"][HOME]["came"], came, "{saved}");
        assert_eq!(admin["visitors"][HOME]["refused"], came, "{saved}");
        let events = std::fs::read_to_string(log.join("firewall.log"))?;
        assert!(events.contains("would-block"), "{events}");
    }
    Ok(())
}
