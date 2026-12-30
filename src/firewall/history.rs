//! A year of days, for each component: how many came and were refused, from which
//! countries, and which rules were met. No addresses and no requests.
//!
//! Nothing is counted for this. When a day is over it is made from what
//! [`Traffic`] and [`Events`] remember of its hours; the day that is going on is made
//! when somebody asks. Days are those of UTC, whatever the clock of the server.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use super::events::{now, Counts, Events, Period, Target, HOUR, OTHERS, REMEMBERED};
use super::geo::Code;
use super::traffic::{Numbers, Traffic};

pub(crate) const DAY: u64 = 24 * HOUR;
/// How many days are kept, with today.
pub(crate) const MAX_DAYS: u64 = 366;
/// Components in a day. Those with least go together, under one name.
const MAX_COMPONENTS: usize = 200;
/// Different rules of a component in a day.
const MAX_RULES: usize = 60;

/// What happened to one component in one day.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Daily {
    pub(crate) target: Target,
    pub(crate) numbers: Numbers,
    pub(crate) met: Counts,
    pub(crate) countries: Vec<(Option<Code>, Numbers)>,
    pub(crate) rules: Vec<(Arc<str>, u64)>,
}

#[derive(Default)]
pub(crate) struct History {
    days: Mutex<Days>,
}

/// Days are numbered from 1970.
#[derive(Clone, Default)]
pub(crate) struct Days {
    /// The days before this one are over and done.
    pub(crate) closed: u64,
    pub(crate) of: BTreeMap<u64, Vec<Daily>>,
}

impl History {
    pub(crate) fn new(days: Days) -> Self {
        History {
            days: Mutex::new(days),
        }
    }

    fn days(&self) -> MutexGuard<'_, Days> {
        self.days.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Put away the days that are over. Returns whether there were any.
    pub(crate) fn close(&self, events: &Events, traffic: &Traffic) -> bool {
        self.close_at(now(), events, traffic)
    }

    fn close_at(&self, now: u64, events: &Events, traffic: &Traffic) -> bool {
        let today = now / DAY;
        // Of an older day some hours are forgotten already.
        let oldest = now.saturating_sub(REMEMBERED).div_ceil(DAY);
        let closed = self.days().closed;
        if closed >= today {
            return false;
        }
        let new: Vec<_> = (closed.max(oldest)..today)
            .map(|day| (day, daily(day, events, traffic)))
            .collect();
        let mut days = self.days();
        days.of
            .extend(new.into_iter().filter(|(_, all)| !all.is_empty()));
        days.closed = today;
        days.of = days.of.split_off(&(today + 1).saturating_sub(MAX_DAYS));
        true
    }

    /// The days that are over.
    pub(crate) fn closed(&self) -> Days {
        self.days().clone()
    }

    /// The last `count` days, with today as it is now.
    pub(crate) fn last(
        &self,
        count: u64,
        events: &Events,
        traffic: &Traffic,
    ) -> BTreeMap<u64, Vec<Daily>> {
        let today = now() / DAY;
        let first = (today + 1).saturating_sub(count.clamp(1, MAX_DAYS));
        let days = self.days();
        let mut wanted: BTreeMap<_, _> = days
            .of
            .range(first..)
            .map(|(d, a)| (*d, a.clone()))
            .collect();
        // Midnight was a moment ago, and nobody has put yesterday away yet.
        let open = days.closed.max(first).max(today.saturating_sub(1))..=today;
        drop(days);
        wanted.extend(open.map(|day| (day, daily(day, events, traffic))));
        wanted.retain(|_, all| !all.is_empty());
        wanted
    }
}

