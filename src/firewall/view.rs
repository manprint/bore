//! The firewall as the dashboard shows it, and the answer to "what would happen
//! to this visitor". Read only: nothing here changes anything.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::net::IpAddr;
use std::time::SystemTime;

use serde::Serialize;
use tokio::time::Instant;

use super::config::{human, Entry, FileConfig, Kind, Mode, RateConfig, SetConfig, WafConfig};
use super::events::{now, Counts, Outcome, Period, Row, Target, HOUR, REMEMBERED};
use super::geo::{Code, Place};
use super::history::{Daily, DAY, MAX_DAYS};
use super::path::{covers, decoded};
use super::policy::{Applying, Policy, Refusal, Source, REPUTATION};
use super::store::{About, DataReport, FileReport, Ruleset, Says, State};
use super::traffic::Numbers;
use super::waf::catalog::{Action, Actions, RuleId};
use super::waf::{self, Finding, BODY_WINDOW};
use super::Firewall;

/// Rows of a page of events, unless fewer are asked for.
const MAX_SHOWN: usize = 500;
/// Entries of each "most often" list.
const MAX_TOP: usize = 10;
/// Different requests in the list of the most frequent: attackers rarely repeat
/// the same one, and the dashboard puts together those with the same purpose.
const MAX_REQUESTS: usize = 200;
/// Addresses in the detail of a component.
const MAX_VISITORS: usize = 200;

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
    /// What that is, for a default: the names without a file of their own.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    protects: Vec<String>,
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
            let there = kind.and_then(|kind| Some((kind, active.get(&kind)?)));
            let mut protects: Vec<String> = there
                .into_iter()
                .flat_map(|(kind, names)| names.iter().filter(move |name| covers(kind, name)))
                .cloned()
                .collect();
            let in_use = kind.is_none() || !protects.is_empty();
            if name.is_some() {
                protects.clear();
            }
            protects.sort();
            protects.dedup();
            protects.truncate(MAX_SHOWN);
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
                protects,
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
    /// Seconds since 1970, instead of `hours`.
    since: Option<u64>,
    until: Option<u64>,
    /// Of the history.
    days: Option<u64>,
    outcome: Option<Outcome>,
    kind: Option<Kind>,
    name: Option<String>,
    /// Anywhere in an address, a country, a name, a request or a rule.
    text: Option<String>,
    limit: Option<usize>,
    /// Rows before the first one of the page.
    offset: usize,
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
                "since" => filter.since = Some(value.parse().map_err(|_| bad())?),
                "until" => filter.until = Some(value.parse().map_err(|_| bad())?),
                "days" => filter.days = Some(value.parse().map_err(|_| bad())?),
                "limit" => filter.limit = Some(value.parse().map_err(|_| bad())?),
                "offset" => filter.offset = value.parse().map_err(|_| bad())?,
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
        let since = now().saturating_sub(hours.saturating_mul(HOUR).min(REMEMBERED));
        self.since.unwrap_or(since)
    }

    fn period(&self) -> Period {
        Period::since(self.since()).until(self.until)
    }

    /// The component it is about. The error says that there is none.
    pub(crate) fn target(&self) -> Result<Target, String> {
        let kind = self
            .kind
            .ok_or("say which component: kind=vhost, port, ...")?;
        // Checked and folded as in a question.
        let name = self.name.as_deref().unwrap_or("");
        let nobody = IpAddr::from([0, 0, 0, 0]);
        Question::new(kind, name, nobody, None).map(|question| question.target)
    }
}

#[derive(Serialize)]
pub(crate) struct EventsView {
    /// Whole hours, from here.
    since: u64,
    /// Rows that match, shown or not.
    found: usize,
    /// Attempts in all of them.
    attempts: u64,
    rows: Vec<Row>,
}

#[derive(Serialize)]
pub(crate) struct SummaryView {
    since: u64,
    /// Since when who comes is counted: what there was before is not known.
    counting_since: u64,
    #[serde(flatten)]
    numbers: Numbers,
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
    numbers: Numbers,
    #[serde(flatten)]
    counts: Counts,
}

