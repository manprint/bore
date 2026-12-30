//! The rules by name: the three rule groups that AWS WAF turns on by default,
//! with the names and the default actions AWS gives them.
//!
//! `scripts/firewall/check_aws_rules.py` compares this table with the AWS
//! documentation, `tests/fixtures/firewall/aws-rules.json` is what it last saw.

use std::fmt;
use std::sync::{Arc, LazyLock};

use super::inspect::{BODY_WINDOW, MAX_COOKIE, MAX_PATH, MAX_QUERY};
use crate::firewall::policy::REPUTATION;

/// One of the three rule groups, by its name in a file.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum RuleSet {
    /// Addresses known for attacks (`AWSManagedRulesAmazonIpReputationList`).
    IpReputation,
    /// The core rule set (`AWSManagedRulesCommonRuleSet`).
    Core,
    /// Known bad inputs (`AWSManagedRulesKnownBadInputsRuleSet`).
    KnownBadInputs,
}

impl RuleSet {
    /// All of them, in the order they are applied.
    pub const ALL: [RuleSet; 3] = [
        RuleSet::IpReputation,
        RuleSet::Core,
        RuleSet::KnownBadInputs,
    ];

    /// The name in a file.
    pub fn name(self) -> &'static str {
        match self {
            RuleSet::IpReputation => "ip-reputation",
            RuleSet::Core => "core",
            RuleSet::KnownBadInputs => "known-bad-inputs",
        }
    }

    /// The name AWS gives it.
    pub fn aws_name(self) -> &'static str {
        match self {
            RuleSet::IpReputation => "AWSManagedRulesAmazonIpReputationList",
            RuleSet::Core => "AWSManagedRulesCommonRuleSet",
            RuleSet::KnownBadInputs => "AWSManagedRulesKnownBadInputsRuleSet",
        }
    }
}

impl fmt::Display for RuleSet {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// What a rule looks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Family {
    /// The address is in the list of this number.
    Listed(usize),
    NoUserAgent,
    BadBot,
    TooLarge,
    CloudMetadata,
    LocalFile,
    RestrictedExtension,
    RemoteFile,
    Xss,
    JavaRce,
    Propfind,
    ExploitablePath,
    Log4j,
    React2Shell,
    Java4Shell,
    Ruby2Shell,
    /// The same attack, in a form made of parts.
    Ruby2ShellInParts,
    /// Cannot happen on a vhost; the text says why.
    Covered(&'static str),
}

impl Family {
    /// For sets of families. A `Covered` one is in none.
    pub(crate) const fn bit(self) -> u32 {
        match self {
            Family::Listed(list) => 1 << list,
            Family::NoUserAgent => 1 << 3,
            Family::BadBot => 1 << 4,
            Family::TooLarge => 1 << 5,
            Family::CloudMetadata => 1 << 6,
            Family::LocalFile => 1 << 7,
            Family::RestrictedExtension => 1 << 8,
            Family::RemoteFile => 1 << 9,
            Family::Xss => 1 << 10,
            Family::JavaRce => 1 << 11,
            Family::Propfind => 1 << 12,
            Family::ExploitablePath => 1 << 13,
            Family::Log4j => 1 << 14,
            Family::React2Shell => 1 << 15,
            Family::Java4Shell => 1 << 16,
            Family::Ruby2Shell => 1 << 17,
            Family::Ruby2ShellInParts => 1 << 18,
            Family::Covered(_) => 0,
        }
    }
}

/// Where a rule looks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Part {
    Address,
    Method,
    Path,
    Query,
    Cookie,
    /// Every header but `Cookie`.
    Header,
    Authorization,
    Body,
}

impl Part {
    pub(crate) const COUNT: usize = 8;
}

/// One rule of the catalog.
#[derive(Debug)]
pub struct Rule {
    /// The AWS name.
    pub name: &'static str,
    /// The group it belongs to.
    pub set: RuleSet,
    /// AWS leaves it in `count`: it blocks only when named.
    pub count_by_default: bool,
    pub(crate) family: Family,
    pub(crate) part: Part,
}

