//! What the firewall refused, or would have: for the dashboard, and for a log
//! file that brings it back after a restart.
//!
//! Attempts that differ in nothing are one row with a count, for an hour at
//! most. Rows are limited, in total and for each address: past the limits an
//! attack loses detail here, never its numbers.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::File;
use std::io::{self, BufRead, BufReader};
use std::net::IpAddr;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

use super::config::Kind;
use super::geo::Code;
use crate::weblog::RotatingFileWriter;

pub(super) const HOUR: u64 = 3600;
/// How long an attempt is remembered.
pub(crate) const REMEMBERED: u64 = 7 * 24 * HOUR;
const MAX_ROWS: usize = 5000;
/// Rows of one address in one hour.
const MAX_ROWS_PER_IP: u32 = 200;
/// Names counted apart in one hour. Some are chosen by who asks for them.
pub(super) const MAX_TARGETS: usize = 500;
/// What stands for everything past a limit.
pub(super) const OTHERS: &str = "…";
/// Longest text taken from a request: attacks are long, and what they want is
/// often at the end.
const MAX_TEXT: usize = 400;

const LOG_NAME: &str = "firewall.log";
const LOG_FILES: usize = 5;
const LOG_SIZE: u64 = 20 * 1024 * 1024;
/// Lines written at a time: a flood waits its turn in memory, already grouped.
const MAX_LINES: usize = 500;
pub(crate) const LOG_INTERVAL: Duration = Duration::from_secs(5);

/// Whole hours. Some numbers are only known by the hour: if others were to the
/// second, the two would not add up.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Period {
    /// Hours since 1970; the last one is not part of it.
    first: u64,
    end: u64,
}

impl Period {
    /// From the hour that a time is in, in seconds since 1970.
    pub(crate) fn since(seconds: u64) -> Self {
        Period {
            first: seconds / HOUR,
            end: u64::MAX,
        }
    }

    /// A day of UTC, by its number since 1970.
    pub(crate) fn of_day(day: u64) -> Self {
        Period {
            first: day * 24,
            end: (day + 1) * 24,
        }
    }

    /// Up to a time, when it is not up to now.
    pub(crate) fn until(self, seconds: Option<u64>) -> Self {
        Period {
            end: seconds.map_or(self.end, |seconds| seconds.div_ceil(HOUR)),
            ..self
        }
    }

    pub(crate) fn hours(&self) -> std::ops::Range<u64> {
        self.first..self.end.max(self.first)
    }

    /// When it starts, in seconds since 1970.
    pub(crate) fn start(&self) -> u64 {
        self.first * HOUR
    }
}

impl From<u64> for Period {
    fn from(since: u64) -> Self {
        Period::since(since)
    }
}

/// What someone tried to enter.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub(crate) struct Target {
    pub(crate) kind: Kind,
    /// Empty when there is only one of the kind.
    pub(crate) name: Arc<str>,
}

impl Target {
    pub(crate) fn new(kind: Kind, name: &str) -> Self {
        Target {
            kind,
            name: name.into(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum Outcome {
    Blocked,
    /// Let in by `mode: monitor` alone.
    WouldBlock,
    /// Let in: the rule is in `count`.
    Counted,
    /// It was open, and new rules no longer allow it.
    Closed,
}

/// How many attempts had each outcome.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Counts {
    pub(crate) blocked: u64,
    pub(crate) would_block: u64,
    pub(crate) counted: u64,
    pub(crate) closed: u64,
}

impl Counts {
    pub(crate) fn total(&self) -> u64 {
        self.blocked + self.would_block + self.counted + self.closed
    }

    pub(crate) fn add(&mut self, outcome: Outcome, count: u64) {
        *match outcome {
            Outcome::Blocked => &mut self.blocked,
            Outcome::WouldBlock => &mut self.would_block,
            Outcome::Counted => &mut self.counted,
            Outcome::Closed => &mut self.closed,
        } += count;
    }

    pub(crate) fn add_all(&mut self, other: &Counts) {
        self.blocked += other.blocked;
        self.would_block += other.would_block;
        self.counted += other.counted;
        self.closed += other.closed;
    }
}

/// One attempt. Two that are equal are the same row.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub(crate) struct Attempt {
    /// `None` for the ones of many addresses together.
    pub(crate) ip: Option<IpAddr>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) country: Option<Code>,
    #[serde(flatten)]
    pub(crate) target: Target,
    /// `GET /admin`, or what else is known of what was asked.
    #[serde(default, skip_serializing_if = "str::is_empty")]
    pub(crate) request: Arc<str>,
    pub(crate) rule: Arc<str>,
    pub(crate) outcome: Outcome,
}

#[derive(Clone, Copy, Debug)]
struct Seen {
    first: u64,
    last: u64,
    count: u64,
    /// Not in the log file yet.
    unsaved: u64,
}

/// A line of the log file: so many more of one attempt.
#[derive(Serialize, Deserialize)]
struct Line {
    #[serde(with = "time::serde::rfc3339")]
    time: OffsetDateTime,
    #[serde(flatten)]
    attempt: Attempt,
    count: u64,
}

/// A row as it is shown, its hours together.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct Row {
    #[serde(flatten)]
    pub(crate) attempt: Attempt,
    /// Seconds since 1970.
    pub(crate) first: u64,
    pub(crate) last: u64,
    pub(crate) count: u64,
}

