//! Server-side firewall: who may reach what, decided by the files of one
//! directory (`--firewall-dir`). The operator's manual is `docs/firewall/`.
//!
//! Without that directory there is no [`Firewall`] at all, and every place that
//! would ask it goes on as if this module did not exist.
//!
//! - [`config`] reads a file, [`policy`] makes it ready to decide, [`store`]
//!   follows the directory. Deciding is pure: see [`policy`].
//! - [`Pass`] is one connection that was let in, [`http::Visit`] one that is
//!   asked about request by request. Both are asked again when the rules change.

pub mod cli;
mod config;
mod events;
mod geo;
mod guard;
mod history;
mod http;
mod limiter;
mod memory;
mod net;
mod path;
mod policy;
mod port;
mod store;
mod traffic;
pub mod update;
mod view;
pub mod waf;

use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::Duration;

use anyhow::{Context, Result};
use tokio::sync::watch;
use tokio::time::{Instant, MissedTickBehavior};
use tracing::{info, warn};

pub(crate) use config::Kind;
pub(crate) use events::Target;
pub(crate) use guard::during;
pub(crate) use http::{admit, BodyCheck, Visit};
pub(crate) use port::carry;
#[cfg(feature = "ssh-gateway")]
pub(crate) use port::PortVisit;
pub(crate) use update::write;
pub(crate) use view::{Active, Filter, Question, Shielded};

use config::Mode;
use events::{Attempt, Events, Log, Outcome};
use history::History;
use memory::{Known, Memory};
use policy::{Applying, Policy, Refusal, Source};
use store::{Change, Ruleset, Store};
use traffic::Traffic;

/// How often the directory is looked at. A change counts after two looks.
const LOOK_INTERVAL: Duration = Duration::from_secs(1);

/// Where the firewall finds what it needs.
#[derive(Clone, Debug)]
pub struct FirewallConfig {
    /// The directory with the rules.
    pub dir: PathBuf,
    /// Data that came with bore (countries, address lists), for what the
    /// directory does not have.
    pub data: Option<PathBuf>,
    /// Where to keep what happened: `firewall.log` and, for the next start,
    /// `traffic.json` and `history.json`.
    pub log: Option<PathBuf>,
}

/// The rules in force and what they did.
pub struct Firewall {
    config: FirewallConfig,
    rules: watch::Sender<Arc<Ruleset>>,
    events: Events,
    traffic: Traffic,
    history: History,
    /// `None` when nothing is kept.
    keeper: Mutex<Option<Keeper>>,
}

/// The files that outlive the server.
struct Keeper {
    log: Log,
    memory: Memory,
    /// When `memory` was last written.
    written: Option<Instant>,
}

impl Firewall {
    /// Read the rules, and keep reading them for as long as the firewall is
    /// used. A directory that is not there is an error.
    pub async fn start(config: FirewallConfig) -> Result<Arc<Self>> {
        let events = Events::default();
        let (mut traffic, mut history, mut bans) = <(Traffic, History, Vec<_>)>::default();
        let mut keeper = None;
        if let Some(dir) = &config.log {
            let log = Log::open(dir, &events)
                .with_context(|| format!("cannot write the firewall log in {}", dir.display()))?;
            let known = Memory::open(dir);
            keeper = Some(Keeper {
                log,
                memory: known.memory,
                written: None,
            });
            Known {
                traffic,
                history,
                bans,
                ..
            } = known;
        }
        let (store, rules, changes) = Store::open(&config.dir, config.data.as_deref())
            .context("the firewall directory (--firewall-dir)")?;
        info!(dir = %config.dir.display(), files = rules.report.files.len(), "firewall on");
        if rules.report.files.is_empty() {
            warn!(dir = %config.dir.display(), "the firewall has no rules yet: nothing is restricted");
        }
        report(&changes);
        rules.restore_bans(&bans);
        let firewall = Arc::new(Firewall {
            config,
            rules: watch::Sender::new(Arc::new(rules)),
            events,
            traffic,
            history,
            keeper: Mutex::new(keeper),
        });
        tokio::spawn(follow(Arc::downgrade(&firewall), store));
        tokio::spawn(save(Arc::downgrade(&firewall)));
        Ok(firewall)
    }

    /// The directory of what is kept from one start to the next.
    pub(crate) fn log_dir(&self) -> Option<&Path> {
        self.config.log.as_deref()
    }