/// A day made from its hours, those with most first.
fn daily(day: u64, events: &Events, traffic: &Traffic) -> Vec<Daily> {
    let period = Period::of_day(day);
    let mut rules: HashMap<Target, HashMap<Arc<str>, u64>> = HashMap::new();
    for row in events.rows(period, |_| true) {
        let of_target = rules.entry(row.attempt.target).or_default();
        *of_target.entry(row.attempt.rule).or_default() += row.count;
    }
    let mut targets = events.targets(period);
    targets.extend(rules.keys().cloned());
    targets.extend(traffic.targets());
    let mut all: Vec<Daily> = targets
        .into_iter()
        .map(|target| {
            let comings = traffic.known(&target);
            let rules = rules.remove(&target).unwrap_or_default();
            let mut daily = Daily {
                numbers: comings
                    .as_ref()
                    .map(|comings| comings.total(period))
                    .unwrap_or_default(),
                countries: comings.map_or_else(Vec::new, |comings| comings.by_country(period)),
                met: events.counts(period, |on| *on == target),
                rules: rules.into_iter().collect(),
                target,
            };
            daily.sort();
            daily
        })
        .filter(|daily| daily.weight() > 0)
        .collect();
    all.sort_by(|a, b| {
        let by_weight = b.weight().cmp(&a.weight());
        let names = (a.target.kind, &a.target.name).cmp(&(b.target.kind, &b.target.name));
        by_weight.then(names)
    });
    for one in all.split_off(all.len().min(MAX_COMPONENTS)) {
        let others = Target::new(one.target.kind, OTHERS);
        match all.iter_mut().find(|daily| daily.target == others) {
            Some(daily) => daily.add(one),
            None => all.push(Daily {
                target: others,
                ..one
            }),
        }
    }
    all
}

impl Daily {
    pub(crate) fn weight(&self) -> u64 {
        self.numbers.came + self.met.total()
    }

    fn sort(&mut self) {
        let by_count = |a: &(Arc<str>, u64), b: &(Arc<str>, u64)| b.1.cmp(&a.1).then(a.0.cmp(&b.0));
        self.rules.sort_by(by_count);
        self.rules.truncate(MAX_RULES);
        self.countries
            .sort_by(|a, b| b.1.came.cmp(&a.1.came).then(a.0.cmp(&b.0)));
    }

    /// The same, of another component or of another day.
    pub(crate) fn add(&mut self, other: Daily) {
        self.numbers.add(other.numbers);
        self.met.add_all(&other.met);
        for (country, numbers) in other.countries {
            match self
                .countries
                .iter_mut()
                .find(|(known, _)| *known == country)
            {
                Some((_, known)) => known.add(numbers),
                None => self.countries.push((country, numbers)),
            }
        }
        for (rule, count) in other.rules {
            match self.rules.iter_mut().find(|(known, _)| *known == rule) {
                Some((_, known)) => *known += count,
                None => self.rules.push((rule, count)),
            }
        }
        self.sort();
    }
}

#[cfg(test)]
mod tests {
    use super::super::config::Kind;
    use super::super::events::{Attempt, Outcome};
    use super::super::policy::Source;
    use super::*;

    fn code(text: &str) -> Option<Code> {
        Some(Code::country(text).unwrap())
    }

    fn vhost(name: &str) -> Target {
        Target::new(Kind::Vhost, name)
    }

    fn attempt(target: &Target, rule: &str) -> Attempt {
        Attempt {
            ip: Some("6.6.6.6".parse().unwrap()),
            country: code("US"),
            target: target.clone(),
            request: "GET /".into(),
            rule: rule.into(),
            outcome: Outcome::Blocked,
        }
    }

    /// Two days ago at noon, yesterday at the last second, and now.
    fn some_days() -> (u64, Events, Traffic) {
        let (events, traffic) = (Events::default(), Traffic::default());
        let today = now() / DAY;
        let avic = vhost("avic");
        let ip = "6.6.6.6".parse().unwrap();
        let noon = (today - 2) * DAY + DAY / 2;
        for at in [noon, noon + 5, noon + HOUR, today * DAY - 1] {
            traffic.of(&avic).came_at(ip, code("US"), at);
        }
        traffic.of(&avic).refused_at(ip, code("US"), noon);
        events.add(attempt(&avic, "deny country:US"), noon, 2);
        events.add(attempt(&avic, "failed login"), noon + HOUR, 1);
        events.add(attempt(&vhost("rd"), "deny any"), today * DAY - 1, 7);
        (today, events, traffic)
    }

