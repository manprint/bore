//! What a regex cannot match without.
//!
//! Every match of `(?i)<embed[\s/+].*?(?:src|type).*?=` has `<embed` in it, in
//! some letter case. Looking for such hints, all of them at once, tells which
//! regexes are worth running on a text. They are worked out from the regex
//! itself, so a new version of the patterns needs nothing to be written by hand.

use regex_syntax::hir::{Class, Hir, HirKind};
use regex_syntax::ParserBuilder;

/// Most combinations of alternatives that are written out.
const MAX_PRODUCT: usize = 512;
/// Most hints of one regex.
const MAX_HINTS: usize = 1024;
/// A hint is cut here: longer ones do not tell more.
const MAX_LEN: usize = 8;

/// Texts in lowercase, one of which is in every match of `pattern` when letter
/// case is ignored. `None` when there is nothing that a match must have.
pub(super) fn hints(pattern: &str) -> Option<Vec<Vec<u8>>> {
    let hir = parse(pattern);
    let mut found = needs(&hir).best()?;
    for hint in &mut found {
        hint.truncate(MAX_LEN);
    }
    found.sort();
    found.dedup();
    // One that contains another adds nothing.
    let all = found.clone();
    found.retain(|hint| {
        let mut others = all.iter().filter(|other| *other != hint);
        !others.any(|other| memchr::memmem::find(hint, other).is_some())
    });
    Some(found)
}

fn parse(pattern: &str) -> Hir {
    ParserBuilder::new()
        .unicode(false)
        .utf8(false)
        .build()
        .parse(pattern)
        .expect("the patterns are part of the program")
}

type Texts = Vec<Vec<u8>>;

/// What is known of the matches of a part of a regex.
#[derive(Default)]
struct Needs {
    /// All of them, when they are few.
    exact: Option<Texts>,
    /// One of these is in every match.
    inside: Option<Texts>,
}

impl Needs {
    fn exactly(texts: Texts) -> Self {
        Needs {
            exact: Some(texts),
            inside: None,
        }
    }

    fn best(self) -> Option<Texts> {
        better(self.exact, self.inside)
    }
}

/// The rarer in ordinary text, as far as the least telling of its texts goes.
fn better(a: Option<Texts>, b: Option<Texts>) -> Option<Texts> {
    let telling = |texts: &Texts| {
        let weight = |text: &Vec<u8>| -> usize {
            let weights = text.iter().map(|byte| match byte {
                b'a'..=b'z' | b'0'..=b'9' | b' ' => 2,
                _ => 3,
            });
            weights.sum()
        };
        let least = texts.iter().map(weight).min().unwrap_or(0);
        // Past some length only their number matters.
        (least.min(12), usize::MAX - texts.len())
    };
    let useful = |texts: &Texts| texts.len() <= MAX_HINTS && telling(texts).0 > 0;
    match (a.filter(useful), b.filter(useful)) {
        (Some(a), Some(b)) => Some(if telling(&b) > telling(&a) { b } else { a }),
        (a, b) => a.or(b),
    }
}

fn product(left: &Texts, right: &Texts) -> Option<Texts> {
    (left.len() * right.len() <= MAX_PRODUCT).then(|| {
        let pairs = left.iter().flat_map(|a| right.iter().map(move |b| (a, b)));
        let mut texts: Texts = pairs.map(|(a, b)| [&a[..], b].concat()).collect();
        texts.sort();
        texts.dedup();
        texts
    })
}

fn needs(hir: &Hir) -> Needs {
    match hir.kind() {
        // Nothing is read there.
        HirKind::Empty | HirKind::Look(_) => Needs::exactly(vec![Vec::new()]),
        HirKind::Literal(literal) => Needs::exactly(vec![literal.0.to_ascii_lowercase()]),
        HirKind::Class(class) => Needs {
            exact: few(class),
            inside: None,
        },
        HirKind::Capture(capture) => needs(&capture.sub),
        HirKind::Repetition(repetition) => {
            let sub = needs(&repetition.sub);
            match (repetition.min, repetition.max) {
                (0, Some(1)) => Needs {
                    exact: sub.exact.map(|mut texts| {
                        texts.push(Vec::new());
                        texts
                    }),
                    inside: None,
                },
                (0, _) => Needs::default(),
                (min, max) => {
                    let one = sub.exact;
                    let mut all = one.clone();
                    for _ in 1..min.min(4) {
                        let next = all.as_ref().zip(one.as_ref());
                        let Some(next) = next.and_then(|(all, one)| product(all, one)) else {
                            all = None;
                            break;
                        };
                        all = Some(next);
                    }
                    let fixed = max == Some(min) && min <= 4;
                    let inside = better(better(all.clone(), one), sub.inside);
                    Needs {
                        exact: all.filter(|_| fixed),
                        inside,
                    }
                }
            }
        }
        HirKind::Concat(parts) => in_a_row(parts),
        HirKind::Alternation(parts) => {
            let parts: Vec<Needs> = parts.iter().map(needs).collect();
            let exact = parts
                .iter()
                .map(|part| part.exact.clone())
                .collect::<Option<Vec<_>>>()
                .map(|texts| texts.concat())
                .filter(|texts| texts.len() <= MAX_PRODUCT);
            let inside = parts
                .into_iter()
                .map(Needs::best)
                .collect::<Option<Vec<_>>>()
                .map(|texts| texts.concat());
            Needs { exact, inside }
        }
    }
}

