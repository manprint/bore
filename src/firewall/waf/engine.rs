//! Finds the patterns of an attack in a text.
//!
//! One pass over the text finds the words that are an attack by themselves and
//! the [`hints`] of the regexes. Only a regex that is hinted at is run, so an
//! honest text costs that one pass, however many patterns there are.
//!
//! What a hostile text may cost is bounded too: there are no `RegexSet` and no
//! Unicode classes, whose automata grow with what they read, and every search is
//! linear in a text that the callers keep short.

use std::ops::Range;
use std::sync::LazyLock;

use aho_corasick::{AhoCorasick, AhoCorasickKind};
use regex::bytes::{Regex, RegexBuilder};

use super::catalog::Family;
use super::crs::{PATTERNS, WORDS};
use super::hints::hints;

/// A regex, or several that must all match the same text.
pub(super) struct Pattern {
    /// In the CRS.
    pub(super) id: u32,
    pub(super) family: Family,
    pub(super) headers: Headers,
    pub(super) all: &'static [&'static str],
}

/// Words that are enough by themselves, in any letter case.
pub(super) struct Words {
    /// In the CRS; 0 for the ones of bore.
    pub(super) id: u32,
    pub(super) family: Family,
    pub(super) headers: Headers,
    pub(super) any: &'static [&'static str],
}

/// The headers a pattern is made for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Headers {
    None,
    Agent,
    AgentAndReferer,
    Every,
}

/// Where a text was, as far as it matters to the patterns.
#[derive(Clone, Copy, Debug)]
pub(super) enum Place {
    Agent,
    Referer,
    /// Any other header.
    Header,
    /// Not in a header, or in a cookie.
    Elsewhere,
}

impl Headers {
    fn include(self, place: Place) -> bool {
        match place {
            Place::Elsewhere => true,
            Place::Agent => self != Headers::None,
            Place::Referer => matches!(self, Headers::AgentAndReferer | Headers::Every),
            Place::Header => self == Headers::Every,
        }
    }
}

/// The patterns, one bit each: of [`PATTERNS`] and of [`WORDS`].
#[derive(Clone, Copy, Debug, Default)]
struct Bits {
    patterns: u64,
    words: u64,
}

/// What to look for in a part of a request.
#[derive(Debug)]
pub(super) struct Wanted {
    families: u32,
    /// The patterns that apply, by [`Place`].
    places: [Bits; 4],
}

impl Wanted {
    pub(super) fn new(families: &[Family]) -> Self {
        let families = families.iter().fold(0, |all, family| all | family.bit());
        let places = [
            Place::Agent,
            Place::Referer,
            Place::Header,
            Place::Elsewhere,
        ];
        let applies = |family: Family, headers: Headers, place| {
            families & family.bit() != 0 && headers.include(place)
        };
        Wanted {
            families,
            places: places.map(|place| Bits {
                patterns: PATTERNS.iter().enumerate().fold(0, |bits, (at, one)| {
                    bits | u64::from(applies(one.family, one.headers, place)) << at
                }),
                words: WORDS.iter().enumerate().fold(0, |bits, (at, one)| {
                    bits | u64::from(applies(one.family, one.headers, place)) << at
                }),
            }),
        }
    }

    pub(super) fn has(&self, family: Family) -> bool {
        self.families & family.bit() != 0
    }

    pub(super) fn is_empty(&self) -> bool {
        self.families == 0
    }
}

/// A pattern that was found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Hit {
    pub(super) family: Family,
    pub(super) id: u32,
    pub(super) at: Range<usize>,
}

pub(super) struct Engine {
    /// Finds words and hints alike.
    texts: AhoCorasick,
    /// What each of them stands for: a word, a hint of some regexes, or both.
    stand_for: Vec<Bits>,
    /// For each of [`PATTERNS`].
    regexes: Vec<Vec<Regex>>,
    /// The ones that have no hints.
    always: u64,
}

/// Compiled once, when the first file with a `waf` is read.
pub(super) static ENGINE: LazyLock<Engine> = LazyLock::new(Engine::new);

pub(super) fn compiled(pattern: &str) -> Regex {
    RegexBuilder::new(pattern)
        // On bytes: D18 in docs/plans/006_plan-Firewall.
        .unicode(false)
        // A text has one value on each line, and values with lines in them.
        .multi_line(true)
        .dot_matches_new_line(true)
        .build()
        .expect("the patterns are part of the program")
}

impl Engine {
    fn new() -> Self {
        assert!(PATTERNS.len() <= 64 && WORDS.len() <= 64, "one bit each");
        let mut texts: Vec<Vec<u8>> = Vec::new();
        let mut stand_for: Vec<Bits> = Vec::new();
        let mut add = |text: Vec<u8>, bits: Bits| {
            let at = texts.iter().position(|known| *known == text);
            let at = at.unwrap_or_else(|| {
                texts.push(text);
                stand_for.push(Bits::default());
                texts.len() - 1
            });
            stand_for[at].patterns |= bits.patterns;
            stand_for[at].words |= bits.words;
        };
        for (at, group) in WORDS.iter().enumerate() {
            for word in group.any {
                let words = 1 << at;
                add(
                    word.to_ascii_lowercase().into(),
                    Bits { patterns: 0, words },
                );
            }
        }
        let mut always = 0;
        for (at, pattern) in PATTERNS.iter().enumerate() {
            let patterns = 1 << at;
            // Of the regexes that must all match, the first one that has some.
            match pattern.all.iter().find_map(|regex| hints(regex)) {
                Some(hints) => {
                    for hint in hints {
                        add(hint, Bits { patterns, words: 0 });
                    }
                }
                None => always |= patterns,
            }
        }
        let texts = AhoCorasick::builder()
            .ascii_case_insensitive(true)
            .kind(Some(AhoCorasickKind::DFA))
            .build(&texts)
            .expect("the patterns are part of the program");
        let regexes = PATTERNS
            .iter()
            .map(|pattern| pattern.all.iter().map(|regex| compiled(regex)).collect())
            .collect();
        Engine {
            texts,
            stand_for,
            regexes,
            always,
        }
    }

    /// Report every `wanted` pattern that is in `text`, once.
    pub(super) fn search(
        &self,
        text: &[u8],
        wanted: &Wanted,
        place: Place,
        mut found: impl FnMut(Hit),
    ) {
        let wanted = wanted.places[place as usize];
        let mut hinted = self.always;
        let mut words = wanted.words;
        for hit in self.texts.find_overlapping_iter(text) {
            let bits = self.stand_for[hit.pattern().as_usize()];
            hinted |= bits.patterns;
            for at in each(bits.words & words) {
                words &= !(1 << at);
                found(Hit {
                    family: WORDS[at].family,
                    id: WORDS[at].id,
                    at: hit.range(),
                });
            }
        }
        for at in each(hinted & wanted.patterns) {
            let mut all = self.regexes[at].iter();
            let first = all.next().and_then(|regex| regex.find(text));
            if let Some(first) = first.filter(|_| all.all(|regex| regex.is_match(text))) {
                found(Hit {
                    family: PATTERNS[at].family,
                    id: PATTERNS[at].id,
                    at: first.range(),
                });
            }
        }
    }
}

/// The positions of the bits that are set.
fn each(mut bits: u64) -> impl Iterator<Item = usize> {
    std::iter::from_fn(move || {
        let at = (bits != 0).then(|| bits.trailing_zeros() as usize)?;
        bits &= bits - 1;
        Some(at)
    })
}
