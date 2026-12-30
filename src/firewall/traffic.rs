//! Who comes to each component, whatever is decided about them: what the refusals
//! are to be compared with, before a file goes from `monitor` to `enforce`.
//!
//! Numbers by hour and by country, and the latest addresses. All of it is limited:
//! past the limits the numbers stay right and addresses are forgotten.

use std::collections::{BTreeMap, HashMap};
use std::net::IpAddr;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, TryLockError};

use dashmap::DashMap;
use serde::{Deserialize, Serialize};

use super::events::{now, Period, Target, HOUR, MAX_TARGETS, OTHERS, REMEMBERED};
use super::geo::Code;
use super::policy::Source;

/// Addresses remembered for each component.
const MAX_VISITORS: usize = 1000;
/// Books of one component. The first that is free is written in: requests that
/// come together do not wait for each other, and as a rule one book has it all.
const BOOKS: usize = 8;

/// Everything that came lately.
pub(crate) struct Traffic {
    /// Since when it is counted, in seconds since 1970: what was before is not
    /// known. Of an earlier server, when what it knew was kept.
    pub(crate) started: u64,
    of: DashMap<Target, Arc<Comings>>,
}

impl Default for Traffic {
    fn default() -> Self {
        Traffic {
            started: now(),
            of: DashMap::new(),
        }
    }
}

/// Requests where there are, connections elsewhere. One that meets many rules is
/// one here, and many events.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Numbers {
    pub(crate) came: u64,
    /// Of those: refused or, in `monitor`, to be refused.
    pub(crate) refused: u64,
}

impl Numbers {
    pub(crate) fn add(&mut self, other: Numbers) {
        self.came += other.came;
        self.refused += other.refused;
    }
}

/// What came to one component.
#[derive(Default)]
pub(crate) struct Comings {
    books: [Mutex<Book>; BOOKS],
}

#[derive(Default)]
struct Book {
    hours: BTreeMap<u64, Hour>,
    visitors: HashMap<IpAddr, Visitor>,
}

#[derive(Default)]
struct Hour {
    total: Numbers,
    countries: HashMap<Option<Code>, Numbers>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Visitor {
    pub(crate) country: Option<Code>,
    #[serde(flatten)]
    pub(crate) numbers: Numbers,
    /// Seconds since 1970.
    pub(crate) first: u64,
    pub(crate) last: u64,
}

/// Every hour that is remembered, in seconds since 1970, country by country.
pub(crate) type Hours = BTreeMap<u64, HashMap<Option<Code>, Numbers>>;

impl Traffic {
    /// All of it, to be kept.
    pub(crate) fn known_all(&self) -> Vec<(Target, Hours, BTreeMap<IpAddr, Visitor>)> {
        let period = Period::since(now().saturating_sub(REMEMBERED));
        let all = self.of.iter();
        let mut all: Vec<_> = all
            .map(|entry| {
                let mut hours = Hours::new();
                for book in entry.value().all_books() {
                    for (at, hour) in book.hours.range(period.hours()) {
                        let known = hours.entry(at * HOUR).or_default();
                        for (country, numbers) in &hour.countries {
                            known.entry(*country).or_default().add(*numbers);
                        }
                    }
                }
                let visitors = entry.value().visitors(period);
                (entry.key().clone(), hours, visitors.into_iter().collect())
            })
            .collect();
        all.sort_by(|(a, ..), (b, ..)| (a.kind, &a.name).cmp(&(b.kind, &b.name)));
        all
    }

    /// What an earlier server knew of a component, as [`Traffic::known_all`] tells.
    pub(crate) fn recall(
        &self,
        target: &Target,
        hours: Hours,
        visitors: BTreeMap<IpAddr, Visitor>,
    ) {
        let oldest = now().saturating_sub(REMEMBERED);
        let comings = self.of(target);
        let mut book = comings.free_book();
        for (at, countries) in hours
            .into_iter()
            .filter(|(at, _)| *at / HOUR >= oldest / HOUR)
        {
            let hour = book.hours.entry(at / HOUR).or_default();
            for (country, numbers) in countries {
                hour.total.add(numbers);
                hour.countries.entry(country).or_default().add(numbers);
            }
        }
        let recent = visitors.into_iter().filter(|(_, one)| one.last >= oldest);
        for (ip, visitor) in recent {
            if book.visitors.len() >= MAX_VISITORS {
                book.forget_half();
            }
            book.visitors.insert(ip, visitor);
        }
    }

