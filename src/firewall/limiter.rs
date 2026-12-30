//! What each source did lately: how much of a limit it used, and how often it
//! was refused.
//!
//! This belongs to the rules it is about: a file that is read again starts from
//! nothing. The caller tells the time.

use std::collections::HashMap;
use std::hash::Hash;
use std::net::IpAddr;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use tokio::time::Instant;

use super::config::{BanConfig, RateConfig};
use super::policy::Rate;

/// Most sources that are followed for each file, and for each of its limits.
/// Once there are more, the known ones stay limited and the new ones are not:
/// whoever has that many addresses is not held back by a limit on each of them.
const MAX_SOURCES: usize = 100_000;

/// How often what is over is looked for, at most.
const SWEEP_INTERVAL: Duration = Duration::from_secs(1);

/// A source, and which of the components that a file is about it went to.
pub(super) type Caller = (Arc<str>, IpAddr);

#[derive(Debug, Default)]
pub(super) struct Counters {
    /// For each limit, by its number: when the source will have all of it again.
    used: Mutex<Table<(usize, Caller), Instant>>,
    refused: Mutex<Table<Caller, Offender>>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Counters {
    /// Take one from each of `rates`, or from none of them when one has nothing
    /// left: then which, and for how long.
    pub(super) fn take<'r>(
        &self,
        who: &Caller,
        rates: &[&'r Rate],
        now: Instant,
    ) -> Result<(), (&'r Rate, Duration)> {
        let mut used = lock(&self.used);
        let after = |used: &Table<_, _>, rate: &Rate| {
            let known = used.entries.get(&(rate.id, who.clone()));
            take(known.copied(), &rate.config, now)
        };
        // Of several, the one that keeps out for the longest.
        let longest = rates
            .iter()
            .filter_map(|rate| Some((*rate, after(&used, rate).err()?)))
            .max_by_key(|(_, wait)| *wait);
        if let Some(refused) = longest {
            return Err(refused);
        }
        for rate in rates {
            if let Ok(all_back) = after(&used, rate) {
                if let Some(entry) = used.entry((rate.id, who.clone()), now, |at| *at <= now) {
                    *entry.or_insert(all_back) = all_back;
                }
            }
        }
        Ok(())
    }

    /// Until when `who` is out.
    pub(super) fn banned(&self, who: &Caller, now: Instant) -> Option<Instant> {
        let refused = lock(&self.refused);
        let until = refused.entries.get(who)?.banned_until;
        until.filter(|until| *until > now)
    }

    /// `who` was refused once more. Returns whether that was once too many.
    pub(super) fn offend(&self, who: &Caller, ban: &BanConfig, now: Instant) -> bool {
        let mut refused = lock(&self.refused);
        let is_over = |one: &Offender| one.is_over(ban, now);
        match refused.entry(who.clone(), now, is_over) {
            Some(entry) => entry.or_insert_with(|| Offender::new(now)).offend(ban, now),
            None => false,
        }
    }

    /// `who` was out already, for an earlier server.
    pub(super) fn restore(&self, who: Caller, ban: &BanConfig, until: Instant, now: Instant) {
        let mut refused = lock(&self.refused);
        let entry = refused.entry(who, now, |one| one.is_over(ban, now));
        if let Some(entry) = entry {
            entry.or_insert_with(|| Offender::new(now)).banned_until = Some(until);
        }
    }

    /// Caller is out now, and until when.
    pub(super) fn bans(&self, now: Instant) -> Vec<(Caller, Instant)> {
        let refused = lock(&self.refused);
        let out = refused.entries.iter().filter_map(|(who, one)| {
            let until = one.banned_until.filter(|until| *until > now)?;
            Some((who.clone(), until))
        });
        out.collect()
    }
}

/// Take one from a limit that will be whole again at `all_back`: when it will be
/// after that or, if there is none, how long until there is.
///
/// What was used comes back evenly: of 10 in a minute, one every 6 seconds.
fn take(all_back: Option<Instant>, rate: &RateConfig, now: Instant) -> Result<Instant, Duration> {
    let used_until = all_back.filter(|at| *at > now).unwrap_or(now);
    let all_back = used_until + rate.per / rate.requests;
    match (all_back - now).saturating_sub(rate.per) {
        Duration::ZERO => Ok(all_back),
        wait => Err(wait),
    }
}

/// The slices that the time a ban looks back at is divided in.
const SLICES: u64 = 16;

/// How often a source was refused. Its size does not depend on the ban; the
/// price is that what is up to 1/16 too old may count.
#[derive(Debug)]
struct Offender {
    since: Instant,
    /// One for each slice, and one more: the oldest is only partly over. The
    /// slice `n` since `since` is at `n` modulo their number.
    times: [u16; SLICES as usize + 1],
    /// The last slice that was counted in.
    last: u64,
    banned_until: Option<Instant>,
}

impl Offender {
    fn new(now: Instant) -> Self {
        Offender {
            since: now,
            times: Default::default(),
            last: 0,
            banned_until: None,
        }
    }

