//! The last 24 hours of the server, a quarter of an hour at a time: what the
//! charts of the Metrics page are made of.
//!
//! With `--firewall-log` they are also kept in `last-day.json`, in that directory,
//! so that a restart does not empty the charts.

use std::collections::VecDeque;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use anyhow::Result;
use serde::{Deserialize, Serialize};
use tracing::warn;

const FILE: &str = "last-day.json";
/// Of the file. One with another number is not read.
const VERSION: u32 = 1;
const QUARTER: u64 = 15 * 60;
const DAY: u64 = 24 * 60 * 60;

/// What happened in one quarter of an hour. A quarter that is missing is one in
/// which the server was not running.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Quarter {
    /// When it began, in seconds since 1970: always a whole quarter.
    pub at: u64,
    /// Bytes sent to visitors.
    pub tx_bytes: u64,
    /// Bytes received from visitors.
    pub rx_bytes: u64,
    /// The most connections that were open together.
    pub most_connections: u64,
}

#[derive(Serialize, Deserialize)]
struct Saved {
    version: u32,
    quarters: VecDeque<Quarter>,
}

/// The quarters of the last day, the oldest first.
#[derive(Debug, Default)]
pub(crate) struct LastDay {
    quarters: Mutex<VecDeque<Quarter>>,
    /// Where they are kept, if they are.
    dir: OnceLock<PathBuf>,
}

impl LastDay {
    /// Take note of what happened a moment ago.
    pub(crate) fn add(&self, now: u64, tx_bytes: u64, rx_bytes: u64, connections: u64) {
        let mut quarters = self.quarters.lock().unwrap();
        let at = now - now % QUARTER;
        // With a clock that went back, the last quarter goes on.
        if quarters.back().is_none_or(|last| last.at < at) {
            quarters.push_back(Quarter {
                at,
                ..Quarter::default()
            });
        }
        if let Some(last) = quarters.back_mut() {
            last.tx_bytes += tx_bytes;
            last.rx_bytes += rx_bytes;
            last.most_connections = last.most_connections.max(connections);
        }
        forget_old(&mut quarters, now);
    }

    pub(crate) fn quarters(&self) -> Vec<Quarter> {
        let quarters = self.quarters.lock().unwrap();
        quarters.iter().copied().collect()
    }

    /// Keep them in `dir`, and go on from what another server wrote there.
    pub(crate) fn keep_in(&self, dir: &Path, now: u64) {
        let _ = self.dir.set(dir.to_path_buf());
        let file = file_in(dir);
        let saved: Result<Saved> = match std::fs::read(&file) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(Into::into),
            Err(err) if err.kind() == io::ErrorKind::NotFound => return,
            Err(err) => Err(err.into()),
        };
        let mut quarters = match saved {
            Ok(saved) if saved.version == VERSION => saved.quarters,
            Ok(_) => return,
            Err(err) => {
                warn!(file = %file.display(), %err, "the charts of the last day start again");
                return;
            }
        };
        quarters.retain(|quarter| quarter.at <= now && quarter.at % QUARTER == 0);
        quarters.make_contiguous().sort_by_key(|quarter| quarter.at);
        forget_old(&mut quarters, now);
        *self.quarters.lock().unwrap() = quarters;
    }

    /// Write them, if they are kept.
    pub(crate) fn save(&self) {
        let Some(dir) = self.dir.get() else {
            return;
        };
        let saved = Saved {
            version: VERSION,
            quarters: self.quarters.lock().unwrap().clone(),
        };
        let written = serde_json::to_vec(&saved)
            .map_err(Into::into)
            .and_then(|bytes| crate::firewall::write(&file_in(dir), &bytes));
        if let Err(err) = written {
            warn!(%err, "the charts of the last day cannot be kept");
        }
    }
}

/// The server stops: what happened since the last time is written too.
impl Drop for LastDay {
    fn drop(&mut self) {
        self.save();
    }
}

fn file_in(dir: &Path) -> PathBuf {
    dir.join(FILE)
}

fn forget_old(quarters: &mut VecDeque<Quarter>, now: u64) {
    while quarters.front().is_some_and(|one| one.at + DAY <= now) {
        quarters.pop_front();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A whole quarter.
    const START: u64 = 1_800_000_000;

    #[test]
    fn a_quarter_adds_up_bytes_and_keeps_the_most_connections() {
        let day = LastDay::default();
        day.add(START + 1, 10, 1, 3);
        day.add(START + 899, 20, 2, 7);
        day.add(START + 900, 5, 0, 1);
        let quarter = |at, tx_bytes, rx_bytes, most_connections| Quarter {
            at,
            tx_bytes,
            rx_bytes,
            most_connections,
        };
        let expected = [quarter(START, 30, 3, 7), quarter(START + 900, 5, 0, 1)];
        assert_eq!(day.quarters(), expected);
        // The clock went back: nothing is lost, and the order stays.
        day.add(START, 1, 1, 9);
        assert_eq!(day.quarters()[1], quarter(START + 900, 6, 1, 9));
    }

    #[test]
    fn what_is_older_than_a_day_is_forgotten() {
        let day = LastDay::default();
        for quarter in 0..200 {
            day.add(START + quarter * QUARTER, 1, 1, 1);
        }
        let all = day.quarters();
        assert_eq!(all.len(), 96);
        assert_eq!(all[0].at, START + 104 * QUARTER);
        // The server was off for a long time.
        day.add(START + 1_000 * QUARTER, 1, 1, 1);
        assert_eq!(day.quarters().len(), 1);
    }

    #[test]
    fn a_restart_goes_on_from_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let now = START + 97 * QUARTER + 5;
        let server_at = |now| {
            let day = LastDay::default();
            day.keep_in(dir.path(), now);
            day
        };
        let day = server_at(now);
        for back in [97, 95, 1, 0] {
            day.add(START + (97 - back) * QUARTER, 100, 10, back);
        }
        let before = day.quarters();
        // It stops: that is when the last of it is written.
        drop(day);
        let next = server_at(now);
        assert_eq!(next.quarters(), before);
        next.add(now, 1, 1, 1);
        next.save();
        assert_eq!(server_at(now).quarters().last().unwrap().tx_bytes, 101);
        // Two days later there is nothing left of it.
        assert!(server_at(now + 2 * DAY).quarters().is_empty());
    }

    #[test]
    fn a_file_of_no_use_is_as_none() {
        let dir = tempfile::tempdir().unwrap();
        let recalled = |text: &str| {
            std::fs::write(file_in(dir.path()), text).unwrap();
            let day = LastDay::default();
            day.keep_in(dir.path(), START + 10);
            day.quarters()
        };
        assert!(recalled("").is_empty());
        assert!(recalled(r#"{"version":2,"quarters":[]}"#).is_empty());
        // Neither what is yet to come nor half quarters.
        let one = |at| format!(r#"{{"at":{at},"tx_bytes":1,"rx_bytes":1,"most_connections":1}}"#);
        let all = [START + QUARTER, START + 7, START, START - QUARTER].map(one);
        let text = format!(r#"{{"version":1,"quarters":[{}]}}"#, all.join(","));
        let at: Vec<u64> = recalled(&text).iter().map(|quarter| quarter.at).collect();
        assert_eq!(at, [START - QUARTER, START]);
    }
}