    /// The numbers of one component, to add to.
    pub(crate) fn of(&self, target: &Target) -> Arc<Comings> {
        if let Some(found) = self.of.get(target) {
            return found.clone();
        }
        // Some names are chosen by who asks for them.
        let target = if self.of.len() < MAX_TARGETS {
            target.clone()
        } else {
            Target::new(target.kind, OTHERS)
        };
        self.of.entry(target).or_default().clone()
    }

    /// The numbers of one component, if anyone came.
    pub(crate) fn known(&self, target: &Target) -> Option<Arc<Comings>> {
        self.of.get(target).map(|found| found.clone())
    }

    /// What came to the components that `of` accepts, by hour: seconds since 1970,
    /// and how many. The hours without any are left out.
    pub(crate) fn by_hour(
        &self,
        period: Period,
        of: impl Fn(&Target) -> bool,
    ) -> BTreeMap<u64, Numbers> {
        let mut hours: BTreeMap<u64, Numbers> = BTreeMap::new();
        for entry in self.of.iter().filter(|entry| of(entry.key())) {
            for book in entry.value().all_books() {
                for (at, hour) in book.hours.range(period.hours()) {
                    hours.entry(at * HOUR).or_default().add(hour.total);
                }
            }
        }
        hours
    }

    pub(crate) fn targets(&self) -> Vec<Target> {
        self.of.iter().map(|entry| entry.key().clone()).collect()
    }
}

impl Comings {
    /// To write in.
    fn free_book(&self) -> MutexGuard<'_, Book> {
        for book in &self.books {
            match book.try_lock() {
                Ok(book) => return book,
                Err(TryLockError::Poisoned(book)) => return book.into_inner(),
                Err(TryLockError::WouldBlock) => {}
            }
        }
        let first = self.books[0].lock();
        first.unwrap_or_else(PoisonError::into_inner)
    }

    /// To read, one after the other.
    fn all_books(&self) -> impl Iterator<Item = MutexGuard<'_, Book>> {
        let books = self.books.iter();
        books.map(|book| book.lock().unwrap_or_else(PoisonError::into_inner))
    }

    /// One more, whatever is decided about it.
    pub(crate) fn came(&self, source: &Source) {
        self.came_at(source.ip, source.place.country, now());
    }

    /// The last one of `source` was refused, or would have been.
    pub(crate) fn refused(&self, source: &Source) {
        self.refused_at(source.ip, source.place.country, now());
    }

    pub(super) fn came_at(&self, ip: IpAddr, country: Option<Code>, at: u64) {
        let one = Numbers {
            came: 1,
            refused: 0,
        };
        self.free_book().add(ip, country, one, at);
    }

    pub(super) fn refused_at(&self, ip: IpAddr, country: Option<Code>, at: u64) {
        let one = Numbers {
            came: 0,
            refused: 1,
        };
        self.free_book().add(ip, country, one, at);
    }

    pub(crate) fn total(&self, period: Period) -> Numbers {
        let mut total = Numbers::default();
        for book in self.all_books() {
            for (_, hour) in book.hours.range(period.hours()) {
                total.add(hour.total);
            }
        }
        total
    }

    /// By country, most first.
    pub(crate) fn by_country(&self, period: Period) -> Vec<(Option<Code>, Numbers)> {
        let mut countries: HashMap<Option<Code>, Numbers> = HashMap::new();
        for book in self.all_books() {
            for (_, hour) in book.hours.range(period.hours()) {
                for (country, numbers) in &hour.countries {
                    countries.entry(*country).or_default().add(*numbers);
                }
            }
        }
        let mut countries: Vec<_> = countries.into_iter().collect();
        countries.sort_by(|a, b| b.1.came.cmp(&a.1.came).then(a.0.cmp(&b.0)));
        countries
    }

    /// The addresses seen in the period, in no order; their numbers are since they
    /// first came.
    pub(crate) fn visitors(&self, period: Period) -> Vec<(IpAddr, Visitor)> {
        let mut visitors: HashMap<IpAddr, Visitor> = HashMap::new();
        for book in self.all_books() {
            for (ip, one) in &book.visitors {
                visitors
                    .entry(*ip)
                    .and_modify(|known| {
                        known.numbers.add(one.numbers);
                        known.first = known.first.min(one.first);
                        known.last = known.last.max(one.last);
                    })
                    .or_insert(*one);
            }
        }
        let hours = period.hours();
        let within = |at: u64| hours.contains(&(at / HOUR));
        visitors.retain(|_, one| within(one.last) || within(one.first));
        for one in visitors.values_mut() {
            // Its arrival may have been forgotten in between.
            one.numbers.came = one.numbers.came.max(one.numbers.refused);
        }
        visitors.into_iter().collect()
    }
}

