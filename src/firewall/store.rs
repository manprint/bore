//! The firewall directory: which file is about what, what each one says, and
//! which rules are in force.
//!
//! The directory is read again and again rather than watched: notifications do
//! not cross every kind of volume. A change counts when two looks in a row see
//! it, so a file is never taken while it is being written. What cannot be read
//! never takes the place of what could.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;
use std::fs;
use std::io;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use serde::Serialize;

use super::config::{
    asks_to_monitor, parse_file, parse_lists, ConfigError, FileConfig, Kind, Lists, Mode,
};
use super::geo::{CountryDb, Place};
use super::net::{Network, NetworkSet, PRIVATE};
use super::path::decoded;
use super::policy::{Data, Policy, REPUTATION};
use crate::vhost::is_label;

/// A rule file is written by hand: a larger one is a mistake.
const MAX_FILE: u64 = 1024 * 1024;
pub(super) const MAX_DATA: u64 = 256 * 1024 * 1024;
pub(super) const COUNTRY_DB: &str = "country.mmdb";
pub(super) const REPUTATION_FOLDER: &str = "reputation";

/// Files at the top of the directory, next to `lists.yml`.
const SINGLE: [(&str, Kind); 4] = [
    ("control", Kind::Control),
    ("admin", Kind::Admin),
    ("fastlink", Kind::FastLink),
    ("webtransfer", Kind::WebTransfer),
];

/// Folders with one file for each name, and `_default` for the others.
const FOLDERS: [(&str, Kind); 5] = [
    ("vhosts", Kind::Vhost),
    ("ports", Kind::Port),
    ("secret", Kind::Secret),
    ("vpn", Kind::Vpn),
    ("jump", Kind::Jump),
];

/// What a rule file is about.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum About {
    Lists,
    /// The name is empty when there is only one of the kind.
    One(Kind, String),
    /// Every name that has no file of its own.
    Rest(Kind),
}

// ─── What the rest of bore sees ──────────────────────────────────────────────

/// The rules in force. Never changed: a new one takes its place.
#[derive(Debug, Default)]
pub(crate) struct Ruleset {
    named: HashMap<Kind, HashMap<String, Arc<Policy>>>,
    rest: HashMap<Kind, Arc<Policy>>,
    countries: Option<Arc<CountryDb>>,
    /// The address lists of the WAF.
    reputation: [Option<Arc<NetworkSet>>; 3],
    pub(crate) report: Report,
}

impl Ruleset {
    /// The rules of a component; `None` when no file is about it.
    pub(crate) fn of(&self, kind: Kind, name: &str) -> Option<&Arc<Policy>> {
        let own = self.named.get(&kind).and_then(|named| named.get(name));
        own.or_else(|| self.rest.get(&kind))
    }

    /// Whether this name has a file of its own.
    pub(crate) fn has_own(&self, kind: Kind, name: &str) -> bool {
        let named = self.named.get(&kind);
        named.is_some_and(|named| named.contains_key(name))
    }

    /// The rules of every file.
    pub(crate) fn policies(&self) -> impl Iterator<Item = (Kind, &Arc<Policy>)> {
        let named = self.named.iter();
        let named = named.flat_map(|(kind, all)| all.values().map(|policy| (*kind, policy)));
        named.chain(self.rest.iter().map(|(kind, policy)| (*kind, policy)))
    }

    pub(crate) fn locate(&self, ip: IpAddr) -> Place {
        match &self.countries {
            Some(countries) => countries.locate(ip),
            None => Place::default(),
        }
    }

    /// Whether `ip` is in the address list of this number.
    pub(crate) fn is_listed(&self, list: usize, ip: IpAddr) -> bool {
        let list = self.reputation[list].as_ref();
        list.is_some_and(|list| list.find(ip).is_some())
    }
}

/// What there is to say about the directory.
#[derive(Clone, Debug, Default)]
pub(crate) struct Report {
    pub(crate) files: Vec<FileReport>,
    /// Files that no rule comes from, and why.
    pub(crate) unused: Vec<(String, String)>,
    /// The directory cannot be read: the rules are the last ones.
    pub(crate) problem: Option<String>,
    pub(crate) countries: DataReport,
    pub(crate) reputation: [DataReport; 3],
}