    /// The slice of `now`. Never one before the last: whoever counts may have
    /// looked at the clock earlier than someone who has already counted.
    fn slice(&self, ban: &BanConfig, now: Instant) -> u64 {
        let passed = now.saturating_duration_since(self.since).as_nanos();
        // At most 30 days in slices of 1/16 of a second.
        let slice = (passed * u128::from(SLICES) / ban.within.as_nanos()) as u64;
        slice.max(self.last)
    }

    fn offend(&mut self, ban: &BanConfig, now: Instant) -> bool {
        let (slice, len) = (self.slice(ban, now), self.times.len() as u64);
        for passed in 1..=(slice - self.last).min(len) {
            self.times[((self.last + passed) % len) as usize] = 0;
        }
        self.last = slice;
        let count = &mut self.times[(slice % len) as usize];
        *count = count.saturating_add(1);
        let all: u32 = self.times.iter().map(|count| u32::from(*count)).sum();
        if all < ban.after {
            return false;
        }
        // What came before is paid for with the ban.
        self.times = Default::default();
        self.banned_until = Some(now + ban.lasts);
        true
    }

    fn is_over(&self, ban: &BanConfig, now: Instant) -> bool {
        let is_out = self.banned_until.is_some_and(|until| until > now);
        !is_out && self.slice(ban, now) - self.last > SLICES
    }
}

/// A map that does not grow past [`MAX_SOURCES`].
#[derive(Debug)]
struct Table<K, V> {
    entries: HashMap<K, V>,
    /// How many it may have before those that are over are thrown away.
    sweep_at: usize,
    swept: Option<Instant>,
}

impl<K, V> Default for Table<K, V> {
    fn default() -> Self {
        Table {
            entries: HashMap::new(),
            sweep_at: 1024,
            swept: None,
        }
    }
}

impl<K: Eq + Hash, V> Table<K, V> {
    /// The place of `key`; `None` when it has none and there is no room.
    fn entry(
        &mut self,
        key: K,
        now: Instant,
        is_over: impl Fn(&V) -> bool,
    ) -> Option<std::collections::hash_map::Entry<'_, K, V>> {
        let rested = self.swept.is_none_or(|at| now - at >= SWEEP_INTERVAL);
        if self.entries.len() >= self.sweep_at && rested {
            self.entries.retain(|_, value| !is_over(value));
            self.sweep_at = (self.entries.len() * 2).clamp(1024, MAX_SOURCES);
            self.swept = Some(now);
        }
        let has_room = self.entries.len() < MAX_SOURCES || self.entries.contains_key(&key);
        has_room.then(|| self.entries.entry(key))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seconds(count: u64) -> Duration {
        Duration::from_secs(count)
    }

    fn who(name: &str, ip: &str) -> Caller {
        (name.into(), ip.parse().unwrap())
    }

    fn rate(id: usize, requests: u32, per: u64) -> Rate {
        Rate {
            id,
            config: RateConfig {
                requests,
                per: seconds(per),
                except: Vec::new(),
            },
            except: Default::default(),
            rule: "a limit".into(),
        }
    }

    fn ban(after: u32, within: u64, lasts: u64) -> BanConfig {
        BanConfig {
            after,
            within: seconds(within),
            lasts: seconds(lasts),
            except: Vec::new(),
        }
    }