#[derive(Default)]
struct Hour {
    rows: HashMap<Attempt, Seen>,
    rows_of_ip: HashMap<IpAddr, u32>,
    targets: HashMap<Target, Counts>,
    countries: HashMap<Option<Code>, u64>,
}

/// Everything remembered, by hours since 1970.
#[derive(Default)]
struct Book {
    hours: BTreeMap<u64, Hour>,
    rows: usize,
}

impl Book {
    fn add(&mut self, attempt: Attempt, at: u64, count: u64, saved: bool) {
        let now = at / HOUR;
        self.forget_before(at.saturating_sub(REMEMBERED) / HOUR);
        let hour = self.hours.entry(now).or_default();

        *hour.countries.entry(attempt.country).or_default() += count;
        let room = hour.targets.len() < MAX_TARGETS || hour.targets.contains_key(&attempt.target);
        let target = if room {
            attempt.target.clone()
        } else {
            Target::new(attempt.target.kind, OTHERS)
        };
        let counts = hour.targets.entry(target).or_default();
        counts.add(attempt.outcome, count);

        let attempt = if hour.rows.contains_key(&attempt) {
            attempt
        } else {
            self.within_limits(attempt, now)
        };
        let hour = self.hours.entry(now).or_default();
        let seen = hour.rows.entry(attempt).or_insert_with_key(|attempt| {
            self.rows += 1;
            if let Some(ip) = attempt.ip {
                *hour.rows_of_ip.entry(ip).or_default() += 1;
            }
            Seen {
                first: at,
                last: at,
                count: 0,
                unsaved: 0,
            }
        });
        seen.first = seen.first.min(at);
        seen.last = seen.last.max(at);
        seen.count += count;
        if !saved {
            seen.unsaved += count;
        }
    }

    /// The row a new attempt goes to: its own while there is room.
    fn within_limits(&mut self, mut attempt: Attempt, now: u64) -> Attempt {
        let hour = &self.hours[&now];
        let of_ip = attempt.ip.and_then(|ip| hour.rows_of_ip.get(&ip));
        if of_ip.is_some_and(|rows| *rows >= MAX_ROWS_PER_IP) {
            attempt.request = OTHERS.into();
        }
        while self.rows >= MAX_ROWS {
            let mut hours = self.hours.iter_mut();
            match hours.find(|(_, hour)| !hour.rows.is_empty()) {
                // Its counts stay.
                Some((at, hour)) if *at < now => {
                    self.rows -= hour.rows.len();
                    hour.rows = HashMap::new();
                    hour.rows_of_ip = HashMap::new();
                }
                // They are all of this hour: a flood of addresses.
                _ => {
                    attempt.ip = None;
                    attempt.country = None;
                    attempt.request = OTHERS.into();
                    attempt.target.name = OTHERS.into();
                    break;
                }
            }
        }
        attempt
    }

    fn forget_before(&mut self, hour: u64) {
        while let Some(first) = self.hours.first_entry().filter(|first| *first.key() < hour) {
            self.rows -= first.remove().rows.len();
        }
    }
}

/// The events of a server.
#[derive(Default)]
pub(crate) struct Events {
    book: Mutex<Book>,
}

impl Events {
    #[cfg(test)]
    pub(super) fn add(&self, attempt: Attempt, at: u64, count: u64) {
        self.book().add(attempt, at, count, false);
    }

