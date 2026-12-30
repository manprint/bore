//! The rules on one request: what each of them looks at.
//!
//! The cheap ones come first and the search stops at the first rule that
//! blocks, so whoever is refused costs the least.

use std::ops::Range;

use memchr::{memchr, memchr2, memmem, memrchr};

use super::catalog::{Action, Actions, Family, Part, RuleId};
use super::crs::EXTENSIONS;
use super::decode;
use super::engine::{Place, Wanted, ENGINE};
use super::urls;
use crate::firewall::events::printable;
use crate::firewall::path::{path_of, readings};
use crate::http_framing::request_line;

/// How much of a body is looked at, as AWS does.
pub(crate) const BODY_WINDOW: usize = 8 * 1024;

/// The sizes of the `SizeRestrictions` rules.
pub(super) const MAX_PATH: usize = 1024;
pub(super) const MAX_QUERY: usize = 2048;
pub(super) const MAX_COOKIE: usize = 10_240;

/// Looked for by the rules on every header. The one on scripts leaves out the
/// cookies, which have a rule of their own.
const IN_COOKIES: [Family; 3] = [Family::JavaRce, Family::Log4j, Family::Java4Shell];

/// Longest piece of a request that is quoted when a rule is explained.
const MAX_QUOTE: usize = 80;

/// The action of every rule, ready to be applied.
#[derive(Debug)]
pub(crate) struct Checks {
    actions: Actions,
    parts: [Wanted; Part::COUNT],
}

/// A rule that a request meets.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Finding {
    pub(crate) rule: RuleId,
    /// `Count` or `Block`.
    pub(crate) action: Action,
    /// The rule of the CRS the pattern is from; 0 for what is not a pattern of
    /// the CRS.
    pub(crate) pattern: u32,
    /// The piece of the request that met it.
    pub(crate) quote: String,
}

/// What a body is, as far as its request says.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Shape {
    Form,
    Json,
    Xml,
    Parts,
    #[default]
    Other,
}

/// What a head meets, and the body that it announces.
pub(crate) struct Met {
    pub(crate) rules: Vec<Finding>,
    pub(crate) body: Option<BodyOf>,
}

/// What the rules on the body need to know of the head.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct BodyOf {
    /// `None` when there is no `Content-Type`.
    shape: Option<Shape>,
    /// By the last `Content-Type`, when it is not what the first one says: some
    /// backends go by one and some by the other.
    other: Option<Shape>,
    /// It calls a function of a React server.
    react: bool,
    /// Its length was in the head, and has been judged with it.
    announced: bool,
}

impl Checks {
    pub(crate) fn new(actions: Actions) -> Self {
        let mut parts = [(); Part::COUNT].map(|()| Vec::new());
        for id in RuleId::all().filter(|id| actions.of(*id) != Action::Disabled) {
            let rule = id.rule();
            parts[rule.part as usize].push(rule.family);
            // The rules on every header look at the cookies too, together with
            // the rules of the cookies.
            if rule.part == Part::Header && IN_COOKIES.contains(&rule.family) {
                parts[Part::Cookie as usize].push(rule.family);
            }
        }
        Checks {
            actions,
            parts: parts.map(|families| Wanted::new(&families)),
        }
    }

    pub(crate) fn actions(&self) -> &Actions {
        &self.actions
    }

    /// Some rule may refuse a request for this body.
    pub(crate) fn may_block(&self, body: &BodyOf) -> bool {
        let is_open = |id: &RuleId| {
            let rule = id.rule();
            let judged = rule.family == Family::TooLarge && body.announced;
            rule.part == Part::Body && !judged
        };
        let mut open = RuleId::all().filter(is_open);
        open.any(|id| self.actions.of(id) == Action::Block)
    }

    fn wanted(&self, part: Part) -> &Wanted {
        &self.parts[part as usize]
    }

