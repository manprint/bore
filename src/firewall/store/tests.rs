use std::net::IpAddr;

use super::super::policy::Source as Visitor;
use super::super::test_db;
use super::*;

/// A directory with its store, looked at by hand.
struct Bench {
    dir: tempfile::TempDir,
    store: Store,
    rules: Ruleset,
}

fn write(dir: &Path, name: &str, content: &str) {
    let path = dir.join(name);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
}

/// The directory with these files, and the changes of its first look.
fn open(files: &[(&str, &str)]) -> (Bench, Vec<String>) {
    let dir = tempfile::tempdir().unwrap();
    for (name, content) in files {
        write(dir.path(), name, content);
    }
    let (store, rules, changes) = Store::open(dir.path(), None).unwrap();
    let changes = changes.iter().map(Change::to_string).collect();
    (Bench { dir, store, rules }, changes)
}

impl Bench {
    fn write(&self, name: &str, content: &str) {
        write(self.dir.path(), name, content);
    }

    fn remove(&self, name: &str) {
        fs::remove_file(self.dir.path().join(name)).unwrap();
    }

    /// One look, and what it changed.
    fn look(&mut self) -> Vec<String> {
        let Some((rules, changes)) = self.store.look() else {
            return Vec::new();
        };
        self.rules = rules;
        changes.iter().map(Change::to_string).collect()
    }

    /// The change that a first look only notices.
    fn settle(&mut self) -> Vec<String> {
        assert_eq!(self.look(), [""; 0], "taken at the first look");
        let changes = self.look();
        assert_eq!(self.look(), [""; 0], "taken twice");
        changes
    }

    /// The rule that keeps `ip` out, or "" when it gets in, or "-" when there
    /// are no rules.
    fn asks(&self, kind: Kind, name: &str, ip: &str) -> String {
        let ip: IpAddr = ip.parse().unwrap();
        let Some(policy) = self.rules.of(kind, name) else {
            return "-".into();
        };
        let source = Visitor {
            ip,
            place: self.rules.locate(ip),
        };
        let refusal = policy.general().refuses(&source);
        refusal.map_or(String::new(), |refusal| refusal.rule.to_string())
    }

    fn state(&self, file: &str) -> State {
        self.report(file).state
    }

    fn report(&self, file: &str) -> &FileReport {
        let files = &self.rules.report.files;
        files.iter().find(|f| f.name == file).unwrap()
    }
}

const ONE: &str = "allow: [1.1.1.1]\n";
const TWO: &str = "allow: [2.2.2.2]\n";
const WRONG: &str = "alow: [1.1.1.1]\n";

#[test]
fn each_file_is_about_one_thing() {
    let (bench, changes) = open(&[
        ("control.yml", "deny: [0.0.0.1]"),
        ("admin.yml", "deny: [0.0.0.2]"),
        ("fastlink.yml", "deny: [0.0.0.3]"),
        ("webtransfer.yaml", "deny: [0.0.0.4]"),
        ("vhosts/avic.yml", "deny: [0.0.0.5]"),
        ("vhosts/3500.yml", "deny: [0.0.0.6]"),
        ("vhosts/_default.yml", "deny: [0.0.0.7]"),
        ("ports/3500.yml", "deny: [0.0.0.8]"),
        ("ports/_default.yml", "deny: [0.0.0.9]"),
        ("secret/Mio NAS.yml", "deny: [0.0.0.10]"),
        ("secret/a%2Fb.yml", "deny: [0.0.0.11]"),
        ("secret/%5Fdefault.yml", "deny: [0.0.0.12]"),
        ("vpn/casa.yml", "deny: [0.0.0.13]"),
        ("jump/BASTION.yml", "deny: [0.0.0.14]"),
    ]);
    assert_eq!(changes.len(), 14, "{changes:?}");
    assert!(changes.contains(&"vhosts/avic.yml is in force".to_string()));
    use Kind::*;
    for (kind, name, rule) in [
        (Control, "", "0.0.0.1"),
        (Admin, "", "0.0.0.2"),
        (FastLink, "", "0.0.0.3"),
        (WebTransfer, "", "0.0.0.4"),
        (Vhost, "avic", "0.0.0.5"),
        (Vhost, "3500", "0.0.0.6"),
        (Vhost, "altro", "0.0.0.7"),
        (Port, "3500", "0.0.0.8"),
        (Port, "3501", "0.0.0.9"),
        (Secret, "Mio NAS", "0.0.0.10"),
        (Secret, "a/b", "0.0.0.11"),
        (Secret, "_default", "0.0.0.12"),
        (Vpn, "casa", "0.0.0.13"),
        (Jump, "bastion", "0.0.0.14"),
    ] {
        assert_eq!(bench.asks(kind, name, rule), format!("deny {rule}"));
    }
    // Without a file and without a default there are no rules at all.
    for (kind, name) in [(Secret, "mio nas"), (Vpn, "Casa"), (Jump, "x")] {
        assert_eq!(bench.asks(kind, name, "0.0.0.1"), "-", "{name}");
    }
    assert!(bench.rules.has_own(Port, "3500"));
    assert!(!bench.rules.has_own(Port, "3501"));
    assert!(bench.rules.report.unused.is_empty());
}

