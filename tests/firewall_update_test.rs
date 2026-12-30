//! `bore firewall update`, from web servers that behave and from others.

use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result};
use bore_cli::firewall::update::{update, Sources};
use flate2::{write::GzEncoder, Compression};
use tempfile::TempDir;
use time::{Date, OffsetDateTime};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

#[path = "support/mmdb.rs"]
mod mmdb;

const COUNTRIES: &str = "country.mmdb";
const ATTACKERS: &str = "reputation/attackers.txt";
const SCANNERS: &str = "reputation/scanners.txt";
const HOUR: Duration = Duration::from_secs(3600);

/// A web server: what it answers to each path, whole, and what it was asked.
#[derive(Clone, Default)]
struct Web {
    pages: Arc<Mutex<HashMap<String, Vec<u8>>>>,
    asked: Arc<Mutex<Vec<String>>>,
    port: u16,
}

impl Web {
    async fn start() -> Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let web = Web {
            port,
            ..Web::default()
        };
        let server = web.clone();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut head = Vec::new();
                while !head.ends_with(b"\r\n\r\n") {
                    let Ok(byte) = stream.read_u8().await else {
                        break;
                    };
                    head.push(byte);
                }
                let head = String::from_utf8_lossy(&head).into_owned();
                let path = head.split(' ').nth(1).unwrap_or("").to_string();
                assert!(
                    head.contains(&format!("host: 127.0.0.1:{port}\r\n")),
                    "{head}"
                );
                let answer = server.pages.lock().unwrap().get(&path).cloned();
                server.asked.lock().unwrap().push(path);
                let missing = || response("404 Not Found", b"no");
                let _ = stream.write_all(&answer.unwrap_or_else(missing)).await;
            }
        });
        Ok(web)
    }

    fn says(&self, path: &str, answer: Vec<u8>) {
        self.pages.lock().unwrap().insert(path.into(), answer);
    }

    fn has(&self, path: &str, body: &[u8]) {
        self.says(path, response("200 OK", body));
    }

    fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.port)
    }

    /// The paths asked for since the last time.
    fn asked(&self) -> Vec<String> {
        let mut asked = std::mem::take(&mut *self.asked.lock().unwrap());
        asked.sort();
        asked
    }

    fn sources(&self) -> Sources {
        Sources {
            countries: self.url("/countries-{month}.gz"),
            attackers: vec![self.url("/attackers"), self.url("/drop")],
            scanners: vec![self.url("/scanners")],
            pause: Duration::from_millis(1),
        }
    }
}

fn response(status: &str, body: &[u8]) -> Vec<u8> {
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Length: {}\r\n\r\n",
        body.len()
    );
    [head.as_bytes(), body].concat()
}

fn gzip(bytes: &[u8]) -> Vec<u8> {
    let mut archive = GzEncoder::new(Vec::new(), Compression::fast());
    archive.write_all(bytes).expect("in memory");
    archive.finish().expect("in memory")
}

fn today() -> Date {
    OffsetDateTime::now_utc().date()
}

/// A day of the month before.
fn last_month() -> Date {
    today().replace_day(1).unwrap().previous_day().unwrap()
}

fn page_of(date: Date) -> String {
    format!(
        "/countries-{}-{:02}.gz",
        date.year(),
        u8::from(date.month())
    )
}

fn countries(kind: &str, made: Date, country: &str) -> Vec<u8> {
    let made = made.midnight().assume_utc().unix_timestamp() as u64;
    mmdb::build(kind, made, &[("5.6.0.0", 16, country, "EU")])
}

/// Everything is where it should be.
async fn web() -> Result<Web> {
    let web = Web::start().await?;
    let db = countries("DBIP-Country-Lite", today().replace_day(1)?, "IT");
    web.has(&page_of(today()), &gzip(&db));
    web.has("/attackers", b"# a list\n5.6.7.8\n9.9.9.9\t7\n10.0.0.1\n");
    web.has(
        "/drop",
        b"{\"cidr\":\"5.6.0.0/16\",\"sblid\":\"SBL1\"}\n{\"type\":\"metadata\"}\n",
    );
    web.has("/scanners", b"7.7.7.7 # scanner.example\n9.9.9.9\n");
    Ok(web)
}

/// Update, and tell what is said of each file.
async fn told(dir: &TempDir, sources: &Sources) -> Result<HashMap<String, String>> {
    let updated = update(dir.path(), sources).await?.into_iter();
    let updated = updated.map(|(file, what)| {
        let what = what.unwrap_or_else(|err| format!("NOT UPDATED: {err:#}"));
        (file, what)
    });
    // Nothing is left behind.
    for folder in [dir.path().to_path_buf(), dir.path().join("reputation")] {
        for entry in fs::read_dir(folder).into_iter().flatten() {
            let name = entry?.file_name().to_string_lossy().into_owned();
            assert!(!name.starts_with('.'), "{name}");
        }
    }
    Ok(updated.collect())
}