    /// The rules that a complete head meets. `known` are the readings of its
    /// path, if they have been worked out already; `listed` tells whether its
    /// sender is in one of the address lists. With `every` it does not stop at
    /// the first rule that blocks.
    pub(crate) fn head(
        &self,
        head: &[u8],
        known: &[String],
        listed: impl Fn(usize) -> bool,
        every: bool,
    ) -> Met {
        let mut search = Search::new(self, every);
        let body = search.head(head, known, listed);
        Met {
            rules: search.found,
            body: body.filter(|_| !self.wanted(Part::Body).is_empty()),
        }
    }

    /// The rules that a body meets, given its beginning. `more`: it goes on.
    pub(crate) fn body(&self, of: &BodyOf, text: &[u8], more: bool, every: bool) -> Vec<Finding> {
        let mut search = Search::new(self, every);
        search.body(of, text, more);
        search.found
    }
}

struct Search<'a> {
    checks: &'a Checks,
    every: bool,
    found: Vec<Finding>,
}

impl<'a> Search<'a> {
    fn new(checks: &'a Checks, every: bool) -> Self {
        Search {
            checks,
            every,
            found: Vec::new(),
        }
    }

    fn wants(&self, part: Part, family: Family) -> bool {
        self.checks.wanted(part).has(family)
    }

    /// The request is refused, and nothing else is asked.
    fn is_over(&self) -> bool {
        !self.every && self.found.iter().any(|one| one.action == Action::Block)
    }

    /// Take note that `quote`, in `part`, is what a rule of `family` looks for.
    fn meets(&mut self, part: Part, family: Family, pattern: u32, quote: &[u8]) {
        let part = match part {
            Part::Cookie if IN_COOKIES.contains(&family) => Part::Header,
            part => part,
        };
        let is_it = |id: &RuleId| id.rule().part == part && id.rule().family == family;
        let Some(rule) = RuleId::all().find(is_it) else {
            return;
        };
        let action = self.checks.actions.of(rule);
        let is_known = |one: &Finding| one.rule == rule && (!self.every || one.pattern == pattern);
        if action != Action::Disabled && !self.found.iter().any(is_known) {
            let quote = &quote[..quote.len().min(MAX_QUOTE)];
            self.found.push(Finding {
                rule,
                action,
                pattern,
                quote: printable(quote),
            });
        }
    }

    fn head(
        &mut self,
        head: &[u8],
        known: &[String],
        listed: impl Fn(usize) -> bool,
    ) -> Option<BodyOf> {
        for list in 0..3 {
            if self.wants(Part::Address, Family::Listed(list)) && listed(list) {
                self.meets(Part::Address, Family::Listed(list), 0, b"");
            }
        }
        let line = request_line(head);
        let (method, target) = line.map(|l| (l.method, l.target)).unwrap_or_default();
        if method.eq_ignore_ascii_case(b"PROPFIND") {
            self.meets(Part::Method, Family::Propfind, 0, method);
        }
        let body = self.missing_or_too_long(head, method, target);
        let steps: [&dyn Fn(&mut Self); 4] = [
            &|this| this.path(target, known),
            &|this| this.query(query_of(target)),
            &|this| this.cookies(head),
            &|this| this.headers(head),
        ];
        for step in steps {
            if self.is_over() {
                break;
            }
            step(self);
        }
        body
    }

    /// What can be told without looking for anything. Returns the body that is
    /// to follow, if there is one.
    fn missing_or_too_long(&mut self, head: &[u8], method: &[u8], target: &[u8]) -> Option<BodyOf> {
        let mut has_agent = false;
        let mut cookies = 0;
        let mut body = BodyOf::default();
        let mut has_body = false;
        for header in headers(head) {
            if header.is("User-Agent") {
                has_agent |= !header.value.is_empty();
            } else if header.is("Cookie") {
                cookies += header.value.len();
            } else if header.is("Content-Type") {
                let shape = Shape::of(header.value);
                let first = *body.shape.get_or_insert(shape);
                body.other = Some(shape).filter(|shape| *shape != first);
            } else if header.is("Next-Action") || header.is("RSC-Action-Id") {
                body.react = method == b"POST";
            } else if header.is("Transfer-Encoding") {
                has_body = true;
            } else if header.is("Content-Length") {
                let length = std::str::from_utf8(header.value).ok();
                let length = length.and_then(|digits| digits.parse::<u64>().ok());
                body.announced = true;
                has_body |= length != Some(0);
                if length.is_some_and(|length| length > BODY_WINDOW as u64) {
                    self.meets(Part::Body, Family::TooLarge, 0, header.line);
                }
            }
        }
        if !has_agent {
            self.meets(Part::Header, Family::NoUserAgent, 0, b"");
        }
        for (part, len, max) in [
            (Part::Path, path_of(target).map_or(0, <[u8]>::len), MAX_PATH),
            (Part::Query, query_of(target).len(), MAX_QUERY),
            (Part::Cookie, cookies, MAX_COOKIE),
        ] {
            if len > max {
                let quote = format!("{len} bytes");
                self.meets(part, Family::TooLarge, 0, quote.as_bytes());
            }
        }
        has_body.then_some(body)
    }