/// A file takes the place of the default, it does not add to it.
#[test]
fn a_file_of_its_own_replaces_the_default() {
    let (bench, _) = open(&[
        ("vhosts/_default.yml", "deny: [9.9.9.9]\nallow: [1.1.1.1]\n"),
        ("vhosts/avic.yml", "allow: [any]\n"),
    ]);
    assert_eq!(bench.asks(Kind::Vhost, "avic", "9.9.9.9"), "");
    assert_eq!(bench.asks(Kind::Vhost, "altro", "9.9.9.9"), "deny 9.9.9.9");
    assert_eq!(bench.asks(Kind::Vhost, "altro", "5.5.5.5"), "not in allow");
}

#[test]
fn a_directory_that_is_not_there_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("firewall");
    let err = Store::open(&missing, None).err().unwrap();
    assert_eq!(err.kind(), io::ErrorKind::NotFound);
    assert!(err.to_string().contains("firewall"), "{err}");
    // An empty one is not: there are simply no rules yet.
    fs::create_dir(&missing).unwrap();
    let (mut store, rules, changes) = Store::open(&missing, None).unwrap();
    assert!(changes.is_empty() && rules.report.files.is_empty());
    assert!(rules.of(Kind::Vhost, "avic").is_none());
    assert!(store.look().is_none());
    // A file instead of a directory is.
    fs::write(dir.path().join("file"), "x").unwrap();
    assert!(Store::open(&dir.path().join("file"), None).is_err());
}

#[test]
fn what_no_rule_comes_from_is_pointed_out() {
    let (mut bench, changes) = open(&[
        ("vhost/avic.yml", ONE),
        ("firewall.yml", ONE),
        ("control.yml.bak", ONE),
        ("vhosts/avic", ONE),
        ("vhosts/avic.yml.txt", ONE),
        ("vhosts/avic.example.com.yml", ONE),
        ("vhosts/-a.yml", ONE),
        ("ports/0.yml", ONE),
        ("ports/03500.yml", ONE),
        ("ports/70000.yml", ONE),
        ("ports/ssh.yml", ONE),
        ("jump/a.b.yml", ONE),
        ("secret/%FF.yml", ONE),
        // What editors and systems leave behind is not worth a word.
        ("vhosts/.avic.yml.swp", ONE),
        ("vhosts/avic.yml~", ONE),
        (".gitignore", "x"),
        ("README.md", "x"),
    ]);
    let unused: Vec<_> = bench.rules.report.unused.iter().map(|u| &*u.0).collect();
    assert_eq!(
        unused,
        [
            "control.yml.bak",
            "firewall.yml",
            "jump/a.b.yml",
            "ports/0.yml",
            "ports/03500.yml",
            "ports/70000.yml",
            "ports/ssh.yml",
            "secret/%FF.yml",
            "vhost/",
            "vhosts/-a.yml",
            "vhosts/avic",
            "vhosts/avic.example.com.yml",
            "vhosts/avic.yml.txt",
        ]
    );
    assert_eq!(changes.len(), unused.len());
    assert!(bench.rules.report.files.is_empty());
    // Said once, also for one that comes later, and not when it goes.
    assert_eq!(bench.look(), [""; 0]);
    bench.write("ports/http.yml", ONE);
    assert_eq!(
        bench.settle(),
        ["ports/http.yml is not used: the name must be a port number, or _default"]
    );
    bench.remove("ports/http.yml");
    assert_eq!(bench.settle(), [""; 0]);
}

// ─── Changes ─────────────────────────────────────────────────────────────────

