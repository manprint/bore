//! The firewall as the dashboard shows it, and the answer to "what would happen
//! to this visitor". Read only: nothing here changes anything.

use std::collections::{BTreeMap, HashMap};
use std::net::IpAddr;
use std::time::SystemTime;

use serde::Serialize;
use tokio::time::Instant;

use super::config::{human, Entry, FileConfig, Kind, Mode, RateConfig, SetConfig, WafConfig};
use super::events::{now, Counts, Outcome, Row, Target, REMEMBERED};
use super::geo::{Code, Place};
use super::policy::{Applying, Refusal, Source, REPUTATION};
use super::store::{About, DataReport, FileReport, Ruleset, Says, State};
use super::waf::catalog::Action;
use super::waf::{self, Finding, BODY_WINDOW};
use super::Firewall;

const HOUR: u64 = 3600;
/// Rows of a page of events, unless fewer are asked for.
const MAX_SHOWN: usize = 500;
/// Entries of each "most often" list.
const MAX_TOP: usize = 10;

// ─── The rules ───────────────────────────────────────────────────────────────

#[derive(Serialize)]
pub(crate) struct RulesView {
    enabled: bool,
    dir: String,
    /// The directory cannot be read.
    #[serde(skip_serializing_if = "Option::is_none")]
    problem: Option<String>,
    files: Vec<FileView>,
    lists: Vec<ListView>,
    unused: Vec<UnusedView>,
    data: Vec<DataView>,
    /// Where the patterns of the WAF are from: they are part of the program.
    patterns: String,
}

#[derive(Serialize)]
struct FileView {
    file: String,
    /// `None` for the lists.
    kind: Option<Kind>,
    /// Empty when there is only one of the kind, `None` for a default.
    name: Option<String>,
    state: State,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    /// When the rules in force were read, in seconds since 1970.
    #[serde(skip_serializing_if = "Option::is_none")]
    loaded: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    rules: Option<RulesOf>,
    /// Something that is there now is protected by it.
    in_use: bool,
    last_24h: Counts,
}

/// What a file says, in its own words.
#[derive(Serialize)]
struct RulesOf {
    mode: Mode,
    status: u16,
    #[serde(skip_serializing_if = "Option::is_none")]
    allow: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    deny: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    paths: Vec<PathRulesOf>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    waf: BTreeMap<&'static str, SetOf>,
    /// Whom the WAF does not look at.
    #[serde(skip_serializing_if = "Option::is_none")]
    waf_except: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    rate_limit: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    ban: Option<String>,
}

#[derive(Serialize)]
struct PathRulesOf {
    path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    status: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    allow: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    deny: Vec<String>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    waf: BTreeMap<&'static str, SetOf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    waf_except: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    rate_limit: Option<String>,
}

#[derive(Serialize)]
struct SetOf {
    #[serde(skip_serializing_if = "Option::is_none")]
    action: Option<&'static str>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    rules: BTreeMap<&'static str, &'static str>,
}

#[derive(Serialize)]
struct ListView {
    name: String,
    entries: Vec<String>,
}

#[derive(Serialize)]
struct UnusedView {
    file: String,
    why: String,
}

#[derive(Serialize)]
struct DataView {
    what: &'static str,
    file: Option<String>,
    kind: String,
    /// Seconds since 1970.
    made: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

fn texts(entries: &[Entry]) -> Vec<String> {
    entries.iter().map(|entry| entry.who.to_string()).collect()
}

fn except(entries: &[Entry]) -> String {
    if entries.is_empty() {
        String::new()
    } else {
        format!(", except {}", texts(entries).join(", "))
    }
}

fn rate_text(rate: &RateConfig) -> String {
    let per = human(rate.per);
    format!("{} per {per}{}", rate.requests, except(&rate.except))
}

fn waf_view(waf: &WafConfig) -> BTreeMap<&'static str, SetOf> {
    let view = |set: &SetConfig| SetOf {
        action: set.action.map(|action| action.name()),
        rules: set
            .rules
            .iter()
            .map(|(id, action, _)| (id.rule().name, action.name()))
            .collect(),
    };
    waf.sets
        .iter()
        .map(|(set, config)| (set.name(), view(config)))
        .collect()
}

