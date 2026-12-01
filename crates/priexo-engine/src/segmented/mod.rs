//! Protocol-independent multi-connection machinery: the segment table, the writer thread,
//! connection workers and the supervisor that spawns, ramps and retires them.
//!
//! Protocols (HTTP, FTP) plug in through [`RangeFetcher`]: "give me a byte stream starting at
//! offset X (ideally ending at Y)".

pub(crate) mod net_pool;
pub(crate) mod supervisor;
pub(crate) mod table;
pub(crate) mod worker;
pub(crate) mod writer;

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::Bytes;
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

use crate::error::EngineError;
use crate::hostlimits::{HostLimits, HostPermit};
use crate::job::JobShared;
use crate::limiter::RateLimiter;
use crate::speed::SpeedMeter;
use table::{Assignment, SegmentTable, WorkerId};
use writer::Writer;

/// How the worker should react to a failed open/read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FailKind {
    /// Retry with backoff.
    Transient,
    /// The server explicitly refused this (additional) connection (`429`, `503`, `403` after
    /// a successful probe, FTP `421`): a connection-limit signal when other connections work.
    Refused,
    /// The connection failed before any response (reset/refused while connecting or sending):
    /// only a limit signal if it happens repeatedly before the worker ever received data;
    /// otherwise a transient error (e.g. a dropped connection).
    MaybeRefused,
    /// Stop the whole download.
    Fatal,
}

/// A failure reported by a fetcher.
#[derive(Debug, Clone)]
pub(crate) struct FetchError {
    pub kind: FailKind,
    pub error: EngineError,
    /// Server-suggested delay (`Retry-After`).
    pub retry_after: Option<Duration>,
}

impl FetchError {
    pub(crate) fn transient(error: EngineError) -> Self {
        Self {
            kind: FailKind::Transient,
            error,
            retry_after: None,
        }
    }
    pub(crate) fn fatal(error: EngineError) -> Self {
        Self {
            kind: FailKind::Fatal,
            error,
            retry_after: None,
        }
    }
    pub(crate) fn refused(error: EngineError, retry_after: Option<Duration>) -> Self {
        Self {
            kind: FailKind::Refused,
            error,
            retry_after,
        }
    }
    pub(crate) fn maybe_refused(error: EngineError) -> Self {
        Self {
            kind: FailKind::MaybeRefused,
            error,
            retry_after: None,
        }
    }
}

/// A stream of body chunks for one request.
pub(crate) trait ChunkStream: Send + 'static {
    /// Next chunk; `Ok(None)` at the end of the response.
    fn next_chunk(&mut self) -> impl Future<Output = Result<Option<Bytes>, FetchError>> + Send;
    /// Exclusive end offset the server promised for this response, if known (a server may
    /// answer a range request with a shorter range than asked for).
    fn range_end(&self) -> Option<u64> {
        None
    }
}

/// One connection's way of fetching byte ranges.
pub(crate) trait RangeFetcher: Send + 'static {
    /// The stream type.
    type Stream: ChunkStream;
    /// Opens a stream starting at byte `from`. `to` is the exclusive end the worker wants; when
    /// [`RangeFetcher::bounded`] is false the stream may continue past it (the worker stops
    /// reading at the segment end). `None` = until EOF (unknown size).
    fn open(
        &mut self,
        from: u64,
        to: Option<u64>,
    ) -> impl Future<Output = Result<Self::Stream, FetchError>> + Send;
    /// Whether streams end exactly at the requested `to` (HTTP ranges) so the connection can
    /// be reused for the next range.
    fn bounded(&self) -> bool;
}

/// Creates per-worker fetchers.
pub(crate) trait FetcherFactory: Send + Sync + 'static {
    type Fetcher: RangeFetcher;
    fn create(&self, worker: WorkerId) -> Self::Fetcher;
    fn create_for_interface(&self, worker: WorkerId, iface_id: Option<String>) -> Self::Fetcher {
        let _ = iface_id;
        self.create(worker)
    }
}

/// Per-worker live speed and refresh state (used for Plexo-style same-interface slow-crawl detection).
pub(crate) struct WorkerPerf {
    pub iface_key: String,
    pub seg: usize,
    pub warm_since: Instant,
    pub bytes: u64,
    pub speed: u64,
    pub write_waiting: bool,
    pub slow_since: Option<Instant>,
    pub refresh: CancellationToken,
    meter: SpeedMeter,
}