#[test]
fn a_change_is_taken_when_two_looks_agree() {
    let (mut bench, _) = open(&[("vhosts/avic.yml", ONE)]);
    let who = |bench: &Bench| bench.asks(Kind::Vhost, "avic", "2.2.2.2");
    assert_eq!(who(&bench), "not in allow");
    // Written in three goes: only the last one counts.
    bench.write("vhosts/avic.yml", "allow: [");
    assert_eq!(bench.look(), [""; 0]);
    bench.write("vhosts/avic.yml", "allow: [2.2");
    assert_eq!(bench.look(), [""; 0]);
    bench.write("vhosts/avic.yml", TWO);
    assert_eq!(bench.look(), [""; 0]);
    assert_eq!(who(&bench), "not in allow");
    assert_eq!(bench.look(), ["vhosts/avic.yml is in force"]);
    assert_eq!(who(&bench), "");
    // Changed and changed back between two looks: nothing happened.
    bench.write("vhosts/avic.yml", ONE);
    assert_eq!(bench.look(), [""; 0]);
    bench.write("vhosts/avic.yml", TWO);
    assert_eq!(bench.look(), [""; 0]);
    assert_eq!(bench.look(), [""; 0]);
}

/// Many editors delete the file and write another one with the same name.
#[test]
fn a_file_that_is_replaced_is_never_seen_as_deleted() {
    let (mut bench, _) = open(&[("vhosts/avic.yml", ONE)]);
    bench.remove("vhosts/avic.yml");
    assert_eq!(bench.look(), [""; 0]);
    assert_eq!(
        bench.asks(Kind::Vhost, "avic", "2.2.2.2"),
        "not in allow",
        "still protected"
    );
    bench.write("vhosts/avic.yml", ONE);
    assert_eq!(bench.look(), [""; 0]);
    assert_eq!(bench.look(), [""; 0]);
}

#[test]
fn files_come_and_go() {
    let (mut bench, _) = open(&[("vhosts/_default.yml", ONE)]);
    bench.write("vhosts/avic.yml", TWO);
    assert_eq!(bench.settle(), ["vhosts/avic.yml is in force"]);
    assert_eq!(bench.asks(Kind::Vhost, "avic", "2.2.2.2"), "");
    bench.remove("vhosts/avic.yml");
    assert_eq!(
        bench.settle(),
        ["vhosts/avic.yml was removed: what it said is no longer in force"]
    );
    // Back to the default, and without that one to no rules.
    assert_eq!(bench.asks(Kind::Vhost, "avic", "2.2.2.2"), "not in allow");
    bench.remove("vhosts/_default.yml");
    assert_eq!(bench.settle().len(), 1);
    assert_eq!(bench.asks(Kind::Vhost, "avic", "2.2.2.2"), "-");
    // The folder is still there, so this is no accident.
    assert_eq!(bench.rules.report.problem, None);
}

#[test]
fn a_wrong_edit_leaves_the_rules_as_they_were() {
    let (mut bench, _) = open(&[("vhosts/avic.yml", ONE)]);
    let loaded = bench.report("vhosts/avic.yml").loaded;
    bench.write("vhosts/avic.yml", &format!("\n{WRONG}"));
    let changes = bench.settle();
    assert_eq!(changes.len(), 1);
    assert!(
        changes[0].starts_with("vhosts/avic.yml is not valid: line 2: unknown field `alow`")
            && changes[0].ends_with("What it said before stays in force"),
        "{changes:?}"
    );
    assert_eq!(bench.state("vhosts/avic.yml"), State::Outdated);
    assert_eq!(bench.asks(Kind::Vhost, "avic", "1.1.1.1"), "");
    assert_eq!(bench.asks(Kind::Vhost, "avic", "2.2.2.2"), "not in allow");
    let report = bench.report("vhosts/avic.yml");
    assert_eq!(report.error.as_ref().unwrap().line, Some(2));
    assert_eq!(report.loaded, loaded, "the rules are still those");
    assert!(report.says.is_some());
    // Fixed.
    bench.write("vhosts/avic.yml", TWO);
    assert_eq!(bench.settle(), ["vhosts/avic.yml is in force"]);
    assert_eq!(bench.state("vhosts/avic.yml"), State::Active);
    assert!(bench.report("vhosts/avic.yml").error.is_none());
    assert_eq!(bench.asks(Kind::Vhost, "avic", "2.2.2.2"), "");
}

/// Emptied by an editor, or by a disk that is full.
#[test]
fn an_emptied_file_does_not_open_the_door() {
    let (mut bench, _) = open(&[("vhosts/avic.yml", ONE)]);
    for emptied in ["", "\n", "# allow: [1.1.1.1]\n", "{}\n"] {
        bench.write("vhosts/avic.yml", emptied);
        assert_eq!(bench.settle().len(), 1, "{emptied:?}");
        assert_eq!(bench.asks(Kind::Vhost, "avic", "2.2.2.2"), "not in allow");
        assert_eq!(bench.state("vhosts/avic.yml"), State::Outdated);
    }
}