impl From<&FileConfig> for RulesOf {
    fn from(config: &FileConfig) -> Self {
        RulesOf {
            mode: config.mode,
            status: config.status.code(),
            allow: config.allow.as_deref().map(texts),
            deny: texts(&config.deny),
            paths: config
                .paths
                .iter()
                .map(|path| PathRulesOf {
                    path: path.text.clone(),
                    status: path.status.map(|status| status.code()),
                    allow: path.allow.as_deref().map(texts),
                    deny: texts(&path.deny),
                    waf: waf_view(&path.waf),
                    waf_except: path.waf.except.as_deref().map(texts),
                    rate_limit: path.rate_limit.as_ref().map(rate_text),
                })
                .collect(),
            waf: waf_view(&config.waf),
            waf_except: config.waf.except.as_deref().map(texts),
            rate_limit: config.rate_limit.as_ref().map(rate_text),
            ban: config.ban.as_ref().map(|ban| {
                format!(
                    "for {} after {} in {}{}",
                    human(ban.lasts),
                    ban.after,
                    human(ban.within),
                    except(&ban.except)
                )
            }),
        }
    }
}

fn seconds(time: SystemTime) -> Option<u64> {
    let since = time.duration_since(SystemTime::UNIX_EPOCH).ok()?;
    Some(since.as_secs()).filter(|seconds| *seconds > 0)
}

fn data_view(what: &'static str, report: &DataReport) -> DataView {
    DataView {
        what,
        file: report.file.as_ref().map(|path| path.display().to_string()),
        kind: report.kind.clone(),
        made: report.made.and_then(seconds),
        error: report.error.clone(),
    }
}

/// The names of what is there now, for each kind: vhosts, ports, secret ids...
pub(crate) type Active = HashMap<Kind, Vec<String>>;

impl Firewall {
    /// Every file and what it does. `active` is what is there to protect.
    pub(crate) fn rules_view(&self, active: &Active) -> RulesView {
        let rules = self.rules();
        let report = &rules.report;
        let since = now().saturating_sub(24 * HOUR);
        let mut lists = Vec::new();
        let mut files = Vec::new();
        for file in &report.files {
            let (kind, name) = match &file.about {
                About::Lists => (None, None),
                About::One(kind, name) => (Some(*kind), Some(name.clone())),
                About::Rest(kind) => (Some(*kind), None),
            };
            // Which of the names it is about: its own, or all without a file.
            let covers = |on: Kind, its: &str| match &file.about {
                About::Lists => false,
                About::One(kind, name) => on == *kind && its == name,
                About::Rest(kind) => on == *kind && !rules.has_own(on, its),
            };
            let in_use = match kind {
                None => true,
                Some(kind) => active
                    .get(&kind)
                    .is_some_and(|names| names.iter().any(|name| covers(kind, name))),
            };
            if let Some(Says::Lists(all)) = &file.says {
                lists = all
                    .iter()
                    .map(|(name, entries)| ListView {
                        name: name.clone(),
                        entries: texts(entries),
                    })
                    .collect();
            }
            files.push(FileView {
                file: file.name.clone(),
                kind,
                name,
                state: file.state,
                error: file.error.as_ref().map(|err| err.to_string()),
                loaded: seconds(file.loaded),
                rules: match &file.says {
                    Some(Says::Rules(config)) => Some(RulesOf::from(&**config)),
                    _ => None,
                },
                in_use,
                last_24h: self
                    .events
                    .counts(since, |target| covers(target.kind, &target.name)),
            });
        }
        RulesView {
            enabled: true,
            dir: self.config.dir.display().to_string(),
            problem: report.problem.clone(),
            files,
            lists,
            unused: report
                .unused
                .iter()
                .map(|(file, why)| UnusedView {
                    file: file.clone(),
                    why: why.clone(),
                })
                .collect(),
            data: std::iter::once(data_view("countries", &report.countries))
                .chain(
                    REPUTATION
                        .iter()
                        .zip(&report.reputation)
                        .map(|(name, list)| data_view(name.trim_end_matches(".txt"), list)),
                )
                .collect(),
            patterns: format!("OWASP CRS {}", waf::PATTERNS_VERSION),
        }
    }
}