impl Rule {
    /// Where it looks.
    pub fn place(&self) -> &'static str {
        match self.part {
            Part::Address => "address",
            Part::Method => "method",
            Part::Path => "path",
            Part::Query => "query",
            Part::Cookie => "cookies",
            Part::Header | Part::Authorization => "headers",
            Part::Body => "body",
        }
    }

    /// What it looks for.
    pub fn about(&self) -> String {
        let text = match self.family {
            Family::Listed(list) => return format!("one of reputation/{}", REPUTATION[list]),
            Family::TooLarge => {
                let most = match self.part {
                    Part::Path => MAX_PATH,
                    Part::Query => MAX_QUERY,
                    Part::Cookie => MAX_COOKIE,
                    _ => BODY_WINDOW,
                };
                return format!("more than {most} bytes");
            }
            Family::Covered(why) => return format!("never met: {why}"),
            Family::NoUserAgent => "no User-Agent, or an empty one",
            Family::BadBot => "the User-Agent of a tool that looks for holes",
            Family::CloudMetadata => "the metadata service of a cloud, as 169.254.169.254",
            Family::LocalFile => "a file of the system, as ../../etc/passwd",
            Family::RestrictedExtension => "a file that is not for visitors, as .log or .ini",
            Family::RemoteFile => "a URL whose host is an IP address",
            Family::Xss => "a script for the browser of someone else",
            Family::JavaRce => "a Java object that runs commands, as CVE-2022-22965",
            Family::Propfind => "PROPFIND, of WebDAV",
            Family::ExploitablePath => "what only attackers ask for, as /WEB-INF",
            Family::Log4j => "a lookup of Log4j, as ${jndi:...}: CVE-2021-44228",
            Family::React2Shell => "commands for a React server: CVE-2025-55182",
            Family::Java4Shell if self.part == Part::Authorization => {
                "the same, in Authorization: CVE-2026-114938"
            }
            Family::Java4Shell => "Base64 that breaks the decoder of Java: CVE-2026-114938",
            Family::Ruby2Shell => "a method that breaks Ruby: CVE-2026-132825",
            Family::Ruby2ShellInParts => "the same, in a form made of parts: CVE-2026-132825",
        };
        text.to_string()
    }
}

const fn rule(set: RuleSet, name: &'static str, family: Family, part: Part) -> Rule {
    Rule {
        name,
        set,
        count_by_default: false,
        family,
        part,
    }
}

const fn counted(set: RuleSet, name: &'static str, family: Family, part: Part) -> Rule {
    Rule {
        count_by_default: true,
        ..rule(set, name, family, part)
    }
}

use Family::*;
use RuleSet::{Core, IpReputation, KnownBadInputs};

const NOT_ROUTED: &str = "a vhost is chosen by its Host header: another name gets 421";
const NO_HTTP2: &str = "vhosts speak HTTP/1.1 only";