fn age(file: &Path, by: Duration) -> Result<()> {
    let file = fs::File::options().write(true).open(file)?;
    Ok(file.set_modified(SystemTime::now() - by)?)
}

#[tokio::test]
async fn everything_is_downloaded_where_the_server_looks() -> Result<()> {
    let (web, dir) = (web().await?, tempfile::tempdir()?);
    let told = told(&dir, &web.sources()).await?;
    let first = today().replace_day(1)?;
    assert_eq!(told[COUNTRIES], format!("DBIP-Country-Lite, of {first}"));
    let attackers = &told[ATTACKERS];
    assert!(
        attackers.starts_with("3 networks from http://"),
        "{attackers}"
    );
    assert!(told[SCANNERS].starts_with("2 networks from http://"));

    let written = fs::read(dir.path().join(COUNTRIES))?;
    assert_eq!(written, countries("DBIP-Country-Lite", first, "IT"));
    let written = fs::read_to_string(dir.path().join(ATTACKERS))?;
    let (comments, lines): (Vec<_>, Vec<_>) = written.lines().partition(|l| l.starts_with('#'));
    assert_eq!(
        lines,
        ["5.6.0.0/16", "5.6.7.8", "9.9.9.9"],
        "home is left out"
    );
    assert_eq!(comments.len(), 3, "{comments:?}");
    assert!(comments[0].contains(&today().to_string()));

    // A second time there is nothing to do, and nobody is bothered.
    web.asked();
    let again = self::told(&dir, &web.sources()).await?;
    assert_eq!(again[COUNTRIES], format!("the latest already, of {first}"));
    assert_eq!(again[ATTACKERS], "3 networks, less than an hour old");
    assert!(web.asked().is_empty());

    // Later, the lists are asked for again.
    age(&dir.path().join(SCANNERS), HOUR)?;
    web.has("/scanners", b"7.7.7.7\n8.8.8.8\n9.9.9.9\n");
    let later = self::told(&dir, &web.sources()).await?;
    assert!(later[SCANNERS].starts_with("3 networks from"));
    assert_eq!(web.asked(), ["/scanners"]);
    Ok(())
}

/// On the first of the month the new one may not be there yet.
#[tokio::test]
async fn the_countries_of_last_month_will_do() -> Result<()> {
    let (web, dir) = (web().await?, tempfile::tempdir()?);
    let old = countries("DBIP-Country-Lite", last_month(), "FR");
    web.says(&page_of(today()), response("404 Not Found", b""));
    web.has(&page_of(last_month()), &gzip(&old));
    let first = told(&dir, &web.sources()).await?;
    assert_eq!(
        first[COUNTRIES],
        format!("DBIP-Country-Lite, of {}", last_month())
    );
    assert_eq!(fs::read(dir.path().join(COUNTRIES))?, old);

    web.asked();
    let again = told(&dir, &web.sources()).await?;
    assert_eq!(
        again[COUNTRIES],
        format!("the latest already, of {}", last_month())
    );
    assert_eq!(web.asked(), [page_of(today())]);

    // Then it comes out.
    let new = countries("DBIP-Country-Lite", today().replace_day(1)?, "IT");
    web.has(&page_of(today()), &new);
    told(&dir, &web.sources()).await?;
    assert_eq!(
        fs::read(dir.path().join(COUNTRIES))?,
        new,
        "not packed, this time"
    );

    web.says(&page_of(today()), response("410 Gone", b""));
    web.says(&page_of(last_month()), response("404 Not Found", b""));
    fs::remove_file(dir.path().join(COUNTRIES))?;
    let nothing = told(&dir, &web.sources()).await?;
    assert!(nothing[COUNTRIES].starts_with("NOT UPDATED: http://"));
    assert!(nothing[COUNTRIES].ends_with(".gz is not there"));
    Ok(())
}

