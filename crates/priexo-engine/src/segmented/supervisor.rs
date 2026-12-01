//! The supervisor: spawns and ramps up workers, reacts to server connection limits, applies
//! live commands and decides when the transfer is complete, stopped or failed.

use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use tokio::sync::mpsc::UnboundedReceiver;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use url::Url;

use super::net_pool::{NetScheduler, SpawnChoice, WorkerErrorAction};
use super::table::WorkerId;
use super::worker::run_worker;
use super::{FetcherFactory, InitialStream, RangeFetcher, SegCtx, WorkerExit};
use crate::error::EngineError;
use crate::job::{Command, StopReason};
use crate::limiter::any_limited;
use crate::network::NetworkMonitor;
use crate::progress::DownloadEvent;

/// Supervisor tick (speed meters, ramp-up, limit probing).
const TICK: Duration = Duration::from_millis(250);
/// After a worker gave up, wait this long before spawning replacements.
const GIVE_UP_HOLD: Duration = Duration::from_secs(10);
/// First delay before trying one more connection after a server limit was detected.
const PROBE_UP_FIRST: Duration = Duration::from_secs(20);
/// Probe delay after the server asked us to slow down (`Retry-After`): request-rate limited
/// servers count every extra request, so stay at the working connection count for long.
const RATE_LIMITED_PROBE: Duration = Duration::from_secs(300);
/// Maximum delay between limit probes.
const PROBE_UP_MAX: Duration = Duration::from_secs(300);

/// How the transfer phase ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Outcome {
    Completed,
    Stopped(StopReason),
}

/// Protocol hook for `change_url`.
pub(crate) trait UrlChanger: Send + Sync {
    fn change_url(
        &self,
        url: Url,
    ) -> Pin<Box<dyn Future<Output = Result<(), EngineError>> + Send + '_>>;
}

/// Connection-count and multi-network parameters.
pub(crate) struct Params {
    /// Connections requested by the user.
    pub requested: usize,
    /// Connections started immediately (ramp-up start).
    pub initial: usize,
    /// Engine cap.
    pub cap: usize,
    /// Optional multi-network monitor (None for FTP/legacy callers).
    pub network: Option<Arc<NetworkMonitor>>,
    /// Interface used for Worker 0's probe stream, if known.
    pub first_iface: Option<String>,
    /// True when the destination host is loopback (tests/localhost never pause for NIC links).
    pub is_loopback: bool,
    /// Optional subset of allowed network interface IDs (`None` = use all active interfaces).
    pub allowed_ifaces: Option<Vec<String>>,
}

type WorkerJoin = (WorkerId, Option<String>, WorkerExit);

fn cancel_for_iface(
    cancels: &mut HashMap<String, CancellationToken>,
    stop: &CancellationToken,
    iface_id: Option<&str>,
) -> CancellationToken {
    let Some(id) = iface_id else {
        return stop.child_token();
    };
    cancels
        .entry(id.to_string())
        .or_insert_with(|| stop.child_token())
        .clone()
}

#[allow(clippy::too_many_arguments)]
fn spawn_worker<F: RangeFetcher>(
    workers: &mut JoinSet<WorkerJoin>,
    ctx: &Arc<SegCtx>,
    next_id: &mut WorkerId,
    fetcher: F,
    initial: Option<InitialStream<F::Stream>>,
    iface_id: Option<String>,
    generation: u64,
    iface_cancel: CancellationToken,
    pool: &mut Option<NetScheduler>,
) {
    let id = *next_id;
    *next_id += 1;
    let worker_iface = iface_id.clone();
    if let Some(p) = pool.as_mut() {
        p.register_worker(id, iface_id.clone(), generation);
    }
    ctx.active_workers.fetch_add(1, Ordering::AcqRel);
    let ctx_clone = ctx.clone();
    let allow_race = ctx.race;
    workers.spawn(async move {
        let exit = run_worker(
            ctx_clone,
            id,
            fetcher,
            initial,
            allow_race,
            iface_cancel,
            worker_iface,
        )
        .await;
        (id, iface_id, exit)
    });
}

fn sync_job_ifaces(
    ctx: &SegCtx,
    network: &Option<Arc<NetworkMonitor>>,
    pool: &Option<NetScheduler>,
    now: Instant,
) {
    if let (Some(mon), Some(p)) = (network.as_ref(), pool.as_ref()) {
        ctx.job.sync_ifaces(
            now,
            &mon.snapshot(),
            &p.iface_worker_state(),
            p.allowed_list().as_deref(),
        );
    }
}

