//! `bore firewall update`: downloads the data that the rules refer to, from who
//! makes it.
//!
//! A file is only replaced by a good one, and in one step: a server that uses
//! the directory never sees half of it, and needs no restart. What the
//! administrator put there is never touched.

use std::ffi::OsString;
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{anyhow, bail, ensure, Context, Result};
use bytes::Bytes;
use http_body_util::{BodyExt, Empty, Limited};
use hyper::header::{HOST, LOCATION, USER_AGENT};
use hyper::{Request, StatusCode};
use hyper_util::rt::TokioIo;
use time::{Date, Month, OffsetDateTime};
use tokio::net::{lookup_host, TcpStream};
use tokio::time::{sleep, timeout};
use tokio_rustls::rustls::pki_types::ServerName;
use tokio_rustls::TlsConnector;
use url::{Position, Url};

use super::geo::CountryDb;
use super::store::{networks_in, COUNTRY_DB, MAX_DATA, REPUTATION_FOLDER};
use crate::mux::LinkStream;

/// Where the files are from.
#[derive(Clone, Debug)]
pub struct Sources {
    /// In which `{month}` stands for the year and the month, as in `2026-12`.
    pub countries: String,
    /// Lists of addresses, as text or as the JSON of Spamhaus, put together.
    pub attackers: Vec<String>,
    /// As above.
    pub scanners: Vec<String>,
    /// How long to wait before asking again, when something goes wrong.
    pub pause: Duration,
}

const DB_IP: &str = "https://download.db-ip.com/free/dbip-country-lite-{month}.mmdb.gz";
const IPSUM: &str = "https://raw.githubusercontent.com/stamparm/ipsum/master/levels/3.txt";
const DROP: [&str; 2] = [
    "https://www.spamhaus.org/drop/drop_v4.json",
    "https://www.spamhaus.org/drop/drop_v6.json",
];
const MALTRAIL: &str =
    "https://raw.githubusercontent.com/stamparm/maltrail/master/data/mass_scanner.txt";

/// What is written in a file about who it is from.
const CREDITS: [(&str, &str); 3] = [
    (
        "/stamparm/ipsum/",
        "IPsum, addresses that at least 3 blacklists have; The Unlicense",
    ),
    (
        "www.spamhaus.org/drop/",
        "Spamhaus DROP, (c) The Spamhaus Project SLU; https://www.spamhaus.org/drop/terms/",
    ),
    (
        "/stamparm/maltrail/",
        "Maltrail, mass scanners, (c) Maltrail developers; The MIT License",
    ),
];

/// How a list written here starts.
const MARK: &str = "# Written by `bore firewall update`";

/// Spamhaus does not want to be asked more often.
pub(super) const REST: Duration = Duration::from_secs(3600);

impl Sources {
    /// All of them or, for data to pass on to others, only those that the
    /// licenses allow: Spamhaus DROP is for who downloads it.
    pub fn new(to_share: bool) -> Self {
        let mut attackers = vec![IPSUM.to_string()];
        if !to_share {
            attackers.extend(DROP.map(str::to_string));
        }
        Sources {
            countries: DB_IP.to_string(),
            attackers,
            scanners: vec![MALTRAIL.to_string()],
            pause: Duration::from_secs(3),
        }
    }
}

/// What happened to a file, and its name. When it could not be updated, the one
/// that was there is still there.
pub type Updated = (String, Result<String>);

/// Download into `dir` what is not there yet or is old.
pub async fn update(dir: &Path, sources: &Sources) -> Result<Vec<Updated>> {
    ensure!(dir.is_dir(), "{} is not a directory", dir.display());
    let web = Web {
        tls: TlsConnector::from(crate::transport::web_client_config()?),
        pause: sources.pause,
    };
    let attackers = format!("{REPUTATION_FOLDER}/attackers.txt");
    let scanners = format!("{REPUTATION_FOLDER}/scanners.txt");
    let (first, second, third) = tokio::join!(
        countries(&web, dir.join(COUNTRY_DB), &sources.countries),
        addresses(&web, dir.join(&attackers), &sources.attackers),
        addresses(&web, dir.join(&scanners), &sources.scanners),
    );
    Ok(vec![
        (COUNTRY_DB.to_string(), first),
        (attackers, second),
        (scanners, third),
    ])
}

