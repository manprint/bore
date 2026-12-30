//! A file made ready to decide.
//!
//! Decisions are pure, without clock or I/O: the server, `bore firewall check`
//! and the test in the dashboard ask the same functions, so what a test says is
//! what happens. Limits and bans, which depend on what came before, are asked
//! about apart.

use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;

use tokio::time::Instant;

use super::config::{
    human, unknown_list, BanConfig, ConfigError, Entry, FileConfig, Lists, Mode, PathConfig,
    RateConfig, Status, WafConfig, Who,
};
use super::geo::{Code, Place};
use super::limiter::{Caller, Counters};
use super::net::{Network, NetworkSet, PRIVATE};
use super::path::{covers, readings, Unreadable};
use super::waf::catalog::{Action, Actions, Family, RuleSet};
use super::waf::Checks;

/// Who is at the other end.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Source {
    pub(crate) ip: IpAddr,
    pub(crate) place: Place,
}

/// Why someone is not let in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Refusal {
    /// The rule, in the words of the file.
    pub(crate) rule: Arc<str>,
    /// Of the HTTP answer, where there is one.
    pub(crate) status: u16,
    /// For how long, when it is not for good.
    pub(crate) wait: Option<Duration>,
}

impl Refusal {
    pub(crate) fn new(rule: Arc<str>, status: u16) -> Self {
        Refusal {
            rule,
            status,
            wait: None,
        }
    }
}

/// What the files refer to without holding it.
pub(crate) struct Data<'a> {
    pub(crate) lists: &'a Lists,
    /// There is a country database.
    pub(crate) countries: bool,
    /// Which of the address lists of the WAF there are.
    pub(crate) reputation: [bool; 3],
}

/// The files, in `reputation/`, of the rules about addresses.
pub(crate) const REPUTATION: [&str; 3] = ["attackers.txt", "scanners.txt", "ddos.txt"];

/// The rules of one component.
#[derive(Debug)]
pub(crate) struct Policy {
    pub(crate) mode: Mode,
    ban: Option<Ban>,
    /// Longest path first; the last one is the rest of the component.
    zones: Vec<Zone>,
    counters: Counters,
}

#[derive(Debug)]
struct Ban {
    config: BanConfig,
    except: Matcher,
    rule: Arc<str>,
}

/// Everything that applies to one path and to what is under it.
#[derive(Debug, Default)]
pub(crate) struct Zone {
    /// Folded, without the final slash; empty for the whole component.
    path: String,
    /// From the nearest path that has one.
    allow: Option<(Arc<Matcher>, Arc<str>)>,
    /// From every path above, and the general one.
    deny: Vec<Arc<Matcher>>,
    status: Status,
    /// `None` when no rule is turned on.
    waf: Option<Arc<Checks>>,
    /// Whose requests the WAF does not look at.
    waf_except: Option<Arc<Matcher>>,
    /// Limits that count here, by their place in the file.
    pub(crate) rates: Vec<Arc<Rate>>,
}

/// A limit, counted on its own.
#[derive(Debug)]
pub(crate) struct Rate {
    /// Which one it is in the file.
    pub(crate) id: usize,
    pub(crate) config: RateConfig,
    pub(crate) except: Matcher,
    pub(crate) rule: Arc<str>,
}

impl Policy {
    pub(crate) fn new(config: &FileConfig, data: &Data<'_>) -> Result<Self, ConfigError> {
        let general = Scope {
            path: "",
            status: Some(config.status),
            allow: config.allow.as_deref(),
            deny: &config.deny,
            waf: &config.waf,
            rate: config.rate_limit.as_ref(),
        }
        .compile(0, data)?;
        let mut scopes = vec![general];
        let mut paths: Vec<_> = config.paths.iter().collect();
        paths.sort_by_key(|path| path.path.len());
        for (at, path) in paths.into_iter().enumerate() {
            scopes.push(Scope::from(path).compile(at + 1, data)?);
        }
        // Shortest first: what is above comes before what is below.
        let mut zones: Vec<Zone> = Vec::with_capacity(scopes.len());
        for scope in &scopes {
            let mut zone = Zone {
                path: scope.path.clone(),
                ..Zone::default()
            };
            let mut actions = Actions::default();
            for above in scopes
                .iter()
                .filter(|above| covers(&above.path, &scope.path))
            {
                above.apply(&mut zone, &mut actions);
            }
            zone.waf = actions.any().then(|| Arc::new(Checks::new(actions)));
            zones.push(zone);
        }
        zones.reverse();
        let ban = config
            .ban
            .as_ref()
            .map(|ban| {
                Ok(Ban {
                    except: Matcher::new(&ban.except, "", data)?,
                    rule: format!(
                        "ban for {} after {} in {}",
                        human(ban.lasts),
                        ban.after,
                        human(ban.within)
                    )
                    .into(),
                    config: ban.clone(),
                })
            })
            .transpose()?;
        Ok(Policy {
            mode: config.mode,
            ban,
            zones,
            counters: Counters::default(),
        })
    }

    /// For a file that has never been right: a protection that is only believed
    /// to be there is worse than a service that is down.
    pub(crate) fn closed() -> Self {
        let everyone = Matcher {
            any: Some(0),
            labels: vec!["the file of its rules is not valid".into()],
            ..Matcher::default()
        };
        Policy::with(vec![Arc::new(everyone)])
    }

    /// For a file that has never been right, but asks to refuse nothing.
    pub(crate) fn open() -> Self {
        Policy::with(Vec::new())
    }

    fn with(deny: Vec<Arc<Matcher>>) -> Self {
        Policy {
            mode: Mode::Enforce,
            ban: None,
            zones: vec![Zone {
                deny,
                ..Zone::default()
            }],
            counters: Counters::default(),
        }
    }

    /// Different paths have different rules.
    pub(crate) fn has_paths(&self) -> bool {
        self.zones.len() > 1
    }