    fn book(&self) -> MutexGuard<'_, Book> {
        // Counters stay usable whatever happened to who held the lock.
        self.book.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn record(&self, attempt: Attempt) {
        self.book().add(attempt, now(), 1, false);
    }

    /// Rows of a period, latest first.
    pub(crate) fn rows(
        &self,
        period: impl Into<Period>,
        wanted: impl Fn(&Attempt) -> bool,
    ) -> Vec<Row> {
        let mut rows: HashMap<Attempt, Row> = HashMap::new();
        for (_, hour) in self.book().hours.range(period.into().hours()) {
            for (attempt, seen) in &hour.rows {
                if !wanted(attempt) {
                    continue;
                }
                rows.entry(attempt.clone())
                    .and_modify(|row| {
                        row.first = row.first.min(seen.first);
                        row.last = row.last.max(seen.last);
                        row.count += seen.count;
                    })
                    .or_insert_with(|| Row {
                        attempt: attempt.clone(),
                        first: seen.first,
                        last: seen.last,
                        count: seen.count,
                    });
            }
        }
        let mut rows: Vec<Row> = rows.into_values().collect();
        // To the last detail: pages are parts of one order.
        rows.sort_by(|a, b| {
            let by_time = b.last.cmp(&a.last).then_with(|| b.first.cmp(&a.first));
            let by_count = by_time.then_with(|| b.count.cmp(&a.count));
            let (one, other) = (&a.attempt, &b.attempt);
            by_count
                .then_with(|| one.ip.cmp(&other.ip))
                .then_with(|| one.request.cmp(&other.request))
                .then_with(|| one.rule.cmp(&other.rule))
                .then_with(|| one.target.name.cmp(&other.target.name))
        });
        rows
    }

    /// How many attempts of each outcome.
    pub(crate) fn counts(&self, period: impl Into<Period>, of: impl Fn(&Target) -> bool) -> Counts {
        let mut total = Counts::default();
        for (_, hour) in self.book().hours.range(period.into().hours()) {
            for (_, counts) in hour.targets.iter().filter(|(target, _)| of(target)) {
                total.add_all(counts);
            }
        }
        total
    }

    /// [`Events::counts`] hour by hour, the hours without any left out.
    pub(crate) fn by_hour(&self, period: impl Into<Period>) -> Vec<(u64, Counts)> {
        self.by_hour_of(period.into(), |_| true)
    }

    /// The same, of some targets.
    pub(crate) fn by_hour_of(
        &self,
        period: Period,
        of: impl Fn(&Target) -> bool,
    ) -> Vec<(u64, Counts)> {
        let book = self.book();
        let hours = book.hours.range(period.hours());
        hours
            .map(|(hour, data)| {
                let mut total = Counts::default();
                for (_, counts) in data.targets.iter().filter(|(target, _)| of(target)) {
                    total.add_all(counts);
                }
                (hour * HOUR, total)
            })
            .filter(|(_, total)| *total != Counts::default())
            .collect()
    }

    /// Everything that someone tried to enter.
    pub(crate) fn targets(&self, period: Period) -> HashSet<Target> {
        let book = self.book();
        let hours = book.hours.range(period.hours());
        hours
            .flat_map(|(_, hour)| hour.targets.keys().cloned())
            .collect()
    }

    /// Attempts by country, most first.
    pub(crate) fn by_country(&self, period: impl Into<Period>) -> Vec<(Option<Code>, u64)> {
        let mut countries: HashMap<Option<Code>, u64> = HashMap::new();
        for (_, hour) in self.book().hours.range(period.into().hours()) {
            for (country, count) in &hour.countries {
                *countries.entry(*country).or_default() += count;
            }
        }
        let mut countries: Vec<_> = countries.into_iter().collect();
        countries.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        countries
    }

    /// Take what the log file does not have yet, at most [`MAX_LINES`].
    fn unsaved(&self) -> Vec<Line> {
        let mut lines = Vec::new();
        for hour in self.book().hours.values_mut() {
            for (attempt, seen) in hour.rows.iter_mut().filter(|(_, seen)| seen.unsaved > 0) {
                if lines.len() == MAX_LINES {
                    return lines;
                }
                lines.push(Line {
                    time: OffsetDateTime::from_unix_timestamp(seen.last as i64)
                        .unwrap_or(OffsetDateTime::UNIX_EPOCH),
                    attempt: attempt.clone(),
                    count: std::mem::take(&mut seen.unsaved),
                });
            }
        }
        lines
    }
}

