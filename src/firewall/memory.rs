//! What survives a restart beside the events, in the directory of the log:
//!
//! - `traffic.json`: who came in the last days, and who is banned. Written every
//!   minute, and when the server stops.
//! - `history.json`: a year of days. Written when a day is over.
//!
//! Each is replaced at once: there is never half of it. One that cannot be read is
//! put aside and the server starts without: these are numbers, not rules.

use std::collections::BTreeMap;
use std::io;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Result;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use tokio::time::Instant;
use tracing::warn;

use super::config::Kind;
use super::events::{now, Counts, Target};
use super::geo::Code;
use super::history::{Daily, Days, History, DAY};
use super::store::{About, Ruleset, State};
use super::traffic::{Numbers, Traffic, Visitor};
use super::update::write;

const TRAFFIC: &str = "traffic.json";
const HISTORY: &str = "history.json";
/// Of the files. One with another number is not read.
const VERSION: u32 = 1;
/// Bans that are kept, those that last longest.
const MAX_BANS: usize = 10_000;

/// How often `traffic.json` is written.
pub(crate) const INTERVAL: Duration = Duration::from_secs(60);

/// A country as a key; `-` when it is not known.
type ByCountry = BTreeMap<String, Numbers>;

fn by_country(countries: impl IntoIterator<Item = (Option<Code>, Numbers)>) -> ByCountry {
    let key = |code: Option<Code>| code.map_or_else(|| "-".to_string(), |code| code.to_string());
    let countries = countries.into_iter();
    countries
        .map(|(code, numbers)| (key(code), numbers))
        .collect()
}

fn countries(from: ByCountry) -> impl Iterator<Item = (Option<Code>, Numbers)> {
    from.into_iter()
        .map(|(key, numbers)| (Code::new(&key), numbers))
}

#[derive(Serialize, Deserialize)]
struct SavedTraffic {
    version: u32,
    /// Since when who comes is counted, in seconds since 1970 as every time here.
    since: u64,
    components: Vec<SavedComings>,
    bans: Vec<SavedBan>,
}

#[derive(Serialize, Deserialize)]
struct SavedComings {
    kind: Kind,
    name: String,
    hours: BTreeMap<u64, ByCountry>,
    visitors: BTreeMap<IpAddr, Visitor>,
}

/// Someone who is out. A ban belongs to the rules that say it.
#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct SavedBan {
    kind: Kind,
    name: String,
    ip: IpAddr,
    until: u64,
    /// The rules, in few characters: with others the ban is over.
    rules: String,
}

#[derive(Serialize, Deserialize)]
struct SavedHistory {
    version: u32,
    /// The first day that was not over yet.
    open: String,
    days: BTreeMap<String, Vec<SavedDaily>>,
}

#[derive(Serialize, Deserialize)]
struct SavedDaily {
    kind: Kind,
    name: String,
    #[serde(flatten)]
    numbers: Numbers,
    #[serde(flatten)]
    met: Counts,
    countries: ByCountry,
    rules: BTreeMap<String, u64>,
}

/// `2026-12-30`, by its number since 1970.
fn date(day: u64) -> String {
    let at = time::OffsetDateTime::from_unix_timestamp((day * DAY) as i64);
    let date = at.unwrap_or(time::OffsetDateTime::UNIX_EPOCH).date();
    let month = u8::from(date.month());
    format!("{:04}-{month:02}-{:02}", date.year(), date.day())
}

fn day(date: &str) -> Option<u64> {
    let format = time::macros::format_description!("[year]-[month]-[day]");
    let date = time::Date::parse(date, &format).ok()?;
    let at = date.midnight().assume_utc().unix_timestamp();
    Some(u64::try_from(at).ok()? / DAY)
}

/// What was known when the server stopped.
pub(crate) struct Known {
    pub(crate) memory: Memory,
    pub(crate) traffic: Traffic,
    pub(crate) history: History,
    pub(crate) bans: Vec<SavedBan>,
}

/// The two files.
pub(crate) struct Memory {
    dir: PathBuf,
    /// What `traffic.json` says: the same is not written again.
    written: Option<blake3::Hash>,
    /// `history.json` has every day that is over.
    has_history: bool,
}

