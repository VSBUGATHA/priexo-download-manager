//! A connection worker: repeatedly takes work from the segment table, streams it through the
//! rate limiters into the writer, and handles retries, stalls, races and retirement.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use tokio_util::sync::CancellationToken;

use super::table::{AcquireKind, Assignment, UNKNOWN_END, WorkerId};
use super::{ChunkStream, FailKind, FetchError, InitialStream, RangeFetcher, SegCtx, WorkerExit};
use crate::backoff::Backoff;
use crate::error::EngineError;
use crate::hostlimits::HostPermit;
use crate::limiter::{acquire_all, any_limited};
use crate::progress::DownloadEvent;

/// Upper bound for a server-suggested `Retry-After`.
const MAX_RETRY_AFTER: Duration = Duration::from_secs(60);
/// Target duration of one bounded request at the connection's measured speed.
const REQUEST_SECONDS: f64 = 2.0;

enum Pump {
    /// The assignment is finished (or was shrunk/raced away below the cursor).
    SegmentDone,
    /// The bounded request is finished; the assignment continues with a new request.
    RangeDone,
    /// Re-open the stream (source URL changed).
    Reopen,
    /// The job is stopping.
    Stopped,
    /// The worker's pinned network interface dropped or changed IP.
    NetworkChanged,
}

struct Worker<F: RangeFetcher> {
    ctx: Arc<SegCtx>,
    id: WorkerId,
    fetcher: F,
    permit: HostPermit,
    connected: bool,
    allow_race: bool,
    request_size: u64,
    iface_cancel: CancellationToken,
    iface_id: Option<String>,
    /// Received bytes since the last failure (resets the retry counter).
    progressed: bool,
    /// The worker has received data at least once.
    ever_streamed: bool,
    /// Consecutive connection failures before the first byte was ever received.
    early_failures: u32,
    /// True once this worker has taken at least one segment (don't self-retire before starting work).
    ever_acquired: bool,
    /// True after this worker notified the supervisor that its interface delivered live bytes.
    reported_healthy: bool,
}

/// Runs a worker to completion. The caller has already incremented `ctx.active_workers`.
pub(crate) async fn run_worker<F: RangeFetcher>(
    ctx: Arc<SegCtx>,
    id: WorkerId,
    fetcher: F,
    initial: Option<InitialStream<F::Stream>>,
    allow_race: bool,
    iface_cancel: CancellationToken,
    iface_id: Option<String>,
) -> WorkerExit {
    let (permit, initial) = match initial {
        Some(i) => (i.permit, Some((i.assignment, i.stream, i.req_end))),
        None => {
            let p = tokio::select! {
                p = ctx.host_limits.acquire(&ctx.host) => p,
                _ = ctx.stop.cancelled() => {
                    ctx.active_workers.fetch_sub(1, Ordering::AcqRel);
                    return WorkerExit::Stopped;
                }
                _ = iface_cancel.cancelled() => {
                    ctx.active_workers.fetch_sub(1, Ordering::AcqRel);
                    return WorkerExit::NetworkChanged;
                }
            };
            (p, None)
        }
    };
    let mut w = Worker {
        request_size: ctx.min_request,
        ctx: ctx.clone(),
        id,
        fetcher,
        permit,
        connected: false,
        allow_race,
        iface_cancel,
        iface_id,
        progressed: false,
        ever_streamed: false,
        early_failures: 0,
        ever_acquired: initial.is_some(),
        reported_healthy: false,
    };
    let exit = w.run(initial).await;
    w.set_connected(false);
    ctx.clear_worker_perf(id);
    if !matches!(exit, WorkerExit::Retired) {
        ctx.active_workers.fetch_sub(1, Ordering::AcqRel);
    }
    exit
}