#[derive(Clone, Debug)]
pub(crate) struct FileReport {
    /// Relative to the directory.
    pub(crate) name: String,
    pub(crate) about: About,
    pub(crate) state: State,
    pub(crate) error: Option<ConfigError>,
    /// When the rules in force were read.
    pub(crate) loaded: SystemTime,
    /// The rules in force, as written.
    pub(crate) says: Option<Says>,
    /// The file as it is now: with a mistake, not what is in force.
    pub(crate) text: Option<Arc<str>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum State {
    Active,
    /// `mode: monitor`: nobody is refused.
    Monitoring,
    /// The file is wrong; the rules are the ones it had before.
    Outdated,
    /// The file has never been right: nobody gets in.
    Closed,
    /// The file has never been right, but it asks to only watch.
    Ignored,
}

/// The content of a rule file.
#[derive(Clone, Debug)]
pub(crate) enum Says {
    Rules(Arc<FileConfig>),
    Lists(Arc<Lists>),
}

/// A file with data instead of rules.
#[derive(Clone, Debug, Default)]
pub(crate) struct DataReport {
    pub(crate) file: Option<PathBuf>,
    /// Who made it, as far as it says.
    pub(crate) kind: String,
    pub(crate) made: Option<SystemTime>,
    pub(crate) error: Option<String>,
}

/// Something that happened to the directory, for the log.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Change {
    Loaded(String, State),
    Refused(String, State, String),
    Removed(String),
    Unused(String, String),
    Problem(String),
    Solved,
}

impl Change {
    /// The operator has something to do.
    pub(crate) fn is_problem(&self) -> bool {
        matches!(
            self,
            Change::Refused(..) | Change::Unused(..) | Change::Problem(_)
        )
    }
}

impl fmt::Display for Change {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Change::Loaded(file, State::Monitoring) => {
                write!(f, "{file} is in force, only watching (mode: monitor)")
            }
            Change::Loaded(file, _) => write!(f, "{file} is in force"),
            Change::Refused(file, state, error) => {
                write!(f, "{file} is not valid: {error}. ")?;
                f.write_str(match state {
                    State::Closed => "Nobody gets in until it is fixed",
                    State::Ignored => "It only watches (mode: monitor), so everybody gets in",
                    _ => "What it said before stays in force",
                })
            }
            Change::Removed(file) => {
                write!(f, "{file} was removed: what it said is no longer in force")
            }
            Change::Unused(file, why) => write!(f, "{file} is not used: {why}"),
            Change::Problem(what) => {
                write!(f, "{what}. The rules read before stay in force")
            }
            Change::Solved => f.write_str("the directory can be read again"),
        }
    }
}

// ─── The directory ───────────────────────────────────────────────────────────

/// The name of a file and what it holds, or why that cannot be read.
type Source = (String, Result<String, String>);

/// What a look at the directory found.
#[derive(Default)]
struct Found {
    /// Nothing at all is in it, not even a folder.
    empty: bool,
    files: BTreeMap<About, Source>,
    unused: Vec<(String, String)>,
}

impl Found {
    fn add(&mut self, about: About, name: String, content: Result<String, String>) {
        match self.files.get_mut(&about) {
            None => {
                self.files.insert(about, (name, content));
            }
            Some((other, content)) => {
                let why = format!("{other} and {name} are about the same thing: keep one");
                *content = Err(why);
            }
        }
    }
}

/// The names in a folder, in order; hidden files and what editors leave behind
/// are left out.
fn names_in(folder: &Path) -> io::Result<Vec<String>> {
    let mut names = Vec::new();
    for entry in fs::read_dir(folder)? {
        let name = entry?.file_name().to_string_lossy().into_owned();
        if !name.starts_with('.') && !name.ends_with('~') {
            names.push(name);
        }
    }
    names.sort();
    Ok(names)
}