/// Every rule.
pub static RULES: [Rule; 46] = [
    rule(
        IpReputation,
        "AWSManagedIPReputationList",
        Listed(0),
        Part::Address,
    ),
    rule(
        IpReputation,
        "AWSManagedReconnaissanceList",
        Listed(1),
        Part::Address,
    ),
    counted(
        IpReputation,
        "AWSManagedIPDDoSList",
        Listed(2),
        Part::Address,
    ),
    rule(Core, "NoUserAgent_HEADER", NoUserAgent, Part::Header),
    rule(Core, "UserAgent_BadBots_HEADER", BadBot, Part::Header),
    rule(Core, "SizeRestrictions_QUERYSTRING", TooLarge, Part::Query),
    rule(
        Core,
        "SizeRestrictions_Cookie_HEADER",
        TooLarge,
        Part::Cookie,
    ),
    rule(Core, "SizeRestrictions_BODY", TooLarge, Part::Body),
    rule(Core, "SizeRestrictions_URIPATH", TooLarge, Part::Path),
    rule(Core, "EC2MetaDataSSRF_BODY", CloudMetadata, Part::Body),
    rule(Core, "EC2MetaDataSSRF_COOKIE", CloudMetadata, Part::Cookie),
    rule(Core, "EC2MetaDataSSRF_URIPATH", CloudMetadata, Part::Path),
    rule(
        Core,
        "EC2MetaDataSSRF_QUERYARGUMENTS",
        CloudMetadata,
        Part::Query,
    ),
    rule(Core, "GenericLFI_QUERYARGUMENTS", LocalFile, Part::Query),
    rule(Core, "GenericLFI_URIPATH", LocalFile, Part::Path),
    rule(Core, "GenericLFI_BODY", LocalFile, Part::Body),
    rule(
        Core,
        "RestrictedExtensions_URIPATH",
        RestrictedExtension,
        Part::Path,
    ),
    rule(
        Core,
        "RestrictedExtensions_QUERYARGUMENTS",
        RestrictedExtension,
        Part::Query,
    ),
    rule(Core, "GenericRFI_QUERYARGUMENTS", RemoteFile, Part::Query),
    rule(Core, "GenericRFI_BODY", RemoteFile, Part::Body),
    rule(Core, "GenericRFI_URIPATH", RemoteFile, Part::Path),
    rule(Core, "CrossSiteScripting_COOKIE", Xss, Part::Cookie),
    rule(Core, "CrossSiteScripting_HEADER", Xss, Part::Header),
    rule(Core, "CrossSiteScripting_QUERYARGUMENTS", Xss, Part::Query),
    rule(Core, "CrossSiteScripting_BODY", Xss, Part::Body),
    rule(Core, "CrossSiteScripting_URIPATH", Xss, Part::Path),
    rule(
        KnownBadInputs,
        "JavaDeserializationRCE_HEADER",
        JavaRce,
        Part::Header,
    ),
    rule(
        KnownBadInputs,
        "JavaDeserializationRCE_BODY",
        JavaRce,
        Part::Body,
    ),
    rule(
        KnownBadInputs,
        "JavaDeserializationRCE_URIPATH",
        JavaRce,
        Part::Path,
    ),
    rule(
        KnownBadInputs,
        "JavaDeserializationRCE_QUERYSTRING",
        JavaRce,
        Part::Query,
    ),
    rule(
        KnownBadInputs,
        "Host_localhost_HEADER",
        Covered(NOT_ROUTED),
        Part::Header,
    ),
    rule(KnownBadInputs, "PROPFIND_METHOD", Propfind, Part::Method),
    rule(
        KnownBadInputs,
        "ExploitablePaths_URIPATH",
        ExploitablePath,
        Part::Path,
    ),
    rule(KnownBadInputs, "Log4JRCE_HEADER", Log4j, Part::Header),
    rule(KnownBadInputs, "Log4JRCE_QUERYSTRING", Log4j, Part::Query),
    rule(KnownBadInputs, "Log4JRCE_BODY", Log4j, Part::Body),
    rule(KnownBadInputs, "Log4JRCE_URIPATH", Log4j, Part::Path),
    rule(KnownBadInputs, "ReactJSRCE_BODY", React2Shell, Part::Body),
    counted(
        KnownBadInputs,
        "ApacheMod_HTTP2",
        Covered(NO_HTTP2),
        Part::Header,
    ),
    counted(KnownBadInputs, "Java4Shell_BODY", Java4Shell, Part::Body),
    counted(
        KnownBadInputs,
        "Java4Shell_QUERYARGUMENTS",
        Java4Shell,
        Part::Query,
    ),
    counted(
        KnownBadInputs,
        "Java4Shell_HEADER",
        Java4Shell,
        Part::Header,
    ),
    counted(
        KnownBadInputs,
        "Java4Shell_AUTHORIZATION_HEADER",
        Java4Shell,
        Part::Authorization,
    ),
    counted(
        KnownBadInputs,
        "Ruby2Shell_METHODOVERRIDE_HEADER",
        Ruby2Shell,
        Part::Header,
    ),
    counted(
        KnownBadInputs,
        "Ruby2Shell_MethodOverride_BODY",
        Ruby2Shell,
        Part::Body,
    ),
    counted(
        KnownBadInputs,
        "Ruby2Shell_MULTIPARTMETHOD",
        Ruby2ShellInParts,
        Part::Body,
    ),
];

/// A rule by its place in [`RULES`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) struct RuleId(u8);

impl RuleId {
    pub(crate) fn all() -> impl Iterator<Item = RuleId> {
        (0..RULES.len() as u8).map(RuleId)
    }

    /// The rule a file names; the letter case does not matter.
    pub(crate) fn named(name: &str) -> Option<RuleId> {
        Self::all().find(|id| id.rule().name.eq_ignore_ascii_case(name))
    }

    pub(crate) fn rule(self) -> &'static Rule {
        &RULES[usize::from(self.0)]
    }

    pub(crate) fn label(self) -> Arc<str> {
        LABELS[self.index()].clone()
    }

    pub(crate) fn index(self) -> usize {
        usize::from(self.0)
    }
}

/// The names, ready to be recorded.
static LABELS: LazyLock<Vec<Arc<str>>> =
    LazyLock::new(|| RULES.iter().map(|rule| rule.name.into()).collect());

/// What happens when a rule matches.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum Action {
    /// The rule is not looked at.
    #[default]
    Disabled,
    /// The request passes and the match is recorded.
    Count,
    /// The request is refused.
    Block,
}

impl Action {
    pub(crate) fn parse(text: &str) -> Result<Self, String> {
        match text {
            "block" => Ok(Action::Block),
            "count" => Ok(Action::Count),
            "disabled" => Ok(Action::Disabled),
            other => Err(format!(
                "'{other}' is not an action: use block, count or disabled"
            )),
        }
    }