impl<F: RangeFetcher> Worker<F> {
    fn set_connected(&mut self, connected: bool) {
        if self.connected == connected {
            return;
        }
        self.connected = connected;
        self.permit.set_connected(connected);
        if connected {
            self.ctx.connected.fetch_add(1, Ordering::AcqRel);
            self.ctx.connected_notify.notify_one();
        } else {
            self.ctx.connected.fetch_sub(1, Ordering::AcqRel);
        }
    }

    async fn run(
        &mut self,
        mut initial: Option<(Assignment, F::Stream, Option<u64>)>,
    ) -> WorkerExit {
        let ctx = self.ctx.clone();
        let mut current: Option<Assignment> = initial.as_ref().map(|(a, _, _)| *a);
        if let Some(a) = current {
            ctx.table.set_iface(a.seg, self.id, self.iface_id.clone());
        }
        let mut cursor = current.map_or(0, |a| a.cursor);
        let mut backoff = Backoff::default();
        let mut failures = 0u32;
        let mut refresh: Option<CancellationToken> = None;

        loop {
            if ctx.stop.is_cancelled() {
                self.release(current, false);
                return WorkerExit::Stopped;
            }
            if self.iface_cancel.is_cancelled() {
                Self::reset_if_unresumable(&ctx, current, &mut cursor).await;
                self.release(current, false);
                return WorkerExit::NetworkChanged;
            }
            let a = match current {
                Some(a) => a,
                None => {
                    if self.ever_acquired && ctx.try_retire_on_iface(self.iface_id.as_deref()) {
                        return WorkerExit::Retired;
                    }
                    match ctx
                        .table
                        .acquire(self.id, self.allow_race && !any_limited(&ctx.limiters))
                    {
                        Some((a, kind)) => {
                            self.ever_acquired = true;
                            ctx.table.set_iface(a.seg, self.id, self.iface_id.clone());
                            match kind {
                                AcquireKind::Unowned => {}
                                AcquireKind::Split { at, end } => {
                                    ctx.job.emit(DownloadEvent::SegmentSplit {
                                        at,
                                        end,
                                        race: false,
                                    })
                                }
                                AcquireKind::Race { end } => {
                                    ctx.job.emit(DownloadEvent::SegmentSplit {
                                        at: a.cursor,
                                        end,
                                        race: true,
                                    })
                                }
                            }
                            current = Some(a);
                            cursor = a.cursor;
                            a
                        }
                        None => return WorkerExit::Idle,
                    }
                }
            };

            let refresh_tok = match refresh {
                Some(ref tok) if !tok.is_cancelled() => tok.clone(),
                _ => {
                    let tok = ctx.register_worker_perf(self.id, self.iface_id.as_deref(), a.seg);
                    refresh = Some(tok.clone());
                    tok
                }
            };

            // Open a stream (or take over the probe's).
            let (stream, req_end) = match initial.take() {
                Some((_, s, re)) => (s, re),
                None => {
                    let end = ctx.table.end_of(a.seg);
                    if cursor >= end {
                        current = None;
                        continue;
                    }
                    let req_end = if end == UNKNOWN_END {
                        None
                    } else if self.fetcher.bounded()
                        && !a.race
                        && !ctx.few_requests.load(Ordering::Relaxed)
                    {
                        Some(end.min(cursor.saturating_add(self.request_size)))
                    } else {
                        Some(end)
                    };
                    if !a.race {
                        ctx.table
                            .set_request_end(a.seg, self.id, req_end.unwrap_or(0));
                    }
                    let mut refresh_triggered = false;
                    let opened = tokio::select! {
                        r = self.fetcher.open(cursor, req_end) => Some(r),
                        _ = refresh_tok.cancelled() => {
                            refresh_triggered = true;
                            None
                        }
                        _ = ctx.stop.cancelled() => {
                            self.release(current, false);
                            return WorkerExit::Stopped;
                        }
                        _ = self.iface_cancel.cancelled() => {
                            Self::reset_if_unresumable(&ctx, current, &mut cursor).await;
                            self.release(current, false);
                            return WorkerExit::NetworkChanged;
                        }
                    };
                    if refresh_triggered {
                        refresh = None;
                        continue;
                    }
                    match opened.expect("opened result present when not refreshed") {
                        Ok(s) => (s, req_end),
                        Err(e) => {
                            match self
                                .on_failure(e, a, &mut cursor, &mut failures, &mut backoff)
                                .await
                            {
                                Some(exit) => return exit,
                                None => continue,
                            }
                        }
                    }
                }
            };
            self.set_connected(true);
            // The server may have promised less than we asked for.
            let req_end = match (req_end, stream.range_end()) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (a, _) => a,
            };
            let generation = ctx.source_generation.load(Ordering::Acquire);
            match self
                .pump(stream, a, &mut cursor, req_end, generation, &refresh_tok)
                .await
            {
                Ok(Pump::SegmentDone) => current = None,
                Ok(Pump::RangeDone) => {
                    // Between requests is a good moment to retire or rebalance (the segment goes
                    // back to the pool and is taken over cleanly by another worker).
                    if !a.race && ctx.try_retire_on_iface(self.iface_id.as_deref()) {
                        self.release(current, false);
                        return WorkerExit::Retired;
                    }
                }
                Ok(Pump::Reopen) => {}
                Ok(Pump::Stopped) => {
                    self.release(current, false);
                    return WorkerExit::Stopped;
                }
                Ok(Pump::NetworkChanged) => {
                    Self::reset_if_unresumable(&ctx, current, &mut cursor).await;
                    self.release(current, false);
                    return WorkerExit::NetworkChanged;
                }
                Err(e) => {
                    if let Some(exit) = self
                        .on_failure(e, a, &mut cursor, &mut failures, &mut backoff)
                        .await
                    {
                        return exit;
                    }
                }
            }
        }
    }

    fn release(&self, current: Option<Assignment>, failed: bool) {
        if let Some(a) = current {
            self.ctx.table.release(a.seg, self.id, failed);
        }
    }

    async fn reset_if_unresumable(ctx: &SegCtx, current: Option<Assignment>, cursor: &mut u64) {
        if current.is_some()
            && !ctx.table_resumable()
            && (*cursor > 0 || ctx.table.downloaded() > 0)
        {
            let _ = ctx.writer.flush(false).await;
            ctx.table.reset_single();
            *cursor = 0;
        }
    }

    /// Handles a failed open/read. Returns `Some(exit)` when the worker must end.
    async fn on_failure(
        &mut self,
        e: FetchError,
        a: Assignment,
        cursor: &mut u64,
        failures: &mut u32,
        backoff: &mut Backoff,
    ) -> Option<WorkerExit> {
        let ctx = self.ctx.clone();
        if self.iface_cancel.is_cancelled() {
            Self::reset_if_unresumable(&ctx, Some(a), cursor).await;
            self.release(Some(a), false);
            return Some(WorkerExit::NetworkChanged);
        }
        if matches!(e.error, EngineError::Http { status: 429 | 503 }) {
            ctx.few_requests.store(true, Ordering::Relaxed);
        }
        if self.iface_id.is_some() && ctx.has_other_healthy.load(Ordering::Acquire) {
            let per_ip_blocked = matches!(e.error, EngineError::LinkExpired);
            if per_ip_blocked || (e.kind != FailKind::Refused && e.error.is_transient()) {
                // Allow one fast same-interface retry if this stream already delivered data
                // (e.g. a normal HTTP keep-alive reset) before failing over to another adapter.
                if !per_ip_blocked && self.progressed && ctx.max_retries > 0 && ctx.table_resumable() {
                    self.set_connected(false);
                    self.progressed = false;
                    self.reported_healthy = false;
                    return None;
                }
                self.set_connected(false);
                Self::reset_if_unresumable(&ctx, Some(a), cursor).await;
                self.release(Some(a), false);
                return Some(WorkerExit::InterfaceError(e.error));
            }
        }
        match e.kind {
            FailKind::Fatal => {
                self.release(Some(a), false);
                return Some(WorkerExit::Fatal(e.error));
            }
            FailKind::Refused | FailKind::MaybeRefused => {
                let others = ctx
                    .connected
                    .load(Ordering::Acquire)
                    .saturating_sub(usize::from(self.connected));
                // A reset/refusal is only a limit signal for a connection that never worked and
                // failed twice in a row; dropped connections are ordinary transient errors.
                let limit_signal = match e.kind {
                    FailKind::Refused => true,
                    _ => {
                        self.early_failures += 1;
                        !self.ever_streamed && self.early_failures >= 2
                    }
                };
                if limit_signal && others > 0 {
                    self.set_connected(false);
                    Self::reset_if_unresumable(&ctx, Some(a), cursor).await;
                    self.release(Some(a), false);
                    return Some(WorkerExit::Refused {
                        retry_after: e.retry_after,
                    });
                }
                // The only connection was refused: a plain failure (fatal unless transient).
                if !e.error.is_transient() {
                    self.release(Some(a), false);
                    return Some(WorkerExit::Fatal(e.error));
                }
            }
            _ => {}
        }
        self.set_connected(false);
        self.reported_healthy = false;
        // After progress, the first retry is immediate (a dropped connection is simply
        // re-opened); only consecutive failures without progress back off.
        let immediate = self.progressed;
        if self.progressed {
            *failures = 0;
            backoff.reset();
            self.progressed = false;
        }
        *failures += 1;
        if *failures > ctx.max_retries {
            Self::reset_if_unresumable(&ctx, Some(a), cursor).await;
            self.release(Some(a), true);
            return Some(WorkerExit::GaveUp(e.error));
        }
        // A non-resumable stream can only restart from zero.
        if !ctx.table_resumable() && *cursor > 0 {
            if let Err(err) = ctx.writer.flush(false).await {
                return Some(WorkerExit::Fatal(err));
            }
            ctx.table.reset_single();
            *cursor = 0;
            ctx.job.emit(DownloadEvent::Restarted {
                reason: format!("{} (server does not support resuming)", e.error),
            });
        }
        let delay = match e.retry_after {
            Some(d) => d.min(MAX_RETRY_AFTER),
            None if immediate => Duration::ZERO,
            None => backoff.next_delay(),
        };
        ctx.job.emit(DownloadEvent::Retrying {
            reason: e.error.to_string(),
            attempt: *failures,
            delay,
        });
        tracing::debug!(worker = self.id, attempt = *failures, ?delay, error = %e.error, "retrying");
        ctx.table.set_retrying(a.seg, true);
        let stopped = tokio::select! {
            _ = tokio::time::sleep(delay) => None,
            _ = ctx.stop.cancelled() => Some(WorkerExit::Stopped),
            _ = self.iface_cancel.cancelled() => Some(WorkerExit::NetworkChanged),
        };
        ctx.table.set_retrying(a.seg, false);
        if let Some(exit) = stopped {
            self.release(Some(a), false);
            return Some(exit);
        }
        None
    }

    async fn pump(
        &mut self,
        mut stream: F::Stream,
        a: Assignment,
        cursor: &mut u64,
        req_end: Option<u64>,
        generation: u64,
        refresh: &CancellationToken,
    ) -> Result<Pump, FetchError> {
        let ctx = self.ctx.clone();
        let started = Instant::now();
        let start_cursor = *cursor;
        loop {
            let first_byte_pending = *cursor == start_cursor && ctx.table.downloaded() > 0;
            let step_timeout = if first_byte_pending {
                ctx.read_timeout.min(Duration::from_secs(5))
            } else {
                ctx.read_timeout
            };
            let next = tokio::select! {
                biased;
                _ = ctx.stop.cancelled() => return Ok(Pump::Stopped),
                _ = self.iface_cancel.cancelled() => return Ok(Pump::NetworkChanged),
                _ = refresh.cancelled() => return Ok(Pump::Reopen),
                r = tokio::time::timeout(step_timeout, stream.next_chunk()) => r,
            };
            let chunk = match next {
                Err(_) => return Err(FetchError::transient(EngineError::Timeout)),
                Ok(Err(e)) => return Err(e),
                Ok(Ok(Some(c))) => c,
                Ok(Ok(None)) => {
                    return match req_end {
                        None => {
                            ctx.table.complete_unknown(a.seg);
                            Ok(Pump::SegmentDone)
                        }
                        Some(re) if *cursor >= re => {
                            self.tune_request_size(*cursor - start_cursor, started.elapsed());
                            if *cursor >= ctx.table.end_of(a.seg) {
                                Ok(Pump::SegmentDone)
                            } else {
                                Ok(Pump::RangeDone)
                            }
                        }
                        Some(_) => Err(FetchError::transient(EngineError::network(
                            "connection closed before the requested range was complete",
                        ))),
                    };
                }
            };
            if chunk.is_empty() {
                continue;
            }
            if ctx.source_generation.load(Ordering::Acquire) != generation {
                return Ok(Pump::Reopen);
            }
            let len = chunk.len() as u64;
            tokio::select! {
                biased;
                _ = ctx.stop.cancelled() => return Ok(Pump::Stopped),
                _ = self.iface_cancel.cancelled() => return Ok(Pump::NetworkChanged),
                _ = acquire_all(&ctx.limiters, len) => {}
            }
            ctx.set_worker_write_wait(self.id, true);
            let permit_res = tokio::select! {
                biased;
                _ = ctx.stop.cancelled() => {
                    ctx.set_worker_write_wait(self.id, false);
                    return Ok(Pump::Stopped);
                }
                _ = self.iface_cancel.cancelled() => {
                    ctx.set_worker_write_wait(self.id, false);
                    return Ok(Pump::NetworkChanged);
                }
                p = ctx.writer.reserve(chunk.len()) => p,
            };
            ctx.set_worker_write_wait(self.id, false);
            let permit = permit_res.map_err(FetchError::fatal)?;
            // No await between accounting and submitting: the table never claims bytes that
            // were not handed to the writer.
            let adv = ctx.table.advance(a.seg, self.id, *cursor, len);
            if adv.accept > 0 {
                ctx.writer
                    .submit(
                        self.id,
                        a.seg,
                        *cursor,
                        chunk.slice(..adv.accept as usize),
                        permit,
                    )
                    .map_err(FetchError::fatal)?;
                *cursor += adv.accept;
            }
            if adv.progressed > 0 {
                self.progressed = true;
                self.ever_streamed = true;
                self.early_failures = 0;
                if !self.reported_healthy
                    && let Some(ref id) = self.iface_id
                {
                    self.reported_healthy = true;
                    ctx.mark_iface_progressed(id);
                }
                ctx.note_worker_bytes(self.id, a.seg, adv.progressed);
                ctx.job
                    .record_iface_bytes(self.iface_id.as_deref(), adv.progressed);
            }
            if adv.stop {
                if self.fetcher.bounded() && req_end.is_some_and(|re| *cursor >= re) {
                    // Read the end of the response so the connection goes back to the pool.
                    let _ =
                        tokio::time::timeout(Duration::from_millis(500), stream.next_chunk()).await;
                    self.tune_request_size(*cursor - start_cursor, started.elapsed());
                }
                return Ok(Pump::SegmentDone);
            }
        }
    }

    /// Sizes the next bounded request to ~2 s of transfer at the measured speed.
    fn tune_request_size(&mut self, bytes: u64, elapsed: Duration) {
        let secs = elapsed.as_secs_f64();
        if secs <= 0.0 || bytes == 0 {
            return;
        }
        let target = (bytes as f64 / secs * REQUEST_SECONDS) as u64;
        self.request_size = target.clamp(self.ctx.min_request, self.ctx.max_request);
    }
}

impl SegCtx {
    fn table_resumable(&self) -> bool {
        self.job.meta().resumable
    }
}