const SLOW_WARMUP: Duration = Duration::from_secs(5);
const SLOW_FOR: Duration = Duration::from_secs(10);
const MAX_REFRESHES_PER_SEG: u8 = 2;

/// Shared context of one segmented download.
pub(crate) struct SegCtx {
    pub job: Arc<JobShared>,
    pub table: Arc<SegmentTable>,
    pub writer: Arc<Writer>,
    /// `[download, extra…, global]`.
    pub limiters: Vec<Arc<RateLimiter>>,
    /// Global byte budget semaphore (for write backpressure inspection).
    pub budget: Arc<Semaphore>,
    pub budget_total: usize,
    /// Cancelled to stop all workers (pause, cancel, fatal error, completion).
    pub stop: CancellationToken,
    pub host: String,
    pub host_limits: Arc<HostLimits>,
    /// Workers with a working response stream.
    pub connected: AtomicUsize,
    /// Signalled when a worker gets its first working stream (drives the ramp-up).
    pub connected_notify: tokio::sync::Notify,
    /// Running workers.
    pub active_workers: AtomicUsize,
    /// Workers above this number retire after their current assignment.
    pub target: AtomicUsize,
    /// Bumped when the source URL changes: workers re-open their streams.
    pub source_generation: Arc<AtomicU64>,
    pub min_request: u64,
    pub max_request: u64,
    pub read_timeout: Duration,
    pub max_retries: u32,
    /// Whether duplicate racing of slow tails is allowed.
    pub race: bool,
    /// Whether Plexo-style Auto per-network scaling (8 -> 16 -> 32 per network) is enabled.
    pub auto_connections: bool,
    /// Set once the server rate-limited requests (`429`/`503`): from then on every request
    /// covers the whole remaining segment, minimizing the number of requests.
    pub few_requests: AtomicBool,
    /// True while at least one healthy interface remains available to take over failed segments.
    pub has_other_healthy: AtomicBool,
    /// Interfaces that recently delivered bytes and should clear degraded state.
    pub progressed_ifaces: Mutex<HashSet<String>>,
    /// Overloaded healthy interface asked to yield one excess worker at a clean boundary.
    pub yield_iface: Mutex<Option<String>>,
    pub worker_perf: Mutex<HashMap<WorkerId, WorkerPerf>>,
    pub seg_refreshes: Mutex<HashMap<usize, u8>>,
}

impl SegCtx {
    /// Returns `true` when global write memory pressure suggests disk is falling behind.
    pub(crate) fn budget_congested(&self) -> bool {
        self.budget_total > 0 && self.budget.available_permits().saturating_mul(4) < self.budget_total
    }

    pub(crate) fn register_worker_perf(
        &self,
        worker: WorkerId,
        iface_id: Option<&str>,
        seg: usize,
    ) -> CancellationToken {
        let now = Instant::now();
        let refresh = CancellationToken::new();
        let mut g = self.worker_perf.lock().expect("worker_perf lock poisoned");
        g.insert(
            worker,
            WorkerPerf {
                iface_key: iface_id.unwrap_or("").to_string(),
                seg,
                warm_since: now,
                bytes: 0,
                speed: 0,
                write_waiting: false,
                slow_since: None,
                refresh: refresh.clone(),
                meter: SpeedMeter::default(),
            },
        );
        refresh
    }

    pub(crate) fn note_worker_bytes(&self, worker: WorkerId, seg: usize, added: u64) {
        let mut g = self.worker_perf.lock().expect("worker_perf lock poisoned");
        if let Some(p) = g.get_mut(&worker) {
            if p.seg != seg {
                p.seg = seg;
                p.warm_since = Instant::now();
                p.slow_since = None;
            }
            p.bytes = p.bytes.saturating_add(added);
        }
    }

    pub(crate) fn set_worker_write_wait(&self, worker: WorkerId, waiting: bool) {
        let mut g = self.worker_perf.lock().expect("worker_perf lock poisoned");
        if let Some(p) = g.get_mut(&worker) {
            p.write_waiting = waiting;
            if waiting {
                p.slow_since = None;
            }
        }
    }

    pub(crate) fn clear_worker_perf(&self, worker: WorkerId) {
        self.worker_perf
            .lock()
            .expect("worker_perf lock poisoned")
            .remove(&worker);
    }