/// Seconds since 1970.
pub(crate) fn now() -> u64 {
    let since = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH);
    since.map_or(0, |since| since.as_secs())
}

/// Text from a request made fit to be stored and shown: printable, not endless.
pub(crate) fn printable(text: &[u8]) -> String {
    let mut out = String::new();
    for c in String::from_utf8_lossy(text).chars().take(MAX_TEXT + 1) {
        out.push(if c.is_control() || is_unseen(c) {
            '\u{fffd}'
        } else {
            c
        });
    }
    if out.chars().count() > MAX_TEXT {
        out.pop();
        out.push_str(OTHERS);
    }
    out
}

/// Characters without a shape: the ones that turn the direction of a text make
/// it look like another.
fn is_unseen(c: char) -> bool {
    matches!(c, '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}')
}

// ─── The log file ────────────────────────────────────────────────────────────

/// `firewall.log` in a directory: one JSON object a line, five files of 20 MB.
pub(crate) struct Log {
    writer: RotatingFileWriter,
}

impl Log {
    /// Open the log and give `events` what it says of the last days.
    pub(crate) fn open(dir: &Path, events: &Events) -> io::Result<Self> {
        let path = dir.join(LOG_NAME);
        let writer = RotatingFileWriter::new(path.clone(), LOG_FILES, LOG_SIZE)?;
        let older = (1..LOG_FILES).rev();
        let files = older
            .map(|n| path.with_extension(format!("log.{n}")))
            .chain([path.clone()]);
        let since = now().saturating_sub(REMEMBERED);
        for file in files {
            match File::open(&file) {
                Ok(file) => read_back(BufReader::new(file), since, events),
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(err) => return Err(err),
            }
        }
        Ok(Log { writer })
    }

    /// Write what is new.
    pub(crate) fn save(&mut self, events: &Events) -> io::Result<()> {
        let lines = events.unsaved();
        if lines.is_empty() {
            return Ok(());
        }
        for line in &lines {
            self.writer.write_line(&serde_json::to_vec(line)?)?;
        }
        self.writer.flush()
    }
}

/// A line that cannot be read (cut by a crash, written by hand) is skipped.
fn read_back(mut file: impl BufRead, since: u64, events: &Events) {
    let mut bytes = Vec::new();
    while matches!(file.read_until(b'\n', &mut bytes), Ok(read) if read > 0) {
        if let Ok(line) = serde_json::from_slice::<Line>(&bytes) {
            let at = line.time.unix_timestamp().max(0) as u64;
            if at >= since && at <= now() {
                events.book().add(line.attempt, at, line.count, true);
            }
        }
        bytes.clear();
    }
}

#[cfg(test)]
mod tests {
    use time::format_description::well_known::Rfc3339;

    use super::*;

    /// The start of an hour that is not too long ago.
    fn hour() -> u64 {
        now() / HOUR * HOUR - 2 * HOUR
    }

    fn attempt(ip: &str, request: &str) -> Attempt {
        Attempt {
            ip: Some(ip.parse().unwrap()),
            country: Some(Code::country("FR").unwrap()),
            target: Target::new(Kind::Vhost, "avic"),
            request: request.into(),
            rule: "not in allow".into(),
            outcome: Outcome::Blocked,
        }
    }

    fn everything(events: &Events) -> Vec<Row> {
        events.rows(0, |_| true)
    }

    fn total(events: &Events) -> u64 {
        events.counts(0, |_| true).blocked
    }

    #[test]
    fn equal_attempts_are_one_row_also_across_hours() {
        let events = Events::default();
        let start = hour();
        events.add(attempt("1.1.1.1", "GET /"), start + 5, 1);
        events.add(attempt("1.1.1.1", "GET /"), start + 9, 1);
        events.add(attempt("1.1.1.1", "GET /"), start + HOUR + 1, 3);
        events.add(attempt("1.1.1.1", "GET /x"), start + 7, 1);
        let rows = everything(&events);
        assert_eq!(rows.len(), 2);
        // The latest first.
        assert_eq!(&*rows[0].attempt.request, "GET /");
        assert_eq!(
            (rows[0].first, rows[0].last, rows[0].count),
            (start + 5, start + HOUR + 1, 5)
        );
        assert_eq!((rows[1].first, rows[1].count), (start + 7, 1));
        // From the second hour on only what happened then.
        let later = events.rows(start + HOUR, |_| true);
        assert_eq!((later.len(), later[0].count), (1, 3));
        assert_eq!(events.counts(start + HOUR, |_| true).blocked, 3);
        assert_eq!(
            events.by_hour(0),
            [
                (
                    start,
                    Counts {
                        blocked: 3,
                        ..Counts::default()
                    }
                ),
                (
                    start + HOUR,
                    Counts {
                        blocked: 3,
                        ..Counts::default()
                    }
                ),
            ]
        );
    }