    /// The whole limit at once, then one at a time as it comes back.
    #[test]
    fn a_limit_comes_back_evenly() {
        let (counters, limit) = (Counters::default(), rate(0, 10, 60));
        let start = Instant::now();
        let take = |after: f64, ip: &str| {
            let now = start + Duration::from_secs_f64(after);
            let taken = counters.take(&who("a", ip), &[&limit], now);
            taken.map_err(|(_, wait)| wait.as_secs_f64())
        };
        for _ in 0..10 {
            assert_eq!(take(0.0, "1.1.1.1"), Ok(()));
        }
        assert_eq!(take(0.0, "1.1.1.1"), Err(6.0));
        assert_eq!(take(2.0, "1.1.1.1"), Err(4.0));
        // Asking again does not make it longer.
        assert_eq!(take(2.0, "1.1.1.1"), Err(4.0));
        assert_eq!(take(2.0, "1.1.1.2"), Ok(()), "someone else");
        assert_eq!(take(6.0, "1.1.1.1"), Ok(()));
        assert_eq!(take(6.0, "1.1.1.1"), Err(6.0));
        assert_eq!(take(18.0, "1.1.1.1"), Ok(()));
        assert_eq!(take(18.0, "1.1.1.1"), Ok(()));
        assert_eq!(take(18.0, "1.1.1.1"), Err(6.0));
        // After a rest, all of it.
        for _ in 0..10 {
            assert_eq!(take(100.0, "1.1.1.1"), Ok(()));
        }
        assert!(take(100.0, "1.1.1.1").is_err());
    }

    #[test]
    fn a_limit_of_any_size_lets_that_many_in() {
        for (requests, per) in [(1, 1), (1, 86_400), (3, 1), (7, 60), (600, 60), (999, 1)] {
            let (counters, limit) = (Counters::default(), rate(0, requests, per));
            let now = Instant::now();
            let from = who("a", "1.1.1.1");
            let count = (0..2000)
                .take_while(|_| counters.take(&from, &[&limit], now).is_ok())
                .count();
            assert_eq!(count, requests as usize, "{requests} per {per}");
        }
    }

    /// A request that one limit refuses does not use the others.
    #[test]
    fn limits_are_taken_together_or_not_at_all() {
        let counters = Counters::default();
        let (general, login) = (rate(0, 5, 60), rate(1, 2, 60));
        let now = Instant::now();
        let from = who("a", "1.1.1.1");
        let take = |rates: &[&Rate]| {
            let taken = counters.take(&from, rates, now);
            taken.map_err(|(rate, wait)| (rate.id, wait.as_secs()))
        };
        let both = [&login, &general];
        assert_eq!(take(&both), Ok(()));
        assert_eq!(take(&both), Ok(()));
        for _ in 0..10 {
            assert_eq!(take(&both), Err((1, 30)));
        }
        for _ in 0..3 {
            assert_eq!(take(&[&general]), Ok(()));
        }
        assert_eq!(take(&[&general]), Err((0, 12)));
        // The one to wait for the longest is told.
        assert_eq!(take(&both), Err((1, 30)));
        assert_eq!(take(&[]), Ok(()));
    }

    #[test]
    fn each_component_of_a_default_file_counts_for_itself() {
        let (counters, limit) = (Counters::default(), rate(0, 1, 60));
        let now = Instant::now();
        let take = |name: &str| counters.take(&who(name, "1.1.1.1"), &[&limit], now);
        assert!(take("a").is_ok() && take("b").is_ok());
        assert!(take("a").is_err() && take("b").is_err());
        let rule = ban(1, 60, 60);
        assert!(counters.offend(&who("a", "1.1.1.1"), &rule, now));
        assert!(counters.banned(&who("a", "1.1.1.1"), now).is_some());
        assert!(counters.banned(&who("b", "1.1.1.1"), now).is_none());
    }