/// Who came and what was met, hour by hour; the hours without any are left out.
fn hour_views(numbers: BTreeMap<u64, Numbers>, counts: Vec<(u64, Counts)>) -> Vec<HourView> {
    let empty = |at| HourView {
        at,
        numbers: Numbers::default(),
        counts: Counts::default(),
    };
    let mut hours: BTreeMap<u64, HourView> = BTreeMap::new();
    for (at, numbers) in numbers {
        hours.entry(at).or_insert_with(|| empty(at)).numbers = numbers;
    }
    for (at, counts) in counts {
        hours.entry(at).or_insert_with(|| empty(at)).counts = counts;
    }
    hours.into_values().collect()
}

#[derive(Serialize)]
struct Top<T> {
    what: T,
    /// Of an address.
    #[serde(skip_serializing_if = "Option::is_none")]
    country: Option<Code>,
    count: u64,
}

fn top<T: Clone + Ord + std::hash::Hash>(
    rows: &[Row],
    what: impl Fn(&Row) -> Option<T>,
) -> Vec<Top<T>> {
    top_of(MAX_TOP, rows, what)
}

fn top_of<T: Clone + Ord + std::hash::Hash>(
    most: usize,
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
    // Equal ones always in the same order, or they would move at every look.
    counts.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    counts.truncate(most);
    counts
        .into_iter()
        .map(|(what, count)| Top {
            what,
            country: None,
            count,
        })
        .collect()
}

/// Whether `part` is in a request, as it came or as the dashboard shows it.
fn is_in_request(request: &str, part: &str) -> bool {
    if request.to_lowercase().contains(part) {
        return true;
    }
    let plain = decoded(request.as_bytes(), |_| true);
    plain.len() < request.len()
        && String::from_utf8_lossy(&plain)
            .to_lowercase()
            .contains(part)
}

fn top_ips(rows: &[Row]) -> Vec<Top<Option<IpAddr>>> {
    let mut ips = top(rows, |row| Some(row.attempt.ip));
    for ip in &mut ips {
        let row = rows.iter().find(|row| row.attempt.ip == ip.what);
        ip.country = row.and_then(|row| row.attempt.country);
    }
    ips
}

fn top_requests(rows: &[Row]) -> Vec<Top<String>> {
    top_of(MAX_REQUESTS, rows, |row| {
        Some(row.attempt.request.to_string()).filter(|request| !request.is_empty())
    })
}

impl Firewall {
    pub(crate) fn events_view(&self, filter: &Filter) -> EventsView {
        let has = |text: &str, part: &str| text.to_lowercase().contains(part);
        let period = filter.period();
        let rows = self.events.rows(period, |attempt| {
            filter
                .outcome
                .is_none_or(|outcome| attempt.outcome == outcome)
                && filter.kind.is_none_or(|kind| attempt.target.kind == kind)
                && filter
                    .name
                    .as_ref()
                    .is_none_or(|name| *name == *attempt.target.name)
                && filter.text.as_ref().is_none_or(|text| {
                    is_in_request(&attempt.request, text)
                        || has(&attempt.rule, text)
                        || has(&attempt.target.name, text)
                        || attempt.ip.is_some_and(|ip| ip.to_string().contains(text))
                        || attempt.country.is_some_and(|code| has(code.as_str(), text))
                })
        });
        let (found, attempts) = (rows.len(), rows.iter().map(|row| row.count).sum());
        let limit = filter.limit.unwrap_or(MAX_SHOWN).min(MAX_SHOWN);
        let rows = rows.into_iter().skip(filter.offset).take(limit).collect();
        EventsView {
            since: period.start(),
            found,
            attempts,
            rows,
        }
    }

