//! Secure file transfer built on top of bore's secret-tunnel transport.

#![allow(missing_docs)]

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::io::{BufRead, ErrorKind, IsTerminal, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use tokio::fs::{self, File};
use tokio::io::{self, AsyncRead, AsyncReadExt, AsyncSeekExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, Mutex as AsyncMutex};
use tokio::task::{spawn_blocking, JoinHandle, JoinSet};
use tracing::{debug, info, warn};
use uuid::Uuid;

use crate::client::{Client, ProviderMeta};
use crate::secret::Proxy;
use crate::server::{DEFAULT_MAX_CARRIERS, DEFAULT_MAX_CONNS};
use crate::shared::tune_tcp;
use crate::transport::Endpoint;

const PROTOCOL_VERSION: u32 = 3;
const FRAME_LIMIT: usize = 16 * 1024 * 1024;
const MANIFEST_CHUNK: usize = 128;
const COPY_BUFFER: usize = 64 * 1024;
const CHUNK_SIZE: u32 = 1024 * 1024;
const MAX_PARALLEL: u16 = 32;
/// Upper bound for *auto* (`--carriers 0`) carrier scaling. Matches the server's default
/// carrier cap so the auto request is not silently truncated by the server. An explicit
/// `--carriers N` is not clamped here (the server still enforces its own `--max-carriers`).
const AUTO_CARRIER_CAP: u16 = DEFAULT_MAX_CARRIERS;
const RESUME_FLUSH_EVERY_CHUNKS: u64 = 8;
/// Name of the append-only completion journal that sits beside `state.json`.
const RESUME_JOURNAL_FILE: &str = "state.log";
/// One journal record: `entry_id` then `chunk_index`, both little-endian `u32`.
const RESUME_JOURNAL_RECORD: usize = 8;
/// Per-worker bound on the open-file cache.
///
/// Both workers used to keep an UNBOUNDED `HashMap` of open files, one entry per distinct
/// file they touched, so a transfer of many small files ran the process out of descriptors:
/// MEASURED with `ulimit -Sn 1024`, the sender died at ~989 of 3 000 files with
/// `failed to open source file .../f000988.bin: Too many open files (os error 24)` and the
/// receiver at ~970 with the same error on the staged side. The cache exists to spare a
/// re-open when consecutive chunks of one LARGE file land on the same worker, and that
/// needs a handful of slots, not one per file. Worst case is
/// `MAX_PARALLEL * FILE_CACHE_PER_WORKER` descriptors, which `reconcile_fd_limit` covers.
const FILE_CACHE_PER_WORKER: usize = 16;
/// How many blocking tasks share the per-file staging and fsync work.
///
/// Both used to run as ONE serial chain: staging did a `spawn_blocking` round trip per file
/// before a byte could be received, and `sync_staged_files` fdatasynced a batch one path at a
/// time while holding the global persist lock, so every worker waited on it. Neither is
/// CPU-bound — they are waiting on the filesystem — so a small fan-out converts a serial
/// chain into a concurrent one without adding load.
const STAGE_FANOUT: usize = 8;
/// Upper bound on manifest entries a receiver will accept. Bounds both the upfront
/// `Vec::with_capacity` (a hostile `total_entries: u64::MAX` would otherwise abort the
/// process on allocation) and the total memory a peer can pin with manifest frames.
const MAX_MANIFEST_ENTRIES: u64 = 2_000_000;
const LOCAL_BIND: &str = "127.0.0.1:0";
const LOCAL_HOST: &str = "127.0.0.1";
const LOCAL_CONNECT_RETRIES: usize = 50;
const LOCAL_CONNECT_DELAY: Duration = Duration::from_millis(20);
const PROGRESS_TICK: Duration = Duration::from_millis(250);
const RESUME_STATE_FILE: &str = "state.json";
/// Written by `write_json_atomic` next to [`RESUME_STATE_FILE`].
const RESUME_STATE_TMP_FILE: &str = "state.tmp";
/// Where a commit keeps the destination it replaces until it has succeeded.
const OVERWRITE_BACKUP: &str = "overwrite-backup";
const MULTI_SOURCE_STAGE_ROOT: &str = ".bore-multi-root";
/// Upper bound on a single stdin StreamChunk payload the receiver will allocate.
/// The sender uses COPY_BUFFER (64 KiB); allow up to CHUNK_SIZE for headroom.
const STREAM_CHUNK_MAX: usize = CHUNK_SIZE as usize;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, clap::ValueEnum)]
pub enum CollisionPolicy {
    #[default]
    Fail,
    Overwrite,
    Rename,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, clap::ValueEnum)]
pub enum SymlinkMode {
    Include,
    #[default]
    Exclude,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, clap::ValueEnum)]
pub enum DeviceMode {
    #[default]
    Exclude,
    Include,
}

#[derive(Clone, Debug)]
pub struct ListenerOptions {
    pub to: String,
    pub secret: Option<String>,
    pub insecure: bool,
    pub transfer_id: Option<String>,
    pub dest_path: PathBuf,
    pub relay_only: bool,
    pub stun_server: Option<String>,
    pub upnp: bool,
    pub try_port_prediction: bool,
    pub nat_udp_preferred_port: u16,
    pub nat_udp_release_timeout: u64,
    pub carriers: u16,
    pub collision: CollisionPolicy,
    pub persistent: bool,
    /// Show the incoming file list and ask for y/N before accepting. Ignored when
    /// the sender is streaming stdin (see `display_and_confirm_manifest_sync`).
    pub ask_confirm: bool,
    /// Seconds to wait for --ask-confirm input before rejecting (0 = wait forever).
    pub confirm_timeout: u64,
    /// Abort if no transfer data is received for this many seconds (0 = disabled).
    pub stall_timeout: u64,
    /// Skip the per-file `fdatasync` that makes staged bytes durable before the resume
    /// journal records their chunks as complete. See `ResumeShared::fsync_staged`.
    pub no_fsync: bool,
}

#[derive(Clone, Debug)]
pub struct SenderOptions {
    pub to: String,
    pub secret: Option<String>,
    pub insecure: bool,
    pub transfer_id: Option<String>,
    pub sources: Vec<PathBuf>,
    pub source_files: Vec<PathBuf>,
    pub ask_confirm: bool,
    pub output: Option<PathBuf>,
    pub relay_only: bool,
    pub stun_server: Option<String>,
    pub upnp: bool,
    pub try_port_prediction: bool,
    pub nat_udp_preferred_port: u16,
    pub nat_udp_release_timeout: u64,
    pub carriers: u16,
    pub parallel: u16,
    pub symlinks: SymlinkMode,
    pub devices: DeviceMode,
    /// Abort if no transfer data is sent for this many seconds (0 = disabled).
    pub stall_timeout: u64,
}

#[derive(Clone, Debug)]
pub struct TransferOutcome {
    pub transfer_id: String,
    pub final_path: PathBuf,
    pub total_bytes: u64,
    pub regular_files: u64,
    pub transport: TransportMode,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, Eq, PartialEq)]
pub struct TransportMode {
    pub direct_udp: bool,
    pub relay_tls: bool,
}

impl TransportMode {
    fn label(self) -> &'static str {
        if self.direct_udp {
            "direct-udp"
        } else {
            "relay"
        }
    }

    fn security(self) -> &'static str {
        if self.direct_udp {
            "quic-encrypted"
        } else if self.relay_tls {
            "tls"
        } else {
            "plain"
        }
    }
}

impl fmt::Display for TransportMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} ({})", self.label(), self.security())
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, Eq, PartialEq)]
enum RootSourceKind {
    Filesystem,
    Stdin,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, Eq, PartialEq)]
enum EntryKind {
    RegularFile,
    Directory,
    Symlink,
    CharDevice,
    BlockDevice,
}

impl EntryKind {
    fn is_regular_file(self) -> bool {
        matches!(self, Self::RegularFile)
    }