    #[test]
    fn a_ban_comes_with_the_last_refusal_and_ends() {
        let (counters, rule) = (Counters::default(), ban(3, 60, 600));
        let start = Instant::now();
        let at = |secs: u64| start + seconds(secs);
        let from = who("a", "1.1.1.1");
        assert!(!counters.offend(&from, &rule, at(0)));
        assert!(!counters.offend(&from, &rule, at(30)));
        assert!(counters.banned(&from, at(30)).is_none());
        assert!(counters.offend(&from, &rule, at(59)));
        assert_eq!(counters.banned(&from, at(60)), Some(at(659)));
        assert_eq!(counters.bans(at(60)), [(from.clone(), at(659))]);
        assert!(counters.banned(&from, at(658)).is_some());
        assert!(counters.banned(&from, at(659)).is_none());
        assert!(counters.bans(at(659)).is_empty());
        // It is over, and so is what led to it.
        assert!(!counters.offend(&from, &rule, at(660)));
        assert!(!counters.offend(&from, &rule, at(661)));
        assert!(counters.offend(&from, &rule, at(662)));
    }

    /// Each thread looks at the clock, then waits for its turn to count.
    #[test]
    fn refusals_may_come_out_of_order() {
        let (counters, rule) = (Counters::default(), ban(3, 16, 60));
        let start = Instant::now();
        let at = |secs: u64| start + seconds(secs);
        let from = who("a", "1.1.1.1");
        assert!(!counters.offend(&from, &rule, at(0)));
        assert!(!counters.offend(&from, &rule, at(5)));
        assert!(counters.offend(&from, &rule, at(4)));

        let mut one = Offender::new(at(0));
        one.offend(&rule, at(5));
        assert!(!one.is_over(&rule, at(4)));
        assert!(!one.is_over(&rule, at(21)));
        assert!(one.is_over(&rule, at(22)));
    }

    /// As many refusals as it takes, in the time it says, are always a ban; when
    /// they are far apart they never are.
    #[test]
    fn a_ban_looks_back_as_far_as_it_says() {
        let mut random = fastrand::Rng::with_seed(0xba2);
        for _ in 0..3000 {
            let (after, within) = (random.u32(1..8), random.u64(1..500));
            let (counters, rule) = (Counters::default(), ban(after, within, 1));
            let from = who("a", "1.1.1.1");
            let start = Instant::now();
            let mut times: Vec<u64> = Vec::new();
            let mut now = 0;
            for _ in 0..40 {
                now += random.u64(..within * 1000 / 2 + 1);
                times.push(now);
                let at = start + Duration::from_millis(now);
                let is_ban = counters.offend(&from, &rule, at);
                let last = |back: u64| times.iter().filter(|t| **t + back > now).count();
                let certain = last(within * 1000) >= after as usize;
                let possible = last(within * 1000 * 17 / 16 + 1) >= after as usize;
                assert!(is_ban || !certain, "{after} in {within}: {times:?}");
                assert!(!is_ban || possible, "{after} in {within}: {times:?}");
                if is_ban {
                    times.clear();
                }
            }
        }
    }

    /// However many addresses there are, the memory has an end, and who was
    /// already known stays limited.
    #[test]
    fn a_crowd_does_not_fill_the_memory() {
        let (counters, limit) = (Counters::default(), rate(0, 1, 3600));
        let rule = ban(1, 60, 3600);
        let now = Instant::now();
        let from = |n: u32| -> Caller { ("a".into(), std::net::Ipv4Addr::from(n).into()) };
        assert!(counters.take(&from(0), &[&limit], now).is_ok());
        for n in 1..MAX_SOURCES as u32 + 5000 {
            assert!(counters.take(&from(n), &[&limit], now).is_ok());
            counters.offend(&from(n), &rule, now);
        }
        assert_eq!(lock(&counters.used).entries.len(), MAX_SOURCES);
        assert_eq!(lock(&counters.refused).entries.len(), MAX_SOURCES);
        assert!(counters.take(&from(0), &[&limit], now).is_err());
        assert!(counters.banned(&from(1), now).is_some());
        // Once it is over there is room again.
        let later = now + seconds(7200);
        assert!(counters.take(&from(9), &[&limit], later).is_ok());
        counters.offend(&from(9), &rule, later);
        assert_eq!(lock(&counters.used).entries.len(), 1);
        assert_eq!(lock(&counters.refused).entries.len(), 1);
    }
}