    /// What applies to a request target as received, or why it cannot be told.
    pub(crate) fn applying_to(&self, target: &[u8]) -> Result<Applying<'_>, Unreadable> {
        if !self.has_paths() {
            return Ok(self.whole());
        }
        let readings = readings(target)?;
        let mut zones = self.zones(&readings).into_iter();
        Ok(Applying {
            zone: zones.next().unwrap_or_else(|| self.general()),
            others: zones.collect(),
            readings,
        })
    }

    /// What applies where no path is told from another.
    pub(crate) fn whole(&self) -> Applying<'_> {
        Applying {
            zone: self.general(),
            others: Vec::new(),
            readings: Vec::new(),
        }
    }

    /// Why `source` may not ask for `target`, a request target as received, or
    /// what else applies to its request.
    pub(crate) fn judge(&self, source: &Source, target: &[u8]) -> Result<Applying<'_>, Refusal> {
        let applying = self.applying_to(target).map_err(|why| {
            // Who gets nowhere is told so.
            let refusal = self.refuses_everywhere(source);
            refusal.unwrap_or_else(|| match why {
                Unreadable::TooLong => Refusal::new("the path is too long".into(), 414),
                Unreadable::Ambiguous => {
                    Refusal::new("the path can be read in too many ways".into(), 400)
                }
            })
        })?;
        let refusal = applying.zones().find_map(|zone| zone.refuses(source));
        refusal.map_or(Ok(applying), Err)
    }

    /// What applies to the component as a whole.
    pub(crate) fn general(&self) -> &Zone {
        &self.zones[self.zones.len() - 1]
    }

    /// The WAF rules on in each path of the file, folded and without the final
    /// slash, with what is above it; the whole component first.
    pub(crate) fn waf_by_path(&self) -> impl Iterator<Item = (&str, Option<&Actions>)> {
        let zones = self.zones.iter().rev();
        zones.map(|zone| (&*zone.path, zone.waf.as_ref().map(|waf| waf.actions())))
    }

    /// What applies to each reading of a path, once.
    pub(crate) fn zones(&self, readings: &[String]) -> Vec<&Zone> {
        let mut found: Vec<&Zone> = Vec::with_capacity(1);
        for reading in readings {
            let zone = self
                .zones
                .iter()
                .find(|zone| covers(&zone.path, reading))
                .unwrap_or_else(|| self.general());
            if !found.iter().any(|other| std::ptr::eq(*other, zone)) {
                found.push(zone);
            }
        }
        found
    }

    /// Why `source` may not connect, where what it asks for is not known.
    pub(crate) fn refuses_connection(&self, source: &Source) -> Option<Refusal> {
        let refusal = self.general().refuses(source);
        refusal.or_else(|| {
            let rule = "paths: this port takes HTTP requests only";
            let only = Refusal::new(rule.into(), self.general().status.code());
            self.has_paths().then_some(only)
        })
    }

    /// Why `source` cannot reach any path, if it cannot.
    pub(crate) fn refuses_everywhere(&self, source: &Source) -> Option<Refusal> {
        let mut refusals = self.zones.iter().map(|zone| zone.refuses(source));
        // The general one is the last: it says best why.
        let mut last = refusals.next().flatten()?;
        for refusal in refusals {
            last = refusal?;
        }
        Some(last)
    }

    /// Why `source` is kept out of `name` whatever it asks for, when it has been
    /// refused too often.
    pub(crate) fn banned(&self, name: &Arc<str>, source: &Source, now: Instant) -> Option<Refusal> {
        let ban = self.ban.as_ref()?;
        let until = self.counters.banned(&caller(name, source), now)?;
        Some(Refusal {
            wait: Some(until - now),
            ..Refusal::new(ban.rule.clone(), self.general().status.code())
        })
    }

    /// Count something that `source` may do, unless that is more than it may do.
    pub(crate) fn take(
        &self,
        name: &Arc<str>,
        source: &Source,
        applying: &Applying<'_>,
        now: Instant,
    ) -> Result<(), Refusal> {
        let mut rates: Vec<&Rate> = Vec::new();
        for rate in applying.zones().flat_map(|zone| &zone.rates) {
            let is_known = rates.iter().any(|known| known.id == rate.id);
            if !is_known && rate.except.find(source).is_none() {
                rates.push(rate);
            }
        }
        if rates.is_empty() {
            return Ok(());
        }
        let taken = self.counters.take(&caller(name, source), &rates, now);
        taken.map_err(|(rate, wait)| Refusal {
            wait: Some(wait),
            ..Refusal::new(rate.rule.clone(), 429)
        })
    }

    /// Whether refusing `source` leads anywhere.
    pub(crate) fn may_ban(&self, source: &Source) -> bool {
        let ban = self.ban.as_ref();
        ban.is_some_and(|ban| ban.except.find(source).is_none())
    }

    /// `source` was refused. When that was once too many, the ban that begins.
    pub(crate) fn offend(&self, name: &Arc<str>, source: &Source, now: Instant) -> Option<&str> {
        let ban = self.ban.as_ref().filter(|_| self.may_ban(source))?;
        let begins = self
            .counters
            .offend(&caller(name, source), &ban.config, now);
        begins.then_some(&*ban.rule)
    }

    /// Who is banned, from which of the components of this file, and for how
    /// long still.
    pub(crate) fn bans(&self, now: Instant) -> Vec<(Caller, Duration)> {
        let bans = self.counters.bans(now).into_iter();
        bans.map(|(who, until)| (who, until - now)).collect()
    }

    /// Keep `source` out for `left` more, as an earlier server did.
    pub(crate) fn restore_ban(
        &self,
        name: &Arc<str>,
        source: &Source,
        left: Duration,
        now: Instant,
    ) {
        if let Some(ban) = self.ban.as_ref().filter(|_| self.may_ban(source)) {
            let until = now + left.min(ban.config.lasts);
            self.counters
                .restore(caller(name, source), &ban.config, until, now);
        }
    }
}

/// Limits and bans are for an address or, with IPv6, for a `/64`: a single host
/// usually has a whole one.
fn caller(name: &Arc<str>, source: &Source) -> Caller {
    (name.clone(), crate::limits::source(source.ip))
}

/// What applies to one request: nearly always the rules of one path, of more when
/// the path can be read in more ways.
#[derive(Debug)]
pub(crate) struct Applying<'p> {
    zone: &'p Zone,
    others: Vec<&'p Zone>,
    /// Of the path, when they were needed.
    pub(crate) readings: Vec<String>,
}

impl<'p> Applying<'p> {
    fn zones(&self) -> impl Iterator<Item = &'p Zone> + '_ {
        std::iter::once(self.zone).chain(self.others.iter().copied())
    }

    /// The WAF rules for a request of `source`: of all that apply, the
    /// strictest.
    pub(crate) fn waf(&self, source: &Source) -> Option<Arc<Checks>> {
        let watches = |zone: &&Zone| {
            let except = zone.waf_except.as_ref();
            except.is_none_or(|except| except.find(source).is_none())
        };
        let mut all = self.zones().filter(watches).filter_map(|z| z.waf.as_ref());
        let first = all.next()?;
        Some(all.fold(first.clone(), |strictest, other| {
            let actions = strictest.actions().strictest(other.actions());
            Arc::new(Checks::new(actions))
        }))
    }