    /// The name in a file.
    pub fn name(self) -> &'static str {
        match self {
            Action::Disabled => "disabled",
            Action::Count => "count",
            Action::Block => "block",
        }
    }
}

/// The action of every rule.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Actions([Action; RULES.len()]);

impl Default for Actions {
    fn default() -> Self {
        Actions([Action::Disabled; RULES.len()])
    }
}

impl Actions {
    pub(crate) fn of(&self, id: RuleId) -> Action {
        self.0[id.index()]
    }

    pub(crate) fn set(&mut self, id: RuleId, action: Action) {
        self.0[id.index()] = action;
    }

    /// `block` on a whole group leaves in `count` the rules AWS leaves there:
    /// they are young, and naming one is how to make it block.
    pub(crate) fn set_group(&mut self, set: RuleSet, action: Action) {
        for id in RuleId::all().filter(|id| id.rule().set == set) {
            let gentle = action == Action::Block && id.rule().count_by_default;
            self.set(id, if gentle { Action::Count } else { action });
        }
    }

    /// The stricter action of each rule.
    pub(crate) fn strictest(&self, other: &Self) -> Self {
        let mut actions = self.clone();
        for id in RuleId::all() {
            actions.set(id, self.of(id).max(other.of(id)));
        }
        actions
    }

    pub(crate) fn any(&self) -> bool {
        self.0.iter().any(|action| *action != Action::Disabled)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_unique_and_found_in_any_letter_case() {
        for id in RuleId::all() {
            let name = id.rule().name;
            assert_eq!(RuleId::named(name), Some(id));
            assert_eq!(RuleId::named(&name.to_uppercase()), Some(id));
            assert_eq!(RuleId::named(&name.to_lowercase()), Some(id));
        }
        for unknown in ["", "NoUserAgent", "AdminProtection_URIPath", "core"] {
            assert_eq!(RuleId::named(unknown), None, "{unknown}");
        }
    }

    /// The table against the AWS documentation, as last downloaded.
    #[test]
    fn the_catalog_is_the_one_aws_documents() {
        let saved = include_str!("../../../tests/fixtures/firewall/aws-rules.json");
        let saved: Vec<serde_json::Value> = serde_json::from_str(saved).unwrap();
        let documented: Vec<_> = saved
            .iter()
            .map(|rule| {
                (
                    rule["set"].as_str().unwrap(),
                    rule["name"].as_str().unwrap(),
                    rule["action"].as_str().unwrap(),
                )
            })
            .collect();
        let ours: Vec<_> = RULES
            .iter()
            .map(|rule| {
                let action = if rule.count_by_default {
                    "Count"
                } else {
                    "Block"
                };
                (rule.set.name(), rule.name, action)
            })
            .collect();
        assert_eq!(ours, documented);
    }

    #[test]
    fn blocking_a_group_leaves_the_young_rules_in_count() {
        let mut actions = Actions::default();
        assert!(!actions.any());
        actions.set_group(KnownBadInputs, Action::Block);
        let of = |actions: &Actions, name| actions.of(RuleId::named(name).unwrap());
        assert_eq!(of(&actions, "Log4JRCE_BODY"), Action::Block);
        assert_eq!(of(&actions, "Java4Shell_BODY"), Action::Count);
        assert_eq!(of(&actions, "NoUserAgent_HEADER"), Action::Disabled);
        actions.set(RuleId::named("Java4Shell_BODY").unwrap(), Action::Block);
        assert_eq!(of(&actions, "Java4Shell_BODY"), Action::Block);
        actions.set_group(KnownBadInputs, Action::Count);
        assert_eq!(of(&actions, "Java4Shell_BODY"), Action::Count);
        assert_eq!(of(&actions, "Log4JRCE_BODY"), Action::Count);
        actions.set_group(KnownBadInputs, Action::Disabled);
        assert!(!actions.any());
    }

    #[test]
    fn the_strictest_of_two_is_taken_rule_by_rule() {
        let (mut a, mut b) = (Actions::default(), Actions::default());
        a.set_group(Core, Action::Block);
        b.set_group(Core, Action::Count);
        b.set_group(IpReputation, Action::Count);
        let both = a.strictest(&b);
        assert_eq!(both, b.strictest(&a));
        for id in RuleId::all() {
            assert_eq!(both.of(id), a.of(id).max(b.of(id)));
        }
    }

    #[test]
    fn actions_are_spelled_one_way() {
        for action in [Action::Block, Action::Count, Action::Disabled] {
            assert_eq!(Action::parse(action.name()), Ok(action));
        }
        for bad in ["", "Block", "allow", "true", "off", "blocked"] {
            assert!(Action::parse(bad).unwrap_err().contains(bad), "{bad}");
        }
    }
}
