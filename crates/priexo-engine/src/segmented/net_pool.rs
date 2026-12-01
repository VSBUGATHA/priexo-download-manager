//! Per-interface worker pool, health tracking, and live adaptation for
//! multi-network segmented downloads.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::network::{NetworkMonitor, NetworkSnapshot};
use crate::segmented::WorkerId;

const MIN_PROBE_BACKOFF: Duration = Duration::from_secs(2);
const MAX_PROBE_BACKOFF: Duration = Duration::from_secs(30);

#[derive(Debug, Clone)]
pub(crate) struct NetSlot {
    pub id: String,
    pub generation: u64,
    pub active_workers: usize,
    pub degraded: bool,
    pub failed_streak: u32,
    pub transient_streak: u32,
    pub cooldown_until: Option<Instant>,
    pub probe_in_flight: bool,
}

/// Outcome of synchronizing [`NetScheduler`] with a fresh [`NetworkSnapshot`].
#[derive(Debug, Default)]
pub(crate) struct SyncOutcome {
    /// Interface IDs newly discovered and immediately healthy.
    pub added_ifaces: Vec<String>,
    /// Interface IDs removed or IP-changed since previous snapshot.
    pub removed_or_changed: Vec<String>,
}

/// Decision returned by [`NetScheduler::pick_next`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SpawnChoice {
    /// Bind the next worker to this specific interface and generation.
    Bound { iface_id: String, generation: u64 },
    /// No active external interfaces are usable for a loopback target; run unbound.
    Unbound,
    /// All active interfaces are degraded and cooling down until `Instant`.
    WaitCooldown(Instant),
    /// Zero active interfaces exist for a remote host; wait for OS network recovery.
    WaitOffline,
}

/// How the supervisor should handle a worker failure relative to interface health.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WorkerErrorAction {
    /// Worker belonged to a dropped or IP-changed interface: reclaim segment cleanly, no retry cost.
    NetworkChangedReclaim,
    /// Interface failed while another healthy interface exists: collapse this interface to
    /// 1 cooldown probe worker and reclaim segment without incrementing global retry count.
    ReclaimAndFailover,
    /// Host is non-loopback and zero OS interfaces remain: pause cleanly for offline recovery.
    OfflineWait,
    /// Only one interface or all interfaces failing identically: use normal retry/backoff budget.
    GlobalRetry,
    /// Non-retryable error (e.g. 404, auth failure, disk full, cancellation).
    PropagateFatal,
}

/// Coordinates worker assignment across multiple active network interfaces.
pub(crate) struct NetScheduler {
    slots: Vec<NetSlot>,
    workers: HashMap<WorkerId, (Option<String>, u64)>,
    is_loopback: bool,
    allowed: Option<HashSet<String>>,
}

impl NetScheduler {
    #[allow(dead_code)]
    pub fn new(snap: &NetworkSnapshot, mon: &Arc<NetworkMonitor>, is_loopback: bool) -> Self {
        Self::new_filtered(snap, mon, is_loopback, None)
    }

    pub fn new_filtered(
        snap: &NetworkSnapshot,
        mon: &Arc<NetworkMonitor>,
        is_loopback: bool,
        allowed: Option<Vec<String>>,
    ) -> Self {
        let allowed_set: Option<HashSet<String>> = allowed.map(|v| v.into_iter().collect());
        let slots = snap
            .interfaces
            .iter()
            .filter(|iface| allowed_set.as_ref().is_none_or(|s| s.contains(&iface.id)))
            .map(|iface| NetSlot {
                id: iface.id.clone(),
                generation: mon.interface_generation(&iface.id).max(1),
                active_workers: 0,
                degraded: false,
                failed_streak: 0,
                transient_streak: 0,
                cooldown_until: None,
                probe_in_flight: false,
            })
            .collect();
        Self {
            slots,
            workers: HashMap::new(),
            is_loopback,
            allowed: allowed_set,
        }
    }

    pub fn allowed_list(&self) -> Option<Vec<String>> {
        self.allowed.as_ref().map(|s| s.iter().cloned().collect())
    }

    pub fn set_allowed(
        &mut self,
        allowed: Option<Vec<String>>,
        snap: &NetworkSnapshot,
        mon: &Arc<NetworkMonitor>,
    ) -> SyncOutcome {
        self.allowed = allowed.map(|v| v.into_iter().collect());
        self.sync_snapshot(snap, mon)
    }

    pub fn iface_worker_state(&self) -> HashMap<String, (u32, bool)> {
        self.slots
            .iter()
            .map(|s| (s.id.clone(), (s.active_workers as u32, s.degraded)))
            .collect()
    }