    fn is_directory(self) -> bool {
        matches!(self, Self::Directory)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct BeginFrame {
    protocol_version: u32,
    transfer_id: String,
    root_name: String,
    root_source: RootSourceKind,
    total_entries: u64,
    total_bytes: Option<u64>,
    transport: TransportMode,
    requested_parallel: u16,
    /// True when multiple sources are sent without an explicit --output name.
    /// The receiver commits each top-level entry directly into dest_root.
    #[serde(default)]
    multi_source: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct ManifestEntry {
    id: u32,
    rel_path: String,
    kind: EntryKind,
    size: Option<u64>,
    full_hash: Option<String>,
    chunk_count: u32,
    symlink_target: Option<String>,
    device: Option<DeviceDescriptor>,
    mode: Option<u32>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct DeviceDescriptor {
    major: u64,
    minor: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize, Eq, PartialEq)]
struct TransferSummary {
    regular_files: u64,
    directories: u64,
    symlinks: u64,
    devices: u64,
    total_bytes: u64,
    transfer_hash: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct CompletedFrame {
    final_path: String,
    total_bytes: u64,
    regular_files: u64,
    transfer_hash: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct TransferRecord {
    rel_path: String,
    kind: EntryKind,
    size: Option<u64>,
    symlink_target: Option<String>,
    device: Option<DeviceDescriptor>,
    content_hash: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct ResumeFilePlan {
    entry_id: u32,
    completed_chunks: Vec<u32>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct ResumeState {
    protocol_version: u32,
    transfer_id: String,
    manifest_hash: String,
    final_name: String,
    files: Vec<FileResumeState>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct FileResumeState {
    entry_id: u32,
    completed: Vec<bool>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
enum Frame {
    Begin(BeginFrame),
    ManifestChunk {
        entries: Vec<ManifestEntry>,
    },
    ManifestDone,
    ManifestAccepted {
        final_name: String,
        parallel: u16,
        resumed_bytes: u64,
        resume: Vec<ResumeFilePlan>,
    },
    WorkerHello {
        transfer_id: String,
    },
    WorkerDone,
    WorkerComplete,
    ChunkStart {
        entry_id: u32,
        chunk_index: u32,
        offset: u64,
        len: u32,
        blake3: String,
    },
    StreamChunk {
        len: u32,
    },
    StreamEnd {
        size: u64,
        blake3: String,
    },
    StreamVerified {
        size: u64,
        blake3: String,
    },
    TransferSummary(TransferSummary),
    Completed(CompletedFrame),
    Error {
        message: String,
    },
}

#[derive(Clone, Debug)]
enum SenderSource {
    Filesystem(PathBuf),
    Stdin,
}

#[derive(Clone, Debug)]
struct PlannedEntry {
    manifest: ManifestEntry,
    source_path: Option<PathBuf>,
}

#[derive(Clone, Debug)]
struct PlannedTransfer {
    transfer_id: String,
    root_name: String,
    root_source: RootSourceKind,
    entries: Vec<PlannedEntry>,
    total_bytes: Option<u64>,
    parallel: u16,
    multi_source: bool,
}

#[derive(Clone, Debug)]
struct ChunkTask {
    entry_id: u32,
    path: PathBuf,
    rel_path: String,
    offset: u64,
    len: u32,
    chunk_index: u32,
}

#[derive(Clone, Debug)]
struct ReceiverPlan {
    begin: BeginFrame,
    entries: Vec<ManifestEntry>,
    final_name: String,
    final_path: PathBuf,
    stage_dir: PathBuf,
    stage_root: PathBuf,
    resume: Option<Arc<ResumeShared>>,
    resumed_bytes: u64,
    resume_plan: Vec<ResumeFilePlan>,
    multi_source: bool,
    /// Set when the destination already holds content matching this manifest, so the transfer
    /// can be re-acknowledged idempotently without re-sending any data (handles a lost
    /// `Completed` frame or an identical re-run). Detected by content comparison — no marker.
    already_complete: bool,
}

#[derive(Clone, Debug)]
struct ResumeShared {
    transfer_id: String,
    state_file: PathBuf,
    stage_root: PathBuf,
    entries: Arc<BTreeMap<u32, ManifestEntry>>,
    runtime: Arc<AsyncMutex<ResumeRuntime>>,
    persist_lock: Arc<AsyncMutex<()>>,
    journal: Arc<StdMutex<ResumeJournal>>,
    /// Whether staged bytes — and the journal record that calls their chunks complete — are
    /// fsynced.
    ///
    /// ON (the default) the resume state is correct BY CONSTRUCTION across a machine crash.
    /// OFF it is correct by DETECTION: a chunk this run did not itself write is never counted
    /// as "fresh", so `verify_summary` always re-hashes it and a file whose unsynced bytes
    /// were lost fails verification and is re-sent — never silently accepted. What the fsync
    /// buys is therefore not integrity but the cost of the recovery, and it is not free:
    /// MEASURED at 20 000 files on loopback it was the receiver's largest non-futex syscall
    /// cost, 22 529 calls and 18.4 s of blocking-pool time against a 5.76 s transfer.
    ///
    /// A clean interruption (Ctrl+C, a dropped network, a killed process) loses nothing
    /// either way — the bytes are already in the kernel. Only a kernel panic or power loss
    /// can reach them. rsync, rclone and croc all default to no per-file fsync for exactly
    /// this reason; bore keeps the stricter default and lets the operator trade it.
    ///
    /// The ONE flag governs both halves. Syncing the journal while the data is unsynced
    /// would be a durable claim about non-durable bytes — the combination that turns a
    /// machine crash into a failed resume rather than a resumed one. See
    /// `ResumeJournal::append`.
    fsync_staged: bool,
}

#[derive(Clone, Debug)]
struct ResumeRuntime {
    state: ResumeState,
    /// `entry_id` -> position in `state.files`.
    ///
    /// Every completed chunk used to cost a LINEAR scan of the whole file list — twice
    /// (`is_chunk_complete`, then `mark_chunk_complete`) — and `verify_summary` paid one
    /// more per entry, so the receiver's bookkeeping was quadratic in the file count.
    index: HashMap<u32, usize>,
    dirty_paths: BTreeSet<PathBuf>,
    pending_persist: u64,
    /// Completions recorded since the last flush, written to the journal as one batch.
    pending_journal: Vec<(u32, u32)>,
    fresh_chunks: BTreeMap<u32, u32>,
}

impl ResumeRuntime {
    fn new(state: ResumeState) -> Self {
        let index = state
            .files
            .iter()
            .enumerate()
            .map(|(pos, file)| (file.entry_id, pos))
            .collect();
        Self {
            state,
            index,
            dirty_paths: BTreeSet::new(),
            pending_persist: 0,
            pending_journal: Vec::new(),
            fresh_chunks: BTreeMap::new(),
        }
    }

    fn file(&self, entry_id: u32) -> Result<&FileResumeState> {
        let pos = *self
            .index
            .get(&entry_id)
            .with_context(|| format!("resume state missing entry {}", entry_id))?;
        self.state
            .files
            .get(pos)
            .with_context(|| format!("resume state missing entry {}", entry_id))
    }

    fn file_mut(&mut self, entry_id: u32) -> Result<&mut FileResumeState> {
        let pos = *self
            .index
            .get(&entry_id)
            .with_context(|| format!("resume state missing entry {}", entry_id))?;
        self.state
            .files
            .get_mut(pos)
            .with_context(|| format!("resume state missing entry {}", entry_id))
    }
}

/// Append-only record of completed chunks, sitting beside the `state.json` checkpoint.
///
/// The checkpoint used to be rewritten IN FULL every `RESUME_FLUSH_EVERY_CHUNKS`
/// completions, which makes the receiver's write volume quadratic in the file count.
/// MEASURED on loopback with 512 MiB of payload and `--parallel 8`, receiver bytes written
/// per payload byte: 0.98x at 1 000 files, 1.21x at 5 000, **4.62x at 20 000** — 2.48 GB of
/// disk writes to land 512 MiB — while receiver CPU went 0.71 s -> 8.52 s across the same
/// sweep and throughput fell 825.8 -> 21.4 MB/s.
///
/// A journal record is 8 bytes and is appended, never rewritten, so the per-chunk cost is
/// O(1). `state.json` is now written only at creation, on `reset_file`, and once at load
/// after the journal has been folded into it — which is also what keeps the journal
/// bounded at 8 bytes per chunk of a single run instead of growing across restarts.
#[derive(Debug)]
struct ResumeJournal {
    path: PathBuf,
    file: Option<std::fs::File>,
}

impl ResumeJournal {
    fn new(path: PathBuf) -> Self {
        Self { path, file: None }
    }

    /// Appends a batch. Blocking: only ever called from `spawn_blocking`.
    ///
    /// `durable` is `ResumeShared::fsync_staged` and is a PARAMETER rather than a field on
    /// purpose: the journal's contract is "a chunk is announced complete only after its
    /// bytes are durable", so the record's durability must equal the data's, and passing it
    /// from the one call site that has just consulted the same flag makes them incapable of
    /// diverging. A durable record of non-durable bytes is not merely wasted work (one
    /// fsync per flush batch — 2 500 of them on a 20 000-file transfer): it is the exact
    /// combination that turns a machine crash into a FAILED resume, because the journal
    /// then claims chunks the page cache never wrote, the commit-time re-hash rejects the
    /// file and the whole file is re-sent.
    ///
    /// Skipping the sync costs nothing anywhere else. A Ctrl+C, a dropped link or a killed
    /// process leave BOTH the data and the journal in the kernel, so resume behaves exactly
    /// as with the strict policy; only a kernel panic or a power cut can reach either, and
    /// `--no-fsync` has already forfeited the data to those.
    fn append(&mut self, records: &[(u32, u32)], durable: bool) -> Result<()> {
        if records.is_empty() {
            return Ok(());
        }
        if self.file.is_none() {
            let file = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&self.path)
                .with_context(|| {
                    format!("failed to open resume journal {}", self.path.display())
                })?;
            self.file = Some(file);
        }
        let file = self
            .file
            .as_mut()
            .expect("resume journal handle was just opened");
        let mut buf = Vec::with_capacity(records.len() * RESUME_JOURNAL_RECORD);
        for (entry_id, chunk_index) in records {
            buf.extend_from_slice(&entry_id.to_le_bytes());
            buf.extend_from_slice(&chunk_index.to_le_bytes());
        }
        file.write_all(&buf)
            .with_context(|| format!("failed to append to {}", self.path.display()))?;
        if durable {
            file.sync_data()
                .with_context(|| format!("failed to sync {}", self.path.display()))?;
        }
        Ok(())
    }

    fn truncate(&mut self) -> Result<()> {
        self.file = None;
        remove_if_present(&self.path)
    }
}

fn remove_if_present(path: &Path) -> Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err).with_context(|| format!("failed to remove {}", path.display())),
    }
}

async fn journal_append(
    journal: &Arc<StdMutex<ResumeJournal>>,
    records: Vec<(u32, u32)>,
    durable: bool,
) -> Result<()> {
    if records.is_empty() {
        return Ok(());
    }
    let journal = Arc::clone(journal);
    spawn_blocking(move || {
        let mut guard = journal
            .lock()
            .map_err(|_| anyhow!("resume journal lock poisoned"))?;
        guard.append(&records, durable)
    })
    .await
    .context("resume journal append task failed")?
}

async fn journal_truncate(journal: &Arc<StdMutex<ResumeJournal>>) -> Result<()> {
    let journal = Arc::clone(journal);
    spawn_blocking(move || {
        let mut guard = journal
            .lock()
            .map_err(|_| anyhow!("resume journal lock poisoned"))?;
        guard.truncate()
    })
    .await
    .context("resume journal truncate task failed")?
}

/// Folds a journal into a checkpoint, returning how many completions it added.
///
/// The operation is a set UNION, so replaying the same journal twice is a no-op — that is
/// what makes a crash between "checkpoint written" and "journal removed" harmless. A crash
/// mid-append leaves a torn tail of fewer than `RESUME_JOURNAL_RECORD` bytes; it is
/// discarded and the chunk is simply re-sent, which is the same outcome the old
/// "lose up to `RESUME_FLUSH_EVERY_CHUNKS` completions" behaviour had.
fn apply_resume_journal(state: &mut ResumeState, path: &Path) -> Result<u64> {
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(0),
        Err(err) => {
            return Err(err)
                .with_context(|| format!("failed to open resume journal {}", path.display()))
        }
    };
    let index: HashMap<u32, usize> = state
        .files
        .iter()
        .enumerate()
        .map(|(pos, file)| (file.entry_id, pos))
        .collect();
    let mut reader = std::io::BufReader::new(file);
    let mut record = [0u8; RESUME_JOURNAL_RECORD];
    let mut applied = 0u64;
    loop {
        match reader.read_exact(&mut record) {
            Ok(()) => {}
            Err(err) if err.kind() == ErrorKind::UnexpectedEof => break,
            Err(err) => {
                return Err(err)
                    .with_context(|| format!("failed to read resume journal {}", path.display()))
            }
        }
        let entry_id = u32::from_le_bytes([record[0], record[1], record[2], record[3]]);
        let chunk_index = u32::from_le_bytes([record[4], record[5], record[6], record[7]]);
        // A record naming an entry or chunk this manifest does not have can only come from
        // a journal that outlived its state file; ignore it rather than fail the resume.
        let Some(&pos) = index.get(&entry_id) else {
            continue;
        };
        let Some(file) = state.files.get_mut(pos) else {
            continue;
        };
        if let Some(slot) = file.completed.get_mut(chunk_index as usize) {
            if !*slot {
                *slot = true;
                applied += 1;
            }
        }
    }
    Ok(applied)
}

#[derive(Clone, Debug, Default)]
struct TransferCounts {
    regular_files: u64,
    directories: u64,
    symlinks: u64,
    devices: u64,
    total_bytes: u64,
}

struct ProgressTracker {
    shared: Arc<ProgressShared>,
    task: Option<JoinHandle<()>>,
}

#[derive(Clone)]
struct ProgressHandle {
    shared: Arc<ProgressShared>,
}

struct ProgressShared {
    label: &'static str,
    enabled: bool,
    total_bytes: Option<u64>,
    total_files: u64,
    bytes_done: AtomicU64,
    resumed_bytes: AtomicU64,
    files_done: AtomicU64,
    workers: AtomicU64,
    current: StdMutex<String>,
    finished: AtomicBool,
    started_at: Instant,
}

impl ProgressTracker {
    fn new(label: &'static str, total_bytes: Option<u64>, total_files: u64) -> Self {
        let shared = Arc::new(ProgressShared {
            label,
            enabled: std::io::stderr().is_terminal(),
            total_bytes,
            total_files,
            bytes_done: AtomicU64::new(0),
            resumed_bytes: AtomicU64::new(0),
            files_done: AtomicU64::new(0),
            workers: AtomicU64::new(0),
            current: StdMutex::new(String::new()),
            finished: AtomicBool::new(false),
            started_at: Instant::now(),
        });
        let task_shared = Arc::clone(&shared);
        let task = tokio::spawn(async move {
            if !task_shared.enabled {
                return;
            }
            let mut interval = tokio::time::interval(PROGRESS_TICK);
            loop {
                interval.tick().await;
                render_progress(&task_shared, task_shared.started_at.elapsed(), false);
                if task_shared.finished.load(Ordering::Relaxed) {
                    render_progress(&task_shared, task_shared.started_at.elapsed(), true);
                    break;
                }
            }
        });
        Self {
            shared,
            task: Some(task),
        }
    }

    fn handle(&self) -> ProgressHandle {
        ProgressHandle {
            shared: Arc::clone(&self.shared),
        }
    }

    async fn finish(mut self) -> Duration {
        let elapsed = self.shared.started_at.elapsed();
        self.shared.finished.store(true, Ordering::Relaxed);
        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
        elapsed
    }
}

/// Error paths drop the tracker without calling `finish()`; without this the 250 ms
/// tick task would keep re-rendering a stale progress line for the process lifetime
/// (one leaked task per failed transfer under a persistent listener).
impl Drop for ProgressTracker {
    fn drop(&mut self) {
        self.shared.finished.store(true, Ordering::Relaxed);
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

impl ProgressHandle {
    fn set_current(&self, value: impl Into<String>) {
        *self.shared.current.lock().expect("progress mutex") = value.into();
    }

    fn add_bytes(&self, bytes: u64) {
        self.shared.bytes_done.fetch_add(bytes, Ordering::Relaxed);
    }

    fn add_resumed_bytes(&self, bytes: u64) {
        self.shared
            .resumed_bytes
            .fetch_add(bytes, Ordering::Relaxed);
    }

    fn worker_started(&self) {
        self.shared.workers.fetch_add(1, Ordering::Relaxed);
    }

    fn worker_finished(&self) {
        self.shared.workers.fetch_sub(1, Ordering::Relaxed);
    }

    fn add_file(&self) {
        self.shared.files_done.fetch_add(1, Ordering::Relaxed);
    }
}

pub async fn run_listener(options: ListenerOptions) -> Result<TransferOutcome> {
    test_seam::warn_if_active();
    // Each worker keeps up to FILE_CACHE_PER_WORKER open files on top of the transfer's own
    // sockets; make sure the soft descriptor limit can cover the worst case before the first
    // one is opened. Same reason the server reconciles it (P-12): EMFILE is not local to the
    // open that overflowed.
    crate::fdlimit::reconcile_fd_limit(MAX_PARALLEL as usize * FILE_CACHE_PER_WORKER);
    let transfer_id = options
        .transfer_id
        .clone()
        .unwrap_or_else(generate_transfer_id);
    if options.transfer_id.is_none() {
        println!("transfer id: {transfer_id}");
    }
    fs::create_dir_all(&options.dest_path)
        .await
        .with_context(|| {
            format!(
                "failed to create destination root {}",
                options.dest_path.display()
            )
        })?;

    let endpoint = Endpoint::parse(&options.to);
    // The listener cannot yet see the sender's `--parallel`, so the auto carrier count uses
    // the same cpu-based hint the sender's auto `--parallel` uses; they match in the common
    // (same-class hardware) case. Carriers only matter on the relay fallback path.
    let carriers = resolve_carriers(options.carriers, default_parallel_hint());
    info!(
        transfer_id = %transfer_id,
        dest_path = %options.dest_path.display(),
        udp = !options.relay_only,
        carriers,
        carriers_requested = options.carriers,
        relay_security = if endpoint.tls { "tls" } else { "plain" },
        "transfer listener starting"
    );

    let internal = TcpListener::bind(LOCAL_BIND)
        .await
        .context("failed to bind transfer listener loopback port")?;
    let local_port = internal.local_addr()?.port();
    // The first registration fails fast: a wrong secret or server is a
    // configuration error, not an outage.
    let provider = start_listener_provider(&options, &transfer_id, local_port, carriers).await?;
    let mut provider_task = tokio::spawn(provider.listen());

    let (conn_tx, mut conn_rx) = mpsc::unbounded_channel();
    let mut accept_task = tokio::spawn(async move {
        loop {
            let (stream, _) = internal.accept().await?;
            tune_tcp(&stream);
            if conn_tx.send(stream).is_err() {
                break;
            }
        }
        Ok::<(), anyhow::Error>(())
    });

    println!(
        "waiting for transfer {transfer_id} into {}",
        options.dest_path.display()
    );

    loop {
        let control = tokio::select! {
            maybe = conn_rx.recv() => match maybe {
                Some(s) => s,
                None => bail!("accept channel closed unexpectedly"),
            },
            // Losing the relay server while waiting for a sender (an outage,
            // an IP change, a server restart) is not the end of the listener:
            // it registers again and keeps waiting, in both modes (plan 005,
            // 1.7). Since the provider notices a dead server within seconds
            // (its silence deadline), exiting here would turn a 20 s outage
            // into a listener that is gone for good.
            result = &mut provider_task => {
                match result {
                    Ok(Ok(())) => warn!(transfer_id = %transfer_id,
                        "the listener's connection to the relay server ended; registering again"),
                    Ok(Err(err)) => warn!(%err, transfer_id = %transfer_id,
                        "the listener lost the relay server; registering again"),
                    Err(err) => bail!("transfer listener task failed: {err}"),
                }
                provider_task =
                    reregister_listener_provider(&options, &transfer_id, local_port, carriers).await;
                continue;
            }
            result = &mut accept_task => match result {
                Ok(Ok(())) => bail!("the listener stopped accepting local connections while waiting for a sender"),
                Ok(Err(err)) => return Err(err).context("transfer listener accept loop failed"),
                Err(err) => bail!("transfer listener accept task failed: {err}"),
            },
        };

        let outcome = receive_transfer(
            control,
            &mut conn_rx,
            options.dest_path.clone(),
            options.collision,
            options.ask_confirm,
            options.confirm_timeout,
            options.stall_timeout,
            !options.no_fsync,
        )
        .await;

        // A late data-stream connection from a previous transfer (only possible behind a
        // persistent listener) is not a real failure: drop it and keep serving.
        if let Some(stray) = outcome
            .as_ref()
            .err()
            .and_then(|err| err.downcast_ref::<StrayWorkerConnection>())
        {
            debug!(%stray, "ignored stray data-stream connection; waiting for the next sender");
            continue;
        }

        match outcome {
            Ok(mut o) => {
                o.transfer_id = transfer_id.clone();
                if !options.persistent {
                    // Allow tunnel relay to drain before aborting — prevents spurious "channel closed" warnings
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    provider_task.abort();
                    accept_task.abort();
                    let _ = provider_task.await;
                    let _ = accept_task.await;
                    return Ok(o);
                }
                println!(
                    "transfer complete, waiting for next transfer {transfer_id} into {}",
                    options.dest_path.display()
                );
                // Drain any leftover worker connections from the completed transfer.
                while conn_rx.try_recv().is_ok() {}
            }
            Err(err) => {
                if !options.persistent {
                    // Allow tunnel relay to drain before aborting — prevents spurious "channel closed" warnings
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    provider_task.abort();
                    accept_task.abort();
                    let _ = provider_task.await;
                    let _ = accept_task.await;
                    return Err(err);
                }
                warn!(%err, transfer_id = %transfer_id, "transfer failed in persistent mode; staging/resume state is kept for a retry — waiting for the next sender");
                // Drain any leftover connections from the failed transfer.
                while conn_rx.try_recv().is_ok() {}
            }
        }
    }
}

/// Register the transfer listener's secret provider with the relay server.
async fn start_listener_provider(
    options: &ListenerOptions,
    transfer_id: &str,
    local_port: u16,
    carriers: u16,
) -> Result<Client> {
    Client::new_secret_provider(
        LOCAL_HOST,
        local_port,
        &options.to,
        transfer_id,
        options.secret.as_deref(),
        options.insecure,
        !options.relay_only,
        options.stun_server.as_deref(),
        crate::holepunch::GatherOptions::from_flags(options.upnp, options.try_port_prediction),
        options.nat_udp_preferred_port,
        options.nat_udp_release_timeout,
        DEFAULT_MAX_CONNS,
        carriers,
        ProviderMeta::default(),
        None, // No access logging for transfer
    )
    .await
}

/// Register the listener's provider again after it lost the relay server,
/// retrying with the reconnect backoff (1, 2, 4, 8 s, then every 8 s) until the
/// server takes it. The first attempt waits one step: the server may still hold
/// the dead registration's transfer id for a moment, until its own silence
/// deadline frees it. The loopback listener the provider forwards to is kept,
/// so a sender reaching the new registration lands in the same accept loop.
async fn reregister_listener_provider(
    options: &ListenerOptions,
    transfer_id: &str,
    local_port: u16,
    carriers: u16,
) -> tokio::task::JoinHandle<Result<()>> {
    let mut backoff = crate::reconnect::Backoff::new();
    loop {
        tokio::time::sleep(backoff.next_delay()).await;
        match start_listener_provider(options, transfer_id, local_port, carriers).await {
            Ok(provider) => {
                info!(%transfer_id, "transfer listener registered again with the relay server");
                return tokio::spawn(provider.listen());
            }
            Err(err) => warn!(
                %err,
                %transfer_id,
                retry_in = ?backoff.peek(),
                "transfer listener could not register again; retrying"
            ),
        }
    }
}

pub async fn run_sender(options: SenderOptions) -> Result<TransferOutcome> {
    test_seam::warn_if_active();
    // Each worker keeps up to FILE_CACHE_PER_WORKER open files on top of the transfer's own
    // sockets; make sure the soft descriptor limit can cover the worst case before the first
    // one is opened. Same reason the server reconciles it (P-12): EMFILE is not local to the
    // open that overflowed.
    crate::fdlimit::reconcile_fd_limit(MAX_PARALLEL as usize * FILE_CACHE_PER_WORKER);
    let transfer_id = options
        .transfer_id
        .clone()
        .unwrap_or_else(generate_transfer_id);
    if options.transfer_id.is_none() {
        println!("transfer id: {transfer_id}");
    }

    // Gather all sources
    let mut all_sources = options.sources.clone();
    if !options.source_files.is_empty() {
        let source_files = options.source_files.clone();
        let extra = spawn_blocking(move || read_source_files(&source_files))
            .await
            .context("source-files read task failed")??;
        all_sources.extend(extra);
    }
    if all_sources.is_empty() {
        bail!("no sources specified; use --sources or --source-files");
    }
    // The stdin stream is mutually exclusive with filesystem sources: a single byte stream
    // has no manifest to merge with files. Reject the combination with a clear message
    // instead of failing later with a confusing "failed to stat stdin".
    if all_sources.len() > 1
        && all_sources
            .iter()
            .any(|s| matches!(parse_sender_source(s), SenderSource::Stdin))
    {
        bail!("'stdin' cannot be combined with other sources; send stdin on its own");
    }
    // Always display the source list; --ask-confirm additionally gates on y/N.
    let ask = options.ask_confirm;
    let sources_for_confirm = all_sources.clone();
    let confirmed = spawn_blocking(move || confirm_sources_sync(&sources_for_confirm, ask))
        .await
        .context("confirmation task failed")??;
    if !confirmed {
        bail!("transfer cancelled by user");
    }

    let plan = plan_transfer(transfer_id.clone(), &options, &all_sources).await?;
    // Auto (`--carriers 0`) matches the resolved worker count so each relay substream gets
    // its own TCP carrier (no single-connection HOL). Ignored on the direct UDP path.
    let carriers = resolve_carriers(options.carriers, plan.parallel);
    let endpoint = Endpoint::parse(&options.to);
    let proxy = Proxy::new(
        &options.to,
        LOCAL_BIND.parse().expect("local bind addr"),
        &plan.transfer_id,
        options.secret.as_deref(),
        options.insecure,
        !options.relay_only,
        options.stun_server.as_deref(),
        crate::holepunch::GatherOptions::from_flags(options.upnp, options.try_port_prediction),
        options.nat_udp_preferred_port,
        options.nat_udp_release_timeout,
        carriers,
        None,
        false,
    )
    .await?;
    let transport = TransportMode {
        direct_udp: proxy.is_direct(),
        relay_tls: endpoint.tls,
    };
    if !transport.direct_udp && !options.relay_only {
        info!(
            transfer_id = %plan.transfer_id,
            relay_security = transport.security(),
            "direct UDP unavailable, falling back to relay"
        );
    }
    info!(
        transfer_id = %plan.transfer_id,
        transport = %transport,
        carriers,
        carriers_requested = options.carriers,
        requested_parallel = plan.parallel,
        "transfer sender transport ready"
    );
    if !transport.direct_udp && plan.parallel > carriers {
        warn!(
            parallel = plan.parallel,
            carriers,
            "parallel workers exceed carrier connections; relay path may have HOL blocking — \
             raise --carriers (or leave it at 0/auto)"
        );
    }

    let local_addr = proxy.local_addr()?;
    let proxy_task = tokio::spawn(proxy.listen());
    let outcome = async {
        let control = connect_local(local_addr).await?;
        send_transfer(control, local_addr, plan, transport, options.stall_timeout).await
    }
    .await;
    // Allow tunnel relay to drain before aborting — prevents spurious "channel closed" warnings
    tokio::time::sleep(Duration::from_millis(50)).await;
    proxy_task.abort();
    let _ = proxy_task.await;
    outcome
}

async fn send_transfer(
    mut control: TcpStream,
    local_addr: std::net::SocketAddr,
    plan: PlannedTransfer,
    transport: TransportMode,
    stall_timeout: u64,
) -> Result<TransferOutcome> {
    let regular_files_total = plan
        .entries
        .iter()
        .filter(|entry| entry.manifest.kind.is_regular_file())
        .count() as u64;
    let root_name_display = display_component(&plan.root_name);
    let progress = ProgressTracker::new("sender", plan.total_bytes, regular_files_total);
    let handle = progress.handle();
    handle.set_current(root_name_display.clone());

    send_frame(
        &mut control,
        &Frame::Begin(BeginFrame {
            protocol_version: PROTOCOL_VERSION,
            transfer_id: plan.transfer_id.clone(),
            root_name: plan.root_name.clone(),
            root_source: plan.root_source,
            total_entries: plan.entries.len() as u64,
            total_bytes: plan.total_bytes,
            transport,
            requested_parallel: plan.parallel,
            multi_source: plan.multi_source,
        }),
    )
    .await?;
    for chunk in plan.entries.chunks(MANIFEST_CHUNK) {
        send_frame(
            &mut control,
            &Frame::ManifestChunk {
                entries: chunk.iter().map(|entry| entry.manifest.clone()).collect(),
            },
        )
        .await?;
    }
    send_frame(&mut control, &Frame::ManifestDone).await?;

    // Bug 003: on EOF after sending the manifest the listener is not running.
    // Peer-sent error frames still propagate as "peer reported an error: ..." so
    // tests that assert specific error messages (e.g. "destination already exists")
    // are unaffected.
    let accepted = recv_manifest_accepted(&mut control, &plan.transfer_id).await?;
    let (final_name, parallel, resumed_bytes, resume_plan) = match accepted {
        Frame::ManifestAccepted {
            final_name,
            parallel,
            resumed_bytes,
            resume,
        } => (final_name, parallel, resumed_bytes, resume),
        other => bail!("unexpected manifest response: {other:?}"),
    };
    info!(
        transfer_id = %plan.transfer_id,
        final_name = %display_component(&final_name),
        resumed_bytes,
        parallel,
        "transfer manifest accepted"
    );
    handle.add_resumed_bytes(resumed_bytes);

    let summary = if plan.root_source == RootSourceKind::Stdin {
        send_stdin_stream(&mut control, &plan, &handle, stall_timeout).await?
    } else {
        let tasks = build_chunk_tasks(&plan, &resume_plan)?;
        // Seed progress with fully-resumed files (no tasks emitted → add_file never called).
        {
            let completed_counts: BTreeMap<u32, usize> = resume_plan
                .iter()
                .map(|e| (e.entry_id, e.completed_chunks.len()))
                .collect();
            for entry in &plan.entries {
                if !entry.manifest.kind.is_regular_file() {
                    continue;
                }
                let done = completed_counts
                    .get(&entry.manifest.id)
                    .copied()
                    .unwrap_or(0);
                if done as u32 == entry.manifest.chunk_count {
                    handle.add_file();
                }
            }
        }
        if !tasks.is_empty() {
            send_chunked_files(
                local_addr,
                &plan.transfer_id,
                tasks,
                parallel,
                handle.clone(),
                stall_timeout,
            )
            .await?;
        }
        summary_from_entries(&plan.entries)?
    };

    send_frame(&mut control, &Frame::TransferSummary(summary.clone())).await?;
    let completed = match recv_frame(&mut control).await? {
        Some(Frame::Completed(done)) => done,
        Some(Frame::Error { message }) => bail!("peer reported an error: {message}"),
        Some(other) => bail!("unexpected final frame from receiver: {other:?}"),
        None => bail!(
            "transfer data fully sent, but the listener closed before confirming completion. \
             The destination may already be complete — re-run the same command to confirm \
             (it will re-verify idempotently)."
        ),
    };
    if completed.transfer_hash != summary.transfer_hash {
        bail!("receiver acknowledged a different transfer hash");
    }

    let elapsed = progress.finish().await;
    print_transfer_done(
        "sender",
        &root_name_display,
        completed.total_bytes,
        elapsed,
        None,
    );
    let _ = control.shutdown().await;
    Ok(TransferOutcome {
        transfer_id: plan.transfer_id,
        final_path: decode_native_path(&completed.final_path),
        total_bytes: completed.total_bytes,
        regular_files: completed.regular_files,
        transport,
    })
}

/// A small LRU of open files, shared in shape by both workers.
///
/// It exists to spare a re-open when consecutive chunks of one LARGE file land on the same
/// worker. The `HashMap` it replaces was UNBOUNDED, so a transfer of many small files — where
/// the cache can never hit, one chunk per file — grew it to one descriptor per file and died
/// with `Too many open files (os error 24)`. See `FILE_CACHE_PER_WORKER`.
struct OpenFiles<K: Eq + std::hash::Hash + Clone> {
    map: HashMap<K, tokio::fs::File>,
    order: VecDeque<K>,
    cap: usize,
}

impl<K: Eq + std::hash::Hash + Clone> OpenFiles<K> {
    fn new(cap: usize) -> Self {
        Self {
            map: HashMap::new(),
            order: VecDeque::new(),
            cap: cap.max(1),
        }
    }

    fn get_mut(&mut self, key: &K) -> Option<&mut tokio::fs::File> {
        if !self.map.contains_key(key) {
            return None;
        }
        if let Some(pos) = self.order.iter().position(|existing| existing == key) {
            let touched = self
                .order
                .remove(pos)
                .expect("position came from this deque");
            self.order.push_back(touched);
        }
        self.map.get_mut(key)
    }

    /// Inserts and returns whatever had to leave to stay within `cap`.
    ///
    /// The evicted file is handed BACK rather than dropped here because a `tokio::fs::File`
    /// buffers writes: the receiver must flush it, and only the caller knows whether this
    /// cache holds readers or writers.
    fn insert(&mut self, key: K, file: tokio::fs::File) -> Option<tokio::fs::File> {
        if let Some(replaced) = self.map.insert(key.clone(), file) {
            return Some(replaced);
        }
        self.order.push_back(key);
        if self.map.len() > self.cap {
            if let Some(oldest) = self.order.pop_front() {
                return self.map.remove(&oldest);
            }
        }
        None
    }
}

async fn send_chunked_files(
    local_addr: std::net::SocketAddr,
    transfer_id: &str,
    tasks: Vec<ChunkTask>,
    parallel: u16,
    progress: ProgressHandle,
    stall_timeout: u64,
) -> Result<()> {
    let injected_limit = injected_fail_after_chunks();
    let sent = Arc::new(AtomicU64::new(0));
    let queue = Arc::new(AsyncMutex::new(VecDeque::from(tasks)));
    let mut joins = JoinSet::new();
    let workers = parallel.clamp(1, MAX_PARALLEL) as usize;

    for _ in 0..workers {
        let queue = Arc::clone(&queue);
        let transfer_id = transfer_id.to_string();
        let progress = progress.clone();
        let sent = Arc::clone(&sent);
        joins.spawn(async move {
            let mut stream = connect_local(local_addr).await?;
            send_frame(
                &mut stream,
                &Frame::WorkerHello {
                    transfer_id: transfer_id.clone(),
                },
            )
            .await?;
            progress.worker_started();
            let worker_result = async {
                let mut file_cache: OpenFiles<PathBuf> = OpenFiles::new(FILE_CACHE_PER_WORKER);
                // One buffer per worker, reused for every chunk. A fresh `vec![0u8; len]`
                // per chunk allocated AND zeroed a megabyte that the very next read
                // overwrites in full — pure cost, and at a megabyte it is large enough for
                // glibc to hand it back to the kernel and take the page faults again on the
                // next chunk. The buffer grows to the largest chunk seen and never shrinks,
                // so the steady state is CHUNK_SIZE per worker: the same peak the old code
                // reached transiently anyway.
                let mut chunk_buf: Vec<u8> = Vec::new();
                loop {
                    let task = {
                        let mut guard = queue.lock().await;
                        guard.pop_front()
                    };
                    let Some(task) = task else {
                        send_frame(&mut stream, &Frame::WorkerDone).await?;
                        break Ok::<(), anyhow::Error>(());
                    };
                    if task.chunk_index == 0 {
                        progress.add_file();
                    }
                    if !task.rel_path.is_empty() {
                        progress.set_current(display_rel_path(&task.rel_path));
                    }
                    if chunk_buf.len() < task.len as usize {
                        chunk_buf.resize(task.len as usize, 0);
                    }
                    let chunk = &mut chunk_buf[..task.len as usize];
                    {
                        if file_cache.get_mut(&task.path).is_none() {
                            let opened =
                                tokio::fs::File::open(&task.path).await.with_context(|| {
                                    format!("failed to open source file {}", task.path.display())
                                })?;
                            // Read-only handles: an eviction just closes.
                            file_cache.insert(task.path.clone(), opened);
                        }
                        let file = file_cache
                            .get_mut(&task.path)
                            .expect("source file was just cached");
                        file.seek(std::io::SeekFrom::Start(task.offset)).await?;
                        file.read_exact(chunk).await?;
                    }
                    let digest = blake3::hash(chunk).to_hex().to_string();
                    send_frame(
                        &mut stream,
                        &Frame::ChunkStart {
                            entry_id: task.entry_id,
                            chunk_index: task.chunk_index,
                            offset: task.offset,
                            len: task.len,
                            blake3: digest,
                        },
                    )
                    .await?;
                    write_all_idle(&mut stream, chunk, stall_timeout).await?;
                    progress.add_bytes(task.len as u64);
                    let count = sent.fetch_add(1, Ordering::Relaxed) + 1;
                    if let Some(limit) = injected_limit {
                        if count >= limit {
                            // Chunks on their way are lost with the connection: without
                            // this pause the test that counts what survived measured how
                            // fast the relay is (12 failures in 100 runs).
                            tokio::time::sleep(Duration::from_secs(1)).await;
                            bail!("forced transfer interruption after {limit} chunks sent");
                        }
                    }
                }
            }
            .await;
            // Read terminal frame from receiver (WorkerComplete or Error)
            if worker_result.is_ok() {
                let terminal = async {
                    match with_stall(stall_timeout, expect_frame(&mut stream)).await? {
                        Frame::WorkerComplete => Ok(()),
                        Frame::Error { message } => {
                            bail!("receiver worker reported error: {message}")
                        }
                        other => bail!("unexpected terminal worker frame: {other:?}"),
                    }
                }
                .await;
                progress.worker_finished();
                return terminal;
            }
            progress.worker_finished();
            if let Err(err) = &worker_result {
                warn!(%err, "transfer worker failed");
            }
            worker_result
        });
    }

    while let Some(joined) = joins.join_next().await {
        joined.context("worker join failed")??;
    }
    Ok(())
}

async fn send_stdin_stream(
    control: &mut TcpStream,
    plan: &PlannedTransfer,
    progress: &ProgressHandle,
    stall_timeout: u64,
) -> Result<TransferSummary> {
    let entry = plan
        .entries
        .first()
        .context("stdin transfer is missing its manifest entry")?;
    progress.set_current("stdin");
    let mut stdin = io::stdin();
    let mut buffer = vec![0u8; COPY_BUFFER];
    let mut total = 0u64;
    let mut hasher = blake3::Hasher::new();
    loop {
        let read = stdin
            .read(&mut buffer)
            .await
            .context("failed to read stdin")?;
        if read == 0 {
            break;
        }
        send_frame(control, &Frame::StreamChunk { len: read as u32 }).await?;
        write_all_idle(control, &buffer[..read], stall_timeout).await?;
        hasher.update(&buffer[..read]);
        total += read as u64;
        progress.add_bytes(read as u64);
    }
    let digest = hasher.finalize().to_hex().to_string();
    send_frame(
        control,
        &Frame::StreamEnd {
            size: total,
            blake3: digest.clone(),
        },
    )
    .await?;
    // The receiver verifies incrementally and replies right after StreamEnd, so this
    // wait is stall-bounded (unlike the final Completed wait, which can legitimately
    // take long while the receiver re-hashes resumed files and commits).
    match with_stall(stall_timeout, expect_frame(control)).await? {
        Frame::StreamVerified { size, blake3 } => {
            if size != total || blake3 != digest {
                bail!("receiver did not verify the same stdin stream");
            }
        }
        other => bail!("unexpected stdin verification frame: {other:?}"),
    }
    let manifest = ManifestEntry {
        size: Some(total),
        full_hash: Some(digest),
        ..entry.manifest.clone()
    };
    summary_from_materialized_entries(&[manifest])
}

#[allow(clippy::too_many_arguments)]
async fn receive_transfer(
    mut control: TcpStream,
    incoming: &mut mpsc::UnboundedReceiver<TcpStream>,
    dest_root: PathBuf,
    collision: CollisionPolicy,
    ask_confirm: bool,
    confirm_timeout: u64,
    stall_timeout: u64,
    fsync_staged: bool,
) -> Result<TransferOutcome> {
    // Tracks the stdin temp stage dir so we can clean it up on failure (F5).
    let mut cleanup_stdin_dir: Option<PathBuf> = None;

    let outcome = async {
        // The pre-manifest phase (Begin + manifest frames) must be stall-bounded too:
        // an alive-but-silent sender would otherwise pin the listener forever (a
        // persistent listener serves control connections sequentially).
        let begin = match with_stall(stall_timeout, expect_frame(&mut control)).await? {
            Frame::Begin(begin) => begin,
            // A late data-stream connection from a previous (persistent) transfer. Surface it
            // as a typed, non-fatal error so the listener can skip it and keep serving.
            Frame::WorkerHello { transfer_id } => {
                return Err(StrayWorkerConnection { transfer_id }.into());
            }
            other => bail!(
                "expected a Begin frame to start a transfer, got {other:?} \
                 (protocol desync or a connection from an incompatible client)"
            ),
        };
        if begin.protocol_version != PROTOCOL_VERSION {
            bail!(
                "unsupported transfer protocol version {}",
                begin.protocol_version
            );
        }
        info!(
            transfer_id = %begin.transfer_id,
            transport = %begin.transport,
            relay_security = begin.transport.security(),
            "transfer incoming"
        );

        let plan =
            receive_manifest(
                &mut control,
                begin,
                &dest_root,
                collision,
                stall_timeout,
                fsync_staged,
            )
            .await?;

        // Idempotent re-completion: the destination already holds content identical to this
        // manifest (a prior run committed but the Completed frame was lost, or the user simply
        // re-ran the same transfer). Re-acknowledge over the normal protocol so the sender
        // finishes cleanly, without re-sending any data and without a false collision.
        if plan.already_complete {
            // The summary is recomputed from the manifest the sender just sent; its
            // transfer_hash must match what the sender will report.
            let summary = summary_from_materialized_entries(&plan.entries)?;
            send_frame(
                &mut control,
                &Frame::ManifestAccepted {
                    final_name: plan.final_name.clone(),
                    parallel: 1,
                    resumed_bytes: summary.total_bytes,
                    resume: all_chunks_complete_plan(&plan.entries),
                },
            )
            .await?;
            // Sender sees all-complete plan → 0 tasks → no workers → sends TransferSummary.
            match expect_frame(&mut control).await? {
                Frame::TransferSummary(sender_summary) => {
                    if sender_summary.transfer_hash != summary.transfer_hash {
                        bail!("re-sent transfer does not match the existing destination content");
                    }
                }
                other => bail!("unexpected frame during idempotent re-completion: {other:?}"),
            }
            let final_path = plan.final_path.clone();
            send_frame(
                &mut control,
                &Frame::Completed(CompletedFrame {
                    final_path: encode_native_path(&final_path),
                    total_bytes: summary.total_bytes,
                    regular_files: summary.regular_files,
                    transfer_hash: summary.transfer_hash.clone(),
                }),
            )
            .await?;
            let _ = control.shutdown().await;
            info!(
                transfer_id = %plan.begin.transfer_id,
                "destination already matches the manifest; re-acknowledged idempotently"
            );
            return Ok(TransferOutcome {
                transfer_id: plan.begin.transfer_id,
                final_path,
                total_bytes: summary.total_bytes,
                regular_files: summary.regular_files,
                transport: plan.begin.transport,
            });
        }

        // Track stdin temp dir for cleanup on failure.
        if plan.begin.root_source == RootSourceKind::Stdin {
            cleanup_stdin_dir = Some(plan.stage_dir.clone());
        }

        // Always display the incoming file list; when ask_confirm is set and the
        // source is not stdin, wait for the user to confirm before proceeding.
        {
            let begin_clone = plan.begin.clone();
            let entries_clone = plan.entries.clone();
            let dest_root_clone = dest_root.clone();
            let confirm_fut = spawn_blocking(move || {
                display_and_confirm_manifest_sync(
                    &begin_clone,
                    &entries_clone,
                    &dest_root_clone,
                    ask_confirm,
                )
            });
            // When confirm_timeout > 0 and ask_confirm is active, wrap the blocking read in
            // a timeout. Note: tokio::time::timeout cancels the async join-handle, but the
            // underlying blocking OS read on /dev/tty keeps running on the blocking-thread pool
            // until it gets input. The async task is unblocked regardless, so the sender
            // receives a timely rejection frame.
            let accepted = if confirm_timeout > 0 && ask_confirm {
                match tokio::time::timeout(
                    Duration::from_secs(confirm_timeout),
                    confirm_fut,
                )
                .await
                {
                    Ok(joined) => joined.context("manifest confirmation task failed")??,
                    Err(_) => {
                        // The single error frame is sent by the outer error handler below
                        // (avoids sending two Error frames for one failure).
                        let _ = tokio::fs::remove_dir_all(&plan.stage_dir).await;
                        cleanup_stdin_dir = None;
                        bail!(
                            "transfer rejected by receiver (confirmation timed out after {confirm_timeout}s)"
                        );
                    }
                }
            } else {
                confirm_fut
                    .await
                    .context("manifest confirmation task failed")??
            };
            if !accepted {
                // Clean up any staging state created by receive_manifest. The error frame that
                // informs the sender is sent once by the outer error handler below.
                let _ = tokio::fs::remove_dir_all(&plan.stage_dir).await;
                cleanup_stdin_dir = None; // already cleaned above
                bail!("transfer rejected by receiver");
            }
        }

        send_frame(
            &mut control,
            &Frame::ManifestAccepted {
                final_name: plan.final_name.clone(),
                parallel: plan.begin.requested_parallel.clamp(1, MAX_PARALLEL),
                resumed_bytes: plan.resumed_bytes,
                resume: plan.resume_plan.clone(),
            },
        )
        .await?;

        let total_files = plan
            .entries
            .iter()
            .filter(|entry| entry.kind.is_regular_file())
            .count() as u64;
        let progress = ProgressTracker::new("listener", plan.begin.total_bytes, total_files);
        let handle = progress.handle();
        handle.add_resumed_bytes(plan.resumed_bytes);
        handle.set_current(display_component(&plan.final_name));

        let sender_summary = if plan.begin.root_source == RootSourceKind::Stdin {
            receive_stdin_stream(&mut control, &plan, &handle, stall_timeout).await?
        } else {
            receive_filesystem_streams(&mut control, incoming, &plan, &handle, stall_timeout)
                .await?
        };

        let local_summary = verify_summary(&plan).await?;
        if sender_summary != local_summary {
            bail!("sender summary does not match receiver state");
        }
        // Release the journal handle BEFORE the staging directory is removed. Unix
        // unlinks an open file happily, but Windows refuses to remove a directory that
        // still holds one and `commit_stage` swallows that error — the transfer would
        // report success while leaving its state directory behind for every later run of
        // the same transfer id to find.
        if let Some(resume) = &plan.resume {
            resume.close_journal().await?;
        }
        commit_stage(&plan, collision).await?;
        send_frame(
            &mut control,
            &Frame::Completed(CompletedFrame {
                final_path: encode_native_path(&plan.final_path),
                total_bytes: local_summary.total_bytes,
                regular_files: local_summary.regular_files,
                transfer_hash: local_summary.transfer_hash.clone(),
            }),
        )
        .await?;
        let elapsed = progress.finish().await;
        let dest_name = plan
            .final_path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| plan.final_path.to_string_lossy().to_string());
        print_transfer_done(
            "listener",
            &dest_name,
            local_summary.total_bytes,
            elapsed,
            Some(&plan.final_path),
        );
        let _ = control.shutdown().await;

        Ok(TransferOutcome {
            transfer_id: plan.begin.transfer_id,
            final_path: plan.final_path,
            total_bytes: local_summary.total_bytes,
            regular_files: local_summary.regular_files,
            transport: plan.begin.transport,
        })
    }
    .await;

    if let Err(err) = &outcome {
        let _ = send_frame(
            &mut control,
            &Frame::Error {
                message: err.to_string(),
            },
        )
        .await;
        // Clean up the stdin temp stage dir on failure (F5).
        if let Some(dir) = &cleanup_stdin_dir {
            let _ = tokio::fs::remove_dir_all(dir).await;
        }
    }
    outcome
}

/// Marker error: the first frame on a freshly accepted control connection was a `WorkerHello`,
/// i.e. a late data-stream connection left over from a previous transfer (only possible with a
/// persistent listener). The listener treats this as non-fatal and waits for the next sender
/// instead of failing a real transfer. See `run_listener`.
#[derive(Debug)]
struct StrayWorkerConnection {
    transfer_id: String,
}

impl fmt::Display for StrayWorkerConnection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "stray data-stream connection from a previous transfer (id {})",
            self.transfer_id
        )
    }
}

impl std::error::Error for StrayWorkerConnection {}

/// Block until the control connection reports EOF or an error. Returns the resulting error.
///
/// Used as a `select!` arm while the receiver waits for data-stream connections: until every
/// worker has connected, the sender sends nothing on the control channel, so a readable or
/// closed control stream means the sender went away (interrupted/killed/network drop). `peek`
/// is used so this never consumes protocol bytes and stays cancellation-safe.
async fn control_disconnected(control: &TcpStream) -> anyhow::Error {
    let mut probe = [0u8; 1];
    match control.peek(&mut probe).await {
        Ok(0) => anyhow!("sender disconnected before all data streams connected"),
        // Nothing legitimate arrives on the control channel during the accept phase.
        Ok(_) => anyhow!("unexpected control data before all data streams connected"),
        Err(err) => anyhow::Error::from(err)
            .context("control connection failed while waiting for data streams"),
    }
}

/// Accept the next worker data stream, aborting promptly (instead of hanging forever) if the
/// sender disappears or stalls before all streams arrive. Watches three things: a new worker
/// connection, the control connection closing (peer death), and — when enabled — an idle
/// `stall_timeout`.
async fn accept_worker_stream(
    incoming: &mut mpsc::UnboundedReceiver<TcpStream>,
    control: &mut TcpStream,
    stall_timeout: u64,
) -> Result<TcpStream> {
    let idle = Duration::from_secs(stall_timeout.max(1));
    tokio::select! {
        maybe = incoming.recv() => {
            maybe.context("worker channel closed before all data streams connected")
        }
        err = control_disconnected(control) => Err(err),
        _ = tokio::time::sleep(idle), if stall_timeout > 0 => {
            bail!("timed out after {stall_timeout}s waiting for the sender's data streams")
        }
    }
}

async fn receive_filesystem_streams(
    control: &mut TcpStream,
    incoming: &mut mpsc::UnboundedReceiver<TcpStream>,
    plan: &ReceiverPlan,
    progress: &ProgressHandle,
    stall_timeout: u64,
) -> Result<TransferSummary> {
    let resume = plan
        .resume
        .as_ref()
        .context("filesystem transfer is missing resume state")?
        .clone();
    let mut workers = JoinSet::new();
    let expected_workers = expected_worker_connections(plan);

    // `expect_frame(control)` is not cancellation-safe: if a `select!` branch drops it
    // after the 4-byte length prefix was read, the next read starts at the JSON body.
    // Accept worker streams first, then read the summary once all workers drained.
    //
    // `accept_worker_stream` watches the control connection so that if the sender dies
    // (interrupt/kill/network drop) after `ManifestAccepted` but before opening every data
    // stream, the receiver aborts with a clear error instead of blocking forever.
    // Bound on non-worker connections tolerated during the accept phase (e.g. a second
    // sender's control connection): each is answered with an Error frame and dropped
    // WITHOUT failing the in-flight transfer. The bound keeps a hostile peer from
    // spinning this loop forever.
    const STRAY_CONNECTION_LIMIT: usize = 64;
    let mut strays = 0usize;
    let mut connected = 0usize;
    while connected < expected_workers {
        let mut stream = accept_worker_stream(incoming, control, stall_timeout)
            .await
            .with_context(|| {
                format!("only {connected} of {expected_workers} data streams connected")
            })?;
        // Validate the first frame HERE instead of inside the spawned worker: a stray
        // connection (another sender's Begin racing the in-flight transfer) used to be
        // spawned as a worker, whose failure aborted the whole transfer.
        match with_stall(stall_timeout, expect_frame(&mut stream)).await {
            Ok(Frame::WorkerHello { transfer_id }) if transfer_id == resume.transfer_id => {}
            Ok(other) => {
                strays += 1;
                if strays > STRAY_CONNECTION_LIMIT {
                    bail!("too many unexpected connections while waiting for data streams");
                }
                let message = match other {
                    Frame::Begin(_) => {
                        "listener is busy with an in-flight transfer; retry when it completes"
                            .to_string()
                    }
                    Frame::WorkerHello { transfer_id } => {
                        format!("data stream for unexpected transfer id {transfer_id}")
                    }
                    other => format!("unexpected first worker frame: {other:?}"),
                };
                warn!(%message, "ignoring stray connection during transfer accept phase");
                let _ = send_frame(&mut stream, &Frame::Error { message }).await;
                continue;
            }
            Err(err) => {
                // A stalled/broken half-open conn: drop it and keep waiting, bounded
                // by the same stray budget.
                strays += 1;
                if strays > STRAY_CONNECTION_LIMIT {
                    return Err(err)
                        .context("too many broken connections while waiting for data streams");
                }
                warn!(%err, "dropping broken connection during transfer accept phase");
                continue;
            }
        }
        connected += 1;
        let resume = resume.clone();
        let progress = progress.clone();
        workers.spawn(async move {
            handle_worker_connection(stream, resume, progress, stall_timeout).await
        });
    }
    while let Some(joined) = workers.join_next().await {
        let joined = joined.context("worker join failed")?;
        joined?;
    }
    with_stall(stall_timeout, async {
        match expect_frame(control).await? {
            Frame::TransferSummary(summary) => Ok(summary),
            other => {
                bail!("unexpected control frame while waiting for transfer summary: {other:?}")
            }
        }
    })
    .await
}

fn expected_worker_connections(plan: &ReceiverPlan) -> usize {
    let completed: BTreeMap<u32, usize> = plan
        .resume_plan
        .iter()
        .map(|entry| (entry.entry_id, entry.completed_chunks.len()))
        .collect();
    let pending_chunks = plan
        .entries
        .iter()
        .filter(|entry| entry.kind.is_regular_file())
        .map(|entry| {
            let done = completed.get(&entry.id).copied().unwrap_or_default() as u32;
            entry.chunk_count.saturating_sub(done) as usize
        })
        .sum::<usize>();
    if pending_chunks == 0 {
        0
    } else {
        plan.begin.requested_parallel.clamp(1, MAX_PARALLEL) as usize
    }
}

/// Validate that a ChunkStart's geometry matches the manifest for the given entry.
/// Rejects peer-controlled `offset`/`len` before any allocation, bounding allocation to
/// at most CHUNK_SIZE bytes.
fn validate_chunk_geometry(
    entry: &ManifestEntry,
    chunk_index: u32,
    offset: u64,
    len: u32,
) -> Result<()> {
    let size = entry
        .size
        .context("regular file manifest entry missing size")?;
    if chunk_index >= entry.chunk_count {
        bail!(
            "chunk index {chunk_index} out of range ({}) for {}",
            entry.chunk_count,
            display_rel_path(&entry.rel_path)
        );
    }
    let expected_off = chunk_index as u64 * CHUNK_SIZE as u64;
    let expected_len = chunk_len(size, chunk_index);
    if offset != expected_off || len as u64 != expected_len {
        bail!(
            "chunk geometry mismatch for {} chunk {chunk_index}: \
             got off={offset} len={len}, expected off={expected_off} len={expected_len}",
            display_rel_path(&entry.rel_path)
        );
    }
    Ok(())
}

/// The `WorkerHello` frame has already been read and validated by the accept loop in
/// `receive_filesystem_streams` (so a stray non-worker connection can be rejected
/// without failing the transfer); this function starts directly at the chunk loop.
async fn handle_worker_connection(
    mut stream: TcpStream,
    resume: Arc<ResumeShared>,
    progress: ProgressHandle,
    stall_timeout: u64,
) -> Result<()> {
    progress.worker_started();
    let mut file_cache: OpenFiles<u32> = OpenFiles::new(FILE_CACHE_PER_WORKER);
    // Reused for every chunk — see the sender's `chunk_buf` for why a per-chunk
    // `vec![0u8; len]` is pure cost.
    let mut payload_buf: Vec<u8> = Vec::new();
    let worker_result = async {
        loop {
            match with_stall(stall_timeout, recv_frame(&mut stream)).await? {
                Some(Frame::ChunkStart {
                    entry_id,
                    chunk_index,
                    offset,
                    len,
                    blake3,
                }) => {
                    let entry = resume
                        .entries
                        .get(&entry_id)
                        .with_context(|| format!("unknown entry id {entry_id}"))?
                        .clone();
                    if !entry.kind.is_regular_file() {
                        bail!("chunk data is only valid for regular files");
                    }
                    validate_chunk_geometry(&entry, chunk_index, offset, len)?;
                    if payload_buf.len() < len as usize {
                        payload_buf.resize(len as usize, 0);
                    }
                    let payload = &mut payload_buf[..len as usize];
                    read_exact_idle(&mut stream, payload, stall_timeout).await?;
                    let local_hash = blake3::hash(payload).to_hex().to_string();
                    if local_hash != blake3 {
                        bail!(
                            "chunk hash mismatch for {} chunk {}",
                            display_rel_path(&entry.rel_path),
                            chunk_index
                        );
                    }
                    if !resume.is_chunk_complete(entry_id, chunk_index).await? {
                        let path = stage_path(&resume.stage_root, &entry.rel_path)?;
                        if file_cache.get_mut(&entry_id).is_none() {
                            let opened = tokio::fs::OpenOptions::new()
                                .create(false)
                                .truncate(false)
                                .write(true)
                                .open(&path)
                                .await
                                .with_context(|| {
                                    format!("failed to open staged file {}", path.display())
                                })?;
                            if let Some(mut evicted) = file_cache.insert(entry_id, opened) {
                                evicted.flush().await?;
                            }
                        }
                        let file = file_cache
                            .get_mut(&entry_id)
                            .expect("staged file was just cached");
                        file.seek(std::io::SeekFrom::Start(offset)).await?;
                        file.write_all(payload).await?;
                        // `tokio::fs::File::write_all` returns once the bytes are in the
                        // File's OWN buffer, with the write still queued on the blocking
                        // pool. `sync_staged_files` re-opens the path BY NAME, so without
                        // this flush the fsync could run against a file description that has
                        // not seen the bytes — the resume state would then record a chunk as
                        // durable while its data was still inside this process.
                        file.flush().await?;
                        resume
                            .mark_chunk_complete(entry_id, chunk_index, &path)
                            .await?;
                    }
                    if chunk_index == 0 {
                        progress.add_file();
                    }
                    if !entry.rel_path.is_empty() {
                        progress.set_current(display_rel_path(&entry.rel_path));
                    }
                    progress.add_bytes(len as u64);
                }
                Some(Frame::WorkerDone) => {
                    resume.flush_pending().await?;
                    send_frame(&mut stream, &Frame::WorkerComplete).await?;
                    break Ok::<(), anyhow::Error>(());
                }
                Some(Frame::Error { message }) => bail!("sender worker aborted: {message}"),
                Some(other) => bail!("unexpected worker frame: {other:?}"),
                // A clean WorkerDone always precedes a normal close; EOF here means the sender
                // was interrupted mid-stream. Fail fast with a clear message rather than
                // silently treating a truncated stream as complete (verification would later
                // reject it with a more confusing hash mismatch).
                None => bail!("data stream closed before WorkerDone (sender interrupted?)"),
            }
        }
    }
    .await;
    // Ensure partial progress is persisted even on error/EOF paths
    let flush_result = resume.flush_pending().await;
    if let Err(err) = &worker_result {
        let _ = send_frame(
            &mut stream,
            &Frame::Error {
                message: err.to_string(),
            },
        )
        .await;
    }
    progress.worker_finished();
    flush_result?;
    worker_result
}

async fn receive_stdin_stream(
    control: &mut TcpStream,
    plan: &ReceiverPlan,
    progress: &ProgressHandle,
    stall_timeout: u64,
) -> Result<TransferSummary> {
    let entry = plan
        .entries
        .first()
        .context("stdin receiver plan is missing its manifest entry")?
        .clone();
    progress.set_current("stdin");
    let path = stage_path(&plan.stage_root, &entry.rel_path)?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).await?;
    }
    let mut file = File::create(&path)
        .await
        .with_context(|| format!("failed to create destination file {}", path.display()))?;
    let mut total = 0u64;
    let mut hasher = blake3::Hasher::new();
    loop {
        match with_stall(stall_timeout, expect_frame(control)).await? {
            Frame::StreamChunk { len } => {
                if len == 0 || len as usize > STREAM_CHUNK_MAX {
                    bail!("stdin stream chunk length {len} out of bounds (max {STREAM_CHUNK_MAX})");
                }
                let mut buf = vec![0u8; len as usize];
                read_exact_idle(control, &mut buf, stall_timeout).await?;
                file.write_all(&buf).await?;
                hasher.update(&buf);
                total += len as u64;
                progress.add_bytes(len as u64);
            }
            Frame::StreamEnd { size, blake3 } => {
                file.flush().await?;
                file.sync_all().await?;
                set_file_mode(&path, entry.mode).await?;
                let local = hasher.finalize().to_hex().to_string();
                if size != total {
                    bail!("stdin byte count mismatch");
                }
                if blake3 != local {
                    bail!("stdin stream hash mismatch");
                }
                send_frame(
                    control,
                    &Frame::StreamVerified {
                        size,
                        blake3: local.clone(),
                    },
                )
                .await?;
                let materialized = ManifestEntry {
                    size: Some(size),
                    full_hash: Some(local),
                    ..entry
                };
                return summary_from_materialized_entries(&[materialized]);
            }
            other => bail!("unexpected frame in stdin stream: {other:?}"),
        }
    }
}