    /// Of the answer to a request that is refused for what it has in it.
    pub(crate) fn status(&self) -> u16 {
        self.zone.status.code()
    }
}

impl Zone {
    /// Why `source` is not let in here, if it is not.
    pub(crate) fn refuses(&self, source: &Source) -> Option<Refusal> {
        let rule = match self.deny.iter().find_map(|deny| deny.find(source)) {
            Some(rule) => rule,
            None => match &self.allow {
                Some((allow, missing)) if allow.find(source).is_none() => missing,
                _ => return None,
            },
        };
        Some(Refusal::new(rule.clone(), self.status.code()))
    }
}

/// The keys that the top of a file and each of its paths have in common.
struct Scope<'a> {
    path: &'a str,
    status: Option<Status>,
    allow: Option<&'a [Entry]>,
    deny: &'a [Entry],
    waf: &'a WafConfig,
    rate: Option<&'a RateConfig>,
}

impl<'a> From<&'a PathConfig> for Scope<'a> {
    fn from(path: &'a PathConfig) -> Self {
        Scope {
            path: &path.path,
            status: path.status,
            allow: path.allow.as_deref(),
            deny: &path.deny,
            waf: &path.waf,
            rate: path.rate_limit.as_ref(),
        }
    }
}

/// The rules about addresses need their lists.
fn has_its_lists(waf: &WafConfig, data: &Data<'_>) -> Result<(), ConfigError> {
    let Some(group) = waf.sets.get(&RuleSet::IpReputation) else {
        return Ok(());
    };
    let asks = |action: Action| action != Action::Disabled;
    if group.action.is_some_and(asks) && data.reputation == [false; 3] {
        return Err(ConfigError::at(
            group.line,
            "`ip-reputation` needs lists of addresses, and there are none: \
             `bore firewall update` downloads them",
        ));
    }
    for (id, action, line) in &group.rules {
        let Family::Listed(list) = id.rule().family else {
            continue;
        };
        if asks(*action) && !data.reputation[list] {
            return Err(ConfigError::at(
                *line,
                format!(
                    "{} needs reputation/{}, and there is none",
                    id.rule().name,
                    REPUTATION[list]
                ),
            ));
        }
    }
    Ok(())
}

struct Compiled<'a> {
    path: String,
    status: Option<Status>,
    allow: Option<(Arc<Matcher>, Arc<str>)>,
    deny: Option<Arc<Matcher>>,
    waf: &'a WafConfig,
    waf_except: Option<Arc<Matcher>>,
    rate: Option<(RateConfig, Matcher, Arc<str>, usize)>,
}

impl<'a> Scope<'a> {
    fn compile(self, id: usize, data: &Data<'_>) -> Result<Compiled<'a>, ConfigError> {
        has_its_lists(self.waf, data)?;
        // `/admin ` before the rule; nothing for the general ones.
        let at = match (id, self.path) {
            (0, _) => String::new(),
            (_, "") => "/ ".to_string(),
            (_, path) => format!("{path} "),
        };
        let rule = |text: &str| Arc::<str>::from(format!("{at}{text}"));
        Ok(Compiled {
            path: self.path.to_string(),
            status: self.status,
            allow: self
                .allow
                .map(|allow| {
                    let matcher = Matcher::new(allow, "", data)?;
                    Ok((Arc::new(matcher), rule("not in allow")))
                })
                .transpose()?,
            deny: match self.deny {
                [] => None,
                deny => Some(Arc::new(Matcher::new(deny, &format!("{at}deny "), data)?)),
            },
            waf: self.waf,
            waf_except: self
                .waf
                .except
                .as_ref()
                .map(|except| Matcher::new(except, "", data).map(Arc::new))
                .transpose()?,
            rate: self
                .rate
                .map(|rate| {
                    let except = Matcher::new(&rate.except, "", data)?;
                    let text = format!(
                        "rate-limit {} per {}",
                        rate.requests,
                        super::config::human(rate.per)
                    );
                    Ok((rate.clone(), except, rule(&text), id))
                })
                .transpose()?,
        })
    }
}

impl Compiled<'_> {
    /// Make `zone`, which is here or below, and the `actions` of its WAF follow
    /// this one.
    fn apply(&self, zone: &mut Zone, actions: &mut Actions) {
        if let Some(status) = self.status {
            zone.status = status;
        }
        if self.allow.is_some() {
            zone.allow.clone_from(&self.allow);
        }
        zone.deny.extend(self.deny.clone());
        for (set, config) in &self.waf.sets {
            if let Some(action) = config.action {
                actions.set_group(*set, action);
            }
            for (rule, action, _) in &config.rules {
                actions.set(*rule, *action);
            }
        }
        if self.waf_except.is_some() {
            zone.waf_except.clone_from(&self.waf_except);
        }
        if let Some((config, except, rule, id)) = &self.rate {
            zone.rates.push(Arc::new(Rate {
                id: *id,
                config: config.clone(),
                except: except.clone(),
                rule: rule.clone(),
            }));
        }
    }
}

/// The entries of one `allow`, `deny` or `except`.
#[derive(Clone, Debug, Default)]
pub(crate) struct Matcher {
    any: Option<u32>,
    networks: NetworkSet,
    countries: Vec<(Code, u32)>,
    continents: Vec<(Code, u32)>,
    /// How each entry is reported, by its number.
    labels: Vec<Arc<str>>,
}

impl Matcher {
    fn new(entries: &[Entry], prefix: &str, data: &Data<'_>) -> Result<Self, ConfigError> {
        let mut matcher = Matcher::default();
        let mut networks = Vec::new();
        matcher.add(entries, prefix, "", data, &mut networks)?;
        matcher.networks = NetworkSet::new(networks);
        Ok(matcher)
    }