    fn path(&mut self, target: &[u8], known: &[String]) {
        const PART: Part = Part::Path;
        if self.checks.wanted(PART).is_empty() {
            return;
        }
        let path = path_of(target).unwrap_or(target);
        let is_plain = |b: &u8| b.is_ascii_alphanumeric() || b"/._-".contains(b);
        if path.iter().all(is_plain) {
            // Nothing to decode, and no markup: `/manual/document.cookie` is a
            // page like any other.
            self.search(PART, Place::Elsewhere, path, |family| family != Family::Xss);
        } else {
            self.look(PART, Place::Elsewhere, path);
        }
        let names = [Family::ExploitablePath, Family::RestrictedExtension];
        if !names.iter().any(|family| self.wants(PART, *family)) {
            return;
        }
        // Names count for what the backend will take them for.
        let mut read = Vec::new();
        if known.is_empty() {
            read = readings(target).unwrap_or_else(|_| {
                let decoded = decode::url(path, false).unwrap_or_else(|| path.to_vec());
                vec![String::from_utf8_lossy(&decoded).into_owned()]
            });
        }
        for reading in known.iter().chain(&read) {
            let reading = reading.as_bytes();
            if !reading.eq_ignore_ascii_case(path) {
                self.search(PART, Place::Elsewhere, reading, |family| {
                    family == Family::ExploitablePath
                });
            }
            self.extension(PART, reading);
        }
    }

    fn query(&mut self, query: &[u8]) {
        if query.is_empty() || self.checks.wanted(Part::Query).is_empty() {
            return;
        }
        self.look(Part::Query, Place::Elsewhere, &decode::fields(query, b'&'));
        if self.wants(Part::Query, Family::RestrictedExtension) {
            for pair in query.split(|b| *b == b'&') {
                let value = memchr(b'=', pair).map_or(&b""[..], |at| &pair[at + 1..]);
                if memchr2(b'.', b'%', value).is_some() {
                    let decoded = decode::url(value, true);
                    self.extension(Part::Query, decoded.as_deref().unwrap_or(value));
                }
            }
        }
    }

    fn cookies(&mut self, head: &[u8]) {
        for header in headers(head).filter(|header| header.is("Cookie")) {
            if !self.checks.wanted(Part::Cookie).is_empty() {
                let cookies = decode::fields(header.value, b';');
                self.look(Part::Cookie, Place::Elsewhere, &cookies);
            }
        }
    }

    fn headers(&mut self, head: &[u8]) {
        if self.checks.wanted(Part::Header).is_empty()
            && self.checks.wanted(Part::Authorization).is_empty()
        {
            return;
        }
        for header in headers(head).filter(|header| !header.is("Cookie")) {
            if header.is("User-Agent") {
                self.look(Part::Header, Place::Agent, header.value);
            } else if header.is("Referer") {
                self.look(Part::Header, Place::Referer, header.value);
            } else {
                // The name too: some attacks are there.
                self.look(Part::Header, Place::Header, header.line);
            }
            let is_authorization = header.is("Authorization") || header.is("Proxy-Authorization");
            let part = if is_authorization {
                Part::Authorization
            } else {
                Part::Header
            };
            self.broken_base64(part, header.value);
            if header.is("X-HTTP-Method-Override") && has_sharps(header.value) {
                self.meets(Part::Header, Family::Ruby2Shell, 0, header.line);
            }
            if self.is_over() {
                return;
            }
        }
    }

