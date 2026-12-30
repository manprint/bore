//! The manual (`docs/firewall/MANUALE.md`) says what bore does: its files are
//! valid, its commands answer as it is written there, and its tables are right.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use clap::Parser;

use super::super::test_db::country_db;
use super::super::waf::catalog::RULES;
use super::{rules, FirewallCommand};

const MANUAL: &str = include_str!("../../../docs/firewall/MANUALE.md");

/// Where the addresses of the examples are.
const PLACES: [(&str, u8, &str, &str); 3] = [
    ("203.0.113.0", 24, "IT", "EU"),
    ("198.51.100.0", 24, "US", "NA"),
    ("192.0.2.0", 24, "FR", "EU"),
];

/// What is under one heading.
#[derive(Default)]
struct Section {
    title: String,
    /// Language and content.
    blocks: Vec<(String, String)>,
    /// The cells of each row, headers included.
    tables: Vec<Vec<Vec<String>>>,
}

fn sections() -> Vec<Section> {
    let mut all = vec![Section::default()];
    let mut block: Option<(String, String)> = None;
    let mut in_table = false;
    for line in MANUAL.lines() {
        let section = all.last_mut().unwrap();
        if let Some(language) = line.strip_prefix("```") {
            match block.take() {
                Some(done) => section.blocks.push(done),
                None => block = Some((language.to_string(), String::new())),
            }
        } else if let Some((_, content)) = &mut block {
            content.push_str(line);
            content.push('\n');
        } else if let Some(row) = line.strip_prefix("| ") {
            if !in_table {
                section.tables.push(Vec::new());
            }
            let row = row.trim_end().trim_end_matches('|');
            let cells = row.split(" | ").map(|cell| cell.trim().to_string());
            section.tables.last_mut().unwrap().push(cells.collect());
        } else if line.starts_with('#') {
            all.push(Section {
                title: line.trim_start_matches('#').trim().to_string(),
                ..Section::default()
            });
        }
        in_table = line.starts_with('|');
    }
    assert!(block.is_none(), "a block of code without an end");
    all
}

fn has_head(table: &[Vec<String>], head: &[&str]) -> bool {
    table[0].len() >= head.len() && head.iter().zip(&table[0]).all(|(a, b)| a == b)
}

/// The words of a command, as a shell would take them.
fn words(line: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word: Option<String> = None;
    let mut quote = None;
    for c in line.chars() {
        match (quote, c) {
            (Some(open), c) if c == open => quote = None,
            (None, '\'' | '"') => {
                quote = Some(c);
                word.get_or_insert_default();
            }
            (None, ' ') => words.extend(word.take()),
            (_, c) => word.get_or_insert_default().push(c),
        }
    }
    words.extend(word);
    words
}

#[derive(Parser)]
struct Cli {
    #[clap(subcommand)]
    command: FirewallCommand,
}

/// Run `bore firewall ...` on the files in `dir`.
fn run(dir: &Path, line: &str) -> (String, bool) {
    let words = words(line);
    assert_eq!(words[..2], ["bore", "firewall"], "{line}");
    let cli = Cli::try_parse_from(&words[1..]).unwrap_or_else(|err| panic!("{line}: {err}"));
    let FirewallCommand::Check(mut args) = cli.command else {
        panic!("{line}: nothing can be said of it here");
    };
    args.dir = dir.to_path_buf();
    args.check().unwrap_or_else(|err| panic!("{line}: {err}"))
}

/// `...` stands for what may be different.
fn is_like(text: &str, expected: &str) -> bool {
    let mut lines = text.lines();
    for expected in expected.lines() {
        if expected == "..." {
            return true;
        }
        let line = lines.next().unwrap_or("");
        let same = match expected.strip_suffix("...") {
            Some(start) => line.starts_with(start),
            None => line.trim_end() == expected,
        };
        if !same {
            return false;
        }
    }
    lines.next().is_none()
}

/// The files of a section, ready to be asked about.
fn folder(section: &Section) -> Option<tempfile::TempDir> {
    let dir = tempfile::tempdir().unwrap();
    let write = |name: &str, content: &[u8]| {
        let file = dir.path().join(name);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, content).unwrap();
    };
    write("country.mmdb", &country_db(&PLACES));
    write("reputation/attackers.txt", b"198.51.100.66\n");
    write("reputation/scanners.txt", b"198.51.100.77\n");
    let mut has_rules = false;
    for (language, content) in &section.blocks {
        if language != "yaml" {
            continue;
        }
        let name = content
            .lines()
            .next()
            .and_then(|line| line.strip_prefix("# "));
        let name =
            name.unwrap_or_else(|| panic!("{}: which file is this?\n{content}", section.title));
        // These are for others.
        if !["docker-compose.yml", "config.yml"].contains(&name) {
            assert!(name.ends_with(".yml"), "{name}");
            // The first line is there for who reads.
            write(name, content.split_once('\n').unwrap().1.as_bytes());
            has_rules = true;
        }
    }
    has_rules.then_some(dir)
}

