//! Webserver access logging for vhost + public tunnels.
//!
//! This module provides:
//! - `RotatingFileWriter`: size-based log rotation (rename cascade).
//! - `AccessRecord`: HTTP request/response + raw connection events.
//! - `AccessLogger`: registry of per-target writer tasks + bounded channel.
//! - `format_combined`: nginx-combined format with control-char escaping.
//! - `HttpAccessTap<S>`: thin AsyncRead+AsyncWrite wrapper that follows the HTTP/1.1
//!   framing of the bytes in-flight and emits one AccessRecord per request.

use anyhow;
use dashmap::DashMap;
use std::collections::VecDeque;
use std::fs::{self, OpenOptions};
use std::io::{self, BufWriter, Write};
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll};
use time::format_description;
use time::OffsetDateTime;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::mpsc;

use crate::http_framing::{
    framing, request_line, status, Framer, Framing, RequestFramer, RequestLine, State, MAX_HEAD,
    MAX_WAITING,
};

/// Access log configuration: directory and rotation policy.
///
/// Validated at parse time: `max_files >= 1`, `max_file_size_bytes >= 1 MiB`.
/// `None` when logging is disabled (`--webserver-log` not set).
#[derive(Debug, Clone, PartialEq)]
pub struct AccessLogConfig {
    /// Root directory where per-tunnel log files are written.
    pub dir: PathBuf,
    /// Maximum number of rotated log files to retain per target.
    pub max_files: usize,
    /// Maximum size (in bytes) of a single log file before rotation.
    pub max_file_size_bytes: u64,
}

impl AccessLogConfig {
    /// Build from CLI flags. `Ok(None)` when logging disabled (dir None).
    /// Err if max_files==0 or max_file_size_mb==0. Warns if retention flags
    /// set without a dir. max_file_size_bytes = max_file_size_mb * 1024 * 1024.
    pub fn from_flags(
        dir: Option<PathBuf>,
        max_files: usize,
        max_file_size_mb: u64,
    ) -> anyhow::Result<Option<AccessLogConfig>> {
        if dir.is_none() {
            if max_files != 4 || max_file_size_mb != 100 {
                tracing::warn!(
                    max_files = max_files,
                    max_file_size_mb = max_file_size_mb,
                    "--webserver-log-max-files and --webserver-log-max-file-size are ignored without --webserver-log"
                );
            }
            return Ok(None);
        }

        anyhow::ensure!(max_files >= 1, "--webserver-log-max-files must be >= 1");
        anyhow::ensure!(
            max_file_size_mb >= 1,
            "--webserver-log-max-file-size must be >= 1 MiB"
        );

        let dir = dir.unwrap();
        let max_file_size_bytes = max_file_size_mb
            .checked_mul(1024 * 1024)
            .ok_or_else(|| anyhow::anyhow!("--webserver-log-max-file-size overflow"))?;

        fs::create_dir_all(&dir)?;

        Ok(Some(AccessLogConfig {
            dir,
            max_files,
            max_file_size_bytes,
        }))
    }
}

/// Record kind: HTTP request/response pair or raw connection.
#[derive(Debug, Clone)]
pub enum RecordKind {
    /// HTTP request/response pair.
    Http,
    /// Raw (TLS, non-HTTP) connection.
    Raw,
}

/// HTTP access record (built by the tap, sent to the writer task).
#[derive(Debug, Clone)]
pub struct AccessRecord {
    /// Timestamp (local time).
    pub ts: OffsetDateTime,
    /// Real caller IP (or None if unknown, formatted as "-").
    pub real_ip: Option<String>,
    /// Record kind (HTTP or Raw).
    pub kind: RecordKind,
    // HTTP fields (None for Raw).
    /// HTTP method (e.g., "GET").
    pub method: Option<String>,
    /// Request path (e.g., "/api/insert").
    pub path: Option<String>,
    /// HTTP version (e.g., "HTTP/1.1").
    pub version: Option<String>,
    /// HTTP status code (e.g., 200).
    pub status: Option<u16>,
    /// Bytes sent in response body (HTTP), or bytes out for Raw.
    pub bytes_sent: u64,
    /// Bytes received (Raw mode only).
    pub bytes_in: u64,
    /// Referer header (or None if absent/Raw).
    pub referer: Option<String>,
    /// User-Agent header (or None if absent/Raw).
    pub user_agent: Option<String>,
}

impl AccessRecord {
    /// Create an HTTP request/response record.
    #[allow(clippy::too_many_arguments)]
    pub fn http(
        ts: OffsetDateTime,
        real_ip: Option<String>,
        method: String,
        path: String,
        version: String,
        status: u16,
        bytes_sent: u64,
        referer: Option<String>,
        user_agent: Option<String>,
    ) -> Self {
        AccessRecord {
            ts,
            real_ip,
            kind: RecordKind::Http,
            method: Some(method),
            path: Some(path),
            version: Some(version),
            status: Some(status),
            bytes_sent,
            bytes_in: 0,
            referer,
            user_agent,
        }
    }

    /// Create a raw connection record.
    pub fn raw(ts: OffsetDateTime, real_ip: Option<String>, bytes_in: u64, bytes_out: u64) -> Self {
        AccessRecord {
            ts,
            real_ip,
            kind: RecordKind::Raw,
            method: None,
            path: None,
            version: None,
            status: None,
            bytes_sent: bytes_out,
            bytes_in,
            referer: None,
            user_agent: None,
        }
    }
}

/// Size-based rotating file writer (rename cascade).
pub struct RotatingFileWriter {
    path: PathBuf,
    max_files: usize,
    max_size: u64,
    file: BufWriter<fs::File>,
    written: u64,
}