    fn body(&mut self, of: &BodyOf, text: &[u8], more: bool) {
        const PART: Part = Part::Body;
        if more && !of.announced {
            self.meets(PART, Family::TooLarge, 0, b"");
        }
        if self.is_over() || text.is_empty() {
            return;
        }
        if of.react && self.wants(PART, Family::React2Shell) {
            self.react2shell(text);
        }
        for shape in [Some(of.shape.unwrap_or_default()), of.other] {
            match shape {
                Some(shape) if !self.is_over() => self.shaped(shape, text),
                _ => return,
            }
        }
    }

    /// Search a body as whoever takes it for `shape` reads it.
    fn shaped(&mut self, shape: Shape, text: &[u8]) {
        const PART: Part = Part::Body;
        if shape == Shape::Parts && self.wants(PART, Family::Ruby2ShellInParts) {
            self.method_in_parts(text);
        }
        if matches!(shape, Shape::Form | Shape::Other) && self.wants(PART, Family::Ruby2Shell) {
            self.method_in_form(text);
        }
        if self.is_over() {
            return;
        }
        let starts_with = |marks: &[u8]| {
            let first = text.trim_ascii_start().first();
            first.is_some_and(|first| marks.contains(first))
        };
        match shape {
            Shape::Form => self.look(PART, Place::Elsewhere, &decode::fields(text, b'&')),
            Shape::Json => self.look(PART, Place::Elsewhere, &decode::json(text)),
            Shape::Other if starts_with(b"{[") => {
                self.look(PART, Place::Elsewhere, &decode::json(text));
            }
            // Only what an XML parser would take: the names in the tags of
            // anything else are looked at.
            Shape::Xml if starts_with(b"<") => {
                self.look(PART, Place::Elsewhere, &decode::xml(text));
            }
            Shape::Parts => self.look(PART, Place::Elsewhere, &decode::parts(text)),
            _ => self.look(PART, Place::Elsewhere, text),
        }
    }

    /// Search a text as it came, and in what is left when it is decoded.
    fn look(&mut self, part: Part, place: Place, text: &[u8]) {
        let wanted = self.checks.wanted(part);
        if wanted.is_empty() {
            return;
        }
        self.search(part, place, text, |_| true);
        let decoded = decode::url(text, matches!(part, Part::Query | Part::Body));
        if let Some(decoded) = &decoded {
            self.search(part, place, decoded, |_| true);
        }
        let text = decoded.as_deref().unwrap_or(text);
        if let Some(markup) = decode::markup(text) {
            self.search(part, place, &markup, |_| true);
        }
        if wanted.has(Family::LocalFile) {
            if let Some(path) = decode::slashes(text) {
                self.search(part, place, &path, |family| family == Family::LocalFile);
            }
        }
    }

    /// Search one form of a text for the families that `count` in it.
    fn search(&mut self, part: Part, place: Place, text: &[u8], count: fn(Family) -> bool) {
        if self.is_over() {
            return;
        }
        let checks = self.checks;
        let wanted = checks.wanted(part);
        ENGINE.search(text, wanted, place, |hit| {
            if count(hit.family) {
                self.meets(part, hit.family, hit.id, &text[hit.at]);
            }
        });
        if !count(Family::RemoteFile) {
            return;
        }
        if wanted.has(Family::RemoteFile) || wanted.has(Family::CloudMetadata) {
            for url in urls::with_address(text) {
                if url.is_file {
                    self.meets(part, Family::RemoteFile, 0, &text[url.at.clone()]);
                }
                if urls::is_metadata(url.ip) {
                    self.meets(part, Family::CloudMetadata, 0, &text[url.at]);
                }
            }
        }
        if part != Part::Header {
            self.broken_base64(part, text);
        }
    }