/// What cannot be used never takes the place of what can.
#[tokio::test]
async fn a_bad_download_changes_nothing() -> Result<()> {
    let web = web().await?;
    let good = gzip(&countries("DBIP-Country-Lite", today(), "IT"));
    let cut = &good[..good.len() / 2];
    let short = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", good.len());
    let city = countries("Some-ASN", today(), "IT");
    for (answer, why) in [
        (
            response("200 OK", b"<html>Sorry</html>"),
            "not a country database",
        ),
        (response("200 OK", cut), "/countries-"),
        (response("200 OK", &gzip(&city)), "it says it is 'Some-ASN'"),
        ([short.as_bytes(), cut].concat(), "cannot download"),
        (
            response("503 Service Unavailable", b""),
            "the answer is 503",
        ),
        (response("403 Forbidden", b""), "the answer is 403"),
        (b"SSH-2.0-OpenSSH\r\n".to_vec(), "cannot download"),
        (Vec::new(), "cannot download"),
    ] {
        let dir = tempfile::tempdir()?;
        let old = countries("DBIP-Country-Lite", last_month(), "FR");
        fs::write(dir.path().join(COUNTRIES), &old)?;
        web.says(&page_of(today()), answer);
        let told = told(&dir, &web.sources()).await?;
        let said = &told[COUNTRIES];
        assert!(
            said.starts_with("NOT UPDATED") && said.contains(why),
            "{said}"
        );
        assert_eq!(fs::read(dir.path().join(COUNTRIES))?, old, "{why}");
        assert!(
            told[ATTACKERS].starts_with("3 networks"),
            "the others are not involved"
        );
    }

    // A list made of more than one needs them all.
    for (answer, why) in [
        (
            response("200 OK", b"<html>\n<body>\n"),
            "not a list of addresses",
        ),
        (response("404 Not Found", b""), "/drop is not there"),
        (response("429 Too Many Requests", b""), "the answer is 429"),
    ] {
        let dir = tempfile::tempdir()?;
        web.says("/drop", answer);
        let told = told(&dir, &web.sources()).await?;
        assert!(told[ATTACKERS].contains(why), "{}", told[ATTACKERS]);
        assert!(!dir.path().join(ATTACKERS).exists());
        assert!(dir.path().join(SCANNERS).exists());
    }
    Ok(())
}

#[tokio::test]
async fn who_does_not_answer_is_asked_again() -> Result<()> {
    let (web, dir) = (web().await?, tempfile::tempdir()?);
    let mut sources = web.sources();
    sources.pause = Duration::from_millis(400);
    web.says("/scanners", response("500 Internal Server Error", b""));
    let (told, ()) = tokio::join!(told(&dir, &sources), async {
        tokio::time::sleep(Duration::from_millis(200)).await;
        web.has("/scanners", b"7.7.7.7\n");
    });
    assert!(told?[SCANNERS].starts_with("1 networks from"));
    let asked = web.asked();
    let times = asked.iter().filter(|path| *path == "/scanners").count();
    assert_eq!(times, 2, "{asked:?}");

    // Nobody listens there: it gives up.
    let port = TcpListener::bind("127.0.0.1:0").await?.local_addr()?.port();
    sources.pause = Duration::from_millis(1);
    sources.scanners = vec![format!("http://127.0.0.1:{port}/")];
    fs::remove_file(dir.path().join(SCANNERS))?;
    let told = self::told(&dir, &sources).await?;
    assert!(
        told[SCANNERS].contains("cannot download"),
        "{}",
        told[SCANNERS]
    );
    Ok(())
}

#[tokio::test]
async fn a_file_that_was_moved_is_followed() -> Result<()> {
    let (web, dir) = (web().await?, tempfile::tempdir()?);
    let moved = |to: &str| {
        let head = format!("HTTP/1.1 302 Found\r\nLocation: {to}\r\nContent-Length: 0\r\n\r\n");
        head.into_bytes()
    };
    web.says("/scanners", moved("/a/b?x=1"));
    web.says("/a/b?x=1", moved(&web.url("/a/c")));
    web.says("/a/c", moved("d"));
    web.has("/a/d", b"7.7.7.7\n");
    let told = told(&dir, &web.sources()).await?;
    assert!(
        told[SCANNERS].starts_with("1 networks"),
        "{}",
        told[SCANNERS]
    );

    for (to, why) in [("/scanners", "moved too many times"), ("ftp://a/b", "")] {
        fs::remove_file(dir.path().join(SCANNERS)).ok();
        web.says("/scanners", moved(to));
        let told = self::told(&dir, &web.sources()).await?;
        let said = &told[SCANNERS];
        assert!(
            said.starts_with("NOT UPDATED") && said.contains(why),
            "{said}"
        );
    }
    Ok(())
}