    /// Keep what happened. The numbers are written less often than the events,
    /// unless it is the `last` time.
    fn save(&self, last: bool) -> Result<()> {
        let new_days = self.history.close(&self.events, &self.traffic);
        let mut keeper = self.keeper.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(keeper) = keeper.as_mut() else {
            return Ok(());
        };
        let logged = keeper.log.save(&self.events);
        let recent = |at: &Instant| at.elapsed() < memory::INTERVAL;
        if last || new_days || !keeper.written.as_ref().is_some_and(recent) {
            keeper.written = Some(Instant::now());
            let bans = self.rules().bans_to_save();
            keeper
                .memory
                .save(&self.traffic, &self.history, bans, new_days)?;
        }
        Ok(logged?)
    }

    pub(crate) fn rules(&self) -> Arc<Ruleset> {
        self.rules.borrow().clone()
    }

    /// Whether this name has a file of its own.
    pub(crate) fn has_own_file(&self, kind: Kind, name: &str) -> bool {
        self.rules().has_own(kind, name)
    }

    /// Ask whether `ip` may enter `target`, which is not read as HTTP.
    pub(crate) fn enter(self: &Arc<Self>, target: Target, ip: IpAddr) -> Asked {
        let pass = Pass {
            firewall: self.clone(),
            target,
            ip,
        };
        let rules = self.rules();
        let policy = rules.of(pass.target.kind, &pass.target.name);
        let refusal = policy.and_then(|policy| {
            let source = rules.source(ip);
            let refusal = self.judge(policy, &pass.target, &source, None).err();
            let comings = self.traffic.of(&pass.target);
            comings.came(&source);
            if refusal.is_some() {
                comings.refused(&source);
            }
            refusal
        });
        Asked {
            pass,
            refusal,
            enforced: policy.is_some_and(|policy| policy.mode == Mode::Enforce),
        }
    }

    /// What the rules say of one more connection, or request with its target,
    /// which counts for the limits and, if it is refused, for a ban.
    fn judge<'p>(
        &self,
        policy: &'p Policy,
        target: &Target,
        source: &Source,
        request: Option<&[u8]>,
    ) -> Result<Applying<'p>, Refusal> {
        let now = Instant::now();
        if let Some(refusal) = policy.banned(&target.name, source, now) {
            return Err(refusal);
        }
        let judged = match request {
            Some(request) => policy.judge(source, request),
            None => match policy.refuses_connection(source) {
                Some(refusal) => Err(refusal),
                None => Ok(policy.whole()),
            },
        };
        let judged = judged.and_then(|applying| {
            policy.take(&target.name, source, &applying, now)?;
            Ok(applying)
        });
        if judged.is_err() {
            self.offended(policy, target, source);
        }
        judged
    }

    /// `source` was refused, which may be once too many.
    fn offended(&self, policy: &Policy, target: &Target, source: &Source) {
        if let Some(ban) = policy.offend(&target.name, source, Instant::now()) {
            let (kind, name, ip) = (target.kind, &target.name, source.ip);
            let only = match policy.mode {
                Mode::Enforce => "",
                Mode::Monitor => " (not applied: monitor)",
            };
            info!(%ip, ?kind, %name, "firewall: {ban}{only}");
        }
    }

    /// Someone from `ip` did not know the password: that counts for a ban, where
    /// there is one. `what` tells what was asked for.
    pub(crate) fn failed_login(&self, target: &Target, ip: IpAddr, what: &str) {
        let rules = self.rules();
        let source = rules.source(ip);
        let policy = rules.of(target.kind, &target.name);
        if let Some(policy) = policy.filter(|policy| policy.may_ban(&source)) {
            let rule = "failed login".into();
            self.record(target, &source, what, rule, Outcome::Counted);
            self.offended(policy, target, &source);
        }
    }

    fn record(&self, target: &Target, source: &Source, what: &str, rule: Arc<str>, how: Outcome) {
        self.events.record(Attempt {
            ip: Some(source.ip),
            country: source.place.country,
            target: target.clone(),
            request: what.into(),
            rule,
            outcome: how,
        });
    }
}

/// The server stops: what came in the last minute is not lost.
impl Drop for Firewall {
    fn drop(&mut self) {
        if let Err(err) = self.save(true) {
            warn!(%err, "what the firewall remembers cannot be written");
        }
    }
}

impl std::fmt::Debug for Firewall {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Firewall")
            .field("config", &self.config)
            .finish()
    }
}

/// The answer to [`Firewall::enter`], still to be acted on.
#[must_use]
pub(crate) struct Asked {
    pass: Pass,
    refusal: Option<Refusal>,
    enforced: bool,
}

impl Asked {
    pub(crate) fn is_refused(&self) -> bool {
        self.enforced && self.refusal.is_some()
    }

