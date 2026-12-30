//! One file of the firewall directory, read strictly: whatever is not
//! understood is an error with its line, never ignored. A key that is silently
//! skipped is a door the operator believes closed.

use std::collections::BTreeMap;
use std::fmt;
use std::time::Duration;

use serde::de::{self, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use serde_saphyr::Spanned;

use super::geo::Code;
use super::net::Network;
use super::path::folded;
use super::waf::catalog::{Action, RuleId, RuleSet, RULES};

/// What a file is about. Decides which keys it may have.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Kind {
    Control,
    Admin,
    FastLink,
    WebTransfer,
    Vhost,
    Port,
    Secret,
    Vpn,
    Jump,
}

impl Kind {
    /// There are many of them, each with a name.
    pub(crate) fn has_names(self) -> bool {
        matches!(
            self,
            Kind::Vhost | Kind::Port | Kind::Secret | Kind::Vpn | Kind::Jump
        )
    }

    /// It asks for a password, and a wrong one counts for a ban.
    fn has_logins(self) -> bool {
        matches!(self, Kind::Control | Kind::Admin)
    }

    /// Every request is HTTP and gets an HTTP answer.
    pub(crate) fn is_http(self) -> bool {
        matches!(
            self,
            Kind::Admin | Kind::FastLink | Kind::WebTransfer | Kind::Vhost
        )
    }
}

/// Why a file was not accepted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ConfigError {
    pub(crate) line: Option<u64>,
    pub(crate) message: String,
}

impl ConfigError {
    pub(crate) fn at(line: impl Into<Option<u64>>, message: impl Into<String>) -> Self {
        ConfigError {
            line: line.into(),
            message: message.into(),
        }
    }
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.line {
            Some(line) => write!(f, "line {line}: {}", self.message),
            None => f.write_str(&self.message),
        }
    }
}

type Parsed<T> = Result<T, ConfigError>;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum Mode {
    #[default]
    Enforce,
    /// Refuse nothing, record what would have been refused.
    Monitor,
}

/// The HTTP answer to a refused request.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Status {
    #[default]
    Forbidden,
    /// Do not tell that there is something to be refused.
    NotFound,
}

impl Status {
    pub(crate) fn code(self) -> u16 {
        match self {
            Status::Forbidden => 403,
            Status::NotFound => 404,
        }
    }
}

/// Who an entry of `allow`, `deny` or `except` stands for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Who {
    Network(Network),
    Country(Code),
    Continent(Code),
    List(String),
    Private,
    Any,
}