    pub fn sync_snapshot(
        &mut self,
        snap: &NetworkSnapshot,
        mon: &Arc<NetworkMonitor>,
    ) -> SyncOutcome {
        let mut outcome = SyncOutcome::default();
        let mut old_by_id: HashMap<String, NetSlot> = self
            .slots
            .drain(..)
            .map(|s| (s.id.clone(), s))
            .collect();

        for iface in &snap.interfaces {
            if !self.allowed.as_ref().is_none_or(|s| s.contains(&iface.id)) {
                continue;
            }
            let cur_gen = mon.interface_generation(&iface.id).max(1);
            if let Some(mut slot) = old_by_id.remove(&iface.id) {
                if slot.generation != cur_gen {
                    outcome.removed_or_changed.push(iface.id.clone());
                    slot.generation = cur_gen;
                    slot.degraded = false;
                    slot.failed_streak = 0;
                    slot.transient_streak = 0;
                    slot.cooldown_until = None;
                    slot.probe_in_flight = false;
                }
                self.slots.push(slot);
            } else {
                outcome.added_ifaces.push(iface.id.clone());
                self.slots.push(NetSlot {
                    id: iface.id.clone(),
                    generation: cur_gen,
                    active_workers: 0,
                    degraded: false,
                    failed_streak: 0,
                    transient_streak: 0,
                    cooldown_until: None,
                    probe_in_flight: false,
                });
            }
        }

        for (gone_id, _) in old_by_id {
            outcome.removed_or_changed.push(gone_id);
        }
        outcome
    }

    pub fn slot_count(&self) -> usize {
        self.slots.len()
    }

    pub fn healthy_count(&self) -> usize {
        self.slots.iter().filter(|s| !s.degraded).count()
    }

    pub fn register_worker(
        &mut self,
        worker: WorkerId,
        iface_id: Option<String>,
        generation: u64,
    ) {
        if let Some(ref id) = iface_id
            && let Some(slot) = self.slots.iter_mut().find(|s| s.id == *id)
        {
            slot.active_workers = slot.active_workers.saturating_add(1);
            if slot.degraded {
                slot.probe_in_flight = true;
            }
        }
        self.workers.insert(worker, (iface_id, generation));
    }

    pub fn finish_worker(&mut self, worker: WorkerId, succeeded: bool) {
        let Some((iface_id, worker_gen)) = self.workers.remove(&worker) else {
            return;
        };
        let Some(id) = iface_id else {
            return;
        };
        if let Some(slot) = self.slots.iter_mut().find(|s| s.id == id) {
            slot.active_workers = slot.active_workers.saturating_sub(1);
            if slot.generation == worker_gen {
                slot.probe_in_flight = false;
                if succeeded {
                    slot.degraded = false;
                    slot.failed_streak = 0;
                    slot.transient_streak = 0;
                    slot.cooldown_until = None;
                }
            }
        }
    }

    /// Marks an interface healthy immediately when a live worker delivers bytes on it.
    pub fn mark_healthy(&mut self, iface_id: &str) {
        if let Some(slot) = self.slots.iter_mut().find(|s| s.id == iface_id) {
            slot.degraded = false;
            slot.failed_streak = 0;
            slot.transient_streak = 0;
            slot.cooldown_until = None;
            slot.probe_in_flight = false;
        }
    }

    /// Returns the ID of a healthy interface holding disproportionately many workers while another
    /// healthy interface is starved (`max > min + 1`), so an excess worker can rebalance cleanly.
    pub fn overloaded_iface(&self) -> Option<String> {
        let mut healthy = self.slots.iter().filter(|s| !s.degraded);
        let first = healthy.next()?;
        let mut min_w = first.active_workers;
        let mut max_slot = first;
        let mut count = 1usize;
        for s in healthy {
            count += 1;
            if s.active_workers < min_w {
                min_w = s.active_workers;
            }
            if s.active_workers > max_slot.active_workers {
                max_slot = s;
            }
        }
        if count >= 2 && max_slot.active_workers > min_w + 1 {
            Some(max_slot.id.clone())
        } else {
            None
        }
    }

    pub fn is_worker_stale(&self, worker: WorkerId) -> bool {
        let Some((Some(id), w_gen)) = self.workers.get(&worker) else {
            return false;
        };
        match self.slots.iter().find(|s| s.id == *id) {
            Some(slot) => slot.generation != *w_gen,
            None => true,
        }
    }