/// A row of another section of the dashboard, with what protects it.
#[derive(Serialize)]
pub(crate) struct Shielded<T> {
    #[serde(flatten)]
    pub(crate) row: T,
    #[serde(flatten)]
    pub(crate) shield: Option<Shield>,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub(crate) struct Shield {
    /// The file.
    firewall: String,
    firewall_state: State,
}

impl Ruleset {
    /// What protects this one, if something does.
    pub(crate) fn shield(&self, kind: Kind, name: &str) -> Option<Shield> {
        let file = self.file_of(&Target::new(kind, name))?;
        Some(Shield {
            firewall: file.name.clone(),
            firewall_state: file.state,
        })
    }
}

// ─── The events ──────────────────────────────────────────────────────────────

/// What to show of the events, from a query string.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct Filter {
    hours: Option<u64>,
    outcome: Option<Outcome>,
    kind: Option<Kind>,
    name: Option<String>,
    /// Anywhere in an address, a country, a name, a request or a rule.
    text: Option<String>,
    limit: Option<usize>,
}

impl Filter {
    /// Read `hours=24&outcome=blocked`. What is not understood is an error.
    pub(crate) fn parse(query: &str) -> Result<Self, String> {
        let mut filter = Filter::default();
        for (key, value) in url::form_urlencoded::parse(query.as_bytes()) {
            if value.is_empty() {
                continue;
            }
            let bad = || format!("'{value}' is not a value of '{key}'");
            let word = || serde_json::Value::from(value.as_ref());
            match key.as_ref() {
                "hours" => filter.hours = Some(value.parse().map_err(|_| bad())?),
                "limit" => filter.limit = Some(value.parse().map_err(|_| bad())?),
                "outcome" => {
                    filter.outcome = Some(serde_json::from_value(word()).map_err(|_| bad())?)
                }
                "kind" => filter.kind = Some(serde_json::from_value(word()).map_err(|_| bad())?),
                "name" => filter.name = Some(value.into_owned()),
                "text" => filter.text = Some(value.to_lowercase()),
                _ => return Err(format!("there is no '{key}' to filter by")),
            }
        }
        Ok(filter)
    }

    fn since(&self) -> u64 {
        let hours = self.hours.unwrap_or(24).max(1);
        now().saturating_sub(hours.saturating_mul(HOUR).min(REMEMBERED))
    }
}

#[derive(Serialize)]
pub(crate) struct EventsView {
    /// Rows that match, shown or not.
    found: usize,
    /// Attempts in all of them.
    attempts: u64,
    rows: Vec<Row>,
}

#[derive(Serialize)]
pub(crate) struct SummaryView {
    since: u64,
    totals: Counts,
    hours: Vec<HourView>,
    ips: Vec<Top<Option<IpAddr>>>,
    countries: Vec<Top<Option<Code>>>,
    targets: Vec<Top<Target>>,
    requests: Vec<Top<String>>,
    rules: Vec<Top<String>>,
    /// Who is out now, the last to come back first.
    bans: Vec<BanView>,
}

#[derive(Serialize)]
struct BanView {
    /// An address, or a `/64`.
    source: String,
    country: Option<Code>,
    target: Target,
    /// Seconds.
    left: u64,
    /// Nobody is refused: `mode: monitor`.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    monitoring: bool,
}

#[derive(Serialize)]
struct HourView {
    at: u64,
    #[serde(flatten)]
    counts: Counts,
}