/// As written in a file.
impl fmt::Display for Who {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Who::Network(network) => network.fmt(f),
            Who::Country(code) => write!(f, "country:{code}"),
            Who::Continent(code) => write!(f, "continent:{code}"),
            Who::List(name) => write!(f, "list:{name}"),
            Who::Private => f.write_str("private"),
            Who::Any => f.write_str("any"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Entry {
    pub(crate) who: Who,
    pub(crate) line: Option<u64>,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct FileConfig {
    pub(crate) mode: Mode,
    pub(crate) status: Status,
    /// `None`: everyone who is not denied.
    pub(crate) allow: Option<Vec<Entry>>,
    pub(crate) deny: Vec<Entry>,
    pub(crate) paths: Vec<PathConfig>,
    pub(crate) waf: WafConfig,
    pub(crate) rate_limit: Option<RateConfig>,
    pub(crate) ban: Option<BanConfig>,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct PathConfig {
    /// Ready to compare ([`folded`]), without the final slash: empty for `/`.
    pub(crate) path: String,
    /// As written.
    pub(crate) text: String,
    pub(crate) line: Option<u64>,
    pub(crate) status: Option<Status>,
    pub(crate) allow: Option<Vec<Entry>>,
    pub(crate) deny: Vec<Entry>,
    pub(crate) waf: WafConfig,
    pub(crate) rate_limit: Option<RateConfig>,
}

/// At most `requests` in `per` from one source.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct RateConfig {
    pub(crate) requests: u32,
    pub(crate) per: Duration,
    pub(crate) except: Vec<Entry>,
}

/// A source refused `after` times `within` a while is shut out `for` a time.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct BanConfig {
    pub(crate) after: u32,
    pub(crate) within: Duration,
    pub(crate) lasts: Duration,
    pub(crate) except: Vec<Entry>,
}

/// What a `waf` key says of each rule group it names.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct WafConfig {
    pub(crate) sets: BTreeMap<RuleSet, SetConfig>,
    /// Whose requests are not looked at. `None`, under `paths`: as for the rest
    /// of the vhost.
    pub(crate) except: Option<Vec<Entry>>,
}

impl WafConfig {
    /// It says nothing.
    pub(crate) fn is_empty(&self) -> bool {
        self.sets.is_empty() && self.except.is_none()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct SetConfig {
    pub(crate) line: Option<u64>,
    /// For the whole group. `None`, only under `paths`: as for the rest of the
    /// vhost.
    pub(crate) action: Option<Action>,
    pub(crate) rules: Vec<(RuleId, Action, Option<u64>)>,
}

// ─── What serde reads ────────────────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
struct RawFile {
    #[serde(default, deserialize_with = "given")]
    mode: Option<Mode>,
    #[serde(default, deserialize_with = "given")]
    status: Option<Spanned<u16>>,
    #[serde(default, deserialize_with = "given")]
    allow: Option<Spanned<Entries>>,
    #[serde(default, deserialize_with = "given")]
    deny: Option<Spanned<Entries>>,
    #[serde(default, deserialize_with = "given")]
    paths: Option<Spanned<Vec<RawPath>>>,
    #[serde(default, deserialize_with = "given")]
    waf: Option<Spanned<RawWaf>>,
    #[serde(default, deserialize_with = "given")]
    rate_limit: Option<Spanned<RawRate>>,
    #[serde(default, deserialize_with = "given")]
    ban: Option<Spanned<RawBan>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
struct RawPath {
    path: Spanned<String>,
    #[serde(default, deserialize_with = "given")]
    status: Option<Spanned<u16>>,
    #[serde(default, deserialize_with = "given")]
    allow: Option<Spanned<Entries>>,
    #[serde(default, deserialize_with = "given")]
    deny: Option<Spanned<Entries>>,
    #[serde(default, deserialize_with = "given")]
    waf: Option<Spanned<RawWaf>>,
    #[serde(default, deserialize_with = "given")]
    rate_limit: Option<Spanned<RawRate>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
struct RawRate {
    requests: Spanned<u32>,
    per: Spanned<String>,
    #[serde(default, deserialize_with = "given")]
    except: Option<Spanned<Entries>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
struct RawBan {
    after: Spanned<u32>,
    within: Spanned<String>,
    #[serde(rename = "for")]
    lasts: Spanned<String>,
    #[serde(default, deserialize_with = "given")]
    except: Option<Spanned<Entries>>,
}

/// `allow:` with nothing after it reads as null, which `Option` would turn into
/// "no `allow` at all": open to everyone.
fn given<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    match Option::<T>::deserialize(deserializer)? {
        Some(value) => Ok(Some(value)),
        None => Err(de::Error::custom(
            "this key has no value: fill it in or remove it",
        )),
    }
}

/// One entry, or a list of them.
struct Entries(Vec<(String, Option<u64>)>);

impl<'de> Deserialize<'de> for Entries {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct OneOrMany;
        impl<'de> Visitor<'de> for OneOrMany {
            type Value = Entries;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a list such as [1.2.3.4, 10.0.0.0/8, country:IT]")
            }
            fn visit_str<E: de::Error>(self, one: &str) -> Result<Entries, E> {
                Ok(Entries(vec![(one.to_string(), None)]))
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Entries, A::Error> {
                let mut many = Vec::new();
                while let Some(entry) = seq.next_element::<Spanned<String>>()? {
                    let line = line_of(&entry);
                    many.push((entry.value, line));
                }
                Ok(Entries(many))
            }
        }
        deserializer.deserialize_any(OneOrMany)
    }
}

/// `waf: count`, or one value per rule group.
enum RawWaf {
    All(String),
    Sets {
        sets: Vec<(Spanned<String>, Spanned<RawSet>)>,
        except: Option<Spanned<Entries>>,
    },
}

/// `core: block`, or an action with exceptions.
enum RawSet {
    All(String),
    Detailed {
        action: Option<Spanned<String>>,
        rules: Vec<(Spanned<String>, Spanned<String>)>,
    },
}

impl<'de> Deserialize<'de> for RawWaf {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Waf;
        impl<'de> Visitor<'de> for Waf {
            type Value = RawWaf;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("block, count, disabled, or one of them for each rule group")
            }
            fn visit_str<E: de::Error>(self, action: &str) -> Result<RawWaf, E> {
                Ok(RawWaf::All(action.to_string()))
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<RawWaf, A::Error> {
                let (mut sets, mut except) = (Vec::new(), None);
                while let Some(key) = map.next_key::<Spanned<String>>()? {
                    if key.value == "except" {
                        except = Some(map.next_value()?);
                    } else {
                        sets.push((key, map.next_value()?));
                    }
                }
                Ok(RawWaf::Sets { sets, except })
            }
        }
        deserializer.deserialize_any(Waf)
    }
}

impl<'de> Deserialize<'de> for RawSet {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Set;
        impl<'de> Visitor<'de> for Set {
            type Value = RawSet;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("block, count, disabled, or `action` and `rules`")
            }
            fn visit_str<E: de::Error>(self, action: &str) -> Result<RawSet, E> {
                Ok(RawSet::All(action.to_string()))
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<RawSet, A::Error> {
                let (mut action, mut rules) = (None, Vec::new());
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "action" => action = Some(map.next_value()?),
                        "rules" => {
                            rules = map.next_value::<Pairs>()?.0.into_iter().collect::<Vec<_>>();
                        }
                        other => {
                            return Err(de::Error::unknown_field(other, &["action", "rules"]));
                        }
                    }
                }
                Ok(RawSet::Detailed { action, rules })
            }
        }
        deserializer.deserialize_any(Set)
    }
}

