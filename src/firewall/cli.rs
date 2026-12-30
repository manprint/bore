//! `bore firewall`: what can be done with the files without a server.

use std::fmt::Write as _;
use std::net::IpAddr;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use clap::{ArgGroup, Args, Subcommand};
use time::OffsetDateTime;

use super::config::{human, time_span, Kind};
use super::store::{Change, DataReport, Ruleset, State, Store};
use super::update::{update, Sources, REST};
use super::view::{Answer, Question, Verdict};
use super::waf::catalog::{RuleSet, RULES};

/// The commands under `bore firewall`.
#[derive(Subcommand, Debug)]
pub enum FirewallCommand {
    /// Check the files or, for one visitor, tell what they decide.
    ///
    /// The exit status is 1 when a file is not right, or the visitor is refused.
    Check(Box<CheckArgs>),

    /// Download the countries, and the addresses of attackers and scanners.
    ///
    /// Only good files are replaced, and only by good ones; a server that uses
    /// the directory takes them at once.
    Update(UpdateArgs),

    /// List the rules of the WAF, and what each one looks for.
    Rules,
}

/// Which files, and which visitor.
#[derive(Args, Debug)]
#[clap(group(ArgGroup::new("target").requires("ip")))]
pub struct CheckArgs {
    /// Directory with the rules (--firewall-dir of the server).
    #[clap(
        value_name = "DIR",
        env = "BORE_FIREWALL_DIR",
        default_value = "firewall"
    )]
    dir: PathBuf,

    /// Directory with the data that DIR does not have.
    #[clap(long, value_name = "DIR", env = "BORE_FIREWALL_DATA")]
    firewall_data: Option<PathBuf>,

    /// Address of the visitor.
    #[clap(long, value_name = "ADDR", requires = "target")]
    ip: Option<IpAddr>,

    /// It visits this vhost, by its subdomain.
    #[clap(long, value_name = "NAME", group = "target")]
    vhost: Option<String>,

    /// It connects to this public port.
    #[clap(long, value_name = "PORT", group = "target")]
    port: Option<u16>,

    /// It uses this secret tunnel.
    #[clap(long, value_name = "ID", group = "target")]
    secret: Option<String>,

    /// It joins this VPN.
    #[clap(long, value_name = "ID", group = "target")]
    vpn: Option<String>,

    /// It reaches this SSH jump host.
    #[clap(long, value_name = "ALIAS", group = "target")]
    jump: Option<String>,

    /// It is a client: bore or ssh.
    #[clap(long, group = "target")]
    control: bool,

    /// It opens the dashboard.
    #[clap(long, group = "target")]
    admin: bool,

    /// It downloads from a fast link.
    #[clap(long, group = "target")]
    fastlink: bool,

    /// It opens a room of the web transfer.
    #[clap(long, group = "target")]
    webtransfer: bool,

    /// What it asks for, as in '/login?user=1'.
    #[clap(long, value_name = "PATH", requires = "target")]
    path: Option<String>,

    /// Method of the request.
    #[clap(short = 'X', long, value_name = "NAME", requires = "target")]
    method: Option<String>,

    /// Header of the request, as in 'User-Agent: curl'; repeatable.
    #[clap(
        short = 'H',
        long = "header",
        value_name = "HEADER",
        requires = "target"
    )]
    headers: Vec<String>,

    /// Body of the request; @FILE takes it from a file.
    #[clap(long, value_name = "TEXT", requires = "target")]
    body: Option<String>,
}

/// Where to download, and how often.
#[derive(Args, Debug)]
pub struct UpdateArgs {
    /// Directory to write in (--firewall-dir of the server).
    #[clap(
        value_name = "DIR",
        env = "BORE_FIREWALL_DIR",
        default_value = "firewall"
    )]
    dir: PathBuf,

    /// Go on forever, once every TIME: 1d, 12h, ... At least 1h.
    #[clap(long, value_name = "TIME", value_parser = interval)]
    every: Option<Duration>,

    /// Leave out what may not be given to others (Spamhaus DROP).
    #[clap(long)]
    to_share: bool,
}

fn interval(text: &str) -> Result<Duration, String> {
    let interval = time_span(text, 31 * 24 * REST)?;
    if interval < REST {
        return Err(format!("at least {}", human(REST)));
    }
    Ok(interval)
}

/// Run a command; `false`: what it found is not well.
pub async fn run(command: FirewallCommand) -> Result<bool> {
    match command {
        FirewallCommand::Check(args) => {
            let (text, is_well) = args.check()?;
            print!("{text}");
            Ok(is_well)
        }
        FirewallCommand::Update(args) => args.update().await,
        FirewallCommand::Rules => {
            print!("{}", rules());
            Ok(true)
        }
    }
}