    pub(crate) fn summary_view(&self, filter: &Filter) -> SummaryView {
        let period = filter.period();
        let rows = self.events.rows(period, |_| true);
        let hours = self.traffic.by_hour(period, |_| true);
        let mut numbers = Numbers::default();
        hours.values().for_each(|hour| numbers.add(*hour));
        let countries = self.events.by_country(period);
        let ips = top_ips(&rows);
        SummaryView {
            since: period.start(),
            counting_since: self.traffic.started,
            numbers,
            totals: self.events.counts(period, |_| true),
            hours: hour_views(hours, self.events.by_hour(period)),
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
            requests: top_requests(&rows),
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
        bans.sort_by(|a, b| {
            let (one, other) = ((&a.target, &a.source), (&b.target, &b.source));
            b.left.cmp(&a.left).then(one.cmp(&other))
        });
        bans.truncate(MAX_SHOWN);
        bans
    }
}

// ─── A year of days ──────────────────────────────────────────────────────────

#[derive(Serialize)]
pub(crate) struct HistoryView {
    /// The start of the first day, in seconds since 1970. Days are those of UTC.
    since: u64,
    counting_since: u64,
    #[serde(flatten)]
    numbers: Numbers,
    totals: Counts,
    /// Those without anything are left out. `at` is their start.
    days: Vec<HourView>,
    countries: Vec<CountryView>,
    rules: Vec<Top<String>>,
    targets: Vec<PastView>,
}

#[derive(Serialize)]
struct PastView {
    what: Target,
    #[serde(flatten)]
    numbers: Numbers,
    met: Counts,
}

impl Firewall {
    /// The last days of everything, or of the `kind` and `name` of the filter.
    pub(crate) fn history_view(&self, filter: &Filter) -> HistoryView {
        let count = filter.days.unwrap_or(30).clamp(1, MAX_DAYS);
        let today = now() / DAY;
        let last = self.history.last(count, &self.events, &self.traffic);
        let wanted = |daily: &Daily| {
            let Target { kind, name } = &daily.target;
            filter.kind.is_none_or(|wanted| wanted == *kind)
                && filter.name.as_ref().is_none_or(|wanted| **wanted == **name)
        };
        let mut days = Vec::new();
        let mut targets: HashMap<Target, Daily> = HashMap::new();
        for (day, all) in last {
            let mut view = HourView {
                at: day * DAY,
                numbers: Numbers::default(),
                counts: Counts::default(),
            };
            for daily in all.into_iter().filter(wanted) {
                view.numbers.add(daily.numbers);
                view.counts.add_all(&daily.met);
                match targets.get_mut(&daily.target) {
                    Some(known) => known.add(daily),
                    None => {
                        targets.insert(daily.target.clone(), daily);
                    }
                }
            }
            if view.numbers != Numbers::default() || view.counts != Counts::default() {
                days.push(view);
            }
        }
        let (mut numbers, mut totals) = (Numbers::default(), Counts::default());
        let mut countries: HashMap<Option<Code>, Numbers> = HashMap::new();
        let mut rules: HashMap<std::sync::Arc<str>, u64> = HashMap::new();
        let mut past = Vec::with_capacity(targets.len());
        for (what, daily) in targets {
            numbers.add(daily.numbers);
            totals.add_all(&daily.met);
            for (country, of_country) in daily.countries {
                countries.entry(country).or_default().add(of_country);
            }
            for (rule, count) in daily.rules {
                *rules.entry(rule).or_default() += count;
            }
            past.push(PastView {
                what,
                numbers: daily.numbers,
                met: daily.met,
            });
        }
        past.sort_by(|a, b| {
            let weight = |one: &PastView| (one.met.total(), one.numbers.came);
            let names = (a.what.kind, &a.what.name).cmp(&(b.what.kind, &b.what.name));
            weight(b).cmp(&weight(a)).then(names)
        });
        past.truncate(MAX_SHOWN);
        let mut countries: Vec<_> = countries.into_iter().collect();
        countries.sort_by(|a, b| b.1.came.cmp(&a.1.came).then(a.0.cmp(&b.0)));
        let mut rules: Vec<_> = rules.into_iter().collect();
        rules.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        rules.truncate(MAX_TOP);
        HistoryView {
            since: (today + 1).saturating_sub(count) * DAY,
            counting_since: self.traffic.started,
            numbers,
            totals,
            days,
            countries: countries
                .into_iter()
                .map(|(country, numbers)| CountryView { country, numbers })
                .collect(),
            rules: rules
                .into_iter()
                .map(|(rule, count)| Top {
                    what: rule.to_string(),
                    country: None,
                    count,
                })
                .collect(),
            targets: past,
        }
    }
}

// ─── One component, in depth ─────────────────────────────────────────────────

/// Every component of a kind, in a few words each.
#[derive(Serialize)]
pub(crate) struct ComponentsView {
    since: u64,
    counting_since: u64,
    components: Vec<ComponentView>,
}

#[derive(Serialize)]
struct ComponentView {
    name: String,
    /// It is there now.
    here: bool,
    /// The file that protects it; `None`: no rules are about it.
    file: Option<String>,
    /// That file is about it alone.
    own_file: bool,
    state: Option<State>,
    #[serde(flatten)]
    numbers: Numbers,
    /// Addresses.
    visitors: usize,
    met: Counts,
    /// When a rule was last met, in seconds since 1970.
    last: Option<u64>,
    waf: WafCounts,
    /// Addresses that are out now, or would be.
    banned: usize,
}

/// How many WAF rules have each action, on the whole component.
#[derive(Default, Serialize)]
struct WafCounts {
    block: usize,
    count: usize,
    disabled: usize,
}

impl WafCounts {
    fn new(actions: Option<&Actions>) -> Self {
        let mut counts = WafCounts::default();
        for id in RuleId::all() {
            match action_of(actions, id) {
                Action::Block => counts.block += 1,
                Action::Count => counts.count += 1,
                Action::Disabled => counts.disabled += 1,
            }
        }
        counts
    }
}

fn action_of(actions: Option<&Actions>, id: RuleId) -> Action {
    actions.map_or(Action::Disabled, |actions| actions.of(id))
}

/// Everything there is to know about a component.
#[derive(Serialize)]
pub(crate) struct DetailView {
    kind: Kind,
    name: String,
    since: u64,
    counting_since: u64,
    file: Option<ProtectionView>,
    /// What applies to each path, with what comes from above; the whole component
    /// first.
    zones: Vec<ZoneView>,
    waf: Vec<WafRuleView>,
    #[serde(flatten)]
    numbers: Numbers,
    met: Counts,
    hours: Vec<HourView>,
    countries: Vec<CountryView>,
    /// Addresses that came; not all of them are in `visitors`.
    visitors_found: usize,
    visitors: Vec<VisitorView>,
    ips: Vec<Top<Option<IpAddr>>>,
    requests: Vec<Top<String>>,
    rules: Vec<Top<String>>,
    bans: Vec<BanView>,
}

/// The file that protects it.
#[derive(Serialize)]
struct ProtectionView {
    file: String,
    /// It is about this component alone, not about all those without a file.
    own_file: bool,
    state: State,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    loaded: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    rules: Option<RulesOf>,
    /// The file as it is now, comments and all.
    #[serde(skip_serializing_if = "Option::is_none")]
    text: Option<String>,
}

#[derive(Default, Serialize)]
struct ZoneView {
    /// As written; empty for the whole component.
    path: String,
    status: u16,
    /// `None`: everyone.
    allow: Option<Vec<String>>,
    deny: Vec<String>,
    /// Each one counts on its own.
    rate_limits: Vec<String>,
    waf_except: Vec<String>,
    waf: WafCounts,
    /// The WAF rules that do something else than on the whole component.
    waf_changes: BTreeMap<&'static str, &'static str>,
}

#[derive(Serialize)]
struct WafRuleView {
    set: &'static str,
    rule: &'static str,
    place: &'static str,
    about: String,
    /// On the whole component.
    action: &'static str,
    /// AWS only counts it: `block` on the whole group does not reach it.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    count_by_default: bool,
    met: Counts,
    #[serde(skip_serializing_if = "Option::is_none")]
    last: Option<u64>,
}

#[derive(Serialize)]
struct CountryView {
    country: Option<Code>,
    #[serde(flatten)]
    numbers: Numbers,
}

#[derive(Serialize)]
struct VisitorView {
    ip: IpAddr,
    country: Option<Code>,
    /// Since it first came.
    #[serde(flatten)]
    numbers: Numbers,
    first: u64,
    last: u64,
    /// The lists of bad addresses it is in.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    listed: Vec<&'static str>,
    /// Why the rules in force keep it out whatever it asks for, if they do.
    #[serde(skip_serializing_if = "Option::is_none")]
    kept_out: Option<String>,
}

fn zone_views(config: &FileConfig, policy: &Policy) -> Vec<ZoneView> {
    let mut zones: Vec<ZoneView> = Vec::with_capacity(config.paths.len() + 1);
    let mut whole: Option<&Actions> = None;
    for (at, (path, actions)) in policy.waf_by_path().enumerate() {
        let mut zone = ZoneView {
            status: config.status.code(),
            allow: config.allow.as_deref().map(texts),
            deny: texts(&config.deny),
            rate_limits: config.rate_limit.iter().map(rate_text).collect(),
            waf_except: config.waf.except.as_deref().map(texts).unwrap_or_default(),
            waf: WafCounts::new(actions),
            ..ZoneView::default()
        };
        if at == 0 {
            whole = actions;
        } else {
            // From the top down, as `Policy` does: the nearest comes last.
            let mut above: Vec<_> = config.paths.iter().collect();
            above.retain(|above| covers(&above.path, path));
            above.sort_by_key(|above| above.path.len());
            for above in above {
                zone.path.clone_from(&above.text);
                zone.status = above.status.map_or(zone.status, |status| status.code());
                zone.allow = above.allow.as_deref().map(texts).or(zone.allow);
                zone.deny.extend(texts(&above.deny));
                zone.rate_limits
                    .extend(above.rate_limit.iter().map(rate_text));
                if let Some(except) = &above.waf.except {
                    zone.waf_except = texts(except);
                }
            }
            zone.waf_changes = RuleId::all()
                .map(|id| (id, action_of(actions, id)))
                .filter(|(id, action)| *action != action_of(whole, *id))
                .map(|(id, action)| (id.rule().name, action.name()))
                .collect();
        }
        zones.push(zone);
    }
    zones
}

impl Firewall {
    /// Every `kind` that is there now, has a file, or was asked for.
    pub(crate) fn components_view(
        &self,
        kind: Kind,
        filter: &Filter,
        here: &[String],
    ) -> ComponentsView {
        let period = filter.period();
        let rules = self.rules();
        let mut names: BTreeSet<String> = here.iter().cloned().collect();
        names.extend(
            rules
                .report
                .files
                .iter()
                .filter_map(|file| match &file.about {
                    About::One(on, name) if *on == kind => Some(name.clone()),
                    _ => None,
                }),
        );
        let seen = self.events.targets(period).into_iter();
        let seen = seen.chain(self.traffic.targets());
        names.extend(
            seen.filter(|target| target.kind == kind)
                .map(|target| target.name.to_string()),
        );
        let mut components: Vec<ComponentView> = names
            .into_iter()
            .map(|name| self.component(&rules, kind, name, period, here))
            .collect();
        // What is there first, each group by name.
        components.sort_by_key(|component| !component.here);
        components.truncate(MAX_SHOWN);
        ComponentsView {
            since: period.start(),
            counting_since: self.traffic.started,
            components,
        }
    }