    /// Take note of it; `what` tells what was asked for. `None`: refused.
    pub(crate) fn settle(self, what: &str) -> Option<Pass> {
        let Some(refusal) = self.refusal else {
            return Some(self.pass);
        };
        let outcome = if self.enforced {
            Outcome::Blocked
        } else {
            Outcome::WouldBlock
        };
        let Pass {
            firewall,
            target,
            ip,
        } = &self.pass;
        let source = firewall.rules().source(*ip);
        tracing::debug!(%ip, ?target, rule = %refusal.rule, ?outcome, "firewall");
        firewall.record(target, &source, what, refusal.rule, outcome);
        (!self.enforced).then_some(self.pass)
    }
}

/// A connection that was let in.
pub(crate) struct Pass {
    firewall: Arc<Firewall>,
    target: Target,
    ip: IpAddr,
}

impl Pass {
    fn refused_by(&self, rules: &Ruleset) -> Option<(Refusal, Mode)> {
        let policy = rules.of(self.target.kind, &self.target.name)?;
        let refusal = policy.refuses_connection(&rules.source(self.ip))?;
        Some((refusal, policy.mode))
    }

    /// Resolves when the rules no longer let this one in.
    pub(crate) async fn revoked(self) {
        let mut rules = self.firewall.rules.subscribe();
        loop {
            let now = rules.borrow_and_update().clone();
            if let Some((refusal, Mode::Enforce)) = self.refused_by(&now) {
                let source = now.source(self.ip);
                let (target, rule) = (&self.target, refusal.rule);
                self.firewall
                    .record(target, &source, "", rule, Outcome::Closed);
                return;
            }
            if rules.changed().await.is_err() {
                // No more rules will come.
                std::future::pending::<()>().await;
            }
        }
    }
}

impl Ruleset {
    /// The other end as the rules see it.
    fn source(&self, ip: IpAddr) -> Source {
        let ip = ip.to_canonical();
        Source {
            ip,
            place: self.locate(ip),
        }
    }
}

/// Keep the rules as the directory says.
async fn follow(firewall: Weak<Firewall>, mut store: Store) {
    let mut look = tokio::time::interval(LOOK_INTERVAL);
    look.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        look.tick().await;
        if firewall.strong_count() == 0 {
            return;
        }
        let looked = tokio::task::spawn_blocking(move || {
            let found = store.look();
            (store, found)
        });
        let (back, found) = match looked.await {
            Ok(looked) => looked,
            Err(err) => return stopped(&err, "changes to its files are not taken any more"),
        };
        store = back;
        if let (Some((rules, changes)), Some(firewall)) = (found, firewall.upgrade()) {
            report(&changes);
            firewall.rules.send_replace(Arc::new(rules));
        }
    }
}

/// A task cannot go on: the server is stopping or, which must not go unnoticed,
/// there was a panic.
fn stopped(why: &tokio::task::JoinError, what: &str) {
    if why.is_panic() {
        tracing::error!("internal error in the firewall: {what} until the server is restarted");
    }
}

fn report(changes: &[Change]) {
    for change in changes {
        if change.is_problem() {
            warn!("firewall: {change}");
        } else {
            info!("firewall: {change}");
        }
    }
}

/// Keep the files up to date with what happens.
async fn save(firewall: Weak<Firewall>) {
    let mut tick = tokio::time::interval(events::LOG_INTERVAL);
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut failing = false;
    loop {
        tick.tick().await;
        let Some(firewall) = firewall.upgrade() else {
            return;
        };
        let saved = tokio::task::spawn_blocking(move || firewall.save(false));
        let result = match saved.await {
            Ok(result) => result,
            Err(err) => return stopped(&err, "its events are not written to the log any more"),
        };
        if let (Err(err), false) = (&result, failing) {
            warn!(%err, "what the firewall remembers cannot be written");
        }
        failing = result.is_err();
    }
}

#[cfg(test)]
#[path = "../../tests/support/mmdb.rs"]
mod test_db;

#[cfg(test)]
impl Firewall {
    /// The rules of these files, written in `dir`, that nobody reads again.
    pub(crate) fn still(dir: &std::path::Path, files: &[(&str, &str)]) -> Self {
        for (name, text) in files {
            let path = dir.join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        let (_, rules, _) = Store::open(dir, None).unwrap();
        Firewall {
            config: FirewallConfig {
                dir: dir.to_path_buf(),
                data: None,
                log: None,
            },
            rules: watch::Sender::new(Arc::new(rules)),
            events: Events::default(),
            traffic: Traffic::default(),
            history: History::default(),
            keeper: Mutex::default(),
        }
    }
}