    fn extension(&mut self, part: Part, path: &[u8]) {
        if !self.wants(part, Family::RestrictedExtension) {
            return;
        }
        // What is written in C stops at a NUL.
        let path = &path[..memchr(0, path).unwrap_or(path.len())];
        let start = path.iter().rposition(|b| matches!(b, b'/' | b'\\'));
        let name = &path[start.map_or(0, |at| at + 1)..];
        let Some(dot) = memrchr(b'.', name) else {
            return;
        };
        let extension = name[dot + 1..].trim_ascii_end().to_ascii_lowercase();
        let known = EXTENSIONS.binary_search_by(|known| known.as_bytes().cmp(&extension));
        if known.is_ok() {
            self.meets(part, Family::RestrictedExtension, 920_440, name);
        }
    }

    /// CVE-2026-114938: the decoder of OpenJDK writes past its buffer when one
    /// to three characters are left after blocks of 64 and the last is `=`. No
    /// encoder produces that.
    fn broken_base64(&mut self, part: Part, text: &[u8]) {
        if !self.wants(part, Family::Java4Shell) {
            return;
        }
        let is_base64 = |b: u8| b.is_ascii_alphanumeric() || b"+/-_".contains(&b);
        // The last token that was looked at, and what it is.
        let (mut token, mut is_web_token) = (0..0, false);
        for end in memchr::memchr_iter(b'=', text) {
            let run = text[..end].iter().rev().take_while(|b| is_base64(**b));
            let run = run.count();
            let pads = 1 + usize::from(text.get(end + 1) == Some(&b'='));
            let next = text.get(end + pads);
            if run == 0 || next.is_some_and(|b| is_base64(*b) || *b == b'=') {
                continue;
            }
            let (len, left) = (run + pads, (run + pads) % 64);
            if len <= 64 || !(1..=3).contains(&left) || pads > left {
                continue;
            }
            // Blocks of one alphabet; the characters that are left may be of
            // the other. Text that joins fields with `-` or `_` looks like the
            // second one, so that counts only in a token of three parts.
            let blocks = &text[end - run..end - (left - pads)];
            if blocks.iter().any(|b| b"-_".contains(b)) {
                if !token.contains(&end) {
                    token = token_around(text, end);
                    is_web_token = is_json_web_token(&text[token.clone()]);
                }
                let mixed = blocks.iter().any(|b| b"+/".contains(b));
                if mixed || !is_web_token {
                    continue;
                }
            }
            self.meets(part, Family::Java4Shell, 0, &text[end - run..end + pads]);
            return;
        }
    }

    /// CVE-2025-55182, as in the bulletin AWS-2025-030.
    fn react2shell(&mut self, text: &[u8]) {
        let decoded = decode::url(text, true);
        let text = decoded.as_deref().unwrap_or(text);
        let read = decode::markup(text);
        for text in [Some(text), read.as_deref()].into_iter().flatten() {
            let mut models = memmem::find_iter(text, b"\"resolved_model\"");
            let is_status = |at: usize| {
                let before = text[..at].trim_ascii_end();
                let before = before.strip_suffix(b":").map(<[u8]>::trim_ascii_end);
                before.is_some_and(|before| before.ends_with(b"\"status\""))
            };
            if memmem::find(text, b"$@").is_some() && models.any(is_status) {
                self.meets(Part::Body, Family::React2Shell, 0, b"\"resolved_model\"");
            }
        }
    }

    fn method_in_form(&mut self, text: &[u8]) {
        for pair in text.split(|b| *b == b'&') {
            let Some(at) = memchr(b'=', pair) else {
                continue;
            };
            let decoded = |text: &[u8]| decode::url(text, true).unwrap_or_else(|| text.to_vec());
            if is_method(&decoded(&pair[..at])) && has_sharps(&decoded(&pair[at + 1..])) {
                self.meets(Part::Body, Family::Ruby2Shell, 0, pair);
            }
        }
    }

