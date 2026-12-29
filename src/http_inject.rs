//! Response-header injection on every response of an HTTP/1.x connection.
//!
//! Only response heads are rewritten; every other byte leaves as it arrived.
//! Finding the next head needs the framing of the previous message, and the
//! request method (the answer to a `HEAD` declares a length and has no body),
//! which the request direction ([`crate::http_requests`]) leaves in the
//! [`Exchange`].
//!
//! Two rules keep a surprise from corrupting or stalling a connection:
//! - when the framing cannot be told for certain, everything from there on is
//!   spliced untouched;
//! - nothing is ever held back unless it looks like a response head.

use std::borrow::Cow;

use crate::http_framing::{framing, status, Framer, Framing, State, MAX_HEAD};
use crate::http_requests::{Exchange, Method};

/// Rewrites the head of every final response; see the module documentation.
pub(crate) struct ResponseInjector<'a> {
    framer: Framer,
    exchange: &'a Exchange,
    inject: &'a [(String, String)],
}

impl<'a> ResponseInjector<'a> {
    pub(crate) fn new(exchange: &'a Exchange, inject: &'a [(String, String)]) -> Self {
        ResponseInjector {
            framer: Framer::new(),
            exchange,
            inject,
        }
    }

    /// What to write for the next bytes read from the origin: `input` itself
    /// when nothing in it is rewritten (bodies are never copied), otherwise
    /// the assembly in `scratch`. One read gives at most one write, so a
    /// response head and its body still leave together. A partial head is kept
    /// until it completes.
    pub(crate) fn feed<'i>(&mut self, input: &'i [u8], scratch: &'i mut Vec<u8>) -> &'i [u8] {
        let out = self.assemble(input, scratch);
        self.exchange.responded(&self.framer);
        out
    }

    fn assemble<'i>(&mut self, input: &'i [u8], scratch: &'i mut Vec<u8>) -> &'i [u8] {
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
        let Some(status) = status(&head) else {
            self.framer.state = State::Opaque;
            return head;
        };
        // An interim response answers nothing: the real one follows.
        if (100..200).contains(&status) && status != 101 {
            return head;
        }
        let (method, switches) = self.exchange.answer(status);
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
        if self.inject.is_empty() {
            return head;
        }
        crate::vhost::rewrite_response_head(&head, self.inject)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GET: Method = Method::Other;

    fn inject() -> Vec<(String, String)> {
        vec![("X-T".to_string(), "1".to_string())]
    }

    /// Feed `responses` to these requests in pieces of `step` bytes.
    fn run(requests: &[Method], responses: &[u8], step: usize) -> Vec<u8> {
        let inject = inject();
        let exchange = Exchange::expecting(requests);
        let mut injector = ResponseInjector::new(&exchange, &inject);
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
        let exchange = Exchange::new();
        let mut injector = ResponseInjector::new(&exchange, &inject);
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
    fn check(requests: &[Method], responses: &str, expected: &str) {
        for step in [1, 2, 3, 5, 7, 16, 64, 1 << 16] {
            let got = run(requests, responses.as_bytes(), step);
            assert_eq!(String::from_utf8_lossy(&got), expected, "step {step}");
        }
    }

    #[test]
    fn every_final_head_is_rewritten_across_all_framings() {
        check(
            &[GET, GET, Method::Head, GET],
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

    /// Some origins (CGI scripts, small devices) end header lines with a bare
    /// LF: such a head is a head, and must neither stall nor lose the headers.
    #[test]
    fn a_bare_lf_head_is_rewritten_and_never_held() {
        check(
            &[GET, GET],
            "HTTP/1.1 200 OK\nContent-Length: 2\n\nokHTTP/1.1 200 OK\r\nContent-Length: 2\n\r\nok",
            "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nX-T: 1\r\n\r\nok\
             HTTP/1.1 200 OK\r\nContent-Length: 2\r\nX-T: 1\r\n\r\nok",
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
                &[GET],
                &format!("HTTP/1.1 200 OK\r\n{framing}\r\n\r\n{next}"),
                &format!("HTTP/1.1 200 OK\r\n{framing}\r\nX-T: 1\r\n\r\n{next}"),
            );
        }
        let chunked = "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked";
        check(
            &[GET],
            &format!("{chunked}\r\n\r\nnot-a-size\r\n{next}"),
            &format!("{chunked}\r\nX-T: 1\r\n\r\nnot-a-size\r\n{next}"),
        );
    }

    #[test]
    fn a_switched_protocol_is_not_touched() {
        let after = "HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n";
        check(
            &[GET],
            &format!("HTTP/1.1 101 Switching Protocols\r\n\r\n{after}"),
            &format!("HTTP/1.1 101 Switching Protocols\r\nX-T: 1\r\n\r\n{after}"),
        );
        check(
            &[Method::Connect],
            &format!("HTTP/1.1 200 OK\r\n\r\n{after}"),
            &format!("HTTP/1.1 200 OK\r\nX-T: 1\r\n\r\n{after}"),
        );
    }

    /// Bytes that are not a head must leave at once: holding them would stall a
    /// client that is waiting for them.
    #[test]
    fn what_is_not_a_head_is_never_held() {
        let inject = inject();
        let exchange = Exchange::new();
        let mut injector = ResponseInjector::new(&exchange, &inject);
        assert_eq!(injector.feed(b"ran", &mut Vec::new()), b"ran");

        // A head over the limit passes unrewritten.
        let big = format!("HTTP/1.1 200 OK\r\nX: {}\r\n\r\n", "a".repeat(MAX_HEAD));
        assert_eq!(run(&[GET], big.as_bytes(), 4096), big.as_bytes());
        // A partial head is delivered when the origin closes.
        assert_eq!(run(&[GET], b"HTTP/1.1 2", 3), b"HTTP/1.1 2");
    }

    /// Without headers to set, a response passes byte for byte.
    #[test]
    fn nothing_to_inject_changes_nothing() {
        let exchange = Exchange::expecting(&[GET, GET]);
        let mut injector = ResponseInjector::new(&exchange, &[]);
        let sent = b"HTTP/1.1 200 OK\nx:1\nContent-Length: 2\n\nokHTTP/1.1 304 X\r\n\r\n";
        assert_eq!(injector.feed(sent, &mut Vec::new()), sent);
    }
}