    /// `list`: the name of the list the entries are in, with its prefix.
    fn add(
        &mut self,
        entries: &[Entry],
        prefix: &str,
        list: &str,
        data: &Data<'_>,
        networks: &mut Vec<(Network, u32)>,
    ) -> Result<(), ConfigError> {
        for entry in entries {
            let tag = self.labels.len() as u32;
            let label = |what: &dyn std::fmt::Display| {
                Arc::<str>::from(if list.is_empty() {
                    format!("{prefix}{what}")
                } else {
                    format!("{prefix}{list} ({what})")
                })
            };
            let needs_countries = |what: &str| {
                if data.countries {
                    return Ok(());
                }
                Err(ConfigError::at(
                    entry.line,
                    format!(
                        "{what} needs the country database, and there is none: \
                         `bore firewall update` downloads it"
                    ),
                ))
            };
            match &entry.who {
                Who::Any => {
                    self.any = self.any.or(Some(tag));
                    self.labels.push(label(&"any"));
                }
                Who::Private => {
                    let all = PRIVATE.into_iter().filter_map(|n| Network::parse(n).ok());
                    networks.extend(all.map(|network| (network, tag)));
                    self.labels.push(label(&"private"));
                }
                Who::Network(network) => {
                    networks.push((*network, tag));
                    self.labels.push(label(network));
                }
                Who::Country(code) => {
                    let text = format!("country:{code}");
                    needs_countries(&text)?;
                    self.countries.push((*code, tag));
                    self.labels.push(label(&text));
                }
                Who::Continent(code) => {
                    let text = format!("continent:{code}");
                    needs_countries(&text)?;
                    self.continents.push((*code, tag));
                    self.labels.push(label(&text));
                }
                Who::List(name) => {
                    let inner = data
                        .lists
                        .get(name)
                        .ok_or_else(|| unknown_list(data.lists, name, entry.line))?;
                    let text = format!("list:{name}");
                    let list = if list.is_empty() { &text } else { list };
                    self.add(inner, prefix, list, data, networks)
                        // The line is of the other file.
                        .map_err(|err| ConfigError::at(entry.line, format!("{text}: {err}")))?;
                }
            }
        }
        Ok(())
    }

    /// The entry `source` belongs to.
    pub(crate) fn find(&self, source: &Source) -> Option<&Arc<str>> {
        let by_code = |codes: &[(Code, u32)], code: Option<Code>| {
            let code = code?;
            codes.iter().find(|(c, _)| *c == code).map(|(_, tag)| *tag)
        };
        self.networks
            .find(source.ip)
            .or_else(|| by_code(&self.countries, source.place.country))
            .or_else(|| by_code(&self.continents, source.place.continent))
            .or(self.any)
            .and_then(|tag| self.labels.get(tag as usize))
    }
}

#[cfg(test)]
mod tests {
    use super::super::config::{parse_file, parse_lists, Kind};
    use super::super::waf::catalog::{Action, RuleId};
    use super::*;

    const LISTS: &str = "\
miei: [203.0.113.173, 198.51.100.9]
rete: [10.0.0.0/8, '2001:db8::/32', country:SM]
tutti: [list:miei, list:rete]
";

    fn compiled(yaml: &str) -> Policy {
        let config = parse_file(Kind::Vhost, yaml).unwrap_or_else(|err| panic!("{err}\n{yaml}"));
        let lists = parse_lists(LISTS).unwrap();
        let data = Data {
            lists: &lists,
            countries: true,
            reputation: [true; 3],
        };
        Policy::new(&config, &data).unwrap_or_else(|err| panic!("{err}\n{yaml}"))
    }

    /// `1.2.3.4`, or `1.2.3.4 IT EU` for one that is somewhere.
    fn source(text: &str) -> Source {
        let mut parts = text.split(' ');
        Source {
            ip: parts.next().unwrap().parse().unwrap(),
            place: Place {
                country: parts.next().map(|code| Code::country(code).unwrap()),
                continent: parts.next().map(|code| Code::continent(code).unwrap()),
            },
        }
    }

    /// The rule that refuses, or "" when it passes.
    fn outcome(policy: &Policy, who: &str, path: &str) -> String {
        let source = source(who);
        policy
            .zones(&readings(path.as_bytes()).unwrap())
            .into_iter()
            .find_map(|zone| zone.refuses(&source))
            .map_or(String::new(), |refusal| refusal.rule.to_string())
    }

    /// The limits of a path add up to the general one; what is refused is told
    /// which one, and what is left out is not counted.
    #[test]
    fn limits_count_where_they_are_written() {
        let policy = compiled(
            "rate-limit: {requests: 4, per: 1h, except: [private]}\n\
             paths:\n\
             - {path: /login, rate-limit: {requests: 2, per: 1h, except: [9.9.9.9]}}\n\
             - {path: /login/help, deny: [8.8.8.8]}",
        );
        let (name, now) = (Arc::from("avic"), Instant::now());
        let ask = |who: &str, path: &str| {
            let source = source(who);
            let applying = policy.judge(&source, path.as_bytes()).unwrap();
            let taken = policy.take(&name, &source, &applying, now);
            taken.map_or_else(|refusal| refusal.rule.to_string(), |()| String::new())
        };
        let (login, general) = ("/login rate-limit 2 per 1h", "rate-limit 4 per 1h");
        for (who, path, rule) in [
            ("1.1.1.1", "/login", ""),
            ("1.1.1.1", "/login/help", ""),
            ("1.1.1.1", "/login", login),
            // What was refused has used up nothing of the general one.
            ("1.1.1.1", "/", ""),
            ("1.1.1.1", "/other", ""),
            ("1.1.1.1", "/", general),
            // Everyone has their own; a /64 is one.
            ("1.1.1.2", "/login", ""),
            ("2001:db8::1", "/login", ""),
            ("2001:db8::2", "/login", ""),
            ("2001:db8::3", "/login", login),
            ("2001:db8:0:1::3", "/login", ""),
        ] {
            assert_eq!(ask(who, path), rule, "{who} {path}");
        }
        for _ in 0..9 {
            assert_eq!(ask("10.0.0.1", "/"), "", "private is left out");
        }
        // Of one only: the other still counts.
        for rule in ["", "", "", "", general] {
            assert_eq!(ask("9.9.9.9", "/login"), rule);
        }
        for rule in ["", "", login] {
            assert_eq!(ask("10.0.0.2", "/login"), rule);
        }
    }

    /// A path that can be read in two ways counts in both, and once where both
    /// have the same limit.
    #[test]
    fn a_doubtful_path_counts_in_every_reading() {
        let policy = compiled(
            "rate-limit: {requests: 5, per: 1h}\n\
             paths:\n\
             - {path: /a, rate-limit: {requests: 3, per: 1h}}\n\
             - {path: /b, rate-limit: {requests: 2, per: 1h}}",
        );
        let (name, now) = (Arc::from("avic"), Instant::now());
        let ask = |path: &str| {
            let source = source("1.1.1.1");
            let applying = policy.judge(&source, path.as_bytes()).unwrap();
            let taken = policy.take(&name, &source, &applying, now);
            taken.map_or_else(|refusal| refusal.rule.to_string(), |()| String::new())
        };
        let both = "/a/%2e%2e%2fb";
        assert_eq!(ask(both), "");
        assert_eq!(ask(both), "");
        assert_eq!(ask(both), "/b rate-limit 2 per 1h");
        assert_eq!(ask("/a"), "", "one of three is left");
        assert_eq!(ask("/a"), "/a rate-limit 3 per 1h");
        assert_eq!(ask("/"), "");
        assert_eq!(ask("/"), "");
        assert_eq!(ask("/"), "rate-limit 5 per 1h");
    }