/// `None` when the file has just disappeared.
fn read_rules(path: &Path) -> Option<Result<String, String>> {
    let read = || -> io::Result<Vec<u8>> {
        if fs::metadata(path)?.len() > MAX_FILE {
            return Err(io::Error::other("the file is too large for a rule file"));
        }
        fs::read(path)
    };
    match read() {
        Ok(bytes) => Some(String::from_utf8(bytes).map_err(|_| {
            "the file is not UTF-8 text: save it again with that encoding".to_string()
        })),
        Err(err) if err.kind() == io::ErrorKind::NotFound => None,
        Err(err) => Some(Err(format!("the file cannot be read: {err}"))),
    }
}

fn rule_name(file: &str) -> Option<&str> {
    file.strip_suffix(".yml")
        .or_else(|| file.strip_suffix(".yaml"))
}

/// What the file `stem` in the folder of `kind` is about.
fn about(kind: Kind, stem: &str) -> Result<About, String> {
    if stem == "_default" {
        return Ok(About::Rest(kind));
    }
    let name = match kind {
        Kind::Vhost | Kind::Jump => Some(stem.to_ascii_lowercase()).filter(|label| is_label(label)),
        Kind::Port => stem
            .parse::<u16>()
            .ok()
            .filter(|port| *port > 0)
            .map(|port| port.to_string())
            .filter(|port| port == stem),
        // Any text can be an id, and some is not a file name.
        _ => String::from_utf8(decoded(stem.as_bytes(), |_| true))
            .ok()
            .filter(|id| !id.is_empty()),
    };
    name.map(|name| About::One(kind, name)).ok_or_else(|| {
        let what = match kind {
            Kind::Vhost => "a subdomain, without the domain",
            Kind::Jump => "the alias of a jump host",
            Kind::Port => "a port number",
            _ => "an id",
        };
        format!("the name must be {what}, or _default")
    })
}

/// Look at the whole directory.
fn list(dir: &Path) -> io::Result<Found> {
    let explain = |path: &Path, err: io::Error| {
        io::Error::new(err.kind(), format!("cannot read {}: {err}", path.display()))
    };
    let files = names_in(dir).map_err(|err| explain(dir, err))?;
    let mut found = Found {
        empty: files.is_empty(),
        ..Found::default()
    };
    for file in files {
        let path = dir.join(&file);
        if path.is_dir() {
            match FOLDERS.into_iter().find(|(name, _)| *name == file) {
                Some((_, kind)) => match names_in(&path) {
                    Ok(names) => list_folder(&path, &file, kind, names, &mut found),
                    Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                    Err(err) => return Err(explain(&path, err)),
                },
                None if file == REPUTATION_FOLDER => {
                    for name in names_in(&path).unwrap_or_default() {
                        if !REPUTATION.contains(&name.as_str()) && !name.ends_with(".md") {
                            let why = format!("the lists are {}", REPUTATION.join(", "));
                            found.unused.push((format!("{file}/{name}"), why));
                        }
                    }
                }
                None => {
                    let known = FOLDERS.map(|(name, _)| name).join(", ");
                    let why = format!("the folders are {known} and {REPUTATION_FOLDER}");
                    found.unused.push((format!("{file}/"), why));
                }
            }
            continue;
        }
        let about = rule_name(&file).and_then(|stem| {
            let single = SINGLE.into_iter().find(|(name, _)| *name == stem);
            single
                .map(|(_, kind)| About::One(kind, String::new()))
                .or_else(|| (stem == "lists").then_some(About::Lists))
        });
        match about {
            Some(about) => {
                if let Some(content) = read_rules(&path) {
                    found.add(about, file, content);
                }
            }
            None if file == COUNTRY_DB || file.ends_with(".md") => {}
            None => {
                let known = SINGLE.map(|(name, _)| format!("{name}.yml")).join(", ");
                let why = format!("the files here are lists.yml, {known} and {COUNTRY_DB}");
                found.unused.push((file, why));
            }
        }
    }
    Ok(found)
}