/// A mapping kept in the order it was written, with the lines.
struct Pairs(Vec<(Spanned<String>, Spanned<String>)>);

impl<'de> Deserialize<'de> for Pairs {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct InOrder;
        impl<'de> Visitor<'de> for InOrder {
            type Value = Pairs;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("rule names, each with block, count or disabled")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Pairs, A::Error> {
                let mut pairs = Vec::new();
                while let Some(pair) = map.next_entry()? {
                    pairs.push(pair);
                }
                Ok(Pairs(pairs))
            }
        }
        deserializer.deserialize_map(InOrder)
    }
}

fn line_of<T>(spanned: &Spanned<T>) -> Option<u64> {
    Some(spanned.referenced.line()).filter(|line| *line > 0)
}

fn read<T: de::DeserializeOwned>(yaml: &str) -> Parsed<T> {
    let options = serde_saphyr::options! { with_snippet: false };
    serde_saphyr::from_str_with_options(yaml, options).map_err(|err| {
        let line = err.location().map(|at| at.line());
        // The message ends with the position, which is reported apart.
        let text = err.to_string();
        let message = match text.rfind(" at line ") {
            Some(end) => text[..end].to_string(),
            None => text,
        };
        ConfigError::at(line, message)
    })
}

/// Only comments and blank lines.
fn is_blank(yaml: &str) -> bool {
    yaml.lines()
        .map(str::trim)
        .all(|line| line.is_empty() || line.starts_with('#') || line == "---")
}

// ─── From what was read to what it means ─────────────────────────────────────

/// Read the file of a component.
pub(crate) fn parse_file(kind: Kind, yaml: &str) -> Parsed<FileConfig> {
    if is_blank(yaml) {
        return Err(ConfigError::at(
            None,
            "the file is empty: delete it to remove the restrictions, \
             or write `allow: [any]` to state that there are none",
        ));
    }
    let raw: RawFile = read(yaml)?;
    only_for(kind, &raw)?;
    let paths = raw.paths.map(paths).transpose()?;
    let config = FileConfig {
        mode: raw.mode.unwrap_or_default(),
        status: status(raw.status)?.unwrap_or_default(),
        allow: raw.allow.map(|list| entries("allow", list)).transpose()?,
        deny: raw
            .deny
            .map(|list| entries("deny", list))
            .transpose()?
            .unwrap_or_default(),
        paths: paths.unwrap_or_default(),
        waf: waf(raw.waf, true)?,
        rate_limit: raw.rate_limit.map(rate).transpose()?,
        ban: raw.ban.map(ban).transpose()?,
    };
    let refuses = config.allow.is_some()
        || !config.deny.is_empty()
        || !config.paths.is_empty()
        || !config.waf.is_empty()
        || config.rate_limit.is_some()
        || config.ban.is_some() && kind.has_logins();
    if !refuses {
        let message = if config.ban.is_some() {
            "`ban` counts refusals, and nothing in this file refuses anything"
        } else {
            "the file restricts nothing: add `allow`, `deny` or `paths`, or delete it"
        };
        return Err(ConfigError::at(None, message));
    }
    Ok(config)
}