    #[test]
    fn who_is_refused_too_often_is_banned_from_everything() {
        let policy = compiled(
            "status: 404\nban: {after: 3, within: 1m, for: 1h, except: [private]}\n\
             paths: [{path: /x, deny: [any], status: 403}]",
        );
        let (avic, other): (Arc<str>, Arc<str>) = ("avic".into(), "other".into());
        let start = Instant::now();
        let after = |seconds| start + Duration::from_secs(seconds);
        let bad = source("6.6.6.6");
        assert!(policy.may_ban(&bad));
        assert_eq!(policy.offend(&avic, &bad, start), None);
        assert_eq!(policy.offend(&avic, &bad, after(1)), None);
        assert!(policy.banned(&avic, &bad, after(1)).is_none());
        // Refusals elsewhere are not added to these.
        assert_eq!(policy.offend(&other, &bad, after(1)), None);
        let rule = "ban for 1h after 3 in 1m";
        assert_eq!(policy.offend(&avic, &bad, after(2)), Some(rule));

        let refusal = policy.banned(&avic, &bad, after(2)).unwrap();
        assert_eq!((&*refusal.rule, refusal.status), (rule, 404));
        assert_eq!(refusal.wait, Some(Duration::from_secs(3600)));
        assert!(policy.banned(&other, &bad, after(2)).is_none());
        assert!(policy.banned(&avic, &source("6.6.6.7"), after(2)).is_none());
        let bans = policy.bans(after(602));
        assert_eq!(bans.len(), 1);
        assert_eq!((&*bans[0].0 .0, bans[0].0 .1), ("avic", bad.ip));
        assert_eq!(bans[0].1, Duration::from_secs(3000));
        assert!(policy.banned(&avic, &bad, after(3601)).is_some());
        assert!(policy.banned(&avic, &bad, after(3603)).is_none());
        assert!(policy.bans(after(3603)).is_empty());

        let friend = source("10.0.0.1");
        assert!(!policy.may_ban(&friend));
        for _ in 0..9 {
            assert_eq!(policy.offend(&avic, &friend, start), None);
        }
        assert!(policy.banned(&avic, &friend, start).is_none());
        // Without a ban nobody is counted.
        let policy = compiled("deny: [any]");
        assert!(!policy.may_ban(&bad));
        assert_eq!(policy.offend(&avic, &bad, start), None);
    }

    /// A connection that asks for no path is only good for a port that has none.
    #[test]
    fn a_connection_is_not_a_request() {
        let http_only = "paths: this port takes HTTP requests only";
        for (yaml, who, rule) in [
            ("deny: [1.2.3.4]", "1.2.3.4", "deny 1.2.3.4"),
            ("deny: [1.2.3.4]", "1.2.3.5", ""),
            ("paths: [{path: /x, deny: [any]}]", "1.2.3.5", http_only),
            (
                "deny: [1.2.3.4]\npaths: [{path: /x, deny: [any]}]",
                "1.2.3.4",
                "deny 1.2.3.4",
            ),
        ] {
            let refusal = compiled(yaml).refuses_connection(&source(who));
            let found = refusal.map_or(String::new(), |refusal| refusal.rule.to_string());
            assert_eq!(found, rule, "{yaml}");
        }
    }

    #[test]
    fn who_enters_the_whole_component() {
        for (yaml, who, rule) in [
            // Nothing but a deny: everyone else enters.
            ("deny: [1.2.3.4]", "1.2.3.4", "deny 1.2.3.4"),
            ("deny: [1.2.3.4]", "1.2.3.5", ""),
            ("deny: [1.2.3.0/24]", "1.2.3.5", "deny 1.2.3.0/24"),
            ("deny: [any]", "1.2.3.4", "deny any"),
            ("deny: [any]", "::1", "deny any"),
            ("deny: [private]", "192.168.1.4", "deny private"),
            ("deny: [private]", "192.169.1.4", ""),
            // An allow: only who is in it.
            ("allow: [country:IT]", "1.1.1.1 IT EU", ""),
            ("allow: [country:IT]", "1.1.1.1 FR EU", "not in allow"),
            ("allow: [continent:EU]", "1.1.1.1 FR EU", ""),
            ("allow: [continent:EU]", "1.1.1.1 US NA", "not in allow"),
            ("allow: [any]", "1.1.1.1", ""),
            // An unknown country is no country.
            ("allow: [country:IT]", "1.1.1.1", "not in allow"),
            ("deny: [country:IT]", "1.1.1.1", ""),
            ("allow: [country:IT, private]", "10.0.0.1", ""),
            ("allow: [country:IT, 8.8.8.8]", "8.8.8.8 US NA", ""),
            // Both: deny wins, however wide the allow.
            (
                "allow: [country:IT]\ndeny: [1.2.3.4]",
                "1.2.3.4 IT EU",
                "deny 1.2.3.4",
            ),
            ("allow: [1.2.3.4]\ndeny: [any]", "1.2.3.4", "deny any"),
            (
                "allow: [1.2.3.4]\ndeny: [country:IT]",
                "1.2.3.4 IT EU",
                "deny country:IT",
            ),
            (
                "allow: [any]\ndeny: [continent:AS]",
                "1.2.3.4 CN AS",
                "deny continent:AS",
            ),
            // Lists, and lists of lists.
            ("allow: [list:miei]", "198.51.100.9 IT EU", ""),
            ("allow: [list:miei]", "198.51.100.8 IT EU", "not in allow"),
            ("allow: [list:tutti]", "2001:db8:1::1", ""),
            ("allow: [list:tutti]", "5.5.5.5 SM EU", ""),
            (
                "deny: [list:miei]",
                "198.51.100.9",
                "deny list:miei (198.51.100.9)",
            ),
            (
                "deny: [list:tutti]",
                "10.9.9.9",
                "deny list:tutti (10.0.0.0/8)",
            ),
            // The families do not mix, and an IPv4 address is one however it
            // arrives.
            ("deny: ['::/0']", "1.2.3.4", ""),
            ("deny: [0.0.0.0/0]", "::1", ""),
            ("deny: [1.2.3.4]", "::ffff:1.2.3.4", "deny 1.2.3.4"),
        ] {
            let policy = compiled(yaml);
            assert_eq!(outcome(&policy, who, "/"), rule, "{yaml} | {who}");
            assert_eq!(outcome(&policy, who, "/x/y"), rule, "{yaml} | {who}");
            assert!(!policy.has_paths());
            let general = policy.general().refuses(&source(who));
            assert_eq!(general.map_or(String::new(), |r| r.rule.to_string()), rule);
        }
    }