    pub fn has_other_healthy(&self, exclude_id: &str) -> bool {
        self.slots
            .iter()
            .any(|s| s.id != exclude_id && !s.degraded)
    }

    pub fn classify_error(
        &mut self,
        worker: WorkerId,
        retryable: bool,
        now: Instant,
    ) -> WorkerErrorAction {
        if self.is_worker_stale(worker) {
            return WorkerErrorAction::NetworkChangedReclaim;
        }
        let slot_id = self.workers.get(&worker).and_then(|(id, _)| id.clone());
        let other_healthy = slot_id
            .as_deref()
            .is_some_and(|id| self.has_other_healthy(id));
        if !retryable && !other_healthy {
            return WorkerErrorAction::PropagateFatal;
        }
        if self.slots.is_empty() {
            return if self.is_loopback {
                WorkerErrorAction::GlobalRetry
            } else {
                WorkerErrorAction::OfflineWait
            };
        }

        let Some(id) = slot_id else {
            return WorkerErrorAction::GlobalRetry;
        };

        if other_healthy {
            if let Some(slot) = self.slots.iter_mut().find(|s| s.id == id) {
                let other_active = slot.active_workers.saturating_sub(1);
                if retryable {
                    slot.transient_streak = slot.transient_streak.saturating_add(1);
                } else {
                    slot.transient_streak = 0;
                }
                // Degrade an adapter immediately on non-retryable per-IP failures (e.g. 403),
                // or when its lone worker failed / 3+ consecutive transient glitches occurred.
                if !retryable || other_active == 0 || slot.transient_streak >= 3 {
                    slot.degraded = true;
                    slot.failed_streak = slot
                        .failed_streak
                        .saturating_add(if retryable { 1 } else { 3 });
                    let shift = slot.failed_streak.saturating_sub(1).min(4);
                    let backoff = MIN_PROBE_BACKOFF
                        .saturating_mul(1u32 << shift)
                        .min(MAX_PROBE_BACKOFF);
                    slot.cooldown_until = Some(now + backoff);
                }
            }
            return WorkerErrorAction::ReclaimAndFailover;
        }

        WorkerErrorAction::GlobalRetry
    }

    pub fn pick_next(&self, now: Instant) -> SpawnChoice {
        if self.slots.is_empty() {
            return if self.is_loopback {
                SpawnChoice::Unbound
            } else {
                SpawnChoice::WaitOffline
            };
        }

        // Balance across all healthy interfaces by picking fewest active workers first.
        if let Some(best) = self
            .slots
            .iter()
            .filter(|s| !s.degraded)
            .min_by_key(|s| s.active_workers)
        {
            return SpawnChoice::Bound {
                iface_id: best.id.clone(),
                generation: best.generation,
            };
        }

        // All interfaces degraded: allow 1 probe per interface once its cooldown elapses.
        if let Some(probe) = self
            .slots
            .iter()
            .filter(|s| {
                !s.probe_in_flight
                    && s.active_workers == 0
                    && s.cooldown_until.is_none_or(|t| now >= t)
            })
            .min_by_key(|s| s.cooldown_until)
        {
            return SpawnChoice::Bound {
                iface_id: probe.id.clone(),
                generation: probe.generation,
            };
        }

        if let Some(next_wake) = self
            .slots
            .iter()
            .filter(|s| !s.probe_in_flight && s.active_workers == 0)
            .filter_map(|s| s.cooldown_until)
            .min()
        {
            SpawnChoice::WaitCooldown(next_wake)
        } else {
            SpawnChoice::WaitOffline
        }
    }

    /// Picks a ready interface if one exists (used to probe a newly joined or recovered link).
    pub fn generation_for(&self, iface_id: &str) -> u64 {
        self.slots
            .iter()
            .find(|s| s.id == iface_id)
            .map(|s| s.generation)
            .unwrap_or(0)
    }

    /// Returns the earliest cooldown expiry for any degraded idle interface (to schedule a background probe).
    pub fn next_probe_at(&self) -> Option<Instant> {
        self.slots
            .iter()
            .filter(|s| s.degraded && !s.probe_in_flight && s.active_workers == 0)
            .filter_map(|s| s.cooldown_until)
            .min()
    }