impl UpdateArgs {
    async fn update(self) -> Result<bool> {
        let sources = Sources::new(self.to_share);
        loop {
            let mut is_well = true;
            for (file, updated) in update(&self.dir, &sources).await? {
                match updated {
                    Ok(what) => println!("{file}: {what}"),
                    Err(err) => {
                        is_well = false;
                        eprintln!("{file}: NOT UPDATED: {err:#}");
                    }
                }
            }
            let Some(every) = self.every else {
                return Ok(is_well);
            };
            tokio::time::sleep(if is_well { every } else { every.min(REST) }).await;
        }
    }
}

impl CheckArgs {
    fn check(&self) -> Result<(String, bool)> {
        let data = self.firewall_data.as_deref();
        let (_, rules, changes) = Store::open(&self.dir, data)
            .with_context(|| format!("cannot read {}", self.dir.display()))?;
        Ok(match self.question()? {
            Some(question) => told(&question, &rules.answer(&question), &rules),
            None => files(&rules, &changes),
        })
    }

    fn question(&self) -> Result<Option<Question>> {
        let Some(ip) = self.ip else {
            return Ok(None);
        };
        let port = self.port.map(|port| port.to_string());
        let named = [
            (Kind::Vhost, &self.vhost),
            (Kind::Port, &port),
            (Kind::Secret, &self.secret),
            (Kind::Vpn, &self.vpn),
            (Kind::Jump, &self.jump),
        ];
        let named = named
            .into_iter()
            .find_map(|(kind, name)| Some((kind, name.as_deref()?)));
        let (kind, name) = named.unwrap_or(match self {
            CheckArgs { admin: true, .. } => (Kind::Admin, ""),
            CheckArgs { fastlink: true, .. } => (Kind::FastLink, ""),
            CheckArgs {
                webtransfer: true, ..
            } => (Kind::WebTransfer, ""),
            _ => (Kind::Control, ""),
        });
        let question = Question::new(kind, name, ip, self.path.clone());
        let mut question = question.map_err(|why| anyhow!(why))?;
        if let Some(method) = &self.method {
            question.method.clone_from(method);
        }
        question.headers.clone_from(&self.headers);
        question.body = match self.body.as_deref() {
            None => Vec::new(),
            Some(text) => match text.strip_prefix('@') {
                Some(file) => std::fs::read(file).with_context(|| format!("cannot read {file}"))?,
                None => text.as_bytes().to_vec(),
            },
        };
        Ok(Some(question))
    }
}

/// One line for each file.
fn files(rules: &Ruleset, changes: &[Change]) -> (String, bool) {
    let mut text = String::new();
    let report = &rules.report;
    for file in &report.files {
        let _ = match (&file.error, file.state) {
            (Some(err), _) => writeln!(text, "{}: NOT VALID: {err}", file.name),
            (None, State::Monitoring) => {
                writeln!(text, "{}: valid, only watches (mode: monitor)", file.name)
            }
            (None, _) => writeln!(text, "{}: valid", file.name),
        };
    }
    for (file, why) in &report.unused {
        let _ = writeln!(text, "{file}: NOT USED: {why}");
    }
    if report.files.is_empty() {
        text.push_str("There are no rules: nothing is restricted.\n");
    }
    let [attackers, scanners, ddos] = &report.reputation;
    for (what, data) in [
        ("countries", &report.countries),
        ("attackers", attackers),
        ("scanners", scanners),
        ("ddos", ddos),
    ] {
        text.push_str(&data_line(what, data));
    }
    (text, !changes.iter().any(Change::is_problem))
}

fn data_line(what: &str, data: &DataReport) -> String {
    let mut line = match (&data.file, data.made) {
        (Some(file), Some(made)) => {
            let made = OffsetDateTime::from(made).date();
            format!("{what}: {} of {made}, {}\n", data.kind, file.display())
        }
        (Some(file), None) => format!("{what}: {}, {}\n", data.kind, file.display()),
        (None, _) => format!("{what}: none\n"),
    };
    if let Some(error) = &data.error {
        let _ = writeln!(line, "{what}: NOT VALID: {error}");
    }
    line
}

