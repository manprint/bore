//! The request direction of a vhost connection.
//!
//! Every request is checked and rewritten, not only the one that chose the
//! tunnel. A backend must never see a request the router would have refused:
//! another host name, a second reading of where a message ends, or an address
//! and a scheme the visitor wrote itself.
//!
//! What a message is made of is decided here once, strictly, and written out in
//! one canonical form, so that no backend can read it differently. The one
//! thing that cannot be ruled out from outside is a backend that ignores the
//! body it was announced and takes it for the next request.

use std::collections::VecDeque;
use std::net::IpAddr;
use std::sync::{Arc, Mutex};

use tokio::sync::Notify;
use tokio::time::Instant;

use crate::firewall::{BodyCheck, Visit};
use crate::http_framing::{
    framing, request_line, Framer, Framing, RequestLine, State, MAX_HEAD, MAX_WAITING,
};
use crate::vhost::{overrides, rewrite_lines, ONLY_IF_MISSING};

/// Status lines of the refusals.
const BAD_REQUEST: &str = "400 Bad Request";
const MISDIRECTED: &str = "421 Misdirected Request";
const HEAD_TOO_LARGE: &str = "431 Request Header Fields Too Large";

// ─── The state both directions share ─────────────────────────────────────────

/// What a request method changes about its response.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Method {
    Head,
    Connect,
    Other,
}

/// Why no more requests will come.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum End {
    /// The visitor sent all it had to.
    Finished,
    /// A request was refused: this is the answer it gets, after the answers to
    /// the ones before it.
    Refused(&'static str),
}

/// Requests and responses of one connection, as far as each direction needs to
/// know about the other.
pub(crate) struct Exchange {
    state: Mutex<ExchangeState>,
    /// The responses moved on; waited for by the request direction.
    responded: Notify,
    /// The requests ended or the responses moved on; waited for by the response
    /// direction.
    ended: Notify,
}

struct ExchangeState {
    /// Requests still without their final response, oldest first.
    waiting: VecDeque<Method>,
    /// A response has started and has not ended.
    answering: bool,
    /// Responses can still be told apart.
    followed: bool,
    /// A protocol switch was accepted: neither direction is HTTP any more.
    tunnel: bool,
    /// What the visitor sends cannot be told apart, and passes: only the backend
    /// knows when it has answered it all.
    lost: bool,
    end: Option<End>,
    last_response: Instant,
}

impl ExchangeState {
    /// Every request so far has been answered in full.
    fn idle(&self) -> bool {
        self.followed && !self.lost && !self.answering && self.waiting.is_empty()
    }
}

impl Exchange {
    pub(crate) fn new() -> Self {
        Exchange {
            state: Mutex::new(ExchangeState {
                waiting: VecDeque::new(),
                answering: false,
                followed: true,
                tunnel: false,
                lost: false,
                end: None,
                last_response: Instant::now(),
            }),
            responded: Notify::new(),
            ended: Notify::new(),
        }
    }

    #[cfg(test)]
    pub(crate) fn expecting(methods: &[Method]) -> Self {
        let exchange = Exchange::new();
        exchange.lock().waiting.extend(methods);
        exchange
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, ExchangeState> {
        self.state.lock().unwrap()
    }

    /// The oldest request gets its final response, with this status. Returns
    /// its method and whether the connection leaves HTTP with it.
    pub(crate) fn answer(&self, status: u16) -> (Method, bool) {
        let mut state = self.lock();
        let method = state.waiting.pop_front().unwrap_or(Method::Other);
        state.tunnel |= status == 101 || method == Method::Connect && status / 100 == 2;
        (method, state.tunnel)
    }

    /// Bytes of the responses went by; `framer` is where they stand now.
    pub(crate) fn responded(&self, framer: &Framer) {
        let mut state = self.lock();
        state.followed = framer.state != State::Opaque;
        state.answering = framer.state != State::Head || !framer.head.is_empty();
        state.last_response = Instant::now();
        drop(state);
        self.responded.notify_one();
        self.ended.notify_one();
    }

    /// Wait until the responses move on.
    pub(crate) async fn progress(&self) {
        self.responded.notified().await;
    }

    /// Only the first reason counts.
    pub(crate) fn end(&self, end: End) {
        self.lock().end.get_or_insert(end);
        self.ended.notify_one();
    }

    /// Nothing more can be told of the requests.
    fn lose_track(&self) {
        let mut state = self.lock();
        state.lost = true;
        state.tunnel = true;
    }

    /// The backend will not get the rest of the last request, so it is not going
    /// to answer it, unless it already did: then nobody else may.
    fn withdraw_last(&self) {
        let mut state = self.lock();
        if state.waiting.pop_back().is_none() {
            state.end = Some(End::Finished);
        }
    }

    /// Resolves when no more requests will come and all have been answered.
    pub(crate) async fn finished(&self) -> End {
        loop {
            {
                let state = self.lock();
                if let (Some(end), true) = (state.end, state.idle()) {
                    return end;
                }
            }
            self.ended.notified().await;
        }
    }

    pub(crate) fn followed(&self) -> bool {
        self.lock().followed
    }

    /// Since when the connection has been waiting for the visitor alone, or
    /// `None` when it is the backend's turn (a slow answer, a stream of events)
    /// or the connection is not HTTP any more. `mid_message`: a request has
    /// started and is not complete.
    pub(crate) fn waits_for_visitor(&self, mid_message: bool) -> Option<Instant> {
        let state = self.lock();
        let visitors_turn = state.followed && !state.answering && !state.tunnel;
        (visitors_turn && (mid_message || state.waiting.is_empty())).then_some(state.last_response)
    }
}

// ─── What the backend is told about the visitor ──────────────────────────────

/// How a connection reached the server, for the `X-Forwarded-*` headers.
#[derive(Clone, Copy, Debug)]
pub struct Forwarding {
    /// The visitor's side of the connection is TLS.
    pub https: bool,
    /// The peer is a proxy of `trusted_proxies`: what it says about the
    /// original visitor is kept.
    pub trusted: bool,
    /// `forwarded_headers`: tell the backend who the visitor is.
    pub enabled: bool,
}

/// What applies to every request of one connection.
pub(crate) struct RequestRules {
    /// The host name this connection was routed by. `None`: any will do.
    host: Option<String>,
    /// Headers to set, configured ones first.
    inject: Vec<(String, String)>,
    /// Drop what the visitor says about addresses, schemes and hosts.
    strip: bool,
    /// The address to append to a trusted proxy's `X-Forwarded-For`.
    chain: Option<String>,
    /// The firewall's say on each request.
    visit: Option<Arc<Visit>>,
    /// What is not a request that can be followed is refused, or else passes with
    /// all that comes after it.
    strict: bool,
}

const FORWARDED_FOR: &str = "X-Forwarded-For";

impl RequestRules {
    /// `host` is the registered name; `authority` what the first request called
    /// it (it can carry a port). A header that is `configured`, in either form,
    /// is the operator's and is not set here.
    pub(crate) fn new(
        host: String,
        authority: &str,
        configured: &[(String, String)],
        visitor: IpAddr,
        forwarding: Forwarding,
    ) -> Self {
        let is_configured = |name: &str| {
            configured.iter().any(|(configured, _)| {
                overrides(
                    configured.trim_start_matches(ONLY_IF_MISSING),
                    name.as_bytes(),
                )
            })
        };
        let visitor = visitor.to_canonical().to_string();
        let mut inject = configured.to_vec();
        let mut chain = None;
        if forwarding.enabled {
            if !is_configured(FORWARDED_FOR) {
                if forwarding.trusted {
                    chain = Some(visitor.clone());
                } else {
                    inject.push((FORWARDED_FOR.into(), visitor.clone()));
                }
            }
            let proto = if forwarding.https { "https" } else { "http" };
            for (name, value) in [
                ("X-Forwarded-Proto", proto),
                ("X-Forwarded-Host", authority),
                ("X-Real-IP", &visitor),
            ] {
                if !is_configured(name) {
                    let form = if forwarding.trusted { "?" } else { "" };
                    inject.push((format!("{form}{name}"), value.to_string()));
                }
            }
        }
        RequestRules {
            host: Some(host),
            inject,
            strip: !forwarding.trusted,
            chain,
            visit: None,
            strict: true,
        }
    }