fn list_folder(path: &Path, folder: &str, kind: Kind, names: Vec<String>, found: &mut Found) {
    for file in names {
        let name = format!("{folder}/{file}");
        let about = match rule_name(&file) {
            Some(stem) => about(kind, stem),
            None => Err("the name must end with .yml".to_string()),
        };
        match about {
            Ok(about) => {
                if let Some(content) = read_rules(&path.join(&file)) {
                    found.add(about, name, content);
                }
            }
            Err(why) => found.unused.push((name, why)),
        }
    }
}

// ─── Data files ──────────────────────────────────────────────────────────────

/// Enough to tell that a file is another one, without reading it.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Stamp {
    path: PathBuf,
    size: u64,
    modified: Option<SystemTime>,
}

/// Makes the content of a data file ready to use.
type Reader<T> = fn(Vec<u8>) -> Result<(T, DataReport), String>;

/// A large file, read when it changes. The first of several places that has a
/// good one is used.
struct DataFile<T> {
    places: Vec<PathBuf>,
    read: Reader<T>,
    seen: Vec<Stamp>,
    taken: Vec<Stamp>,
    value: Option<Arc<T>>,
    report: DataReport,
}

impl<T> DataFile<T> {
    fn new(places: Vec<PathBuf>, read: Reader<T>) -> Self {
        let mut file = DataFile {
            places,
            read,
            seen: Vec::new(),
            taken: Vec::new(),
            value: None,
            report: DataReport::default(),
        };
        file.seen = file.stamps();
        file.take();
        file
    }

    fn stamps(&self) -> Vec<Stamp> {
        let stamp = |path: &PathBuf| {
            let metadata = fs::metadata(path).ok()?;
            Some(Stamp {
                path: path.clone(),
                size: metadata.len(),
                modified: metadata.modified().ok(),
            })
        };
        self.places.iter().filter_map(stamp).collect()
    }

    /// Whether there was something new to read, good or bad.
    fn look(&mut self) -> bool {
        let stamps = self.stamps();
        let settled = stamps == self.seen;
        self.seen = stamps;
        let new = settled && self.seen != self.taken;
        if new {
            self.take();
        }
        new
    }

    fn take(&mut self) {
        self.taken.clone_from(&self.seen);
        let mut error = None;
        for stamp in &self.taken {
            let read = || -> Result<_, String> {
                if stamp.size > MAX_DATA {
                    return Err("the file is too large".to_string());
                }
                let bytes = fs::read(&stamp.path).map_err(|err| err.to_string())?;
                (self.read)(bytes)
            };
            match read() {
                Ok((value, report)) => {
                    self.value = Some(Arc::new(value));
                    self.report = DataReport {
                        file: Some(stamp.path.clone()),
                        made: report.made.or(stamp.modified),
                        error,
                        ..report
                    };
                    return;
                }
                Err(why) => {
                    error.get_or_insert(format!("{}: {why}", stamp.path.display()));
                }
            }
        }
        if let (Some(_), None) = (&self.value, &error) {
            error = Some("the file is gone: what it said is still used".to_string());
        }
        self.report.error = error;
    }
}

fn read_countries(bytes: Vec<u8>) -> Result<(CountryDb, DataReport), String> {
    let countries = CountryDb::new(bytes)?;
    let report = DataReport {
        kind: countries.kind().to_string(),
        made: Some(SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(countries.built())),
        ..DataReport::default()
    };
    Ok((countries, report))
}

/// Whether a list of attackers can mean this network. Some also have the
/// addresses that nobody on the Internet has, and visitors at home do; and a
/// slip must not turn away half of the world.
fn is_of_attackers(network: &Network) -> bool {
    let is_wide = match network {
        Network::V4 { prefix, .. } => *prefix < 8,
        Network::V6 { prefix, .. } => *prefix < 16,
    };
    let mut private = PRIVATE.iter().filter_map(|n| Network::parse(n).ok());
    !is_wide && !private.any(|private| private.overlaps(network))
}