/// What the rules decide about one visitor.
fn told(question: &Question, answer: &Answer, rules: &Ruleset) -> (String, bool) {
    let mut text = question.ip.to_string();
    if let Some(country) = answer.country {
        let _ = write!(text, " ({country})");
    }
    let kind = format!("{:?}", question.target.kind).to_lowercase();
    let _ = write!(text, " to {kind} {}", question.target.name);
    if let Some(path) = &question.path {
        let _ = write!(text, " for {} {path}", question.method);
    }
    let decision = match (answer.verdict, answer.status) {
        (Verdict::Allowed, _) => "allowed".to_string(),
        (Verdict::WouldBeRefused, _) => "allowed, but only because of `mode: monitor`".to_string(),
        (Verdict::Refused, Some(status)) => format!("REFUSED with {status}"),
        (Verdict::Refused, None) => "REFUSED".to_string(),
    };
    let mut text = format!("{}: {decision}\n", text.trim_end());
    if let Some(rule) = &answer.rule {
        let _ = writeln!(text, "  rule: {rule}");
    }
    match &answer.file {
        Some(name) => {
            let _ = writeln!(text, "  file: {name}");
            let file = rules.report.files.iter().find(|file| file.name == *name);
            if let Some(error) = file.and_then(|file| file.error.as_ref()) {
                let _ = writeln!(text, "  NOT VALID: {error}");
            }
        }
        None => text.push_str("  no file is about it\n"),
    }
    for met in &answer.waf {
        let crs = met.crs.map_or(String::new(), |id| format!(", CRS {id}"));
        let _ = writeln!(
            text,
            "  waf: {} ({}{crs}): {}",
            met.rule, met.action, met.found
        );
    }
    (text, answer.verdict != Verdict::Refused)
}

/// The rules of the WAF, group by group.
fn rules() -> String {
    let mut text = String::new();
    for set in RuleSet::ALL {
        let _ = writeln!(text, "{set} ({})", set.aws_name());
        for rule in RULES.iter().filter(|rule| rule.set == set) {
            let action = if rule.count_by_default {
                "count"
            } else {
                "block"
            };
            let (name, place, about) = (rule.name, rule.place(), rule.about());
            let _ = writeln!(text, "  {name:<36} {action}  {place:<8} {about}");
        }
    }
    text.push_str(
        "\nThe action is the one that `block` on the whole group gives: a rule in\n\
         `count` refuses only when it is named.\n",
    );
    text
}