async fn receive_manifest(
    control: &mut TcpStream,
    begin: BeginFrame,
    dest_root: &Path,
    collision: CollisionPolicy,
    stall_timeout: u64,
    fsync_staged: bool,
) -> Result<ReceiverPlan> {
    if begin.total_entries > MAX_MANIFEST_ENTRIES {
        bail!(
            "manifest declares {} entries, above the supported maximum of {} — \
             archive the tree (e.g. tar) and send it as a single file instead",
            begin.total_entries,
            MAX_MANIFEST_ENTRIES
        );
    }
    let mut entries = Vec::with_capacity(begin.total_entries as usize);
    loop {
        match with_stall(stall_timeout, expect_frame(control)).await? {
            Frame::ManifestChunk { entries: chunk } => {
                entries.extend(chunk);
                // Enforce the declared count *while receiving*: without this a peer
                // could stream manifest frames unboundedly before the post-loop check.
                if entries.len() as u64 > begin.total_entries {
                    bail!(
                        "peer sent more manifest entries than the declared {}",
                        begin.total_entries
                    );
                }
            }
            Frame::ManifestDone => break,
            other => bail!("unexpected frame while receiving manifest: {other:?}"),
        }
    }
    if entries.len() as u64 != begin.total_entries {
        bail!("manifest entry count mismatch");
    }
    validate_manifest(&begin, &entries)?;
    let root_name_local = decode_root_name(&begin.root_name)?;
    let manifest_hash = manifest_hash(&begin.root_name, begin.root_source, &entries)?;

    if begin.root_source == RootSourceKind::Stdin {
        let final_name_local =
            resolve_final_name_local(dest_root, &root_name_local, collision).await?;
        let final_name = encode_component_os(&final_name_local);
        let stage_dir = temp_stage_dir(dest_root);
        let stage_root = stage_dir.join(stage_name(&final_name_local));
        fs::create_dir_all(&stage_dir)
            .await
            .with_context(|| format!("failed to create stage dir {}", stage_dir.display()))?;
        return Ok(ReceiverPlan {
            begin,
            entries,
            final_name,
            final_path: dest_root.join(final_name_local),
            stage_dir,
            stage_root,
            resume: None,
            resumed_bytes: 0,
            resume_plan: Vec::new(),
            multi_source: false,
            already_complete: false,
        });
    }

    // For multi_source (no --output), stage inside a hidden sub-directory so that
    // commit_stage can rename each top-level child individually into dest_root.
    let multi_source = begin.multi_source;

    let stage_dir = resume_state_dir(dest_root, &begin.transfer_id);

    // Idempotent re-completion (content-based): if the destination already holds content
    // identical to this manifest, re-acknowledge without re-transferring. This must run
    // before `resolve_final_name_local`, which would otherwise reject a `Fail` collision.
    // No on-disk marker is kept — the destination's own content is the source of truth.
    // Skipped when an in-progress resume state exists (that takes priority).
    let candidate_final = if multi_source {
        dest_root.to_path_buf()
    } else {
        dest_root.join(&root_name_local)
    };
    if !fs::try_exists(stage_dir.join(RESUME_STATE_FILE)).await?
        && destination_satisfies_manifest(&candidate_final, &entries, multi_source).await?
    {
        return Ok(ReceiverPlan {
            begin,
            entries,
            final_name: encode_component_os(&root_name_local),
            final_path: candidate_final,
            stage_dir,
            stage_root: root_name_local.into(),
            resume: None,
            resumed_bytes: 0,
            resume_plan: Vec::new(),
            multi_source,
            already_complete: true,
        });
    }

    let state_file = stage_dir.join(RESUME_STATE_FILE);
    let journal_file = stage_dir.join(RESUME_JOURNAL_FILE);
    let existing_state = if fs::try_exists(&state_file).await? {
        load_resume_state(&state_file).await?
    } else {
        None
    };
    let (final_name, final_name_local, state, resumed_bytes, resume_plan) = if let Some(state) =
        existing_state
    {
        if state.protocol_version != PROTOCOL_VERSION {
            bail!(
                "resume state for transfer {} was created by protocol version {}",
                begin.transfer_id,
                state.protocol_version
            );
        }
        if state.transfer_id != begin.transfer_id || state.manifest_hash != manifest_hash {
            bail!(
                "resume state for transfer {} does not match the current manifest; remove {} to start fresh",
                begin.transfer_id,
                stage_dir.display()
            );
        }
        // Fold the journal into the checkpoint BEFORE planning: the checkpoint on disk is
        // only as fresh as the last `reset_file`/creation, and everything completed since
        // then lives in the journal. Re-writing the checkpoint and dropping the journal here
        // is also what bounds the journal at 8 bytes per chunk of one run.
        let (state, replayed) = {
            let journal_file = journal_file.clone();
            spawn_blocking(move || {
                let mut state = state;
                let applied = apply_resume_journal(&mut state, &journal_file)?;
                Ok::<_, anyhow::Error>((state, applied))
            })
            .await
            .context("resume journal replay task failed")??
        };
        if replayed > 0 {
            debug!(
                transfer_id = %begin.transfer_id,
                chunks = replayed,
                "replayed resume journal into the checkpoint"
            );
            persist_resume_state(&state_file, &state).await?;
            truncate_resume_journal(&journal_file).await?;
        }
        let (resumed_bytes, resume_plan) = build_resume_plan(&entries, &state)?;
        let final_name_local = decode_root_name(&state.final_name)?;
        (
            state.final_name.clone(),
            final_name_local,
            state,
            resumed_bytes,
            resume_plan,
        )
    } else {
        fs::create_dir_all(&stage_dir)
            .await
            .with_context(|| format!("failed to create state directory {}", stage_dir.display()))?;
        let (final_name, final_name_local) = if multi_source {
            // Use a fixed staging sub-dir; final_path will be dest_root itself.
            let name = OsString::from(MULTI_SOURCE_STAGE_ROOT);
            let encoded = encode_component_os(OsStr::new(MULTI_SOURCE_STAGE_ROOT));
            (encoded, name)
        } else {
            let local = resolve_final_name_local(dest_root, &root_name_local, collision).await?;
            let encoded = encode_component_os(&local);
            (encoded, local)
        };
        let state = ResumeState {
            protocol_version: PROTOCOL_VERSION,
            transfer_id: begin.transfer_id.clone(),
            manifest_hash: manifest_hash.clone(),
            final_name: final_name.clone(),
            files: entries
                .iter()
                .filter(|entry| entry.kind.is_regular_file())
                .map(|entry| FileResumeState {
                    entry_id: entry.id,
                    completed: vec![false; entry.chunk_count as usize],
                })
                .collect(),
        };
        persist_resume_state(&state_file, &state).await?;
        // A journal left behind by an earlier transfer that reused this staging directory
        // would otherwise be replayed against an unrelated manifest.
        truncate_resume_journal(&journal_file).await?;
        (final_name, final_name_local, state, 0, Vec::new())
    };
    let stage_root = stage_dir.join(stage_name(&final_name_local));
    prepare_stage_entries(&stage_root, &entries).await?;
    let resume = Arc::new(ResumeShared {
        transfer_id: begin.transfer_id.clone(),
        state_file,
        stage_root: stage_root.clone(),
        entries: Arc::new(
            entries
                .iter()
                .cloned()
                .map(|entry| (entry.id, entry))
                .collect(),
        ),
        runtime: Arc::new(AsyncMutex::new(ResumeRuntime::new(state))),
        persist_lock: Arc::new(AsyncMutex::new(())),
        journal: Arc::new(StdMutex::new(ResumeJournal::new(journal_file))),
        fsync_staged,
    });

    // For multi_source, final_path is dest_root (already exists); commit_stage
    // will move individual children rather than renaming the whole stage_root.
    let final_path = if multi_source {
        dest_root.to_path_buf()
    } else {
        dest_root.join(&final_name_local)
    };

    Ok(ReceiverPlan {
        begin,
        entries,
        final_name,
        final_path,
        stage_dir,
        stage_root,
        resume: Some(resume),
        resumed_bytes,
        resume_plan,
        multi_source,
        already_complete: false,
    })
}