    /// Returns `(iface_id, generation)` for one degraded idle interface whose cooldown has expired.
    pub fn pick_due_probe(&self, now: Instant) -> Option<(String, u64)> {
        self.slots
            .iter()
            .filter(|s| {
                s.degraded
                    && !s.probe_in_flight
                    && s.active_workers == 0
                    && s.cooldown_until.is_none_or(|t| now >= t)
            })
            .min_by_key(|s| s.cooldown_until)
            .map(|s| (s.id.clone(), s.generation))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::network::{InterfaceKind, NetInterface};
    use std::net::Ipv4Addr;

    fn make_snap(ids: &[&str]) -> NetworkSnapshot {
        NetworkSnapshot {
            generation: 1,
            interfaces: ids
                .iter()
                .map(|id| NetInterface {
                    id: (*id).into(),
                    name: (*id).into(),
                    kind: InterfaceKind::Ethernet,
                    ipv4: vec![Ipv4Addr::new(10, 0, 0, 1)],
                    ipv6: vec![],
                    dns_servers: Vec::new(),
                    if_index_v4: 1,
                    if_index_v6: 0,
                    has_gateway: true,
                })
                .collect(),
        }
    }

    #[test]
    fn round_robin_balances_across_healthy_interfaces() {
        let mon = NetworkMonitor::new();
        let snap = make_snap(&["eth0", "wlan0"]);
        let mut pool = NetScheduler::new(&snap, &mon, false);

        for w in 0..4u32 {
            let SpawnChoice::Bound { iface_id, generation } = pool.pick_next(Instant::now()) else {
                panic!("expected bound");
            };
            pool.register_worker(w, Some(iface_id), generation);
        }
        assert_eq!(pool.slots[0].active_workers, 2);
        assert_eq!(pool.slots[1].active_workers, 2);
    }

    #[test]
    fn degraded_interface_collapses_while_other_is_healthy() {
        let mon = NetworkMonitor::new();
        let snap = make_snap(&["eth0", "wlan0"]);
        let mut pool = NetScheduler::new(&snap, &mon, false);
        let now = Instant::now();
        pool.register_worker(0, Some("eth0".into()), 1);
        pool.register_worker(1, Some("wlan0".into()), 1);

        let action = pool.classify_error(1, true, now);
        assert_eq!(action, WorkerErrorAction::ReclaimAndFailover);
        pool.finish_worker(1, false);
        assert!(pool.slots[1].degraded);

        let next = pool.pick_next(now);
        assert_eq!(
            next,
            SpawnChoice::Bound {
                iface_id: "eth0".into(),
                generation: 1
            }
        );
    }

    #[test]
    fn concurrent_sibling_workers_survive_single_transient_glitch_and_recover() {
        let mon = NetworkMonitor::new();
        let snap = make_snap(&["eth0", "wlan0"]);
        let mut pool = NetScheduler::new(&snap, &mon, false);
        let now = Instant::now();
        pool.register_worker(0, Some("eth0".into()), 1);
        pool.register_worker(1, Some("wlan0".into()), 1);
        pool.register_worker(2, Some("wlan0".into()), 1);

        // One stream on wlan0 fails while another stream on wlan0 is still active: stay healthy.
        let a1 = pool.classify_error(1, true, now);
        assert_eq!(a1, WorkerErrorAction::ReclaimAndFailover);
        pool.finish_worker(1, false);
        assert!(!pool.slots[1].degraded);

        // Once 3 consecutive transient errors hit wlan0, degrade it, then recover via mark_healthy.
        pool.register_worker(3, Some("wlan0".into()), 1);
        pool.register_worker(4, Some("wlan0".into()), 1);
        pool.classify_error(2, true, now);
        pool.finish_worker(2, false);
        assert!(!pool.slots[1].degraded);

        pool.classify_error(3, true, now);
        pool.finish_worker(3, false);
        assert!(pool.slots[1].degraded);

        pool.mark_healthy("wlan0");
        assert!(!pool.slots[1].degraded);
    }

    #[test]
    fn overloaded_iface_triggers_rebalance_when_starved_healthy_adapter_exists() {
        let mon = NetworkMonitor::new();
        let snap = make_snap(&["eth0", "wlan0"]);
        let mut pool = NetScheduler::new(&snap, &mon, false);
        pool.register_worker(0, Some("eth0".into()), 1);
        pool.register_worker(1, Some("eth0".into()), 1);
        pool.register_worker(2, Some("eth0".into()), 1);
        assert_eq!(pool.overloaded_iface().as_deref(), Some("eth0"));

        pool.register_worker(3, Some("wlan0".into()), 1);
        assert_eq!(pool.overloaded_iface().as_deref(), Some("eth0"));
        pool.register_worker(4, Some("wlan0".into()), 1);
        assert_eq!(pool.overloaded_iface(), None);
    }
}