async fn countries(web: &Web, file: PathBuf, source: &str) -> Result<String> {
    let known = fs::read(&file).ok();
    let known = known.and_then(|bytes| CountryDb::new(bytes).ok());
    if let Some(known) = &known {
        let kind = known.kind();
        if !kind.starts_with("DBIP") {
            return Ok(format!("not touched, because it is a {kind}"));
        }
    }
    let known = known.map(|known| made(&known)).transpose()?;
    let mut url = String::new();
    // The one of this month comes out during its first day.
    for (year, month) in months(OffsetDateTime::now_utc().date()) {
        if let Some(known) = known.filter(|made| (made.year(), made.month()) == (year, month)) {
            return Ok(format!("the latest already, of {known}"));
        }
        let name = format!("{year}-{:02}", u8::from(month));
        url = source.replace("{month}", &name);
        if let Some(bytes) = web.get(&url).await? {
            let bytes = unpacked(bytes).with_context(|| url.clone())?;
            let countries = CountryDb::new(bytes.clone()).map_err(|why| anyhow!("{url}: {why}"))?;
            write(&file, &bytes)?;
            return Ok(format!("{}, of {}", countries.kind(), made(&countries)?));
        }
    }
    bail!("{url} is not there")
}

fn made(countries: &CountryDb) -> Result<Date> {
    let seconds = i64::try_from(countries.built())?;
    Ok(OffsetDateTime::from_unix_timestamp(seconds)?.date())
}

/// This month and the one before.
fn months(today: Date) -> [(i32, Month); 2] {
    let (year, month) = (today.year(), today.month());
    let last_year = i32::from(month == Month::January);
    [(year, month), (year - last_year, month.previous())]
}

fn unpacked(bytes: Vec<u8>) -> Result<Vec<u8>> {
    if !bytes.starts_with(&[0x1f, 0x8b]) {
        return Ok(bytes);
    }
    let mut unpacked = Vec::new();
    let archive = flate2::read::GzDecoder::new(&bytes[..]);
    archive.take(MAX_DATA + 1).read_to_end(&mut unpacked)?;
    ensure!(unpacked.len() as u64 <= MAX_DATA, "the file is too large");
    Ok(unpacked)
}

async fn addresses(web: &Web, file: PathBuf, urls: &[String]) -> Result<String> {
    let known = fs::read(&file).unwrap_or_default();
    if !known.is_empty() && !known.starts_with(MARK.as_bytes()) {
        return Ok("not touched, because it was not written by this command".to_string());
    }
    let known = networks_in(&known).map_or(0, |networks| networks.len());
    let age = fs::metadata(&file).and_then(|file| file.modified()).ok();
    let age = age.and_then(|modified| modified.elapsed().ok());
    if known > 0 && age.is_some_and(|age| age < REST) {
        return Ok(format!("{known} networks, less than an hour old"));
    }

    let today = OffsetDateTime::now_utc().date();
    let mut header = format!("{MARK} on {today}, that will replace it.\n");
    let (mut lines, mut makers) = (Vec::new(), Vec::new());
    for url in urls {
        let bytes = web.get(url).await?;
        let bytes = bytes.with_context(|| format!("{url} is not there"))?;
        let networks = networks_in(&bytes).map_err(|why| anyhow!("{url}: {why}"))?;
        let credits = CREDITS.iter().find(|(part, _)| url.contains(part));
        let credits = credits.map_or(url.as_str(), |(_, credits)| credits);
        header.push_str(&format!("# {} from {credits}\n", networks.len()));
        makers.push(credits.split(',').next().unwrap_or(credits));
        lines.extend(networks.iter().map(ToString::to_string));
    }
    makers.dedup();
    lines.sort();
    lines.dedup();
    // Whoever makes a list may make a mistake. An old one is worth more than
    // what is left of it.
    ensure!(
        lines.len() >= known / 4,
        "only {} networks, and there were {known}: delete the file to accept that",
        lines.len()
    );
    write(&file, format!("{header}{}\n", lines.join("\n")).as_bytes())?;
    Ok(format!(
        "{} networks from {}",
        lines.len(),
        makers.join(" and ")
    ))
}

/// Replace a file at once: there is never half of it, nor none.
pub(crate) fn write(file: &Path, bytes: &[u8]) -> Result<()> {
    let folder = file.parent().context("a file is in a folder")?;
    let mut name = OsString::from(".");
    name.push(file.file_name().unwrap_or_default());
    name.push(format!(".{}", std::process::id()));
    let new = folder.join(name);
    let replace = || -> io::Result<()> {
        fs::create_dir_all(folder)?;
        fs::write(&new, bytes)?;
        fs::File::options().write(true).open(&new)?.sync_all()?;
        fs::rename(&new, file)
    };
    replace().map_err(|err| {
        let _ = fs::remove_file(&new);
        anyhow!("cannot write {}: {err}", file.display())
    })
}

// ─── The web ─────────────────────────────────────────────────────────────────

const CONNECT: Duration = Duration::from_secs(10);
/// For a whole file.
const DOWNLOAD: Duration = Duration::from_secs(180);
const ATTEMPTS: u32 = 3;
const MAX_REDIRECTS: usize = 5;

struct Web {
    tls: TlsConnector,
    pause: Duration,
}

/// One answer.
enum Got {
    File(Vec<u8>),
    Nothing,
    Moved(Url),
}