    const PATHS: &str = "\
allow: [country:IT]
deny: [6.6.6.6]
status: 404
paths:
  - {path: /admin, allow: [list:miei], status: 403}
  - {path: /admin/api, deny: [203.0.113.173]}
  - {path: /webhook, allow: [any]}
  - {path: /webhook/old, deny: [any]}
";

    #[test]
    fn a_path_changes_what_it_says_and_inherits_the_rest() {
        let policy = compiled(PATHS);
        assert!(policy.has_paths());
        for (who, path, rule) in [
            // The general rules.
            ("1.1.1.1 IT EU", "/", ""),
            ("1.1.1.1 FR EU", "/", "not in allow"),
            ("6.6.6.6 IT EU", "/", "deny 6.6.6.6"),
            // `allow` of a path takes the place of the general one, both ways.
            ("1.1.1.1 IT EU", "/admin", "/admin not in allow"),
            ("198.51.100.9 FR EU", "/admin", ""),
            ("198.51.100.9 FR EU", "/admin/users", ""),
            ("198.51.100.9 FR EU", "/administrator", "not in allow"),
            ("1.1.1.1 FR EU", "/webhook", ""),
            ("1.1.1.1", "/webhook/stripe", ""),
            // The general `deny` holds everywhere.
            ("6.6.6.6", "/webhook", "deny 6.6.6.6"),
            // A path without `allow` keeps the one of the path above, not the
            // general one.
            ("1.1.1.1 IT EU", "/admin/api", "/admin not in allow"),
            ("198.51.100.9 FR EU", "/admin/api", ""),
            (
                "203.0.113.173",
                "/admin/api/x",
                "/admin/api deny 203.0.113.173",
            ),
            ("203.0.113.173", "/admin/apis", ""),
            ("1.1.1.1", "/webhook/old", "/webhook/old deny any"),
            ("1.1.1.1", "/webhook/older", ""),
            // Every reading must pass.
            ("1.1.1.1", "/webhook/../admin", "/admin not in allow"),
            ("1.1.1.1", "/webhook/%2e%2e/", "not in allow"),
            ("1.1.1.1 IT EU", "/x/..;/admin", "/admin not in allow"),
            ("198.51.100.9 FR EU", "/admin//../", "not in allow"),
        ] {
            assert_eq!(outcome(&policy, who, path), rule, "{who} {path}");
        }
    }

    #[test]
    fn the_answer_is_the_one_of_the_nearest_path() {
        let policy = compiled(PATHS);
        let status = |who, path: &str| {
            let zones = policy.zones(&readings(path.as_bytes()).unwrap());
            zones
                .into_iter()
                .find_map(|zone| zone.refuses(&source(who)))
                .unwrap()
                .status
        };
        assert_eq!(status("1.1.1.1", "/"), 404);
        assert_eq!(status("1.1.1.1", "/admin"), 403);
        assert_eq!(status("1.1.1.1", "/admin/api"), 403);
        assert_eq!(status("6.6.6.6", "/webhook"), 404);
    }

    /// A rule on `/` is about every path, and stronger than the general one.
    #[test]
    fn the_root_is_a_path_like_the_others() {
        let policy = compiled(
            "allow: [country:IT]\npaths:\n  - {path: /, allow: [list:miei]}\n  \
             - {path: /open, allow: [any]}\n",
        );
        assert_eq!(outcome(&policy, "1.1.1.1 IT", "/x"), "/ not in allow");
        assert_eq!(outcome(&policy, "198.51.100.9", "/x"), "");
        assert_eq!(outcome(&policy, "1.1.1.1", "/open"), "");
    }

    /// A path that cannot be judged is refused, but only where paths matter.
    #[test]
    fn a_path_that_cannot_be_read_is_refused_where_there_are_paths() {
        let policy = compiled(PATHS);
        let judged = |policy: &Policy, who, target: &str| {
            let refusal = policy.judge(&source(who), target.as_bytes()).err();
            refusal.map(|refusal| (refusal.status, refusal.rule.to_string()))
        };
        let long = format!("/{}", "a".repeat(9000));
        assert_eq!(
            judged(&policy, "198.51.100.9 IT", "/admin/%00").unwrap().0,
            400
        );
        assert_eq!(judged(&policy, "198.51.100.9 IT", &long).unwrap().0, 414);
        assert_eq!(
            judged(&policy, "6.6.6.6 IT", "/%00"),
            Some((404, "deny 6.6.6.6".into()))
        );
        let simple = compiled("allow: [country:IT]");
        assert_eq!(judged(&simple, "198.51.100.9 IT", "/%00"), None);
        assert_eq!(judged(&simple, "198.51.100.9 IT", &long), None);
        assert_eq!(judged(&simple, "198.51.100.9 FR", "/%00").unwrap().0, 403);
    }

    #[test]
    fn who_can_reach_nothing_is_known_before_any_request() {
        let policy = compiled(PATHS);
        let everywhere = |who| {
            let refusal = policy.refuses_everywhere(&source(who));
            refusal.map(|refusal| refusal.rule.to_string())
        };
        assert_eq!(everywhere("6.6.6.6 IT EU").as_deref(), Some("deny 6.6.6.6"));
        assert_eq!(everywhere("1.1.1.1 FR EU"), None, "/webhook is open");
        let closed = compiled("allow: [1.1.1.1]\npaths:\n  - {path: /a, deny: [2.2.2.2]}\n");
        let refusal = closed.refuses_everywhere(&source("3.3.3.3")).unwrap();
        assert_eq!(&*refusal.rule, "not in allow");
        assert!(closed.refuses_everywhere(&source("1.1.1.1")).is_none());
    }

    /// What the WAF does with a rule on a request of `who` for `path`.
    fn waf_action(policy: &Policy, who: &str, path: &str, rule: &str) -> Action {
        let applying = policy.applying_to(path.as_bytes()).unwrap();
        let waf = applying.waf(&source(who));
        waf.map_or(Action::Disabled, |waf| {
            waf.actions().of(RuleId::named(rule).unwrap())
        })
    }