    /// Updates sibling speed meters on the same interface and cancels any worker crawling at <10%
    /// of its own interface's median speed for >=10s after 5s warmup (up to 2 refreshes/seg).
    pub(crate) fn check_crawling_workers(&self, now: Instant) {
        let mut perf = self.worker_perf.lock().expect("worker_perf lock poisoned");
        let mut by_iface: HashMap<String, Vec<u64>> = HashMap::new();
        for p in perf.values_mut() {
            p.speed = p.meter.update(p.bytes, now);
            if now.saturating_duration_since(p.warm_since) >= SLOW_WARMUP && p.speed > 0 {
                by_iface
                    .entry(p.iface_key.clone())
                    .or_default()
                    .push(p.speed);
            }
        }
        let mut medians: HashMap<String, u64> = HashMap::new();
        for (iface, mut speeds) in by_iface {
            if speeds.len() >= 2 {
                speeds.sort_unstable();
                medians.insert(iface, speeds[speeds.len() / 2]);
            }
        }
        if medians.is_empty() {
            return;
        }
        let mut refreshes = self
            .seg_refreshes
            .lock()
            .expect("seg_refreshes lock poisoned");
        for p in perf.values_mut() {
            if p.write_waiting || now.saturating_duration_since(p.warm_since) < SLOW_WARMUP {
                p.slow_since = None;
                continue;
            }
            let Some(&med) = medians.get(&p.iface_key) else {
                p.slow_since = None;
                continue;
            };
            if p.speed.saturating_mul(10) >= med {
                p.slow_since = None;
                continue;
            }
            let since = *p.slow_since.get_or_insert(now);
            if now.saturating_duration_since(since) >= SLOW_FOR {
                let count = refreshes.entry(p.seg).or_insert(0);
                if *count < MAX_REFRESHES_PER_SEG {
                    *count += 1;
                    p.refresh.cancel();
                    p.slow_since = None;
                }
            }
        }
    }

    /// Atomically retires one worker if more are running than targeted, OR if this worker's
    /// interface was asked to yield a slot to rebalance across healthy adapters.
    pub(crate) fn try_retire_on_iface(&self, iface_id: Option<&str>) -> bool {
        if self.try_retire() {
            return true;
        }
        let Some(id) = iface_id else {
            return false;
        };
        let mut yi = self.yield_iface.lock().expect("yield_iface lock poisoned");
        if yi.as_deref() != Some(id) {
            return false;
        }
        let mut cur = self.active_workers.load(Ordering::Acquire);
        loop {
            if cur <= 1 {
                return false;
            }
            match self.active_workers.compare_exchange(
                cur,
                cur - 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => {
                    *yi = None;
                    return true;
                }
                Err(now) => cur = now,
            }
        }
    }

    pub(crate) fn mark_iface_progressed(&self, iface_id: &str) {
        self.progressed_ifaces
            .lock()
            .expect("progressed_ifaces lock poisoned")
            .insert(iface_id.to_string());
    }

    pub(crate) fn drain_progressed_ifaces(&self) -> Vec<String> {
        let mut g = self
            .progressed_ifaces
            .lock()
            .expect("progressed_ifaces lock poisoned");
        g.drain().collect()
    }

    pub(crate) fn set_yield_iface(&self, iface_id: Option<String>) {
        *self.yield_iface.lock().expect("yield_iface lock poisoned") = iface_id;
    }

    /// Atomically retires one worker if more are running than targeted.
    pub(crate) fn try_retire(&self) -> bool {
        let mut cur = self.active_workers.load(Ordering::Acquire);
        loop {
            if cur <= self.target.load(Ordering::Acquire).max(1) {
                return false;
            }
            match self.active_workers.compare_exchange(
                cur,
                cur - 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return true,
                Err(now) => cur = now,
            }
        }
    }
}

/// The first worker's pre-opened stream (the probe response becomes segment #1).
pub(crate) struct InitialStream<S> {
    pub assignment: Assignment,
    pub stream: S,
    /// Exclusive end of the probe request (`None` = open-ended).
    pub req_end: Option<u64>,
    pub permit: HostPermit,
}

/// Why a worker ended.
#[derive(Debug)]
pub(crate) enum WorkerExit {
    /// No work left for it.
    Idle,
    /// Retired because the target connection count dropped.
    Retired,
    /// The job is stopping.
    Stopped,
    /// The server refused the connection (connection-limit signal).
    Refused { retry_after: Option<Duration> },
    /// Too many consecutive failures without progress.
    GaveUp(EngineError),
    /// A transient error on one network interface while other interfaces stay healthy.
    InterfaceError(EngineError),
    /// Worker aborted promptly because its network interface dropped or changed IP.
    NetworkChanged,
    /// A fatal error: the download must stop.
    Fatal(EngineError),
}