fn sync_health_flag(ctx: &SegCtx, pool: &Option<NetScheduler>) {
    let multi = pool
        .as_ref()
        .is_some_and(|p| p.healthy_count() >= 2);
    ctx.has_other_healthy.store(multi, Ordering::Release);
}

/// The first worker's fetcher together with the probe's open stream.
pub(crate) type FirstWorker<FF> = Option<(
    <FF as FetcherFactory>::Fetcher,
    InitialStream<<<FF as FetcherFactory>::Fetcher as RangeFetcher>::Stream>,
)>;

/// Runs the transfer phase until every byte is received, the job is stopped, or it fails.
pub(crate) async fn supervise<FF: FetcherFactory>(
    ctx: Arc<SegCtx>,
    factory: Arc<FF>,
    first: FirstWorker<FF>,
    cmd_rx: &mut UnboundedReceiver<Command>,
    changer: Option<&dyn UrlChanger>,
    params: Params,
) -> Result<Outcome, EngineError> {
    let mut workers: JoinSet<WorkerJoin> = JoinSet::new();
    let mut next_id: WorkerId = 0;
    let mut requested = params.requested.clamp(1, params.cap);
    let mut auto_scale = ctx.auto_connections;
    let mut learned = ctx.host_limits.limit(&ctx.host);
    let mut hold_until: Option<Instant> = None;
    let mut probe_backoff = PROBE_UP_FIRST;
    let mut probe_up_at = learned.map(|_| Instant::now() + probe_backoff);
    let mut last_error: Option<EngineError> = None;
    let mut fatal: Option<EngineError> = None;
    let mut done = false;

    let mut net_rx = params.network.as_ref().map(|m| m.subscribe());
    let mut pool = params.network.as_ref().map(|mon| {
        let snap = mon.snapshot();
        NetScheduler::new_filtered(&snap, mon, params.is_loopback, params.allowed_ifaces.clone())
    });
    if auto_scale {
        let healthy_slots = pool.as_ref().map_or(1, |p| p.healthy_count().max(1));
        requested = requested.max((8 * healthy_slots).min(params.cap));
    }
    let mut ramp = if auto_scale {
        requested
    } else {
        params.initial.clamp(1, requested)
    };
    let mut last_scale_up = Instant::now();
    let mut iface_cancels: HashMap<String, CancellationToken> = HashMap::new();
    let mut pending_joins: VecDeque<String> = VecDeque::new();
    let mut offline_wait = false;

    sync_health_flag(&ctx, &pool);
    sync_job_ifaces(&ctx, &params.network, &pool, Instant::now());

    if let Some((fetcher, initial)) = first {
        let first_iface = params.first_iface.clone();
        let first_gen = match (&pool, &first_iface) {
            (Some(p), Some(id)) => p.generation_for(id),
            _ => 0,
        };
        let cancel = cancel_for_iface(&mut iface_cancels, &ctx.stop, first_iface.as_deref());
        spawn_worker(
            &mut workers,
            &ctx,
            &mut next_id,
            fetcher,
            Some(initial),
            first_iface,
            first_gen,
            cancel,
            &mut pool,
        );
    }

    let mut tick = tokio::time::interval(TICK);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        if let Some(p) = pool.as_mut() {
            for id in ctx.drain_progressed_ifaces() {
                p.mark_healthy(&id);
            }
        }
        sync_health_flag(&ctx, &pool);
        let cap = requested.min(learned.unwrap_or(usize::MAX)).max(1);
        ctx.target.store(cap, Ordering::Release);
        // Ramp-up: the first `initial` connections start immediately; as soon as they all
        // deliver data the remaining ones are opened at once.
        if ramp < cap
            && ctx.connected.load(Ordering::Acquire)
                >= ramp.min(ctx.active_workers.load(Ordering::Acquire)).max(1)
        {
            ramp = cap;
        }

        if !done && ctx.table.all_done() {
            done = true;
            ctx.stop.cancel();
        }
        let stopping = ctx.stop.is_cancelled();
        let race_allowed = ctx.race && !any_limited(&ctx.limiters);

        if !stopping && hold_until.is_none_or(|t| Instant::now() >= t) {
            hold_until = None;
            // Immediately spin up one worker on each newly joined interface (up to engine cap
            // and learned server limit) so added links contribute via segment work-stealing at once.
            while let Some(new_iface) = pending_joins.pop_front() {
                if auto_scale {
                    let healthy_slots = pool.as_ref().map_or(1, |p| p.healthy_count().max(1));
                    requested = requested.max((8 * healthy_slots).min(params.cap));
                    ramp = ramp.max(requested);
                }
                let limit_ok = learned.is_none_or(|l| workers.len() < l);
                if requested > 1
                    && workers.len() < params.cap
                    && limit_ok
                    && ctx.table.has_work(race_allowed)
                    && let Some(ref p) = pool
                {
                    let generation = p.generation_for(&new_iface);
                    if generation != 0 {
                        let cancel =
                            cancel_for_iface(&mut iface_cancels, &ctx.stop, Some(&new_iface));
                        let fetcher =
                            factory.create_for_interface(next_id, Some(new_iface.clone()));
                        spawn_worker(
                            &mut workers,
                            &ctx,
                            &mut next_id,
                            fetcher,
                            None,
                            Some(new_iface),
                            generation,
                            cancel,
                            &mut pool,
                        );
                    }
                }
            }

            while ctx.active_workers.load(Ordering::Acquire) < ramp.min(cap)
                && ctx.table.has_work(race_allowed)
            {
                let choice = match pool.as_ref() {
                    Some(p) => p.pick_next(Instant::now()),
                    None => SpawnChoice::Unbound,
                };
                match choice {
                    SpawnChoice::Bound {
                        iface_id,
                        generation,
                    } => {
                        offline_wait = false;
                        let cancel =
                            cancel_for_iface(&mut iface_cancels, &ctx.stop, Some(&iface_id));
                        let fetcher =
                            factory.create_for_interface(next_id, Some(iface_id.clone()));
                        spawn_worker(
                            &mut workers,
                            &ctx,
                            &mut next_id,
                            fetcher,
                            None,
                            Some(iface_id),
                            generation,
                            cancel,
                            &mut pool,
                        );
                    }
                    SpawnChoice::Unbound => {
                        offline_wait = false;
                        let cancel = ctx.stop.child_token();
                        let fetcher = factory.create(next_id);
                        spawn_worker(
                            &mut workers,
                            &ctx,
                            &mut next_id,
                            fetcher,
                            None,
                            None,
                            0,
                            cancel,
                            &mut pool,
                        );
                    }
                    SpawnChoice::WaitCooldown(until) => {
                        hold_until = Some(until);
                        break;
                    }
                    SpawnChoice::WaitOffline => {
                        offline_wait = true;
                        break;
                    }
                }
            }

            // If another interface is healthy and active, still allow 1 probe worker when a
            // degraded interface's cooldown expires so recovered links rejoin mid-download.
            if let Some(ref p) = pool
                && requested > 1
                && workers.len() <= params.cap
                && learned.is_none_or(|l| workers.len() < l)
                && ctx.table.has_work(race_allowed)
                && let Some((probe_iface, generation)) = p.pick_due_probe(Instant::now())
            {
                let cancel = cancel_for_iface(&mut iface_cancels, &ctx.stop, Some(&probe_iface));
                let fetcher = factory.create_for_interface(next_id, Some(probe_iface.clone()));
                spawn_worker(
                    &mut workers,
                    &ctx,
                    &mut next_id,
                    fetcher,
                    None,
                    Some(probe_iface),
                    generation,
                    cancel,
                    &mut pool,
                );
            }
        }
        if workers.is_empty() {
            if let Some(e) = fatal {
                return Err(e);
            }
            if done {
                return Ok(Outcome::Completed);
            }
            if stopping {
                return Ok(Outcome::Stopped(
                    ctx.job.stop_reason().unwrap_or(StopReason::Pause),
                ));
            }
            if !offline_wait && hold_until.is_none() {
                // Nothing running, nothing could be spawned, data missing: give up.
                return Err(last_error
                    .unwrap_or_else(|| EngineError::internal("no worker could make progress")));
            }
        }

        let probe_wake_at = pool.as_ref().and_then(|p| p.next_probe_at());
        ctx.set_yield_iface(if !stopping && ctx.table.has_work(race_allowed) {
            pool.as_ref().and_then(|p| p.overloaded_iface())
        } else {
            None
        });
        let timer_at = match (hold_until, probe_wake_at) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };

        tokio::select! {
            Some(joined) = workers.join_next() => {
                let (wid, _, exit) = joined.unwrap_or_else(|e| {
                    (u32::MAX, None, WorkerExit::Fatal(EngineError::internal(format!("worker panicked: {e}"))))
                });
                let succeeded = matches!(exit, WorkerExit::Idle | WorkerExit::Retired | WorkerExit::Stopped);
                match exit {
                    WorkerExit::Idle | WorkerExit::Retired | WorkerExit::Stopped => {}
                    WorkerExit::NetworkChanged => {
                        hold_until = None;
                    }
                    WorkerExit::InterfaceError(e) => {
                        let action = pool
                            .as_mut()
                            .map(|p| p.classify_error(wid, e.is_transient(), Instant::now()))
                            .unwrap_or(WorkerErrorAction::GlobalRetry);
                        sync_health_flag(&ctx, &pool);
                        match action {
                            WorkerErrorAction::NetworkChangedReclaim
                            | WorkerErrorAction::ReclaimAndFailover => {
                                last_error = Some(e);
                            }
                            WorkerErrorAction::OfflineWait => {
                                last_error = Some(e);
                                offline_wait = true;
                            }
                            WorkerErrorAction::GlobalRetry => {
                                tracing::warn!(error = %e, "connection gave up");
                                last_error = Some(e);
                                hold_until = Some(Instant::now() + GIVE_UP_HOLD);
                            }
                            WorkerErrorAction::PropagateFatal => {
                                if fatal.is_none() {
                                    fatal = Some(e);
                                }
                                ctx.stop.cancel();
                            }
                        }
                    }
                    WorkerExit::Refused { retry_after } => {
                        let working = ctx.connected.load(Ordering::Acquire).max(1);
                        if working < cap {
                            learned = Some(working);
                            ctx.host_limits.record(&ctx.host, working);
                            ctx.job.emit(DownloadEvent::ServerLimitDetected { connections: working as u32 });
                            tracing::info!(host = %ctx.host, connections = working, "server connection limit detected");
                        }
                        // Rate limiting (Retry-After) punishes eager probing: back off longer.
                        if retry_after.is_some() {
                            probe_backoff = probe_backoff.max(RATE_LIMITED_PROBE);
                        }
                        let wait = retry_after.unwrap_or(Duration::ZERO).max(probe_backoff);
                        probe_up_at = Some(Instant::now() + wait);
                        probe_backoff = (probe_backoff * 2).min(PROBE_UP_MAX);
                    }
                    WorkerExit::GaveUp(e) => {
                        let action = pool
                            .as_mut()
                            .map(|p| p.classify_error(wid, e.is_transient(), Instant::now()))
                            .unwrap_or(WorkerErrorAction::GlobalRetry);
                        match action {
                            WorkerErrorAction::NetworkChangedReclaim
                            | WorkerErrorAction::ReclaimAndFailover => {
                                last_error = Some(e);
                            }
                            WorkerErrorAction::OfflineWait => {
                                last_error = Some(e);
                                offline_wait = true;
                            }
                            WorkerErrorAction::PropagateFatal => {
                                if fatal.is_none() {
                                    fatal = Some(e);
                                }
                                ctx.stop.cancel();
                            }
                            WorkerErrorAction::GlobalRetry => {
                                tracing::warn!(error = %e, "connection gave up");
                                last_error = Some(e);
                                hold_until = Some(Instant::now() + GIVE_UP_HOLD);
                                if workers.is_empty() && !ctx.table.all_done() && !offline_wait {
                                    return Err(last_error.take().expect("just set"));
                                }
                            }
                        }
                    }
                    WorkerExit::Fatal(e) => {
                        if fatal.is_none() {
                            fatal = Some(e);
                        }
                        ctx.stop.cancel();
                    }
                }
                if let Some(p) = pool.as_mut() {
                    p.finish_worker(wid, succeeded);
                }
            }
            changed = async {
                match net_rx.as_mut() {
                    Some(rx) => rx.changed().await.is_ok(),
                    None => std::future::pending::<bool>().await,
                }
            } => {
                if !changed {
                    net_rx = None;
                } else if let (Some(rx), Some(mon), Some(p)) =
                    (net_rx.as_ref(), params.network.as_ref(), pool.as_mut())
                {
                    let snap = rx.borrow().clone();
                    let sync = p.sync_snapshot(&snap, mon);
                    for id in sync.removed_or_changed {
                        if let Some(tok) = iface_cancels.remove(&id) {
                            tok.cancel();
                        }
                    }
                    if p.slot_count() > 0 {
                        offline_wait = false;
                        hold_until = None;
                    } else if !params.is_loopback {
                        offline_wait = true;
                    }
                    for id in sync.added_ifaces {
                        if !pending_joins.contains(&id) {
                            pending_joins.push_back(id);
                        }
                    }
                    sync_job_ifaces(&ctx, &params.network, &pool, Instant::now());
                }
            }
            _ = async {
                match timer_at {
                    Some(t) => tokio::time::sleep_until(t.into()).await,
                    None => std::future::pending::<()>().await,
                }
            } => {}
            _ = tick.tick() => {
                let now = Instant::now();
                if let Some(p) = pool.as_mut() {
                    for id in ctx.drain_progressed_ifaces() {
                        p.mark_healthy(&id);
                    }
                }
                sync_health_flag(&ctx, &pool);
                ctx.table.tick(now);
                ctx.check_crawling_workers(now);
                let active = ctx.active_workers.load(Ordering::Acquire);
                let connected = ctx.connected.load(Ordering::Acquire);
                if auto_scale && ctx.table.has_work(race_allowed) {
                    let healthy_slots = pool.as_ref().map_or(1, |p| p.healthy_count().max(1));
                    let max_target = (32 * healthy_slots).min(params.cap);
                    if requested > max_target {
                        requested = max_target;
                    }
                    if learned.is_none()
                        && !ctx.budget_congested()
                        && active > 0
                        && connected >= active
                        && requested < max_target
                        && now.saturating_duration_since(last_scale_up) >= Duration::from_millis(500)
                    {
                        requested = requested.saturating_mul(2).min(max_target);
                        ramp = ramp.max(requested);
                        last_scale_up = now;
                    }
                }
                let cap_now = requested.min(learned.unwrap_or(usize::MAX)).max(1);
                ctx.job.update_rates(ctx.table.downloaded(), ctx.table.total(), connected as u32, cap_now as u32);
                sync_job_ifaces(&ctx, &params.network, &pool, now);
                if let Some(e) = ctx.writer.error() {
                    if fatal.is_none() {
                        fatal = Some(e);
                    }
                    ctx.stop.cancel();
                }
                // Periodically try one more connection than the detected limit.
                if let (Some(l), Some(at)) = (learned, probe_up_at)
                    && now >= at
                    && l < requested
                {
                    learned = Some(l + 1);
                    ctx.host_limits.record(&ctx.host, l + 1);
                    probe_up_at = Some(now + probe_backoff);
                }
            }
            _ = ctx.connected_notify.notified() => {}
            Some(cmd) = cmd_rx.recv() => match cmd {
                Command::SetConnections(n) => {
                    auto_scale = false;
                    requested = usize::from(n).clamp(1, params.cap);
                    ramp = ramp.max(requested);
                    if learned.is_some_and(|l| l < requested) {
                        probe_up_at = Some(Instant::now());
                    }
                }
                Command::SetInterfaces(next) => {
                    if let (Some(mon), Some(p)) = (params.network.as_ref(), pool.as_mut()) {
                        let snap = mon.snapshot();
                        let sync = p.set_allowed(next, &snap, mon);
                        for id in sync.removed_or_changed {
                            if let Some(tok) = iface_cancels.remove(&id) {
                                tok.cancel();
                            }
                        }
                        if p.slot_count() > 0 {
                            offline_wait = false;
                            hold_until = None;
                        } else if !params.is_loopback {
                            offline_wait = true;
                        }
                        for id in sync.added_ifaces {
                            if !pending_joins.contains(&id) {
                                pending_joins.push_back(id);
                            }
                        }
                        sync_job_ifaces(&ctx, &params.network, &pool, Instant::now());
                    }
                }
                Command::ChangeUrl(url, reply) => {
                    let result = match changer {
                        Some(c) => tokio::select! {
                            r = c.change_url(url.clone()) => r,
                            _ = ctx.stop.cancelled() => Err(EngineError::Cancelled),
                        },
                        None => Err(EngineError::Unsupported { message: "changing the address of this download".into() }),
                    };
                    if result.is_ok() {
                        ctx.job.emit(DownloadEvent::UrlChanged { url });
                    }
                    let _ = reply.send(result);
                }
            },
        }
    }
}