/// Keys that this kind of component has no use for.
fn only_for(kind: Kind, raw: &RawFile) -> Parsed<()> {
    let misplaced = |line, message: &str| Err(ConfigError::at(line, message));
    if let Some(waf) = &raw.waf {
        if kind != Kind::Vhost {
            return misplaced(line_of(waf), "`waf` is for vhosts only");
        }
    }
    if let Some(paths) = &raw.paths {
        if !matches!(kind, Kind::Vhost | Kind::Port) {
            return misplaced(
                line_of(paths),
                "`paths` is for vhosts and public ports only",
            );
        }
    }
    if let Some(status) = &raw.status {
        if kind == Kind::Port && raw.paths.is_none() {
            return misplaced(
                line_of(status),
                "`status` needs `paths`: without them the port is not read as HTTP, \
                 and who is refused is disconnected",
            );
        }
        if !kind.is_http() && kind != Kind::Port {
            return misplaced(
                line_of(status),
                "`status` is an HTTP answer and nothing here speaks HTTP: \
                 who is refused is disconnected",
            );
        }
    }
    Ok(())
}

fn status(raw: Option<Spanned<u16>>) -> Parsed<Option<Status>> {
    raw.map(|status| match status.value {
        403 => Ok(Status::Forbidden),
        404 => Ok(Status::NotFound),
        other => Err(ConfigError::at(
            line_of(&status),
            format!("`status` is 403 or 404, not {other}"),
        )),
    })
    .transpose()
}

fn entries(key: &str, list: Spanned<Entries>) -> Parsed<Vec<Entry>> {
    let start = line_of(&list);
    if list.value.0.is_empty() {
        let hint = if key == "allow" {
            "; to let nobody in write `deny: [any]`"
        } else {
            ""
        };
        return Err(ConfigError::at(start, format!("`{key}` is empty{hint}")));
    }
    list.value
        .0
        .into_iter()
        .map(|(text, line)| {
            let line = line.or(start);
            let who = who(&text).map_err(|message| ConfigError::at(line, message))?;
            Ok(Entry { who, line })
        })
        .collect()
}

/// Read one entry of `allow`, `deny`, `except` or a list.
pub(crate) fn who(text: &str) -> Result<Who, String> {
    match text {
        "any" => return Ok(Who::Any),
        "private" => return Ok(Who::Private),
        _ => {}
    }
    if text.contains(',') || text.contains(char::is_whitespace) {
        return Err(format!(
            "'{text}' is not one entry: separate them, as in [1.2.3.4, 5.6.7.8]"
        ));
    }
    if let Some((prefix, rest)) = text.split_once(':') {
        match prefix {
            "country" => return Code::country(rest).map(Who::Country),
            "continent" => return Code::continent(rest).map(Who::Continent),
            "list" => return list_name(rest).map(Who::List),
            // Anything else with a letter that no address has.
            _ if prefix.bytes().any(|b| b.is_ascii_alphabetic())
                && !prefix.bytes().all(|b| b.is_ascii_hexdigit()) =>
            {
                return Err(format!(
                    "'{text}': there is no '{prefix}:' here, only country:, continent: and list:"
                ));
            }
            _ => {}
        }
    }
    Network::parse(text).map(Who::Network).map_err(|err| {
        if err.contains("must be a number") {
            err
        } else if let Ok(code) = Code::country(text) {
            format!("'{text}' alone means nothing: for the country write country:{code}")
        } else {
            format!(
                "'{text}' is not an address, a network, country:XX, continent:XX, \
                 list:name, private or any (names are not resolved)"
            )
        }
    })
}

/// Lists are named without regard to letter case.
fn list_name(name: &str) -> Result<String, String> {
    let valid = !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'));
    if valid {
        Ok(name.to_ascii_lowercase())
    } else {
        Err(format!(
            "'{name}' is not a list name: use letters, digits, '-' and '_'"
        ))
    }
}