#[derive(Serialize)]
struct Top<T> {
    what: T,
    /// Of an address.
    #[serde(skip_serializing_if = "Option::is_none")]
    country: Option<Code>,
    count: u64,
}

fn top<T: Clone + Eq + std::hash::Hash>(
    rows: &[Row],
    what: impl Fn(&Row) -> Option<T>,
) -> Vec<Top<T>> {
    let mut counts: HashMap<T, u64> = HashMap::new();
    for row in rows {
        if let Some(what) = what(row) {
            *counts.entry(what).or_default() += row.count;
        }
    }
    let mut counts: Vec<_> = counts.into_iter().collect();
    counts.sort_by_key(|(_, count)| std::cmp::Reverse(*count));
    counts.truncate(MAX_TOP);
    counts
        .into_iter()
        .map(|(what, count)| Top {
            what,
            country: None,
            count,
        })
        .collect()
}

impl Firewall {
    pub(crate) fn events_view(&self, filter: &Filter) -> EventsView {
        let has = |text: &str, part: &str| text.to_lowercase().contains(part);
        let mut rows = self.events.rows(filter.since(), |attempt| {
            filter
                .outcome
                .is_none_or(|outcome| attempt.outcome == outcome)
                && filter.kind.is_none_or(|kind| attempt.target.kind == kind)
                && filter
                    .name
                    .as_ref()
                    .is_none_or(|name| *name == *attempt.target.name)
                && filter.text.as_ref().is_none_or(|text| {
                    has(&attempt.request, text)
                        || has(&attempt.rule, text)
                        || has(&attempt.target.name, text)
                        || attempt.ip.is_some_and(|ip| ip.to_string().contains(text))
                        || attempt.country.is_some_and(|code| has(code.as_str(), text))
                })
        });
        let (found, attempts) = (rows.len(), rows.iter().map(|row| row.count).sum());
        rows.truncate(filter.limit.unwrap_or(MAX_SHOWN).min(MAX_SHOWN));
        EventsView {
            found,
            attempts,
            rows,
        }
    }

    pub(crate) fn summary_view(&self, filter: &Filter) -> SummaryView {
        let since = filter.since();
        let rows = self.events.rows(since, |_| true);
        let hours = self.events.by_hour(since);
        let countries = self.events.by_country(since);
        let mut ips = top(&rows, |row| Some(row.attempt.ip));
        for ip in &mut ips {
            let row = rows.iter().find(|row| row.attempt.ip == ip.what);
            ip.country = row.and_then(|row| row.attempt.country);
        }
        SummaryView {
            since,
            totals: self.events.counts(since, |_| true),
            hours: hours
                .into_iter()
                .map(|(at, counts)| HourView { at, counts })
                .collect(),
            ips,
            countries: countries
                .into_iter()
                .take(MAX_TOP)
                .map(|(what, count)| Top {
                    what,
                    country: None,
                    count,
                })
                .collect(),
            targets: top(&rows, |row| Some(row.attempt.target.clone())),
            requests: top(&rows, |row| {
                Some(row.attempt.request.to_string()).filter(|request| !request.is_empty())
            }),
            rules: top(&rows, |row| Some(row.attempt.rule.to_string())),
            bans: self.rules().bans(),
        }
    }
}

impl Ruleset {
    fn bans(&self) -> Vec<BanView> {
        let now = Instant::now();
        let mut bans: Vec<BanView> = Vec::new();
        for (kind, policy) in self.policies() {
            bans.extend(
                policy
                    .bans(now)
                    .into_iter()
                    .map(|((name, ip), left)| BanView {
                        source: match ip {
                            IpAddr::V4(ip) => ip.to_string(),
                            IpAddr::V6(ip) => format!("{ip}/64"),
                        },
                        country: self.locate(ip).country,
                        target: Target { kind, name },
                        left: left.as_secs(),
                        monitoring: policy.mode == Mode::Monitor,
                    }),
            );
        }
        bans.sort_by_key(|ban| std::cmp::Reverse(ban.left));
        bans.truncate(MAX_SHOWN);
        bans
    }
}