    #[test]
    fn the_strictest_waf_counts_when_a_path_can_be_read_in_two_ways() {
        let policy = compiled(
            "waf: count\npaths:\n  - {path: /a, waf: {core: block}}\n  \
             - {path: /b, waf: {core: disabled, known-bad-inputs: block}}\n",
        );
        let action = |path: &str, rule: &str| waf_action(&policy, "1.1.1.1", path, rule);
        for (path, core, bad) in [
            ("/a", Action::Block, Action::Count),
            ("/b", Action::Disabled, Action::Block),
            ("/a/..;/b", Action::Block, Action::Block),
            ("/x%2f..%2fa", Action::Block, Action::Count),
        ] {
            assert_eq!(action(path, "GenericLFI_BODY"), core, "{path}");
            assert_eq!(action(path, "Log4JRCE_BODY"), bad, "{path}");
        }
    }

    #[test]
    fn the_waf_may_leave_someone_out() {
        let policy = compiled(
            "waf: {core: block, except: [list:miei]}\npaths:\n  \
             - {path: /a, waf: {core: count}}\n  \
             - {path: /b, waf: {except: [2.2.2.2]}}\n",
        );
        let (mine, other) = ("198.51.100.9", "2.2.2.2");
        for (who, path, expected) in [
            (mine, "/", Action::Disabled),
            (other, "/", Action::Block),
            // As in the rest of the vhost,
            (mine, "/a", Action::Disabled),
            (other, "/a", Action::Count),
            // unless the path says who.
            (mine, "/b", Action::Block),
            (other, "/b", Action::Disabled),
            // Left out only where every reading does.
            (mine, "/a/..;/b", Action::Block),
        ] {
            let action = waf_action(&policy, who, path, "GenericLFI_BODY");
            assert_eq!(action, expected, "{who} {path}");
        }
    }

    #[test]
    fn a_waf_that_is_off_is_not_there() {
        for yaml in [
            "allow: [any]",
            "waf: disabled",
            "waf: {core: {action: disabled}}",
        ] {
            let policy = compiled(yaml);
            assert!(policy.whole().waf(&source("1.1.1.1")).is_none(), "{yaml}");
        }
    }

    #[test]
    fn the_rules_about_addresses_need_their_lists() {
        let error = |yaml: &str, reputation| {
            let config = parse_file(Kind::Vhost, yaml).unwrap();
            let data = Data {
                lists: &Lists::default(),
                countries: false,
                reputation,
            };
            let err = Policy::new(&config, &data).err()?;
            Some((err.line.unwrap(), err.message))
        };
        let (none, some) = ([false; 3], [true, false, false]);
        for (yaml, reputation, expected) in [
            ("waf: {core: block, known-bad-inputs: count}", none, None),
            ("waf: {ip-reputation: disabled}", none, None),
            ("waf: count", some, None),
            ("waf: count", none, Some((1, "needs lists of addresses"))),
            (
                "waf:\n  core: block\n  ip-reputation: block",
                none,
                Some((3, "needs lists of addresses")),
            ),
            (
                "waf:\n  ip-reputation:\n    action: block\n    rules:\n      \
                 AWSManagedIPDDoSList: block",
                some,
                Some((5, "AWSManagedIPDDoSList needs reputation/ddos.txt")),
            ),
            (
                "waf:\n  ip-reputation:\n    action: block\n    rules:\n      \
                 AWSManagedIPDDoSList: disabled",
                some,
                None,
            ),
            (
                "waf: count\npaths:\n  - path: /a\n    waf:\n      ip-reputation:\n        \
                 rules: {AWSManagedReconnaissanceList: block}",
                some,
                Some((6, "reputation/scanners.txt")),
            ),
        ] {
            let found = error(yaml, reputation);
            assert_eq!(
                found.as_ref().map(|(line, _)| *line),
                expected.map(|(line, _)| line),
                "{yaml}: {found:?}"
            );
            if let (Some((_, found)), Some((_, expected))) = (found, expected) {
                assert!(found.contains(expected), "{yaml}: {found}");
            }
        }
    }

    #[test]
    fn the_waf_of_a_path_changes_only_the_rules_it_names() {
        let policy = compiled(
            "waf:\n  core: {action: block, rules: {NoUserAgent_HEADER: disabled}}\n  \
             known-bad-inputs: count\npaths:\n  - path: /upload\n    \
             waf: {core: {rules: {SizeRestrictions_BODY: count}}}\n  - path: /upload/raw\n    \
             waf: {core: disabled}\n  - path: /strict\n    waf: block\n",
        );
        let action = |path: &str, rule: &str| waf_action(&policy, "1.1.1.1", path, rule);
        use Action::*;
        for (path, rule, expected) in [
            ("/", "SizeRestrictions_BODY", Block),
            ("/", "NoUserAgent_HEADER", Disabled),
            ("/", "Log4JRCE_BODY", Count),
            ("/", "AWSManagedIPReputationList", Disabled),
            ("/upload", "SizeRestrictions_BODY", Count),
            ("/upload", "GenericLFI_BODY", Block),
            ("/upload", "NoUserAgent_HEADER", Disabled),
            ("/upload", "Log4JRCE_BODY", Count),
            ("/upload/raw", "GenericLFI_BODY", Disabled),
            ("/upload/raw", "Log4JRCE_BODY", Count),
            ("/strict", "NoUserAgent_HEADER", Block),
            ("/strict", "Log4JRCE_BODY", Block),
            ("/strict", "Java4Shell_BODY", Count),
            ("/strict", "AWSManagedIPReputationList", Block),
            ("/strict", "AWSManagedIPDDoSList", Count),
        ] {
            assert_eq!(action(path, rule), expected, "{path} {rule}");
        }
    }

    #[test]
    fn limits_add_up_from_the_general_one_down() {
        let policy = compiled(
            "rate-limit: {requests: 100, per: 1m}\npaths:\n  \
             - {path: /login, rate-limit: {requests: 5, per: 10m}, deny: [9.9.9.9]}\n  \
             - {path: /login/x, deny: [any]}\n",
        );
        let rules = |path: &str| -> Vec<String> {
            let zones = policy.zones(&[path.to_string()]);
            zones[0].rates.iter().map(|r| r.rule.to_string()).collect()
        };
        assert_eq!(rules("/"), ["rate-limit 100 per 1m"]);
        assert_eq!(
            rules("/login"),
            ["rate-limit 100 per 1m", "/login rate-limit 5 per 10m"]
        );
        assert_eq!(rules("/login/x"), rules("/login"));
        // The same limit is counted once wherever it applies.
        let ids = |path: &str| -> Vec<usize> {
            let zones = policy.zones(&[path.to_string()]);
            zones[0].rates.iter().map(|rate| rate.id).collect()
        };
        assert_eq!(ids("/login"), ids("/login/x"));
    }