#[test]
fn every_file_is_valid_and_every_command_answers_as_written() {
    let (mut files, mut commands) = (0, 0);
    for section in sections() {
        let Some(dir) = folder(&section) else {
            let is_run = |block: &(String, String)| block.0 == "console";
            assert!(!section.blocks.iter().any(is_run), "{}", section.title);
            continue;
        };
        files += 1;
        let mut has_mistakes = false;
        for (_, content) in section.blocks.iter().filter(|block| block.0 == "console") {
            for command in content.split("$ ").filter(|command| !command.is_empty()) {
                let (line, expected) = command.split_once('\n').unwrap();
                let (text, is_well) = run(dir.path(), line);
                assert!(
                    is_like(&text, expected),
                    "{}\n$ {line}\n{text}",
                    section.title
                );
                assert_eq!(
                    is_well,
                    !expected.contains("REFUSED") && !expected.contains("NOT ")
                );
                has_mistakes |= expected.contains("NOT VALID");
                commands += 1;
            }
        }
        let (text, is_well) = run(dir.path(), "bore firewall check");
        assert_eq!(is_well, !has_mistakes, "{}\n{text}", section.title);
    }
    assert!(files > 30 && commands >= 17, "{files} {commands}");
}

/// The tables that tell who gets in.
#[test]
fn the_tables_of_answers_are_right() {
    let mut rows = 0;
    for section in sections() {
        for table in &section.tables {
            if !has_head(table, &["Chi", "Chiede", "Risposta"]) {
                continue;
            }
            let dir = folder(&section).expect("the files that the table is about");
            for row in &table[1..] {
                let (who, path) = (row[0].trim_matches('`'), row[1].trim_matches('`'));
                let line = format!("bore firewall check --vhost shop --ip {who} --path '{path}'");
                let (text, _) = run(dir.path(), &line);
                let expected = match row[2].as_str() {
                    "passa" => "allowed".to_string(),
                    status => format!("REFUSED with {status}"),
                };
                let first = text.lines().next().unwrap();
                assert!(first.ends_with(&format!(": {expected}")), "{row:?}\n{text}");
                rows += 1;
            }
        }
    }
    assert!(rows >= 12, "{rows}");
}

#[test]
fn the_table_of_the_rules_has_them_all_with_true_examples() {
    let mut found: BTreeMap<String, (String, Option<String>)> = BTreeMap::new();
    for section in sections() {
        for table in &section.tables {
            if !has_head(table, &["Regola", "Azione"]) {
                continue;
            }
            for row in &table[1..] {
                let example = row.get(3).filter(|cell| !cell.is_empty());
                let example = example.map(|cell| cell.trim_matches('`').to_string());
                let name = row[0].trim_matches('`').to_string();
                assert!(
                    found.insert(name, (row[1].clone(), example)).is_none(),
                    "{row:?}"
                );
            }
        }
    }
    assert_eq!(found.len(), RULES.len());

    let dir = tempfile::tempdir().unwrap();
    fs::create_dir(dir.path().join("vhosts")).unwrap();
    let all = "waf: {core: block, known-bad-inputs: block}";
    fs::write(dir.path().join("vhosts/shop.yml"), all).unwrap();
    let mut examples = 0;
    for rule in &RULES {
        let (action, example) = &found[rule.name];
        let expected = if rule.count_by_default {
            "count"
        } else {
            "block"
        };
        assert_eq!(action, expected, "{}", rule.name);
        let Some(example) = example else { continue };
        let request = if example.starts_with('/') {
            format!("--path '{example}'")
        } else if let Some(body) = example.strip_prefix("body: ") {
            let form = "content-type: application/x-www-form-urlencoded";
            format!("-X POST -H '{form}' --body '{body}'")
        } else if let Some(method) = example.strip_suffix(" /") {
            format!("-X {method}")
        } else {
            format!("-H '{example}'")
        };
        let line = format!("bore firewall check --vhost shop --ip 203.0.113.9 {request}");
        let (text, _) = run(dir.path(), &line);
        let met = format!("  waf: {} ({expected}", rule.name);
        assert!(text.contains(&met), "{line}\n{text}");
        examples += 1;
    }
    assert!(examples > 25, "{examples}");
    // The command has the same list.
    assert!(rules().contains("SizeRestrictions_BODY                block  body"));
}

/// The words of the dashboard are the ones it uses.
#[test]
fn the_dashboard_is_described_with_its_own_words() {
    let words = include_str!("../../admin_ui/firewall/pieces.js");
    let pages = include_str!("../../admin_ui/firewall/vhosts.js");
    let mut found = [0; 2];
    for section in sections() {
        for table in &section.tables {
            let of_vhosts = table[0][0] == "Pagina";
            if !of_vhosts
                && !table[0][0].starts_with("Stato di")
                && !table[0][0].starts_with("Esito di")
            {
                continue;
            }
            for row in &table[1..] {
                let word = row[0].trim_matches('*');
                let (label, page) = if of_vhosts {
                    (format!("', '{word}']"), pages)
                } else {
                    (format!("label: '{word}'"), words)
                };
                assert!(page.contains(&label), "{label}");
                found[usize::from(of_vhosts)] += 1;
            }
        }
    }
    assert_eq!(found, [9, 8]);
}

/// Every link inside the page leads somewhere.
#[test]
fn links_lead_to_a_heading() {
    // As GitHub names them.
    let anchor = |title: &str| -> String {
        let title = title.to_lowercase();
        let kept = title
            .chars()
            .filter(|c| c.is_alphanumeric() || " -_".contains(*c));
        kept.map(|c| if c == ' ' { '-' } else { c }).collect()
    };
    let anchors: Vec<String> = sections().iter().map(|s| anchor(&s.title)).collect();
    let mut links = 0;
    for link in MANUAL.split("](#").skip(1) {
        let link = link.split(')').next().unwrap();
        assert!(
            anchors.iter().any(|anchor| anchor == link),
            "{link}\n{anchors:?}"
        );
        links += 1;
    }
    assert!(links > 17);
}