async fn prepare_stage_entries(stage_root: &Path, entries: &[ManifestEntry]) -> Result<()> {
    // One `create_dir_all` per DISTINCT parent, not one per entry. A flat tree of N files
    // made N-1 redundant calls that all returned EEXIST — MEASURED at 5 000 files: 5 001 of
    // 5 003 `mkdir` syscalls on the receiver.
    let mut ensured: std::collections::HashSet<PathBuf> = std::collections::HashSet::new();
    let mut regular: Vec<(PathBuf, u64)> = Vec::new();
    // Links and devices come last: once every directory and file exists, none of them
    // can be reached through a link, even where names ignore case (`l` and `L/file`).
    let mut special: Vec<(PathBuf, &ManifestEntry)> = Vec::new();
    for entry in entries {
        let path = stage_path(stage_root, &entry.rel_path)?;
        match entry.kind {
            EntryKind::Directory => {
                if ensured.insert(path.clone()) {
                    fs::create_dir_all(&path).await?;
                }
            }
            EntryKind::RegularFile => {
                ensure_stage_parent(&path, &mut ensured).await?;
                // Deferred so the whole set can be created concurrently; the parent has
                // already been ensured above, so this does not depend on manifest order.
                regular.push((path, entry.size.unwrap_or(0)));
            }
            EntryKind::Symlink | EntryKind::CharDevice | EntryKind::BlockDevice => {
                ensure_stage_parent(&path, &mut ensured).await?;
                special.push((path, entry));
            }
        }
    }
    prepare_regular_files(regular).await?;
    for (path, entry) in special {
        if path_exists(&path).await? {
            continue;
        }
        if entry.kind == EntryKind::Symlink {
            let target = decode_native_path(
                entry
                    .symlink_target
                    .as_deref()
                    .context("symlink entry is missing its target")?,
            );
            create_symlink(&target, &path).await?;
        } else {
            create_device(entry, &path).await?;
        }
    }
    Ok(())
}

async fn ensure_stage_parent(
    path: &Path,
    ensured: &mut std::collections::HashSet<PathBuf>,
) -> Result<()> {
    let Some(parent) = path.parent() else {
        return Ok(());
    };
    if ensured.contains(parent) {
        return Ok(());
    }
    fs::create_dir_all(parent).await?;
    ensured.insert(parent.to_path_buf());
    Ok(())
}

/// Creates and sizes every staged regular file, `STAGE_FANOUT` batches at a time.
///
/// This is the receiver's whole cost before the first byte can land, and it used to be one
/// `spawn_blocking` round trip per file, strictly serial.
async fn prepare_regular_files(files: Vec<(PathBuf, u64)>) -> Result<()> {
    if files.is_empty() {
        return Ok(());
    }
    let batches = STAGE_FANOUT.min(files.len());
    let per_batch = files.len().div_ceil(batches);
    let mut joins = Vec::with_capacity(batches);
    for batch in files.chunks(per_batch) {
        let batch = batch.to_vec();
        joins.push(spawn_blocking(move || {
            for (path, size) in batch {
                prepare_regular_file_blocking(&path, size)?;
            }
            Ok::<(), anyhow::Error>(())
        }));
    }
    for join in joins {
        join.await
            .context("regular file preparation task failed")??;
    }
    Ok(())
}

fn prepare_regular_file_blocking(path: &Path, size: u64) -> Result<()> {
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)
        .with_context(|| format!("failed to open staged file {}", path.display()))?;
    file.set_len(size)
        .with_context(|| format!("failed to resize staged file {}", path.display()))?;
    Ok(())
}

fn validate_manifest(begin: &BeginFrame, entries: &[ManifestEntry]) -> Result<()> {
    if entries.is_empty() {
        bail!("manifest is empty");
    }
    let root = entries.first().context("manifest is empty")?;
    if !root.rel_path.is_empty() {
        bail!("manifest root entry must use an empty relative path");
    }
    // Its children are what the commit moves into the destination: through a link,
    // they would be files of the receiver.
    if begin.multi_source && !root.kind.is_directory() {
        bail!("the root of a multi-source transfer must be a directory");
    }
    let mut seen_ids = BTreeMap::new();
    let mut seen_paths = BTreeMap::<PathBuf, EntryKind>::new();
    for entry in entries {
        if seen_ids.insert(entry.id, ()).is_some() {
            bail!("duplicate manifest entry id {}", entry.id);
        }
        let path = decode_relative_path(&entry.rel_path)?;
        validate_relative_path(&path)?;
        if seen_paths.insert(path.clone(), entry.kind).is_some() {
            bail!(
                "duplicate manifest entry {}",
                display_rel_path(&entry.rel_path)
            );
        }
        let mut parent = path.parent();
        while let Some(ancestor) = parent {
            if let Some(kind) = seen_paths.get(ancestor) {
                if !kind.is_directory() {
                    bail!(
                        "manifest entry {} would descend through a non-directory ancestor",
                        display_rel_path(&entry.rel_path)
                    );
                }
            }
            parent = ancestor.parent();
        }
        if entry.kind.is_regular_file() {
            match begin.root_source {
                RootSourceKind::Filesystem => {
                    if entry.size.is_none() || entry.full_hash.is_none() {
                        bail!(
                            "regular file {} is missing size or hash metadata",
                            display_rel_path(&entry.rel_path)
                        );
                    }
                    if entry.chunk_count != chunk_count_for(entry.size.unwrap()) {
                        bail!(
                            "regular file {} has an invalid chunk count",
                            display_rel_path(&entry.rel_path)
                        );
                    }
                }
                RootSourceKind::Stdin => {
                    if !entry.rel_path.is_empty() || entry.size.is_some() {
                        bail!("stdin transfers must have a single root file with unknown size");
                    }
                }
            }
        }
    }
    Ok(())
}

fn manifest_hash(
    root_name: &str,
    root_source: RootSourceKind,
    entries: &[ManifestEntry],
) -> Result<String> {
    let payload = serde_json::to_vec(&(root_name, root_source, entries))?;
    Ok(blake3::hash(&payload).to_hex().to_string())
}

/// Builds a resume plan that marks every chunk of every regular file as complete.
/// Used for content-based idempotent re-completion (the destination already matches).
fn all_chunks_complete_plan(entries: &[ManifestEntry]) -> Vec<ResumeFilePlan> {
    entries
        .iter()
        .filter(|e| e.kind.is_regular_file())
        .map(|e| ResumeFilePlan {
            entry_id: e.id,
            completed_chunks: (0..e.chunk_count).collect(),
        })
        .collect()
}

fn build_resume_plan(
    entries: &[ManifestEntry],
    state: &ResumeState,
) -> Result<(u64, Vec<ResumeFilePlan>)> {
    let by_id: BTreeMap<u32, &ManifestEntry> =
        entries.iter().map(|entry| (entry.id, entry)).collect();
    let mut resumed_bytes = 0u64;
    let mut plans = Vec::new();
    for file in &state.files {
        let entry = by_id
            .get(&file.entry_id)
            .with_context(|| format!("resume state references unknown entry {}", file.entry_id))?;
        if file.completed.len() != entry.chunk_count as usize {
            bail!(
                "resume state chunk layout does not match entry {}",
                file.entry_id
            );
        }
        let mut completed_chunks = Vec::new();
        for (index, done) in file.completed.iter().copied().enumerate() {
            if done {
                completed_chunks.push(index as u32);
                resumed_bytes += chunk_len(entry.size.unwrap_or(0), index as u32);
            }
        }
        plans.push(ResumeFilePlan {
            entry_id: file.entry_id,
            completed_chunks,
        });
    }
    Ok((resumed_bytes, plans))
}

async fn verify_summary(plan: &ReceiverPlan) -> Result<TransferSummary> {
    if plan.begin.root_source == RootSourceKind::Stdin {
        let entry = plan
            .entries
            .first()
            .context("stdin receiver plan is missing its manifest entry")?
            .clone();
        let path = stage_path(&plan.stage_root, &entry.rel_path)?;
        let metadata = fs::metadata(&path)
            .await
            .with_context(|| format!("failed to stat staged stdin file {}", path.display()))?;
        let materialized = ManifestEntry {
            size: Some(metadata.len()),
            full_hash: Some(hash_file_async(&path).await?),
            ..entry
        };
        return summary_from_materialized_entries(&[materialized]);
    }
    if let Some(resume) = &plan.resume {
        for entry in &plan.entries {
            if !entry.kind.is_regular_file() {
                continue;
            }
            if !resume.all_chunks_complete(entry.id).await? {
                bail!(
                    "receiver is still missing chunks for {}",
                    display_rel_path(&entry.rel_path)
                );
            }
            let expected = entry
                .full_hash
                .as_deref()
                .context("regular file manifest is missing its hash")?;
            // Skip full re-hash when all chunks were hash-verified during this run.
            // Per-chunk blake3 verification already proves file content; re-reading
            // the staged file would just double the I/O cost with no integrity gain.
            if resume.all_chunks_fresh(entry.id, entry.chunk_count).await {
                continue;
            }
            // Some chunks came from resume state (not verified this run) — re-hash.
            let actual = hash_file_async(&stage_path(&plan.stage_root, &entry.rel_path)?).await?;
            if expected != actual {
                resume.reset_file(entry.id).await?;
                bail!(
                    "final file hash mismatch for {}",
                    display_rel_path(&entry.rel_path)
                );
            }
        }
    }
    summary_from_materialized_entries(&plan.entries)
}