/// What the administrator chose is worth more.
#[tokio::test]
async fn the_files_of_others_are_not_touched() -> Result<()> {
    let (web, dir) = (web().await?, tempfile::tempdir()?);
    let mine = countries("GeoLite2-Country", last_month(), "FR");
    fs::write(dir.path().join(COUNTRIES), &mine)?;
    fs::create_dir(dir.path().join("reputation"))?;
    let lists = "# mine\n1.1.1.1\n";
    fs::write(dir.path().join(ATTACKERS), lists)?;
    fs::write(dir.path().join(SCANNERS), "# nobody, on purpose\n")?;
    age(&dir.path().join(ATTACKERS), 48 * HOUR)?;
    let told = told(&dir, &web.sources()).await?;
    assert_eq!(
        told[COUNTRIES],
        "not touched, because it is a GeoLite2-Country"
    );
    for file in [ATTACKERS, SCANNERS] {
        assert_eq!(
            told[file],
            "not touched, because it was not written by this command"
        );
    }
    assert!(web.asked().is_empty());
    assert_eq!(fs::read(dir.path().join(COUNTRIES))?, mine);
    assert_eq!(fs::read_to_string(dir.path().join(ATTACKERS))?, lists);

    // One that is damaged is nobody's.
    fs::write(dir.path().join(COUNTRIES), &mine[..mine.len() / 2])?;
    fs::write(dir.path().join(ATTACKERS), "")?;
    let told = self::told(&dir, &web.sources()).await?;
    assert!(told[COUNTRIES].starts_with("DBIP-Country-Lite"));
    assert!(told[ATTACKERS].starts_with("3 networks"));
    Ok(())
}

#[tokio::test]
async fn a_list_that_has_lost_nearly_everything_is_not_believed() -> Result<()> {
    let (web, dir) = (web().await?, tempfile::tempdir()?);
    let many: String = (0..200).map(|n| format!("7.7.7.{n}\n")).collect();
    web.has("/scanners", many.as_bytes());
    told(&dir, &web.sources()).await?;
    let file = dir.path().join(SCANNERS);
    let before = fs::read(&file)?;

    age(&file, 2 * HOUR)?;
    web.has("/scanners", b"7.7.7.7\n");
    let told = told(&dir, &web.sources()).await?;
    let said = &told[SCANNERS];
    assert!(
        said.contains("only 1 networks, and there were 200"),
        "{said}"
    );
    assert_eq!(fs::read(&file)?, before);

    fs::remove_file(&file)?;
    let told = self::told(&dir, &web.sources()).await?;
    assert!(told[SCANNERS].starts_with("1 networks"));
    Ok(())
}

/// For scripts: 0 when all is well.
#[test]
fn the_exit_status_says_how_it_went() -> Result<()> {
    let dir = tempfile::tempdir()?;
    fs::create_dir(dir.path().join("vhosts"))?;
    let file = dir.path().join("vhosts/shop.yml");
    let run = |args: &[&str]| -> Result<(Option<i32>, String)> {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_bore"))
            .arg("firewall")
            .args(args)
            .env("BORE_FIREWALL_DIR", dir.path())
            .env_remove("BORE_FIREWALL_DATA")
            .output()?;
        let said = [output.stdout, output.stderr].concat();
        Ok((output.status.code(), String::from_utf8(said)?))
    };
    fs::write(&file, "deny: [1.2.3.4]")?;
    for (args, status, said) in [
        (&["check"][..], 0, "vhosts/shop.yml: valid"),
        (
            &["check", "--vhost", "shop", "--ip", "1.2.3.5"],
            0,
            "allowed",
        ),
        (
            &["check", "--vhost", "shop", "--ip", "1.2.3.4"],
            1,
            "REFUSED with 403",
        ),
        (&["check", "/nowhere"], 1, "cannot read /nowhere"),
        (&["update", "/nowhere"], 1, "/nowhere is not a directory"),
        (&["rules"], 0, "Log4JRCE_BODY"),
        (&["check", "--vhost", "shop"], 2, "--ip <ADDR>"),
    ] {
        let (code, text) = run(args)?;
        assert_eq!(code, Some(status), "{args:?}\n{text}");
        assert!(text.contains(said), "{args:?}\n{text}");
    }
    fs::write(&file, "denny: [1.2.3.4]")?;
    let (code, text) = run(&["check"])?;
    assert_eq!(code, Some(1));
    assert!(text.contains("NOT VALID: line 1"), "{text}");
    Ok(())
}

#[tokio::test]
async fn a_directory_that_is_not_there_is_an_error() -> Result<()> {
    let (web, dir) = (web().await?, tempfile::tempdir()?);
    let missing = dir.path().join("firewall");
    let err = update(&missing, &web.sources()).await.err();
    let err = err.context("it went on")?.to_string();
    assert!(err.ends_with("firewall is not a directory"), "{err}");
    assert!(web.asked().is_empty());
    Ok(())
}