fn paths(list: Spanned<Vec<RawPath>>) -> Parsed<Vec<PathConfig>> {
    if list.value.is_empty() {
        return Err(ConfigError::at(line_of(&list), "`paths` is empty"));
    }
    let mut paths: Vec<PathConfig> = Vec::new();
    for raw in list.value {
        let line = line_of(&raw.path);
        let path = path(&raw.path.value).map_err(|message| ConfigError::at(line, message))?;
        if let Some(first) = paths.iter().find(|other| other.path == path) {
            return Err(ConfigError::at(
                line,
                format!(
                    "'{}' is already described at line {}",
                    raw.path.value,
                    first.line.unwrap_or(0)
                ),
            ));
        }
        let config = PathConfig {
            path,
            text: raw.path.value.clone(),
            line,
            status: status(raw.status)?,
            allow: raw.allow.map(|list| entries("allow", list)).transpose()?,
            deny: raw
                .deny
                .map(|list| entries("deny", list))
                .transpose()?
                .unwrap_or_default(),
            waf: waf(raw.waf, false)?,
            rate_limit: raw.rate_limit.map(rate).transpose()?,
        };
        if config.allow.is_none()
            && config.deny.is_empty()
            && config.waf.is_empty()
            && config.rate_limit.is_none()
        {
            return Err(ConfigError::at(
                line,
                format!(
                    "'{}' changes nothing: add `allow`, `deny`, `waf` or `rate-limit`",
                    raw.path.value
                ),
            ));
        }
        paths.push(config);
    }
    Ok(paths)
}

/// A path is written as people read it; requests are decoded before they are
/// compared with it.
fn path(text: &str) -> Result<String, String> {
    let fail = |why: &str| Err(format!("path '{text}' {why}"));
    if !text.starts_with('/') {
        return fail("must start with '/'");
    }
    if text.contains('*') {
        return fail("has a '*': there are no wildcards, a path covers everything under it");
    }
    if text.contains('?') || text.contains('#') {
        return fail("must end before '?' and '#': only the path is compared");
    }
    if text.contains('%') {
        return fail("has a '%': write the characters themselves, as in '/città'");
    }
    if text.contains('\\') || text.contains(';') || text.chars().any(char::is_control) {
        return fail("has a character that a path cannot be told apart by");
    }
    let bare = text.strip_suffix('/').unwrap_or(text);
    if bare
        .split('/')
        .skip(1)
        .any(|segment| segment.is_empty() || segment.ends_with(['.', ' ']))
        && !bare.is_empty()
    {
        return fail("must have no empty parts, and none ending with a dot or a space");
    }
    Ok(folded(bare))
}

/// A duration as `30s`, `5m`, `2h` or `1d`.
fn duration(text: &Spanned<String>, max: Duration) -> Parsed<Duration> {
    time_span(&text.value, max).map_err(|why| ConfigError::at(line_of(text), why))
}

/// `30s`, `5m`, `2h` or `1d`.
pub(super) fn time_span(value: &str, max: Duration) -> Result<Duration, String> {
    let digits = value.bytes().take_while(u8::is_ascii_digit).count();
    let (number, unit) = value.split_at(digits);
    let seconds = match unit {
        "s" => 1,
        "m" => 60,
        "h" => 3600,
        "d" => 86_400,
        _ => 0,
    };
    let is_text = || {
        Err(format!(
            "'{value}' is not a duration: write a number and s, m, h or d, as in 5m"
        ))
    };
    if seconds == 0 {
        return is_text();
    }
    match number
        .parse::<u64>()
        .ok()
        .and_then(|n| n.checked_mul(seconds))
    {
        Some(0) => Err(format!("'{value}' is no time at all")),
        Some(total) if total <= max.as_secs() => Ok(Duration::from_secs(total)),
        Some(_) => Err(format!("'{value}' is too long: at most {}", human(max))),
        None => is_text(),
    }
}

/// The shortest way to write a duration of whole seconds.
pub(crate) fn human(duration: Duration) -> String {
    let seconds = duration.as_secs();
    for (unit, size) in [("d", 86_400), ("h", 3600), ("m", 60)] {
        if seconds >= size && seconds.is_multiple_of(size) {
            return format!("{}{unit}", seconds / size);
        }
    }
    format!("{seconds}s")
}

const DAY: Duration = Duration::from_secs(86_400);