#[test]
fn a_file_that_was_never_right_closes_its_service_only() {
    let (mut bench, changes) = open(&[
        ("vhosts/avic.yml", WRONG),
        ("vhosts/_default.yml", "allow: [any]\n"),
        ("vhosts/prova.yml", "mode: monitor\nalow: [1.1.1.1]\n"),
        ("ports/_default.yml", "waf: block\n"),
    ]);
    assert_eq!(changes.len(), 4, "{changes:?}");
    assert!(changes.iter().any(
        |c| c.starts_with("vhosts/avic.yml") && c.ends_with("Nobody gets in until it is fixed")
    ));
    assert_eq!(
        bench.asks(Kind::Vhost, "avic", "1.1.1.1"),
        "the file of its rules is not valid"
    );
    assert_eq!(bench.state("vhosts/avic.yml"), State::Closed);
    assert_eq!(bench.asks(Kind::Vhost, "altro", "1.1.1.1"), "");
    // `monitor` promises to refuse nothing.
    assert_eq!(bench.state("vhosts/prova.yml"), State::Ignored);
    assert_eq!(bench.asks(Kind::Vhost, "prova", "9.9.9.9"), "");
    // A broken default closes who has no file.
    assert_ne!(bench.asks(Kind::Port, "3500", "1.1.1.1"), "");
    // The same for one that appears later.
    bench.write("vhosts/nuovo.yml", WRONG);
    assert_eq!(bench.settle().len(), 1);
    assert_eq!(bench.state("vhosts/nuovo.yml"), State::Closed);
    assert_ne!(bench.asks(Kind::Vhost, "nuovo", "1.1.1.1"), "");
    // Removing it is a way out.
    bench.remove("vhosts/nuovo.yml");
    bench.settle();
    assert_eq!(bench.asks(Kind::Vhost, "nuovo", "1.1.1.1"), "");
}

#[test]
fn what_is_not_a_readable_text_is_wrong_and_not_absent() {
    let (mut bench, _) = open(&[("vhosts/avic.yml", ONE)]);
    let path = bench.dir.path().join("vhosts/avic.yml");
    for bytes in [
        b"allow: [1.1.1.1] # citt\xe0\n".to_vec(),
        b"\xff\xfea\0l\0l\0".to_vec(),
        vec![b'#'; MAX_FILE as usize + 1],
    ] {
        fs::write(&path, bytes).unwrap();
        assert_eq!(bench.settle().len(), 1);
        assert_eq!(bench.state("vhosts/avic.yml"), State::Outdated);
        assert_eq!(bench.asks(Kind::Vhost, "avic", "2.2.2.2"), "not in allow");
        fs::write(&path, ONE).unwrap();
        assert_eq!(bench.settle(), ["vhosts/avic.yml is in force"]);
    }
    // A folder with the name of a file.
    fs::remove_file(&path).unwrap();
    fs::create_dir(&path).unwrap();
    assert_eq!(bench.settle().len(), 1);
    assert_eq!(bench.state("vhosts/avic.yml"), State::Outdated);
}

#[cfg(unix)]
#[test]
fn a_link_is_followed_and_a_broken_one_is_no_file() {
    let (mut bench, _) = open(&[("elsewhere.md", ONE), ("vhosts/x.yml", ONE)]);
    let link = bench.dir.path().join("vhosts/avic.yml");
    std::os::unix::fs::symlink(bench.dir.path().join("elsewhere.md"), &link).unwrap();
    assert_eq!(bench.settle(), ["vhosts/avic.yml is in force"]);
    bench.remove("elsewhere.md");
    assert_eq!(
        bench.settle(),
        ["vhosts/avic.yml was removed: what it said is no longer in force"]
    );
}

#[test]
fn two_files_about_the_same_thing_are_an_error() {
    let mut names = vec!["vhosts/avic.yaml"];
    // Elsewhere it is the same file.
    if cfg!(target_os = "linux") {
        names.push("vhosts/Avic.yml");
    }
    for name in names {
        let (mut bench, _) = open(&[("vhosts/avic.yml", ONE)]);
        bench.write(name, TWO);
        let changes = bench.settle();
        let both = format!("{name} and vhosts/avic.yml are about the same thing");
        assert!(changes[0].contains(&both), "{changes:?}");
        // The rules of before stay.
        assert_eq!(bench.asks(Kind::Vhost, "avic", "1.1.1.1"), "");
        bench.remove(name);
        assert_eq!(bench.settle(), ["vhosts/avic.yml is in force"]);
    }
    // At startup nobody can tell which one is meant.
    let (bench, _) = open(&[("ports/80.yml", ONE), ("ports/80.yaml", ONE)]);
    assert_ne!(bench.asks(Kind::Port, "80", "1.1.1.1"), "");
}