    fn component(
        &self,
        rules: &Ruleset,
        kind: Kind,
        name: String,
        period: Period,
        here: &[String],
    ) -> ComponentView {
        let target = Target::new(kind, &name);
        let file = rules.file_of(&target);
        let policy = rules.of(kind, &name);
        let comings = self.traffic.known(&target);
        let bans = policy.map(|policy| policy.bans(Instant::now()));
        let rows = self.events.rows(period, |attempt| attempt.target == target);
        ComponentView {
            here: here.contains(&name),
            file: file.map(|file| file.name.clone()),
            own_file: rules.has_own(kind, &name),
            state: file.map(|file| file.state),
            numbers: comings
                .as_ref()
                .map(|comings| comings.total(period))
                .unwrap_or_default(),
            visitors: comings.map_or(0, |comings| comings.visitors(period).len()),
            met: self.events.counts(period, |on| *on == target),
            last: rows.first().map(|row| row.last),
            waf: WafCounts::new(policy.and_then(|policy| policy.waf_by_path().next()?.1)),
            banned: bans.map_or(0, |bans| {
                bans.iter()
                    .filter(|((on, _), _)| *on == target.name)
                    .count()
            }),
            name,
        }
    }

    pub(crate) fn detail_view(&self, target: &Target, filter: &Filter) -> DetailView {
        let period = filter.period();
        let rules = self.rules();
        let file = rules.file_of(target);
        let policy = rules.of(target.kind, &target.name);
        let config = file.and_then(|file| match &file.says {
            Some(Says::Rules(config)) => Some(config),
            _ => None,
        });
        let rows = self
            .events
            .rows(period, |attempt| attempt.target == *target);
        let on_target = |on: &Target| on == target;
        let comings = self.traffic.known(target);
        let whole = policy.and_then(|policy| policy.waf_by_path().next()?.1);
        let mut bans = rules.bans();
        bans.retain(|ban| ban.target == *target);

        let mut visitors: Vec<VisitorView> = comings
            .iter()
            .flat_map(|comings| comings.visitors(period))
            .map(|(ip, visitor)| VisitorView {
                ip,
                country: visitor.country,
                numbers: visitor.numbers,
                first: visitor.first,
                last: visitor.last,
                listed: Vec::new(),
                kept_out: None,
            })
            .collect();
        let visitors_found = visitors.len();
        // Who has something to be looked at first, then who came most.
        visitors.sort_by_key(|one| {
            let Numbers { came, refused } = one.numbers;
            (std::cmp::Reverse((refused, came)), one.ip)
        });
        visitors.truncate(MAX_VISITORS);
        for one in &mut visitors {
            let source = rules.source(one.ip);
            let lists = REPUTATION.iter().enumerate();
            one.listed = lists
                .filter(|(list, _)| rules.is_listed(*list, source.ip))
                .map(|(_, name)| name.trim_end_matches(".txt"))
                .collect();
            let refusal = policy.and_then(|policy| policy.refuses_everywhere(&source));
            one.kept_out = refusal.map(|refusal| refusal.rule.to_string());
        }

        DetailView {
            kind: target.kind,
            name: target.name.to_string(),
            since: period.start(),
            counting_since: self.traffic.started,
            file: file.map(|file| ProtectionView {
                file: file.name.clone(),
                own_file: file.about != About::Rest(target.kind),
                state: file.state,
                error: file.error.as_ref().map(|err| err.to_string()),
                loaded: seconds(file.loaded),
                rules: config.map(|config| RulesOf::from(&**config)),
                text: file.text.as_deref().map(str::to_string),
            }),
            zones: match (config, policy) {
                (Some(config), Some(policy)) => zone_views(config, policy),
                _ => Vec::new(),
            },
            waf: RuleId::all()
                .map(|id| waf_rule_view(id, action_of(whole, id), &rows))
                .collect(),
            numbers: comings
                .as_ref()
                .map(|comings| comings.total(period))
                .unwrap_or_default(),
            met: self.events.counts(period, on_target),
            hours: hour_views(
                self.traffic.by_hour(period, on_target),
                self.events.by_hour_of(period, on_target),
            ),
            countries: comings
                .iter()
                .flat_map(|comings| comings.by_country(period))
                .map(|(country, numbers)| CountryView { country, numbers })
                .collect(),
            visitors_found,
            visitors,
            ips: top_ips(&rows),
            requests: top_requests(&rows),
            rules: top(&rows, |row| Some(row.attempt.rule.to_string())),
            bans,
        }
    }
}

fn waf_rule_view(id: RuleId, action: Action, rows: &[Row]) -> WafRuleView {
    let rule = id.rule();
    let mut met = Counts::default();
    let mut last = None;
    // The latest row comes first.
    for row in rows.iter().filter(|row| *row.attempt.rule == *rule.name) {
        met.add(row.attempt.outcome, row.count);
        last = last.or(Some(row.last));
    }
    WafRuleView {
        set: rule.set.name(),
        rule: rule.name,
        place: rule.place(),
        about: rule.about(),
        action: action.name(),
        count_by_default: rule.count_by_default,
        met,
        last,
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
    pub(crate) fn file_of(&self, target: &Target) -> Option<&FileReport> {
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