fn count(key: &str, count: &Spanned<u32>, most: u32) -> Parsed<u32> {
    let fail = |why: String| Err(ConfigError::at(line_of(count), why));
    match count.value {
        0 => fail(format!("`{key}` must be at least 1")),
        count if count > most => fail(format!("`{key}` must be at most {most}")),
        count => Ok(count),
    }
}

fn rate(raw: Spanned<RawRate>) -> Parsed<RateConfig> {
    let raw = raw.value;
    Ok(RateConfig {
        requests: count("requests", &raw.requests, 1_000_000)?,
        per: duration(&raw.per, DAY)?,
        except: raw
            .except
            .map(|list| entries("except", list))
            .transpose()?
            .unwrap_or_default(),
    })
}

fn ban(raw: Spanned<RawBan>) -> Parsed<BanConfig> {
    let raw = raw.value;
    Ok(BanConfig {
        after: count("after", &raw.after, 10_000)?,
        within: duration(&raw.within, DAY)?,
        lasts: duration(&raw.lasts, 30 * DAY)?,
        except: raw
            .except
            .map(|list| entries("except", list))
            .transpose()?
            .unwrap_or_default(),
    })
}

/// `whole_vhost`: the key is at the top of the file, where a group needs an
/// action of its own.
fn waf(raw: Option<Spanned<RawWaf>>, whole_vhost: bool) -> Parsed<WafConfig> {
    let mut config = WafConfig::default();
    let Some(raw) = raw else {
        return Ok(config);
    };
    let start = line_of(&raw);
    match raw.value {
        RawWaf::All(action) => {
            let action = Action::parse(&action).map_err(|err| ConfigError::at(start, err))?;
            for set in RuleSet::ALL {
                config.sets.insert(
                    set,
                    SetConfig {
                        line: start,
                        action: Some(action),
                        rules: Vec::new(),
                    },
                );
            }
        }
        RawWaf::Sets { sets, except } => {
            if sets.is_empty() && except.is_none() {
                return Err(ConfigError::at(start, "`waf` is empty"));
            }
            if sets.is_empty() && whole_vhost {
                return Err(ConfigError::at(start, "`waf` names no rule group"));
            }
            config.except = except.map(|list| entries("except", list)).transpose()?;
            for (name, value) in sets {
                let set = RuleSet::ALL
                    .into_iter()
                    .find(|set| set.name() == name.value)
                    .ok_or_else(|| {
                        ConfigError::at(
                            line_of(&name),
                            format!(
                                "'{}' is not a rule group: there are {}",
                                name.value,
                                RuleSet::ALL.map(RuleSet::name).join(", ")
                            ),
                        )
                    })?;
                let line = line_of(&value).or(line_of(&name));
                let details = set_config(set, value.value, line, whole_vhost)?;
                config.sets.insert(set, details);
            }
        }
    }
    Ok(config)
}

fn set_config(
    set: RuleSet,
    raw: RawSet,
    line: Option<u64>,
    whole_vhost: bool,
) -> Parsed<SetConfig> {
    let action = |text: &str, line| Action::parse(text).map_err(|err| ConfigError::at(line, err));
    let (group, rules) = match raw {
        RawSet::All(text) => {
            return Ok(SetConfig {
                line,
                action: Some(action(&text, line)?),
                rules: Vec::new(),
            })
        }
        RawSet::Detailed { action, rules } => (action, rules),
    };
    let group = group
        .map(|text| action(&text.value, line_of(&text)))
        .transpose()?;
    if group.is_none() && whole_vhost {
        return Err(ConfigError::at(
            line,
            format!("`{set}` needs an `action` for the rules that are not named"),
        ));
    }
    if group.is_none() && rules.is_empty() {
        return Err(ConfigError::at(line, format!("`{set}` changes nothing")));
    }
    let mut config = SetConfig {
        line,
        action: group,
        rules: Vec::new(),
    };
    for (name, value) in rules {
        let line = line_of(&name);
        let id = RuleId::named(&name.value).ok_or_else(|| {
            let hint = closest(&name.value)
                .map(|known| format!(", did you mean {known}?"))
                .unwrap_or_default();
            ConfigError::at(line, format!("there is no rule '{}'{hint}", name.value))
        })?;
        let rule = id.rule();
        if rule.set != set {
            return Err(ConfigError::at(
                line,
                format!("{} belongs to `{}`, not to `{set}`", rule.name, rule.set),
            ));
        }
        if config.rules.iter().any(|(other, ..)| *other == id) {
            return Err(ConfigError::at(
                line,
                format!("{} is named twice", rule.name),
            ));
        }
        let action = action(&value.value, line_of(&value))?;
        config.rules.push((id, action, line));
    }
    Ok(config)
}