// ─── Lists ───────────────────────────────────────────────────────────────────

#[test]
fn a_change_of_the_lists_reaches_who_uses_them() {
    let (mut bench, _) = open(&[
        ("lists.yml", "miei: [1.1.1.1]\n"),
        ("vhosts/avic.yml", "allow: [list:miei]\n"),
        ("vhosts/altro.yml", TWO),
    ]);
    assert_eq!(bench.asks(Kind::Vhost, "avic", "1.1.1.1"), "");
    bench.write("lists.yml", "miei: [3.3.3.3]\n");
    // Only the file that was edited is worth a word.
    assert_eq!(bench.settle(), ["lists.yml is in force"]);
    assert_eq!(bench.asks(Kind::Vhost, "avic", "3.3.3.3"), "");
    assert_eq!(bench.asks(Kind::Vhost, "avic", "1.1.1.1"), "not in allow");
    // Wrong lists: the ones of before stay.
    bench.write("lists.yml", "miei: [3.3.3]\n");
    assert_eq!(bench.settle().len(), 1);
    assert_eq!(bench.state("lists.yml"), State::Outdated);
    assert_eq!(bench.asks(Kind::Vhost, "avic", "3.3.3.3"), "");
    // A list that is gone: who used it keeps what it had.
    bench.write("lists.yml", "altri: [3.3.3.3]\n");
    let changes = bench.settle();
    assert_eq!(changes.len(), 2, "{changes:?}");
    assert!(
        changes[1].contains("there is no list 'miei'"),
        "{changes:?}"
    );
    assert_eq!(bench.state("vhosts/avic.yml"), State::Outdated);
    assert_eq!(bench.asks(Kind::Vhost, "avic", "3.3.3.3"), "");
    // And takes the new one as soon as it is back.
    bench.write("lists.yml", "miei: [4.4.4.4]\n");
    assert_eq!(
        bench.settle(),
        ["lists.yml is in force", "vhosts/avic.yml is in force"]
    );
    assert_eq!(bench.asks(Kind::Vhost, "avic", "4.4.4.4"), "");
    // The whole file gone is every list gone.
    bench.remove("lists.yml");
    assert_eq!(bench.settle().len(), 2);
    assert_eq!(bench.state("vhosts/avic.yml"), State::Outdated);
    assert_eq!(bench.asks(Kind::Vhost, "avic", "4.4.4.4"), "");
    assert_eq!(bench.state("vhosts/altro.yml"), State::Active);
}

#[test]
fn lists_that_were_never_right_close_who_needs_them() {
    let (bench, _) = open(&[
        ("lists.yml", "miei: [1.1.1]\n"),
        ("vhosts/avic.yml", "allow: [list:miei]\n"),
        ("vhosts/altro.yml", ONE),
    ]);
    assert_eq!(bench.state("vhosts/avic.yml"), State::Closed);
    assert_eq!(bench.asks(Kind::Vhost, "altro", "1.1.1.1"), "");
}

// ─── The directory ───────────────────────────────────────────────────────────

#[test]
fn a_directory_that_disappears_takes_no_rule_with_it() {
    let (mut bench, _) = open(&[("vhosts/avic.yml", ONE), ("lists.yml", "a: [1.1.1.1]")]);
    let dir = bench.dir.path().to_path_buf();
    let aside = dir.with_extension("aside");
    let protected = |bench: &Bench| bench.asks(Kind::Vhost, "avic", "2.2.2.2") == "not in allow";

    fs::rename(&dir, &aside).unwrap();
    let changes = bench.look();
    assert_eq!(changes.len(), 1);
    assert!(
        changes[0].ends_with("The rules read before stay in force"),
        "{changes:?}"
    );
    for _ in 0..3 {
        assert_eq!(bench.look(), [""; 0], "said once");
    }
    assert!(protected(&bench) && bench.rules.report.problem.is_some());

    // An empty one in its place is the same accident.
    fs::create_dir(&dir).unwrap();
    assert!(bench.look()[0].contains("is empty"));
    assert_eq!(bench.look(), [""; 0]);
    assert!(protected(&bench));

    fs::remove_dir(&dir).unwrap();
    fs::rename(&aside, &dir).unwrap();
    assert_eq!(bench.look(), ["the directory can be read again"]);
    assert!(protected(&bench) && bench.rules.report.problem.is_none());
    assert_eq!(bench.look(), [""; 0]);

    // Changes made meanwhile are taken.
    bench.write("vhosts/avic.yml", TWO);
    assert_eq!(bench.settle(), ["vhosts/avic.yml is in force"]);
}