    #[test]
    fn everything_that_differs_is_kept_apart() {
        let events = Events::default();
        let base = attempt("1.1.1.1", "GET /");
        let mut others = vec![base.clone()];
        others.extend([
            Attempt {
                ip: Some("1.1.1.2".parse().unwrap()),
                ..base.clone()
            },
            Attempt {
                rule: "deny any".into(),
                ..base.clone()
            },
            Attempt {
                outcome: Outcome::WouldBlock,
                ..base.clone()
            },
            Attempt {
                outcome: Outcome::Counted,
                ..base.clone()
            },
            Attempt {
                outcome: Outcome::Closed,
                ..base.clone()
            },
            Attempt {
                target: Target::new(Kind::Port, "avic"),
                ..base.clone()
            },
            Attempt {
                target: Target::new(Kind::Vhost, "rd"),
                ..base.clone()
            },
        ]);
        for attempt in &others {
            events.add(attempt.clone(), hour(), 1);
        }
        assert_eq!(everything(&events).len(), others.len());
        assert_eq!(
            events.counts(0, |_| true),
            Counts {
                blocked: 5,
                would_block: 1,
                counted: 1,
                closed: 1
            }
        );
        let avic = Target::new(Kind::Vhost, "avic");
        assert_eq!(events.counts(0, |target| *target == avic).blocked, 3);
        assert_eq!(events.rows(0, |a| a.outcome == Outcome::Closed).len(), 1);
    }

    #[test]
    fn countries_are_counted_apart_from_the_rows() {
        let events = Events::default();
        events.add(attempt("1.1.1.1", "GET /"), hour(), 2);
        events.add(attempt("1.1.1.2", "GET /"), hour() + HOUR, 1);
        let unknown = Attempt {
            country: None,
            ..attempt("10.0.0.1", "GET /")
        };
        events.add(unknown, hour(), 1);
        let france = Some(Code::country("FR").unwrap());
        assert_eq!(events.by_country(0), [(france, 3), (None, 1)]);
        assert_eq!(events.by_country(hour() + HOUR), [(france, 1)]);
    }

    /// One address asking for a different path every time.
    #[test]
    fn a_scan_of_paths_keeps_its_count_and_not_its_paths() {
        let events = Events::default();
        for n in 0..3000 {
            events.add(attempt("1.1.1.1", &format!("GET /{n}")), hour(), 1);
        }
        let rows = everything(&events);
        assert_eq!(rows.len(), MAX_ROWS_PER_IP as usize + 1);
        assert_eq!(rows.iter().map(|row| row.count).sum::<u64>(), 3000);
        assert_eq!(rows[0].count, 3000 - u64::from(MAX_ROWS_PER_IP));
        assert_eq!(&*rows[0].attempt.request, OTHERS);
        assert_eq!(total(&events), 3000);
        // Another address still has its own rows.
        events.add(attempt("1.1.1.2", "GET /a"), hour(), 1);
        assert_eq!(everything(&events).len(), rows.len() + 1);
    }