    /// For the visitors of a public port: requests are asked about, and pass as
    /// they are.
    pub(crate) fn of_port(visit: Arc<Visit>, strict: bool) -> Self {
        RequestRules {
            host: None,
            inject: Vec::new(),
            strip: false,
            chain: None,
            visit: Some(visit),
            strict,
        }
    }

    pub(crate) fn guarded_by(mut self, visit: Option<Arc<Visit>>) -> Self {
        self.visit = visit;
        self
    }

    /// The status line this complete head is refused with, if it is.
    pub(crate) fn refusal(&self, head: &[u8]) -> Option<&'static str> {
        self.check(head).err()
    }

    fn check<'h>(&self, head: &'h [u8]) -> Result<Checked<'h>, &'static str> {
        let line = request_line(head).ok_or(BAD_REQUEST)?;
        let minor = line.version[5..].strip_prefix(b"1.").ok_or(BAD_REQUEST)?;
        let mut host = None;
        let mut encoded = false;
        let mut upgrade = None;
        let mut expects = false;
        for (name, value) in header_lines(head) {
            // RFC 9112 §5.2: a folded line is refused, since backends disagree
            // on which header it belongs to.
            if matches!(name.first(), Some(b' ' | b'\t')) {
                return Err(BAD_REQUEST);
            }
            let Some(value) = value else { continue };
            // The headers that route and delimit must be spelled in the one way
            // every backend reads alike.
            for decisive in ["Host", "Content-Length", "Transfer-Encoding"] {
                if overrides(decisive, name.trim_ascii())
                    && !name.eq_ignore_ascii_case(decisive.as_bytes())
                {
                    return Err(BAD_REQUEST);
                }
            }
            if name.eq_ignore_ascii_case(b"host") {
                if host.replace(value).is_some() {
                    return Err(BAD_REQUEST);
                }
            } else if name.eq_ignore_ascii_case(b"transfer-encoding") {
                encoded = true;
            } else if name.eq_ignore_ascii_case(b"upgrade") {
                // HTTP/2 without TLS would carry requests nothing here reads.
                let h2c = value.windows(3).any(|w| w.eq_ignore_ascii_case(b"h2c"));
                upgrade = Some(upgrade == Some(false) || h2c).map(|h2c| !h2c);
            } else if name.eq_ignore_ascii_case(b"expect") {
                expects = true;
            }
        }
        if let Some(own) = &self.host {
            let host = host.ok_or(BAD_REQUEST)?;
            if !names_host(own, host) || !targets_host(own, &line)? {
                return Err(MISDIRECTED);
            }
        }
        let framing = framing(head);
        // A chunked HTTP/1.0 request has no meaning a backend must agree on.
        if framing == Framing::Unclear || encoded && minor == b"0" {
            return Err(BAD_REQUEST);
        }
        Ok(Checked {
            method: line.method,
            framing,
            switches: upgrade == Some(true) || line.method == b"CONNECT",
            h2c: upgrade == Some(false),
            expects,
        })
    }

    /// The head as the backend gets it.
    fn rewrite(&self, head: &[u8], checked: &Checked<'_>) -> Vec<u8> {
        let end = head.iter().rposition(|b| !matches!(b, b'\r' | b'\n'));
        let region = &head[..end.map_or(0, |at| at + 1)];
        let dropped = |name: &[u8]| {
            self.strip && about_the_visitor(name)
                || checked.h2c && (overrides("Upgrade", name) || overrides("HTTP2-Settings", name))
        };
        let Some(visitor) = &self.chain else {
            return rewrite_lines(region, &self.inject, dropped);
        };
        let mut chain = Vec::new();
        for (_, value) in header_lines(head)
            .filter(|(name, _)| overrides(FORWARDED_FOR, name.trim_ascii()))
            .filter_map(|(name, value)| Some((name, value?)))
        {
            chain.push(String::from_utf8_lossy(value).into_owned());
        }
        chain.push(visitor.clone());
        let mut inject = self.inject.clone();
        inject.push((FORWARDED_FOR.into(), chain.join(", ")));
        rewrite_lines(region, &inject, dropped)
    }
}

fn names_host(host: &str, authority: &[u8]) -> bool {
    let digits = authority.iter().rev().take_while(|b| b.is_ascii_digit());
    let without_port = &authority[..authority.len() - digits.count()];
    let name = without_port.strip_suffix(b":").unwrap_or(authority);
    name.eq_ignore_ascii_case(host.as_bytes())
}