#[cfg(unix)]
#[test]
fn a_folder_that_cannot_be_read_takes_no_rule_with_it() {
    use std::os::unix::fs::PermissionsExt;
    let (mut bench, _) = open(&[("vhosts/avic.yml", ONE), ("control.yml", TWO)]);
    let folder = bench.dir.path().join("vhosts");
    let set_mode = |mode| fs::set_permissions(&folder, fs::Permissions::from_mode(mode)).unwrap();
    set_mode(0o000);
    if fs::read_dir(&folder).is_ok() {
        set_mode(0o755);
        return; // Root reads everything.
    }
    let changes = bench.look();
    assert!(changes[0].contains("vhosts"), "{changes:?}");
    assert_eq!(bench.asks(Kind::Vhost, "avic", "2.2.2.2"), "not in allow");
    set_mode(0o755);
    assert_eq!(bench.look().len(), 1);
}

// ─── The country database ────────────────────────────────────────────────────

/// A database that knows one network, and that it is in Italy.
fn italy(network: &str) -> Vec<u8> {
    test_db::country_db(&[(network, 8, "IT", "EU")])
}

#[test]
fn countries_need_a_database_and_take_the_first_good_one() {
    let bundled = tempfile::tempdir().unwrap();
    let rules = [("vhosts/avic.yml", "allow: [country:IT]\n")];
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), rules[0].0, rules[0].1);
    // None at all: the rule cannot be kept, so nobody gets in.
    let (_, ruleset, changes) = Store::open(dir.path(), Some(bundled.path())).unwrap();
    assert_eq!(ruleset.report.files[0].state, State::Closed);
    assert!(changes[0].to_string().contains("country database"));
    assert!(ruleset.report.countries.file.is_none());

    // The one that came with bore.
    let ours = bundled.path().join(COUNTRY_DB);
    fs::write(&ours, italy("1.0.0.0")).unwrap();
    let (store, rules, _) = Store::open(dir.path(), Some(bundled.path())).unwrap();
    let mut bench = Bench { dir, store, rules };
    assert_eq!(bench.asks(Kind::Vhost, "avic", "1.2.3.4"), "");
    assert_eq!(bench.asks(Kind::Vhost, "avic", "2.2.3.4"), "not in allow");
    assert_eq!(bench.rules.report.countries.file.as_ref(), Some(&ours));

    // The one of the operator takes its place, without a restart.
    let theirs = bench.dir.path().join(COUNTRY_DB);
    fs::write(&theirs, italy("2.0.0.0")).unwrap();
    assert!(bench.store.look().is_none());
    bench.rules = bench.store.look().unwrap().0;
    assert_eq!(bench.asks(Kind::Vhost, "avic", "2.2.3.4"), "");
    assert_eq!(bench.asks(Kind::Vhost, "avic", "1.2.3.4"), "not in allow");

    // A damaged one: back to ours, and it is said.
    fs::write(&theirs, b"half a file").unwrap();
    let changes = bench.settle();
    assert!(changes[0].contains("not a country database"), "{changes:?}");
    assert_eq!(bench.asks(Kind::Vhost, "avic", "1.2.3.4"), "");
    assert!(bench.rules.report.countries.error.is_some());

    // Both gone: the last one read is still used.
    fs::remove_file(&theirs).unwrap();
    fs::remove_file(&ours).unwrap();
    let changes = bench.settle();
    assert!(changes[0].contains("the file is gone"), "{changes:?}");
    assert_eq!(bench.asks(Kind::Vhost, "avic", "1.2.3.4"), "");
    assert_eq!(bench.state("vhosts/avic.yml"), State::Active);
}

/// The rules that wait for the database come alive with it.
#[test]
fn a_database_that_arrives_later_opens_what_waited_for_it() {
    let (mut bench, _) = open(&[("vhosts/avic.yml", "allow: [country:IT]\n")]);
    assert_eq!(bench.state("vhosts/avic.yml"), State::Closed);
    let path = bench.dir.path().join(COUNTRY_DB);
    fs::write(path, italy("1.0.0.0")).unwrap();
    assert_eq!(bench.settle(), ["vhosts/avic.yml is in force"]);
    assert_eq!(bench.asks(Kind::Vhost, "avic", "1.2.3.4"), "");
}

// ─── The address lists ───────────────────────────────────────────────────────