/// True when `root` already holds content equivalent to `entries` — the basis for
/// content-based idempotent re-completion (see `receive_transfer`). Conservative: a missing
/// or mismatched entry, or any kind that cannot be cheaply/safely verified (symlink/device),
/// yields `false`, so the normal transfer/collision path runs instead. Never reports a match
/// it cannot prove by content, so it can't mask a genuine collision.
async fn destination_satisfies_manifest(
    root: &Path,
    entries: &[ManifestEntry],
    multi_source: bool,
) -> Result<bool> {
    // Single-root transfers (file or dir): the root must exist. Multi-source targets
    // dest_root (always present), so each entry is checked individually.
    if !multi_source && !fs::try_exists(root).await? {
        return Ok(false);
    }
    for entry in entries {
        let path = stage_path(root, &entry.rel_path)?;
        match entry.kind {
            EntryKind::RegularFile => {
                let Some(expected) = entry.full_hash.as_deref() else {
                    return Ok(false);
                };
                let meta = match fs::symlink_metadata(&path).await {
                    Ok(meta) => meta,
                    Err(_) => return Ok(false),
                };
                if !meta.is_file() || Some(meta.len()) != entry.size {
                    return Ok(false);
                }
                if hash_file_async(&path).await? != expected {
                    return Ok(false);
                }
            }
            EntryKind::Directory => match fs::symlink_metadata(&path).await {
                Ok(meta) if meta.is_dir() => {}
                _ => return Ok(false),
            },
            // Not verified here; transfers containing these take the normal path.
            EntryKind::Symlink | EntryKind::CharDevice | EntryKind::BlockDevice => {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

/// Rebase the manifest entries rooted at top-level child `name` so their `rel_path`
/// is relative to the child itself (the child entry becomes the "" root). Used by the
/// multi-source commit to content-check an already-committed child. Encoding is
/// roundtrip-stable (`encode(decode(x)) == x`) for the sender-produced forms; a child
/// whose name only exists via a decode fallback yields no matches (conservative).
fn entries_under_child(entries: &[ManifestEntry], name: &OsStr) -> Vec<ManifestEntry> {
    let encoded = encode_component_os(name);
    let prefix = format!("{encoded}/");
    entries
        .iter()
        .filter_map(|entry| {
            if entry.rel_path == encoded {
                let mut rebased = entry.clone();
                rebased.rel_path = String::new();
                Some(rebased)
            } else if let Some(rest) = entry.rel_path.strip_prefix(&prefix) {
                let mut rebased = entry.clone();
                rebased.rel_path = rest.to_string();
                Some(rebased)
            } else {
                None
            }
        })
        .collect()
}

async fn commit_stage(plan: &ReceiverPlan, collision: CollisionPolicy) -> Result<()> {
    if plan.multi_source {
        // Flat multi-source: move each top-level child of stage_root into dest_root.
        let dest_root = &plan.final_path; // set to dest_root in receive_manifest
        let mut read_dir = fs::read_dir(&plan.stage_root).await.with_context(|| {
            format!(
                "failed to list multi-source stage {}",
                plan.stage_root.display()
            )
        })?;
        while let Some(entry) = read_dir.next_entry().await? {
            let name = entry.file_name();
            let src = plan.stage_root.join(&name);
            let dst = dest_root.join(&name);
            if fs::try_exists(&dst).await? {
                // A previous run of this same transfer may have committed this child
                // before failing on a later one; without this check a retry would hit
                // "destination already exists" forever under Fail/Rename (the resume
                // state keeps the transfer alive but the committed child blocks it).
                let rebased = entries_under_child(&plan.entries, &name);
                if !rebased.is_empty()
                    && destination_satisfies_manifest(&dst, &rebased, false).await?
                {
                    debug!(
                        child = %name.to_string_lossy(),
                        "destination child already matches the manifest; skipping commit"
                    );
                    continue;
                }
                match collision {
                    CollisionPolicy::Fail | CollisionPolicy::Rename => {
                        bail!("destination already exists: {}", dst.display());
                    }
                    CollisionPolicy::Overwrite => {
                        let backup = plan
                            .stage_dir
                            .join(format!("{OVERWRITE_BACKUP}-{}", name.to_string_lossy()));
                        fs::rename(&dst, &backup).await.with_context(|| {
                            format!("failed to stage existing destination {}", dst.display())
                        })?;
                        if let Err(err) = fs::rename(&src, &dst).await {
                            let _ = fs::rename(&backup, &dst).await;
                            return Err(err).with_context(|| {
                                format!("failed to commit staged item to {}", dst.display())
                            });
                        }
                        remove_any(&backup).await?;
                    }
                }
            } else {
                fs::rename(&src, &dst).await.with_context(|| {
                    format!("failed to commit staged item to {}", dst.display())
                })?;
            }
        }
        // The data is committed into dest_root; remove the whole working state directory
        // (staging subdir + resume state). Idempotent re-runs are detected by comparing the
        // destination's content to the manifest, so no on-disk marker is kept.
        let _ = fs::remove_dir_all(&plan.stage_dir).await;
        return Ok(());
    }

    if fs::try_exists(&plan.final_path).await? {
        match collision {
            CollisionPolicy::Fail | CollisionPolicy::Rename => {
                bail!("destination already exists: {}", plan.final_path.display());
            }
            CollisionPolicy::Overwrite => {
                let backup = plan.stage_dir.join(OVERWRITE_BACKUP);
                fs::rename(&plan.final_path, &backup)
                    .await
                    .with_context(|| {
                        format!(
                            "failed to stage existing destination {}",
                            plan.final_path.display()
                        )
                    })?;
                if let Err(err) = fs::rename(&plan.stage_root, &plan.final_path).await {
                    let _ = fs::rename(&backup, &plan.final_path).await;
                    return Err(err).with_context(|| {
                        format!(
                            "failed to commit staged transfer to {}",
                            plan.final_path.display()
                        )
                    });
                }
                remove_any(&backup).await?;
            }
        }
    } else {
        fs::rename(&plan.stage_root, &plan.final_path)
            .await
            .with_context(|| {
                format!(
                    "failed to commit staged transfer to {}",
                    plan.final_path.display()
                )
            })?;
    }

    if plan.begin.root_source == RootSourceKind::Stdin {
        // Stdin uses a temp stage dir; no persistent marker needed — remove entirely.
        if fs::try_exists(&plan.stage_dir).await? {
            let _ = fs::remove_dir_all(&plan.stage_dir).await;
        }
    } else {
        // Filesystem: the data is committed; remove the whole working state directory
        // (staged content + resume state). Idempotent re-runs are detected by comparing the
        // destination's content to the manifest — no on-disk marker is kept.
        let _ = fs::remove_dir_all(&plan.stage_dir).await;
    }
    Ok(())
}

fn read_source_files(files: &[PathBuf]) -> Result<Vec<PathBuf>> {
    let mut paths = Vec::new();
    for file in files {
        let content = std::fs::read_to_string(file)
            .with_context(|| format!("failed to read source list file {}", file.display()))?;
        for line in content.lines() {
            let trimmed = line.trim();
            // Only a line *starting* with '#' is a comment; a '#' inside a path is
            // legal filename material and must not silently drop the entry.
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            paths.push(PathBuf::from(trimmed));
        }
    }
    Ok(paths)
}

fn compute_dir_size_sync(path: &Path) -> u64 {
    let mut total = 0u64;
    let mut queue = vec![path.to_path_buf()];
    while let Some(dir) = queue.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let p = entry.path();
            if let Ok(m) = std::fs::symlink_metadata(&p) {
                if m.is_dir() {
                    queue.push(p);
                } else if m.is_file() {
                    total += m.len();
                }
            }
        }
    }
    total
}

fn format_bytes(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else if bytes < 1024 * 1024 * 1024 {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    } else {
        format!("{:.2} GB", bytes as f64 / (1024.0 * 1024.0 * 1024.0))
    }
}

fn read_confirmation_line() -> Result<String> {
    if let Some(val) = test_seam::confirm_response() {
        // Blocking on purpose: this whole function runs inside `spawn_blocking`,
        // and the point of the delay is to make the CALLER's `timeout` the
        // thing under test.
        if let Some(delay) = test_seam::confirm_delay() {
            std::thread::sleep(delay);
        }
        return Ok(val);
    }

    let mut input = String::new();
    // Try /dev/tty first so that confirmation works even when bore is invoked
    // via `curl | bash` (where stdin is the pipe, not the terminal).
    #[cfg(unix)]
    {
        if let Ok(tty) = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/tty")
        {
            std::io::BufReader::new(tty)
                .read_line(&mut input)
                .context("failed to read confirmation from /dev/tty")?;
            return Ok(input);
        }
    }
    if !std::io::stdin().is_terminal() {
        bail!(
            "--ask-confirm requires an interactive terminal; \
             stdin is not a tty and /dev/tty is unavailable"
        );
    }
    std::io::stdin()
        .lock()
        .read_line(&mut input)
        .context("failed to read confirmation")?;
    Ok(input)
}

/// Display the source list and, when `ask_confirm` is true, prompt for y/N.
/// Called via `spawn_blocking` so blocking I/O is safe here.
fn confirm_sources_sync(sources: &[PathBuf], ask_confirm: bool) -> Result<bool> {
    use std::io::Write as _;
    println!("Sources to be transferred:");
    for source in sources {
        // The literal "stdin" is a stream sentinel, not a filesystem path: never stat it.
        if matches!(parse_sender_source(source), SenderSource::Stdin) {
            println!("  STDIN (stream)");
            continue;
        }
        let meta = std::fs::symlink_metadata(source)
            .with_context(|| format!("failed to stat {}", source.display()))?;
        if meta.is_dir() {
            let size = compute_dir_size_sync(source);
            println!("  DIR  {} ({})", source.display(), format_bytes(size));
        } else if meta.is_file() {
            println!("  FILE {} ({})", source.display(), format_bytes(meta.len()));
        } else {
            println!("  OTHER {}", source.display());
        }
    }
    if !ask_confirm {
        return Ok(true);
    }
    print!("Proceed? [y/N] ");
    std::io::stdout()
        .flush()
        .context("failed to flush stdout")?;
    let input = read_confirmation_line()?;
    Ok(input.trim().eq_ignore_ascii_case("y"))
}

/// Display the incoming manifest on the receiver terminal and, when `ask_confirm`
/// is true, wait for y/N before accepting.
///
/// Called via `spawn_blocking` so blocking I/O is safe here.
///
/// # Stdin transfers
///
/// When `begin.root_source == RootSourceKind::Stdin` this function always returns
/// `Ok(true)` regardless of `ask_confirm`. The sender is already streaming live
/// bytes; there is no safe point to pause and wait for receiver confirmation without
/// a two-round-trip protocol extension (manifest-only phase before data begins).
/// This is a known limitation — future work could add a pre-stream negotiation phase.
fn display_and_confirm_manifest_sync(
    begin: &BeginFrame,
    entries: &[ManifestEntry],
    dest_root: &Path,
    ask_confirm: bool,
) -> Result<bool> {
    use std::io::Write as _;

    println!("Incoming transfer {}:", begin.transfer_id);

    if begin.root_source == RootSourceKind::Stdin {
        let name = display_component(&begin.root_name);
        println!("  STDIN  {name}  (size unknown until transfer completes)");
        if ask_confirm {
            // Documented limitation: --ask-confirm is ignored for stdin transfers.
            println!(
                "[listener] --ask-confirm is ignored for stdin transfers; \
                 proceeding automatically."
            );
        }
        return Ok(true);
    }

    if begin.multi_source {
        // List only the top-level items (entries whose rel_path has no '/' separator).
        for entry in entries {
            if entry.rel_path.is_empty() {
                continue;
            }
            if entry.rel_path.contains('/') {
                continue;
            }
            let name = display_component(&entry.rel_path);
            match entry.kind {
                EntryKind::Directory => {
                    // Sum sizes of all regular files rooted under this directory.
                    let prefix = format!("{}/", entry.rel_path);
                    let size: u64 = entries
                        .iter()
                        .filter(|e| e.kind.is_regular_file() && e.rel_path.starts_with(&prefix))
                        .filter_map(|e| e.size)
                        .sum();
                    println!("  DIR  {name} ({})", format_bytes(size));
                }
                EntryKind::RegularFile => {
                    let size = entry.size.unwrap_or(0);
                    println!("  FILE {name} ({})", format_bytes(size));
                }
                _ => println!("  OTHER {name}"),
            }
        }
    } else {
        // Single source: display the root item.
        let name = display_component(&begin.root_name);
        let total = begin.total_bytes.unwrap_or(0);
        match entries.first().map(|e| e.kind) {
            Some(EntryKind::Directory) => println!("  DIR  {name} ({})", format_bytes(total)),
            Some(EntryKind::RegularFile) => println!("  FILE {name} ({})", format_bytes(total)),
            _ => println!("  {name} ({})", format_bytes(total)),
        }
    }

    let regular_count = entries.iter().filter(|e| e.kind.is_regular_file()).count();
    let total = begin.total_bytes.unwrap_or(0);
    println!(
        "  {} file(s), {}  →  {}",
        regular_count,
        format_bytes(total),
        dest_root.display()
    );

    if !ask_confirm {
        return Ok(true);
    }

    print!("Accept transfer? [y/N] ");
    std::io::stdout()
        .flush()
        .context("failed to flush stdout")?;
    let input = read_confirmation_line()?;
    Ok(input.trim().eq_ignore_ascii_case("y"))
}

fn scan_multi_filesystem_transfer(
    transfer_id: String,
    sources: Vec<PathBuf>,
    output: Option<PathBuf>,
    symlinks: SymlinkMode,
    devices: DeviceMode,
    parallel: u16,
) -> Result<PlannedTransfer> {
    // When --output is provided, wrap everything in a named directory.
    // Without --output, use flat mode: each source lands directly in dest_root.
    let (root_name, multi_source) = if let Some(out) = output {
        (encode_root_name(&out)?, false)
    } else {
        // root_name is used only for display/hash; flat mode ignores it for paths.
        (source_file_name_string(&sources[0])?, true)
    };

    let mut entries = Vec::new();
    let mut total_bytes = 0u64;

    // Virtual root directory (rel_path="")
    entries.push(PlannedEntry {
        manifest: ManifestEntry {
            id: 0,
            rel_path: String::new(),
            kind: EntryKind::Directory,
            size: None,
            full_hash: None,
            chunk_count: 0,
            symlink_target: None,
            device: None,
            mode: None,
        },
        source_path: None,
    });
    let mut next_id = 1u32;

    for source in &sources {
        let name = source
            .file_name()
            .with_context(|| format!("{} has no file name", source.display()))?;
        let rel = PathBuf::from(name);
        scan_entry(
            source,
            &rel,
            symlinks,
            devices,
            &mut entries,
            &mut total_bytes,
            &mut next_id,
        )?;
    }

    if entries.len() <= 1 {
        bail!("nothing to transfer from the specified sources");
    }
    hash_planned_entries(&mut entries)?;

    Ok(PlannedTransfer {
        transfer_id,
        root_name,
        root_source: RootSourceKind::Filesystem,
        entries,
        total_bytes: Some(total_bytes),
        parallel,
        multi_source,
    })
}

async fn plan_transfer(
    transfer_id: String,
    options: &SenderOptions,
    all_sources: &[PathBuf],
) -> Result<PlannedTransfer> {
    let parallel = resolve_parallel(options.parallel);
    let symlinks = options.symlinks;
    let devices = options.devices;

    if all_sources.len() == 1 {
        match parse_sender_source(&all_sources[0]) {
            SenderSource::Stdin => {
                let output = options
                    .output
                    .as_ref()
                    .context("--output is required when --source stdin")?;
                let root_name = encode_root_name(output)?;
                Ok(PlannedTransfer {
                    transfer_id,
                    root_name,
                    root_source: RootSourceKind::Stdin,
                    entries: vec![PlannedEntry {
                        manifest: ManifestEntry {
                            id: 0,
                            rel_path: String::new(),
                            kind: EntryKind::RegularFile,
                            size: None,
                            full_hash: None,
                            chunk_count: 0,
                            symlink_target: None,
                            device: None,
                            mode: None,
                        },
                        source_path: None,
                    }],
                    total_bytes: None,
                    parallel: 1,
                    multi_source: false,
                })
            }
            SenderSource::Filesystem(path) => spawn_blocking(move || {
                scan_filesystem_transfer(transfer_id, path, symlinks, devices, parallel)
            })
            .await
            .context("filesystem scan task failed")?,
        }
    } else {
        let sources = all_sources.to_vec();
        let output = options.output.clone();
        spawn_blocking(move || {
            scan_multi_filesystem_transfer(
                transfer_id,
                sources,
                output,
                symlinks,
                devices,
                parallel,
            )
        })
        .await
        .context("multi-source filesystem scan task failed")?
    }
}

fn scan_filesystem_transfer(
    transfer_id: String,
    source: PathBuf,
    symlinks: SymlinkMode,
    devices: DeviceMode,
    parallel: u16,
) -> Result<PlannedTransfer> {
    let root_name = source_file_name_string(&source)?;
    let mut entries = Vec::new();
    let mut total_bytes = 0u64;
    let mut next_id = 0u32;
    scan_entry(
        &source,
        Path::new(""),
        symlinks,
        devices,
        &mut entries,
        &mut total_bytes,
        &mut next_id,
    )?;
    if entries.is_empty() {
        bail!("nothing to transfer from {}", source.display());
    }
    hash_planned_entries(&mut entries)?;
    Ok(PlannedTransfer {
        transfer_id,
        root_name,
        root_source: RootSourceKind::Filesystem,
        entries,
        total_bytes: Some(total_bytes),
        parallel,
        multi_source: false,
    })
}

// `devices` is read only inside the `#[cfg(unix)]` block below (device files are
// a Unix-only concept); on a Windows build it is genuinely unused except to pass
// through the recursive call, which clippy's `only_used_in_recursion` flags —
// a real lint on Windows, a false positive given the Unix body, not a bug.
#[allow(clippy::only_used_in_recursion)]
fn scan_entry(
    source: &Path,
    rel_path: &Path,
    symlinks: SymlinkMode,
    devices: DeviceMode,
    entries: &mut Vec<PlannedEntry>,
    total_bytes: &mut u64,
    next_id: &mut u32,
) -> Result<()> {
    let is_root = rel_path.as_os_str().is_empty();
    let metadata = std::fs::symlink_metadata(source)
        .with_context(|| format!("failed to stat {}", source.display()))?;
    let file_type = metadata.file_type();
    let rel_path_string = encode_relative_path(rel_path)?;
    let mode = file_mode(&metadata);
    let id = *next_id;
    *next_id = next_id
        .checked_add(1)
        .context("too many manifest entries")?;

    if file_type.is_dir() {
        entries.push(PlannedEntry {
            manifest: ManifestEntry {
                id,
                rel_path: rel_path_string,
                kind: EntryKind::Directory,
                size: None,
                full_hash: None,
                chunk_count: 0,
                symlink_target: None,
                device: None,
                mode,
            },
            source_path: None,
        });
        let mut children = std::fs::read_dir(source)
            .with_context(|| format!("failed to read directory {}", source.display()))?
            .collect::<std::result::Result<Vec<_>, _>>()
            .with_context(|| format!("failed to enumerate directory {}", source.display()))?;
        children.sort_by_key(|entry| entry.file_name());
        for child in children {
            let child_rel = if rel_path.as_os_str().is_empty() {
                PathBuf::from(child.file_name())
            } else {
                rel_path.join(child.file_name())
            };
            scan_entry(
                &child.path(),
                &child_rel,
                symlinks,
                devices,
                entries,
                total_bytes,
                next_id,
            )?;
        }
        return Ok(());
    }

    if file_type.is_file() {
        let size = metadata.len();
        *total_bytes = total_bytes
            .checked_add(size)
            .context("transfer size overflow")?;
        entries.push(PlannedEntry {
            manifest: ManifestEntry {
                id,
                rel_path: rel_path_string,
                kind: EntryKind::RegularFile,
                size: Some(size),
                // Filled by `hash_planned_entries` after the scan: hashing inline here
                // serialized a full read of every file on one thread before the first
                // byte could be sent.
                full_hash: None,
                chunk_count: chunk_count_for(size),
                symlink_target: None,
                device: None,
                mode,
            },
            source_path: Some(source.to_path_buf()),
        });
        return Ok(());
    }

    if file_type.is_symlink() {
        if symlinks == SymlinkMode::Exclude {
            if is_root {
                bail!(
                    "source {} is a symlink but --symlinks=exclude",
                    source.display()
                );
            }
            return Ok(());
        }
        let target = std::fs::read_link(source)
            .with_context(|| format!("failed to read symlink {}", source.display()))?;
        entries.push(PlannedEntry {
            manifest: ManifestEntry {
                id,
                rel_path: rel_path_string,
                kind: EntryKind::Symlink,
                size: None,
                full_hash: None,
                chunk_count: 0,
                symlink_target: Some(encode_native_path(&target)),
                device: None,
                mode,
            },
            source_path: None,
        });
        return Ok(());
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::{FileTypeExt, MetadataExt};
        if file_type.is_char_device() || file_type.is_block_device() {
            if devices == DeviceMode::Exclude {
                if is_root {
                    bail!(
                        "source {} is a device but --devices=exclude",
                        source.display()
                    );
                }
                return Ok(());
            }
            let kind = if file_type.is_char_device() {
                EntryKind::CharDevice
            } else {
                EntryKind::BlockDevice
            };
            let rdev = metadata.rdev();
            entries.push(PlannedEntry {
                manifest: ManifestEntry {
                    id,
                    rel_path: rel_path_string,
                    kind,
                    size: None,
                    full_hash: None,
                    chunk_count: 0,
                    symlink_target: None,
                    device: Some(DeviceDescriptor {
                        major: device_major(rdev),
                        minor: device_minor(rdev),
                    }),
                    mode,
                },
                source_path: None,
            });
            return Ok(());
        }
    }

    bail!("unsupported special file {}", source.display())
}

/// Compute `full_hash` for every regular-file entry produced by the scan, in parallel.
/// The scan itself stays single-threaded (ordering matters for manifest determinism);
/// hashing is the dominant cost on large trees and is order-independent, so it fans
/// out across a small thread pool. Runs inside the caller's `spawn_blocking` context.
fn hash_planned_entries(entries: &mut [PlannedEntry]) -> Result<()> {
    let jobs: Vec<(usize, PathBuf)> = entries
        .iter()
        .enumerate()
        .filter(|(_, entry)| {
            entry.manifest.kind.is_regular_file() && entry.manifest.full_hash.is_none()
        })
        .map(|(index, entry)| {
            let path = entry
                .source_path
                .clone()
                .context("regular file is missing its source path")?;
            Ok((index, path))
        })
        .collect::<Result<_>>()?;
    if jobs.is_empty() {
        return Ok(());
    }
    let workers = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .min(8)
        .min(jobs.len());
    if workers <= 1 {
        for (index, path) in &jobs {
            entries[*index].manifest.full_hash = Some(hash_file_sync(path)?);
        }
        return Ok(());
    }
    let next = AtomicUsize::new(0);
    let hashed: Vec<(usize, Result<String>)> = std::thread::scope(|scope| {
        let mut handles = Vec::with_capacity(workers);
        for _ in 0..workers {
            let next = &next;
            let jobs = &jobs;
            handles.push(scope.spawn(move || {
                let mut done = Vec::new();
                loop {
                    let slot = next.fetch_add(1, Ordering::Relaxed);
                    let Some((index, path)) = jobs.get(slot) else {
                        break;
                    };
                    done.push((*index, hash_file_sync(path)));
                }
                done
            }));
        }
        handles
            .into_iter()
            .flat_map(|handle| handle.join().expect("hash worker panicked"))
            .collect()
    });
    for (index, hash) in hashed {
        entries[index].manifest.full_hash = Some(hash?);
    }
    Ok(())
}

fn build_chunk_tasks(
    plan: &PlannedTransfer,
    resume_plan: &[ResumeFilePlan],
) -> Result<Vec<ChunkTask>> {
    let completed: BTreeMap<u32, Vec<u32>> = resume_plan
        .iter()
        .map(|entry| (entry.entry_id, entry.completed_chunks.clone()))
        .collect();
    let mut tasks = Vec::new();
    for entry in &plan.entries {
        if !entry.manifest.kind.is_regular_file() {
            continue;
        }
        let size = entry.manifest.size.unwrap_or(0);
        let chunk_count = entry.manifest.chunk_count;
        let done = completed
            .get(&entry.manifest.id)
            .cloned()
            .unwrap_or_default();
        let done: BTreeMap<u32, ()> = done.into_iter().map(|index| (index, ())).collect();
        for chunk_index in 0..chunk_count {
            if done.contains_key(&chunk_index) {
                continue;
            }
            tasks.push(ChunkTask {
                entry_id: entry.manifest.id,
                path: entry
                    .source_path
                    .clone()
                    .context("regular file is missing its source path")?,
                rel_path: entry.manifest.rel_path.clone(),
                offset: chunk_index as u64 * CHUNK_SIZE as u64,
                len: chunk_len(size, chunk_index) as u32,
                chunk_index,
            });
        }
    }
    Ok(tasks)
}

fn summary_from_entries(entries: &[PlannedEntry]) -> Result<TransferSummary> {
    summary_from_materialized_entries(
        &entries
            .iter()
            .map(|entry| entry.manifest.clone())
            .collect::<Vec<_>>(),
    )
}

fn summary_from_materialized_entries(entries: &[ManifestEntry]) -> Result<TransferSummary> {
    let mut counts = TransferCounts::default();
    let mut hasher = blake3::Hasher::new();
    for entry in entries {
        match entry.kind {
            EntryKind::RegularFile => {
                counts.regular_files += 1;
                counts.total_bytes += entry.size.unwrap_or(0);
            }
            EntryKind::Directory => counts.directories += 1,
            EntryKind::Symlink => counts.symlinks += 1,
            EntryKind::CharDevice | EntryKind::BlockDevice => counts.devices += 1,
        }
        update_transfer_hash(&mut hasher, entry, entry.full_hash.as_deref())?;
    }
    Ok(TransferSummary {
        regular_files: counts.regular_files,
        directories: counts.directories,
        symlinks: counts.symlinks,
        devices: counts.devices,
        total_bytes: counts.total_bytes,
        transfer_hash: hasher.finalize().to_hex().to_string(),
    })
}

fn update_transfer_hash(
    hasher: &mut blake3::Hasher,
    entry: &ManifestEntry,
    content_hash: Option<&str>,
) -> Result<()> {
    let record = TransferRecord {
        rel_path: entry.rel_path.clone(),
        kind: entry.kind,
        size: entry.size,
        symlink_target: entry.symlink_target.clone(),
        device: entry.device.clone(),
        content_hash: content_hash.map(ToOwned::to_owned),
    };
    let payload = serde_json::to_vec(&record)?;
    hasher.update(&(payload.len() as u32).to_le_bytes());
    hasher.update(&payload);
    Ok(())
}

impl ResumeShared {
    async fn is_chunk_complete(&self, entry_id: u32, chunk_index: u32) -> Result<bool> {
        let runtime = self.runtime.lock().await;
        Ok(runtime
            .file(entry_id)?
            .completed
            .get(chunk_index as usize)
            .copied()
            .unwrap_or(false))
    }

    async fn mark_chunk_complete(
        &self,
        entry_id: u32,
        chunk_index: u32,
        path: &Path,
    ) -> Result<()> {
        let should_flush = {
            let mut runtime = self.runtime.lock().await;
            let newly_complete = {
                let file = runtime.file_mut(entry_id)?;
                let slot = file
                    .completed
                    .get_mut(chunk_index as usize)
                    .with_context(|| {
                        format!(
                            "chunk {} is out of range for entry {}",
                            chunk_index, entry_id
                        )
                    })?;
                let was_complete = *slot;
                *slot = true;
                !was_complete
            };
            if newly_complete {
                runtime.pending_journal.push((entry_id, chunk_index));
            }
            *runtime.fresh_chunks.entry(entry_id).or_default() += 1;
            if self.fsync_staged {
                runtime.dirty_paths.insert(path.to_path_buf());
            }
            runtime.pending_persist += 1;
            runtime.pending_persist >= RESUME_FLUSH_EVERY_CHUNKS
        };
        if should_flush {
            self.flush_pending().await?;
        }
        Ok(())
    }

    async fn flush_pending(&self) -> Result<()> {
        let _persist = self.persist_lock.lock().await;
        let snapshot = {
            let mut runtime = self.runtime.lock().await;
            if runtime.pending_persist == 0
                && runtime.dirty_paths.is_empty()
                && runtime.pending_journal.is_empty()
            {
                None
            } else {
                runtime.pending_persist = 0;
                Some((
                    std::mem::take(&mut runtime.dirty_paths)
                        .into_iter()
                        .collect::<Vec<_>>(),
                    std::mem::take(&mut runtime.pending_journal),
                ))
            }
        };
        if let Some((paths, records)) = snapshot {
            // Data first, record second: a chunk is announced complete only after its bytes
            // are durable. Reversing the two would let a resume skip a chunk it never wrote.
            if self.fsync_staged {
                sync_staged_files(&paths).await?;
            }
            // Same flag, one line apart: the record is exactly as durable as the bytes it
            // describes. See `ResumeJournal::append`.
            journal_append(&self.journal, records, self.fsync_staged).await?;
        }
        Ok(())
    }

    async fn all_chunks_fresh(&self, entry_id: u32, chunk_count: u32) -> bool {
        let runtime = self.runtime.lock().await;
        runtime.fresh_chunks.get(&entry_id).copied().unwrap_or(0) >= chunk_count
    }

    async fn all_chunks_complete(&self, entry_id: u32) -> Result<bool> {
        let runtime = self.runtime.lock().await;
        Ok(runtime.file(entry_id)?.completed.iter().all(|done| *done))
    }

    /// Drops the journal's open file handle. See the call site in `receive_transfer`.
    async fn close_journal(&self) -> Result<()> {
        let journal = Arc::clone(&self.journal);
        spawn_blocking(move || {
            let mut guard = journal
                .lock()
                .map_err(|_| anyhow!("resume journal lock poisoned"))?;
            guard.file = None;
            Ok::<(), anyhow::Error>(())
        })
        .await
        .context("resume journal close task failed")?
    }

    async fn reset_file(&self, entry_id: u32) -> Result<()> {
        let _persist = self.persist_lock.lock().await;
        let state = {
            let mut runtime = self.runtime.lock().await;
            runtime.file_mut(entry_id)?.completed.fill(false);
            runtime.pending_persist = 0;
            runtime.pending_journal.clear();
            runtime.state.clone()
        };
        // Checkpoint first, then drop the journal. The checkpoint already carries every
        // completion the journal held, and a replay is a set union, so a crash in between
        // only re-marks chunks that the commit-time re-hash checks anyway (a resumed chunk
        // is never counted as "fresh", so it is always re-hashed).
        persist_resume_state(&self.state_file, &state).await?;
        journal_truncate(&self.journal).await
    }
}

async fn write_json_atomic<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    let tmp = path.with_extension("tmp");
    let payload = serde_json::to_vec(value)?;
    let path = path.to_path_buf();
    spawn_blocking(move || {
        // The tmp file is fsynced BEFORE the rename: without it, a crash after the
        // rename metadata reaches disk but before the data blocks do leaves an
        // empty/truncated state.json — which used to make every resume attempt fail
        // until the user removed the state dir by hand.
        {
            let mut file = std::fs::File::create(&tmp)
                .with_context(|| format!("failed to create {}", tmp.display()))?;
            file.write_all(&payload)
                .with_context(|| format!("failed to write {}", tmp.display()))?;
            file.sync_all()
                .with_context(|| format!("failed to sync {}", tmp.display()))?;
        }
        // On Unix `fs::rename` atomically replaces an existing target, so a
        // concurrent reader (resume on restart, the kill/resume test poller) never
        // observes a missing file. Windows `rename` fails if the target exists, so
        // there the old file must be removed first — that leaves a brief
        // non-existence window, but Unix is the hot path and stays gap-free.
        #[cfg(windows)]
        if path.exists() {
            let _ = std::fs::remove_file(&path);
        }
        std::fs::rename(&tmp, &path)
            .with_context(|| format!("failed to move {} into place", tmp.display()))?;
        // Best-effort directory fsync so the rename itself survives a crash.
        #[cfg(unix)]
        if let Some(parent) = path.parent() {
            if let Ok(dir) = std::fs::File::open(parent) {
                let _ = dir.sync_all();
            }
        }
        Ok::<(), anyhow::Error>(())
    })
    .await
    .context("state persist task failed")?
}

async fn persist_resume_state(path: &Path, state: &ResumeState) -> Result<()> {
    write_json_atomic(path, state).await
}

/// Removes a journal by path, for the setup paths that run before a `ResumeJournal` exists.
async fn truncate_resume_journal(path: &Path) -> Result<()> {
    let path = path.to_path_buf();
    spawn_blocking(move || remove_if_present(&path))
        .await
        .context("resume journal truncate task failed")?
}

/// Load the resume state, treating a corrupt/unparseable file (crash mid-write on a
/// pre-fsync build, torn disk) as "no resume state" instead of a hard error: the safe
/// recovery is a fresh start (all chunks re-sent and re-verified), not failing every
/// retry until the user manually removes the state directory.
async fn load_resume_state(path: &Path) -> Result<Option<ResumeState>> {
    let bytes = match fs::read(path).await {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err).with_context(|| format!("failed to read {}", path.display())),
    };
    match serde_json::from_slice(&bytes) {
        Ok(state) => Ok(Some(state)),
        Err(err) => {
            warn!(
                path = %path.display(),
                %err,
                "resume state file is corrupt; starting the transfer fresh"
            );
            Ok(None)
        }
    }
}

/// Wraps a future in a stall timeout. If `secs == 0`, the future runs without a timeout.
/// When the timeout fires, the future is dropped (cancellation-safe because we always bail
/// immediately and discard the associated stream).
async fn with_stall<T>(secs: u64, fut: impl std::future::Future<Output = Result<T>>) -> Result<T> {
    if secs == 0 {
        return fut.await;
    }
    match tokio::time::timeout(Duration::from_secs(secs), fut).await {
        Ok(r) => r,
        Err(_) => bail!("transfer stalled: no progress for {secs}s"),
    }
}

/// Write the whole buffer, enforcing `secs` as a true **idle** timeout: the deadline is
/// re-armed on every `write` that makes forward progress, so a slow-but-alive peer keeps
/// the transfer going and only a genuine stall (no bytes accepted for `secs`) aborts.
/// `secs == 0` disables the timeout. Unlike wrapping the whole `write_all` in one timeout,
/// this does not impose a per-chunk deadline (the old bug aborted any link below
/// `chunk_size / secs`, e.g. ~17 KiB/s for a 1 MiB chunk at 60 s).
async fn write_all_idle<S: AsyncWrite + Unpin>(
    stream: &mut S,
    buf: &[u8],
    secs: u64,
) -> Result<()> {
    if secs == 0 {
        stream.write_all(buf).await?;
        return Ok(());
    }
    let dur = Duration::from_secs(secs);
    let mut off = 0;
    while off < buf.len() {
        match tokio::time::timeout(dur, stream.write(&buf[off..])).await {
            Ok(Ok(0)) => bail!("transfer stalled: peer is not accepting data"),
            Ok(Ok(n)) => off += n,
            Ok(Err(err)) => return Err(err).context("failed to write transfer data"),
            Err(_) => bail!("transfer stalled: no progress for {secs}s"),
        }
    }
    Ok(())
}

/// Read exactly `buf.len()` bytes, enforcing `secs` as a true **idle** timeout: the deadline
/// is re-armed on every `read` that delivers bytes. Mirrors [`write_all_idle`].
async fn read_exact_idle<S: AsyncRead + Unpin>(
    stream: &mut S,
    buf: &mut [u8],
    secs: u64,
) -> Result<()> {
    if secs == 0 {
        stream.read_exact(buf).await?;
        return Ok(());
    }
    let dur = Duration::from_secs(secs);
    let total = buf.len();
    let mut off = 0;
    while off < total {
        match tokio::time::timeout(dur, stream.read(&mut buf[off..])).await {
            Ok(Ok(0)) => bail!("unexpected EOF mid-chunk after {off}/{total} bytes"),
            Ok(Ok(n)) => off += n,
            Ok(Err(err)) => return Err(err).context("failed to read transfer data"),
            Err(_) => bail!("transfer stalled: no progress for {secs}s"),
        }
    }
    Ok(())
}

/// cpu-based default for `--parallel 0` / the listener's carrier hint: one worker per core,
/// floored at 4 and capped at [`MAX_PARALLEL`].
fn default_parallel_hint() -> u16 {
    std::thread::available_parallelism()
        .map(|n| n.get() as u16)
        .unwrap_or(4)
        .clamp(4, MAX_PARALLEL)
}

/// Resolve `--parallel`: `0` ⇒ [`default_parallel_hint`], otherwise the request clamped to
/// `[1, MAX_PARALLEL]`.
fn resolve_parallel(requested: u16) -> u16 {
    if requested == 0 {
        default_parallel_hint()
    } else {
        requested.clamp(1, MAX_PARALLEL)
    }
}

/// Resolve `--carriers` for a transfer. `0` ⇒ **auto**: match `parallel_hint` so each relay
/// worker substream rides its own TCP carrier (independent congestion window, no cross-stream
/// head-of-line blocking), capped at [`AUTO_CARRIER_CAP`]. An explicit value passes through
/// unchanged — `1` forces the byte-for-byte single-connection path. Carriers only affect the
/// relay path; the direct UDP path uses independent QUIC streams regardless.
fn resolve_carriers(requested: u16, parallel_hint: u16) -> u16 {
    if requested == 0 {
        parallel_hint.clamp(1, AUTO_CARRIER_CAP)
    } else {
        requested
    }
}

async fn connect_local(addr: std::net::SocketAddr) -> Result<TcpStream> {
    let mut last_err = None;
    for _ in 0..LOCAL_CONNECT_RETRIES {
        match TcpStream::connect(addr).await {
            Ok(stream) => {
                tune_tcp(&stream);
                return Ok(stream);
            }
            Err(err) => {
                last_err = Some(err);
                tokio::time::sleep(LOCAL_CONNECT_DELAY).await;
            }
        }
    }
    Err(last_err
        .map(anyhow::Error::from)
        .unwrap_or_else(|| anyhow!("failed to connect local transfer socket")))
}

async fn send_frame<S: AsyncWrite + Unpin>(stream: &mut S, frame: &Frame) -> Result<()> {
    let payload = serde_json::to_vec(frame).context("failed to encode transfer frame")?;
    if payload.len() > FRAME_LIMIT {
        bail!("transfer frame exceeds configured limit");
    }
    // Header and body go out as ONE write. Two writes on a TCP_NODELAY socket put the
    // 4-byte length prefix on the wire as its own segment, so every frame cost an extra
    // syscall and an extra packet — MEASURED at 20 000 files: 137 476 `sendto` calls for
    // 20 000 chunks, 6.9 per chunk.
    let mut framed = Vec::with_capacity(4 + payload.len());
    framed.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    framed.extend_from_slice(&payload);
    stream.write_all(&framed).await?;
    Ok(())
}

async fn recv_frame<S: AsyncRead + Unpin>(stream: &mut S) -> Result<Option<Frame>> {
    let len = match stream.read_u32_le().await {
        Ok(len) => len as usize,
        Err(err) if err.kind() == ErrorKind::UnexpectedEof => return Ok(None),
        Err(err) => return Err(err).context("failed to read transfer frame header"),
    };
    if len > FRAME_LIMIT {
        bail!("peer sent an oversized transfer frame ({len} bytes)");
    }
    let mut buf = vec![0u8; len];
    stream.read_exact(&mut buf).await?;
    Ok(Some(serde_json::from_slice(&buf)?))
}

async fn expect_frame<S: AsyncRead + Unpin>(stream: &mut S) -> Result<Frame> {
    match recv_frame(stream).await? {
        Some(Frame::Error { message }) => bail!("peer reported an error: {message}"),
        Some(frame) => Ok(frame),
        None => bail!("unexpected EOF on transfer stream"),
    }
}

/// Like `expect_frame` but replaces the generic EOF error with a targeted message
/// that tells the user the listener is not running — without swallowing peer-sent
/// error frames, which still propagate as "peer reported an error: …".
async fn recv_manifest_accepted(stream: &mut TcpStream, transfer_id: &str) -> Result<Frame> {
    match recv_frame(stream).await? {
        Some(Frame::Error { message }) => bail!("peer reported an error: {message}"),
        Some(frame) => Ok(frame),
        None => bail!(
            "listener did not respond to transfer manifest — \
             is 'bore transfer listener' running with --transfer-id {transfer_id}?"
        ),
    }
}