    #[test]
    fn a_day_that_is_over_is_put_away_once() {
        let (today, events, traffic) = some_days();
        let history = History::default();
        assert!(history.close(&events, &traffic));
        assert!(!history.close(&events, &traffic), "nothing new");
        let days = history.closed();
        assert_eq!(days.closed, today);
        assert_eq!(
            days.of.keys().copied().collect::<Vec<_>>(),
            [today - 2, today - 1]
        );
        let numbers = Numbers {
            came: 3,
            refused: 1,
        };
        assert_eq!(
            days.of[&(today - 2)],
            [Daily {
                target: vhost("avic"),
                numbers,
                met: Counts {
                    blocked: 3,
                    ..Counts::default()
                },
                countries: vec![(code("US"), numbers)],
                rules: vec![("deny country:US".into(), 2), ("failed login".into(), 1)],
            }]
        );
        let names: Vec<_> = days.of[&(today - 1)]
            .iter()
            .map(|one| &*one.target.name)
            .collect();
        assert_eq!(names, ["rd", "avic"], "most first");
        // What comes later does not change what was put away.
        traffic
            .of(&vhost("avic"))
            .came_at("1.1.1.1".parse().unwrap(), None, (today - 2) * DAY);
        history.close(&events, &traffic);
        assert_eq!(history.closed().of[&(today - 2)][0].numbers, numbers);
    }

    #[test]
    fn today_is_as_it_is_now() {
        let (today, events, traffic) = some_days();
        let history = History::default();
        history.close(&events, &traffic);
        assert_eq!(history.last(3, &events, &traffic).len(), 2);
        let source = Source {
            ip: "1.1.1.1".parse().unwrap(),
            place: Default::default(),
        };
        traffic.of(&vhost("avic")).came(&source);
        let last = history.last(3, &events, &traffic);
        assert_eq!(last.len(), 3);
        assert_eq!(last[&today][0].numbers.came, 1);
        assert_eq!(history.last(1, &events, &traffic).len(), 1);
        // Yesterday counts also before it is put away.
        let late = History::new(Days {
            closed: today - 1,
            of: BTreeMap::new(),
        });
        let last = late.last(2, &events, &traffic);
        assert_eq!(last.keys().copied().collect::<Vec<_>>(), [today - 1, today]);
    }

    #[test]
    fn a_year_is_kept_and_no_more() {
        let (events, traffic) = (Events::default(), Traffic::default());
        let today = now() / DAY;
        let one = Daily {
            target: vhost("avic"),
            numbers: Numbers {
                came: 1,
                refused: 0,
            },
            met: Counts::default(),
            countries: Vec::new(),
            rules: Vec::new(),
        };
        let of = (today - 500..today).map(|day| (day, vec![one.clone()]));
        let history = History::new(Days {
            closed: today - 1,
            of: of.collect(),
        });
        // A day that nobody came leaves nothing, and the old ones go.
        history.close(&events, &traffic);
        let days = history.closed().of;
        assert_eq!(days.len() as u64, MAX_DAYS - 1);
        assert_eq!(
            history.last(u64::MAX, &events, &traffic).len() as u64,
            MAX_DAYS - 1
        );
        assert_eq!(history.last(30, &events, &traffic).len(), 29);
    }

    /// The server was off, or its clock was not set yet.
    #[test]
    fn a_day_is_not_made_up() {
        let (today, events, traffic) = some_days();
        let history = History::default();
        // Ten days later only whole days are taken, and there are none left.
        assert!(history.close_at((today + 10) * DAY + 5, &events, &traffic));
        assert!(history.closed().of.is_empty());
        // The clock goes back: what is known stays.
        let ahead = history.closed().closed;
        assert!(!history.close_at(5, &events, &traffic));
        assert_eq!(history.closed().closed, ahead);
    }

    #[test]
    fn many_names_are_put_together() {
        let (events, traffic) = (Events::default(), Traffic::default());
        let yesterday = now() / DAY - 1;
        for n in 0..MAX_COMPONENTS as u64 + 50 {
            let target = Target::new(Kind::Secret, &format!("s{n}"));
            events.add(attempt(&target, "deny any"), yesterday * DAY + 9, n + 1);
        }
        let all = daily(yesterday, &events, &traffic);
        assert_eq!(all.len(), MAX_COMPONENTS + 1);
        let last = &all[MAX_COMPONENTS];
        assert_eq!(&*last.target.name, OTHERS);
        assert_eq!(last.met.blocked, (1..=50).sum::<u64>());
        assert_eq!(last.rules, [("deny any".into(), (1..=50).sum::<u64>())]);
    }
}