/// Every list there is writes its lines in its own way.
#[test]
fn a_list_of_addresses_is_read_whoever_wrote_it() {
    let read = |text: &str| {
        let (networks, report) = read_addresses(text.as_bytes().to_vec())?;
        assert_eq!(report.kind, format!("{} networks", networks.len()));
        Ok::<_, String>(networks)
    };
    for (text, listed) in [
        ("5.6.7.8", "5.6.7.8"),
        ("5.6.7.8\n", "5.6.7.8"),
        ("# IPsum\n#\n\n5.6.7.8\t9\n6.6.6.6\t8\n", "5.6.7.8"),
        ("; Spamhaus DROP\r\n5.6.0.0/16 ; SBL1\r\n", "5.6.7.8"),
        ("5.6.7.0/24,2026-11-20,x\n", "5.6.7.8"),
        ("  5.6.7.8  # a comment\n", "5.6.7.8"),
        ("2a00:1:2::/48\n5.6.7.8\n", "2a00:1:2::9"),
        (
            "{\"cidr\":\"5.6.0.0/16\",\"sblid\":\"SBL1; SBL2\"}\n\
             {\"type\":\"metadata\",\"copyright\":\"Spamhaus\"}\n",
            "5.6.7.8",
        ),
        // Some mistakes among the good ones.
        ("5.6.7.8\n6.6.6.6\nnobody.example\n", "5.6.7.8"),
    ] {
        let networks = read(text).unwrap_or_else(|err| panic!("{text:?}: {err}"));
        assert!(networks.find(listed.parse().unwrap()).is_some(), "{text:?}");
        assert!(
            networks.find("5.7.7.8".parse().unwrap()).is_none(),
            "{text:?}"
        );
    }
    for text in [
        "",
        "# nothing yet\n",
        "<!DOCTYPE html>\n<html>\n<title>404</title>\n",
        "{\"error\":\"too many requests\"}\n",
        "{\"cidr\":[\"5.6.0.0/16\"]}\n",
        "{\"cidr\":\"5.6.0.0/16\"\n",
        "5.6.7.8\nnobody.example\nnothing.example\n",
        "\u{0}\u{1}\u{2}",
        // Only what is left out.
        "10.0.0.0/8\n",
        "0.0.0.0/0\n",
    ] {
        let err = read(text).err();
        assert!(err.unwrap().contains("not a list of addresses"), "{text:?}");
    }
}

/// The lists of bogons have the networks of every home; some have a third of
/// the Internet.
#[test]
fn a_list_never_means_those_at_home_nor_half_the_world() {
    let text = "0.0.0.0/8\n10.0.0.0/8\n127.0.0.0/8\n172.20.0.0/16\n192.168.1.1\n\
                100.64.0.0/10\n169.254.0.0/16\n224.0.0.0/3\n64.0.0.0/2\n::/0\nfc00::/7\n\
                192.0.0.0/8\n5.0.0.0/8\n";
    let (networks, _) = read_addresses(text.into()).unwrap();
    for (ip, listed) in [
        ("5.6.7.8", true),
        ("0.1.2.3", true),
        ("10.1.1.1", false),
        ("127.0.0.1", false),
        ("172.20.0.9", false),
        ("192.168.1.1", false),
        ("192.1.1.1", false),
        ("100.100.1.1", false),
        ("230.1.1.1", false),
        ("65.1.1.1", false),
        ("2a00::1", false),
        ("fd00::1", false),
    ] {
        assert_eq!(networks.find(ip.parse().unwrap()).is_some(), listed, "{ip}");
    }
}

