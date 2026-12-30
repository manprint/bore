//! The message framing of one HTTP/1.x direction, followed without buffering
//! bodies: only heads, chunk-size lines and trailers are held.
//!
//! Shared by the header injection ([`crate::http_inject`]) and the access log
//! ([`crate::weblog`]), which must agree on where each message ends.

/// Largest head that is followed; past it the framing is given up.
pub(crate) const MAX_HEAD: usize = 64 * 1024;

/// Requests that may wait for their response before no more are remembered: far
/// more than any client pipelines, and a bound on the queue when the responses
/// are no longer followed.
pub(crate) const MAX_WAITING: usize = 1024;

/// Largest chunk-size or trailer line.
const MAX_LINE: usize = 8 * 1024;

/// How the bytes after a head are delimited.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Framing {
    /// Neither `Content-Length` nor `Transfer-Encoding`.
    Undeclared,
    Length(u64),
    Chunked,
    /// Contradictory or unreadable.
    Unclear,
}

pub(crate) fn framing(head: &[u8]) -> Framing {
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
pub(crate) enum State {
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
pub(crate) struct Framer {
    pub(crate) state: State,
    /// The head being collected; empty between heads.
    pub(crate) head: Vec<u8>,
    line: Vec<u8>,
    /// Body bytes seen in total, chunk framing excluded.
    pub(crate) payload: u64,
    /// Give up on chunk framing that some recipients read differently.
    strict: bool,
}

impl Framer {
    pub(crate) fn new() -> Self {
        Framer {
            state: State::Head,
            head: Vec::new(),
            line: Vec::new(),
            payload: 0,
            strict: false,
        }
    }

    /// For what is checked rather than observed: a chunk line or the end of a
    /// chunk that is not delimited by exactly one CRLF is not followed.
    pub(crate) fn strict() -> Self {
        Framer {
            strict: true,
            ..Framer::new()
        }
    }

    /// Move `input`, up to and including its next line feed, into the head.
    /// `true` when that completes the head: an empty line, ended by CRLF or by
    /// the bare LF that some origins send and every recipient accepts.
    pub(crate) fn take_line(&mut self, input: &mut &[u8]) -> bool {
        let end = memchr::memchr(b'\n', input).map_or(input.len(), |at| at + 1);
        let (line, rest) = input.split_at(end);
        self.head.extend_from_slice(line);
        *input = rest;
        ends_head(&self.head)
    }

    /// Stop interpreting, and release what was held for it.
    pub(crate) fn give_up(&mut self) {
        self.state = State::Opaque;
        self.head = Vec::new();
        self.line = Vec::new();
    }

    /// How many bytes at the start of `input` belong to the current body. Stops
    /// at the next head, or where the framing is lost.
    pub(crate) fn skip(&mut self, input: &[u8]) -> usize {
        self.skip_with(input, |_| {})
    }

    /// As `skip`, handing over the body itself, without the framing of chunks.
    pub(crate) fn skip_with(&mut self, input: &[u8], mut body: impl FnMut(&[u8])) -> usize {
        let mut at = 0;
        while at < input.len() {
            match self.state {
                State::Head | State::Opaque => break,
                State::Body(left) | State::ChunkData(left) => {
                    let take = left.min((input.len() - at) as u64);
                    let taken = &input[at..at + take as usize];
                    at += take as usize;
                    if self.strict
                        && matches!(self.state, State::ChunkData(_))
                        && !ends_like_a_chunk(taken, left - take)
                    {
                        self.state = State::Opaque;
                        break;
                    }
                    // The last two bytes of a chunk are its CRLF.
                    let framing = if matches!(self.state, State::Body(_)) {
                        0
                    } else {
                        2
                    };
                    let payload = take.min(left.saturating_sub(framing));
                    self.payload += payload;
                    body(&taken[..payload as usize]);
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
        let bare = self.line.strip_suffix(b"\r\n");
        if self.strict && bare.is_none_or(|line| line.contains(&b'\r')) {
            self.state = State::Opaque;
            return;
        }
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

/// Whether the last bytes of `taken`, with `left` still to come, agree with the
/// CRLF that ends a chunk.
fn ends_like_a_chunk(taken: &[u8], left: u64) -> bool {
    let expected: &[u8] = match left {
        0 => b"\r\n",
        1 => b"\r",
        _ => return true,
    };
    let seen = &taken[taken.len().saturating_sub(expected.len())..];
    expected.ends_with(seen)
}

/// A byte some server splits a request line on: the ASCII blanks, plus what
/// Python's `str.split()` also treats as space in a latin-1 line (FS/GS/RS/US,
/// NEL, NBSP).
pub(crate) fn is_blank(b: u8) -> bool {
    matches!(b, b'\t' | 0x0b | 0x0c | b' ' | 0x1c..=0x1f | 0x85 | 0xa0)
}

/// The three parts of a request line, split as a lenient server would: the log
/// must show a request the backend served even when it is not strictly valid.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct RequestLine<'a> {
    pub(crate) method: &'a [u8],
    pub(crate) target: &'a [u8],
    pub(crate) version: &'a [u8],
}

fn ends_head(bytes: &[u8]) -> bool {
    bytes.ends_with(b"\n\r\n") || bytes.ends_with(b"\n\n")
}

/// The first request head in `bytes`, once all of it is there: without the empty
/// lines before it, which are ignored, and what comes after.
pub(crate) fn first_head(bytes: &[u8]) -> Option<&[u8]> {
    let start = bytes.iter().position(|b| !matches!(b, b'\r' | b'\n'))?;
    let bytes = &bytes[start..];
    memchr::memchr_iter(b'\n', bytes)
        .map(|at| &bytes[..=at])
        .find(|head| ends_head(head))
}

/// The request line at the start of `head`, or `None` when it does not name an
/// HTTP version, i.e. when these bytes are not HTTP/1.x.
pub(crate) fn request_line(head: &[u8]) -> Option<RequestLine<'_>> {
    let end = memchr::memchr(b'\n', head).unwrap_or(head.len());
    let line = trim_blank(&head[..end]);
    let at = line.iter().position(|&b| splits(b))?;
    let (method, rest) = line.split_at(at);
    let rest = trim_blank(rest);
    let at = rest.iter().rposition(|&b| splits(b)).map_or(0, |at| at + 1);
    let (target, version) = rest.split_at(at);
    version
        .get(..5)
        .is_some_and(|name| name.eq_ignore_ascii_case(b"HTTP/"))
        .then(|| RequestLine {
            method,
            target: trim_blank(target),
            version,
        })
}

fn splits(b: u8) -> bool {
    is_blank(b) || b == b'\r'
}

fn trim_blank(mut line: &[u8]) -> &[u8] {
    while let [first, rest @ ..] = line {
        if !splits(*first) {
            break;
        }
        line = rest;
    }
    while let [rest @ .., last] = line {
        if !splits(*last) {
            break;
        }
        line = rest;
    }
    line
}

/// Follows the requests of a connection.
pub(crate) struct RequestFramer(pub(crate) Framer);

impl RequestFramer {
    pub(crate) fn new() -> Self {
        RequestFramer(Framer::new())
    }

    /// Follow the next bytes sent towards the origin, handing every request
    /// head to `on_request`. A head that is too large is handed over cut, and
    /// nothing after it is followed.
    pub(crate) fn observe(&mut self, mut input: &[u8], mut on_request: impl FnMut(&[u8])) {
        let framer = &mut self.0;
        while !input.is_empty() {
            match framer.state {
                State::Opaque => return,
                State::Head => {
                    // Empty lines before a request line are ignored.
                    if framer.head.is_empty() && matches!(input[0], b'\r' | b'\n') {
                        input = &input[1..];
                        continue;
                    }
                    let complete = framer.take_line(&mut input);
                    // Judged when its first line is whole, so that a stream
                    // that is not HTTP is not collected any further.
                    let at_first_line =
                        memchr::memchr(b'\n', &framer.head) == Some(framer.head.len() - 1);
                    let cut = framer.head.len() >= MAX_HEAD;
                    if (at_first_line || cut) && request_line(&framer.head).is_none() {
                        framer.give_up();
                    } else if complete {
                        on_request(&framer.head);
                        framer.state = match framing(&framer.head) {
                            Framing::Undeclared | Framing::Length(0) => State::Head,
                            Framing::Length(n) => State::Body(n),
                            Framing::Chunked => State::ChunkSize,
                            Framing::Unclear => return framer.give_up(),
                        };
                        framer.head.clear();
                    } else if cut {
                        on_request(&framer.head);
                        framer.give_up();
                    }
                }
                _ => {
                    let used = framer.skip(input);
                    input = &input[used..];
                }
            }
        }
    }

    /// The requests after this point cannot be told apart.
    pub(crate) fn is_opaque(&self) -> bool {
        self.0.state == State::Opaque
    }
}

/// The status code of a response head.
pub(crate) fn status(head: &[u8]) -> Option<u16> {
    // `HTTP/1.1 200 ...`
    let code = head.split(|&b| b == b' ').nth(1)?.get(..3)?;
    std::str::from_utf8(code).ok()?.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// It is the same for whoever has it all at once, and for a gate that takes
    /// it line by line.
    #[test]
    fn the_first_head_ends_where_a_framer_ends_it() {
        let mut found = 0;
        for number in 0..3_usize.pow(9) {
            let letters = (0..9).map(|at| ['\r', '\n', 'a'][number / 3_usize.pow(at) % 3]);
            let text: String = letters.collect();
            let mut framer = Framer::new();
            let mut rest = text.trim_start_matches(['\r', '\n']).as_bytes();
            let mut complete = false;
            while !complete && !rest.is_empty() {
                complete = framer.take_line(&mut rest);
            }
            let expected = complete.then_some(framer.head.as_slice());
            assert_eq!(first_head(text.as_bytes()), expected, "{text:?}");
            found += usize::from(complete);
        }
        assert!(found > 1_000, "{found}");
    }

    #[test]
    fn a_request_line_is_split_like_a_lenient_server_does() {
        let parts = |line: &'static [u8]| {
            request_line(line).map(|l| (l.method.to_vec(), l.target.to_vec(), l.version.to_vec()))
        };
        let get = |target: &[u8]| Some((b"GET".to_vec(), target.to_vec(), b"HTTP/1.1".to_vec()));
        assert_eq!(parts(b"GET /x HTTP/1.1\r\nHost: a\r\n\r\n"), get(b"/x"));
        assert_eq!(parts(b" GET\x1c/x HTTP/1.1\n"), get(b"/x"));
        assert_eq!(parts(b"GET /a b HTTP/1.1\r\n"), get(b"/a b"));
        assert_eq!(parts(b"PING\r\n"), None);
        assert_eq!(parts(b"MAIL FROM:<a@b>\r\n"), None);
        assert_eq!(parts(b"\x16\x03\x01\x02\x00\n"), None);
    }

    /// Trailers belong to the message: the request after them is still seen.
    #[test]
    fn requests_are_followed_across_bodies_and_trailers() {
        let stream = b"POST /1 HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n\
              4\r\nGET \r\n0\r\nX-T: 1\r\n\r\n\
              POST /2 HTTP/1.1\r\nContent-Length: 3\r\n\r\nabc\
              GET /3 HTTP/1.1\nHost: a\n\nGET /4 HTTP/1.1\r\n\r\n";
        for step in [1, 2, 3, 7, 1 << 10] {
            let mut framer = RequestFramer::new();
            let mut seen = Vec::new();
            for piece in stream.chunks(step) {
                framer.observe(piece, |head| {
                    seen.push(
                        String::from_utf8_lossy(request_line(head).unwrap().target).into_owned(),
                    )
                });
            }
            assert_eq!(seen, ["/1", "/2", "/3", "/4"], "step {step}");
            assert_eq!(framer.0.payload, 7, "step {step}");
        }
    }

    #[test]
    fn what_is_not_http_is_given_up_at_its_first_line() {
        let mut framer = RequestFramer::new();
        framer.observe(b"PING\r\nPING\r\n", |_| panic!("not a request"));
        assert!(framer.is_opaque() && framer.0.head.capacity() == 0);
    }

    /// A head past the limit is still reported once, then nothing is followed.
    #[test]
    fn an_endless_head_is_reported_and_released() {
        let mut framer = RequestFramer::new();
        let mut seen = 0;
        framer.observe(b"GET /big HTTP/1.1\r\n", |_| seen += 1);
        for _ in 0..MAX_HEAD / 16 + 1 {
            framer.observe(b"X-Padding: 1234\n", |head| {
                assert_eq!(request_line(head).unwrap().target, b"/big");
                seen += 1;
            });
        }
        assert_eq!(seen, 1);
        assert!(framer.is_opaque() && framer.0.head.capacity() == 0);
    }
}
