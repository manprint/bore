use super::*;

const KINDS: [Kind; 9] = [
    Kind::Control,
    Kind::Admin,
    Kind::FastLink,
    Kind::WebTransfer,
    Kind::Vhost,
    Kind::Port,
    Kind::Secret,
    Kind::Vpn,
    Kind::Jump,
];

fn ok(kind: Kind, yaml: &str) -> FileConfig {
    parse_file(kind, yaml).unwrap_or_else(|err| panic!("{kind:?}: {err}\n{yaml}"))
}

/// The line and the message a file is refused with.
fn refused(kind: Kind, yaml: &str) -> (u64, String) {
    match parse_file(kind, yaml) {
        Ok(config) => panic!("{kind:?} accepted {yaml:?}: {config:?}"),
        Err(err) => (err.line.unwrap_or(0), err.message),
    }
}

fn entries_of(list: &[Entry]) -> Vec<String> {
    list.iter().map(|entry| entry.who.to_string()).collect()
}

#[test]
fn a_file_says_who_enters_and_who_does_not() {
    let yaml = "\
# Italia e Spagna, tranne una rete
mode: monitor
allow: [country:it, continent:EU, \"203.0.113.173\", 10.1.2.3/8, list:Ufficio, private]
deny:
  - 203.0.113.0/24
  - 2001:db8::/32   # commento
  - '::1'
";
    for kind in KINDS {
        let config = ok(kind, yaml);
        assert_eq!(config.mode, Mode::Monitor);
        assert_eq!(config.status, Status::Forbidden);
        assert_eq!(
            entries_of(config.allow.as_ref().unwrap()),
            [
                "country:IT",
                "continent:EU",
                "203.0.113.173",
                "10.0.0.0/8",
                "list:ufficio",
                "private",
            ]
        );
        assert_eq!(
            entries_of(&config.deny),
            ["203.0.113.0/24", "2001:db8::/32", "::1"]
        );
        let lines: Vec<_> = config.deny.iter().map(|entry| entry.line).collect();
        assert_eq!(lines, [Some(5), Some(6), Some(7)]);
        assert_eq!(config.allow.unwrap()[0].line, Some(3));
    }
}

#[test]
fn what_is_left_out_has_its_default() {
    let config = ok(Kind::Vhost, "deny: [any]");
    assert_eq!(config.mode, Mode::Enforce);
    assert_eq!(config.status, Status::Forbidden);
    assert_eq!(config.allow, None);
    assert!(config.paths.is_empty() && config.waf.sets.is_empty());
    assert!(config.rate_limit.is_none() && config.ban.is_none());
}

/// The same file in the other ways YAML allows.
#[test]
fn a_file_can_be_written_in_more_than_one_way() {
    let expected = ok(Kind::Vhost, "allow: [any]\ndeny: [1.2.3.4]\n");
    for yaml in [
        "deny:\n- 1.2.3.4\nallow:\n- any\n",
        "allow: any\ndeny: 1.2.3.4\n",
        "{\"allow\": [\"any\"], \"deny\": [\"1.2.3.4\"]}",
        "---\nallow: ['any']\ndeny: ['1.2.3.4']\n",
        "allow: [any,]\r\ndeny: [1.2.3.4]\r\n",
        "\u{feff}allow: [any]\ndeny: [1.2.3.4]\n",
        "deny: &bad [1.2.3.4]\nallow: [any]\n",
    ] {
        let config = ok(Kind::Vhost, yaml);
        assert_eq!(config.allow.is_some(), expected.allow.is_some(), "{yaml}");
        assert_eq!(entries_of(&config.deny), ["1.2.3.4"], "{yaml}");
        assert_eq!(entries_of(&config.allow.unwrap()), ["any"], "{yaml}");
    }
}

/// Every slip is found, on its line, for every kind of component.
#[test]
fn slips_are_errors_with_their_line() {
    for (yaml, line, message) in [
        // Keys.
        ("alow: [any]\n", 1, "unknown field `alow`"),
        ("allow: [any]\ndenny: [any]\n", 2, "unknown field `denny`"),
        ("Allow: [any]\n", 1, "unknown field `Allow`"),
        ("rate_limit: 5\n", 1, "unknown field `rate_limit`"),
        (
            "allow: [any]\nallow: [1.2.3.4]\n",
            2,
            "duplicate mapping key",
        ),
        // Keys left without a value would open the door.
        ("allow:\n", 1, "this key has no value"),
        ("allow: ~\ndeny: [any]\n", 1, "this key has no value"),
        ("allow: null\n", 1, "this key has no value"),
        ("allow: [any]\ndeny:\n", 2, "this key has no value"),
        ("mode:\nallow: [any]\n", 1, "this key has no value"),
        ("allow: []\n", 1, "`allow` is empty; to let nobody in"),
        ("allow: [any]\ndeny: []\n", 2, "`deny` is empty"),
        // Values.
        ("mode: monitr\nallow: [any]\n", 1, "unknown variant"),
        ("mode: Monitor\nallow: [any]\n", 1, "unknown variant"),
        ("mode: true\nallow: [any]\n", 1, "unknown variant"),
        ("allow: {country: IT}\n", 1, "a list such as"),
        ("allow: 10\n", 1, "a list such as"),
        ("allow: [[1.2.3.4]]\n", 1, "string"),
        ("allow: [country: IT]\n", 1, "string"),
        ("allow: [1.2.3.4, ~]\n", 1, "null"),
        // Entries.
        ("allow:\n  - 1.2.3.4\n  - 1.2.3.400\n", 3, "'1.2.3.400'"),
        ("allow: [1.2.3.4/33]\n", 1, "from 0 to 32"),
        ("allow: ['2001:db8::/129']\n", 1, "from 0 to 128"),
        ("allow: [IT]\n", 1, "write country:IT"),
        ("allow: [country:ITA]\n", 1, "'country:ITA'"),
        ("allow: [country:UK]\n", 1, "country:GB"),
        ("allow: [country:EU]\n", 1, "continent:EU"),
        ("allow: ['country: IT']\n", 1, "is not one entry"),
        ("allow: [continent:IT]\n", 1, "is not a continent"),
        ("allow: [geo:IT]\n", 1, "there is no 'geo:'"),
        ("allow: [Country:IT]\n", 1, "there is no 'Country:'"),
        ("allow: ['list:']\n", 1, "is not a list name"),
        ("allow: [list:a.b]\n", 1, "is not a list name"),
        ("allow: [list:../x]\n", 1, "is not a list name"),
        ("allow: [example.com]\n", 1, "names are not resolved"),
        ("allow: [ANY]\n", 1, "'ANY'"),
        ("allow: ['']\n", 1, "''"),
        ("allow: '1.2.3.4, 5.6.7.8'\n", 1, "separate them"),
        ("allow: [1.2.3.4 5.6.7.8]\n", 1, "separate them"),
        ("allow: [10]\n", 1, "'10'"),
        // Structure.
        ("- allow\n", 1, "mapping"),
        ("allow\n", 1, "mapping"),
        ("allow: [any\n", 1, "unclosed"),
        ("allow: [any]\n garbage\n", 2, ""),
        (
            "allow: [any]\n---\ndeny: [any]\n",
            3,
            "multiple YAML documents",
        ),
        ("allow: *who\n", 1, ""),
        // Limits and bans.
        ("rate-limit: 5\n", 1, "mapping"),
        ("rate-limit: {requests: 5}\n", 1, "missing field `per`"),
        ("rate-limit: {per: 1m}\n", 1, "missing field `requests`"),
        (
            "rate-limit:\n  requests: 0\n  per: 1m\n",
            2,
            "`requests` must be at least 1",
        ),
        ("rate-limit: {requests: -1, per: 1m}\n", 1, "u32"),
        (
            "rate-limit:\n  requests: 5\n  per: 60\n",
            3,
            "'60' is not a duration",
        ),
        ("rate-limit: {requests: 5, per: 0s}\n", 1, "no time at all"),
        ("rate-limit: {requests: 5, per: 2d}\n", 1, "at most 1d"),
        ("rate-limit: {requests: 5, per: 1w}\n", 1, "not a duration"),
        (
            "rate-limit: {requests: 5, per: 1.5m}\n",
            1,
            "not a duration",
        ),
        ("rate-limit: {requests: 5, per: m}\n", 1, "not a duration"),
        (
            "rate-limit: {requests: 5, per: 99999999999999999999s}\n",
            1,
            "not a duration",
        ),
        (
            "rate-limit: {requests: 5, per: 1m, burst: 3}\n",
            1,
            "unknown field `burst`",
        ),
        (
            "rate-limit: {requests: 5, per: 1m, except: []}\n",
            1,
            "`except` is empty",
        ),
        (
            "deny: [any]\nban: {after: 5, within: 1m}\n",
            2,
            "missing field `for`",
        ),
        (
            "deny: [any]\nban: {after: 0, within: 1m, for: 1h}\n",
            2,
            "`after` must be at least 1",
        ),
        (
            "deny: [any]\nban: {after: 5, within: 1m, for: 31d}\n",
            2,
            "at most 30d",
        ),
        (
            "deny: [any]\nban: {after: 10001, within: 1m, for: 1h}\n",
            2,
            "`after` must be at most 10000",
        ),
        (
            "rate-limit: {requests: 1000001, per: 1m}\n",
            1,
            "`requests` must be at most 1000000",
        ),
        // Files that do nothing.
        ("", 0, "the file is empty"),
        ("\n  \n", 0, "the file is empty"),
        ("# allow: [any]\n", 0, "the file is empty"),
        ("---\n", 0, "the file is empty"),
        ("mode: enforce\n", 0, "restricts nothing"),
    ] {
        for kind in KINDS {
            let (at, text) = refused(kind, yaml);
            assert!(
                text.contains(message),
                "{kind:?} {yaml:?}: expected {message:?}, got {text:?}"
            );
            assert_eq!(at, line, "{kind:?} {yaml:?}: {text}");
            assert!(!text.contains(" at line "), "said twice: {text}");
        }
    }
}

/// A ban alone has something to count only where there are passwords.
#[test]
fn a_ban_needs_refusals() {
    let yaml = "ban: {after: 5, within: 1m, for: 1h}\n";
    for kind in KINDS {
        if matches!(kind, Kind::Admin | Kind::Control) {
            assert!(ok(kind, yaml).ban.is_some());
        } else {
            let (_, text) = refused(kind, yaml);
            assert!(
                text.contains("nothing in this file refuses"),
                "{kind:?}: {text}"
            );
        }
    }
}

/// Which keys each kind of file may have: the table of the manual.
#[test]
fn a_key_where_it_has_no_meaning_is_an_error() {
    use Kind::*;
    let paths = "paths: [{path: /admin, deny: [any]}]\n";
    for (yaml, allowed, message) in [
        (
            "status: 404\ndeny: [any]\n".to_string(),
            &[Admin, FastLink, WebTransfer, Vhost][..],
            "`status`",
        ),
        (
            format!("status: 404\n{paths}"),
            &[Vhost, Port],
            "", // `paths`, on the second line, where neither is allowed
        ),
        (paths.to_string(), &[Vhost, Port], "`paths` is for"),
        ("waf: count\n".to_string(), &[Vhost], "`waf` is for vhosts"),
        (
            "rate-limit: {requests: 1, per: 1s}\nban: {after: 1, within: 1s, for: 1s}\n"
                .to_string(),
            &KINDS,
            "",
        ),
    ] {
        for kind in KINDS {
            if allowed.contains(&kind) {
                ok(kind, &yaml);
            } else {
                let (line, text) = refused(kind, &yaml);
                assert!(line == 1 || message.is_empty(), "{kind:?}: {text}");
                assert!(text.contains(message), "{kind:?}: {text}");
            }
        }
    }
}

#[test]
fn status_is_403_or_404() {
    let of = |status: &str| parse_file(Kind::Admin, &format!("deny: [any]\nstatus: {status}\n"));
    assert_eq!(of("403").unwrap().status, Status::Forbidden);
    assert_eq!(of("404").unwrap().status, Status::NotFound);
    for bad in ["200", "401", "500", "0"] {
        let err = of(bad).unwrap_err();
        assert_eq!(err.line, Some(2));
        assert!(err.message.contains(&format!("not {bad}")), "{err}");
    }
    for bad in ["forbidden", "70000", "-1", "4e2", "[403]"] {
        assert_eq!(of(bad).unwrap_err().line, Some(2), "{bad}");
    }
}

#[test]
fn paths_have_rules_of_their_own() {
    let yaml = "\
allow: [country:IT]
paths:
  - path: /Admin/
    allow: [list:miei]
    status: 404
  - path: /webhook/stripe
    allow: [any]
    deny: [203.0.113.9]
  - path: /città alta
    deny: [any]
  - path: /
    rate-limit: {requests: 10, per: 1m, except: [private]}
";
    for kind in [Kind::Vhost, Kind::Port] {
        let config = ok(kind, yaml);
        let paths: Vec<_> = config.paths.iter().map(|p| p.path.as_str()).collect();
        assert_eq!(paths, ["/admin", "/webhook/stripe", "/città alta", ""]);
        let [admin, webhook, city, root] = &config.paths[..] else {
            panic!()
        };
        assert_eq!((admin.line, webhook.line), (Some(3), Some(6)));
        assert_eq!(admin.status, Some(Status::NotFound));
        assert_eq!(entries_of(admin.allow.as_ref().unwrap()), ["list:miei"]);
        assert_eq!(webhook.status, None);
        assert_eq!(entries_of(&webhook.deny), ["203.0.113.9"]);
        assert_eq!(city.allow, None);
        let rate = root.rate_limit.as_ref().unwrap();
        assert_eq!((rate.requests, rate.per), (10, Duration::from_secs(60)));
        assert_eq!(entries_of(&rate.except), ["private"]);
    }
}

#[test]
fn paths_are_checked_one_by_one() {
    for (paths, line, message) in [
        ("[]", 1, "`paths` is empty"),
        ("[/admin]", 1, "mapping"),
        ("/admin", 1, "sequence"),
        ("[{allow: [any]}]", 1, "missing field `path`"),
        ("[{path: /a}]", 1, "changes nothing"),
        ("[{path: /a, status: 404}]", 1, "changes nothing"),
        ("[{path: /a, alow: [any]}]", 1, "unknown field `alow`"),
        ("[{path: /a, allow: }]", 1, "this key has no value"),
        ("[{path: /a, mode: monitor}]", 1, "unknown field `mode`"),
        ("[{path: /a, ban: {}}]", 1, "unknown field `ban`"),
        ("[{path: admin, deny: [any]}]", 1, "must start with '/'"),
        ("[{path: '', deny: [any]}]", 1, "must start with '/'"),
        ("[{path: '/*.php', deny: [any]}]", 1, "no wildcards"),
        ("[{path: '/a?b', deny: [any]}]", 1, "must end before '?'"),
        ("[{path: '/a#b', deny: [any]}]", 1, "must end before '?'"),
        ("[{path: '/%61', deny: [any]}]", 1, "has a '%'"),
        ("[{path: '/a\\b', deny: [any]}]", 1, "cannot be told apart"),
        ("[{path: '/a;b', deny: [any]}]", 1, "cannot be told apart"),
        (
            "[{path: \"/a\\0\", deny: [any]}]",
            1,
            "cannot be told apart",
        ),
        ("[{path: //a, deny: [any]}]", 1, "no empty parts"),
        ("[{path: /a//b, deny: [any]}]", 1, "no empty parts"),
        ("[{path: //, deny: [any]}]", 1, "no empty parts"),
        ("[{path: /a/../b, deny: [any]}]", 1, "ending with a dot"),
        ("[{path: /., deny: [any]}]", 1, "ending with a dot"),
        ("[{path: /a./b, deny: [any]}]", 1, "ending with a dot"),
        (
            "\n  - {path: /a, deny: [any]}\n  - {path: /A/, deny: [any]}",
            3,
            "'/A/' is already described at line 2",
        ),
    ] {
        let yaml = format!("paths: {paths}\n");
        for kind in [Kind::Vhost, Kind::Port] {
            let (at, text) = refused(kind, &yaml);
            assert!(text.contains(message), "{yaml}: {text}");
            assert_eq!(at, line, "{yaml}: {text}");
        }
    }
}

// ─── waf ─────────────────────────────────────────────────────────────────────

fn set(config: &WafConfig, set: RuleSet) -> (Option<Action>, Vec<(&'static str, Action)>) {
    let set = &config.sets[&set];
    let rules = set
        .rules
        .iter()
        .map(|(id, action, _)| (id.rule().name, *action))
        .collect();
    (set.action, rules)
}

#[test]
fn waf_is_one_action_for_all_or_one_for_each_group() {
    for action in [Action::Block, Action::Count, Action::Disabled] {
        let config = ok(Kind::Vhost, &format!("waf: {}\n", action.name())).waf;
        for group in RuleSet::ALL {
            assert_eq!(set(&config, group), (Some(action), vec![]));
        }
    }
    let config = ok(
        Kind::Vhost,
        "waf:\n  ip-reputation: block\n  core:\n    action: block\n    rules:\n      \
         SizeRestrictions_BODY: count\n      nouseragent_header: disabled\n",
    )
    .waf;
    assert_eq!(
        set(&config, RuleSet::IpReputation),
        (Some(Action::Block), vec![])
    );
    assert_eq!(
        set(&config, RuleSet::Core),
        (
            Some(Action::Block),
            vec![
                ("SizeRestrictions_BODY", Action::Count),
                ("NoUserAgent_HEADER", Action::Disabled),
            ]
        )
    );
    assert!(!config.sets.contains_key(&RuleSet::KnownBadInputs));
}

#[test]
fn a_path_changes_only_what_it_names() {
    let yaml = "\
waf: block
paths:
  - path: /upload
    waf: {core: {rules: {SizeRestrictions_BODY: disabled}}}
  - path: /old
    waf: count
";
    let config = ok(Kind::Vhost, yaml);
    assert_eq!(
        set(&config.paths[0].waf, RuleSet::Core),
        (None, vec![("SizeRestrictions_BODY", Action::Disabled)])
    );
    assert_eq!(config.paths[0].waf.sets.len(), 1);
    assert_eq!(config.paths[1].waf.sets.len(), 3);
}

#[test]
fn waf_may_leave_someone_out() {
    let yaml = "\
waf: {core: block, except: [private, 1.2.3.4]}
paths:
  - path: /dav
    waf: {except: 5.6.7.8}
  - path: /old
    waf: count
";
    let config = ok(Kind::Vhost, yaml);
    let except = |waf: &WafConfig| {
        let entries = waf.except.as_ref()?.iter();
        Some(
            entries
                .map(|e| e.who.to_string())
                .collect::<Vec<_>>()
                .join(" "),
        )
    };
    assert_eq!(except(&config.waf).as_deref(), Some("private 1.2.3.4"));
    assert_eq!(except(&config.paths[0].waf).as_deref(), Some("5.6.7.8"));
    assert!(config.paths[0].waf.sets.is_empty());
    assert_eq!(except(&config.paths[1].waf), None);
}

#[test]
fn waf_slips_are_errors_with_their_line() {
    for (yaml, line, message) in [
        ("waf:\n", 1, "this key has no value"),
        ("waf: yes\n", 1, "block, count, disabled"),
        ("waf: si\n", 1, "'si' is not an action"),
        ("waf: true\n", 1, "block, count, disabled"),
        ("waf: [core]\n", 1, "block, count, disabled"),
        ("waf: {}\n", 1, "`waf` is empty"),
        ("waf: {except: [private]}\n", 1, "`waf` names no rule group"),
        ("waf: {core: block, except: []}\n", 1, "`except` is empty"),
        (
            "waf: {core: block, except: [x]}\n",
            1,
            "'x' is not an address",
        ),
        ("waf:\n  cor: block\n", 2, "'cor' is not a rule group"),
        ("waf:\n  Core: block\n", 2, "'Core' is not a rule group"),
        ("waf:\n  core: blok\n", 2, "'blok' is not an action"),
        ("waf:\n  core:\n", 2, ""),
        ("waf:\n  core: {}\n", 2, "`core` needs an `action`"),
        (
            "waf:\n  core:\n    rules: {NoUserAgent_HEADER: count}\n",
            3,
            "`core` needs an `action`",
        ),
        (
            "waf:\n  core:\n    action: block\n    rule: {}\n",
            4,
            "unknown field `rule`",
        ),
        (
            "waf:\n  core:\n    action: Block\n",
            3,
            "'Block' is not an action",
        ),
        (
            "waf:\n  core:\n    action: block\n    rules:\n      NoUserAgent_HEADR: count\n",
            5,
            "did you mean NoUserAgent_HEADER?",
        ),
        (
            "waf:\n  core:\n    action: block\n    rules:\n      Qualcosa: count\n",
            5,
            "there is no rule 'Qualcosa'",
        ),
        (
            "waf:\n  core:\n    action: block\n    rules:\n      Log4JRCE_BODY: count\n",
            5,
            "Log4JRCE_BODY belongs to `known-bad-inputs`, not to `core`",
        ),
        (
            "waf:\n  core:\n    action: block\n    rules:\n      NoUserAgent_HEADER: \
             count\n      nouseragent_header: block\n",
            6,
            "NoUserAgent_HEADER is named twice",
        ),
        (
            "waf:\n  core:\n    action: block\n    rules:\n      NoUserAgent_HEADER: no\n",
            5,
            "'no' is not an action",
        ),
        (
            "waf:\n  core:\n    action: block\n    rules: [NoUserAgent_HEADER]\n",
            4,
            "",
        ),
        (
            "waf: count\npaths:\n  - path: /a\n    waf: {core: {}}\n",
            4,
            "`core` changes nothing",
        ),
    ] {
        let (at, text) = refused(Kind::Vhost, yaml);
        assert!(text.contains(message), "{yaml}: {text}");
        assert_eq!(at, line, "{yaml}: {text}");
    }
}

/// Every rule can be named in the group it belongs to, and in no other.
#[test]
fn every_rule_has_one_group() {
    for rule in &RULES {
        for group in RuleSet::ALL {
            let yaml = format!(
                "waf:\n  {group}:\n    action: count\n    rules: {{{}: block}}\n",
                rule.name
            );
            let parsed = parse_file(Kind::Vhost, &yaml);
            assert_eq!(parsed.is_ok(), rule.set == group, "{yaml}");
        }
    }
}

// ─── Durations ───────────────────────────────────────────────────────────────

#[test]
fn durations_have_a_unit() {
    let of = |text: &str| {
        let yaml = format!("deny: [any]\nban: {{after: 1, within: 1s, for: {text}}}\n");
        parse_file(Kind::Control, &yaml).map(|config| config.ban.unwrap().lasts)
    };
    for (text, seconds) in [
        ("1s", 1),
        ("90s", 90),
        ("5m", 300),
        ("2h", 7200),
        ("30d", 2_592_000),
        ("720h", 2_592_000),
        ("007s", 7),
    ] {
        assert_eq!(of(text).unwrap(), Duration::from_secs(seconds), "{text}");
    }
    for bad in [
        "5", "''", "'5 m'", "5M", "5min", "-5m", "+5m", "5m30s", "721h",
    ] {
        assert!(of(bad).is_err(), "{bad}");
    }
    for (seconds, text) in [
        (1, "1s"),
        (90, "90s"),
        (60, "1m"),
        (3600, "1h"),
        (5400, "90m"),
        (86_400, "1d"),
        (0, "0s"),
    ] {
        assert_eq!(human(Duration::from_secs(seconds)), text);
    }
}

// ─── lists.yml ───────────────────────────────────────────────────────────────

#[test]
fn lists_are_named_groups_that_may_hold_others() {
    let lists = parse_lists(
        "Miei: [203.0.113.173, 198.51.100.9]\nufficio-1: 10.0.0.0/8\ntutti:\n  - list:miei\n  \
         - list:UFFICIO-1\n  - country:IT\n",
    )
    .unwrap();
    let names: Vec<_> = lists.keys().map(String::as_str).collect();
    assert_eq!(names, ["miei", "tutti", "ufficio-1"]);
    assert_eq!(
        entries_of(&lists["tutti"]),
        ["list:miei", "list:ufficio-1", "country:IT"]
    );
    assert_eq!(lists["tutti"][1].line, Some(5));
    for empty in ["", "# vuoto\n", "---\n"] {
        assert!(parse_lists(empty).unwrap().is_empty());
    }
}

#[test]
fn list_slips_are_errors_with_their_line() {
    for (yaml, line, message) in [
        ("miei:\n", 1, "list 'miei' is empty"),
        ("miei: []\n", 1, "`miei` is empty"),
        ("a: [1.1.1.1]\nmie i: [1.1.1.1]\n", 2, "is not a list name"),
        ("a: [1.1.1.1]\nA: [1.1.1.2]\n", 2, "list 'a' is there twice"),
        ("a: [1.1.1.1]\na: [1.1.1.2]\n", 2, "duplicate mapping key"),
        ("a: [1.1.1]\n", 1, "'1.1.1'"),
        (
            "a:\n  - list:b\n",
            2,
            "there is no list 'b': lists.yml has a",
        ),
        ("a: [list:a]\n", 1, "list 'a' contains itself"),
        (
            "a: [list:b]\nb: [list:c]\nc: [list:a]\n",
            3,
            "list 'a' contains itself",
        ),
        ("- a\n", 1, ""),
        ("a: {b: c}\n", 1, "a list such as"),
    ] {
        let err = parse_lists(yaml).expect_err(yaml);
        assert!(err.message.contains(message), "{yaml}: {err}");
        assert_eq!(err.line, Some(line), "{yaml}: {err}");
    }
    // The same list twice in one tree is not a cycle.
    parse_lists("a: [1.1.1.1]\nb: [list:a]\nc: [list:a, list:b]\n").unwrap();
}

// ─── A file that cannot be read ──────────────────────────────────────────────

#[test]
fn a_broken_file_can_still_ask_to_only_watch() {
    for yes in [
        "mode: monitor\nalow: [any]\n",
        "alow: [\nmode: monitor   # per ora\n",
        "mode: 'monitor'\n",
        "mode:   \"monitor\"\r\nallow: [\n",
    ] {
        assert!(asks_to_monitor(yes), "{yes:?}");
    }
    for no in [
        "",
        "mode: enforce\n",
        "# mode: monitor\n",
        "mode: monitored\n",
        "  mode: monitor\n",
        "paths:\n  - mode: monitor\n",
        "modes: monitor\n",
        "mode monitor\n",
        "mode: # monitor\n",
    ] {
        assert!(!asks_to_monitor(no), "{no:?}");
    }
}

/// Anything may be in a file: it is read or refused, never a panic, and what is
/// refused says something.
#[test]
fn no_input_brings_the_parser_down() {
    const PIECES: &[&str] = &[
        "allow",
        "deny",
        "mode",
        "paths",
        "path",
        "status",
        "waf",
        "core",
        "rules",
        "action",
        "rate-limit",
        "requests",
        "per",
        "ban",
        "after",
        "within",
        "for",
        "except",
        "monitor",
        "block",
        "count",
        "any",
        "private",
        "country:IT",
        "list:x",
        "1.2.3.4",
        "10.0.0.0/8",
        "::1",
        "/admin",
        "403",
        "404",
        "1m",
        "NoUserAgent_HEADER",
        ":",
        ": ",
        "- ",
        "[",
        "]",
        "{",
        "}",
        ", ",
        "\n",
        "\n  ",
        "\n    ",
        "#",
        "\"",
        "'",
        "\\",
        "&a ",
        "*a",
        "!!str ",
        "|",
        ">",
        "~",
        "%",
        "\t",
        "\u{0}",
        "\u{feff}",
        "è",
        "---\n",
        "<<: ",
        "?",
        "@",
        "`",
    ];
    let mut random = fastrand::Rng::with_seed(0xf11e);
    for _ in 0..30_000 {
        let yaml: String = (0..random.usize(0..24))
            .map(|_| PIECES[random.usize(..PIECES.len())])
            .collect();
        let kind = KINDS[random.usize(..KINDS.len())];
        if let Err(err) = parse_file(kind, &yaml) {
            assert!(!err.message.is_empty(), "{yaml:?}");
        }
        let _ = parse_lists(&yaml);
        let _ = asks_to_monitor(&yaml);
    }
}

/// Losing or changing one character of a good file never turns it into one that
/// lets more people in without a word: what is left either says the same, or
/// says something else, or is refused, but its `allow` does not vanish.
#[test]
fn a_damaged_allow_never_disappears() {
    let good = "allow: [country:IT, 1.2.3.4]\ndeny: [5.6.7.8]\n";
    for at in 0..good.len() {
        let mut shorter = good.to_string();
        shorter.remove(at);
        if let Ok(config) = parse_file(Kind::Vhost, &shorter) {
            let there = config.allow.is_some() && !config.deny.is_empty();
            assert!(there, "{shorter:?}: {config:?}");
        }
        let cut = &good[..at];
        if let Ok(config) = parse_file(Kind::Vhost, cut) {
            assert!(config.allow.is_some(), "{cut:?}: {config:?}");
        }
    }
}