/// An address or a network on each line. What follows it is not read, as in the
/// lists that count how many others have an address; comments start with `#` or
/// `;`. Spamhaus makes a JSON object of each line.
pub(super) fn networks_in(bytes: &[u8]) -> Result<Vec<Network>, String> {
    let (mut networks, mut others) = (Vec::new(), 0usize);
    for line in bytes.split(|b| *b == b'\n') {
        let line = String::from_utf8_lossy(line);
        let object = Some(&line).filter(|line| line.starts_with('{'));
        let object = object.and_then(|line| serde_json::from_str::<serde_json::Value>(line).ok());
        let text = match &object {
            // One of them says who made the list.
            Some(object) => object["cidr"].as_str().unwrap_or(""),
            None => line.split(['#', ';']).next().unwrap_or(""),
        };
        let Some(entry) = text.split([' ', '\t', ',', '\r']).find(|e| !e.is_empty()) else {
            continue;
        };
        match Network::parse(entry) {
            Ok(network) if is_of_attackers(&network) => networks.push(network),
            Ok(_) => {}
            Err(_) => others += 1,
        }
    }
    if networks.is_empty() || others > networks.len() {
        return Err("this is not a list of addresses, one on each line".to_string());
    }
    Ok(networks)
}

fn read_addresses(bytes: Vec<u8>) -> Result<(NetworkSet, DataReport), String> {
    let networks = networks_in(&bytes)?.into_iter();
    let networks = NetworkSet::new(networks.map(|network| (network, 0)));
    let report = DataReport {
        kind: format!("{} networks", networks.len()),
        ..DataReport::default()
    };
    Ok((networks, report))
}

// ─── From what is there to what is in force ──────────────────────────────────

struct Tracked {
    /// The last content that two looks agreed on.
    source: Source,
    parsed: Result<Says, ConfigError>,
    in_force: Option<InForce>,
    /// Why the source is not what is in force.
    error: Option<ConfigError>,
}

struct InForce {
    says: Says,
    /// `None` for the lists.
    policy: Option<Arc<Policy>>,
    loaded: SystemTime,
}

impl Tracked {
    fn new(about: &About, source: Source, in_force: Option<InForce>) -> Self {
        let parsed = match (&source.1, about) {
            (Err(why), _) => Err(ConfigError::at(None, why.clone())),
            (Ok(yaml), About::Lists) => parse_lists(yaml).map(|lists| Says::Lists(lists.into())),
            (Ok(yaml), About::One(kind, _) | About::Rest(kind)) => {
                parse_file(*kind, yaml).map(|config| Says::Rules(config.into()))
            }
        };
        Tracked {
            source,
            parsed,
            in_force,
            error: None,
        }
    }

    fn state(&self) -> State {
        match (&self.in_force, &self.error) {
            (Some(_), Some(_)) => State::Outdated,
            (Some(in_force), None) => match &in_force.says {
                Says::Rules(config) if config.mode == Mode::Monitor => State::Monitoring,
                _ => State::Active,
            },
            (None, _) => match &self.source.1 {
                Ok(yaml) if asks_to_monitor(yaml) => State::Ignored,
                _ => State::Closed,
            },
        }
    }
}

/// The directory through its changes.
pub(crate) struct Store {
    dir: PathBuf,
    /// The look before this one.
    last: Found,
    files: BTreeMap<About, Tracked>,
    unused: Vec<(String, String)>,
    problem: Option<String>,
    countries: DataFile<CountryDb>,
    reputation: [DataFile<NetworkSet>; 3],
}