#[cfg(test)]
mod manual;

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Parser)]
    struct Cli {
        #[clap(subcommand)]
        command: FirewallCommand,
    }

    fn parsed(args: &[&str]) -> Result<FirewallCommand, String> {
        let args = std::iter::once("firewall").chain(args.iter().copied());
        let cli = Cli::try_parse_from(args).map_err(|err| err.to_string())?;
        Ok(cli.command)
    }

    /// What `bore firewall check` says about `files`.
    fn check(files: &[(&str, &str)], args: &[&str]) -> (String, bool) {
        let dir = tempfile::tempdir().unwrap();
        for (name, content) in files {
            let file = dir.path().join(name);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, content).unwrap();
        }
        let path = dir.path().display().to_string();
        let args: Vec<&str> = ["check", &path]
            .into_iter()
            .chain(args.iter().copied())
            .collect();
        let FirewallCommand::Check(args) = parsed(&args).unwrap() else {
            panic!("another command");
        };
        let (text, is_well) = args.check().unwrap();
        (text.replace(&path, "DIR"), is_well)
    }

    #[test]
    fn a_visitor_goes_to_one_place() {
        for args in [
            &["check", "--ip", "1.2.3.4"][..],
            &["check", "--vhost", "avic"],
            &["check", "--path", "/"],
            &["check", "--ip", "1.2.3.4", "--vhost", "a", "--port", "3500"],
            &["check", "--ip", "1.2.3.4", "--control", "--admin"],
            &["check", "--ip", "here", "--control"],
            &["update", "--every", "10m"],
            &["update", "--every", "1y"],
            &["update", "--every", "40d"],
        ] {
            assert!(parsed(args).is_err(), "{args:?}");
        }
        let every = |text| match parsed(&["update", "--every", text]) {
            Ok(FirewallCommand::Update(args)) => args.every,
            other => panic!("{other:?}"),
        };
        assert_eq!(every("1h"), Some(REST));
        assert_eq!(every("1d"), Some(24 * REST));
    }

    #[test]
    fn every_file_is_accounted_for() {
        let (text, is_well) = check(
            &[
                ("vhosts/avic.yml", "deny: [1.2.3.4]"),
                ("control.yml", "mode: monitor\nallow: [1.2.3.4]"),
                ("reputation/attackers.txt", "5.6.7.8\n"),
            ],
            &[],
        );
        assert!(is_well, "{text}");
        for line in [
            "vhosts/avic.yml: valid\n",
            "control.yml: valid, only watches (mode: monitor)\n",
            "countries: none\n",
            "attackers: 1 networks of 20",
            ", DIR/reputation/attackers.txt\n",
            "ddos: none\n",
        ] {
            let text = text.replace(std::path::MAIN_SEPARATOR, "/");
            assert!(text.contains(line), "{line}\n{text}");
        }
        for (files, line) in [
            (
                [("vhosts/avic.yml", "\ndenny: [1.2.3.4]")],
                "vhosts/avic.yml: NOT VALID: line 2: ",
            ),
            ([("vhost/avic.yml", "deny: [any]")], "vhost/: NOT USED: "),
            ([("country.mmdb", "<html>")], "countries: NOT VALID: "),
        ] {
            let (text, is_well) = check(&files, &[]);
            assert!(!is_well && text.contains(line), "{text}");
        }
        let (text, is_well) = check(&[("README.md", "")], &[]);
        assert!(is_well && text.starts_with("There are no rules"), "{text}");
    }

    #[test]
    fn a_visitor_is_told_what_would_happen() {
        let body = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(body.path(), "x=<script>alert(1)</script>").unwrap();
        let body = format!("@{}", body.path().display());
        let files = [
            (
                "vhosts/avic.yml",
                "deny: [1.2.3.4]\nwaf: {core: block, known-bad-inputs: count}\n\
                 paths: [{path: /admin, deny: [any], status: 404}]",
            ),
            ("ports/3500.yml", "paths: [{path: /, deny: [any]}]"),
            ("secret/db.yml", "deny: [any]"),
            ("control.yml", "mode: monitor\ndeny: [any]"),
            ("admin.yml", "alow: [any]"),
        ];
        let ask = |args: &str| {
            let mut args: Vec<&str> = args.split(' ').collect();
            if args.last() == Some(&"@") {
                args.pop();
                args.push(&body);
            }
            check(&files, &[&["--ip", "5.6.7.8"], &args[..]].concat())
        };
        for (args, is_in, expected) in [
            (
                "--vhost avic",
                true,
                "5.6.7.8 to vhost avic for GET /: allowed\n  file: vhosts/avic.yml\n",
            ),
            (
                "--vhost avic --path /admin/x",
                false,
                "5.6.7.8 to vhost avic for GET /admin/x: REFUSED with 404\n  \
                 rule: /admin deny any\n  file: vhosts/avic.yml\n",
            ),
            (
                "--vhost avic -X POST -H content-type:application/x-www-form-urlencoded --body @",
                false,
                "5.6.7.8 to vhost avic for POST /: REFUSED with 403\n  \
                 rule: CrossSiteScripting_BODY\n  file: vhosts/avic.yml\n  \
                 waf: CrossSiteScripting_BODY (block, CRS 94",
            ),
            (
                "--vhost avic -X PROPFIND",
                true,
                "5.6.7.8 to vhost avic for PROPFIND /: allowed\n  file: vhosts/avic.yml\n  \
                 waf: PROPFIND_METHOD (count): PROPFIND\n",
            ),
            (
                "--port 3500",
                false,
                "5.6.7.8 to port 3500: REFUSED with 403\n  rule: / deny any\n",
            ),
            (
                "--port 80",
                true,
                "5.6.7.8 to port 80: allowed\n  no file is about it\n",
            ),
            (
                "--secret db",
                false,
                "5.6.7.8 to secret db: REFUSED\n  rule: deny any\n",
            ),
            (
                "--control",
                true,
                "5.6.7.8 to control: allowed, but only because of `mode: monitor`\n  \
                 rule: deny any\n",
            ),
            (
                "--admin",
                false,
                "5.6.7.8 to admin: REFUSED with 403\n  \
                 rule: the file of its rules is not valid\n  file: admin.yml\n  \
                 NOT VALID: line 1: ",
            ),
            ("--fastlink", true, "5.6.7.8 to fastlink: allowed\n"),
            ("--webtransfer", true, "5.6.7.8 to webtransfer: allowed\n"),
            ("--vpn office", true, "5.6.7.8 to vpn office: allowed\n"),
            ("--jump Lab", true, "5.6.7.8 to jump lab: allowed\n"),
        ] {
            let (text, allowed) = ask(args);
            assert!(text.starts_with(expected), "{args}\n{text}");
            assert_eq!(allowed, is_in, "{args}");
        }
    }

    #[test]
    fn the_list_has_every_rule_once() {
        let text = rules();
        for rule in &RULES {
            let lines = text
                .lines()
                .filter(|line| line.trim_start().starts_with(rule.name));
            let line = lines.collect::<Vec<_>>();
            assert_eq!(line.len(), 1, "{}", rule.name);
            assert!(!rule.about().is_empty());
        }
    }
}