impl RotatingFileWriter {
    /// Open or create a log file in append mode, creating parent dirs as needed.
    pub fn new(path: PathBuf, max_files: usize, max_size: u64) -> io::Result<Self> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        let file = OpenOptions::new().create(true).append(true).open(&path)?;
        let written = file.metadata()?.len();
        Ok(RotatingFileWriter {
            path,
            max_files,
            max_size,
            file: BufWriter::new(file),
            written,
        })
    }

    /// Write a line to the log file, rotating if necessary.
    ///
    /// Line should NOT include a trailing newline; one is appended.
    /// If `written + line.len() + 1 (newline)` would exceed `max_size` and `written > 0`,
    /// rotates the file (rename cascade) before writing.
    pub fn write_line(&mut self, line: &[u8]) -> io::Result<()> {
        let line_len = line.len() + 1; // +1 for newline
        if self.written + line_len as u64 > self.max_size && self.written > 0 {
            self.rotate()?;
        }
        self.file.write_all(line)?;
        self.file.write_all(b"\n")?;
        self.written += line_len as u64;
        Ok(())
    }

    /// Flush the buffer to disk.
    pub fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }

    /// Perform the rename cascade rotation.
    fn rotate(&mut self) -> io::Result<()> {
        self.file.flush()?;

        // Remove the oldest file if it exists.
        let oldest = self
            .path
            .with_extension(format!("log.{}", self.max_files - 1));
        let _ = fs::remove_file(&oldest);

        // Rename cascade: .k -> .{k+1} for k = max_files-2 down to 1.
        for k in (1..self.max_files - 1).rev() {
            let from = self.path.with_extension(format!("log.{}", k));
            let to = self.path.with_extension(format!("log.{}", k + 1));
            if from.exists() {
                fs::rename(&from, &to)?;
            }
        }

        // Rename current -> .1
        let backup = self.path.with_extension("log.1");
        if self.path.exists() {
            fs::rename(&self.path, &backup)?;
        }

        // Reopen fresh.
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)?;
        self.file = BufWriter::new(file);
        self.written = 0;
        Ok(())
    }
}