    /// Many addresses, once each.
    #[test]
    fn a_flood_of_addresses_keeps_its_count_and_not_its_addresses() {
        let events = Events::default();
        // An hour before, which gives up its rows first.
        events.add(attempt("9.9.9.9", "GET /"), hour(), 7);
        let start = hour() + HOUR;
        let flood = MAX_ROWS as u64 * 3;
        for n in 0..flood {
            let ip = std::net::Ipv4Addr::from_bits(n as u32).to_string();
            events.add(attempt(&ip, "GET /"), start, 1);
        }
        let rows = everything(&events);
        assert!(rows.len() <= MAX_ROWS + 1, "{}", rows.len());
        assert_eq!(rows.iter().map(|row| row.count).sum::<u64>(), flood);
        assert!(rows
            .iter()
            .all(|row| row.attempt.ip != "9.9.9.9".parse().ok()));
        assert_eq!(total(&events), flood + 7);
        let together = rows.iter().find(|row| row.attempt.ip.is_none()).unwrap();
        assert_eq!(together.count, flood - MAX_ROWS as u64);
        assert_eq!(together.attempt.target.kind, Kind::Vhost);
        // The next hour has room again.
        events.add(attempt("8.8.8.8", "GET /"), start + HOUR, 1);
        let rows = events.rows(start + HOUR, |_| true);
        assert_eq!(rows[0].attempt.ip, "8.8.8.8".parse().ok());
    }

    #[test]
    fn made_up_names_do_not_fill_the_memory() {
        let events = Events::default();
        for n in 0..2000 {
            let target = Target::new(Kind::Secret, &format!("guess-{n}"));
            events.add(
                Attempt {
                    target,
                    ..attempt("1.1.1.1", "")
                },
                hour(),
                1,
            );
        }
        let book = events.book();
        let hour = book.hours.values().next().unwrap();
        assert_eq!(hour.targets.len(), MAX_TARGETS + 1);
        assert_eq!(
            hour.targets[&Target::new(Kind::Secret, OTHERS)].blocked,
            1500
        );
        drop(book);
        assert_eq!(total(&events), 2000);
    }

    #[test]
    fn a_week_later_it_is_forgotten() {
        let events = Events::default();
        let start = hour();
        events.add(attempt("1.1.1.1", "GET /"), start, 1);
        events.add(attempt("1.1.1.1", "GET /"), start + REMEMBERED, 1);
        assert_eq!(total(&events), 2);
        events.add(attempt("1.1.1.1", "GET /"), start + REMEMBERED + HOUR, 1);
        assert_eq!(total(&events), 2);
        assert_eq!(events.book().rows, 2);
    }

    /// The limits hold and the totals are exact whatever comes in.
    #[test]
    fn counts_are_never_lost() {
        let mut random = fastrand::Rng::with_seed(0xe7e);
        let events = Events::default();
        let mut expected = 0;
        let start = hour() - 20 * HOUR;
        for step in 0..40_000 {
            let ip = std::net::Ipv4Addr::from_bits(random.u32(..3000)).to_string();
            let request = format!("GET /{}", random.u32(..40));
            let count = random.u64(1..4);
            events.add(attempt(&ip, &request), start + step / 2, count);
            expected += count;
            let book = events.book();
            assert!(book.rows <= MAX_ROWS + 8);
            if step % 1000 == 0 {
                let rows: usize = book.hours.values().map(|hour| hour.rows.len()).sum();
                assert_eq!(book.rows, rows);
            }
        }
        assert_eq!(total(&events), expected);
    }

    #[test]
    fn text_from_outside_is_made_harmless() {
        assert_eq!(
            printable(b"GET /a\r\nX: 1\x1b[31m"),
            "GET /a\u{fffd}\u{fffd}X: 1\u{fffd}[31m"
        );
        assert_eq!(printable("GET /citt\u{e0}".as_bytes()), "GET /citt\u{e0}");
        assert_eq!(printable(b"\xff"), "\u{fffd}");
        let turned = printable("GET /\u{202e}nimda\u{200b}".as_bytes());
        assert_eq!(turned, "GET /\u{fffd}nimda\u{fffd}");
        let long = printable(&[b'a'; 5000]);
        assert_eq!(long.chars().count(), MAX_TEXT + 1);
        assert!(long.ends_with(OTHERS));
        assert_eq!(printable(&[b'a'; MAX_TEXT]).len(), MAX_TEXT);
    }

    // ─── The log file ────────────────────────────────────────────────────────