impl Store {
    /// Read everything for the first time. `bundled` has the data that came
    /// with bore, for what the directory does not have.
    pub(crate) fn open(
        dir: &Path,
        bundled: Option<&Path>,
    ) -> io::Result<(Self, Ruleset, Vec<Change>)> {
        // Whoever configured a directory believes to be protected by it.
        let found = list(dir)?;
        let places = |name: &Path| {
            let bundled = bundled.map(|folder| folder.join(name));
            std::iter::once(dir.join(name)).chain(bundled).collect()
        };
        let mut store = Store {
            dir: dir.to_path_buf(),
            last: Found::default(),
            files: BTreeMap::new(),
            unused: Vec::new(),
            problem: None,
            countries: DataFile::new(places(Path::new(COUNTRY_DB)), read_countries),
            reputation: REPUTATION.map(|name| {
                let name = Path::new(REPUTATION_FOLDER).join(name);
                DataFile::new(places(&name), read_addresses)
            }),
        };
        let mut changes = Vec::new();
        store.last = found;
        store.take_unused(&store.last.unused.clone(), &mut changes);
        let all: BTreeSet<About> = store.last.files.keys().cloned().collect();
        for about in &all {
            store.take(about, &mut changes);
        }
        changes.extend(store.compile(&all, &all));
        changes.extend(store.data_problems());
        let ruleset = store.ruleset();
        Ok((store, ruleset, changes))
    }

    /// Look again. `None` when nothing is different.
    pub(crate) fn look(&mut self) -> Option<(Ruleset, Vec<Change>)> {
        let mut changes = Vec::new();
        let found = match list(&self.dir) {
            // A mounted directory that was deleted and made again, or is not
            // mounted any more, shows up as an empty one.
            Ok(found) if found.empty && !self.last.empty => {
                return self.lost(format!("{} is empty", self.dir.display()));
            }
            Ok(found) => found,
            Err(err) => return self.lost(err.to_string()),
        };
        if self.problem.take().is_some() {
            changes.push(Change::Solved);
        }
        let last = std::mem::replace(&mut self.last, found);
        // What two looks agree on, and is not yet what is known.
        let known = self.files.keys().chain(self.last.files.keys());
        let touched: BTreeSet<About> = known
            .filter(|about| last.files.get(about) == self.last.files.get(about))
            .filter(|about| {
                self.files.get(about).map(|file| &file.source) != self.last.files.get(about)
            })
            .cloned()
            .collect();
        for about in &touched {
            self.take(about, &mut changes);
        }
        let unused = self.last.unused.iter().filter(|u| last.unused.contains(u));
        self.take_unused(&unused.cloned().collect::<Vec<_>>(), &mut changes);

        let had_data = self.has_data();
        let mut new_data = self.countries.look();
        for list in &mut self.reputation {
            new_data |= list.look();
        }
        if new_data {
            changes.extend(self.data_problems());
        }
        // What the other files refer to is not the same any more.
        let all = touched.contains(&About::Lists) || had_data != self.has_data();
        if all {
            let all = self.files.keys().cloned().collect();
            changes.extend(self.compile(&all, &touched));
        } else {
            changes.extend(self.compile(&touched, &touched));
        }
        (!changes.is_empty() || new_data).then(|| (self.ruleset(), changes))
    }

    /// Whether there are countries, and each of the address lists.
    fn has_data(&self) -> (bool, [bool; 3]) {
        let lists = self.reputation.each_ref().map(|list| list.value.is_some());
        (self.countries.value.is_some(), lists)
    }

    /// What is wrong with the data files.
    fn data_problems(&self) -> Vec<Change> {
        let lists = self.reputation.iter().map(|list| &list.report);
        std::iter::once(&self.countries.report)
            .chain(lists)
            .filter_map(|report| report.error.clone().map(Change::Problem))
            .collect()
    }

    fn lost(&mut self, problem: String) -> Option<(Ruleset, Vec<Change>)> {
        if self.problem.as_ref() == Some(&problem) {
            return None;
        }
        self.problem = Some(problem.clone());
        Some((self.ruleset(), vec![Change::Problem(problem)]))
    }

    /// Take a file as the last look saw it.
    fn take(&mut self, about: &About, changes: &mut Vec<Change>) {
        let before = self.files.remove(about);
        match self.last.files.get(about) {
            Some(source) => {
                let in_force = before.and_then(|file| file.in_force);
                let file = Tracked::new(about, source.clone(), in_force);
                self.files.insert(about.clone(), file);
            }
            None => changes.extend(before.map(|file| Change::Removed(file.source.0))),
        }
    }