fn generate_transfer_id() -> String {
    Uuid::new_v4().to_string()
}

fn parse_sender_source(source: &Path) -> SenderSource {
    if source.as_os_str() == OsStr::new("stdin") && source.components().count() == 1 {
        SenderSource::Stdin
    } else {
        SenderSource::Filesystem(source.to_path_buf())
    }
}

fn encode_root_name(path: &Path) -> Result<String> {
    let mut components = path.components();
    let first = components.next().context("output path is empty")?;
    if components.next().is_some() {
        bail!("transfer root name must be a single path component");
    }
    match first {
        Component::Normal(name) => Ok(encode_component_os(name)),
        _ => bail!("transfer root name must be a single path component"),
    }
}

/// The name a transfer takes in the destination, as the peer (or a resume state)
/// spells it: one path component, or the peer would choose the directory too.
fn decode_root_name(encoded: &str) -> Result<OsString> {
    let name = decode_component(encoded);
    let mut components = Path::new(&name).components();
    match (components.next(), components.next()) {
        // The comparison refuses what `components` tidies up (`name/`, `name/.`).
        (Some(Component::Normal(only)), None) if only == name => Ok(name),
        _ => bail!("the transfer has an invalid name: {name:?}"),
    }
}

/// What `final_name` is staged as: itself, unless the staging directory uses that
/// name for its own files.
fn stage_name(final_name: &OsStr) -> OsString {
    let reserved = [
        RESUME_STATE_FILE,
        RESUME_STATE_TMP_FILE,
        RESUME_JOURNAL_FILE,
        OVERWRITE_BACKUP,
    ];
    let mut staged = final_name.to_os_string();
    if reserved
        .iter()
        .any(|name| final_name.eq_ignore_ascii_case(name))
    {
        staged.push(".payload");
    }
    staged
}

fn source_file_name_string(path: &Path) -> Result<String> {
    let file_name = path
        .file_name()
        .with_context(|| format!("{} does not end with a file name", path.display()))?;
    Ok(encode_component_os(file_name))
}

fn encode_relative_path(path: &Path) -> Result<String> {
    if path.as_os_str().is_empty() {
        return Ok(String::new());
    }
    let mut parts = Vec::new();
    for component in path.components() {
        match component {
            Component::Normal(name) => parts.push(encode_component_os(name)),
            _ => bail!("invalid relative path {}", path.display()),
        }
    }
    Ok(parts.join("/"))
}

fn decode_relative_path(encoded: &str) -> Result<PathBuf> {
    if encoded.is_empty() {
        return Ok(PathBuf::new());
    }
    let mut path = PathBuf::new();
    for part in encoded.split('/') {
        if part.is_empty() {
            bail!("invalid relative path encoding {encoded}");
        }
        path.push(decode_component(part));
    }
    Ok(path)
}

fn validate_relative_path(path: &Path) -> Result<()> {
    for component in path.components() {
        match component {
            Component::Normal(_) => {}
            _ => bail!("invalid relative path component in {}", path.display()),
        }
    }
    Ok(())
}

fn encode_component_os(value: &OsStr) -> String {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        match std::str::from_utf8(value.as_bytes()) {
            Ok(text) => format!("u:{}", hex::encode(text.as_bytes())),
            Err(_) => format!("b:{}", hex::encode(value.as_bytes())),
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        let wide: Vec<u16> = value.encode_wide().collect();
        match String::from_utf16(&wide) {
            Ok(text) => format!("u:{}", hex::encode(text.as_bytes())),
            Err(_) => {
                let mut bytes = Vec::with_capacity(wide.len() * 2);
                for unit in wide {
                    bytes.extend_from_slice(&unit.to_le_bytes());
                }
                format!("w:{}", hex::encode(bytes))
            }
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        format!("u:{}", hex::encode(value.to_string_lossy().as_bytes()))
    }
}

fn decode_component(encoded: &str) -> OsString {
    if let Some(payload) = encoded.strip_prefix("u:") {
        return match hex::decode(payload)
            .ok()
            .and_then(|bytes| String::from_utf8(bytes).ok())
        {
            Some(text) => safe_component(text),
            None => OsString::from(format!("_bore_bad_utf8_{payload}")),
        };
    }
    if let Some(payload) = encoded.strip_prefix("b:") {
        return decode_unix_component(payload);
    }
    if let Some(payload) = encoded.strip_prefix("w:") {
        return decode_windows_component(payload);
    }
    OsString::from(format!("_bore_invalid_{encoded}"))
}

fn encode_native_path(path: &Path) -> String {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        match std::str::from_utf8(path.as_os_str().as_bytes()) {
            Ok(text) => format!("u:{}", hex::encode(text.as_bytes())),
            Err(_) => format!("b:{}", hex::encode(path.as_os_str().as_bytes())),
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        let wide: Vec<u16> = path.as_os_str().encode_wide().collect();
        match String::from_utf16(&wide) {
            Ok(text) => format!("u:{}", hex::encode(text.as_bytes())),
            Err(_) => {
                let mut bytes = Vec::with_capacity(wide.len() * 2);
                for unit in wide {
                    bytes.extend_from_slice(&unit.to_le_bytes());
                }
                format!("w:{}", hex::encode(bytes))
            }
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        format!("u:{}", hex::encode(path.to_string_lossy().as_bytes()))
    }
}

fn decode_native_path(encoded: &str) -> PathBuf {
    PathBuf::from(decode_component(encoded))
}

fn decode_unix_component(payload: &str) -> OsString {
    let bytes = hex::decode(payload).unwrap_or_default();
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        OsString::from_vec(bytes)
    }
    #[cfg(not(unix))]
    {
        match String::from_utf8(bytes) {
            Ok(text) => safe_component(text),
            Err(_) => OsString::from(format!("_bore_bytes_{payload}")),
        }
    }
}

fn decode_windows_component(payload: &str) -> OsString {
    let bytes = hex::decode(payload).unwrap_or_default();
    let mut wide = Vec::new();
    for &chunk in bytes.as_chunks::<2>().0 {
        wide.push(u16::from_le_bytes(chunk));
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStringExt;
        // A sender uses this form only for names that are not valid UTF-16; any
        // other one gets the checks it would get as `u:`.
        match String::from_utf16(&wide) {
            Ok(text) => safe_component(text),
            Err(_) => OsString::from_wide(&wide),
        }
    }
    #[cfg(not(windows))]
    {
        match String::from_utf16(&wide) {
            Ok(text) => safe_component(text),
            Err(_) => OsString::from(format!("_bore_wide_{payload}")),
        }
    }
}

fn safe_component(text: String) -> OsString {
    #[cfg(windows)]
    {
        if is_safe_windows_component(&text) {
            return OsString::from(text);
        }
        OsString::from(format!("_bore_utf8_{}", hex::encode(text.as_bytes())))
    }
    #[cfg(not(windows))]
    {
        OsString::from(text)
    }
}

#[cfg(windows)]
fn is_safe_windows_component(text: &str) -> bool {
    !text.is_empty()
        && text != "."
        && text != ".."
        && !text.ends_with(' ')
        && !text.ends_with('.')
        && !text.chars().any(|ch| {
            matches!(ch, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') || ch <= '\u{1F}'
        })
        && !is_reserved_windows_component(text)
}

#[cfg(windows)]
fn is_reserved_windows_component(text: &str) -> bool {
    let stem = text.split('.').next().unwrap_or(text);
    matches!(
        stem.to_ascii_uppercase().as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

fn display_component(encoded: &str) -> String {
    decode_component(encoded).to_string_lossy().to_string()
}

fn display_rel_path(encoded: &str) -> String {
    if encoded.is_empty() {
        ".".to_string()
    } else {
        decode_relative_path(encoded)
            .map(|path| path.to_string_lossy().to_string())
            .unwrap_or_else(|_| encoded.to_string())
    }
}

async fn resolve_final_name_local(
    dest_root: &Path,
    requested: &OsStr,
    collision: CollisionPolicy,
) -> Result<OsString> {
    let candidate = dest_root.join(requested);
    if !fs::try_exists(&candidate).await? {
        return Ok(requested.to_os_string());
    }
    match collision {
        CollisionPolicy::Fail => bail!(
            "destination already exists: {} (use --overwrite or --rename)",
            candidate.display()
        ),
        CollisionPolicy::Overwrite => Ok(requested.to_os_string()),
        CollisionPolicy::Rename => {
            for idx in 1..10_000u32 {
                let renamed = rename_component(requested, idx);
                if !fs::try_exists(dest_root.join(&renamed)).await? {
                    return Ok(renamed);
                }
            }
            bail!("unable to find a free renamed destination")
        }
    }
}

fn rename_component(name: &OsStr, idx: u32) -> OsString {
    let suffix = format!(" ({idx})");
    if let Some(text) = name.to_str() {
        let path = Path::new(text);
        if let (Some(stem), Some(ext)) = (
            path.file_stem().and_then(|part| part.to_str()),
            path.extension().and_then(|part| part.to_str()),
        ) {
            return OsString::from(format!("{stem}{suffix}.{ext}"));
        }
        return OsString::from(format!("{text}{suffix}"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::{OsStrExt, OsStringExt};
        let mut bytes = name.as_bytes().to_vec();
        bytes.extend_from_slice(suffix.as_bytes());
        OsString::from_vec(bytes)
    }
    #[cfg(not(unix))]
    {
        let mut value = name.to_os_string();
        value.push(&suffix);
        value
    }
}

fn resume_state_dir(dest_root: &Path, transfer_id: &str) -> PathBuf {
    let digest = blake3::hash(transfer_id.as_bytes()).to_hex().to_string();
    dest_root.join(format!(".bore-transfer-state-{digest}"))
}

fn temp_stage_dir(dest_root: &Path) -> PathBuf {
    dest_root.join(format!(".bore-transfer-{}", Uuid::new_v4()))
}

fn stage_path(stage_root: &Path, rel_path: &str) -> Result<PathBuf> {
    if rel_path.is_empty() {
        Ok(stage_root.to_path_buf())
    } else {
        Ok(stage_root.join(decode_relative_path(rel_path)?))
    }
}

fn chunk_count_for(size: u64) -> u32 {
    if size == 0 {
        0
    } else {
        size.div_ceil(CHUNK_SIZE as u64) as u32
    }
}

fn chunk_len(size: u64, chunk_index: u32) -> u64 {
    let offset = chunk_index as u64 * CHUNK_SIZE as u64;
    size.saturating_sub(offset).min(CHUNK_SIZE as u64)
}

/// Makes the staged bytes durable before the journal records the chunks as complete.
///
/// Fanned out across the blocking pool: this runs while `persist_lock` is held, so a serial
/// chain of fdatasyncs here is time during which EVERY worker that completes a chunk is
/// blocked. MEASURED at 5 000 files, fdatasync was the receiver's largest non-futex syscall
/// cost at 227 us per call.
async fn sync_staged_files(paths: &[PathBuf]) -> Result<()> {
    if paths.is_empty() {
        return Ok(());
    }
    let batches = STAGE_FANOUT.min(paths.len());
    let per_batch = paths.len().div_ceil(batches);
    let mut joins = Vec::with_capacity(batches);
    for batch in paths.chunks(per_batch) {
        let batch = batch.to_vec();
        joins.push(spawn_blocking(move || {
            for path in batch {
                let file = std::fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(&path)
                    .with_context(|| {
                        format!("failed to reopen staged file {} for sync", path.display())
                    })?;
                file.sync_data()
                    .with_context(|| format!("failed to sync staged file {}", path.display()))?;
            }
            Ok::<(), anyhow::Error>(())
        }));
    }
    for join in joins {
        join.await.context("stage file sync task failed")??;
    }
    Ok(())
}

async fn hash_file_async(path: &Path) -> Result<String> {
    let path = path.to_path_buf();
    spawn_blocking(move || hash_file_sync(&path))
        .await
        .context("file hash task failed")?
}

fn hash_file_sync(path: &Path) -> Result<String> {
    let mut file = std::fs::File::open(path)
        .with_context(|| format!("failed to open {} for hashing", path.display()))?;
    let mut hasher = blake3::Hasher::new();
    let mut buf = vec![0u8; COPY_BUFFER];
    loop {
        let read = file
            .read(&mut buf)
            .with_context(|| format!("failed to read {} for hashing", path.display()))?;
        if read == 0 {
            break;
        }
        hasher.update(&buf[..read]);
    }
    Ok(hasher.finalize().to_hex().to_string())
}

async fn path_exists(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path).await {
        Ok(_) => Ok(true),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err).with_context(|| format!("failed to inspect {}", path.display())),
    }
}

async fn remove_any(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path).await {
        Ok(meta) if meta.file_type().is_dir() => fs::remove_dir_all(path)
            .await
            .with_context(|| format!("failed to remove directory {}", path.display()))?,
        Ok(_) => fs::remove_file(path)
            .await
            .with_context(|| format!("failed to remove file {}", path.display()))?,
        Err(err) if err.kind() == ErrorKind::NotFound => {}
        Err(err) => {
            return Err(err).with_context(|| format!("failed to inspect {}", path.display()))
        }
    }
    Ok(())
}

fn file_mode(metadata: &std::fs::Metadata) -> Option<u32> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        Some(metadata.permissions().mode())
    }
    #[cfg(not(unix))]
    {
        let _ = metadata;
        None
    }
}

/// Apply the sender's permissions, never its setuid, setgid or sticky bits.
async fn set_file_mode(path: &Path, mode: Option<u32>) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Some(mode) = mode {
            fs::set_permissions(path, std::fs::Permissions::from_mode(mode & 0o777))
                .await
                .with_context(|| format!("failed to set permissions on {}", path.display()))?;
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (path, mode);
    }
    Ok(())
}

async fn create_symlink(target: &Path, link: &Path) -> Result<()> {
    let target = target.to_path_buf();
    let link = link.to_path_buf();
    spawn_blocking(move || {
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&target, &link).with_context(|| {
                format!(
                    "failed to create symlink {} -> {}",
                    link.display(),
                    target.display()
                )
            })
        }
        #[cfg(windows)]
        {
            std::os::windows::fs::symlink_file(&target, &link)
                .or_else(|_| std::os::windows::fs::symlink_dir(&target, &link))
                .with_context(|| {
                    format!(
                        "failed to create symlink {} -> {}",
                        link.display(),
                        target.display()
                    )
                })
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = (&target, &link);
            bail!("symlink transfer is unsupported on this platform")
        }
    })
    .await
    .context("symlink creation task failed")?
}

async fn create_device(entry: &ManifestEntry, path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        let entry = entry.clone();
        let path = path.to_path_buf();
        spawn_blocking(move || {
            use nix::sys::stat::{mknod, Mode, SFlag};
            let device = entry.device.context("device entry missing metadata")?;
            let flag = match entry.kind {
                EntryKind::CharDevice => SFlag::S_IFCHR,
                EntryKind::BlockDevice => SFlag::S_IFBLK,
                _ => bail!("invalid device entry kind"),
            };
            let mode = Mode::from_bits_truncate(entry.mode.unwrap_or(0o600) as nix::libc::mode_t);
            mknod(
                &path,
                flag,
                mode,
                device_makedev(device.major, device.minor),
            )
            .with_context(|| format!("failed to create device {}", path.display()))?;
            Ok::<(), anyhow::Error>(())
        })
        .await
        .context("device creation task failed")?
    }
    #[cfg(not(unix))]
    {
        let _ = (entry, path);
        bail!("device transfer is unsupported on this platform")
    }
}

/// TEST SEAM: env-var injection points used by integration tests.
/// All names are prefixed with BORE_TEST_ / BORE_TRANSFER_TEST_ so they are
/// never set accidentally in production. In non-test builds a one-time warning
/// is emitted if any seam variable is active at startup.
mod test_seam {
    /// Call once at listener/sender startup to surface accidental seam use in production.
    pub fn warn_if_active() {
        #[cfg(not(test))]
        {
            use std::sync::OnceLock;
            use tracing::warn;
            static WARNED: OnceLock<()> = OnceLock::new();
            let active = [
                "BORE_TRANSFER_TEST_MAX_CHUNKS",
                "BORE_TEST_CONFIRM_RESPONSE",
                "BORE_TEST_CONFIRM_DELAY_MS",
            ]
            .iter()
            .any(|v| std::env::var(v).is_ok());
            if active {
                WARNED.get_or_init(|| {
                    warn!(
                        "BORE_TEST_* env vars are set — test seams are active in a non-test build"
                    );
                });
            }
        }
    }

    /// Returns `Some(n)` when `BORE_TRANSFER_TEST_MAX_CHUNKS=n`, else `None`.
    pub fn fail_after_chunks() -> Option<u64> {
        std::env::var("BORE_TRANSFER_TEST_MAX_CHUNKS")
            .ok()
            .and_then(|v| v.parse().ok())
    }

    /// Returns `Some(line)` when `BORE_TEST_CONFIRM_RESPONSE` is set, else `None`.
    pub fn confirm_response() -> Option<String> {
        std::env::var("BORE_TEST_CONFIRM_RESPONSE")
            .ok()
            .map(|v| format!("{v}\n"))
    }

    /// How long the injected confirmation should take to arrive.
    ///
    /// `--confirm-timeout` exists for the receiver who walked away from the
    /// keyboard, and its whole behaviour lives in a branch that only runs when
    /// the confirmation read takes LONGER than the bound. Without a delay that
    /// branch is unreachable from a test: with no tty the read fails
    /// immediately, and with `BORE_TEST_CONFIRM_RESPONSE` it answers
    /// immediately — so the timeout would never fire and a test asserting it
    /// would be asserting the fast path under a different name.
    pub fn confirm_delay() -> Option<std::time::Duration> {
        std::env::var("BORE_TEST_CONFIRM_DELAY_MS")
            .ok()?
            .parse::<u64>()
            .ok()
            .filter(|ms| *ms > 0)
            .map(std::time::Duration::from_millis)
    }
}

fn injected_fail_after_chunks() -> Option<u64> {
    test_seam::fail_after_chunks()
}

#[cfg(unix)]
fn device_major(device: u64) -> u64 {
    nix::libc::major(device as nix::libc::dev_t) as u64
}

#[cfg(unix)]
fn device_minor(device: u64) -> u64 {
    nix::libc::minor(device as nix::libc::dev_t) as u64
}

#[cfg(unix)]
fn device_makedev(major: u64, minor: u64) -> nix::libc::dev_t {
    nix::libc::makedev(major as _, minor as _)
}

fn render_progress(shared: &ProgressShared, elapsed: Duration, done: bool) {
    if !shared.enabled {
        return;
    }
    let elapsed_secs = elapsed.as_secs_f64().max(0.001);
    let current = shared.current.lock().expect("progress mutex").clone();
    let bytes = shared.bytes_done.load(Ordering::Relaxed);
    let resumed = shared.resumed_bytes.load(Ordering::Relaxed);
    let files = shared.files_done.load(Ordering::Relaxed);
    let workers = shared.workers.load(Ordering::Relaxed);
    let speed = human_bytes((bytes as f64 / elapsed_secs) as u64);
    let ratio = match shared.total_bytes {
        Some(total) if total > 0 => format!(
            " {}/{} {:>5.1}%",
            human_bytes(bytes + resumed),
            human_bytes(total),
            ((bytes + resumed) as f64 / total as f64) * 100.0
        ),
        Some(total) => format!(" {}/{}", human_bytes(bytes + resumed), human_bytes(total)),
        None => format!(" {}", human_bytes(bytes)),
    };
    let files_str = if shared.total_files > 0 {
        format!(" files {files}/{}", shared.total_files)
    } else {
        String::new()
    };
    let resumed_str = if resumed > 0 {
        format!(" resumed {}", human_bytes(resumed))
    } else {
        String::new()
    };
    let workers_str = if workers > 0 {
        format!(" workers {workers}")
    } else {
        String::new()
    };
    // Show current file name only during transfer; skip if root entry (empty rel_path)
    let file_str = if !done && !current.is_empty() {
        format!(" {}", truncate_item(&current))
    } else {
        String::new()
    };
    // \x1b[K clears from cursor to end of line, removing leftover chars from shorter \r overwrites
    let suffix = if done { "\n" } else { "\r" };
    eprint!(
        "[{}]{}{}{}{} {}/s{}\x1b[K{}",
        shared.label, ratio, files_str, resumed_str, workers_str, speed, file_str, suffix,
    );
    let _ = std::io::stderr().flush();
}

fn human_bytes(value: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut unit = 0usize;
    let mut value = value as f64;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{}{}", value as u64, UNITS[unit])
    } else {
        format!("{value:.1}{}", UNITS[unit])
    }
}

fn format_duration(secs: f64) -> String {
    if secs < 60.0 {
        format!("{secs:.1}s")
    } else {
        let m = (secs / 60.0) as u64;
        let s = secs as u64 % 60;
        format!("{m}m{s:02}s")
    }
}

fn print_transfer_done(
    label: &str,
    file_name: &str,
    total_bytes: u64,
    elapsed: Duration,
    dest: Option<&Path>,
) {
    let elapsed_secs = elapsed.as_secs_f64().max(0.001);
    let avg_speed = human_bytes((total_bytes as f64 / elapsed_secs) as u64);
    let dest_str = dest
        .map(|p| format!(" → {}", p.display()))
        .unwrap_or_default();
    eprintln!(
        "[{label}] complete: {file_name} — {} in {} — {avg_speed}/s avg — checksums ok{dest_str}",
        human_bytes(total_bytes),
        format_duration(elapsed_secs),
    );
}