impl Memory {
    pub(crate) fn open(dir: &Path) -> Known {
        let traffic: Option<SavedTraffic> = read(&dir.join(TRAFFIC), |saved| {
            let SavedTraffic { version, .. } = saved;
            *version
        });
        let history: Option<SavedHistory> = read(&dir.join(HISTORY), |saved| {
            let SavedHistory { version, .. } = saved;
            *version
        });
        let memory = Memory {
            dir: dir.to_path_buf(),
            written: None,
            has_history: history.is_some(),
        };
        let mut known = Known {
            memory,
            traffic: Traffic::default(),
            history: History::new(history.map(SavedHistory::days).unwrap_or_default()),
            bans: Vec::new(),
        };
        if let Some(saved) = traffic {
            known.traffic.started = saved.since.min(known.traffic.started);
            for one in saved.components {
                let hours = one.hours.into_iter();
                let hours = hours.map(|(at, all)| (at, countries(all).collect()));
                known.traffic.recall(
                    &Target::new(one.kind, &one.name),
                    hours.collect(),
                    one.visitors,
                );
            }
            known.bans = saved.bans;
        }
        known
    }

    pub(crate) fn save(
        &mut self,
        traffic: &Traffic,
        history: &History,
        bans: Vec<SavedBan>,
        new_days: bool,
    ) -> Result<()> {
        // First what is over: the hours it is made of are not kept for ever.
        if new_days || !self.has_history {
            self.has_history = false;
            let saved = SavedHistory::new(history.closed());
            write(&self.dir.join(HISTORY), &serde_json::to_vec(&saved)?)?;
            self.has_history = true;
        }
        let components = traffic.known_all().into_iter();
        let saved = SavedTraffic {
            version: VERSION,
            since: traffic.started,
            components: components
                .map(|(target, hours, visitors)| SavedComings {
                    kind: target.kind,
                    name: target.name.to_string(),
                    hours: hours
                        .into_iter()
                        .map(|(at, all)| (at, by_country(all)))
                        .collect(),
                    visitors,
                })
                .collect(),
            bans,
        };
        let bytes = serde_json::to_vec(&saved)?;
        let hash = blake3::hash(&bytes);
        if self.written != Some(hash) {
            write(&self.dir.join(TRAFFIC), &bytes)?;
            self.written = Some(hash);
        }
        Ok(())
    }
}

impl SavedHistory {
    fn new(days: Days) -> Self {
        let saved = |one: Daily| SavedDaily {
            kind: one.target.kind,
            name: one.target.name.to_string(),
            numbers: one.numbers,
            met: one.met,
            countries: by_country(one.countries),
            rules: one
                .rules
                .into_iter()
                .map(|(rule, count)| (rule.to_string(), count))
                .collect(),
        };
        SavedHistory {
            version: VERSION,
            open: date(days.closed),
            days: days
                .of
                .into_iter()
                .map(|(at, all)| (date(at), all.into_iter().map(saved).collect()))
                .collect(),
        }
    }

    fn days(self) -> Days {
        let known = |one: SavedDaily| Daily {
            target: Target::new(one.kind, &one.name),
            numbers: one.numbers,
            met: one.met,
            countries: countries(one.countries).collect(),
            rules: one
                .rules
                .into_iter()
                .map(|(rule, count)| (rule.into(), count))
                .collect(),
        };
        let all = self.days.into_iter().filter_map(|(date, all)| {
            let all = all.into_iter().map(known);
            Some((day(&date)?, all.collect()))
        });
        Days {
            of: all.collect(),
            closed: day(&self.open).unwrap_or_default(),
        }
    }
}