/// The rule whose name is a few letters away.
fn closest(name: &str) -> Option<&'static str> {
    let name = name.to_ascii_lowercase();
    RULES
        .iter()
        .map(|rule| {
            let known = rule.name.to_ascii_lowercase();
            (distance(name.as_bytes(), known.as_bytes()), rule.name)
        })
        .min()
        .filter(|(distance, known)| *distance <= known.len() / 3)
        .map(|(_, known)| known)
}

/// How many letters to add, drop or change (Levenshtein).
fn distance(a: &[u8], b: &[u8]) -> usize {
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, x) in a.iter().enumerate() {
        let mut diagonal = row[0];
        row[0] = i + 1;
        for (j, y) in b.iter().enumerate() {
            let changed = diagonal + usize::from(x != y);
            diagonal = row[j + 1];
            row[j + 1] = changed.min(row[j] + 1).min(diagonal + 1);
        }
    }
    row[b.len()]
}

/// `lists.yml`: names and what they stand for.
pub(crate) type Lists = BTreeMap<String, Vec<Entry>>;

/// Read `lists.yml`. A list may name others, not itself.
pub(crate) fn parse_lists(yaml: &str) -> Parsed<Lists> {
    if is_blank(yaml) {
        return Ok(Lists::new());
    }
    struct Raw(Vec<(Spanned<String>, Option<Spanned<Entries>>)>);
    impl<'de> Deserialize<'de> for Raw {
        fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
            struct InOrder;
            impl<'de> Visitor<'de> for InOrder {
                type Value = Raw;
                fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                    f.write_str("lists by name, as in `office: [1.2.3.4]`")
                }
                fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Raw, A::Error> {
                    let mut lists = Vec::new();
                    while let Some(list) = map.next_entry()? {
                        lists.push(list);
                    }
                    Ok(Raw(lists))
                }
            }
            deserializer.deserialize_map(InOrder)
        }
    }
    let mut lists = Lists::new();
    for (name, list) in read::<Raw>(yaml)?.0 {
        let line = line_of(&name);
        let key = list_name(&name.value).map_err(|err| ConfigError::at(line, err))?;
        let Some(list) = list else {
            return Err(ConfigError::at(line, format!("list '{key}' is empty")));
        };
        let entries = entries(&key, list)?;
        if lists.insert(key.clone(), entries).is_some() {
            return Err(ConfigError::at(
                line,
                format!("list '{key}' is there twice"),
            ));
        }
    }
    for name in lists.keys() {
        no_cycle(&lists, name, &mut Vec::new())?;
    }
    Ok(lists)
}

fn no_cycle<'a>(lists: &'a Lists, name: &'a str, above: &mut Vec<&'a str>) -> Parsed<()> {
    for entry in lists.get(name).into_iter().flatten() {
        let Who::List(inner) = &entry.who else {
            continue;
        };
        if !lists.contains_key(inner) {
            return Err(unknown_list(lists, inner, entry.line));
        }
        if inner == name || above.contains(&inner.as_str()) {
            return Err(ConfigError::at(
                entry.line,
                format!("list '{inner}' contains itself"),
            ));
        }
        above.push(name);
        no_cycle(lists, inner, above)?;
        above.pop();
    }
    Ok(())
}

pub(crate) fn unknown_list(lists: &Lists, name: &str, line: Option<u64>) -> ConfigError {
    let known: Vec<_> = lists.keys().map(String::as_str).collect();
    let known = if known.is_empty() {
        "lists.yml has none".to_string()
    } else {
        format!("lists.yml has {}", known.join(", "))
    };
    ConfigError::at(line, format!("there is no list '{name}': {known}"))
}

/// Whether a file that cannot be read asks for `monitor`: that mode promises to
/// refuse nothing, and a slip elsewhere in the file must not break it.
pub(crate) fn asks_to_monitor(yaml: &str) -> bool {
    yaml.lines().any(|line| {
        line.strip_prefix("mode:").is_some_and(|value| {
            let value = value.split('#').next().unwrap_or_default().trim();
            value.trim_matches(['"', '\'']) == "monitor"
        })
    })
}

#[cfg(test)]
mod tests;
