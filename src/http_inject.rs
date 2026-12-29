//! Response-header injection on every response of an HTTP/1.x connection.
//!
//! Only response heads are rewritten; every other byte leaves as it arrived.
//! Finding the next head needs the framing of the previous message, and the
//! request method (the answer to a `HEAD` declares a length and has no body),
//! so both directions are followed.
//!
//! Two rules keep a surprise from corrupting or stalling a connection:
//! - when the framing cannot be told for certain, everything from there on is
//!   spliced untouched;
//! - nothing is ever held back unless it looks like a response head.

use std::borrow::Cow;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

/// Largest head held for rewriting; a larger one passes through.
const MAX_HEAD: usize = 64 * 1024;

/// Largest chunk-size or trailer line.
const MAX_LINE: usize = 8 * 1024;

/// What a request method changes about its response.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Method {
    Head,
    Connect,
    Other,
}

/// Methods of the requests still waiting for their response, oldest first.
type Methods = Arc<Mutex<VecDeque<Method>>>;

/// How the bytes after a head are delimited.
#[derive(Debug, PartialEq, Eq)]
enum Framing {
    /// Neither `Content-Length` nor `Transfer-Encoding`.
    Undeclared,
    Length(u64),
    Chunked,
    /// Contradictory or unreadable.
    Unclear,
}

fn framing(head: &[u8]) -> Framing {
    let mut length = None;
    let mut encoding = None;
    let mut start = 0;
    let lines = memchr::memchr_iter(b'\n', head).map(|end| {
        let line = &head[start..end];
        start = end + 1;
        line
    });
    for line in lines.skip(1) {
        let Some(colon) = memchr::memchr(b':', line) else {
            continue;
        };
        let (name, value) = (&line[..colon], line[colon + 1..].trim_ascii());
        if name.eq_ignore_ascii_case(b"content-length") {
            let parsed = std::str::from_utf8(value)
                .ok()
                .filter(|v| v.bytes().all(|b| b.is_ascii_digit()))
                .and_then(|v| v.parse::<u64>().ok());
            match parsed {
                Some(n) if length.is_none_or(|previous| previous == n) => length = Some(n),
                _ => return Framing::Unclear,
            }
        } else if name.eq_ignore_ascii_case(b"transfer-encoding") {
            // The last coding of the last field is the one that frames.
            encoding = Some(
                value
                    .rsplit(|&b| b == b',')
                    .next()
                    .is_some_and(|last| last.trim_ascii().eq_ignore_ascii_case(b"chunked")),
            );
        }
    }
    match (encoding, length) {
        (Some(true), None) => Framing::Chunked,
        (Some(_), _) => Framing::Unclear,
        (None, Some(n)) => Framing::Length(n),
        (None, None) => Framing::Undeclared,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    /// Expecting the next head.
    Head,
    /// Bytes left of a `Content-Length` body.
    Body(u64),
    ChunkSize,
    /// Bytes left of a chunk, its closing CRLF included.
    ChunkData(u64),
    Trailer,
    /// Nothing more is interpreted.
    Opaque,
}

/// The message framing of one direction.
struct Framer {
    state: State,
    head: Vec<u8>,
    line: Vec<u8>,
}

impl Framer {
    fn new() -> Self {
        Framer {
            state: State::Head,
            head: Vec::new(),
            line: Vec::new(),
        }
    }

    /// Move `input`, up to and including its next line feed, into the head.
    /// `true` when that completes the head.
    fn take_line(&mut self, input: &mut &[u8]) -> bool {
        let end = memchr::memchr(b'\n', input).map_or(input.len(), |at| at + 1);
        let (line, rest) = input.split_at(end);
        self.head.extend_from_slice(line);
        *input = rest;
        self.head.ends_with(b"\r\n\r\n")
    }

    /// How many bytes at the start of `input` belong to the current body. Stops
    /// at the next head, or where the framing is lost.
    fn skip(&mut self, input: &[u8]) -> usize {
        let mut at = 0;
        while at < input.len() {
            match self.state {
                State::Head | State::Opaque => break,
                State::Body(left) | State::ChunkData(left) => {
                    let take = left.min((input.len() - at) as u64);
                    at += take as usize;
                    let left = left - take;
                    self.state = match self.state {
                        State::Body(_) if left == 0 => State::Head,
                        State::Body(_) => State::Body(left),
                        _ if left == 0 => State::ChunkSize,
                        _ => State::ChunkData(left),
                    };
                }
                State::ChunkSize | State::Trailer => {
                    let byte = input[at];
                    at += 1;
                    self.line.push(byte);
                    if byte == b'\n' {
                        self.end_line();
                    } else if self.line.len() > MAX_LINE {
                        self.state = State::Opaque;
                    }
                }
            }
        }
        at
    }

    fn end_line(&mut self) {
        let line = self.line.trim_ascii();
        self.state = if self.state == State::Trailer {
            if line.is_empty() {
                State::Head
            } else {
                State::Trailer
            }
        } else {
            let digits = line
                .split(|&b| b == b';')
                .next()
                .unwrap_or(&[])
                .trim_ascii();
            let size = std::str::from_utf8(digits)
                .ok()
                .filter(|d| !d.is_empty() && d.bytes().all(|b| b.is_ascii_hexdigit()))
                .and_then(|d| u64::from_str_radix(d, 16).ok());
            match size {
                Some(0) => State::Trailer,
                Some(n) => n.checked_add(2).map_or(State::Opaque, State::ChunkData),
                None => State::Opaque,
            }
        };
        self.line.clear();
    }
}

/// Follows the request direction, which it never changes, to learn which
/// responses answer a `HEAD` or a `CONNECT`.
pub(crate) struct RequestTracker {
    framer: Framer,
    methods: Methods,
}

impl RequestTracker {
    /// Record the requests in the next bytes sent towards the origin. Call it
    /// before forwarding them, so no response can overtake its request.
    pub(crate) fn observe(&mut self, mut input: &[u8]) {
        while !input.is_empty() {
            match self.framer.state {
                State::Opaque => return,
                State::Head => {
                    // Empty lines before a request line are ignored.
                    if self.framer.head.is_empty() && matches!(input[0], b'\r' | b'\n') {
                        input = &input[1..];
                        continue;
                    }
                    if self.framer.take_line(&mut input) {
                        self.end_head();
                    } else if self.framer.head.len() >= MAX_HEAD {
                        self.framer.state = State::Opaque;
                    }
                }
                _ => {
                    let used = self.framer.skip(input);
                    input = &input[used..];
                }
            }
        }
    }

    fn end_head(&mut self) {
        let head = std::mem::take(&mut self.framer.head);
        let method = match head.split(|b| b.is_ascii_whitespace()).next() {
            Some(b"HEAD") => Method::Head,
            Some(b"CONNECT") => Method::Connect,
            _ => Method::Other,
        };
        self.methods.lock().unwrap().push_back(method);
        self.framer.state = match framing(&head) {
            Framing::Undeclared | Framing::Length(0) => State::Head,
            Framing::Length(n) => State::Body(n),
            Framing::Chunked => State::ChunkSize,
            Framing::Unclear => State::Opaque,
        };
    }
}

/// Rewrites the head of every final response; see the module documentation.
pub(crate) struct ResponseInjector<'a> {
    framer: Framer,
    methods: Methods,
    inject: &'a [(String, String)],
}