// ─── What would happen ───────────────────────────────────────────────────────

/// A visitor that may not exist.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Question {
    pub(crate) target: Target,
    pub(crate) ip: IpAddr,
    /// A request target, where there are requests.
    pub(crate) path: Option<String>,
    /// The rest of the request, for the WAF.
    pub(crate) method: String,
    /// Each one as `Name: value`.
    pub(crate) headers: Vec<String>,
    pub(crate) body: Vec<u8>,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub(crate) struct Answer {
    pub(crate) verdict: Verdict,
    /// The file that decides; `None`: there are no rules about it.
    pub(crate) file: Option<String>,
    pub(crate) state: Option<State>,
    pub(crate) country: Option<Code>,
    pub(crate) continent: Option<Code>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) rule: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) status: Option<u16>,
    /// Every WAF rule that the request meets.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) waf: Vec<MetRule>,
}

/// A WAF rule, and why the request meets it.
#[derive(Debug, PartialEq, Eq, Serialize)]
pub(crate) struct MetRule {
    pub(crate) rule: &'static str,
    /// `count` or `block`.
    pub(crate) action: &'static str,
    /// The pattern, by its number in the OWASP CRS.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) crs: Option<u32>,
    /// The piece of the request.
    pub(crate) found: String,
}

impl From<Finding> for MetRule {
    fn from(finding: Finding) -> Self {
        MetRule {
            rule: finding.rule.rule().name,
            action: finding.action.name(),
            crs: Some(finding.pattern).filter(|number| *number > 0),
            found: finding.quote,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum Verdict {
    Allowed,
    Refused,
    /// `mode: monitor` lets it in.
    WouldBeRefused,
}

impl Ruleset {
    /// The file whose rules apply to `target`.
    fn file_of(&self, target: &Target) -> Option<&FileReport> {
        let files = &self.report.files;
        let own = About::One(target.kind, target.name.to_string());
        let own = files.iter().find(|file| file.about == own);
        own.or_else(|| {
            let rest = About::Rest(target.kind);
            files.iter().find(|file| file.about == rest)
        })
    }

    pub(crate) fn answer(&self, question: &Question) -> Answer {
        let source = self.source(question.ip);
        let file = self.file_of(&question.target);
        let Place { country, continent } = source.place;
        let mut answer = Answer {
            verdict: Verdict::Allowed,
            file: file.map(|file| file.name.clone()),
            state: file.map(|file| file.state),
            country,
            continent,
            rule: None,
            status: None,
            waf: Vec::new(),
        };
        let Some(policy) = self.of(question.target.kind, &question.target.name) else {
            return answer;
        };
        let banned = policy.banned(&question.target.name, &source, Instant::now());
        // Where paths have rules of their own, one is always asked for.
        let path = question.path.as_deref();
        let path = path.or_else(|| policy.has_paths().then_some("/"));
        let refusal = match path {
            _ if banned.is_some() => banned,
            Some(path) => match policy.judge(&source, path.as_bytes()) {
                Ok(applying) => {
                    let found = self.findings(question, &applying, &source);
                    let blocks = found.iter().find(|one| one.action == Action::Block);
                    let refusal =
                        blocks.map(|one| Refusal::new(one.rule.label(), applying.status()));
                    answer.waf = found.into_iter().map(MetRule::from).collect();
                    refusal
                }
                Err(refusal) => Some(refusal),
            },
            None => policy.general().refuses(&source),
        };
        if let Some(refusal) = refusal {
            answer.verdict = match policy.mode {
                Mode::Enforce => Verdict::Refused,
                Mode::Monitor => Verdict::WouldBeRefused,
            };
            answer.rule = Some(refusal.rule.to_string());
            let is_http = question.target.kind.is_http() || policy.has_paths();
            answer.status = is_http.then_some(refusal.status);
        }
        answer
    }

    /// Every WAF rule that the request in the question meets.
    fn findings(
        &self,
        question: &Question,
        applying: &Applying<'_>,
        source: &Source,
    ) -> Vec<Finding> {
        let Some(waf) = applying.waf(source) else {
            return Vec::new();
        };
        let listed = |list| self.is_listed(list, source.ip);
        let met = waf.head(&question.head(), &applying.readings, listed, true);
        let mut found = met.rules;
        if let Some(body) = met.body {
            let text = &question.body[..question.body.len().min(BODY_WINDOW)];
            let more = text.len() < question.body.len();
            found.extend(waf.body(&body, text, more, true));
        }
        found
    }
}

impl Firewall {
    pub(crate) fn answer(&self, question: &Question) -> Answer {
        self.rules().answer(question)
    }
}

impl Question {
    /// Read `kind=vhost&name=avic&ip=1.2.3.4&path=/admin`.
    pub(crate) fn parse(query: &str) -> Result<Self, String> {
        let (mut kind, mut name, mut ip, mut path) = (None, String::new(), None, None);
        for (key, value) in url::form_urlencoded::parse(query.as_bytes()) {
            match key.as_ref() {
                "kind" => {
                    let word = serde_json::Value::from(value.as_ref());
                    let read = serde_json::from_value(word);
                    kind = Some(read.map_err(|_| format!("there is no component '{value}'"))?);
                }
                "name" => name = value.trim().to_string(),
                "ip" => {
                    let read = value.trim().parse();
                    ip = Some(read.map_err(|_| format!("'{value}' is not an address"))?);
                }
                "path" => path = Some(value.trim().to_string()).filter(|path| !path.is_empty()),
                _ => return Err(format!("'{key}' is not part of a question")),
            }
        }
        let kind: Kind = kind.ok_or("say which component: kind=vhost, port, ...")?;
        let ip = ip.ok_or("say who: ip=1.2.3.4")?;
        Question::new(kind, &name, ip, path)
    }

    pub(crate) fn new(
        kind: Kind,
        name: &str,
        ip: IpAddr,
        path: Option<String>,
    ) -> Result<Self, String> {
        let name = match kind {
            Kind::Vhost | Kind::Jump => name.to_ascii_lowercase(),
            _ => name.to_string(),
        };
        if kind.has_names() == name.is_empty() {
            return Err(if name.is_empty() {
                "say which one: its name is missing".to_string()
            } else {
                "there is only one of these: it has no name".to_string()
            });
        }
        if path.as_ref().is_some_and(|path| !path.starts_with('/')) {
            return Err("a path starts with '/'".to_string());
        }
        Ok(Question {
            target: Target::new(kind, &name),
            ip,
            path: path.or_else(|| (kind == Kind::Vhost).then(|| "/".to_string())),
            method: "GET".to_string(),
            headers: Vec::new(),
            body: Vec::new(),
        })
    }

    /// As the visitor would send it. What is not said is what browsers send.
    fn head(&self) -> Vec<u8> {
        let path = self.path.as_deref().unwrap_or("/");
        let mut head = format!("{} {path} HTTP/1.1\r\nHost: example.com\r\n", self.method);
        let says = |name: &str| {
            self.headers.iter().any(|header| {
                let own = header.split(':').next().unwrap_or("");
                own.trim().eq_ignore_ascii_case(name)
            })
        };
        if !says("User-Agent") {
            head.push_str("User-Agent: Mozilla/5.0\r\n");
        }
        for header in &self.headers {
            head.push_str(header);
            head.push_str("\r\n");
        }
        if !self.body.is_empty() && !says("Content-Length") && !says("Transfer-Encoding") {
            head.push_str(&format!("Content-Length: {}\r\n", self.body.len()));
        }
        head.push_str("\r\n");
        head.into_bytes()
    }
}

#[cfg(test)]
mod tests;