impl Book {
    fn add(&mut self, ip: IpAddr, country: Option<Code>, numbers: Numbers, at: u64) {
        let is_new_hour = !self.hours.contains_key(&(at / HOUR));
        let hour = self.hours.entry(at / HOUR).or_default();
        hour.total.add(numbers);
        hour.countries.entry(country).or_default().add(numbers);
        if is_new_hour {
            // The time to forget.
            let oldest = at.saturating_sub(REMEMBERED);
            self.hours = self.hours.split_off(&(oldest / HOUR));
            self.visitors.retain(|_, visitor| visitor.last >= oldest);
        }
        if let Some(known) = self.visitors.get_mut(&ip) {
            known.numbers.add(numbers);
            known.last = known.last.max(at);
            return;
        }
        if self.visitors.len() >= MAX_VISITORS {
            self.forget_half();
        }
        let visitor = Visitor {
            country,
            numbers,
            first: at,
            last: at,
        };
        self.visitors.insert(ip, visitor);
    }

    /// The addresses not seen for longest. Many at once: not for every new one.
    fn forget_half(&mut self) {
        let mut last: Vec<u64> = self.visitors.values().map(|one| one.last).collect();
        let half = last.len() / 2;
        let middle = *last.select_nth_unstable(half).1;
        // Of those seen at that very second, only as many as there is room for.
        let later = self.visitors.values().filter(|one| one.last > middle);
        let mut room = half - later.count().min(half);
        self.visitors.retain(|_, one| {
            let stays = one.last > middle || (one.last == middle && room > 0);
            room -= usize::from(stays && one.last == middle);
            stays
        });
    }
}

#[cfg(test)]
mod tests {
    use std::net::Ipv4Addr;

    use super::super::config::Kind;
    use super::*;

    fn ip(number: u32) -> IpAddr {
        Ipv4Addr::from(0x0600_0000 + number).into()
    }

    fn country(text: &str) -> Option<Code> {
        Some(Code::country(text).unwrap())
    }

    /// The start of an hour that is not too long ago.
    fn hour() -> u64 {
        now() / HOUR * HOUR - 3 * HOUR
    }

    fn numbers(came: u64, refused: u64) -> Numbers {
        Numbers { came, refused }
    }

    #[test]
    fn who_comes_is_counted_by_hour_by_country_and_by_address() {
        let traffic = Traffic::default();
        let target = Target::new(Kind::Vhost, "avic");
        let comings = traffic.of(&target);
        let start = hour();
        comings.came_at(ip(1), country("IT"), start + 5);
        comings.came_at(ip(1), country("IT"), start + 9);
        comings.refused_at(ip(1), country("IT"), start + 9);
        comings.came_at(ip(2), country("US"), start + 7);
        comings.came_at(ip(3), None, start + HOUR);
        let all = Period::since(0);
        assert_eq!(comings.total(all), numbers(4, 1));
        let by_hour = traffic.by_hour(all, |on| *on == target);
        let wanted = [(start, numbers(3, 1)), (start + HOUR, numbers(1, 0))];
        assert_eq!(by_hour, BTreeMap::from(wanted));
        assert!(traffic.by_hour(all, |on| *on != target).is_empty());
        assert_eq!(
            comings.by_country(all),
            [
                (country("IT"), numbers(2, 1)),
                (None, numbers(1, 0)),
                (country("US"), numbers(1, 0))
            ]
        );
        let visitors: HashMap<_, _> = comings.visitors(all).into_iter().collect();
        assert_eq!(visitors.len(), 3);
        let first = Visitor {
            country: country("IT"),
            numbers: numbers(2, 1),
            first: start + 5,
            last: start + 9,
        };
        assert_eq!(visitors[&ip(1)], first);
        // From the second hour on.
        let later = Period::since(start + HOUR + 100);
        assert_eq!(comings.total(later), numbers(1, 0));
        assert_eq!(comings.by_country(later), [(None, numbers(1, 0))]);
        assert_eq!(comings.visitors(later).len(), 1);
    }