/// `None` when there is no such file, or nothing can be made of it.
fn read<T: DeserializeOwned>(file: &Path, version: impl Fn(&T) -> u32) -> Option<T> {
    let bytes = match std::fs::read(file) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return None,
        Err(err) => {
            warn!(file = %file.display(), %err, "firewall: what was remembered cannot be read");
            return None;
        }
    };
    let why = match serde_json::from_slice::<T>(&bytes) {
        Ok(saved) if version(&saved) == VERSION => return Some(saved),
        Ok(_) => "it is of another version of bore".to_string(),
        Err(err) => err.to_string(),
    };
    let aside = file.with_extension("json.damaged");
    let _ = std::fs::rename(file, &aside);
    warn!(
        file = %file.display(), %why, aside = %aside.display(),
        "firewall: what was remembered is of no use, and is put aside"
    );
    None
}

impl Ruleset {
    /// What the rules of `target` are made of, when they are all in force.
    fn fingerprint(&self, target: &Target) -> Option<String> {
        let file = self.file_of(target)?;
        if !matches!(file.state, State::Active | State::Monitoring) {
            return None;
        }
        // The lists are rules too: a ban may have to do with an exception.
        let mut files = self.report.files.iter();
        let lists = files.find(|file| file.about == About::Lists);
        let mut hash = blake3::Hasher::new();
        hash.update(file.text.as_deref()?.as_bytes());
        hash.update(b"\0");
        hash.update(
            lists
                .and_then(|file| file.text.as_deref())
                .unwrap_or("")
                .as_bytes(),
        );
        Some(hash.finalize().to_hex()[..32].to_string())
    }

    /// Who is out, to be told to the next server.
    pub(crate) fn bans_to_save(&self) -> Vec<SavedBan> {
        let (at, wall) = (Instant::now(), now());
        let mut bans = Vec::new();
        for (kind, policy) in self.policies() {
            for ((name, ip), left) in policy.bans(at) {
                if let Some(rules) = self.fingerprint(&Target::new(kind, &name)) {
                    bans.push(SavedBan {
                        kind,
                        name: name.to_string(),
                        ip,
                        until: wall + left.as_secs(),
                        rules,
                    });
                }
            }
        }
        bans.sort_by(|a, b| (b.until, &b.name, b.ip).cmp(&(a.until, &a.name, a.ip)));
        bans.truncate(MAX_BANS);
        bans
    }