/// An absolute request target names a host too, and takes precedence over
/// `Host` (RFC 9112 §3.2.2).
fn targets_host(host: &str, line: &RequestLine<'_>) -> Result<bool, &'static str> {
    let target = line.target;
    if target.starts_with(b"/") || target == b"*" || line.method == b"CONNECT" {
        return Ok(true);
    }
    let at = target
        .windows(3)
        .position(|w| w == b"://")
        .ok_or(BAD_REQUEST)?;
    let rest = &target[at + 3..];
    let end = rest.iter().position(|b| b"/?#".contains(b));
    Ok(names_host(host, &rest[..end.unwrap_or(rest.len())]))
}

/// `Forwarded`, `X-Real-IP` and every `X-Forwarded-*`: only a proxy has
/// something to say with them, and backends believe what they say.
fn about_the_visitor(name: &[u8]) -> bool {
    const PREFIX: &str = "X-Forwarded-";
    name.get(..PREFIX.len())
        .is_some_and(|start| overrides(PREFIX, start))
        || overrides("Forwarded", name)
        || overrides("X-Real-IP", name)
}

/// The header lines of `head`: name as written, and value unless the line has
/// no colon.
pub(crate) fn header_lines(head: &[u8]) -> impl Iterator<Item = (&[u8], Option<&[u8]>)> {
    head.split(|&b| b == b'\n')
        .skip(1)
        .map(|line| line.strip_suffix(b"\r").unwrap_or(line))
        .filter(|line| !line.is_empty())
        .map(|line| match memchr::memchr(b':', line) {
            Some(colon) => (&line[..colon], Some(line[colon + 1..].trim_ascii())),
            None => (line, None),
        })
}

/// What the rest of the relay needs to know of an accepted head.
struct Checked<'h> {
    method: &'h [u8],
    framing: Framing,
    /// What follows may not be HTTP: it waits for the response.
    switches: bool,
    /// Asks for HTTP/2 without TLS, which is not passed on.
    h2c: bool,
    /// Its body comes only if the backend, having seen the head, wants it.
    expects: bool,
}

// ─── The gate ────────────────────────────────────────────────────────────────

/// What to do after forwarding what [`RequestGate::feed`] returned.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Verdict {
    /// Read more.
    Continue,
    /// The rest of the input can only be judged after the next response.
    Await,
    /// Stop here and answer with this status line.
    Refuse(&'static str),
}

/// Lets through the requests that belong to this connection; see the module
/// documentation.
pub(crate) struct RequestGate<'a> {
    framer: Framer,
    rules: &'a RequestRules,
    exchange: &'a Exchange,
    /// The last request asked for a protocol switch.
    switching: bool,
    tunnel: bool,
    /// The current request, while the firewall looks at its body.
    inspected: Option<Inspected>,
}

/// A request whose body the firewall looks at. When it may be refused for that,
/// the backend does not see it before, or at least never sees it whole: half a
/// request does nothing.
struct Inspected {
    check: BodyCheck,
    /// What the backend has not got: the head, then the body as it came.
    held: Vec<u8>,
    /// Of the request, until the backend gets its head.
    method: Option<Method>,
    /// Nothing is held any more but the end.
    passing: bool,
}

/// Most bytes that wait for the firewall. It looks at far fewer: only chunks of
/// a byte or two, dressed up to be long, could make them this many.
const MAX_HELD: usize = 4 * MAX_HEAD;

impl<'a> RequestGate<'a> {
    pub(crate) fn new(rules: &'a RequestRules, exchange: &'a Exchange) -> Self {
        RequestGate {
            framer: Framer::strict(),
            rules,
            exchange,
            switching: false,
            tunnel: false,
            inspected: None,
        }
    }

    /// A request has started and is not complete.
    pub(crate) fn mid_message(&self) -> bool {
        self.framer.state != State::Head || !self.framer.head.is_empty()
    }

    /// The visitor is waited for with a request in hand, that the backend does
    /// not know of.
    pub(crate) fn is_holding(&self) -> bool {
        self.inspected.as_ref().is_some_and(|one| !one.passing)
    }