    fn method_in_parts(&mut self, text: &[u8]) {
        // Each part: headers, an empty line, content up to a line with the
        // boundary, which starts with two dashes.
        for part in split_on(text, b"\n--") {
            let (head, content) = match memmem::find(part, b"\r\n\r\n") {
                Some(at) => (&part[..at], &part[at + 4..]),
                None => match memmem::find(part, b"\n\n") {
                    Some(at) => (&part[..at], &part[at + 2..]),
                    None => continue,
                },
            };
            let names = split_on(head, b"name=").skip(1);
            let named = names
                .map(|name| name.strip_prefix(b"\"").unwrap_or(name))
                .map(|name| {
                    let ends = |b: &u8| matches!(b, b'"' | b';' | b'\r' | b'\n');
                    &name[..name.iter().position(ends).unwrap_or(name.len())]
                })
                .any(is_method);
            if named && has_sharps(content) {
                self.meets(Part::Body, Family::Ruby2ShellInParts, 0, head);
            }
        }
    }
}

/// The field that tells Rack another method. Rack leaves out the backslashes.
fn is_method(name: &[u8]) -> bool {
    let bare = name.iter().filter(|b| **b != b'\\');
    bare.eq(b"_method")
}

/// CVE-2026-132825: 21 or more `ß` of a single-byte encoding, put in uppercase
/// by Ruby, do not fit in the buffer.
fn has_sharps(value: &[u8]) -> bool {
    value.iter().filter(|b| **b == 0xdf).count() >= 21
}

/// The word around `at`, of the characters that tokens are made of.
fn token_around(text: &[u8], at: usize) -> Range<usize> {
    let of_token = |b: &u8| b.is_ascii_alphanumeric() || b"-_=.".contains(b);
    let before = text[..at].iter().rev().take_while(|b| of_token(b)).count();
    let after = text[at..].iter().take_while(|b| of_token(b)).count();
    at - before..at + after
}

/// Three parts, one of which is a JSON object.
fn is_json_web_token(token: &[u8]) -> bool {
    token.split(|b| *b == b'.').count() == 3
        && token.split(|b| *b == b'.').any(|p| p.starts_with(b"eyJ"))
}

fn split_on<'t>(text: &'t [u8], separator: &'t [u8]) -> impl Iterator<Item = &'t [u8]> {
    let mut rest = Some(text);
    std::iter::from_fn(move || {
        let text = rest?;
        let end = memmem::find(text, separator);
        rest = end.map(|end| &text[end + separator.len()..]);
        Some(&text[..end.unwrap_or(text.len())])
    })
}

/// After the `?`, which is not included.
fn query_of(target: &[u8]) -> &[u8] {
    memchr(b'?', target).map_or(&[], |at| &target[at + 1..])
}

struct Header<'h> {
    name: &'h [u8],
    value: &'h [u8],
    line: &'h [u8],
}

impl Header<'_> {
    fn is(&self, name: &str) -> bool {
        self.name.eq_ignore_ascii_case(name.as_bytes())
    }
}

fn headers(head: &[u8]) -> impl Iterator<Item = Header<'_>> {
    let lines = head.split(|b| *b == b'\n').skip(1);
    lines.filter_map(|line| {
        let line = line.trim_ascii();
        let colon = memchr(b':', line)?;
        Some(Header {
            name: line[..colon].trim_ascii_end(),
            value: line[colon + 1..].trim_ascii_start(),
            line,
        })
    })
}

impl Shape {
    fn of(content_type: &[u8]) -> Self {
        let text = content_type.to_ascii_lowercase();
        // PHP reads no further than any of these.
        let end = text.iter().position(|b| b";, \t".contains(b));
        let kind = &text[..end.unwrap_or(text.len())];
        let names = |what: &str| memmem::find(&text, what.as_bytes()).is_some();
        if kind == b"application/x-www-form-urlencoded" {
            Shape::Form
        } else if kind.starts_with(b"multipart/") {
            Shape::Parts
        } else if memmem::find(kind, b"json").is_some() {
            Shape::Json
        } else if (kind.ends_with(b"/xml") || kind.ends_with(b"+xml"))
            // These are pages: their markup is what can harm.
            && kind != b"image/svg+xml"
            && kind != b"application/xhtml+xml"
            // Of an XML not everything is looked at: it must be one for all.
            && !names("urlencoded")
            && !names("multipart")
        {
            Shape::Xml
        } else {
            Shape::Other
        }
    }
}