/// Neighbours whose matches are few are put together: `(?i)on(?:load|error)`
/// needs `onload` or `onerror`.
fn in_a_row(parts: &[Hir]) -> Needs {
    let mut all_exact = true;
    let mut inside = None;
    let mut run: Option<Texts> = Some(vec![Vec::new()]);
    for part in parts {
        let part = needs(part);
        inside = better(inside, part.inside);
        let joined = run
            .as_ref()
            .zip(part.exact.as_ref())
            .and_then(|(run, exact)| product(run, exact));
        if joined.is_none() {
            all_exact = false;
            inside = better(inside, run);
            run = part.exact;
        } else {
            run = joined;
        }
    }
    if all_exact {
        return Needs { exact: run, inside };
    }
    Needs {
        exact: None,
        inside: better(inside, run),
    }
}

/// The bytes of a small class, letters in lowercase.
fn few(class: &Class) -> Option<Texts> {
    let Class::Bytes(class) = class else {
        return None;
    };
    let mut texts: Texts = Vec::new();
    for range in class.ranges() {
        for byte in range.start()..=range.end() {
            let text = vec![byte.to_ascii_lowercase()];
            if !texts.contains(&text) {
                texts.push(text);
                if texts.len() > 8 {
                    return None;
                }
            }
        }
    }
    Some(texts)
}

#[cfg(test)]
mod tests {
    use super::super::crs::PATTERNS;
    use super::*;

    fn of(pattern: &str) -> Vec<String> {
        let found = hints(pattern).unwrap_or_default().into_iter();
        found.map(|hint| String::from_utf8(hint).unwrap()).collect()
    }

    #[test]
    fn a_hint_is_what_every_match_has() {
        for (pattern, hints) in [
            ("abc", &["abc"][..]),
            ("(?i)<EMBED[ /].*?=", &["<embed ", "<embed/"]),
            ("(?i)a(?:bc|d)e", &["abce", "ade"]),
            ("x?abc", &["abc"]),
            ("a*bcd", &["bcd"]),
            ("(?:ab)+c", &["ab"]),
            ("(?:ab){2}c", &["ababc"]),
            ("^abc$", &["abc"]),
            (r"\babc\b", &["abc"]),
            ("abc.*defgh", &["defgh"]),
            ("[ab]cd", &["acd", "bcd"]),
            // Cut, and none inside another.
            ("abcdefghijk", &["abcdefgh"]),
            ("abc|xabcy", &["abc"]),
        ] {
            assert_eq!(of(pattern), hints, "{pattern}");
        }
        for nothing in ["", ".*", "a*", "[a-z]+", "abc|.*", "(?:abc)?", r"\w\W"] {
            assert_eq!(of(nothing), [""; 0], "{nothing}");
        }
    }

    /// Something that `hir` matches, picked at random.
    fn sample(hir: &Hir, out: &mut Vec<u8>) {
        match hir.kind() {
            HirKind::Empty | HirKind::Look(_) => {}
            HirKind::Literal(literal) => out.extend_from_slice(&literal.0),
            HirKind::Class(Class::Bytes(class)) => {
                let range = class.ranges()[fastrand::usize(..class.ranges().len())];
                out.push(fastrand::u8(range.start()..=range.end()));
            }
            HirKind::Class(Class::Unicode(_)) => unreachable!("without Unicode"),
            HirKind::Capture(capture) => sample(&capture.sub, out),
            HirKind::Repetition(repetition) => {
                let max = repetition.max.unwrap_or(repetition.min + 3);
                for _ in 0..fastrand::u32(repetition.min..=max.min(repetition.min + 3)) {
                    sample(&repetition.sub, out);
                }
            }
            HirKind::Concat(parts) => parts.iter().for_each(|part| sample(part, out)),
            HirKind::Alternation(parts) => sample(&parts[fastrand::usize(..parts.len())], out),
        }
    }

    /// If a hint were missing, an attack would pass without the regex being run.
    #[test]
    fn whatever_a_pattern_matches_has_one_of_its_hints() {
        for pattern in PATTERNS {
            for regex in pattern.all {
                let Some(hints) = hints(regex) else { continue };
                let hir = parse(regex);
                let compiled = super::super::engine::compiled(regex);
                let mut matched = 0;
                for _ in 0..3000 {
                    let mut text = Vec::new();
                    sample(&hir, &mut text);
                    // `\b` may not hold where the sample was made up.
                    if !compiled.is_match(&text) {
                        continue;
                    }
                    matched += 1;
                    let lower = text.to_ascii_lowercase();
                    let mut found = hints.iter().map(|h| memchr::memmem::find(&lower, h));
                    assert!(
                        found.any(|at| at.is_some()),
                        "{}: {:?}",
                        pattern.id,
                        String::from_utf8_lossy(&text)
                    );
                }
                assert!(matched > 300, "{}: {matched} samples", pattern.id);
            }
        }
    }
}