#[test]
fn each_rule_has_its_list_and_the_folder_comes_first() {
    let bundled = tempfile::tempdir().unwrap();
    write(bundled.path(), "reputation/attackers.txt", "1.1.1.1\n");
    write(bundled.path(), "reputation/ddos.txt", "3.3.3.3\n");
    let dir = tempfile::tempdir().unwrap();
    write(
        dir.path(),
        "vhosts/avic.yml",
        "waf: {ip-reputation: block}\n",
    );
    write(dir.path(), "reputation/attackers.txt", "9.9.9.9\n");
    write(dir.path(), "reputation/README.md", "Where these are from.");
    let (store, rules, changes) = Store::open(dir.path(), Some(bundled.path())).unwrap();
    let changes: Vec<_> = changes.iter().map(Change::to_string).collect();
    assert_eq!(changes, ["vhosts/avic.yml is in force"]);
    let mut bench = Bench { dir, store, rules };
    let listed = |bench: &Bench, ip: &str| {
        let ip = ip.parse().unwrap();
        [0, 1, 2].map(|list| bench.rules.is_listed(list, ip))
    };
    assert_eq!(listed(&bench, "9.9.9.9"), [true, false, false]);
    assert_eq!(listed(&bench, "1.1.1.1"), [false; 3], "ours is not used");
    assert_eq!(listed(&bench, "3.3.3.3"), [false, false, true]);

    // A list that comes later, one that changes, and one that is damaged.
    bench.write("reputation/scanners.txt", "2.2.2.2\n");
    bench.write("reputation/attackers.txt", "<html>\n");
    let problems = bench.settle();
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert!(
        problems[0].contains("attackers.txt: this is not a list"),
        "{problems:?}"
    );
    assert_eq!(listed(&bench, "2.2.2.2"), [false, true, false]);
    assert_eq!(
        listed(&bench, "1.1.1.1"),
        [true, false, false],
        "ours again"
    );
    assert!(bench.rules.report.reputation[0].error.is_some());
    assert_eq!(bench.rules.report.reputation[1].kind, "1 networks");

    // One that goes away is still used.
    bench.remove("reputation/scanners.txt");
    let changes = bench.settle();
    assert!(
        changes.iter().any(|one| one.contains("the file is gone")),
        "{changes:?}"
    );
    assert_eq!(listed(&bench, "2.2.2.2"), [false, true, false]);
    assert_eq!(bench.state("vhosts/avic.yml"), State::Active);
}

/// As for the countries: a rule without what it needs lets nobody in, and says
/// what is missing, until that comes.
#[test]
fn a_waf_waits_for_the_lists_it_needs() {
    let rules = [
        ("vhosts/avic.yml", "waf: block\n"),
        ("vhosts/shop.yml", "waf: {core: block}\n"),
    ];
    let (mut bench, changes) = open(&rules);
    assert!(
        changes[0].contains("needs lists of addresses"),
        "{changes:?}"
    );
    assert!(changes[0].contains("bore firewall update"), "{changes:?}");
    assert_eq!(bench.state("vhosts/avic.yml"), State::Closed);
    assert_eq!(bench.state("vhosts/shop.yml"), State::Active);
    bench.write("reputation/attackers.txt", "9.9.9.9\n");
    assert_eq!(bench.settle(), ["vhosts/avic.yml is in force"]);
}

// ─── Everything at once ──────────────────────────────────────────────────────

/// Whatever is written, renamed and deleted, once things are quiet the rules
/// are those that a fresh start would read, or older ones where a file is wrong.
#[test]
fn after_any_series_of_edits_the_rules_are_those_of_the_files() {
    const FILES: &[&str] = &[
        "vhosts/a.yml",
        "vhosts/_default.yml",
        "ports/80.yml",
        "control.yml",
        "lists.yml",
    ];
    const CONTENTS: &[&str] = &[
        "allow: [1.1.1.1]\n",
        "deny: [1.1.1.1]\n",
        "allow: [list:x]\n",
        "x: [1.1.1.1]\n",
        "x: [2.2.2.2]\n",
        "mode: monitor\nalow: 1\n",
        "alow: 1\n",
        "",
    ];
    let mut random = fastrand::Rng::with_seed(0xd1f);
    for _ in 0..60 {
        let (mut bench, _) = open(&[("keep.md", "")]);
        bench.write("vhosts/.keep", "");
        for _ in 0..random.usize(1..25) {
            let file = FILES[random.usize(..FILES.len())];
            if random.u8(..4) == 0 {
                let _ = fs::remove_file(bench.dir.path().join(file));
            } else {
                bench.write(file, CONTENTS[random.usize(..CONTENTS.len())]);
            }
            if random.bool() {
                bench.look();
            }
        }
        bench.look();
        bench.look();
        assert_eq!(bench.look(), [""; 0]);
        let (_, fresh, _) = Store::open(bench.dir.path(), None).unwrap();
        let names = |rules: &Ruleset| -> Vec<String> {
            rules.report.files.iter().map(|f| f.name.clone()).collect()
        };
        assert_eq!(names(&bench.rules), names(&fresh));
        for (now, fresh) in bench.rules.report.files.iter().zip(&fresh.report.files) {
            match (now.state, fresh.state) {
                (now, fresh) if now == fresh => {}
                // It has older rules, a fresh start has none.
                (State::Outdated, State::Closed | State::Ignored) => {}
                // Its list was wrong but had been right before.
                (State::Active, State::Closed) => {
                    assert_eq!(bench.state("lists.yml"), State::Outdated)
                }
                (now_state, fresh_state) => {
                    panic!("{}: {now_state:?}, not {fresh_state:?}", now.name)
                }
            }
            assert!(now.error.is_none() || fresh.error.is_some(), "{now:?}");
        }
    }
}