impl Web {
    /// Download a file; `None` when it does not exist.
    async fn get(&self, url: &str) -> Result<Option<Vec<u8>>> {
        let mut attempt = 1;
        loop {
            match self.follow(url).await {
                Ok(found) => return Ok(found),
                Err(err) if attempt == ATTEMPTS => {
                    return Err(err.context(format!("cannot download {url}")))
                }
                Err(_) => sleep(self.pause * attempt).await,
            }
            attempt += 1;
        }
    }

    async fn follow(&self, url: &str) -> Result<Option<Vec<u8>>> {
        let mut url = Url::parse(url)?;
        for _ in 0..=MAX_REDIRECTS {
            let answer = timeout(DOWNLOAD, self.ask(&url)).await;
            match answer.context("it takes too long")?? {
                Got::File(bytes) => return Ok(Some(bytes)),
                Got::Nothing => return Ok(None),
                Got::Moved(to) => {
                    let is_secure = url.scheme() != "https" || to.scheme() == "https";
                    ensure!(is_secure, "it was moved to {to}, which is not secure");
                    url = to;
                }
            }
        }
        bail!("it was moved too many times")
    }

    async fn ask(&self, url: &Url) -> Result<Got> {
        let stream = self.connect(url).await?;
        let (mut sender, connection) =
            hyper::client::conn::http1::handshake(TokioIo::new(stream)).await?;
        let connection = tokio::spawn(connection);
        let request = Request::get(&url[Position::BeforePath..Position::AfterQuery])
            .header(HOST, &url[Position::BeforeHost..Position::AfterPort])
            .header(USER_AGENT, concat!("bore/", env!("CARGO_PKG_VERSION")))
            .body(Empty::<Bytes>::new())?;
        let answer = sender.send_request(request).await?;
        let got = match answer.status() {
            StatusCode::OK => {
                let body = Limited::new(answer.into_body(), MAX_DATA as usize).collect();
                let body = body.await.map_err(|err| anyhow!("{err}"))?;
                Got::File(body.to_bytes().to_vec())
            }
            StatusCode::NOT_FOUND | StatusCode::GONE => Got::Nothing,
            status => match answer.headers().get(LOCATION) {
                Some(to) if status.is_redirection() => Got::Moved(url.join(to.to_str()?)?),
                _ => bail!("the answer is {status}"),
            },
        };
        connection.abort();
        Ok(got)
    }

    async fn connect(&self, url: &Url) -> Result<LinkStream> {
        let host = url.host_str().context("a URL without a host")?;
        // As `[::1]` in a URL.
        let host = host.trim_start_matches('[').trim_end_matches(']');
        let port = url
            .port_or_known_default()
            .context("a URL without a port")?;
        let mut last = anyhow!("{host} has no address");
        for address in lookup_host((host, port)).await? {
            let stream = match timeout(CONNECT, TcpStream::connect(address)).await {
                Ok(Ok(stream)) => stream,
                Ok(Err(err)) => {
                    last = err.into();
                    continue;
                }
                Err(_) => {
                    last = anyhow!("{address} does not answer");
                    continue;
                }
            };
            if url.scheme() == "http" {
                return Ok(Box::new(stream));
            }
            let name = ServerName::try_from(host.to_string())?;
            let stream = timeout(CONNECT, self.tls.connect(name, stream)).await;
            return Ok(Box::new(stream.context("no answer to TLS")??));
        }
        Err(last)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_month_before_january_is_of_last_year() {
        let months = |year, month| months(Date::from_calendar_date(year, month, 1).unwrap());
        assert_eq!(
            months(2027, Month::January),
            [(2027, Month::January), (2026, Month::December)]
        );
        assert_eq!(
            months(2026, Month::December),
            [(2026, Month::December), (2026, Month::November)]
        );
    }

    /// What is given to others leaves out what may not be.
    #[test]
    fn each_source_is_credited_and_shared_only_if_it_may_be() {
        let all = Sources::new(false);
        for url in all.attackers.iter().chain(&all.scanners) {
            assert!(url.starts_with("https://"));
            assert!(CREDITS.iter().any(|(part, _)| url.contains(part)), "{url}");
        }
        let shared = Sources::new(true);
        let mut urls = shared.attackers.iter().chain(&shared.scanners);
        assert!(!urls.any(|url| url.contains("spamhaus")));
    }

    #[test]
    fn an_archive_is_unpacked_and_the_rest_left_as_it_is() {
        use std::io::Write;
        let mut archive = flate2::write::GzEncoder::new(Vec::new(), Default::default());
        archive.write_all(b"countries").unwrap();
        let archive = archive.finish().unwrap();
        assert_eq!(unpacked(archive.clone()).unwrap(), b"countries");
        assert_eq!(unpacked(b"countries".to_vec()).unwrap(), b"countries");
        assert!(unpacked(archive[..archive.len() - 9].to_vec()).is_err());
    }
}