/// The two halves of one connection's injection.
pub(crate) fn injection(inject: &[(String, String)]) -> (RequestTracker, ResponseInjector<'_>) {
    let methods = Methods::default();
    (
        RequestTracker {
            framer: Framer::new(),
            methods: Arc::clone(&methods),
        },
        ResponseInjector {
            framer: Framer::new(),
            methods,
            inject,
        },
    )
}

impl ResponseInjector<'_> {
    /// What to write for the next bytes read from the origin: `input` itself
    /// when nothing in it is rewritten (bodies are never copied), otherwise
    /// the assembly in `scratch`. One read gives at most one write, so a
    /// response head and its body still leave together. A partial head is kept
    /// until it completes.
    pub(crate) fn feed<'a>(&mut self, input: &'a [u8], scratch: &'a mut Vec<u8>) -> &'a [u8] {
        let mut rest = input;
        let Some(first) = self.next(&mut rest) else {
            return &[];
        };
        match (first, self.next(&mut rest)) {
            (Cow::Borrowed(bytes), None) => bytes,
            (first, second) => {
                scratch.clear();
                scratch.extend_from_slice(&first);
                let mut more = second;
                while let Some(bytes) = more {
                    scratch.extend_from_slice(&bytes);
                    more = self.next(&mut rest);
                }
                scratch
            }
        }
    }

    /// Bytes still held when the origin stops sending.
    pub(crate) fn finish(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.framer.head)
    }

    /// The next run of output for `input`, which is advanced past it.
    fn next<'i>(&mut self, input: &mut &'i [u8]) -> Option<Cow<'i, [u8]>> {
        while !input.is_empty() {
            match self.framer.state {
                State::Opaque => return Some(Cow::Borrowed(std::mem::take(input))),
                State::Head => {
                    if let Some(out) = self.collect_head(input) {
                        return Some(Cow::Owned(out));
                    }
                }
                _ => {
                    let used = self.framer.skip(input);
                    let (body, rest) = input.split_at(used);
                    *input = rest;
                    return Some(Cow::Borrowed(body));
                }
            }
        }
        None
    }

    fn collect_head(&mut self, input: &mut &[u8]) -> Option<Vec<u8>> {
        while let Some(&byte) = input.first() {
            if self.framer.head.is_empty() && matches!(byte, b'\r' | b'\n') {
                *input = &input[1..];
                return Some(vec![byte]);
            }
            let complete = self.framer.take_line(input);
            let head = &mut self.framer.head;
            let start = head.len().min(5);
            if head[..start] != b"HTTP/"[..start] || head.len() >= MAX_HEAD {
                self.framer.state = State::Opaque;
                return Some(std::mem::take(head));
            }
            if complete {
                return Some(self.end_head());
            }
        }
        None
    }

    fn end_head(&mut self) -> Vec<u8> {
        let head = std::mem::take(&mut self.framer.head);
        // `HTTP/1.1 200 ...`
        let status = head
            .split(|&b| b == b' ')
            .nth(1)
            .and_then(|code| std::str::from_utf8(code.get(..3)?).ok())
            .and_then(|code| code.parse::<u16>().ok());
        let Some(status) = status else {
            self.framer.state = State::Opaque;
            return head;
        };
        // An interim response answers nothing: the real one follows.
        if (100..200).contains(&status) && status != 101 {
            return head;
        }
        let method = self.methods.lock().unwrap().pop_front();
        let method = method.unwrap_or(Method::Other);
        let switches = status == 101 || method == Method::Connect && status / 100 == 2;
        self.framer.state = if switches {
            State::Opaque
        } else if method == Method::Head || status == 204 || status == 304 {
            State::Head
        } else {
            match framing(&head) {
                Framing::Length(0) => State::Head,
                Framing::Length(n) => State::Body(n),
                Framing::Chunked => State::ChunkSize,
                // Delimited by the close, or not to be trusted.
                Framing::Undeclared | Framing::Unclear => State::Opaque,
            }
        };
        crate::vhost::rewrite_head(&head, self.inject)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEAD_REQUEST: &[u8] = b"HEAD / HTTP/1.1\r\n\r\n";
    const GET_REQUEST: &[u8] = b"GET / HTTP/1.1\r\n\r\n";

    fn inject() -> Vec<(String, String)> {
        vec![("X-T".to_string(), "1".to_string())]
    }

    /// Feed `responses` in pieces of `step` bytes after `requests`.
    fn run(requests: &[u8], responses: &[u8], step: usize) -> Vec<u8> {
        let inject = inject();
        let (mut tracker, mut injector) = injection(&inject);
        for piece in requests.chunks(step) {
            tracker.observe(piece);
        }
        let mut out = Vec::new();
        let mut scratch = Vec::new();
        for piece in responses.chunks(step) {
            out.extend_from_slice(injector.feed(piece, &mut scratch));
        }
        out.extend_from_slice(&injector.finish());
        out
    }

    /// A body is handed back as the very slice that came in, and a head leaves
    /// in the same write as the bytes that follow it.
    #[test]
    fn bodies_are_not_copied_and_a_head_leaves_with_its_body() {
        let inject = inject();
        let (_, mut injector) = injection(&inject);
        let mut scratch = Vec::new();
        let first = b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\n\r\nab";
        assert_eq!(
            injector.feed(first, &mut scratch),
            b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\nX-T: 1\r\n\r\nab"
        );
        let body = b"cdef";
        let mut scratch = Vec::new();
        assert!(std::ptr::eq(injector.feed(body, &mut scratch), &body[..]));
    }

    /// The same output however the reads are cut.
    fn check(requests: &[u8], responses: &str, expected: &str) {
        for step in [1, 2, 3, 5, 7, 16, 64, 1 << 16] {
            let got = run(requests, responses.as_bytes(), step);
            assert_eq!(String::from_utf8_lossy(&got), expected, "step {step}");
        }
    }

    #[test]
    fn every_final_head_is_rewritten_across_all_framings() {
        let requests = [GET_REQUEST, GET_REQUEST, HEAD_REQUEST, GET_REQUEST].concat();
        check(
            &requests,
            "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok\
             HTTP/1.1 200 OK\r\nTransfer-Encoding: gzip, chunked\r\n\r\n2\r\nok\r\n0\r\n\r\n\
             HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\n\
             HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 204 No Content\r\n\r\n",
            "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nX-T: 1\r\n\r\nok\
             HTTP/1.1 200 OK\r\nTransfer-Encoding: gzip, chunked\r\nX-T: 1\r\n\r\n2\r\nok\r\n0\r\n\r\n\
             HTTP/1.1 200 OK\r\nContent-Length: 9\r\nX-T: 1\r\n\r\n\
             HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 204 No Content\r\nX-T: 1\r\n\r\n",
        );
    }

    /// Framing that cannot be trusted: the first head is still rewritten, the
    /// rest is left exactly as sent, even what looks like a response.
    #[test]
    fn unclear_framing_turns_the_connection_opaque() {
        let next = "HTTP/1.1 200 OK\r\n\r\n";
        for framing in [
            "Content-Length: 1\r\nContent-Length: 2",
            "Content-Length: 1\r\nTransfer-Encoding: chunked",
            "Content-Length: +1",
            "Transfer-Encoding: gzip",
            "Connection: close",
        ] {
            check(
                GET_REQUEST,
                &format!("HTTP/1.1 200 OK\r\n{framing}\r\n\r\n{next}"),
                &format!("HTTP/1.1 200 OK\r\n{framing}\r\nX-T: 1\r\n\r\n{next}"),
            );
        }
        let chunked = "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked";
        check(
            GET_REQUEST,
            &format!("{chunked}\r\n\r\nnot-a-size\r\n{next}"),
            &format!("{chunked}\r\nX-T: 1\r\n\r\nnot-a-size\r\n{next}"),
        );
    }

    #[test]
    fn a_switched_protocol_is_not_touched() {
        let after = "HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n";
        check(
            GET_REQUEST,
            &format!("HTTP/1.1 101 Switching Protocols\r\n\r\n{after}"),
            &format!("HTTP/1.1 101 Switching Protocols\r\nX-T: 1\r\n\r\n{after}"),
        );
        check(
            b"CONNECT a:1 HTTP/1.1\r\n\r\n",
            &format!("HTTP/1.1 200 OK\r\n\r\n{after}"),
            &format!("HTTP/1.1 200 OK\r\nX-T: 1\r\n\r\n{after}"),
        );
    }

    /// Bytes that are not a head must leave at once: holding them would stall a
    /// client that is waiting for them.
    #[test]
    fn what_is_not_a_head_is_never_held() {
        let inject = inject();
        let (_, mut injector) = injection(&inject);
        assert_eq!(injector.feed(b"ran", &mut Vec::new()), b"ran");

        // A head over the limit passes unrewritten.
        let big = format!("HTTP/1.1 200 OK\r\nX: {}\r\n\r\n", "a".repeat(MAX_HEAD));
        assert_eq!(run(GET_REQUEST, big.as_bytes(), 4096), big.as_bytes());
        // A partial head is delivered when the origin closes.
        assert_eq!(run(GET_REQUEST, b"HTTP/1.1 2", 3), b"HTTP/1.1 2");
    }

    /// A request body is skipped by its framing, so its bytes are never taken
    /// for a request line.
    #[test]
    fn request_bodies_are_not_mistaken_for_requests() {
        let requests = [
            &b"POST / HTTP/1.1\r\nContent-Length: 19\r\n\r\nHEAD / HTTP/1.1\r\n\r\n"[..],
            b"POST / HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n4\r\nHEAD\r\n0\r\n\r\n",
            HEAD_REQUEST,
        ]
        .concat();
        let ok = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok";
        let rewritten = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nX-T: 1\r\n\r\nok";
        // Third answer is to the real HEAD: no body, so the next head follows.
        let head = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n";
        let head_rewritten = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nX-T: 1\r\n\r\n";
        check(
            &requests,
            &format!("{ok}{ok}{head}{ok}"),
            &format!("{rewritten}{rewritten}{head_rewritten}{rewritten}"),
        );
    }
}