fn truncate_item(value: &str) -> String {
    const LIMIT: usize = 48;
    if value.chars().count() <= LIMIT {
        value.to_string()
    } else {
        let prefix: String = value.chars().take(LIMIT - 3).collect();
        format!("{prefix}...")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Serializes the tests that mutate the process-global
    /// `BORE_TEST_CONFIRM_RESPONSE` env var so they don't race under the parallel
    /// test runner (one test's value/removal must not leak into another).
    static CONFIRM_ENV_GUARD: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn path_codec_round_trips_utf8_component() {
        let original =
            OsString::from("report-za\u{017c}\u{00f3}\u{0142}\u{0107}-\u{4f8b}\u{5b50}.txt");
        let encoded = encode_component_os(original.as_os_str());

        assert_eq!(decode_component(&encoded), original);
    }

    #[cfg(unix)]
    #[test]
    fn path_codec_round_trips_unix_raw_bytes() {
        use std::os::unix::ffi::{OsStrExt, OsStringExt};

        let original =
            OsString::from_vec(vec![b'r', b'a', b'w', b'-', 0xff, b'.', b'b', b'i', b'n']);
        let encoded = encode_component_os(OsStr::from_bytes(original.as_bytes()));

        assert!(encoded.starts_with("b:"));
        assert_eq!(decode_component(&encoded), original);
    }

    #[cfg(windows)]
    #[test]
    fn path_codec_sanitizes_windows_reserved_names() {
        for reserved in ["CON", "con.txt", "PRN", "nul.log", "Com1", "lpt9.txt"] {
            assert!(!is_safe_windows_component(reserved));

            let encoded = format!("u:{}", hex::encode(reserved.as_bytes()));
            let expected =
                OsString::from(format!("_bore_utf8_{}", hex::encode(reserved.as_bytes())));
            assert_eq!(decode_component(&encoded), expected);
        }
    }

    // ── chunk math ────────────────────────────────────────────────────────────

    #[test]
    fn chunk_count_zero_byte_file() {
        assert_eq!(chunk_count_for(0), 0);
    }

    #[test]
    fn chunk_count_exactly_one_chunk() {
        assert_eq!(chunk_count_for(CHUNK_SIZE as u64), 1);
    }

    #[test]
    fn chunk_count_one_byte_over_chunk() {
        assert_eq!(chunk_count_for(CHUNK_SIZE as u64 + 1), 2);
    }

    #[test]
    fn chunk_count_large_file() {
        let size = CHUNK_SIZE as u64 * 5 + 1;
        assert_eq!(chunk_count_for(size), 6);
    }

    #[test]
    fn chunk_len_first_chunk_full_size() {
        let size = CHUNK_SIZE as u64 * 3;
        assert_eq!(chunk_len(size, 0), CHUNK_SIZE as u64);
    }

    #[test]
    fn chunk_len_last_chunk_partial() {
        let partial: u64 = 42;
        let size = CHUNK_SIZE as u64 + partial;
        assert_eq!(chunk_len(size, 1), partial);
    }

    #[test]
    fn chunk_len_zero_byte_file_is_zero() {
        assert_eq!(chunk_len(0, 0), 0);
    }

    // ── manifest validation ───────────────────────────────────────────────────

    fn make_begin(root_source: RootSourceKind) -> BeginFrame {
        BeginFrame {
            protocol_version: PROTOCOL_VERSION,
            transfer_id: "test-id".to_string(),
            root_name: encode_component_os(OsStr::new("root")),
            root_source,
            total_entries: 0,
            total_bytes: None,
            transport: TransportMode {
                direct_udp: false,
                relay_tls: false,
            },
            requested_parallel: 1,
            multi_source: false,
        }
    }

    fn make_file_entry(id: u32, rel_path: &str, size: u64) -> ManifestEntry {
        ManifestEntry {
            id,
            rel_path: rel_path.to_string(),
            kind: EntryKind::RegularFile,
            size: Some(size),
            full_hash: Some("aa".repeat(32)),
            chunk_count: chunk_count_for(size),
            symlink_target: None,
            device: None,
            mode: None,
        }
    }

    fn make_dir_entry(id: u32, rel_path: &str) -> ManifestEntry {
        ManifestEntry {
            id,
            rel_path: rel_path.to_string(),
            kind: EntryKind::Directory,
            size: None,
            full_hash: None,
            chunk_count: 0,
            symlink_target: None,
            device: None,
            mode: None,
        }
    }

    #[test]
    fn validate_manifest_single_file_ok() {
        let begin = make_begin(RootSourceKind::Filesystem);
        let entries = vec![make_file_entry(0, "", 100)];
        assert!(validate_manifest(&begin, &entries).is_ok());
    }

    #[test]
    fn validate_manifest_dir_with_child_ok() {
        let begin = make_begin(RootSourceKind::Filesystem);
        let entries = vec![make_dir_entry(0, ""), make_file_entry(1, "child.txt", 10)];
        assert!(validate_manifest(&begin, &entries).is_ok());
    }

    #[test]
    fn validate_manifest_rejects_empty() {
        let begin = make_begin(RootSourceKind::Filesystem);
        assert!(validate_manifest(&begin, &[]).is_err());
    }

    #[test]
    fn validate_manifest_rejects_non_empty_root_rel_path() {
        let begin = make_begin(RootSourceKind::Filesystem);
        let entries = vec![make_file_entry(0, "bad", 10)];
        assert!(validate_manifest(&begin, &entries).is_err());
    }

    #[test]
    fn validate_manifest_rejects_duplicate_ids() {
        let begin = make_begin(RootSourceKind::Filesystem);
        let entries = vec![
            make_dir_entry(0, ""),
            make_file_entry(0, "child.txt", 10), // same id
        ];
        assert!(validate_manifest(&begin, &entries).is_err());
    }

    #[test]
    fn validate_manifest_rejects_duplicate_paths() {
        let begin = make_begin(RootSourceKind::Filesystem);
        let entries = vec![
            make_dir_entry(0, ""),
            make_file_entry(1, "child.txt", 10),
            make_file_entry(2, "child.txt", 20), // duplicate path
        ];
        assert!(validate_manifest(&begin, &entries).is_err());
    }

    #[test]
    fn validate_manifest_rejects_file_missing_size() {
        let begin = make_begin(RootSourceKind::Filesystem);
        let mut entry = make_file_entry(0, "", 100);
        entry.size = None;
        let entries = vec![entry];
        assert!(validate_manifest(&begin, &entries).is_err());
    }

    #[test]
    fn validate_manifest_rejects_wrong_chunk_count() {
        let begin = make_begin(RootSourceKind::Filesystem);
        let mut entry = make_file_entry(0, "", 100);
        entry.chunk_count = 99; // wrong
        let entries = vec![entry];
        assert!(validate_manifest(&begin, &entries).is_err());
    }

    // ── manifest hash ─────────────────────────────────────────────────────────

    #[test]
    fn manifest_hash_is_deterministic() {
        let entries = vec![make_dir_entry(0, ""), make_file_entry(1, "f.txt", 10)];
        let h1 = manifest_hash("root", RootSourceKind::Filesystem, &entries).unwrap();
        let h2 = manifest_hash("root", RootSourceKind::Filesystem, &entries).unwrap();
        assert_eq!(h1, h2);
    }

    #[test]
    fn manifest_hash_differs_for_different_entries() {
        let a = vec![make_dir_entry(0, ""), make_file_entry(1, "a.txt", 10)];
        let b = vec![make_dir_entry(0, ""), make_file_entry(1, "b.txt", 10)];
        let ha = manifest_hash("root", RootSourceKind::Filesystem, &a).unwrap();
        let hb = manifest_hash("root", RootSourceKind::Filesystem, &b).unwrap();
        assert_ne!(ha, hb);
    }

    // ── summary ───────────────────────────────────────────────────────────────

    #[test]
    fn summary_counts_entries_correctly() {
        let entries = vec![
            make_dir_entry(0, ""),
            make_file_entry(1, "a.txt", 100),
            make_file_entry(2, "b.txt", 200),
        ];
        let summary = summary_from_materialized_entries(&entries).unwrap();
        assert_eq!(summary.regular_files, 2);
        assert_eq!(summary.directories, 1);
        assert_eq!(summary.total_bytes, 300);
    }

    #[test]
    fn summary_is_deterministic() {
        let entries = vec![make_dir_entry(0, ""), make_file_entry(1, "f.txt", 10)];
        let s1 = summary_from_materialized_entries(&entries).unwrap();
        let s2 = summary_from_materialized_entries(&entries).unwrap();
        assert_eq!(s1.transfer_hash, s2.transfer_hash);
    }

    // ── build_chunk_tasks ─────────────────────────────────────────────────────

    #[test]
    fn build_chunk_tasks_generates_tasks_for_regular_files() {
        let src = PathBuf::from("/tmp/dummy");
        let plan = PlannedTransfer {
            transfer_id: "t".to_string(),
            root_name: encode_component_os(OsStr::new("root")),
            root_source: RootSourceKind::Filesystem,
            entries: vec![
                PlannedEntry {
                    manifest: make_dir_entry(0, ""),
                    source_path: None,
                },
                PlannedEntry {
                    manifest: make_file_entry(1, "f.txt", CHUNK_SIZE as u64 + 1),
                    source_path: Some(src.clone()),
                },
            ],
            total_bytes: None,
            parallel: 1,
            multi_source: false,
        };
        let tasks = build_chunk_tasks(&plan, &[]).unwrap();
        assert_eq!(tasks.len(), 2, "two chunks: full + partial");
        assert_eq!(tasks[0].chunk_index, 0);
        assert_eq!(tasks[1].chunk_index, 1);
    }

    #[test]
    fn build_chunk_tasks_skips_resumed_chunks() {
        let src = PathBuf::from("/tmp/dummy");
        let plan = PlannedTransfer {
            transfer_id: "t".to_string(),
            root_name: encode_component_os(OsStr::new("root")),
            root_source: RootSourceKind::Filesystem,
            entries: vec![PlannedEntry {
                manifest: make_file_entry(0, "", CHUNK_SIZE as u64 * 3),
                source_path: Some(src.clone()),
            }],
            total_bytes: None,
            parallel: 1,
            multi_source: false,
        };
        let resume = vec![ResumeFilePlan {
            entry_id: 0,
            completed_chunks: vec![0, 2], // chunks 0 and 2 already done
        }];
        let tasks = build_chunk_tasks(&plan, &resume).unwrap();
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].chunk_index, 1);
    }

    // ── multi_source flag ─────────────────────────────────────────────────────

    #[test]
    fn scan_multi_filesystem_sets_multi_source_without_output() {
        // Create two temp files to scan
        let dir =
            std::env::temp_dir().join(format!("bore-test-scan-multi-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let f1 = dir.join("a.txt");
        let f2 = dir.join("b.txt");
        std::fs::write(&f1, b"aa").unwrap();
        std::fs::write(&f2, b"bb").unwrap();

        let plan = scan_multi_filesystem_transfer(
            "tid".to_string(),
            vec![f1, f2],
            None, // no --output → flat mode
            SymlinkMode::Exclude,
            DeviceMode::Exclude,
            1,
        )
        .unwrap();

        assert!(
            plan.multi_source,
            "multi_source must be true without --output"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn scan_multi_filesystem_clears_multi_source_with_output() {
        let dir =
            std::env::temp_dir().join(format!("bore-test-scan-output-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let f1 = dir.join("a.txt");
        let f2 = dir.join("b.txt");
        std::fs::write(&f1, b"aa").unwrap();
        std::fs::write(&f2, b"bb").unwrap();

        let plan = scan_multi_filesystem_transfer(
            "tid".to_string(),
            vec![f1, f2],
            Some(PathBuf::from("bundle")),
            SymlinkMode::Exclude,
            DeviceMode::Exclude,
            1,
        )
        .unwrap();

        assert!(
            !plan.multi_source,
            "multi_source must be false with --output"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    // ── path helpers ──────────────────────────────────────────────────────────

    #[test]
    fn encode_decode_relative_path_round_trip() {
        let path = Path::new("dir/sub/file.txt");
        let encoded = encode_relative_path(path).unwrap();
        let decoded = decode_relative_path(&encoded).unwrap();
        assert_eq!(decoded, path);
    }

    #[test]
    fn encode_relative_path_empty_is_empty_string() {
        let encoded = encode_relative_path(Path::new("")).unwrap();
        assert!(encoded.is_empty());
    }

    #[test]
    fn human_bytes_formats_correctly() {
        assert_eq!(human_bytes(0), "0B");
        assert_eq!(human_bytes(512), "512B");
        assert_eq!(human_bytes(1024), "1.0KiB");
        assert_eq!(human_bytes(1024 * 1024), "1.0MiB");
    }

    #[test]
    fn format_duration_short() {
        assert_eq!(format_duration(5.5), "5.5s");
    }

    #[test]
    fn format_duration_minutes() {
        assert_eq!(format_duration(90.0), "1m30s");
    }

    // ── receiver confirmation helpers ─────────────────────────────────────────

    fn make_stdin_begin() -> BeginFrame {
        BeginFrame {
            protocol_version: PROTOCOL_VERSION,
            transfer_id: "test-stdin".to_string(),
            root_name: "u:payload.bin".to_string(),
            root_source: RootSourceKind::Stdin,
            total_entries: 1,
            total_bytes: None,
            transport: TransportMode {
                direct_udp: false,
                relay_tls: false,
            },
            requested_parallel: 1,
            multi_source: false,
        }
    }

    fn make_stdin_entry() -> ManifestEntry {
        ManifestEntry {
            id: 0,
            rel_path: String::new(),
            kind: EntryKind::RegularFile,
            size: None,
            full_hash: None,
            chunk_count: 0,
            symlink_target: None,
            device: None,
            mode: None,
        }
    }

    /// display_and_confirm_manifest_sync must return Ok(true) for stdin transfers
    /// even when ask_confirm=true and the canned response is "n".  The stdin
    /// branch exits before calling read_confirmation_line.
    #[test]
    fn receiver_ask_confirm_ignored_for_stdin() {
        let _env = CONFIRM_ENV_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        // Inject "n" — the stdin branch must bypass this entirely.
        std::env::set_var("BORE_TEST_CONFIRM_RESPONSE", "n");
        let result = display_and_confirm_manifest_sync(
            &make_stdin_begin(),
            &[make_stdin_entry()],
            Path::new("/tmp"),
            true, // ask_confirm = true
        );
        std::env::remove_var("BORE_TEST_CONFIRM_RESPONSE");
        assert!(
            result.unwrap(),
            "stdin transfer with ask_confirm=true must auto-accept"
        );
    }

    /// display_and_confirm_manifest_sync with ask_confirm=false always returns true.
    #[test]
    fn receiver_no_ask_confirm_always_accepts() {
        let _env = CONFIRM_ENV_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        // Even with "n" injected, ask_confirm=false bypasses the prompt entirely.
        std::env::set_var("BORE_TEST_CONFIRM_RESPONSE", "n");
        let begin = BeginFrame {
            protocol_version: PROTOCOL_VERSION,
            transfer_id: "test-noask".to_string(),
            root_name: "u:file.txt".to_string(),
            root_source: RootSourceKind::Filesystem,
            total_entries: 1,
            total_bytes: Some(10),
            transport: TransportMode {
                direct_udp: false,
                relay_tls: false,
            },
            requested_parallel: 1,
            multi_source: false,
        };
        let entry = ManifestEntry {
            id: 0,
            rel_path: String::new(),
            kind: EntryKind::RegularFile,
            size: Some(10),
            full_hash: None,
            chunk_count: 1,
            symlink_target: None,
            device: None,
            mode: None,
        };
        let result = display_and_confirm_manifest_sync(&begin, &[entry], Path::new("/tmp"), false);
        std::env::remove_var("BORE_TEST_CONFIRM_RESPONSE");
        assert!(result.unwrap(), "no ask_confirm must always auto-accept");
    }

    /// display_and_confirm_manifest_sync with ask_confirm=true and response "y" accepts.
    #[test]
    fn receiver_ask_confirm_accepts_on_y() {
        let _env = CONFIRM_ENV_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        std::env::set_var("BORE_TEST_CONFIRM_RESPONSE", "y");
        let begin = BeginFrame {
            protocol_version: PROTOCOL_VERSION,
            transfer_id: "test-y".to_string(),
            root_name: "u:file.txt".to_string(),
            root_source: RootSourceKind::Filesystem,
            total_entries: 1,
            total_bytes: Some(5),
            transport: TransportMode {
                direct_udp: false,
                relay_tls: false,
            },
            requested_parallel: 1,
            multi_source: false,
        };
        let entry = ManifestEntry {
            id: 0,
            rel_path: String::new(),
            kind: EntryKind::RegularFile,
            size: Some(5),
            full_hash: None,
            chunk_count: 1,
            symlink_target: None,
            device: None,
            mode: None,
        };
        let result = display_and_confirm_manifest_sync(&begin, &[entry], Path::new("/tmp"), true);
        std::env::remove_var("BORE_TEST_CONFIRM_RESPONSE");
        assert!(result.unwrap(), "response 'y' must accept");
    }

    /// display_and_confirm_manifest_sync with ask_confirm=true and response "n" rejects.
    #[test]
    fn receiver_ask_confirm_rejects_on_n() {
        let _env = CONFIRM_ENV_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        std::env::set_var("BORE_TEST_CONFIRM_RESPONSE", "n");
        let begin = BeginFrame {
            protocol_version: PROTOCOL_VERSION,
            transfer_id: "test-n".to_string(),
            root_name: "u:file.txt".to_string(),
            root_source: RootSourceKind::Filesystem,
            total_entries: 1,
            total_bytes: Some(5),
            transport: TransportMode {
                direct_udp: false,
                relay_tls: false,
            },
            requested_parallel: 1,
            multi_source: false,
        };
        let entry = ManifestEntry {
            id: 0,
            rel_path: String::new(),
            kind: EntryKind::RegularFile,
            size: Some(5),
            full_hash: None,
            chunk_count: 1,
            symlink_target: None,
            device: None,
            mode: None,
        };
        let result = display_and_confirm_manifest_sync(&begin, &[entry], Path::new("/tmp"), true);
        std::env::remove_var("BORE_TEST_CONFIRM_RESPONSE");
        assert!(!result.unwrap(), "response 'n' must reject");
    }

    #[cfg(windows)]
    #[test]
    fn path_codec_round_trips_windows_wide_units() {
        use std::os::windows::ffi::{OsStrExt, OsStringExt};

        let original = OsString::from_wide(&[0x0077, 0xD800, 0x0069, 0x0064, 0x0065]);
        let encoded = encode_component_os(original.as_os_str());
        let decoded = decode_component(&encoded);

        assert!(encoded.starts_with("w:"));
        assert_eq!(
            decoded.encode_wide().collect::<Vec<_>>(),
            original.encode_wide().collect::<Vec<_>>()
        );
    }

    // ── P1.1: tune_tcp applied to transfer sockets ────────────────────────────

    #[tokio::test]
    async fn connect_local_sets_nodelay() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (connected, _) = tokio::join!(connect_local(addr), async {
            listener.accept().await.unwrap()
        });
        let stream = connected.unwrap();
        assert!(
            stream.nodelay().unwrap(),
            "connect_local must set TCP_NODELAY"
        );
    }

    // ── P1.2: chunk geometry validation ──────────────────────────────────────

    fn make_single_chunk_entry(size: u64) -> ManifestEntry {
        ManifestEntry {
            id: 1,
            rel_path: "test.bin".to_string(),
            kind: EntryKind::RegularFile,
            size: Some(size),
            full_hash: None,
            chunk_count: chunk_count_for(size),
            symlink_target: None,
            device: None,
            mode: None,
        }
    }

    #[test]
    fn chunk_geometry_valid_first_chunk_accepted() {
        let size = CHUNK_SIZE as u64 * 2 + 42;
        let entry = make_single_chunk_entry(size);
        assert!(validate_chunk_geometry(&entry, 0, 0, CHUNK_SIZE).is_ok());
    }

    #[test]
    fn chunk_geometry_valid_last_partial_chunk_accepted() {
        let size = CHUNK_SIZE as u64 + 42;
        let entry = make_single_chunk_entry(size);
        assert!(validate_chunk_geometry(&entry, 1, CHUNK_SIZE as u64, 42).is_ok());
    }

    #[test]
    fn chunk_start_index_out_of_range_rejected() {
        let size = CHUNK_SIZE as u64;
        let entry = make_single_chunk_entry(size); // chunk_count == 1
        let err = validate_chunk_geometry(&entry, 1, CHUNK_SIZE as u64, 0).unwrap_err();
        assert!(
            err.to_string().contains("out of range"),
            "error should say out of range: {err}"
        );
    }

    #[test]
    fn chunk_start_oversized_len_rejected() {
        let size = CHUNK_SIZE as u64 * 2;
        let entry = make_single_chunk_entry(size);
        // correct index/offset, but 4× the expected length
        let err = validate_chunk_geometry(&entry, 0, 0, CHUNK_SIZE * 4).unwrap_err();
        assert!(
            err.to_string().contains("geometry mismatch"),
            "error should say geometry mismatch: {err}"
        );
    }

    #[test]
    fn chunk_start_offset_mismatch_rejected() {
        let size = CHUNK_SIZE as u64 * 2;
        let entry = make_single_chunk_entry(size);
        let err = validate_chunk_geometry(&entry, 0, 1, CHUNK_SIZE).unwrap_err();
        assert!(
            err.to_string().contains("geometry mismatch"),
            "error should say geometry mismatch: {err}"
        );
    }

    #[test]
    fn stream_chunk_max_equals_chunk_size() {
        // STREAM_CHUNK_MAX is the allocation bound for stdin StreamChunk payloads.
        // It must equal CHUNK_SIZE so the geometry guard and the stdin guard are consistent.
        assert_eq!(STREAM_CHUNK_MAX, CHUNK_SIZE as usize);
    }

    // --- with_stall unit tests (P3) ---

    #[tokio::test]
    async fn with_stall_fires_after_timeout() {
        let result = with_stall(1u64, async {
            tokio::time::sleep(Duration::from_secs(10)).await;
            Ok::<(), anyhow::Error>(())
        })
        .await;
        assert!(result.is_err(), "with_stall should return Err on timeout");
        assert!(
            result.unwrap_err().to_string().contains("stalled"),
            "error message should contain 'stalled'"
        );
    }

    #[tokio::test]
    async fn with_stall_zero_disables_timeout() {
        // secs=0 means disabled; a quick future should return Ok.
        let result = with_stall(0u64, async { Ok::<u32, anyhow::Error>(42) }).await;
        assert_eq!(result.unwrap(), 42);
    }

    #[tokio::test]
    async fn with_stall_passes_through_ok() {
        let result = with_stall(30u64, async { Ok::<&str, anyhow::Error>("done") }).await;
        assert_eq!(result.unwrap(), "done");
    }

    #[tokio::test]
    async fn with_stall_propagates_inner_error() {
        let result = with_stall(30u64, async {
            anyhow::bail!("inner error");
            #[allow(unreachable_code)]
            Ok::<(), anyhow::Error>(())
        })
        .await;
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("inner error"));
    }

    // ----- Fix A: carrier / parallel resolution -----

    #[test]
    fn resolve_parallel_auto_and_clamp() {
        assert_eq!(resolve_parallel(0), default_parallel_hint());
        assert!((4..=MAX_PARALLEL).contains(&default_parallel_hint()));
        assert_eq!(resolve_parallel(1), 1);
        assert_eq!(resolve_parallel(7), 7);
        assert_eq!(resolve_parallel(1000), MAX_PARALLEL);
    }

    #[test]
    fn resolve_carriers_auto_tracks_parallel_capped() {
        // auto (0): match the parallelism hint, capped at the server's default max.
        assert_eq!(resolve_carriers(0, 8), 8);
        assert_eq!(
            resolve_carriers(0, AUTO_CARRIER_CAP + 100),
            AUTO_CARRIER_CAP
        );
        assert_eq!(resolve_carriers(0, 0), 1); // never below one
    }

    #[test]
    fn resolve_carriers_explicit_passes_through() {
        // Explicit values are untouched here (the server still enforces --max-carriers).
        assert_eq!(resolve_carriers(1, 32), 1); // single-connection path preserved
        assert_eq!(resolve_carriers(4, 32), 4); // even below the hint
        assert_eq!(resolve_carriers(64, 8), 64); // even above the auto cap
    }

    // ----- Fix B: idle (no-progress) stall timeout -----

    #[tokio::test]
    async fn idle_helpers_passthrough_when_disabled() {
        let (mut a, mut b) = tokio::io::duplex(1 << 20);
        write_all_idle(&mut a, &[9u8; 4096], 0).await.unwrap();
        let mut buf = vec![0u8; 4096];
        read_exact_idle(&mut b, &mut buf, 0).await.unwrap();
        assert!(buf.iter().all(|&x| x == 9));
    }

    #[tokio::test]
    async fn read_exact_idle_tolerates_slow_but_alive_writer() {
        // Six 16 KiB slices, 250 ms apart: every gap is below the 1 s timeout but the total
        // (~1.5 s) exceeds it. A whole-operation deadline (the old bug) would abort; a true
        // idle timeout must not.
        let (mut a, mut b) = tokio::io::duplex(1 << 20);
        let writer = tokio::spawn(async move {
            for _ in 0..6 {
                tokio::time::sleep(Duration::from_millis(250)).await;
                a.write_all(&[1u8; 16 * 1024]).await.unwrap();
            }
        });
        let mut buf = vec![0u8; 6 * 16 * 1024];
        read_exact_idle(&mut b, &mut buf, 1).await.unwrap();
        writer.await.unwrap();
        assert!(buf.iter().all(|&x| x == 1));
    }

    #[tokio::test]
    async fn read_exact_idle_aborts_on_true_stall() {
        // 16 KiB arrives, then the writer goes silent (stream stays open → no EOF).
        let (mut a, mut b) = tokio::io::duplex(1 << 20);
        a.write_all(&[7u8; 16 * 1024]).await.unwrap();
        let mut buf = vec![0u8; 32 * 1024];
        let err = read_exact_idle(&mut b, &mut buf, 1).await.unwrap_err();
        assert!(
            err.to_string().contains("no progress"),
            "expected idle-stall error, got: {err}"
        );
        drop(a); // keep the write half alive until after the assertion
    }

    #[tokio::test]
    async fn write_all_idle_aborts_when_peer_never_drains() {
        // 16 KiB pipe, peer never reads: once the buffer fills, writes make no progress.
        let (_peer, mut b) = tokio::io::duplex(16 * 1024);
        let err = write_all_idle(&mut b, &vec![5u8; 256 * 1024], 1)
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("no progress") || err.to_string().contains("not accepting"),
            "expected idle-stall error, got: {err}"
        );
    }

    // ----- Worker-accept liveness: receiver must not hang if the sender vanishes -----

    /// Build a connected TCP pair on loopback; returns (client_side, server_side).
    async fn tcp_pair() -> (TcpStream, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let client = TcpStream::connect(addr).await.unwrap();
        let (server, _) = listener.accept().await.unwrap();
        (client, server)
    }

    #[tokio::test]
    async fn accept_worker_stream_aborts_when_control_closes() {
        // Receiver's control stream; the sender side is dropped to simulate the sender dying
        // after ManifestAccepted but before opening any data stream.
        let (client, mut control) = tcp_pair().await;
        let (_tx, mut rx) = mpsc::unbounded_channel::<TcpStream>();
        drop(client); // sender vanishes
        let res = tokio::time::timeout(
            Duration::from_secs(5),
            accept_worker_stream(&mut rx, &mut control, 0),
        )
        .await
        .expect("accept_worker_stream hung after the control connection closed");
        let err = res.expect_err("expected an error when the control connection closed");
        assert!(
            err.to_string().contains("sender disconnected"),
            "expected a sender-disconnected error, got: {err}"
        );
    }

    #[tokio::test]
    async fn accept_worker_stream_returns_a_connected_worker() {
        let (_client, mut control) = tcp_pair().await; // control stays open
        let (tx, mut rx) = mpsc::unbounded_channel::<TcpStream>();
        let (worker, _peer) = tcp_pair().await;
        tx.send(worker).unwrap();
        let got = tokio::time::timeout(
            Duration::from_secs(5),
            accept_worker_stream(&mut rx, &mut control, 0),
        )
        .await
        .expect("accept_worker_stream hung")
        .expect("expected the queued worker stream");
        drop(got);
        drop(_client);
    }

    #[tokio::test]
    async fn accept_worker_stream_times_out_when_idle() {
        // Control open, no worker ever arrives: the idle stall timeout must fire.
        let (_client, mut control) = tcp_pair().await;
        let (_tx, mut rx) = mpsc::unbounded_channel::<TcpStream>();
        let err = tokio::time::timeout(
            Duration::from_secs(5),
            accept_worker_stream(&mut rx, &mut control, 1),
        )
        .await
        .expect("accept_worker_stream hung instead of honoring stall_timeout")
        .expect_err("expected a stall timeout");
        assert!(
            err.to_string().contains("timed out"),
            "expected a timeout error, got: {err}"
        );
        drop(_client);
    }

    // ----- Audit 2026-07-10: regression tests for B1-B8 + P1 -----

    #[test]
    fn source_files_keep_paths_containing_hash() {
        // B6: only a line STARTING with '#' is a comment; '#' inside a path is data.
        let dir = tempfile::tempdir().unwrap();
        let list = dir.path().join("list.txt");
        std::fs::write(
            &list,
            "# full comment\n  # indented comment\n\n/data/project#backup/file.zip\nplain.txt\n",
        )
        .unwrap();
        let paths = read_source_files(&[list]).unwrap();
        assert_eq!(
            paths,
            vec![
                PathBuf::from("/data/project#backup/file.zip"),
                PathBuf::from("plain.txt")
            ]
        );
    }

    fn test_begin(total_entries: u64) -> BeginFrame {
        BeginFrame {
            protocol_version: PROTOCOL_VERSION,
            transfer_id: "test-transfer".to_string(),
            root_name: encode_component_os(OsStr::new("out")),
            root_source: RootSourceKind::Filesystem,
            total_entries,
            total_bytes: Some(0),
            transport: TransportMode {
                direct_udp: false,
                relay_tls: false,
            },
            requested_parallel: 1,
            multi_source: false,
        }
    }

    fn root_dir_entry() -> ManifestEntry {
        ManifestEntry {
            id: 0,
            rel_path: String::new(),
            kind: EntryKind::Directory,
            size: None,
            full_hash: None,
            chunk_count: 0,
            symlink_target: None,
            device: None,
            mode: None,
        }
    }

    fn file_entry(id: u32, rel: &str, content: &[u8]) -> ManifestEntry {
        ManifestEntry {
            id,
            rel_path: encode_relative_path(Path::new(rel)).unwrap(),
            kind: EntryKind::RegularFile,
            size: Some(content.len() as u64),
            full_hash: Some(blake3::hash(content).to_hex().to_string()),
            chunk_count: chunk_count_for(content.len() as u64),
            symlink_target: None,
            device: None,
            mode: None,
        }
    }

    #[tokio::test]
    async fn receive_manifest_rejects_oversized_total_entries() {
        // B1: a hostile total_entries must fail BEFORE the upfront allocation.
        let dir = tempfile::tempdir().unwrap();
        let (_client, mut server) = tcp_pair().await;
        let err = receive_manifest(
            &mut server,
            test_begin(u64::MAX),
            dir.path(),
            CollisionPolicy::Fail,
            5,
            true,
        )
        .await
        .unwrap_err();
        assert!(
            err.to_string().contains("above the supported maximum"),
            "expected the manifest-entry cap error, got: {err}"
        );
    }

    /// What a receiver answers to `begin` and `entries`, whoever sent them.
    async fn offer(
        dest: &Path,
        begin: BeginFrame,
        entries: Vec<ManifestEntry>,
    ) -> Result<ReceiverPlan> {
        let (mut client, mut server) = tcp_pair().await;
        let begin = BeginFrame {
            total_entries: entries.len() as u64,
            ..begin
        };
        send_frame(&mut client, &Frame::ManifestChunk { entries })
            .await
            .unwrap();
        send_frame(&mut client, &Frame::ManifestDone).await.unwrap();
        receive_manifest(&mut server, begin, dest, CollisionPolicy::Fail, 5, true).await
    }

    /// Every path under `dir`, except `dest`.
    fn outside(dir: &Path) -> Vec<PathBuf> {
        std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| !path.ends_with("dest"))
            .collect()
    }

    fn stdin_entry() -> ManifestEntry {
        ManifestEntry {
            kind: EntryKind::RegularFile,
            ..root_dir_entry()
        }
    }

    /// The sender names what it sends, not where it goes. (On Windows such names
    /// are respelled by `safe_component` instead.)
    #[cfg(unix)]
    #[tokio::test]
    async fn a_sender_cannot_name_a_path_outside_the_destination() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("dest");
        std::fs::create_dir(&dest).unwrap();
        let absolute = dir.path().join("evil").to_string_lossy().into_owned();
        let names = [
            "../evil",
            "..",
            ".",
            "",
            "a/b",
            "a/",
            "a/../../evil",
            &absolute,
        ];
        for name in names {
            for source in [RootSourceKind::Filesystem, RootSourceKind::Stdin] {
                let mut begin = test_begin(1);
                begin.root_name = format!("u:{}", hex::encode(name));
                begin.root_source = source;
                let entry = match source {
                    RootSourceKind::Filesystem => file_entry(0, "", b"x"),
                    RootSourceKind::Stdin => stdin_entry(),
                };
                let err = offer(&dest, begin, vec![entry]).await.err();
                let err = err.unwrap_or_else(|| panic!("{name:?} accepted from {source:?}"));
                assert!(err.to_string().contains("invalid name"), "{name:?}: {err}");
            }
        }
        assert_eq!(outside(dir.path()), Vec::<PathBuf>::new());
        assert_eq!(std::fs::read_dir(&dest).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn a_transfer_id_is_not_a_path() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("dest");
        std::fs::create_dir(&dest).unwrap();
        for source in [RootSourceKind::Filesystem, RootSourceKind::Stdin] {
            let mut begin = test_begin(1);
            begin.transfer_id = "x/../../evil".into();
            begin.root_source = source;
            let entry = match source {
                RootSourceKind::Filesystem => file_entry(0, "", b"x"),
                RootSourceKind::Stdin => stdin_entry(),
            };
            let plan = offer(&dest, begin, vec![entry]).await.unwrap();
            assert_eq!(plan.stage_dir.parent(), Some(dest.as_path()));
        }
        assert_eq!(outside(dir.path()), Vec::<PathBuf>::new());
    }

    /// A multi-source commit moves the children of the staged root: were the
    /// root a link, they would be the receiver's own files.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_multi_source_root_must_be_a_directory() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("dest");
        let home = dir.path().join("home");
        std::fs::create_dir(&dest).unwrap();
        std::fs::create_dir(&home).unwrap();
        std::fs::write(home.join("private"), b"key").unwrap();
        let mut begin = test_begin(1);
        begin.multi_source = true;
        let link = ManifestEntry {
            kind: EntryKind::Symlink,
            symlink_target: Some(encode_native_path(&home)),
            ..root_dir_entry()
        };
        if let Ok(plan) = offer(&dest, begin, vec![link]).await {
            commit_stage(&plan, CollisionPolicy::Fail).await.unwrap();
            panic!(
                "accepted; the receiver's file moved: {}",
                !home.join("private").exists()
            );
        }
        assert!(home.join("private").exists());
    }

    /// Where names ignore case, `L/file` goes through a link called `l`.
    #[cfg(unix)]
    #[tokio::test]
    async fn no_file_is_staged_through_a_link_of_the_manifest() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("dest");
        let target = dir.path().join("target");
        std::fs::create_dir(&dest).unwrap();
        std::fs::create_dir(&target).unwrap();
        let link = ManifestEntry {
            id: 1,
            rel_path: encode_relative_path(Path::new("l")).unwrap(),
            kind: EntryKind::Symlink,
            symlink_target: Some(encode_native_path(&target)),
            ..root_dir_entry()
        };
        let file = file_entry(2, "L/file", b"x");
        offer(&dest, test_begin(3), vec![root_dir_entry(), link, file])
            .await
            .unwrap();
        assert_eq!(std::fs::read_dir(&target).unwrap().count(), 0);
    }

    /// The names the receiver uses for itself are ordinary names for a sender:
    /// its file must not be staged over the resume state.
    #[tokio::test]
    async fn a_file_named_like_the_resume_state_does_not_replace_it() {
        for name in [
            "state.json",
            "State.JSON",
            "state.log",
            "state.tmp",
            "overwrite-backup",
        ] {
            let dir = tempfile::tempdir().unwrap();
            let mut begin = test_begin(1);
            begin.root_name = encode_component_os(OsStr::new(name));
            let plan = offer(dir.path(), begin.clone(), vec![file_entry(0, "", b"x")])
                .await
                .unwrap();
            assert_ne!(plan.stage_root, plan.stage_dir.join(name));
            assert_eq!(plan.final_path, dir.path().join(name));
            fs::write(&plan.stage_root, b"x").await.unwrap();
            let state = load_resume_state(&plan.stage_dir.join(RESUME_STATE_FILE))
                .await
                .unwrap()
                .expect("the state must survive");
            assert_eq!(state.final_name, plan.final_name);
            // Same place when the transfer resumes.
            let again = offer(dir.path(), begin, vec![file_entry(0, "", b"x")])
                .await
                .unwrap();
            assert_eq!(again.stage_root, plan.stage_root);
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_resume_state_cannot_name_a_path_outside_the_destination() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("dest");
        std::fs::create_dir(&dest).unwrap();
        let entries = || vec![file_entry(0, "", b"x")];
        let plan = offer(&dest, test_begin(1), entries()).await.unwrap();
        let state_file = plan.stage_dir.join(RESUME_STATE_FILE);
        let mut state = load_resume_state(&state_file).await.unwrap().unwrap();
        state.final_name = format!("u:{}", hex::encode("../../evil"));
        persist_resume_state(&state_file, &state).await.unwrap();
        assert!(offer(&dest, test_begin(1), entries()).await.is_err());
        assert_eq!(outside(dir.path()), Vec::<PathBuf>::new());
    }

    fn resume_state_with(files: &[(u32, usize)]) -> ResumeState {
        ResumeState {
            protocol_version: PROTOCOL_VERSION,
            transfer_id: "t".into(),
            manifest_hash: "h".into(),
            final_name: "n".into(),
            files: files
                .iter()
                .map(|(entry_id, chunks)| FileResumeState {
                    entry_id: *entry_id,
                    completed: vec![false; *chunks],
                })
                .collect(),
        }
    }

    fn write_journal(path: &Path, records: &[(u32, u32)], trailing_junk: usize) {
        let mut buf = Vec::new();
        for (entry_id, chunk_index) in records {
            buf.extend_from_slice(&entry_id.to_le_bytes());
            buf.extend_from_slice(&chunk_index.to_le_bytes());
        }
        buf.extend(std::iter::repeat_n(0xABu8, trailing_junk));
        std::fs::write(path, buf).unwrap();
    }

    #[test]
    fn the_journal_record_format_does_not_depend_on_the_fsync_policy() {
        // `durable` may only decide whether the batch is fsynced. If it ever came to decide
        // anything about WHAT is written — a different buffering, a skipped record — then a
        // `--no-fsync` transfer and a default one would produce journals that replay
        // differently, and the resume path is shared by both.
        let dir = tempfile::tempdir().unwrap();
        let records = [(7u32, 0u32), (7, 2), (9, 0)];
        let mut bytes = Vec::new();
        for durable in [true, false] {
            let path = dir.path().join(format!("state-{durable}.log"));
            let mut journal = ResumeJournal::new(path.clone());
            journal.append(&records, durable).unwrap();
            bytes.push(std::fs::read(&path).unwrap());
        }
        assert_eq!(bytes[0], bytes[1]);
        assert_eq!(bytes[0].len(), records.len() * RESUME_JOURNAL_RECORD);
    }

    #[test]
    fn replaying_a_journal_is_a_set_union_and_replaying_it_twice_changes_nothing() {
        // This idempotence is what makes a crash between "checkpoint written" and
        // "journal removed" harmless: the second boot replays records the checkpoint
        // already contains and nothing moves.
        let dir = tempfile::tempdir().unwrap();
        let journal = dir.path().join("state.log");
        write_journal(&journal, &[(7, 0), (7, 2), (9, 0), (7, 0)], 0);
        let mut state = resume_state_with(&[(7, 3), (9, 1)]);
        assert_eq!(apply_resume_journal(&mut state, &journal).unwrap(), 3);
        assert_eq!(state.files[0].completed, vec![true, false, true]);
        assert_eq!(state.files[1].completed, vec![true]);
        assert_eq!(apply_resume_journal(&mut state, &journal).unwrap(), 0);
    }

    #[test]
    fn a_journal_torn_by_a_crash_mid_append_keeps_every_whole_record() {
        // A crash during the append leaves fewer than RESUME_JOURNAL_RECORD trailing
        // bytes. Those are dropped and the chunk is re-sent — the same outcome the old
        // "lose up to RESUME_FLUSH_EVERY_CHUNKS completions" behaviour had. What must
        // NOT happen is the whole journal being rejected.
        let dir = tempfile::tempdir().unwrap();
        let journal = dir.path().join("state.log");
        write_journal(&journal, &[(1, 0), (1, 1)], RESUME_JOURNAL_RECORD - 1);
        let mut state = resume_state_with(&[(1, 3)]);
        assert_eq!(apply_resume_journal(&mut state, &journal).unwrap(), 2);
        assert_eq!(state.files[0].completed, vec![true, true, false]);
    }

    #[test]
    fn a_journal_record_outside_this_manifest_is_ignored_not_fatal() {
        let dir = tempfile::tempdir().unwrap();
        let journal = dir.path().join("state.log");
        write_journal(&journal, &[(42, 0), (1, 99), (1, 0)], 0);
        let mut state = resume_state_with(&[(1, 2)]);
        assert_eq!(apply_resume_journal(&mut state, &journal).unwrap(), 1);
        assert_eq!(state.files[0].completed, vec![true, false]);
        // A journal that was never written at all is simply an empty one.
        let missing = dir.path().join("absent.log");
        assert_eq!(apply_resume_journal(&mut state, &missing).unwrap(), 0);
    }

    #[test]
    fn the_resume_index_answers_by_entry_id_not_by_position() {
        // The linear scan this replaces made every completed chunk cost O(files).
        let mut runtime = ResumeRuntime::new(resume_state_with(&[(5, 1), (3, 2), (11, 1)]));
        assert_eq!(runtime.file(3).unwrap().completed.len(), 2);
        runtime.file_mut(11).unwrap().completed[0] = true;
        assert!(runtime.file(11).unwrap().completed[0]);
        assert!(runtime.file(4).is_err());
    }

    #[tokio::test]
    async fn the_open_file_cache_evicts_the_least_recently_used_and_never_exceeds_its_cap() {
        // The unbounded map this replaces ran a many-file transfer out of descriptors.
        let dir = tempfile::tempdir().unwrap();
        let open = |name: &str| {
            let path = dir.path().join(name);
            std::fs::write(&path, b"x").unwrap();
            async move { tokio::fs::File::open(&path).await.unwrap() }
        };
        let mut cache: OpenFiles<u32> = OpenFiles::new(2);
        assert!(cache.insert(1, open("a").await).is_none());
        assert!(cache.insert(2, open("b").await).is_none());
        // Touching 1 makes 2 the oldest, so inserting 3 must evict 2, not 1.
        assert!(cache.get_mut(&1).is_some());
        assert!(cache.insert(3, open("c").await).is_some());
        assert_eq!(cache.map.len(), 2);
        assert!(cache.get_mut(&2).is_none());
        assert!(cache.get_mut(&1).is_some());
        assert!(cache.get_mut(&3).is_some());
    }

    #[tokio::test]
    async fn receive_manifest_rejects_more_entries_than_declared() {
        // B1: entries streaming past the declared count must bail mid-loop, not
        // accumulate until ManifestDone.
        let dir = tempfile::tempdir().unwrap();
        let (mut client, mut server) = tcp_pair().await;
        let feeder = tokio::spawn(async move {
            let _ = send_frame(
                &mut client,
                &Frame::ManifestChunk {
                    entries: vec![
                        root_dir_entry(),
                        file_entry(1, "a", b"x"),
                        file_entry(2, "b", b"y"),
                    ],
                },
            )
            .await;
            client
        });
        let err = receive_manifest(
            &mut server,
            test_begin(1),
            dir.path(),
            CollisionPolicy::Fail,
            5,
            true,
        )
        .await
        .unwrap_err();
        assert!(
            err.to_string().contains("more manifest entries"),
            "expected the over-declared error, got: {err}"
        );
        drop(feeder.await.unwrap());
    }

    #[tokio::test]
    async fn load_resume_state_treats_corrupt_file_as_fresh() {
        // B4: a truncated/corrupt state.json (crash mid-write) must degrade to a fresh
        // start, not permanently fail every resume attempt.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(RESUME_STATE_FILE);
        fs::write(&path, b"{\"protocol_version\": 3, \"transf")
            .await
            .unwrap();
        assert!(load_resume_state(&path).await.unwrap().is_none());
        // Missing file is also "no state", not an error.
        assert!(load_resume_state(&dir.path().join("missing.json"))
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn write_json_atomic_roundtrips_resume_state() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(RESUME_STATE_FILE);
        let state = ResumeState {
            protocol_version: PROTOCOL_VERSION,
            transfer_id: "t".into(),
            manifest_hash: "h".into(),
            final_name: "f".into(),
            files: vec![FileResumeState {
                entry_id: 1,
                completed: vec![true, false],
            }],
        };
        persist_resume_state(&path, &state).await.unwrap();
        let loaded = load_resume_state(&path).await.unwrap().expect("state");
        assert_eq!(loaded.transfer_id, "t");
        assert_eq!(loaded.files[0].completed, vec![true, false]);
    }

    #[tokio::test]
    async fn progress_tracker_drop_stops_tick_task() {
        // B2: dropping the tracker on an error path must stop the background renderer.
        let tracker = ProgressTracker::new("test", Some(100), 1);
        let shared = Arc::clone(&tracker.shared);
        drop(tracker);
        assert!(shared.finished.load(Ordering::Relaxed));
    }

    #[test]
    fn entries_under_child_rebases_paths() {
        // B5 helper: entries rooted at child "a" are rebased relative to "a".
        let entries = vec![
            root_dir_entry(),
            ManifestEntry {
                id: 1,
                rel_path: encode_relative_path(Path::new("a")).unwrap(),
                kind: EntryKind::Directory,
                size: None,
                full_hash: None,
                chunk_count: 0,
                symlink_target: None,
                device: None,
                mode: None,
            },
            file_entry(2, "a/inner.txt", b"hello"),
            file_entry(3, "b", b"other"),
        ];
        let rebased = entries_under_child(&entries, OsStr::new("a"));
        assert_eq!(rebased.len(), 2);
        assert_eq!(rebased[0].rel_path, "");
        assert_eq!(
            rebased[1].rel_path,
            encode_relative_path(Path::new("inner.txt")).unwrap()
        );
        assert!(entries_under_child(&entries, OsStr::new("missing")).is_empty());
    }

    fn multi_source_plan(
        dest_root: &Path,
        stage_dir: PathBuf,
        entries: Vec<ManifestEntry>,
    ) -> ReceiverPlan {
        let stage_root = stage_dir.join(MULTI_SOURCE_STAGE_ROOT);
        ReceiverPlan {
            begin: test_begin(entries.len() as u64),
            entries,
            final_name: encode_component_os(OsStr::new(MULTI_SOURCE_STAGE_ROOT)),
            final_path: dest_root.to_path_buf(),
            stage_dir,
            stage_root,
            resume: None,
            resumed_bytes: 0,
            resume_plan: Vec::new(),
            multi_source: true,
            already_complete: false,
        }
    }

    #[tokio::test]
    async fn commit_stage_multi_source_skips_already_committed_child() {
        // B5: child "a" was committed by a previous partially-failed run; a retry with
        // collision=Fail must skip it (content match) and commit the remaining child,
        // instead of failing "destination already exists" forever.
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path();
        let stage_dir = dest.join(".state");
        let plan = multi_source_plan(
            dest,
            stage_dir.clone(),
            vec![
                root_dir_entry(),
                file_entry(1, "a", b"AAAA"),
                file_entry(2, "b", b"BBBB"),
            ],
        );
        fs::create_dir_all(&plan.stage_root).await.unwrap();
        // dest/a already committed with matching content; staged copy holds stale bytes.
        fs::write(dest.join("a"), b"AAAA").await.unwrap();
        fs::write(plan.stage_root.join("a"), b"stale")
            .await
            .unwrap();
        fs::write(plan.stage_root.join("b"), b"BBBB").await.unwrap();
        commit_stage(&plan, CollisionPolicy::Fail).await.unwrap();
        assert_eq!(fs::read(dest.join("a")).await.unwrap(), b"AAAA");
        assert_eq!(fs::read(dest.join("b")).await.unwrap(), b"BBBB");
    }

    #[tokio::test]
    async fn commit_stage_multi_source_still_fails_on_real_collision() {
        // B5 guard: differing destination content is a genuine collision → Fail bails.
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path();
        let stage_dir = dest.join(".state");
        let plan = multi_source_plan(
            dest,
            stage_dir.clone(),
            vec![root_dir_entry(), file_entry(1, "a", b"AAAA")],
        );
        fs::create_dir_all(&plan.stage_root).await.unwrap();
        fs::write(dest.join("a"), b"DIFFERENT").await.unwrap();
        fs::write(plan.stage_root.join("a"), b"AAAA").await.unwrap();
        let err = commit_stage(&plan, CollisionPolicy::Fail)
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("destination already exists"),
            "expected a collision error, got: {err}"
        );
    }

    #[test]
    fn hash_planned_entries_matches_sequential_hash() {
        // P1: the parallel post-pass must produce exactly hash_file_sync's digests.
        let dir = tempfile::tempdir().unwrap();
        let mut entries = vec![PlannedEntry {
            manifest: root_dir_entry(),
            source_path: None,
        }];
        for i in 0..10u32 {
            let path = dir.path().join(format!("f{i}"));
            let content = vec![i as u8; 1000 + i as usize];
            std::fs::write(&path, &content).unwrap();
            let mut manifest = file_entry(i + 1, &format!("f{i}"), &content);
            manifest.full_hash = None; // scan now leaves this unset
            entries.push(PlannedEntry {
                manifest,
                source_path: Some(path),
            });
        }
        hash_planned_entries(&mut entries).unwrap();
        for (i, entry) in entries.iter().skip(1).enumerate() {
            let expected = hash_file_sync(&dir.path().join(format!("f{i}"))).unwrap();
            assert_eq!(entry.manifest.full_hash.as_deref(), Some(expected.as_str()));
        }
    }

    #[test]
    fn scan_fills_full_hashes_after_parallel_pass() {
        // P1: end-to-end through scan_filesystem_transfer — every regular file must
        // leave the plan with a populated full_hash (the receiver rejects None).
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("tree");
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::write(root.join("one.txt"), b"one").unwrap();
        std::fs::write(root.join("sub/two.txt"), b"two").unwrap();
        let plan = scan_filesystem_transfer(
            "id".into(),
            root,
            SymlinkMode::Exclude,
            DeviceMode::Exclude,
            2,
        )
        .unwrap();
        for entry in &plan.entries {
            if entry.manifest.kind.is_regular_file() {
                assert!(
                    entry.manifest.full_hash.is_some(),
                    "missing hash after scan"
                );
            }
        }
    }

    #[tokio::test]
    async fn stray_begin_during_accept_phase_does_not_kill_transfer() {
        // B7: a second sender's control connection (Begin frame) arriving while the
        // receiver is collecting worker data streams must be answered with an Error
        // frame and skipped — never spawned as a worker whose failure aborts the
        // in-flight transfer.
        let dir = tempfile::tempdir().unwrap();
        let content = b"hello stray world";
        let entries = vec![root_dir_entry(), file_entry(1, "f", content)];
        let mut begin = test_begin(entries.len() as u64);
        begin.total_bytes = Some(content.len() as u64);

        // Build a real ReceiverPlan through receive_manifest.
        let (mut manifest_client, mut control) = tcp_pair().await;
        let feeder_entries = entries.clone();
        let feeder = tokio::spawn(async move {
            send_frame(
                &mut manifest_client,
                &Frame::ManifestChunk {
                    entries: feeder_entries,
                },
            )
            .await
            .unwrap();
            send_frame(&mut manifest_client, &Frame::ManifestDone)
                .await
                .unwrap();
            manifest_client
        });
        let plan = receive_manifest(
            &mut control,
            begin,
            dir.path(),
            CollisionPolicy::Fail,
            5,
            true,
        )
        .await
        .unwrap();
        let mut manifest_client = feeder.await.unwrap();

        let (tx, mut rx) = mpsc::unbounded_channel::<TcpStream>();

        // 1) Stray connection: a foreign sender's Begin.
        let (mut stray_client, stray_server) = tcp_pair().await;
        tx.send(stray_server).unwrap();
        send_frame(&mut stray_client, &Frame::Begin(test_begin(1)))
            .await
            .unwrap();

        // 2) The real worker stream.
        let (mut worker_client, worker_server) = tcp_pair().await;
        tx.send(worker_server).unwrap();
        let digest = blake3::hash(content).to_hex().to_string();
        let worker = tokio::spawn(async move {
            send_frame(
                &mut worker_client,
                &Frame::WorkerHello {
                    transfer_id: "test-transfer".to_string(),
                },
            )
            .await
            .unwrap();
            send_frame(
                &mut worker_client,
                &Frame::ChunkStart {
                    entry_id: 1,
                    chunk_index: 0,
                    offset: 0,
                    len: content.len() as u32,
                    blake3: digest,
                },
            )
            .await
            .unwrap();
            worker_client.write_all(content).await.unwrap();
            send_frame(&mut worker_client, &Frame::WorkerDone)
                .await
                .unwrap();
            match expect_frame(&mut worker_client).await.unwrap() {
                Frame::WorkerComplete => {}
                other => panic!("expected WorkerComplete, got {other:?}"),
            }
        });

        // Control feeder: the sender's TransferSummary once workers finish.
        let summary = summary_from_materialized_entries(&entries).unwrap();
        let control_summary = summary.clone();
        let control_feeder = tokio::spawn(async move {
            send_frame(
                &mut manifest_client,
                &Frame::TransferSummary(control_summary),
            )
            .await
            .unwrap();
            manifest_client
        });

        let progress = ProgressTracker::new("test", None, 1);
        let got = tokio::time::timeout(
            Duration::from_secs(10),
            receive_filesystem_streams(&mut control, &mut rx, &plan, &progress.handle(), 5),
        )
        .await
        .expect("receive_filesystem_streams hung")
        .expect("transfer must survive the stray Begin connection");
        assert_eq!(got, summary);

        // The stray sender must have received an Error frame, not a worker protocol.
        match expect_frame(&mut stray_client).await {
            Err(err) => assert!(
                err.to_string().contains("busy"),
                "stray sender should be told the listener is busy, got: {err}"
            ),
            Ok(other) => panic!("expected an Error frame for the stray sender, got {other:?}"),
        }
        worker.await.unwrap();
        drop(control_feeder.await.unwrap());
        progress.finish().await;
    }
}