    /// What to forward of `input`, which is advanced past what was judged: a
    /// slice of it when it is all body (never copied), else the assembly in
    /// `scratch`. An empty `input` means that nothing comes for now: what is
    /// held is let go.
    pub(crate) fn feed<'s, 'i: 's>(
        &mut self,
        input: &mut &'i [u8],
        scratch: &'s mut Vec<u8>,
    ) -> (&'s [u8], Verdict) {
        scratch.clear();
        if input.is_empty() {
            self.let_go(scratch);
        }
        while !input.is_empty() {
            if self.tunnel {
                let bytes = std::mem::take(input);
                if scratch.is_empty() {
                    return (bytes, Verdict::Continue);
                }
                scratch.extend_from_slice(bytes);
            } else if self.framer.state == State::Head {
                match self.head(input, scratch) {
                    Verdict::Continue => {}
                    verdict => return (scratch, verdict),
                }
            } else {
                let inspected = &mut self.inspected;
                let used = self.framer.skip_with(input, |body| {
                    if let Some(inspected) = inspected {
                        inspected.check.take(body);
                    }
                });
                if self.framer.state == State::Opaque {
                    // From where the framing was still clear.
                    match self.lose(BAD_REQUEST, &[], scratch) {
                        Verdict::Continue => continue,
                        verdict => return (scratch, verdict),
                    }
                }
                let (body, rest) = input.split_at(used);
                *input = rest;
                match self.inspect(body, scratch) {
                    Ok(true) => {}
                    Ok(false) => continue,
                    Err(status) => return (scratch, Verdict::Refuse(status)),
                }
                if scratch.is_empty() && rest.is_empty() {
                    return (body, Verdict::Continue);
                }
                scratch.extend_from_slice(body);
            }
        }
        (scratch, Verdict::Continue)
    }

    fn head(&mut self, input: &mut &[u8], out: &mut Vec<u8>) -> Verdict {
        if self.framer.head.is_empty() {
            {
                let state = self.exchange.lock();
                if self.switching {
                    if state.tunnel {
                        self.tunnel = true;
                        return Verdict::Continue;
                    }
                    if state.followed && !state.waiting.is_empty() {
                        return Verdict::Await;
                    }
                    self.switching = false;
                }
                if state.waiting.len() >= MAX_WAITING {
                    return Verdict::Await;
                }
            }
            // Empty lines before a request line are ignored.
            if matches!(input[0], b'\r' | b'\n') {
                *input = &input[1..];
                return Verdict::Continue;
            }
        }
        let complete = self.framer.take_line(input);
        if self.framer.head.len() >= MAX_HEAD {
            let head = std::mem::take(&mut self.framer.head);
            return self.lose(HEAD_TOO_LARGE, &head, out);
        }
        if !complete {
            return Verdict::Continue;
        }
        let head = std::mem::take(&mut self.framer.head);
        let checked = match self.rules.check(&head) {
            Ok(checked) => checked,
            Err(status) => return self.lose(status, &head, out),
        };
        let check = match self.rules.visit.as_ref().map(|visit| visit.request(&head)) {
            Some(Ok(check)) => check,
            Some(Err(status)) => return Verdict::Refuse(status),
            None => None,
        };
        self.switching = checked.switches;
        self.framer.state = match checked.framing {
            Framing::Length(n) if n > 0 => State::Body(n),
            Framing::Chunked => State::ChunkSize,
            _ => State::Head,
        };
        let method = match checked.method {
            b"HEAD" => Method::Head,
            b"CONNECT" => Method::Connect,
            _ => Method::Other,
        };
        let head = self.rules.rewrite(&head, &checked);
        // Without a body there is nothing to look at.
        let Some(check) = check.filter(|_| self.framer.state != State::Head) else {
            self.expect_answer(method);
            out.extend_from_slice(&head);
            return Verdict::Continue;
        };
        self.inspected = Some(Inspected {
            // Whoever waits for a word of the backend gets it.
            passing: checked.expects || !check.may_refuse(),
            check,
            held: head,
            method: Some(method),
        });
        if !self.is_holding() {
            self.let_go(out);
        }
        Verdict::Continue
    }

    /// What comes now, `seen` included, is not a request that can be followed: it
    /// is refused with `status` or, where nobody is to be, passes.
    fn lose(&mut self, status: &'static str, seen: &[u8], out: &mut Vec<u8>) -> Verdict {
        if self.rules.strict {
            return Verdict::Refuse(status);
        }
        self.framer.state = State::Head;
        self.tunnel = true;
        self.exchange.lose_track();
        out.extend_from_slice(seen);
        Verdict::Continue
    }

    /// The backend is about to get a request.
    fn expect_answer(&self, method: Method) {
        let mut state = self.exchange.lock();
        // Nobody answers, in order, once the responses are not followed.
        if state.followed {
            state.waiting.push_back(method);
        }
    }

    /// Give up holding: the backend gets what there is, the check waits for the
    /// rest.
    fn let_go(&mut self, out: &mut Vec<u8>) {
        if let Some(inspected) = &mut self.inspected {
            inspected.passing = true;
            out.append(&mut inspected.held);
            if let Some(method) = inspected.method.take() {
                self.expect_answer(method);
            }
        }
    }

    /// Whether `body`, already taken by the check, goes to the backend now.
    fn inspect(&mut self, body: &[u8], out: &mut Vec<u8>) -> Result<bool, &'static str> {
        let ended = self.framer.state == State::Head;
        let Some(inspected) = &mut self.inspected else {
            return Ok(true);
        };
        if ended || inspected.check.is_complete() {
            self.judge(out)?;
            return Ok(true);
        }
        if inspected.passing {
            return Ok(true);
        }
        inspected.held.extend_from_slice(body);
        if inspected.held.len() > MAX_HELD {
            return Err(BAD_REQUEST);
        }
        Ok(false)
    }

    /// Ask the firewall about the body it was shown, and let the request go if
    /// it agrees.
    fn judge(&mut self, out: &mut Vec<u8>) -> Result<(), &'static str> {
        let Some(mut inspected) = self.inspected.take() else {
            return Ok(());
        };
        if let Some(visit) = &self.rules.visit {
            if let Err(status) = visit.body(inspected.check) {
                if inspected.method.is_none() {
                    self.exchange.withdraw_last();
                }
                return Err(status);
            }
        }
        out.append(&mut inspected.held);
        if let Some(method) = inspected.method {
            self.expect_answer(method);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::firewall::{admit, Firewall, Kind, Target};

    const HOST: &str = "app.b.test";

    fn rules(configured: &[(&str, &str)], trusted: bool, enabled: bool) -> RequestRules {
        let configured: Vec<_> = configured
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        RequestRules::new(
            HOST.into(),
            HOST,
            &configured,
            "::ffff:203.0.113.7".parse().unwrap(),
            Forwarding {
                https: true,
                trusted,
                enabled,
            },
        )
    }

    /// Nothing added or removed, so that only the checks show.
    fn plain() -> RequestRules {
        rules(&[], true, false)
    }

    /// What reaches the backend, and the verdict, for different cuts of the
    /// same input into reads.
    fn runs(rules: &RequestRules, input: &[u8]) -> [(String, Verdict); 6] {
        [1, 2, 3, 7, 64, 1 << 16].map(|step| {
            let exchange = Exchange::new();
            let mut gate = RequestGate::new(rules, &exchange);
            let mut out = Vec::new();
            let mut verdict = Verdict::Continue;
            for mut piece in input.chunks(step) {
                let mut scratch = Vec::new();
                let (bytes, next) = gate.feed(&mut piece, &mut scratch);
                out.extend_from_slice(bytes);
                verdict = next;
                if verdict != Verdict::Continue {
                    break;
                }
            }
            (String::from_utf8_lossy(&out).into_owned(), verdict)
        })
    }

    /// The same, when it must not depend on the cut.
    fn run(rules: &RequestRules, input: &[u8]) -> (String, Verdict) {
        let [first, others @ ..] = runs(rules, input);
        for other in others {
            assert_eq!(other, first);
        }
        first
    }

    const FIRST: &str = "GET /1 HTTP/1.1\r\nHost: app.b.test\r\n\r\n";

    /// The point of the whole module: a request on an open connection is held to
    /// the same name as the one that opened it, wherever it names a host.
    #[test]
    fn a_later_request_for_another_host_never_reaches_the_backend() {
        for (second, status) in [
            ("GET / HTTP/1.1\r\nHost: evil.test\r\n\r\n", MISDIRECTED),
            (
                "GET / HTTP/1.1\r\nHost: app.b.test.evil\r\n\r\n",
                MISDIRECTED,
            ),
            ("GET / HTTP/1.1\r\nHost: other.b.test\r\n\r\n", MISDIRECTED),
            ("GET / HTTP/1.1\r\nHost:\r\n\r\n", MISDIRECTED),
            (
                "GET / HTTP/1.1\r\nHost: evil:80@app.b.test\r\n\r\n",
                MISDIRECTED,
            ),
            (
                "GET http://evil.test/ HTTP/1.1\r\nHost: app.b.test\r\n\r\n",
                MISDIRECTED,
            ),
            (
                "GET http://evil.test?@app.b.test HTTP/1.1\r\nHost: app.b.test\r\n\r\n",
                MISDIRECTED,
            ),
            (
                "GET evil.test/ HTTP/1.1\r\nHost: app.b.test\r\n\r\n",
                BAD_REQUEST,
            ),
            ("GET / HTTP/1.1\r\n\r\n", BAD_REQUEST),
            (
                "GET / HTTP/1.1\r\nHost: app.b.test\r\nHost: evil.test\r\n\r\n",
                BAD_REQUEST,
            ),
            (
                "GET / HTTP/1.1\r\nHost: app.b.test\r\nHost : evil.test\r\n\r\n",
                BAD_REQUEST,
            ),
            ("GET / HTTP/1.1\nHost: evil.test\n\n", MISDIRECTED),
            ("PRI * HTTP/2.0\r\n\r\n", BAD_REQUEST),
            ("GET /\r\n\r\n", BAD_REQUEST),
        ] {
            let (out, verdict) = run(&plain(), format!("{FIRST}{second}").as_bytes());
            assert_eq!(verdict, Verdict::Refuse(status), "{second:?}");
            assert_eq!(out, FIRST, "{second:?}");
        }
    }

    #[test]
    fn every_way_to_write_this_host_is_accepted() {
        for request in [
            "GET / HTTP/1.1\r\nHost: APP.b.test:443\r\n\r\n",
            "GET / HTTP/1.0\r\nhost:app.b.test\r\n\r\n",
            "OPTIONS * HTTP/1.1\r\nHost: app.b.test\r\n\r\n",
            "GET https://App.b.test:8443/x?y=://evil HTTP/1.1\r\nHost: app.b.test\r\n\r\n",
            "GET /r?to=http://evil.test/ HTTP/1.1\r\nHost: app.b.test\r\n\r\n",
            "GET http://app.b.test HTTP/1.1\r\nHost: app.b.test\r\n\r\n",
        ] {
            let (out, verdict) = run(&plain(), format!("{FIRST}\r\n{request}").as_bytes());
            assert_eq!(verdict, Verdict::Continue, "{request:?}");
            assert_eq!(out, format!("{FIRST}{request}"));
        }
    }

    /// Two readings of where a message ends would let a request hide in the body
    /// of another.
    #[test]
    fn a_message_that_can_be_read_in_two_ways_is_refused() {
        for headers in [
            "Content-Length: 5\r\nTransfer-Encoding: chunked",
            "Content-Length: 5\r\nContent-Length: 6",
            "Content-Length: +5",
            "Content-Length : 5",
            "Content_Length: 5",
            "Transfer-Encoding : chunked",
            "Transfer_Encoding: chunked",
            "Transfer-Encoding: gzip",
            "Transfer-Encoding:\r\n chunked",
            "X: 1\r\n Content-Length: 5",
            "\tX: 1",
        ] {
            let request = format!("POST / HTTP/1.1\r\nHost: app.b.test\r\n{headers}\r\n\r\n");
            let (out, verdict) = run(&plain(), request.as_bytes());
            assert_eq!((out.as_str(), verdict), ("", Verdict::Refuse(BAD_REQUEST)));
        }
        let old = "POST / HTTP/1.0\r\nHost: app.b.test\r\nTransfer-Encoding: chunked\r\n\r\n";
        assert_eq!(
            run(&plain(), old.as_bytes()).1,
            Verdict::Refuse(BAD_REQUEST)
        );

        // The same inside a chunked body.
        let head = "POST / HTTP/1.1\r\nHost: app.b.test\r\nTransfer-Encoding: chunked\r\n\r\n";
        for body in [
            "3\nabc\r\n0\r\n\r\n",
            "3\r\nabcX\r\n0\r\n\r\n",
            "3;a\rb\r\nabc\r\n",
            "-3\r\n",
        ] {
            // What came before the mistake may have left already.
            for (_, verdict) in runs(&plain(), format!("{head}{body}").as_bytes()) {
                assert_eq!(verdict, Verdict::Refuse(BAD_REQUEST), "{body:?}");
            }
        }
        let whole = format!("{head}3;x=y\r\nabc\r\n0\r\nT: 1\r\n\r\n{FIRST}");
        assert_eq!(run(&plain(), whole.as_bytes()), (whole, Verdict::Continue));
    }

    /// A body is told apart by its framing: what it holds is not judged.
    #[test]
    fn a_body_that_looks_like_a_request_is_just_a_body() {
        let evil = "GET / HTTP/1.1\r\nHost: evil.test\r\n\r\n";
        let requests = format!(
            "POST / HTTP/1.1\r\nHost: app.b.test\r\nContent-Length: {}\r\n\r\n{evil}\
             POST / HTTP/1.1\r\nHost: app.b.test\r\nTransfer-Encoding: chunked\r\n\r\n\
             {:x}\r\n{evil}\r\n0\r\n\r\n{FIRST}",
            evil.len(),
            evil.len(),
        );
        assert_eq!(
            run(&plain(), requests.as_bytes()),
            (requests, Verdict::Continue)
        );
    }

    /// A CR alone ends a line for some backends: it must not carry a header past
    /// the checks.
    #[test]
    fn a_lone_cr_does_not_hide_a_header() {
        let request = b"GET / HTTP/1.1\r\nHost: app.b.test\r\nX: a\rHost: evil\r\n\r\n";
        assert_eq!(
            run(&plain(), request).0,
            "GET / HTTP/1.1\r\nHost: app.b.test\r\nX: a Host: evil\r\n\r\n"
        );
    }

    #[test]
    fn an_endless_head_is_refused() {
        let request = format!("{}X: {}", &FIRST[..FIRST.len() - 2], "a".repeat(MAX_HEAD));
        assert_eq!(
            run(&plain(), request.as_bytes()),
            (String::new(), Verdict::Refuse(HEAD_TOO_LARGE))
        );
    }

    const SPOOFED: &str = "GET /1 HTTP/1.1\r\nHost: app.b.test\r\nX-Forwarded-For: 1.2.3.4\r\n\
        x_forwarded_proto: gopher\r\nX-Forwarded-User: root\r\nForwarded: for=1.2.3.4\r\n\
        X-Real-Ip: 1.2.3.4\r\nX-Other: 1\r\n\r\n";

    /// On every request, not only the first of the connection.
    #[test]
    fn the_backend_is_told_the_real_visitor() {
        let told = "GET /1 HTTP/1.1\r\nHost: app.b.test\r\nX-Other: 1\r\nX-A: 1\r\n\
            X-Forwarded-For: 203.0.113.7\r\nX-Forwarded-Proto: https\r\n\
            X-Forwarded-Host: app.b.test\r\nX-Real-IP: 203.0.113.7\r\n\r\n";
        let (out, _) = run(
            &rules(&[("X-A", "1")], false, true),
            format!("{SPOOFED}{SPOOFED}").as_bytes(),
        );
        assert_eq!(out, format!("{told}{told}"));

        // Turned off, the visitor still cannot write them.
        let (out, _) = run(&rules(&[], false, false), SPOOFED.as_bytes());
        assert_eq!(
            out,
            "GET /1 HTTP/1.1\r\nHost: app.b.test\r\nX-Other: 1\r\n\r\n"
        );
    }

    /// A header the operator configures is the operator's, in either form.
    #[test]
    fn a_configured_forwarded_header_wins() {
        let configured = [("X-Forwarded-Proto", "http"), ("?X-Real-IP", "0.0.0.0")];
        let (out, _) = run(&rules(&configured, false, true), SPOOFED.as_bytes());
        assert!(out.contains("\r\nX-Forwarded-Proto: http\r\nX-Real-IP: 0.0.0.0\r\n"));
        assert_eq!(out.matches("X-Real-IP").count(), 1);
        assert_eq!(out.matches("X-Forwarded-Proto").count(), 1);
    }

    #[test]
    fn a_trusted_proxy_is_believed_and_added_to_the_chain() {
        let (out, _) = run(&rules(&[], true, true), SPOOFED.as_bytes());
        for kept in [
            "x_forwarded_proto: gopher",
            "Forwarded: for=1.2.3.4",
            "X-Real-Ip: 1.2.3.4",
        ] {
            assert!(out.contains(kept), "{kept}: {out}");
        }
        assert!(
            out.contains("X-Forwarded-For: 1.2.3.4, 203.0.113.7\r\n"),
            "{out}"
        );
        assert_eq!(out.matches("X-Forwarded-For").count(), 1);
        let (out, _) = run(&rules(&[], true, true), FIRST.as_bytes());
        assert!(out.contains("X-Forwarded-For: 203.0.113.7\r\n"), "{out}");
        assert!(out.contains("X-Forwarded-Proto: https\r\n"), "{out}");
    }

    fn feed(gate: &mut RequestGate<'_>, input: &[u8]) -> (Vec<u8>, Verdict, usize) {
        let mut rest = input;
        let mut scratch = Vec::new();
        let (bytes, verdict) = gate.feed(&mut rest, &mut scratch);
        (bytes.to_vec(), verdict, rest.len())
    }

    fn respond(exchange: &Exchange, status: u16) {
        exchange.answer(status);
        exchange.responded(&Framer::new());
    }

    /// The bytes after an upgrade request are judged once the backend has
    /// answered: frames if it accepted, a request like any other if it did not.
    #[test]
    fn what_follows_an_upgrade_waits_for_the_answer() {
        let rules = plain();
        let upgrade = "GET /ws HTTP/1.1\r\nHost: app.b.test\r\nUpgrade: websocket\r\n\r\n";
        let next = "GET / HTTP/1.1\r\nHost: evil.test\r\n\r\n";
        for (status, expected) in [
            (101, (next.as_bytes().to_vec(), Verdict::Continue, 0)),
            (400, (Vec::new(), Verdict::Refuse(MISDIRECTED), 0)),
        ] {
            let exchange = Exchange::new();
            let mut gate = RequestGate::new(&rules, &exchange);
            let both = format!("{upgrade}{next}");
            assert_eq!(
                feed(&mut gate, both.as_bytes()),
                (upgrade.as_bytes().to_vec(), Verdict::Await, next.len())
            );
            respond(&exchange, status);
            assert_eq!(feed(&mut gate, next.as_bytes()), expected, "{status}");
        }
    }

    /// Accepted, it would carry requests that nothing here reads.
    #[test]
    fn an_upgrade_to_clear_text_http2_is_not_passed_on() {
        let request = "GET / HTTP/1.1\r\nHost: app.b.test\r\nUpgrade: H2C\r\n\
            HTTP2-Settings: AAMAAABkAAQAAP__\r\nX: 1\r\n\r\n";
        assert_eq!(
            run(&plain(), request.as_bytes()),
            (
                "GET / HTTP/1.1\r\nHost: app.b.test\r\nX: 1\r\n\r\n".into(),
                Verdict::Continue
            )
        );
    }

    #[test]
    fn pipelined_requests_wait_when_too_many_are_unanswered() {
        let rules = plain();
        let exchange = Exchange::new();
        let mut gate = RequestGate::new(&rules, &exchange);
        let (_, verdict, left) = feed(&mut gate, FIRST.repeat(MAX_WAITING + 1).as_bytes());
        assert_eq!((verdict, left), (Verdict::Await, FIRST.len()));
        respond(&exchange, 200);
        assert_eq!(feed(&mut gate, FIRST.as_bytes()).1, Verdict::Continue);
    }

    /// The rules of `plain`, with a firewall.
    fn guarded(firewall: &str) -> (tempfile::TempDir, RequestRules) {
        let dir = tempfile::tempdir().unwrap();
        let firewall = Firewall::still(dir.path(), &[("vhosts/app.yml", firewall)]);
        let target = Target::new(Kind::Vhost, "app");
        let peer = "203.0.113.7:4321".parse().unwrap();
        let visit = admit(Some(&Arc::new(firewall)), target, peer, None, b"").unwrap();
        (dir, plain().guarded_by(visit))
    }

    const BLOCK: &str = "waf: {core: {action: block, rules: {
        NoUserAgent_HEADER: disabled, SizeRestrictions_BODY: count}}}";
    const FORBIDDEN: Verdict = Verdict::Refuse("403 Forbidden");
    const ATTACK: &str = "q=<script>alert(1)</script>";

    fn post(body: &str) -> String {
        let length = body.len();
        format!("POST / HTTP/1.1\r\nHost: app.b.test\r\nContent-Length: {length}\r\n\r\n{body}")
    }

    fn post_chunks(chunks: &[&str]) -> String {
        let mut text = "POST / HTTP/1.1\r\nHost: app.b.test\r\n".to_string();
        text += "Transfer-Encoding: chunked\r\n\r\n";
        for chunk in chunks {
            text += &format!("{:x};x=<script>\r\n{chunk}\r\n", chunk.len());
        }
        text + "0\r\nTrailer: 1\r\n\r\n"
    }

    /// Of a request that is refused for its body, the backend gets nothing.
    #[test]
    fn a_body_is_held_until_the_firewall_has_seen_it() {
        let (_dir, rules) = guarded(BLOCK);
        let (some, lots) = ("a".repeat(5_000), "a".repeat(50_000));
        for attack in [
            post(ATTACK),
            post(&format!("{some}{ATTACK}")),
            post(&format!("{some}{ATTACK}{lots}")),
            post_chunks(&[ATTACK]),
            post_chunks(&["q=<scr", "ipt>al", "ert(1)</script>"]),
            post_chunks(&[&some, ATTACK, &lots]),
        ] {
            let (out, verdict) = run(&rules, format!("{FIRST}{attack}{FIRST}").as_bytes());
            assert_eq!((out.as_str(), verdict), (FIRST, FORBIDDEN));
        }
    }

    /// Whatever is held and looked at, the backend gets what the visitor sent.
    #[test]
    fn an_honest_body_arrives_as_it_was() {
        let (some, lots) = ("a".repeat(5_000), "a".repeat(50_000));
        let window = "b".repeat(8 * 1024);
        // Not looked at that far.
        let late = format!("{window}{ATTACK}");
        let honest = [
            post("q=hello"),
            post(""),
            post(&lots),
            post(&window),
            post(&late),
            post_chunks(&["q=", "hello"]),
            post_chunks(&[&some, &some, &lots]),
            post_chunks(&[&window]),
            post_chunks(&[]),
        ];
        let all = honest.map(|request| request + FIRST).concat();
        for firewall in [BLOCK, "waf: {core: count}", "allow: [any]"] {
            let (_dir, rules) = guarded(firewall);
            assert!(run(&rules, all.as_bytes()) == (all.clone(), Verdict::Continue));
        }
        // Not even an attack is, when it is only counted.
        for firewall in ["waf: {core: count}", "mode: monitor\nwaf: {core: block}"] {
            let (_dir, rules) = guarded(firewall);
            let attack = post(ATTACK) + &post_chunks(&[ATTACK]) + FIRST;
            assert_eq!(run(&rules, attack.as_bytes()), (attack, Verdict::Continue));
        }
    }

    /// The first request is judged when it is read, before anything is spent on
    /// it, and once: not again when it comes by here.
    #[test]
    fn a_request_judged_before_its_time_is_not_judged_twice() {
        let dir = tempfile::tempdir().unwrap();
        let file = "rate-limit: {requests: 1, per: 1h}";
        for blank in ["", "\r\n", "\n\r\n\n"] {
            for end in ["\r\n\r\n", "\n\r\n", "\n\n"] {
                let files = [("vhosts/app.yml", file)];
                let firewall = Arc::new(Firewall::still(dir.path(), &files));
                let first = FIRST.trim_end();
                let read = format!("{blank}{first}{end}{FIRST}");
                let target = Target::new(Kind::Vhost, "app");
                let peer = "203.0.113.7:4321".parse().unwrap();
                let visit = admit(Some(&firewall), target, peer, None, read.as_bytes());
                let rules = plain().guarded_by(visit.unwrap());
                let exchange = Exchange::new();
                let mut gate = RequestGate::new(&rules, &exchange);
                // The next one is judged by itself.
                let (out, verdict, _) = feed(&mut gate, read.as_bytes());
                assert_eq!(out.trim_ascii_end(), first.as_bytes(), "{read:?}");
                assert!(matches!(verdict, Verdict::Refuse(line) if line.starts_with("429 ")));
            }
        }
    }

    /// A visitor that stops is not kept waiting, and never gets a whole request
    /// past the firewall.
    #[test]
    fn a_slow_body_passes_but_for_its_end() {
        let (_dir, rules) = guarded(BLOCK);
        for (attack, answered) in [
            (post(ATTACK), false),
            (post(ATTACK), true),
            (post_chunks(&[ATTACK]), false),
        ] {
            let attack = attack.as_bytes();
            let exchange = Exchange::new();
            let mut gate = RequestGate::new(&rules, &exchange);
            let (start, end) = attack.split_at(attack.len() - 10);
            let (start, middle) = start.split_at(start.len() - 10);
            let nothing = (Vec::new(), Verdict::Continue, 0);
            assert_eq!(feed(&mut gate, start), nothing);
            assert!(gate.is_holding() && gate.mid_message());
            assert!(exchange.lock().waiting.is_empty(), "nobody is to answer");

            let pause = feed(&mut gate, b"");
            assert_eq!(pause, (start.to_vec(), Verdict::Continue, 0));
            assert!(!gate.is_holding() && gate.mid_message());
            assert_eq!(exchange.lock().waiting.len(), 1);
            let next = feed(&mut gate, middle);
            assert_eq!(next, (middle.to_vec(), Verdict::Continue, 0));
            assert_eq!(feed(&mut gate, b""), nothing);

            if answered {
                respond(&exchange, 413);
            }
            assert_eq!(feed(&mut gate, end), (Vec::new(), FORBIDDEN, 0));
            exchange.end(End::Refused("403 Forbidden"));
            // Two answers to one request would be read as the answer to another.
            let expected = match answered {
                true => End::Finished,
                false => End::Refused("403 Forbidden"),
            };
            let state = exchange.lock();
            assert!(state.waiting.is_empty());
            assert_eq!(state.end, Some(expected));
        }
    }

    /// Who asks the backend before sending a body is not answered by silence.
    #[test]
    fn a_body_that_waits_for_a_word_is_not_held() {
        let expect = "Expect: 100-continue\r\nContent-Length";
        let attack = post(ATTACK).replace("Content-Length", expect);
        let (head, body) = attack.split_at(attack.len() - ATTACK.len());
        let (_dir, rules) = guarded(BLOCK);
        let exchange = Exchange::new();
        let mut gate = RequestGate::new(&rules, &exchange);
        let first = feed(&mut gate, head.as_bytes());
        assert_eq!(first, (head.into(), Verdict::Continue, 0));
        assert_eq!(exchange.lock().waiting.len(), 1);
        assert_eq!(feed(&mut gate, body.as_bytes()), (Vec::new(), FORBIDDEN, 0));
        assert!(exchange.lock().waiting.is_empty());
    }

    /// Chunks of a byte, dressed up to be long, do not fill the memory.
    #[test]
    fn what_is_held_has_a_limit() {
        let (_dir, rules) = guarded(BLOCK);
        let head = post_chunks(&[]);
        let head = head.trim_end_matches("0\r\nTrailer: 1\r\n\r\n");
        let chunk = format!("1;{}\r\na\r\n", "x".repeat(1_000));
        let exchange = Exchange::new();
        let mut gate = RequestGate::new(&rules, &exchange);
        assert_eq!(feed(&mut gate, head.as_bytes()).1, Verdict::Continue);
        let mut sent = 0;
        while feed(&mut gate, chunk.as_bytes()).1 == Verdict::Continue {
            sent += chunk.len();
            assert!(sent <= MAX_HELD);
        }
        assert!(exchange.lock().waiting.is_empty());
    }

    /// The rules of a port that has `paths`.
    fn of_port(strict: bool) -> (tempfile::TempDir, RequestRules) {
        let dir = tempfile::tempdir().unwrap();
        let file = "paths: [{path: /admin, deny: [any]}]";
        let firewall = Arc::new(Firewall::still(dir.path(), &[("ports/80.yml", file)]));
        let target = Target::new(Kind::Port, "80");
        let visit = admit(
            Some(&firewall),
            target,
            "1.2.3.4:5".parse().unwrap(),
            None,
            b"",
        );
        (dir, RequestRules::of_port(visit.unwrap().unwrap(), strict))
    }

    /// A port has no name, so any will do; the rest is as strict as on a vhost.
    #[test]
    fn requests_to_a_port_pass_as_they_are() {
        let (_dir, rules) = of_port(true);
        let requests = [
            "GET / HTTP/1.0\r\n\r\n",
            "GET /x HTTP/1.1\r\nHost: a.example:3500\r\nX-Real-IP: 9.9.9.9\r\n\r\n",
            "GET http://b.example/ HTTP/1.1\r\nHost: c\r\nx-lower: \t kept \r\n\r\n",
            "POST /p HTTP/1.1\r\nContent-Length: 3\r\n\r\nabc",
        ]
        .concat();
        let all = run(&rules, requests.as_bytes());
        assert_eq!(all, (requests.clone(), Verdict::Continue));
        for (last, status) in [
            ("GET /admin HTTP/1.1\r\n\r\n", "403 Forbidden"),
            ("GET http://x/admin/ HTTP/1.1\r\n\r\n", "403 Forbidden"),
            ("GET / HTTP/1.1\r\nHost: a\r\nHost: b\r\n\r\n", BAD_REQUEST),
            ("PRI * HTTP/2.0\r\n\r\n", BAD_REQUEST),
            ("NOT A REQUEST\r\n\r\n", BAD_REQUEST),
        ] {
            let (out, verdict) = run(&rules, format!("{requests}{last}").as_bytes());
            assert_eq!((out, verdict), (requests.clone(), Verdict::Refuse(status)));
        }
    }

    /// Where nobody is to be refused, what is not understood goes on, and all
    /// that follows with it.
    #[test]
    fn what_is_only_watched_is_never_changed() {
        let (_dir, rules) = of_port(false);
        let long = format!("GET / HTTP/1.1\r\nX: {}\r\n\r\n", "a".repeat(MAX_HEAD));
        let chunked = "POST / HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\nzz\r\n";
        for odd in [
            "PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n",
            "EHLO there\r\n\r\n",
            "GET / HTTP/1.1\r\nContent-Length: 1\r\nContent-Length: 2\r\n\r\nab",
            chunked,
            &long,
        ] {
            let all = format!("GET / HTTP/1.1\r\n\r\n{odd}\0 and \r\n more");
            assert!(run(&rules, all.as_bytes()) == (all, Verdict::Continue));
        }
        // Only the backend can tell when it is over.
        let exchange = Exchange::new();
        let mut gate = RequestGate::new(&rules, &exchange);
        feed(&mut gate, b"EHLO there\r\n\r\n");
        exchange.end(End::Finished);
        respond(&exchange, 200);
        assert!(!exchange.lock().idle());
        assert!(!gate.mid_message() && exchange.waits_for_visitor(false).is_none());
    }

    /// Whose turn it is decides whether silence ends the connection.
    #[test]
    fn silence_is_the_visitors_only_when_nothing_else_is_due() {
        let exchange = Exchange::new();
        assert!(exchange.waits_for_visitor(false).is_some());
        exchange.lock().waiting.push_back(Method::Other);
        // A slow answer is not the visitor's fault; an unfinished request is.
        assert!(exchange.waits_for_visitor(false).is_none());
        assert!(exchange.waits_for_visitor(true).is_some());
        // Nor is a response in progress, however long.
        let mut framer = Framer::new();
        framer.state = State::ChunkSize;
        exchange.answer(200);
        exchange.responded(&framer);
        assert!(exchange.waits_for_visitor(false).is_none());
        assert!(exchange.waits_for_visitor(true).is_none());
        exchange.responded(&Framer::new());
        assert!(exchange.waits_for_visitor(false).is_some());
        // A WebSocket can stay silent.
        exchange.answer(101);
        assert!(exchange.waits_for_visitor(false).is_none());
    }
}