    #[test]
    fn a_flood_of_addresses_costs_addresses_not_numbers() {
        let comings = Comings::default();
        let start = hour();
        for n in 0..5000 {
            // Some at the same second, some later.
            comings.came_at(ip(n), None, start + u64::from(n / 700));
            assert!(comings.free_book().visitors.len() <= MAX_VISITORS, "{n}");
        }
        let all = Period::since(0);
        assert_eq!(comings.total(all), numbers(5000, 0));
        let visitors = comings.visitors(all);
        assert!(visitors.len() >= MAX_VISITORS / 2, "{}", visitors.len());
        assert!(visitors.iter().any(|(found, _)| *found == ip(4999)));
        assert!(!visitors.iter().any(|(found, _)| *found == ip(0)));
        // All at once is not a reason to remember more.
        let together = Comings::default();
        for n in 0..5000 {
            together.came_at(ip(n), None, start);
            assert!(together.free_book().visitors.len() <= MAX_VISITORS, "{n}");
        }
        assert!(together.visitors(all).len() >= MAX_VISITORS / 2);
        // Forgotten or not, a refusal counts.
        comings.refused_at(ip(0), None, start);
        assert_eq!(comings.total(all), numbers(5000, 1));
    }

    /// Whoever finds a book taken writes in another, and nothing is lost.
    #[test]
    fn those_who_come_together_are_all_counted() {
        let comings = Comings::default();
        let start = hour();
        comings.came_at(ip(1), country("IT"), start + 9);
        let taken: Vec<_> = comings.books[..3]
            .iter()
            .map(|b| b.lock().unwrap())
            .collect();
        comings.came_at(ip(1), country("IT"), start + 5);
        comings.refused_at(ip(1), country("IT"), start + 5);
        drop(taken);
        assert_eq!(comings.books[3].lock().unwrap().visitors.len(), 1);
        let all = Period::since(0);
        assert_eq!(comings.total(all), numbers(2, 1));
        let visitor = Visitor {
            country: country("IT"),
            numbers: numbers(2, 1),
            first: start + 5,
            last: start + 9,
        };
        assert_eq!(comings.visitors(all), [(ip(1), visitor)]);

        let comings = Arc::new(Comings::default());
        let threads: Vec<_> = (0..8)
            .map(|n| {
                let comings = comings.clone();
                std::thread::spawn(move || {
                    for _ in 0..10_000 {
                        comings.came_at(ip(n % 3), None, start);
                    }
                })
            })
            .collect();
        for thread in threads {
            thread.join().unwrap();
        }
        assert_eq!(comings.total(all), numbers(80_000, 0));
        let visitors = comings.visitors(all).into_iter();
        let came: u64 = visitors.map(|(_, one)| one.numbers.came).sum();
        assert_eq!(came, 80_000);
    }

    #[test]
    fn what_is_old_is_forgotten() {
        let comings = Comings::default();
        let start = hour();
        comings.came_at(ip(1), None, start - REMEMBERED - HOUR);
        comings.came_at(ip(2), None, start);
        let all = Period::since(0);
        assert_eq!(comings.total(all), numbers(1, 0));
        assert_eq!(comings.visitors(all).len(), 1);
    }

    #[test]
    fn names_are_limited_too() {
        let traffic = Traffic::default();
        for n in 0..2 * MAX_TARGETS {
            let source = Source {
                ip: ip(1),
                place: Default::default(),
            };
            let target = Target::new(Kind::Secret, &n.to_string());
            traffic.of(&target).came(&source);
        }
        assert_eq!(traffic.targets().len(), MAX_TARGETS + 1);
        let hours = traffic.by_hour(Period::since(0), |_| true);
        let total: u64 = hours.values().map(|numbers| numbers.came).sum();
        assert_eq!(total, 2 * MAX_TARGETS as u64);
        assert!(traffic.known(&Target::new(Kind::Secret, "0")).is_some());
        assert!(traffic.known(&Target::new(Kind::Secret, "999")).is_none());
    }
}