    fn take_unused(&mut self, unused: &[(String, String)], changes: &mut Vec<Change>) {
        let new = unused.iter().filter(|one| !self.unused.contains(one));
        changes.extend(new.map(|(file, why)| Change::Unused(file.clone(), why.clone())));
        self.unused = unused.to_vec();
    }

    /// Put in force what the files of `which` say, where it is right. For those
    /// not in `touched` only a different outcome is a change.
    fn compile(&mut self, which: &BTreeSet<About>, touched: &BTreeSet<About>) -> Vec<Change> {
        let mut changes = Vec::new();
        let (countries, reputation) = self.has_data();
        // In order, the lists come first: the others refer to them.
        for about in which {
            let lists = self.lists();
            let Some(file) = self.files.get_mut(about) else {
                continue;
            };
            let compiled = file.parsed.clone().and_then(|says| {
                let policy = match &says {
                    Says::Lists(_) => None,
                    Says::Rules(config) => {
                        let data = Data {
                            lists: &lists,
                            countries,
                            reputation,
                        };
                        Some(Arc::new(Policy::new(config, &data)?))
                    }
                };
                Ok((says, policy))
            });
            let error_before = file.error.take();
            let name = file.source.0.clone();
            match compiled {
                Ok((says, policy)) => {
                    let new = touched.contains(about) || error_before.is_some();
                    let loaded = match &file.in_force {
                        Some(before) if !new => before.loaded,
                        _ => SystemTime::now(),
                    };
                    file.in_force = Some(InForce {
                        says,
                        policy,
                        loaded,
                    });
                    if new {
                        changes.push(Change::Loaded(name, file.state()));
                    }
                }
                Err(err) => {
                    let new = touched.contains(about) || error_before.as_ref() != Some(&err);
                    file.error = Some(err.clone());
                    if new {
                        changes.push(Change::Refused(name, file.state(), err.to_string()));
                    }
                }
            }
        }
        changes
    }

    /// The lists in force.
    fn lists(&self) -> Arc<Lists> {
        let file = self.files.get(&About::Lists);
        match file
            .and_then(|file| file.in_force.as_ref())
            .map(|f| &f.says)
        {
            Some(Says::Lists(lists)) => lists.clone(),
            _ => Arc::default(),
        }
    }

    fn ruleset(&self) -> Ruleset {
        let mut ruleset = Ruleset {
            countries: self.countries.value.clone(),
            reputation: self.reputation.each_ref().map(|list| list.value.clone()),
            report: Report {
                files: Vec::with_capacity(self.files.len()),
                unused: self.unused.clone(),
                problem: self.problem.clone(),
                countries: self.countries.report.clone(),
                reputation: self.reputation.each_ref().map(|list| list.report.clone()),
            },
            ..Ruleset::default()
        };
        for (about, file) in &self.files {
            let state = file.state();
            let policy = match (&file.in_force, state) {
                (Some(in_force), _) => in_force.policy.clone(),
                (None, State::Ignored) => Some(Arc::new(Policy::open())),
                (None, _) => Some(Arc::new(Policy::closed())),
            };
            if let Some(policy) = policy {
                match about {
                    About::Lists => {}
                    About::One(kind, name) => {
                        let named = ruleset.named.entry(*kind).or_default();
                        named.insert(name.clone(), policy);
                    }
                    About::Rest(kind) => {
                        ruleset.rest.insert(*kind, policy);
                    }
                }
            }
            let in_force = file.in_force.as_ref();
            ruleset.report.files.push(FileReport {
                name: file.source.0.clone(),
                about: about.clone(),
                state,
                error: file.error.clone(),
                loaded: in_force.map_or(SystemTime::UNIX_EPOCH, |f| f.loaded),
                says: in_force.map(|f| f.says.clone()),
                text: file.source.1.as_deref().ok().map(Arc::from),
            });
        }
        ruleset
    }
}

#[cfg(test)]
mod tests;