    /// Put out again who still is, if the rules are the same.
    pub(crate) fn restore_bans(&self, bans: &[SavedBan]) {
        let (at, wall) = (Instant::now(), now());
        for ban in bans.iter().filter(|ban| ban.until > wall) {
            let target = Target::new(ban.kind, &ban.name);
            if self.fingerprint(&target).as_ref() != Some(&ban.rules) {
                continue;
            }
            if let Some(policy) = self.of(ban.kind, &ban.name) {
                let left = Duration::from_secs(ban.until - wall);
                policy.restore_ban(&target.name, &self.source(ban.ip), left, at);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::net::SocketAddr;
    use std::sync::Arc;

    use serde_json::{json, Value};

    use super::super::test_db;
    use super::super::view::Filter;
    use super::super::{admit, Firewall, FirewallConfig};
    use super::*;

    const RULES: &str = "deny: [country:US]\nban: {after: 2, within: 1m, for: 1h}";
    const AMERICAN: &str = "6.6.6.6";

    fn folder(files: &[(&str, &str)]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let places = [("6.6.0.0", 16, "US", "NA")];
        fs::create_dir_all(dir.path().join("rules/vhosts")).unwrap();
        fs::write(
            dir.path().join("rules/country.mmdb"),
            test_db::country_db(&places),
        )
        .unwrap();
        for (name, text) in files {
            fs::write(dir.path().join("rules").join(name), text).unwrap();
        }
        dir
    }

    async fn start(dir: &Path) -> Arc<Firewall> {
        let config = FirewallConfig {
            dir: dir.join("rules"),
            data: None,
            log: Some(dir.join("log")),
        };
        Firewall::start(config).await.unwrap()
    }

    /// Stop as a server does, and see that nobody holds the firewall any more.
    fn stop(firewall: Arc<Firewall>) {
        // The first look at the files may be going on.
        for _ in 0..500 {
            if Arc::strong_count(&firewall) == 1 {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(Arc::strong_count(&firewall), 1);
    }

    fn is_let_in(firewall: &Arc<Firewall>, ip: &str) -> bool {
        let peer = SocketAddr::new(ip.parse().unwrap(), 1);
        let head = b"GET / HTTP/1.1\r\nHost: a\r\n\r\n";
        let target = Target::new(Kind::Vhost, "shop");
        admit(Some(firewall), target, peer, None, head).is_ok()
    }

    fn view(firewall: &Firewall, page: &str, query: &str) -> Value {
        let filter = Filter::parse(query).unwrap();
        match page {
            "detail" => {
                let target = filter.target().unwrap();
                serde_json::to_value(firewall.detail_view(&target, &filter))
            }
            "history" => serde_json::to_value(firewall.history_view(&filter)),
            _ => serde_json::to_value(firewall.summary_view(&filter)),
        }
        .unwrap()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_restart_forgets_nothing() {
        let dir = folder(&[("vhosts/shop.yml", RULES), ("lists.yml", "a: [10.0.0.1]")]);
        let first = start(dir.path()).await;
        for _ in 0..3 {
            assert!(is_let_in(&first, "10.0.0.1"));
            assert!(!is_let_in(&first, AMERICAN));
        }
        let shop = "kind=vhost&name=shop";
        let before = view(&first, "detail", shop);
        assert_eq!(
            (&before["came"], &before["refused"]),
            (&json!(6), &json!(3))
        );
        assert_eq!(before["bans"][0]["source"], AMERICAN);
        let past = view(&first, "history", "days=2");
        stop(first);

        let second = start(dir.path()).await;
        let after = view(&second, "detail", shop);
        for key in [
            "came",
            "refused",
            "met",
            "hours",
            "countries",
            "visitors",
            "counting_since",
        ] {
            assert_eq!(after[key], before[key], "{key}");
        }
        let left = after["bans"][0]["left"].as_u64().unwrap();
        assert!((3590..=3600).contains(&left), "{after}");
        assert_eq!(view(&second, "history", "days=2"), past);
        // It goes on from there.
        assert!(!is_let_in(&second, AMERICAN));
        assert!(is_let_in(&second, "10.0.0.2"));
        let on = view(&second, "detail", shop);
        assert_eq!((&on["came"], &on["refused"]), (&json!(8), &json!(4)));
        assert_eq!(
            on["rules"],
            json!([
                { "what": "ban for 1h after 2 in 1m", "count": 2 },
                { "what": "deny country:US", "count": 2 },
            ])
        );
        stop(second);

        // Other rules, or other lists: the ban is over, as with every edit.
        for (name, text) in [
            ("vhosts/shop.yml", format!("{RULES}\n# edited")),
            ("lists.yml", "a: [10.0.0.9]".to_string()),
        ] {
            let file = dir.path().join("rules").join(name);
            let was = fs::read(&file).unwrap();
            let kept = dir.path().join("log").join(TRAFFIC);
            let saved = fs::read(&kept).unwrap();
            fs::write(&file, text).unwrap();
            let third = start(dir.path()).await;
            let detail = view(&third, "detail", shop);
            assert_eq!(detail["bans"], json!([]), "{name}");
            assert_eq!(detail["came"], 8, "{name}");
            stop(third);
            fs::write(&file, was).unwrap();
            fs::write(&kept, saved).unwrap();
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_file_that_cannot_be_read_does_not_stop_the_server() {
        let dir = folder(&[("vhosts/shop.yml", RULES)]);
        let log = dir.path().join("log");
        for damaged in ["{\"version\":1,\"since\":", "[]", "", "{\"version\":9}"] {
            fs::create_dir_all(&log).unwrap();
            for name in [TRAFFIC, HISTORY] {
                fs::write(log.join(name), damaged).unwrap();
            }
            let firewall = start(dir.path()).await;
            assert!(is_let_in(&firewall, "10.0.0.1"));
            assert_eq!(view(&firewall, "summary", "")["came"], 1, "{damaged}");
            stop(firewall);
            for name in ["traffic.json.damaged", "history.json.damaged"] {
                assert_eq!(fs::read_to_string(log.join(name)).unwrap(), damaged);
            }
            fs::remove_dir_all(&log).unwrap();
        }
    }

    /// The days of a year, as another server wrote them.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_year_comes_back() {
        let dir = folder(&[("vhosts/shop.yml", RULES)]);
        let log = dir.path().join("log");
        fs::create_dir_all(&log).unwrap();
        let today = now() / DAY;
        let component = |kind: &str, name: &str, came: u64| {
            json!({
                "kind": kind, "name": name, "came": came, "refused": 2,
                "blocked": 1, "would_block": 0, "counted": 1, "closed": 0,
                "countries": { "IT": { "came": came - 1, "refused": 1 }, "-": { "came": 1, "refused": 1 } },
                "rules": { "deny any": 2 },
            })
        };
        let mut days = serde_json::Map::new();
        for back in [1, 40, 365, 366, 900] {
            let all = json!([component("vhost", "shop", 10), component("admin", "", 5)]);
            days.insert(date(today - back), all);
        }
        let saved = json!({ "version": 1, "open": date(today), "days": days });
        fs::write(log.join(HISTORY), saved.to_string()).unwrap();

        let firewall = start(dir.path()).await;
        let year = view(&firewall, "history", "days=366");
        assert_eq!(year["days"].as_array().unwrap().len(), 3);
        assert_eq!(year["days"][0]["at"], (today - 365) * DAY);
        assert_eq!(year["since"], (today - 365) * DAY);
        assert_eq!((&year["came"], &year["refused"]), (&json!(45), &json!(12)));
        assert_eq!(year["totals"]["blocked"], 6);
        assert_eq!(
            year["countries"][0],
            json!({ "country": "IT", "came": 39, "refused": 6 })
        );
        assert_eq!(year["countries"][1]["country"], Value::Null);
        assert_eq!(year["rules"], json!([{ "what": "deny any", "count": 12 }]));
        assert_eq!(
            year["targets"][0]["what"],
            json!({ "kind": "vhost", "name": "shop" })
        );
        for (query, came) in [
            ("", 15),
            ("days=0", 0),
            ("days=2&kind=vhost", 10),
            ("days=41&kind=vhost&name=shop", 20),
            ("days=41&kind=vhost&name=rd", 0),
            ("days=99999999999&kind=admin", 15),
        ] {
            assert_eq!(view(&firewall, "history", query)["came"], came, "{query}");
        }
        stop(firewall);
        // What is too old is not written again only when a day is over.
        let firewall = start(dir.path()).await;
        assert_eq!(view(&firewall, "history", "days=366")["came"], 45);
    }

    #[test]
    fn what_has_not_changed_is_not_written_again() {
        let dir = tempfile::tempdir().unwrap();
        let Known {
            mut memory,
            traffic,
            history,
            ..
        } = Memory::open(dir.path());
        let files = [TRAFFIC, HISTORY].map(|name| dir.path().join(name));
        let mut save = |new_days| {
            memory
                .save(&traffic, &history, Vec::new(), new_days)
                .unwrap()
        };
        save(false);
        for file in &files {
            fs::remove_file(file).unwrap();
        }
        save(false);
        assert_eq!(files.each_ref().map(|file| file.exists()), [false, false]);
        save(true);
        assert_eq!(files.each_ref().map(|file| file.exists()), [false, true]);
        traffic.of(&Target::new(Kind::Vhost, "shop")).came_at(
            "10.0.0.1".parse().unwrap(),
            None,
            now(),
        );
        save(false);
        assert_eq!(files.each_ref().map(|file| file.exists()), [true, true]);
        // Nothing else is left around.
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
    }

    #[test]
    fn days_have_a_date_that_can_be_read() {
        for (at, text) in [
            (0, "1970-01-01"),
            (20_817, "2026-12-30"),
            (20_818, "2026-12-31"),
        ] {
            assert_eq!(date(at), text);
            assert_eq!(day(text), Some(at));
        }
        for text in ["", "yesterday", "2026-13-01", "1969-12-31"] {
            assert_eq!(day(text), None, "{text}");
        }
    }
}