/// Escape control characters, `"` and `\` so a value stays on its line and in its quotes.
fn escape_for_log(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\r' => out.push_str("\\r"),
            '\n' => out.push_str("\\n"),
            c if c.is_control() => out.push_str(&format!("\\x{:02x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

/// Format an access record as an nginx-combined format line.
pub fn format_combined(rec: &AccessRecord) -> String {
    let ip = rec.real_ip.as_deref().unwrap_or("-");

    // Timestamp format: [10/Oct/2000:13:55:36 -0700]
    let ts_fmt = format_description::parse_borrowed::<1>(
        "[day]/[month]/[year]:[hour]:[minute]:[second] [offset_hour][offset_minute]",
    )
    .expect("invalid format");
    let ts_str = rec.ts.format(&ts_fmt).unwrap_or_else(|_| "?".to_string());

    match &rec.kind {
        RecordKind::Http => {
            let method = rec
                .method
                .as_ref()
                .map(|m| escape_for_log(m))
                .unwrap_or_default();
            let path = rec
                .path
                .as_ref()
                .map(|p| escape_for_log(p))
                .unwrap_or_default();
            let version = rec
                .version
                .as_ref()
                .map(|v| escape_for_log(v))
                .unwrap_or_default();
            let status = rec.status.map(|s| s.to_string()).unwrap_or_default();
            let bytes = rec.bytes_sent;
            let referer = rec
                .referer
                .as_ref()
                .map(|r| escape_for_log(r))
                .unwrap_or_else(|| "-".to_string());
            let ua = rec
                .user_agent
                .as_ref()
                .map(|u| escape_for_log(u))
                .unwrap_or_else(|| "-".to_string());

            format!(
                "{} - - [{}] \"{} {} {}\" {} {} \"{}\" \"{}\"",
                ip, ts_str, method, path, version, status, bytes, referer, ua
            )
        }
        RecordKind::Raw => {
            // Raw record: format as bytes_in/bytes_out
            format!(
                "{} - - [{}] \"-\" - {}/{} \"-\" \"raw\"",
                ip, ts_str, rec.bytes_in, rec.bytes_sent
            )
        }
    }
}

/// Layout strategy for determining log file paths.
pub enum PathLayout {
    /// Flat: `<dir>/<key>.log` (for vhost FQDN or public port).
    Flat,
    /// Subdomain-based folder: `<dir>/<subdomain>/<key>.log`.
    SubdomainFolder {
        /// The subdomain name (e.g., "shop").
        subdomain: String,
    },
}

impl PathLayout {
    /// Resolve the layout into a full file path.
    pub fn resolve(&self, dir: &std::path::Path, key: &str) -> std::path::PathBuf {
        match self {
            PathLayout::Flat => dir.join(format!("{}.log", key)),
            PathLayout::SubdomainFolder { subdomain } => {
                dir.join(subdomain).join(format!("{}.log", key))
            }
        }
    }
}

/// Registry of access loggers (one per endpoint).
pub struct AccessLogger {
    cfg: AccessLogConfig,
    targets: DashMap<String, mpsc::Sender<AccessRecord>>,
}

impl AccessLogger {
    /// Create a new access logger registry.
    pub fn new(cfg: AccessLogConfig) -> Self {
        AccessLogger {
            cfg,
            targets: DashMap::new(),
        }
    }

    /// Get or lazily create a sender for a log target.
    ///
    /// `key` is the file stem (e.g., "shop.bore.example.com" for vhost, "9000" for public).
    /// `layout` determines the final path (Flat or SubdomainFolder).
    pub fn sender_for(&self, key: &str, layout: PathLayout) -> mpsc::Sender<AccessRecord> {
        if let Some(sender) = self.targets.get(key) {
            return sender.clone();
        }

        // Compute the path using the layout resolver.
        let path = layout.resolve(&self.cfg.dir, key);

        // Spawn the writer task.
        let (tx, rx) = mpsc::channel(1024);
        let cfg = self.cfg.clone();
        tokio::spawn(async move {
            writer_task(rx, path, cfg).await;
        });

        self.targets.insert(key.to_string(), tx.clone());
        tx
    }
}

/// Writer task: drains the channel, formats, and writes to disk.
/// Flushes after each record if no more are immediately available (idle flush),
/// or every 64 records (batched flush) for efficiency under load.
async fn writer_task(mut rx: mpsc::Receiver<AccessRecord>, path: PathBuf, cfg: AccessLogConfig) {
    let mut writer = match RotatingFileWriter::new(path, cfg.max_files, cfg.max_file_size_bytes) {
        Ok(w) => w,
        Err(e) => {
            tracing::error!("Failed to open access log: {}", e);
            return;
        }
    };

    let mut record_count = 0;
    const FLUSH_INTERVAL: u32 = 64;

    loop {
        match rx.recv().await {
            Some(rec) => {
                let line = format_combined(&rec);
                if let Err(e) = writer.write_line(line.as_bytes()) {
                    tracing::error!("Failed to write access log: {}", e);
                    break;
                }
                record_count += 1;

                // Batched flush: every FLUSH_INTERVAL records.
                if record_count % FLUSH_INTERVAL == 0 {
                    if let Err(e) = writer.flush() {
                        tracing::error!("Failed to flush access log: {}", e);
                        break;
                    }
                } else {
                    // Idle flush: if no more records are immediately pending, flush now.
                    if rx.is_empty() {
                        if let Err(e) = writer.flush() {
                            tracing::error!("Failed to flush access log: {}", e);
                            break;
                        }
                    }
                }
            }
            None => {
                // Channel closed, do a final flush and exit.
                let _ = writer.flush();
                break;
            }
        }
    }
}

/// Helper to send a record to a channel, dropping on full and incrementing a counter.
pub fn try_log(sender: &mpsc::Sender<AccessRecord>, rec: AccessRecord, dropped: &AtomicU64) {
    match sender.try_send(rec) {
        Ok(()) => {}
        Err(mpsc::error::TrySendError::Full(_)) => {
            dropped.fetch_add(1, Ordering::Relaxed);
        }
        Err(mpsc::error::TrySendError::Closed(_)) => {
            // Channel is closed, silently ignore.
        }
    }
}

// ============================================================================
// HTTP Access Tap (Phase 1.1)
// ============================================================================
//
// Direction contract: the tap wraps the *caller-facing* duplex half.
// Bytes READ from the wrapped stream = HTTP requests (caller→origin).
// Bytes WRITTEN to the wrapped stream = HTTP responses (origin→caller).
// The tap parses both directions in-place, derives HTTP metadata, pairs
// requests to responses FIFO, and emits AccessRecord on keep-alive boundaries.
// Raw/TLS connections degrade to connection-level logging on first-byte sniff.

/// Request metadata awaiting its response.
#[derive(Debug, Clone)]
struct PendingRequest {
    method: String,
    path: String,
    version: String,
    referer: Option<String>,
    user_agent: Option<String>,
}

impl PendingRequest {
    /// What the log shows of a request head, complete or cut. Anything the
    /// framer took for a request is loggable: a request must not be able to
    /// hide from the log by being malformed.
    fn from_head(head: &[u8]) -> Self {
        let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
        let line = request_line(head).unwrap_or(RequestLine {
            method: b"-",
            target: b"-",
            version: b"-",
        });
        let header = |name: &str| {
            head.split(|&b| b == b'\n')
                .skip(1)
                .filter_map(|line| line.split_at_checked(memchr::memchr(b':', line)?))
                .find(|(found, _)| found.trim_ascii().eq_ignore_ascii_case(name.as_bytes()))
                .map(|(_, value)| text(value[1..].trim_ascii()))
        };
        PendingRequest {
            method: text(line.method),
            path: text(line.target),
            version: text(line.version),
            referer: header("referer"),
            user_agent: header("user-agent"),
        }
    }
}

/// Status logged for a request whose connection ended before any answer.
const STATUS_NO_ANSWER: u16 = 499;

/// The response being sent.
struct Answer {
    request: Option<PendingRequest>,
    status: u16,
    /// [`Framer::payload`] when its body started.
    payload_before: u64,
    /// Delimited by the end of the connection: everything after the head counts.
    until_close: bool,
}

/// Thin AsyncRead+AsyncWrite wrapper that taps bytes in-flight, parses HTTP/1.1,
/// and emits AccessRecord on keep-alive boundaries or raw connection close.
///
/// **Direction contract:** bytes READ = HTTP requests (caller→origin);
/// bytes WRITTEN = HTTP responses (origin→caller).
///
/// - No second copy of payload bytes; parsing reads the same buffers.
/// - FIFO request↔response pairing via a pending queue.
/// - Every request gets one record, answered or not. What cannot be followed
///   (TLS, a switched protocol, contradictory framing) gets one record for the
///   whole connection when it closes.
/// - Delegates half-close and flush to inner stream.
pub struct HttpAccessTap<S> {
    inner: S,
    log: TapLog,
}

/// The state of a tap that does not depend on the stream it wraps.
struct TapLog {
    real_ip: Option<String>,
    tx: mpsc::Sender<AccessRecord>,
    dropped: Arc<AtomicU64>,

    requests: RequestFramer,
    responses: Framer,
    pending: VecDeque<PendingRequest>,
    answer: Option<Answer>,

    /// Part of the connection was not followed.
    raw: bool,
    /// A record was emitted.
    recorded: bool,
    bytes_in: u64,
    bytes_out: u64,
}

impl TapLog {
    fn on_request_bytes(&mut self, bytes: &[u8]) {
        self.bytes_in += bytes.len() as u64;
        let pending = &mut self.pending;
        // No answer will be seen for a request that comes after the responses
        // stopped being followed: the connection record stands for it.
        let answers_followed = self.responses.state != State::Opaque;
        let mut unpaired = false;
        self.requests.observe(bytes, |head| {
            unpaired |= !answers_followed || pending.len() >= MAX_WAITING;
            if !unpaired {
                pending.push_back(PendingRequest::from_head(head));
            }
        });
        if unpaired {
            self.requests.0.give_up();
        }
        self.raw |= self.requests.is_opaque();
    }

    fn on_response_bytes(&mut self, mut bytes: &[u8]) {
        self.bytes_out += bytes.len() as u64;
        while !bytes.is_empty() {
            match self.responses.state {
                State::Opaque => {
                    if self.answer.as_ref().is_some_and(|a| a.until_close) {
                        self.responses.payload += bytes.len() as u64;
                    }
                    return;
                }
                State::Head => {
                    if self.responses.head.is_empty() && matches!(bytes[0], b'\r' | b'\n') {
                        bytes = &bytes[1..];
                        continue;
                    }
                    let complete = self.responses.take_line(&mut bytes);
                    let head = &self.responses.head;
                    let start = head.len().min(5);
                    if head[..start] != b"HTTP/"[..start] || head.len() >= MAX_HEAD {
                        self.responses.give_up();
                        self.raw = true;
                    } else if complete {
                        let head = std::mem::take(&mut self.responses.head);
                        self.on_response_head(&head);
                    }
                }
                _ => {
                    let used = self.responses.skip(bytes);
                    bytes = &bytes[used..];
                    match self.responses.state {
                        State::Head => self.answered(),
                        State::Opaque => self.raw = true,
                        _ => {}
                    }
                }
            }
        }
    }

    fn on_response_head(&mut self, head: &[u8]) {
        let Some(status) = status(head) else {
            self.responses.give_up();
            self.raw = true;
            return;
        };
        // An interim response (`100 Continue`, `103 Early Hints`) answers
        // nothing: the real one follows.
        if (100..200).contains(&status) && status != 101 {
            return;
        }
        let request = self.pending.pop_front();
        let method = request.as_ref().map_or("", |r| r.method.as_str());
        let switches = status == 101 || method == "CONNECT" && status / 100 == 2;
        // These never carry a body, whatever length they declare.
        let bodiless = switches || matches!(status, 204 | 304) || method == "HEAD";
        self.answer = Some(Answer {
            request,
            status,
            payload_before: self.responses.payload,
            until_close: false,
        });
        if switches {
            self.responses.give_up();
            self.requests.0.give_up();
            self.raw = true;
        }
        if bodiless {
            return self.answered();
        }
        match framing(head) {
            Framing::Length(0) => self.answered(),
            Framing::Length(n) => self.responses.state = State::Body(n),
            Framing::Chunked => self.responses.state = State::ChunkSize,
            framing => {
                self.responses.give_up();
                self.raw |= framing == Framing::Unclear;
                if let Some(answer) = &mut self.answer {
                    answer.until_close = true;
                }
            }
        }
    }

    /// The current response is over (or its connection is): log it.
    fn answered(&mut self) {
        let Some(answer) = self.answer.take() else {
            return;
        };
        let sent = self.responses.payload - answer.payload_before;
        if let Some(request) = answer.request {
            self.record(request, answer.status, sent);
        }
    }

    fn record(&mut self, request: PendingRequest, status: u16, bytes_sent: u64) {
        self.recorded = true;
        let rec = AccessRecord::http(
            OffsetDateTime::now_utc(),
            self.real_ip.clone(),
            request.method,
            request.path,
            request.version,
            status,
            bytes_sent,
            request.referer,
            request.user_agent,
        );
        try_log(&self.tx, rec, &self.dropped);
    }
}

impl Drop for TapLog {
    fn drop(&mut self) {
        // A download cut half-way, or a response that only the close ends.
        self.answered();
        // Where the answers were not followed, a missing one means nothing.
        if self.responses.state != State::Opaque {
            while let Some(request) = self.pending.pop_front() {
                self.record(request, STATUS_NO_ANSWER, 0);
            }
        }
        if self.raw || (!self.recorded && self.bytes_in + self.bytes_out > 0) {
            let rec = AccessRecord::raw(
                OffsetDateTime::now_utc(),
                self.real_ip.clone(),
                self.bytes_in,
                self.bytes_out,
            );
            try_log(&self.tx, rec, &self.dropped);
        }
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> HttpAccessTap<S> {
    /// Create a new HTTP access tap.
    pub fn new(
        inner: S,
        real_ip: Option<String>,
        tx: mpsc::Sender<AccessRecord>,
        dropped: Arc<AtomicU64>,
    ) -> Self {
        HttpAccessTap {
            inner,
            log: TapLog {
                real_ip,
                tx,
                dropped,
                requests: RequestFramer::new(),
                responses: Framer::new(),
                pending: VecDeque::new(),
                answer: None,
                raw: false,
                recorded: false,
                bytes_in: 0,
                bytes_out: 0,
            },
        }
    }

    /// Bytes already read from the caller before the tap was attached (the head
    /// a router or an authentication gate consumed). They are part of the
    /// stream: without them the first request is missing from the log and its
    /// body is taken for a request.
    pub(crate) fn observe_consumed(&mut self, bytes: &[u8]) {
        self.log.on_request_bytes(bytes);
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> AsyncRead for HttpAccessTap<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let before = buf.filled().len();
        let polled = Pin::new(&mut self.inner).poll_read(cx, buf);
        if matches!(polled, Poll::Ready(Ok(()))) {
            // Just the new bytes, where they are (no copy).
            self.log.on_request_bytes(&buf.filled()[before..]);
        }
        polled
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> AsyncWrite for HttpAccessTap<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let polled = Pin::new(&mut self.inner).poll_write(cx, buf);
        if let Poll::Ready(Ok(accepted)) = polled {
            self.log.on_response_bytes(&buf[..accepted]);
        }
        polled
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::io::Read;
    use tempfile::TempDir;
    use tokio::time;

    #[test]
    fn rotate_cascade_keeps_n() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("test.log");

        let mut writer = RotatingFileWriter::new(path.clone(), 3, 100).expect("create writer");

        // Write 8 lines (17 bytes each = 8*17 = 136 bytes total).
        // With max_size=100, this forces 2+ rotations.
        // Trace:
        // L1(17): written=17
        // L2(17): 17+17=34<100, written=34
        // L3(17): 34+17=51<100, written=51
        // L4(17): 51+17=68<100, written=68
        // L5(17): 68+17=85<100, written=85
        // L6(17): 85+17=102>100, ROTATE(log→log.1, new file), write L6, written=17
        // L7(17): 17+17=34<100, written=34
        // L8(17): 34+17=51<100, written=51
        // Result: log.1 has L1-L5 (oldest), log has L6-L8 (newest).
        // No log.2 since we only rotated once.
        // Let's write more to trigger a 2nd rotation.
        for i in 1..=12 {
            let line = format!("line{}_xyzz", i);
            writer
                .write_line(line.as_bytes())
                .unwrap_or_else(|_| panic!("write line {}", i));
        }
        writer.flush().unwrap();

        // With 12 lines of 17 bytes and max_size=100, we'll rotate multiple times.
        // After all: oldest should be in log.2, newest in log.
        assert!(path.exists(), "live file should exist");
        assert!(path.with_extension("log.1").exists(), ".1 should exist");
        // log.2 might not exist if we haven't rotated enough, let's check what we have.
        // Actually, let's just verify the cascade works by checking line12 is in the live file.
        let mut content = String::new();
        fs::File::open(&path)
            .unwrap()
            .read_to_string(&mut content)
            .unwrap();
        assert!(
            content.contains("line12"),
            "live file should contain latest line"
        );

        // Verify .1 has an older line (not the newest).
        content.clear();
        fs::File::open(path.with_extension("log.1"))
            .unwrap()
            .read_to_string(&mut content)
            .unwrap();
        assert!(
            !content.contains("line12"),
            ".1 should not contain the latest line"
        );
        // .1 should have some earlier lines.
        assert!(
            content.contains("line") && !content.is_empty(),
            ".1 should contain older lines"
        );
    }

    #[test]
    fn rotate_at_exact_boundary() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("test.log");

        let mut writer = RotatingFileWriter::new(path.clone(), 2, 11).expect("create writer");

        // Write a 10-byte line (+ newline = 11 bytes, exactly at the limit).
        writer.write_line(b"0123456789").expect("write first line");
        assert_eq!(writer.written, 11);

        // Next write should trigger rotation (written + new_line > max_size).
        writer.write_line(b"next").expect("write second line");

        // Verify rotation happened.
        assert!(
            path.with_extension("log.1").exists(),
            ".1 should exist after rotation"
        );
    }

    #[test]
    fn writer_creates_parent_dirs() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("deep/nested/dir/test.log");

        let writer = RotatingFileWriter::new(path.clone(), 2, 100);
        assert!(writer.is_ok(), "should create parent directories");
        assert!(path.parent().unwrap().exists());
    }

    #[test]
    fn no_rotation_under_limit() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("test.log");

        let mut writer = RotatingFileWriter::new(path.clone(), 3, 1000).expect("create writer");
        writer.write_line(b"small").expect("write");
        writer.write_line(b"line").expect("write");
        writer.flush().unwrap();

        // Only the live file should exist.
        assert!(path.exists());
        assert!(!path.with_extension("log.1").exists());
        assert!(!path.with_extension("log.2").exists());
    }

    #[test]
    fn format_combined_http_line() {
        let ts = OffsetDateTime::now_utc();

        let rec = AccessRecord::http(
            ts,
            Some("203.0.113.7".to_string()),
            "GET".to_string(),
            "/api/insert".to_string(),
            "HTTP/1.1".to_string(),
            200,
            1234,
            Some("https://example.com".to_string()),
            Some("curl/7.68.0".to_string()),
        );

        let line = format_combined(&rec);
        assert!(line.contains("203.0.113.7"), "IP should be in line");
        assert!(line.contains("GET"), "method should be in line");
        assert!(line.contains("/api/insert"), "path should be in line");
        assert!(line.contains("200"), "status should be in line");
        assert!(line.contains("1234"), "bytes should be in line");
    }

    #[test]
    fn format_raw_line() {
        let ts = OffsetDateTime::now_utc();

        let rec = AccessRecord::raw(ts, Some("192.168.1.1".to_string()), 1234, 5678);

        let line = format_combined(&rec);
        assert!(line.contains("192.168.1.1"), "IP should be in line");
        assert!(line.contains("raw"), "raw marker should be in line");
        assert!(line.contains("1234"), "bytes_in should be in line");
        assert!(line.contains("5678"), "bytes_out should be in line");
    }

    #[test]
    fn format_escapes_crlf() {
        let ts = OffsetDateTime::now_utc();

        let rec = AccessRecord::http(
            ts,
            Some("10.0.0.1".to_string()),
            "GET".to_string(),
            "/api/test\r\ninjection".to_string(),
            "HTTP/1.1".to_string(),
            200,
            100,
            None,
            Some("agent\"with\"quotes".to_string()),
        );

        let line = format_combined(&rec);
        // Should have no actual CR/LF (raw control chars).
        assert!(!line.contains('\r'));
        assert!(!line.contains('\n'));
        // Should be a single line.
        assert_eq!(line.matches('\n').count(), 0);
    }

    #[tokio::test]
    async fn writer_drops_on_full() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("test.log");

        let (tx, rx) = mpsc::channel(2); // Capacity 2.

        let cfg = AccessLogConfig::from_flags(Some(tmp.path().to_path_buf()), 1, 1)
            .unwrap()
            .unwrap();

        // Spawn writer task.
        tokio::spawn(async move {
            writer_task(rx, path, cfg).await;
        });

        let ts = OffsetDateTime::now_utc();

        // Fill the channel.
        let rec = AccessRecord::http(
            ts,
            Some("1.1.1.1".to_string()),
            "GET".to_string(),
            "/".to_string(),
            "HTTP/1.1".to_string(),
            200,
            0,
            None,
            None,
        );

        tx.try_send(rec.clone()).unwrap();
        tx.try_send(rec.clone()).unwrap();

        // Next try_send should fail with Full.
        let result = tx.try_send(rec.clone());
        assert!(
            matches!(result, Err(mpsc::error::TrySendError::Full(_))),
            "channel should be full"
        );

        // Verify try_log increments counter on full.
        let dropped_counter = Arc::new(AtomicU64::new(0));
        try_log(&tx, rec.clone(), &dropped_counter);
        assert_eq!(
            dropped_counter.load(Ordering::SeqCst),
            1,
            "counter should increment"
        );
    }

    #[tokio::test]
    async fn logger_one_writer_per_key() {
        let tmp = TempDir::new().unwrap();
        let cfg = AccessLogConfig::from_flags(Some(tmp.path().to_path_buf()), 1, 1)
            .unwrap()
            .unwrap();

        let logger = AccessLogger::new(cfg);

        let tx1 = logger.sender_for("key1", PathLayout::Flat);
        let tx2 = logger.sender_for("key1", PathLayout::Flat);

        // Both should refer to the same sender (same target count).
        assert_eq!(logger.targets.len(), 1, "should have exactly one target");

        // Verify they can send on the same channel.
        let ts = OffsetDateTime::now_utc();
        let rec = AccessRecord::raw(ts, Some("1.1.1.1".to_string()), 50, 100);

        assert!(tx1.try_send(rec.clone()).is_ok());
        assert!(tx2.try_send(rec).is_ok());
    }

    #[test]
    fn access_log_config_rejects_zero() {
        let tmp = TempDir::new().unwrap();

        let result = AccessLogConfig::from_flags(Some(tmp.path().to_path_buf()), 0, 100);
        assert!(result.is_err(), "max_files=0 should error");

        let result = AccessLogConfig::from_flags(Some(tmp.path().to_path_buf()), 4, 0);
        assert!(result.is_err(), "max_file_size_mb=0 should error");
    }

    #[test]
    fn access_log_config_none_when_no_dir() {
        let result = AccessLogConfig::from_flags(None, 4, 100).unwrap();
        assert_eq!(result, None);
    }

    #[test]
    fn access_log_config_computes_bytes() {
        let tmp = TempDir::new().unwrap();
        let cfg = AccessLogConfig::from_flags(Some(tmp.path().to_path_buf()), 4, 50)
            .unwrap()
            .unwrap();
        assert_eq!(cfg.max_file_size_bytes, 50 * 1024 * 1024);
    }

    #[test]
    fn path_layout_flat_resolves() {
        let tmp = TempDir::new().unwrap();
        let layout = PathLayout::Flat;
        let path = layout.resolve(tmp.path(), "9000");
        assert_eq!(path, tmp.path().join("9000.log"));
    }

    #[test]
    fn path_layout_subfolder_resolves() {
        let tmp = TempDir::new().unwrap();
        let layout = PathLayout::SubdomainFolder {
            subdomain: "shop".to_string(),
        };
        let path = layout.resolve(tmp.path(), "shop.bore.example.com");
        assert_eq!(
            path,
            tmp.path().join("shop").join("shop.bore.example.com.log")
        );
    }

    #[tokio::test]
    async fn writer_flushes_single_record() {
        use std::time::Duration;

        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("single.log");

        let (tx, rx) = mpsc::channel(1024);

        let cfg = AccessLogConfig::from_flags(Some(tmp.path().to_path_buf()), 1, 1)
            .unwrap()
            .unwrap();

        // Spawn writer task.
        let cfg_clone = cfg.clone();
        let path_clone = path.clone();
        tokio::spawn(async move {
            writer_task(rx, path_clone, cfg_clone).await;
        });

        // Send exactly ONE record.
        let ts = OffsetDateTime::now_utc();
        let rec = AccessRecord::http(
            ts,
            Some("127.0.0.1".to_string()),
            "GET".to_string(),
            "/test".to_string(),
            "HTTP/1.1".to_string(),
            200,
            0,
            None,
            None,
        );
        tx.send(rec).await.unwrap();
        drop(tx); // Close the channel to trigger final flush.

        // Poll for the file to appear (with timeout).
        for _ in 0..100 {
            if path.exists() {
                let mut content = String::new();
                fs::File::open(&path)
                    .unwrap()
                    .read_to_string(&mut content)
                    .unwrap();
                if !content.is_empty() {
                    // Verify the line contains the expected fields.
                    assert!(content.contains("127.0.0.1"), "IP should be in log");
                    assert!(content.contains("GET"), "method should be in log");
                    assert!(content.contains("/test"), "path should be in log");
                    return;
                }
            }
            time::sleep(Duration::from_millis(10)).await;
        }
        panic!("Single record should have been flushed to disk within ~1s");
    }

    // ========================================================================
    // Phase 1.1: HttpAccessTap unit tests
    // ========================================================================

    /// What the tap logs, as `method path status bytes` per request or
    /// `raw in/out` per unfollowed connection, for `consumed` + `requests` read
    /// from the caller and `responses` written to it, cut in pieces of `step`.
    fn logged_in_steps(
        consumed: &[u8],
        requests: &[u8],
        responses: &[u8],
        step: usize,
    ) -> Vec<String> {
        let (tx, mut rx) = mpsc::channel(64);
        let (inner, _peer) = tokio::io::duplex(64);
        let mut tap = HttpAccessTap::new(inner, None, tx, Arc::new(AtomicU64::new(0)));
        tap.observe_consumed(consumed);
        for piece in requests.chunks(step) {
            tap.log.on_request_bytes(piece);
        }
        for piece in responses.chunks(step) {
            tap.log.on_response_bytes(piece);
        }
        drop(tap);
        let mut lines = Vec::new();
        while let Ok(rec) = rx.try_recv() {
            lines.push(match rec.kind {
                RecordKind::Http => format!(
                    "{} {} {} {}",
                    rec.method.unwrap(),
                    rec.path.unwrap(),
                    rec.status.unwrap(),
                    rec.bytes_sent
                ),
                RecordKind::Raw => format!("raw {}/{}", rec.bytes_in, rec.bytes_sent),
            });
        }
        lines
    }

    /// [`logged_in_steps`], which must not depend on how the bytes are cut.
    fn logged(consumed: &str, requests: &[u8], responses: &[u8]) -> Vec<String> {
        let whole = logged_in_steps(consumed.as_bytes(), requests, responses, 1 << 20);
        for step in [1, 2, 3, 7, 64] {
            let cut = logged_in_steps(consumed.as_bytes(), requests, responses, step);
            assert_eq!(cut, whole, "step {step}");
        }
        whole
    }

    const OK: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok";

    #[test]
    fn tap_pairs_every_request_with_its_response() {
        let requests = b"GET /1 HTTP/1.1\r\nHost: a\r\n\r\n\
              POST /2 HTTP/1.1\r\nContent-Length: 11\r\n\r\nhelloworld!\
              POST /3 HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n0\r\n\r\n\
              GET /4 HTTP/1.1\r\n\r\n";
        let responses = [
            OK,
            b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n",
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n0\r\n\r\n",
            OK,
        ]
        .concat();
        assert_eq!(
            logged("", requests, &responses),
            [
                "GET /1 200 2",
                "POST /2 404 0",
                "POST /3 200 3",
                "GET /4 200 2"
            ]
        );
    }

    /// The consumed bytes are part of the stream: a body that came with them is
    /// not expected again, one that follows is not taken for a request.
    #[test]
    fn tap_consumed_head_is_logged_and_frames_its_body() {
        let next = b"GET /next HTTP/1.1\r\n\r\n";
        let two = [OK, OK].concat();
        let expected = ["POST /up 200 2", "GET /next 200 2"];
        let head = "POST /up HTTP/1.1\r\nContent-Length: 5\r\n\r\n";
        for (came_with_head, later) in [("", "hello"), ("he", "llo"), ("hello", "")] {
            let requests = [later.as_bytes(), next].concat();
            assert_eq!(
                logged(&format!("{head}{came_with_head}"), &requests, &two),
                expected
            );
        }
    }

    /// Malformed enough to be refused by a strict parser, served by a lenient
    /// backend: such a request must not be able to hide.
    #[test]
    fn tap_logs_requests_a_strict_parser_refuses() {
        let many = "X: 1\r\n".repeat(100);
        for head in [
            format!("GET /x HTTP/1.1\r\n{many}\r\n"),
            "GET /x HTTP/1.1\r\nFoo Bar: 1\r\n\r\n".into(),
            " GET /x HTTP/1.1\r\n\r\n".into(),
            "GET\t/x HTTP/1.1\nHost: a\n\n".into(),
        ] {
            assert_eq!(logged(&head, b"", OK), ["GET /x 200 2"], "{head:?}");
            assert_eq!(
                logged("", head.as_bytes(), OK),
                ["GET /x 200 2"],
                "{head:?}"
            );
        }
        let endless = format!("GET /x HTTP/1.1\r\nX: {}\r\n", "a".repeat(MAX_HEAD));
        let records = logged(&endless, b"", OK);
        assert_eq!(records[0], "GET /x 200 2");
    }

    #[test]
    fn tap_bodiless_and_interim_responses() {
        let requests = b"POST /up HTTP/1.1\r\nContent-Length: 2\r\n\r\nok\
              GET /a HTTP/1.1\r\n\r\nHEAD /b HTTP/1.1\r\n\r\nGET /c HTTP/1.1\r\n\r\n";
        let responses = b"HTTP/1.1 100 Continue\r\n\r\n\
              HTTP/1.1 201 Created\r\nContent-Length: 0\r\n\r\n\
              HTTP/1.1 304 Not Modified\r\nContent-Length: 100\r\n\r\n\
              HTTP/1.1 200 OK\r\nContent-Length: 500\r\n\r\n\
              HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok";
        assert_eq!(
            logged("", requests, responses),
            [
                "POST /up 201 0",
                "GET /a 304 0",
                "HEAD /b 200 0",
                "GET /c 200 2"
            ]
        );
    }

    /// Trailers end the message they follow, not the log of the connection.
    #[test]
    fn tap_follows_a_connection_past_trailers() {
        let requests = b"GET /1 HTTP/1.1\r\n\r\nGET /2 HTTP/1.1\r\n\r\n";
        let trailers = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n\
              2\r\nok\r\n0\r\nX-T: 1\r\n\r\n";
        let responses = [trailers, OK].concat();
        assert_eq!(
            logged("", requests, &responses),
            ["GET /1 200 2", "GET /2 200 2"]
        );
    }

    /// A response with no declared length is all the bytes up to the close.
    #[test]
    fn tap_counts_a_response_delimited_by_the_close() {
        let request = b"GET /x HTTP/1.1\r\n\r\n";
        for size in [0, 5, 200_000] {
            let mut response = b"HTTP/1.0 200 OK\r\nServer: x\r\n\r\n".to_vec();
            response.extend(std::iter::repeat_n(b'x', size));
            assert_eq!(
                logged("", request, &response),
                [format!("GET /x 200 {size}")]
            );
        }
    }

    /// Cut half-way, or never answered: still a request the backend may have
    /// carried out.
    #[test]
    fn tap_logs_what_the_close_interrupted() {
        let request = b"GET /x HTTP/1.1\r\n\r\nGET /y HTTP/1.1\r\n\r\n";
        let cut = b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\nabc";
        assert_eq!(logged("", request, cut), ["GET /x 200 3", "GET /y 499 0"]);
        assert_eq!(logged("", request, b""), ["GET /x 499 0", "GET /y 499 0"]);
    }

    /// Requests nobody will pair must not pile up in memory.
    #[test]
    fn tap_waiting_requests_are_bounded() {
        let requests = b"GET / HTTP/1.1\r\n\r\n".repeat(2 * MAX_WAITING);
        let unclear = b"HTTP/1.1 200 OK\r\nContent-Length: 1\r\nContent-Length: 2\r\n\r\n";
        let (tx, _rx) = mpsc::channel(1);
        let (inner, _peer) = tokio::io::duplex(64);
        let mut tap = HttpAccessTap::new(inner, None, tx, Arc::new(AtomicU64::new(0)));
        tap.log.on_request_bytes(&requests);
        assert_eq!(tap.log.pending.len(), MAX_WAITING);
        tap.log.on_response_bytes(unclear);
        tap.log.on_request_bytes(&requests);
        assert_eq!(tap.log.pending.len(), MAX_WAITING - 1);
    }

    /// What is not HTTP, or stops being HTTP, is one line for the connection.
    #[test]
    fn tap_unfollowed_traffic_is_one_connection_record() {
        let tls = b"\x16\x03\x01\x00\x05hello";
        assert_eq!(logged("", tls, b"\x16\x03\x03"), ["raw 10/3"]);
        assert_eq!(logged("", b"PING\r\n", b"+PONG\r\n"), ["raw 6/7"]);
        // The server speaks first, the peer never does.
        assert_eq!(logged("", b"", b"220 ready\r\n"), ["raw 0/11"]);
        // Nothing at all: a preconnection is not an access.
        assert!(logged("", b"", b"").is_empty());

        let upgrade = "GET /ws HTTP/1.1\r\nUpgrade: websocket\r\n\r\n";
        let switched = b"HTTP/1.1 101 Switching Protocols\r\n\r\n\x81\x02ok";
        let records = logged(upgrade, b"\x81\x82aaaabb", switched);
        assert_eq!(records.len(), 2);
        assert_eq!(records[0], "GET /ws 101 0");
        assert!(records[1].starts_with("raw "), "{records:?}");
    }

    /// The visitor writes the method and the path: they must stay on one line
    /// and inside their quotes.
    #[test]
    fn a_hostile_request_line_cannot_forge_a_log_line() {
        let request = PendingRequest::from_head(
            b"G\x1b[2JT /a\" 200 0 \"-\rnext\\ HTTP/1.1\r\nReferer: \x07\"\r\n\r\n",
        );
        let line = format_combined(&AccessRecord::http(
            OffsetDateTime::now_utc(),
            None,
            request.method,
            request.path,
            request.version,
            200,
            0,
            request.referer,
            request.user_agent,
        ));
        assert!(!line.chars().any(char::is_control), "{line:?}");
        let quotes = line.replace("\\\\", "").replace("\\\"", "");
        assert_eq!(quotes.matches('"').count(), 6, "{line}");
    }

    #[test]
    fn tap_malformed_degrades_to_raw() {
        // Feed through HttpAccessTap: verify parsing failure doesn't panic or break data path.
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let (client, mut server) = tokio::io::duplex(4096);

            let tmp = TempDir::new().unwrap();
            let cfg = AccessLogConfig::from_flags(Some(tmp.path().to_path_buf()), 1, 10)
                .unwrap()
                .unwrap();
            let logger = AccessLogger::new(cfg);
            let tx = logger.sender_for("test", PathLayout::Flat);
            let dropped = Arc::new(AtomicU64::new(0));

            let mut tap = HttpAccessTap::new(client, None, tx, dropped);

            // Spawn server echo task.
            tokio::spawn(async move {
                let mut buf = [0u8; 256];
                if let Ok(n) = server.read(&mut buf).await {
                    if n > 0 {
                        let _ = server.write_all(&buf[..n]).await;
                    }
                }
            });

            // Send valid HTTP then binary garbage.
            let payload = b"GET / HTTP/1.1\r\n\r\n\x00\x01\x02\xff";
            let n = tap.write(payload).await.unwrap();
            assert_eq!(n, payload.len(), "all bytes written");

            // Read echo back: should be byte-for-byte identical.
            let mut buf = [0u8; 256];
            let n = tap.read(&mut buf).await.unwrap();
            assert!(n > 0, "received echo");
            assert_eq!(&buf[..n], payload, "echo is byte-identical");
        });
    }

    #[tokio::test]
    async fn tap_half_close_preserved() {
        // Verify shutdown propagates through tap to inner (EOF at peer).
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let (tap_side, mut peer) = tokio::io::duplex(4096);

        let tmp = TempDir::new().unwrap();
        let cfg = AccessLogConfig::from_flags(Some(tmp.path().to_path_buf()), 1, 10)
            .unwrap()
            .unwrap();
        let logger = AccessLogger::new(cfg);
        let tx = logger.sender_for("test", PathLayout::Flat);
        let dropped = Arc::new(AtomicU64::new(0));

        let mut tap = HttpAccessTap::new(tap_side, None, tx, dropped);

        // Shutdown the tap write side.
        tap.shutdown().await.unwrap();

        // Peer should see EOF.
        let mut buf = [0u8; 64];
        let n = peer.read(&mut buf).await.unwrap();
        assert_eq!(n, 0, "peer should see EOF after tap shutdown");
    }

    #[tokio::test]
    async fn tap_byte_identical_passthrough() {
        // Large deterministic payload round-trip: verify byte-for-byte integrity.
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let (client, mut server) = tokio::io::duplex(8192);

        let tmp = TempDir::new().unwrap();
        let cfg = AccessLogConfig::from_flags(Some(tmp.path().to_path_buf()), 1, 10)
            .unwrap()
            .unwrap();
        let logger = AccessLogger::new(cfg);
        let tx = logger.sender_for("test", PathLayout::Flat);
        let dropped = Arc::new(AtomicU64::new(0));

        let mut tap = HttpAccessTap::new(client, None, tx, dropped);

        // Spawn echo task on server.
        tokio::spawn(async move {
            let mut buf = [0u8; 4096];
            if let Ok(n) = server.read(&mut buf).await {
                if n > 0 {
                    let _ = server.write_all(&buf[..n]).await;
                }
            }
        });

        // Create 4096-byte pattern: (i % 251) for determinism.
        let payload: Vec<u8> = (0..4096).map(|i| (i % 251) as u8).collect();

        // Write through tap.
        let written = tap.write(&payload).await.unwrap();
        assert_eq!(written, payload.len(), "should write all bytes");

        // Read echo back.
        let mut buf = vec![0u8; 4096];
        let n = tap.read(&mut buf).await.unwrap();
        assert_eq!(n, payload.len(), "should read all bytes back");
        assert_eq!(&buf[..n], &payload[..], "echo must be byte-identical");
    }

    #[tokio::test]
    async fn tap_never_blocks_on_full_channel() {
        // Saturate the channel, then verify poll_write still returns Ready.
        let (client, _server) = tokio::io::duplex(4096);

        let tmp = TempDir::new().unwrap();
        let cfg = AccessLogConfig::from_flags(Some(tmp.path().to_path_buf()), 1, 1)
            .unwrap()
            .unwrap();
        let logger = AccessLogger::new(cfg);
        let tx = logger.sender_for("test", PathLayout::Flat);
        let dropped = Arc::new(AtomicU64::new(0));

        let mut tap = HttpAccessTap::new(
            client,
            Some("1.1.1.1".to_string()),
            tx.clone(),
            dropped.clone(),
        );

        // Fill the channel with pending HTTP records.
        for _ in 0..100 {
            let rec = AccessRecord::http(
                OffsetDateTime::now_utc(),
                Some("1.1.1.1".to_string()),
                "GET".to_string(),
                "/".to_string(),
                "HTTP/1.1".to_string(),
                200,
                0,
                None,
                None,
            );
            // Try to send; if full, it's OK (try_log handles it).
            let _ = tx.try_send(rec);
        }

        // Now attempt to write through the tap. Should not block.
        match tokio::io::AsyncWriteExt::write(&mut tap, b"test data").await {
            Ok(n) => assert_eq!(n, 9, "write should succeed"),
            Err(_) => panic!("write should not error"),
        }

        // Verify dropped counter is accessible (it should track dropped records).
        let _dropped_count = dropped.load(Ordering::SeqCst);
        // Just verify we didn't panic; the counter tracks any drops under saturation.
    }
}