    #[test]
    fn what_a_file_refers_to_must_be_there() {
        let lists = parse_lists("paesi: [country:IT]\n").unwrap();
        let compile = |yaml: &str, countries| {
            let config = parse_file(Kind::Vhost, yaml).unwrap();
            let data = Data {
                lists: &lists,
                countries,
                reputation: [true; 3],
            };
            Policy::new(&config, &data).map(|_| ())
        };
        assert_eq!(compile("allow: [country:IT]", true), Ok(()));
        for (yaml, countries, line, message) in [
            (
                "allow:\n  - 1.2.3.4\n  - list:miei\n",
                true,
                3,
                "there is no list 'miei': lists.yml has paesi",
            ),
            (
                "deny: [any]\npaths:\n  - path: /a\n    allow: [list:x]\n",
                true,
                4,
                "there is no list 'x'",
            ),
            (
                "allow: [1.1.1.1]\ndeny: [country:FR]\n",
                false,
                2,
                "country:FR needs the country database",
            ),
            (
                "allow: [continent:EU]\n",
                false,
                1,
                "continent:EU needs the country database",
            ),
            (
                "allow: [1.1.1.1,\n  list:paesi]\n",
                false,
                2,
                "list:paesi: line 1: country:IT needs the country database",
            ),
            (
                "ban: {after: 1, within: 1m, for: 1m, except: [list:x]}\nallow: [any]\n",
                true,
                1,
                "there is no list 'x'",
            ),
        ] {
            let err = compile(yaml, countries).expect_err(yaml);
            assert!(err.message.contains(message), "{yaml}: {err}");
            assert_eq!(err.line, Some(line), "{yaml}: {err}");
        }
    }

    // ─── Against the words of the manual ─────────────────────────────────────

    fn is_one_of(entries: &[Entry], who: &Source, lists: &Lists) -> bool {
        entries.iter().any(|entry| match &entry.who {
            Who::Any => true,
            Who::Private => PRIVATE
                .iter()
                .any(|net| Network::parse(net).unwrap().contains(who.ip)),
            Who::Network(network) => network.contains(who.ip),
            Who::Country(code) => who.place.country == Some(*code),
            Who::Continent(code) => who.place.continent == Some(*code),
            Who::List(name) => is_one_of(&lists[name], who, lists),
        })
    }

    /// The rules as the manual tells them, one after the other.
    fn by_the_book(config: &FileConfig, who: &Source, readings: &[String], lists: &Lists) -> bool {
        let is = |entries: &[Entry]| is_one_of(entries, who, lists);
        // Deny always wins, and the general one is about every path.
        if is(&config.deny) {
            return false;
        }
        readings.iter().all(|reading| {
            let mut above: Vec<_> = config
                .paths
                .iter()
                .filter(|path| format!("{reading}/").starts_with(&format!("{}/", path.path)))
                .collect();
            above.sort_by_key(|path| path.path.len());
            if above.iter().any(|path| is(&path.deny)) {
                return false;
            }
            // The nearest `allow` counts.
            let nearest = above.iter().rev().find_map(|path| path.allow.as_ref());
            nearest
                .or(config.allow.as_ref())
                .is_none_or(|allow| is(allow))
        })
    }

    #[test]
    fn decisions_are_those_of_the_manual() {
        const WHO: &[&str] = &[
            "any",
            "private",
            "country:IT",
            "country:FR",
            "continent:EU",
            "10.0.0.0/8",
            "10.1.0.0/16",
            "1.2.3.4",
            "'2001:db8::/32'",
            "list:miei",
            "list:tutti",
        ];
        const SOURCES: &[&str] = &[
            "1.2.3.4",
            "1.2.3.4 IT EU",
            "10.1.2.3",
            "10.2.2.3 FR EU",
            "198.51.100.9 IT EU",
            "8.8.8.8 US NA",
            "2001:db8::7",
            "5.5.5.5 SM EU",
        ];
        const PATHS: &[&str] = &["/", "/a", "/a/b", "/a/b/c", "/ab", "/d"];
        const TARGETS: &[&str] = &[
            "/",
            "/a",
            "/A/B",
            "/a/b/c/d",
            "/ab",
            "/abc",
            "/d/../a",
            "/a/b/..",
            "/a%2fb",
            "/x",
            "//a",
            "/a;x/b",
            "/d/%2e%2e/ab",
        ];
        let lists = parse_lists(LISTS).unwrap();
        let data = Data {
            lists: &lists,
            countries: true,
            reputation: [true; 3],
        };
        let mut random = fastrand::Rng::with_seed(0x5afe);
        let entries = |random: &mut fastrand::Rng, key: &str| -> String {
            let some: Vec<_> = (0..random.usize(1..4))
                .map(|_| WHO[random.usize(..WHO.len())])
                .collect();
            format!("{key}: [{}]", some.join(", "))
        };
        let (mut passed, mut refused) = (0, 0);
        for _ in 0..4000 {
            let mut yaml = String::from("status: 403\n");
            for key in ["allow", "deny"] {
                if random.bool() {
                    yaml.push_str(&format!("{}\n", entries(&mut random, key)));
                }
            }
            let mut paths = PATHS.to_vec();
            random.shuffle(&mut paths);
            paths.truncate(random.usize(..4));
            if !paths.is_empty() {
                yaml.push_str("paths:\n");
            }
            for path in paths {
                let which = random.usize(1..4);
                let mut keys = vec![format!("path: {path}")];
                if which & 1 != 0 {
                    keys.push(entries(&mut random, "allow"));
                }
                if which & 2 != 0 {
                    keys.push(entries(&mut random, "deny"));
                }
                yaml.push_str(&format!("  - {{{}}}\n", keys.join(", ")));
            }
            let Ok(config) = parse_file(Kind::Vhost, &yaml) else {
                continue; // Nothing drawn: a file that restricts nothing.
            };
            let policy = Policy::new(&config, &data).unwrap();
            for who in SOURCES.iter().map(|who| source(who)) {
                let mut somewhere = false;
                for target in TARGETS {
                    let found = readings(target.as_bytes()).unwrap();
                    let zones = policy.zones(&found);
                    let passes = zones.iter().all(|zone| zone.refuses(&who).is_none());
                    let expected = by_the_book(&config, &who, &found, &lists);
                    assert_eq!(passes, expected, "{yaml}{who:?} {target}");
                    somewhere |= passes;
                    *if passes { &mut passed } else { &mut refused } += 1;
                }
                if somewhere {
                    assert!(policy.refuses_everywhere(&who).is_none(), "{yaml}{who:?}");
                }
            }
        }
        assert!(passed > 50_000 && refused > 50_000, "{passed} {refused}");
    }
}