    fn lines(dir: &Path) -> Vec<serde_json::Value> {
        let text = std::fs::read_to_string(dir.join(LOG_NAME)).unwrap();
        text.lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    #[test]
    fn the_log_brings_everything_back() {
        let dir = tempfile::tempdir().unwrap();
        let events = Events::default();
        let mut log = Log::open(dir.path(), &events).unwrap();
        log.save(&events).unwrap();
        events.add(attempt("1.1.1.1", "GET /"), hour() + 5, 2);
        let six = Attempt {
            country: None,
            target: Target::new(Kind::Control, ""),
            request: "".into(),
            outcome: Outcome::WouldBlock,
            ..attempt("2001:db8::1", "")
        };
        events.add(six, hour() + 6, 1);
        log.save(&events).unwrap();
        // More of the first one: only the difference is written.
        events.add(attempt("1.1.1.1", "GET /"), hour() + 8, 1);
        log.save(&events).unwrap();
        log.save(&events).unwrap();

        let mut written = lines(dir.path());
        assert_eq!(written.len(), 3);
        assert_eq!(written[2]["count"], 1);
        written.sort_by_key(|line| line["ip"].as_str().map(str::len));
        let first = written.iter().find(|line| line["count"] == 2).unwrap();
        let time = OffsetDateTime::from_unix_timestamp(hour() as i64 + 5).unwrap();
        assert_eq!(
            *first,
            serde_json::json!({
                "time": time.format(&Rfc3339).unwrap(),
                "ip": "1.1.1.1",
                "country": "FR",
                "kind": "vhost",
                "name": "avic",
                "request": "GET /",
                "rule": "not in allow",
                "outcome": "blocked",
                "count": 2,
            })
        );

        let back = Events::default();
        let mut log = Log::open(dir.path(), &back).unwrap();
        let (mut now, mut before) = (everything(&back), everything(&events));
        for rows in [&mut now, &mut before] {
            rows.sort_by_key(|row| row.last);
            // The log knows when a line was written, not every single moment.
            rows.iter_mut()
                .for_each(|row| row.first = row.first.min(hour() + 5));
        }
        assert_eq!(now, before);
        assert_eq!(back.counts(0, |_| true), events.counts(0, |_| true));
        assert_eq!(back.by_country(0), events.by_country(0));
        // What came from the file does not go back into it.
        log.save(&back).unwrap();
        assert_eq!(lines(dir.path()).len(), 3);
    }

    #[test]
    fn a_damaged_log_gives_what_it_can() {
        let dir = tempfile::tempdir().unwrap();
        let line = |ip: &str, at: u64| {
            serde_json::to_string(&Line {
                time: OffsetDateTime::from_unix_timestamp(at as i64).unwrap(),
                attempt: attempt(ip, "GET /"),
                count: 1,
            })
            .unwrap()
        };
        let old = line("3.3.3.3", now() - REMEMBERED - HOUR);
        let future = line("4.4.4.4", now() + 10 * HOUR);
        let good = line("1.1.1.1", hour());
        let mut bytes = format!("{good}\n\nnot json\n{{}}\n{old}\n{future}\n").into_bytes();
        bytes.extend_from_slice(b"\xff\xfe\0\n");
        bytes.extend_from_slice(good.replace("1.1.1.1", "2.2.2.2").as_bytes());
        bytes.push(b'\n');
        // Cut by a crash.
        bytes.extend_from_slice(&good.as_bytes()[..40]);
        std::fs::write(dir.path().join(LOG_NAME), bytes).unwrap();
        // A rotated file is read too.
        std::fs::write(dir.path().join("firewall.log.4"), line("5.5.5.5", hour())).unwrap();
        let events = Events::default();
        Log::open(dir.path(), &events).unwrap();
        let mut ips: Vec<_> = everything(&events)
            .into_iter()
            .map(|row| row.attempt.ip.unwrap().to_string())
            .collect();
        ips.sort();
        assert_eq!(ips, ["1.1.1.1", "2.2.2.2", "5.5.5.5"]);
    }

    /// A flood is written a little at a time, and nothing is lost by it.
    #[test]
    fn the_log_of_a_flood_grows_slowly() {
        let dir = tempfile::tempdir().unwrap();
        let events = Events::default();
        let mut log = Log::open(dir.path(), &events).unwrap();
        for n in 0..1200u32 {
            let ip = std::net::Ipv4Addr::from_bits(n).to_string();
            events.add(attempt(&ip, "GET /"), hour(), 1);
        }
        for expected in [500, 1000, 1200, 1200] {
            log.save(&events).unwrap();
            assert_eq!(lines(dir.path()).len(), expected);
        }
    }

    #[test]
    fn a_log_that_cannot_be_written_is_an_error_at_once() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("file"), "").unwrap();
        assert!(Log::open(&dir.path().join("file"), &Events::default()).is_err());
    }
}
