//! Multi-network interface discovery, monitoring, socket binding, and per-interface
//! TCP/SOCKS5h bridging.
//!
//! Each active network adapter (Ethernet, Wi-Fi, USB tethering, etc.) gets its own
//! isolated route selector and bound local TCP socket connector (using both local IP
//! binding and OS interface pinning such as `IP_UNICAST_IF` / `IPV6_UNICAST_IF` on
//! Windows, `SO_BINDTODEVICE` on Linux/Android, and `IP_BOUND_IF` on macOS/BSD).

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::pin::Pin;
use std::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::{TcpListener, TcpSocket, TcpStream};
use tokio::sync::watch;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use crate::speed::SpeedMeter;

/// Interval at which [`NetworkMonitor`] polls OS network interfaces for changes.
const MONITOR_POLL_INTERVAL: Duration = Duration::from_secs(1);

/// Happy Eyeballs stagger between route connection attempts on the same interface.
const HAPPY_EYEBALLS_STAGGER: Duration = Duration::from_millis(250);

/// Socket buffer size used by the local loopback SOCKS5h bridge.
const BRIDGE_COPY_BUF: usize = 256 * 1024;

/// Maximum wait for the local SOCKS5 greeting/header on a bridge socket.
const SOCKS5_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// Timeout and cache TTL for per-interface UDP DNS resolution.
const IFACE_DNS_TIMEOUT: Duration = Duration::from_millis(1200);
const IFACE_DNS_CACHE_TTL: Duration = Duration::from_secs(30);

/// Fast outgoing peer dial timeout (matches BitTorrent fast-failover behavior).
const BALANCER_PEER_CONNECT_TIMEOUT: Duration = Duration::from_secs(4);

/// Tracker / hostname failover connect timeout.
const BALANCER_HOST_CONNECT_TIMEOUT: Duration = Duration::from_secs(6);

/// Consecutive failed dials with zero active peers over 60s mark an interface degraded (like Plexo).
const UNREACHABLE_AFTER_DIALS: u32 = 8;
const UNREACHABLE_AFTER_AGE: Duration = Duration::from_secs(60);
/// Wait at least this long between failed single-probe dials on an already-degraded interface.
const UNREACHABLE_PROBE_COOLDOWN: Duration = Duration::from_secs(5);

const MONOTONIC_BASE_MS: u64 = 86_400_000;

fn monotonic_ms(now: Instant) -> u64 {
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    let base = *EPOCH.get_or_init(|| now);
    MONOTONIC_BASE_MS.saturating_add(now.saturating_duration_since(base).as_millis() as u64)
}

/// Transport medium of a local network interface.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum InterfaceKind {
    /// Wired Ethernet adapter.
    Ethernet,
    /// Wireless LAN / Wi-Fi adapter.
    Wifi,
    /// USB tethering, RNDIS, or mobile broadband adapter.
    Usb,
    /// Any other non-loopback active adapter.
    Other,
}

/// Public snapshot descriptor of one usable OS network adapter.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NetworkInterfaceInfo {
    /// Stable OS adapter identifier (GUID/LUID on Windows, interface name on Unix).
    pub id: String,
    /// Human-readable adapter name (e.g. `"Ethernet"`, `"Wi-Fi"`).
    pub name: String,
    /// Transport medium classification (`"ethernet"`, `"wifi"`, `"usb"`, or `"other"`).
    pub kind: String,
    /// Configured unicast IPv4 addresses.
    pub ipv4: Vec<String>,
    /// Configured unicast IPv6 addresses.
    pub ipv6: Vec<String>,
    /// Whether the adapter advertises a default gateway.
    pub has_gateway: bool,
}

impl From<&NetInterface> for NetworkInterfaceInfo {
    fn from(iface: &NetInterface) -> Self {
        Self {
            id: iface.id.clone(),
            name: iface.name.clone(),
            kind: iface.kind.to_string(),
            ipv4: iface.ipv4.iter().map(ToString::to_string).collect(),
            ipv6: iface.ipv6.iter().map(ToString::to_string).collect(),
            has_gateway: iface.has_gateway,
        }
    }
}

impl fmt::Display for InterfaceKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Ethernet => f.write_str("ethernet"),
            Self::Wifi => f.write_str("wifi"),
            Self::Usb => f.write_str("usb"),
            Self::Other => f.write_str("other"),
        }
    }
}

/// Snapshot description of one usable local network adapter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NetInterface {
    /// Stable OS adapter identifier (GUID/LUID on Windows, interface name on Unix).
    pub id: String,
    /// Human-readable adapter alias (e.g. `"Wi-Fi"`, `"Ethernet"`).
    pub name: String,
    /// Adapter medium classification.
    pub kind: InterfaceKind,
    /// Usable unicast IPv4 addresses on this adapter.
    pub ipv4: Vec<Ipv4Addr>,
    /// Usable unicast IPv6 addresses on this adapter.
    pub ipv6: Vec<Ipv6Addr>,
    /// Adapter-specific recursive DNS servers learned from the OS (empty on Unix/synthetic tests).
    pub dns_servers: Vec<IpAddr>,
    /// IPv4 interface index (`0` if unavailable or synthetic).
    pub if_index_v4: u32,
    /// IPv6 interface index (`0` if unavailable or synthetic).
    pub if_index_v6: u32,
    /// Whether this adapter currently advertises a default gateway.
    pub has_gateway: bool,
}

impl NetInterface {
    /// Deterministic fingerprint of addresses, indices, and gateway state used to detect IP/DHCP changes.
    pub fn signature(&self) -> String {
        let mut v4: Vec<String> = self.ipv4.iter().map(ToString::to_string).collect();
        v4.sort();
        let mut v6: Vec<String> = self.ipv6.iter().map(ToString::to_string).collect();
        v6.sort();
        format!(
            "v4=[{}];v6=[{}];idx4={};idx6={};gw={}",
            v4.join(","),
            v6.join(","),
            self.if_index_v4,
            self.if_index_v6,
            self.has_gateway
        )
    }

    /// Preferred single local IP address (IPv4 first, then IPv6).
    pub fn preferred_ip(&self) -> Option<IpAddr> {
        self.ipv4
            .first()
            .copied()
            .map(IpAddr::V4)
            .or_else(|| self.ipv6.first().copied().map(IpAddr::V6))
    }

    /// Returns `true` when every configured IP on this interface is a loopback address
    /// (used by synthetic multi-interface integration tests).
    pub fn is_loopback_override(&self) -> bool {
        let has_any = !self.ipv4.is_empty() || !self.ipv6.is_empty();
        has_any
            && self.ipv4.iter().all(|ip| ip.is_loopback())
            && self.ipv6.iter().all(|ip| ip.is_loopback())
    }
}

/// Immutable point-in-time list of active usable interfaces plus monotonic generation counter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NetworkSnapshot {
    /// Monotonic snapshot revision, incremented on every meaningful change.
    pub generation: u64,
    /// Sorted list of usable active interfaces.
    pub interfaces: Vec<NetInterface>,
}

/// Summary of differences between two [`NetworkSnapshot`] revisions.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct NetworkDiff {
    /// Newly appeared interface IDs.
    pub added: Vec<String>,
    /// Disappeared interface IDs.
    pub removed: Vec<String>,
    /// Existing interface IDs whose IP addresses, indices, or gateway status changed.
    pub ip_changed: Vec<String>,
}

impl NetworkDiff {
    pub fn is_empty(&self) -> bool {
        self.added.is_empty() && self.removed.is_empty() && self.ip_changed.is_empty()
    }
}

/// Compute interface additions, removals, and IP/route signature changes between `prev` and `next`.
pub(crate) fn diff_snapshots(prev: &[NetInterface], next: &[NetInterface]) -> NetworkDiff {
    let prev_map: HashMap<&str, String> = prev
        .iter()
        .map(|i| (i.id.as_str(), i.signature()))
        .collect();
    let next_map: HashMap<&str, String> = next
        .iter()
        .map(|i| (i.id.as_str(), i.signature()))
        .collect();

    let mut diff = NetworkDiff::default();
    for iface in next {
        match prev_map.get(iface.id.as_str()) {
            None => diff.added.push(iface.id.clone()),
            Some(old_sig) if *old_sig != iface.signature() => {
                diff.ip_changed.push(iface.id.clone())
            }
            _ => {}
        }
    }
    for iface in prev {
        if !next_map.contains_key(iface.id.as_str()) {
            diff.removed.push(iface.id.clone());
        }
    }
    diff
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct RouteCacheKey {
    pub iface_id: String,
    pub host: String,
    pub port: u16,
}

#[derive(Debug)]
pub(crate) struct RouteEntry {
    pub addr: SocketAddr,
    pub local: Option<IpAddr>,
}

struct BridgeHandle {
    generation: u64,
    signature: String,
    proxy_url: String,
    cancel: CancellationToken,
}

type DnsCache = Arc<Mutex<HashMap<(String, String), (Instant, Vec<IpAddr>)>>>;

/// Live network monitor and per-interface loopback SOCKS5h bridge manager shared by an `Engine`.
pub(crate) struct NetworkMonitor {
    tx: watch::Sender<NetworkSnapshot>,
    rx: watch::Receiver<NetworkSnapshot>,
    override_ifaces: Arc<RwLock<Option<Vec<NetInterface>>>>,
    route_cache: Arc<Mutex<HashMap<RouteCacheKey, RouteEntry>>>,
    dns_cache: DnsCache,
    bridges: Arc<tokio::sync::Mutex<HashMap<String, BridgeHandle>>>,
    if_generations: Arc<Mutex<HashMap<String, (u64, String)>>>,
    shutdown: CancellationToken,
    started: OnceLock<()>,
}

impl Drop for NetworkMonitor {
    fn drop(&mut self) {
        self.shutdown.cancel();
    }
}

impl NetworkMonitor {
    /// Creates a new monitor synchronously (safe to call outside a Tokio runtime).
    pub(crate) fn new() -> Arc<Self> {
        let initial = list_active_interfaces();
        let mut gens = HashMap::with_capacity(initial.len());
        for iface in &initial {
            gens.insert(iface.id.clone(), (1, iface.signature()));
        }
        let snapshot = NetworkSnapshot {
            generation: 1,
            interfaces: initial,
        };
        let (tx, rx) = watch::channel(snapshot);
        Arc::new(Self {
            tx,
            rx,
            override_ifaces: Arc::new(RwLock::new(None)),
            route_cache: Arc::new(Mutex::new(HashMap::new())),
            dns_cache: Arc::new(Mutex::new(HashMap::new())),
            bridges: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
            if_generations: Arc::new(Mutex::new(gens)),
            shutdown: CancellationToken::new(),
            started: OnceLock::new(),
        })
    }

    /// Lazily spawns the 1-second background polling loop on the current Tokio runtime.
    pub(crate) fn ensure_started(self: &Arc<Self>) {
        if self.started.get().is_some() {
            return;
        }
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        if self.started.set(()).is_ok() {
            let weak = Arc::downgrade(self);
            let shutdown = self.shutdown.clone();
            handle.spawn(async move {
                let mut tick = tokio::time::interval(MONITOR_POLL_INTERVAL);
                tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                tick.tick().await;
                loop {
                    tokio::select! {
                        _ = shutdown.cancelled() => break,
                        _ = tick.tick() => {
                            let Some(mon) = weak.upgrade() else { break; };
                            let forced = mon
                                .override_ifaces
                                .read()
                                .expect("override lock poisoned")
                                .clone();
                            let next = match forced {
                                Some(ifaces) => ifaces,
                                None => tokio::task::spawn_blocking(list_active_interfaces)
                                    .await
                                    .unwrap_or_default(),
                            };
                            mon.apply_snapshot(next).await;
                        }
                    }
                }
            });
        }
    }

    /// Returns the most recent interface snapshot.
    pub(crate) fn snapshot(&self) -> NetworkSnapshot {
        self.rx.borrow().clone()
    }

    /// Returns public descriptors of currently known active network adapters.
    pub(crate) fn interfaces_info(&self) -> Vec<NetworkInterfaceInfo> {
        self.rx
            .borrow()
            .interfaces
            .iter()
            .map(NetworkInterfaceInfo::from)
            .collect()
    }

    /// Subscribes to live [`NetworkSnapshot`] updates.
    pub(crate) fn subscribe(&self) -> watch::Receiver<NetworkSnapshot> {
        self.rx.clone()
    }

    /// Returns the current interface-specific generation number (bumped on add/IP change).
    pub(crate) fn interface_generation(&self, iface_id: &str) -> u64 {
        let gens = self.if_generations.lock().expect("gens lock poisoned");
        gens.get(iface_id).map(|(g, _)| *g).unwrap_or(0)
    }

    /// Immediately refreshes OS interfaces (or uses the test override if set).
    pub(crate) async fn refresh_now(self: &Arc<Self>) -> NetworkDiff {
        self.ensure_started();
        let forced = self
            .override_ifaces
            .read()
            .expect("override lock poisoned")
            .clone();
        let next = match forced {
            Some(ifaces) => ifaces,
            None => tokio::task::spawn_blocking(list_active_interfaces)
                .await
                .unwrap_or_default(),
        };
        self.apply_snapshot(next).await
    }

    /// Sets or clears synthetic test interfaces and immediately applies the updated snapshot.
    pub(crate) async fn set_test_interfaces(self: &Arc<Self>, ifaces: Option<Vec<NetInterface>>) {
        {
            let mut guard = self.override_ifaces.write().expect("override lock poisoned");
            *guard = ifaces;
        }
        let _ = self.refresh_now().await;
    }

    /// Returns a local `socks5h://127.0.0.1:<port>` proxy URL pinned to `iface`.
    ///
    /// Lazily starts the loopback relay if none exists for `(iface.id, current_generation)`.
    /// Returns the `(generation, proxy_url)` pair so callers know when to rebuild clients.
    pub(crate) async fn proxy_for_interface(
        self: &Arc<Self>,
        iface: &NetInterface,
    ) -> io::Result<(u64, String)> {
        self.ensure_started();
        let sig = iface.signature();
        let iface_gen = {
            let mut gens = self.if_generations.lock().expect("gens lock poisoned");
            match gens.get(&iface.id).cloned() {
                Some((g, old_sig)) if old_sig == sig => g,
                Some((g, _)) => {
                    let next_g = g.saturating_add(1);
                    gens.insert(iface.id.clone(), (next_g, sig.clone()));
                    next_g
                }
                None => {
                    gens.insert(iface.id.clone(), (1, sig.clone()));
                    1
                }
            }
        };

        let mut bridges = self.bridges.lock().await;
        if let Some(existing) = bridges.get(&iface.id)
            && existing.generation == iface_gen
            && existing.signature == sig
            && !existing.cancel.is_cancelled()
        {
            return Ok((iface_gen, existing.proxy_url.clone()));
        }

        if let Some(old) = bridges.remove(&iface.id) {
            old.cancel.cancel();
        }

        let cancel = self.shutdown.child_token();
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let port = listener.local_addr()?.port();
        let proxy_url = format!("socks5h://127.0.0.1:{port}");

        let iface_clone = iface.clone();
        let route_cache = Arc::clone(&self.route_cache);
        let dns_cache = Arc::clone(&self.dns_cache);
        let loop_cancel = cancel.clone();
        tokio::spawn(async move {
            run_socks5_bridge(listener, iface_clone, route_cache, dns_cache, loop_cancel).await;
        });

        bridges.insert(
            iface.id.clone(),
            BridgeHandle {
                generation: iface_gen,
                signature: sig,
                proxy_url: proxy_url.clone(),
                cancel,
            },
        );
        Ok((iface_gen, proxy_url))
    }

    async fn apply_snapshot(&self, next: Vec<NetInterface>) -> NetworkDiff {
        let prev = self.rx.borrow().interfaces.clone();
        let diff = diff_snapshots(&prev, &next);
        if diff.is_empty() {
            return diff;
        }

        let mut changed_ids: HashSet<String> = HashSet::new();
        {
            let mut gens = self.if_generations.lock().expect("gens lock poisoned");
            for id in &diff.removed {
                changed_ids.insert(id.clone());
                gens.remove(id);
            }
            for id in &diff.ip_changed {
                changed_ids.insert(id.clone());
            }
            for iface in &next {
                let sig = iface.signature();
                match gens.get(&iface.id).cloned() {
                    Some((g, old_sig)) if old_sig != sig => {
                        gens.insert(iface.id.clone(), (g.saturating_add(1), sig));
                    }
                    None => {
                        let next_g = 1;
                        gens.insert(iface.id.clone(), (next_g, sig));
                    }
                    _ => {}
                }
            }
        }

        if !changed_ids.is_empty() {
            {
                let mut bridges = self.bridges.lock().await;
                for id in &changed_ids {
                    if let Some(handle) = bridges.remove(id) {
                        handle.cancel.cancel();
                    }
                }
            }
            {
                let mut cache = self.route_cache.lock().expect("route cache lock poisoned");
                cache.retain(|k, _| !changed_ids.contains(&k.iface_id));
            }
            {
                let mut dns = self.dns_cache.lock().expect("dns cache lock poisoned");
                dns.retain(|(id, _), _| !changed_ids.contains(id));
            }
        }

        let current_gen = self.rx.borrow().generation;
        let _ = self.tx.send(NetworkSnapshot {
            generation: current_gen.saturating_add(1),
            interfaces: next,
        });
        diff
    }

    /// Starts a multi-interface local SOCKS5 balancer distributing outgoing TCP connections
    /// across enabled interfaces monitored by `self`.
    pub(crate) async fn start_socks_balancer(self: &Arc<Self>) -> io::Result<SocksBalancer> {
        self.ensure_started();
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let port = listener.local_addr()?.port();
        let proxy_url = format!("socks5://127.0.0.1:{port}");
        let inner = Arc::new(SocksBalancerInner {
            proxy_url,
            monitor: Arc::clone(self),
            allowed: RwLock::new(None),
            iface_state: Mutex::new(HashMap::new()),
            peer_ifaces: RwLock::new(HashMap::new()),
            rr: AtomicUsize::new(0),
        });
        let run_inner = Arc::clone(&inner);
        tokio::spawn(async move {
            run_socks5_balancer(listener, run_inner).await;
        });
        Ok(SocksBalancer { inner })
    }
}

/// Per-interface live transfer telemetry observed by [`SocksBalancer`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SocksInterfaceStats {
    /// Adapter identifier matching [`NetworkInterfaceInfo::id`].
    pub iface_id: String,
    /// Open outgoing SOCKS5 tunnels currently routed over this adapter.
    pub active_connections: u32,
    /// Total downstream bytes relayed over this adapter.
    pub rx_bytes: u64,
    /// Smoothed downstream throughput in bytes/s.
    pub speed: u64,
    /// Whether recent connection attempts on this adapter are temporarily cooling down.
    pub degraded: bool,
}

/// Point-in-time snapshot of [`SocksBalancer`] adapter metrics and peer-to-adapter bindings.
#[derive(Debug, Clone, Default)]
pub struct SocksBalancerSnapshot {
    /// Per-adapter counters observed through the balancer.
    pub interfaces: Vec<SocksInterfaceStats>,
    /// Canonical `ip:port` / `host:port` to adapter ID mapping for routed peers.
    pub peer_ifaces: HashMap<String, String>,
}

/// Multi-interface loopback SOCKS5 balancer backed by [`NetworkMonitor`].
#[derive(Clone)]
pub struct SocksBalancer {
    inner: Arc<SocksBalancerInner>,
}

impl std::fmt::Debug for SocksBalancer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SocksBalancer")
            .field("proxy_url", &self.inner.proxy_url)
            .finish()
    }
}

impl SocksBalancer {
    /// Local `socks5://127.0.0.1:<port>` proxy URL.
    pub fn proxy_url(&self) -> &str {
        &self.inner.proxy_url
    }

    /// Restricts outgoing balancer connections to `interfaces` (`None` = allow all active adapters).
    pub fn set_interfaces(&self, interfaces: Option<Vec<String>>) {
        let normalized = interfaces.map(|ids| {
            ids.into_iter()
                .filter(|id| !id.is_empty())
                .collect::<Vec<_>>()
        });
        let allowed_set: Option<HashSet<String>> =
            normalized.as_ref().map(|ids| ids.iter().cloned().collect());
        *self
            .inner
            .allowed
            .write()
            .expect("socks balancer allowed lock poisoned") = normalized;

        if let Some(set) = allowed_set {
            let mut map = self
                .inner
                .iface_state
                .lock()
                .expect("socks balancer iface_state lock poisoned");
            let shutdown = &self.inner.monitor.shutdown;
            for (id, st) in map.iter_mut() {
                if !set.contains(id) {
                    st.replace_cancel(shutdown);
                } else {
                    // Re-enabling an adapter gives it a fresh start without stale cooldowns.
                    st.note_dial_success();
                }
            }
        } else {
            let map = self
                .inner
                .iface_state
                .lock()
                .expect("socks balancer iface_state lock poisoned");
            for st in map.values() {
                st.note_dial_success();
            }
        }
    }

    /// Captures per-adapter speeds, tunnel counts, and peer-to-adapter mappings.
    pub fn snapshot(&self) -> SocksBalancerSnapshot {
        let now = Instant::now();
        let interfaces = {
            let mut map = self
                .inner
                .iface_state
                .lock()
                .expect("socks balancer iface_state lock poisoned");
            let total_active: u32 = map
                .values()
                .map(|s| s.active_conns.load(Ordering::Relaxed))
                .sum();
            map.iter_mut()
                .map(|(id, st)| {
                    let rx_bytes = st.rx_bytes.load(Ordering::Relaxed);
                    let speed = st.meter.lock().expect("meter lock").update(rx_bytes, now);
                    let active_connections = st.active_conns.load(Ordering::Relaxed);
                    if active_connections > 0 {
                        st.note_dial_success();
                    }
                    let degraded = st.is_unreachable(now, active_connections, total_active);
                    SocksInterfaceStats {
                        iface_id: id.clone(),
                        active_connections,
                        rx_bytes,
                        speed,
                        degraded,
                    }
                })
                .collect()
        };
        let peer_ifaces = self
            .inner
            .peer_ifaces
            .read()
            .expect("socks balancer peer_ifaces lock poisoned")
            .clone();
        SocksBalancerSnapshot {
            interfaces,
            peer_ifaces,
        }
    }
}

struct BalancerIfaceState {
    rx_bytes: Arc<AtomicU64>,
    active_conns: Arc<AtomicU32>,
    dialling: Arc<AtomicU32>,
    dials_since_ok: Arc<AtomicU32>,
    last_answered_ms: Arc<AtomicU64>,
    probe_cooldown_until_ms: AtomicU64,
    cancel: Mutex<CancellationToken>,
    meter: Mutex<SpeedMeter>,
}

impl BalancerIfaceState {
    fn new(shutdown: &CancellationToken) -> Self {
        Self {
            rx_bytes: Arc::new(AtomicU64::new(0)),
            active_conns: Arc::new(AtomicU32::new(0)),
            dialling: Arc::new(AtomicU32::new(0)),
            dials_since_ok: Arc::new(AtomicU32::new(0)),
            last_answered_ms: Arc::new(AtomicU64::new(monotonic_ms(Instant::now()))),
            probe_cooldown_until_ms: AtomicU64::new(0),
            cancel: Mutex::new(shutdown.child_token()),
            meter: Mutex::new(SpeedMeter::default()),
        }
    }

    fn cancel_token(&self) -> CancellationToken {
        self.cancel.lock().expect("cancel lock poisoned").clone()
    }

    fn replace_cancel(&self, shutdown: &CancellationToken) {
        let mut g = self.cancel.lock().expect("cancel lock poisoned");
        g.cancel();
        *g = shutdown.child_token();
    }

    fn note_dial_success(&self) {
        self.dials_since_ok.store(0, Ordering::Relaxed);
        self.probe_cooldown_until_ms.store(0, Ordering::Relaxed);
        self.last_answered_ms
            .store(monotonic_ms(Instant::now()), Ordering::Relaxed);
    }

    fn note_dial_attempt(&self) {
        self.dials_since_ok.fetch_add(1, Ordering::Relaxed);
    }

    fn set_probe_cooldown(&self, now: Instant) {
        let until = monotonic_ms(now).saturating_add(UNREACHABLE_PROBE_COOLDOWN.as_millis() as u64);
        self.probe_cooldown_until_ms.store(until, Ordering::Relaxed);
    }

    fn probe_in_cooldown(&self, now: Instant) -> bool {
        monotonic_ms(now) < self.probe_cooldown_until_ms.load(Ordering::Relaxed)
    }

    fn is_unreachable(&self, now: Instant, active: u32, total_active: u32) -> bool {
        let elapsed_ms = monotonic_ms(now)
            .saturating_sub(self.last_answered_ms.load(Ordering::Relaxed));
        total_active > 0
            && active == 0
            && self.dials_since_ok.load(Ordering::Relaxed) >= UNREACHABLE_AFTER_DIALS
            && elapsed_ms >= UNREACHABLE_AFTER_AGE.as_millis() as u64
    }
}

struct SocksBalancerInner {
    proxy_url: String,
    monitor: Arc<NetworkMonitor>,
    allowed: RwLock<Option<Vec<String>>>,
    iface_state: Mutex<HashMap<String, Arc<BalancerIfaceState>>>,
    peer_ifaces: RwLock<HashMap<String, String>>,
    rr: AtomicUsize,
}

/// Returns `true` if `host` refers to the local loopback interface (`localhost`, `127.*`, `::1`).
pub(crate) fn is_loopback_host(host: &str) -> bool {
    let trimmed = host.trim().trim_start_matches('[').trim_end_matches(']');
    if trimmed.eq_ignore_ascii_case("localhost") {
        return true;
    }
    if let Ok(ip) = trimmed.parse::<IpAddr>() {
        return ip.is_loopback();
    }
    false
}

#[derive(Debug, Clone, Copy)]
struct ConnectCandidate {
    local: Option<IpAddr>,
    if_index: u32,
    remote: SocketAddr,
}

/// Opens a TCP connection to `host:port` pinned to `iface` (when supplied),
/// using Happy Eyeballs 250 ms staggered route racing and cached `lastGoodRoute`.
pub(crate) async fn connect_for_interface(
    host: &str,
    port: u16,
    iface: Option<&NetInterface>,
    connect_timeout: Duration,
    cancel: &CancellationToken,
    route_cache: Option<&Arc<Mutex<HashMap<RouteCacheKey, RouteEntry>>>>,
) -> io::Result<TcpStream> {
    connect_for_interface_with_dns(host, port, iface, connect_timeout, cancel, route_cache, None)
        .await
}

async fn connect_for_interface_with_dns(
    host: &str,
    port: u16,
    iface: Option<&NetInterface>,
    connect_timeout: Duration,
    cancel: &CancellationToken,
    route_cache: Option<&Arc<Mutex<HashMap<RouteCacheKey, RouteEntry>>>>,
    dns_cache: Option<&DnsCache>,
) -> io::Result<TcpStream> {
    if cancel.is_cancelled() {
        return Err(io::Error::new(io::ErrorKind::Interrupted, "interface cancelled"));
    }

    let clean_host = host.trim_start_matches('[').trim_end_matches(']');
    let resolved: Vec<SocketAddr> = if let Ok(ip) = clean_host.parse::<IpAddr>() {
        vec![SocketAddr::new(ip, port)]
    } else {
        resolve_for_interface(clean_host, port, iface, cancel, dns_cache).await?
    };

    let candidates = build_candidates(iface, clean_host, port, &resolved, route_cache);
    if candidates.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::AddrNotAvailable,
            format!("no compatible IPv4/IPv6 route on interface for {clean_host}:{port}"),
        ));
    }

    let iface_name = iface.map(|i| i.name.as_str()).unwrap_or("");
    let stream = race_candidates(candidates, iface_name, connect_timeout, cancel).await?;

    if let (Some(i), Some(cache)) = (iface, route_cache)
        && let Ok(peer) = stream.peer_addr()
    {
        let local = stream.local_addr().ok().map(|s| s.ip());
        let key = RouteCacheKey {
            iface_id: i.id.clone(),
            host: clean_host.to_string(),
            port,
        };
        let mut guard = cache.lock().expect("route cache lock poisoned");
        if guard.len() > 512 {
            guard.clear();
        }
        guard.insert(key, RouteEntry { addr: peer, local });
    }

    Ok(stream)
}

async fn resolve_for_interface(
    clean_host: &str,
    port: u16,
    iface: Option<&NetInterface>,
    cancel: &CancellationToken,
    dns_cache: Option<&DnsCache>,
) -> io::Result<Vec<SocketAddr>> {
    if let Some(iface) = iface
        && !iface.dns_servers.is_empty()
        && !iface.is_loopback_override()
        && !is_loopback_host(clean_host)
    {
        if let Some(cache) = dns_cache {
            let key = (iface.id.clone(), clean_host.to_ascii_lowercase());
            let guard = cache.lock().expect("dns cache lock poisoned");
            if let Some((at, ips)) = guard.get(&key)
                && at.elapsed() < IFACE_DNS_CACHE_TTL
                && !ips.is_empty()
            {
                return Ok(ips.iter().map(|&ip| SocketAddr::new(ip, port)).collect());
            }
        }
        if let Some(ips) = dns_lookup_on_interface(clean_host, iface, cancel).await
            && !ips.is_empty()
        {
            if let Some(cache) = dns_cache {
                let key = (iface.id.clone(), clean_host.to_ascii_lowercase());
                let mut guard = cache.lock().expect("dns cache lock poisoned");
                if guard.len() > 512 {
                    guard.clear();
                }
                guard.insert(key, (Instant::now(), ips.clone()));
            }
            return Ok(ips.into_iter().map(|ip| SocketAddr::new(ip, port)).collect());
        }
    }

    tokio::select! {
        _ = cancel.cancelled() => {
            Err(io::Error::new(io::ErrorKind::Interrupted, "interface cancelled"))
        }
        res = tokio::net::lookup_host((clean_host, port)) => {
            let list: Vec<SocketAddr> = res?.collect();
            if list.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::AddrNotAvailable,
                    format!("DNS resolved no addresses for {clean_host}"),
                ));
            }
            Ok(list)
        }
    }
}

fn encode_dns_query(host: &str, qtype: u16, txid: u16) -> Option<Vec<u8>> {
    let trimmed = host.trim_end_matches('.');
    if trimmed.is_empty() || trimmed.len() > 253 {
        return None;
    }
    let mut buf = Vec::with_capacity(64);
    buf.extend_from_slice(&txid.to_be_bytes());
    buf.extend_from_slice(&0x0100u16.to_be_bytes()); // standard recursive query
    buf.extend_from_slice(&1u16.to_be_bytes()); // QDCOUNT
    buf.extend_from_slice(&0u16.to_be_bytes()); // ANCOUNT
    buf.extend_from_slice(&0u16.to_be_bytes()); // NSCOUNT
    buf.extend_from_slice(&0u16.to_be_bytes()); // ARCOUNT
    for label in trimmed.split('.') {
        let bytes = label.as_bytes();
        if bytes.is_empty() || bytes.len() > 63 {
            return None;
        }
        buf.push(bytes.len() as u8);
        buf.extend_from_slice(bytes);
    }
    buf.push(0);
    buf.extend_from_slice(&qtype.to_be_bytes());
    buf.extend_from_slice(&1u16.to_be_bytes()); // QCLASS IN
    Some(buf)
}

fn skip_dns_name(pkt: &[u8], mut off: usize) -> Option<usize> {
    let mut jumps = 0usize;
    loop {
        if off >= pkt.len() || jumps > pkt.len() {
            return None;
        }
        let len = pkt[off];
        if (len & 0xC0) == 0xC0 {
            return (off + 1 < pkt.len()).then_some(off + 2);
        }
        if (len & 0xC0) != 0 {
            return None;
        }
        if len == 0 {
            return Some(off + 1);
        }
        off += 1 + len as usize;
        jumps += 1;
    }
}

fn decode_dns_ips(pkt: &[u8], expected_txid: u16) -> Vec<IpAddr> {
    if pkt.len() < 12 || u16::from_be_bytes([pkt[0], pkt[1]]) != expected_txid {
        return Vec::new();
    }
    let flags = u16::from_be_bytes([pkt[2], pkt[3]]);
    // Require QR=1 response and RCODE=0 (NOERROR).
    if (flags & 0x8000) == 0 || (flags & 0x000F) != 0 {
        return Vec::new();
    }
    let qdcount = u16::from_be_bytes([pkt[4], pkt[5]]);
    let ancount = u16::from_be_bytes([pkt[6], pkt[7]]);
    let mut off = 12usize;
    for _ in 0..qdcount {
        let Some(next) = skip_dns_name(pkt, off) else {
            return Vec::new();
        };
        if next + 4 > pkt.len() {
            return Vec::new();
        }
        off = next + 4;
    }
    let mut out = Vec::new();
    for _ in 0..ancount {
        let Some(next) = skip_dns_name(pkt, off) else {
            break;
        };
        if next + 10 > pkt.len() {
            break;
        }
        let rtype = u16::from_be_bytes([pkt[next], pkt[next + 1]]);
        let rclass = u16::from_be_bytes([pkt[next + 2], pkt[next + 3]]);
        let rdlen = u16::from_be_bytes([pkt[next + 8], pkt[next + 9]]) as usize;
        let rdata = next + 10;
        if rdata + rdlen > pkt.len() {
            break;
        }
        if rclass == 1 {
            if rtype == 1 && rdlen == 4 {
                let ip = Ipv4Addr::new(pkt[rdata], pkt[rdata + 1], pkt[rdata + 2], pkt[rdata + 3]);
                if is_usable_ipv4(ip) {
                    let addr = IpAddr::V4(ip);
                    if !out.contains(&addr) {
                        out.push(addr);
                    }
                }
            } else if rtype == 28 && rdlen == 16 {
                let mut raw = [0u8; 16];
                raw.copy_from_slice(&pkt[rdata..rdata + 16]);
                let ip = Ipv6Addr::from(raw);
                if is_usable_ipv6(ip) {
                    let addr = IpAddr::V6(ip);
                    if !out.contains(&addr) {
                        out.push(addr);
                    }
                }
            }
        }
        off = rdata + rdlen;
    }
    out
}

#[allow(clippy::too_many_arguments)]
async fn query_single_dns(
    dns_ip: IpAddr,
    local_ip: IpAddr,
    if_index: u32,
    iface_name: &str,
    host: &str,
    qtype: u16,
    txid: u16,
    cancel: &CancellationToken,
) -> Option<Vec<IpAddr>> {
    let query = encode_dns_query(host, qtype, txid)?;
    let domain = match dns_ip {
        IpAddr::V4(_) => socket2::Domain::IPV4,
        IpAddr::V6(_) => socket2::Domain::IPV6,
    };
    let sock = socket2::Socket::new(domain, socket2::Type::DGRAM, Some(socket2::Protocol::UDP)).ok()?;
    sock.set_nonblocking(true).ok()?;
    let bind_addr = SocketAddr::new(local_ip, 0);
    sock.bind(&bind_addr.into()).ok()?;
    if !local_ip.is_loopback() {
        pin_socket_to_interface(&sock, local_ip, if_index, iface_name).ok()?;
    }
    let std_udp: std::net::UdpSocket = sock.into();
    let udp = tokio::net::UdpSocket::from_std(std_udp).ok()?;
    udp.connect(SocketAddr::new(dns_ip, 53)).await.ok()?;
    udp.send(&query).await.ok()?;
    let mut buf = [0u8; 1500];
    let n = tokio::select! {
        _ = cancel.cancelled() => return None,
        r = tokio::time::timeout(IFACE_DNS_TIMEOUT, udp.recv(&mut buf)) => match r {
            Ok(Ok(n)) => n,
            _ => return None,
        }
    };
    Some(decode_dns_ips(&buf[..n], txid))
}

async fn dns_lookup_on_interface(
    host: &str,
    iface: &NetInterface,
    cancel: &CancellationToken,
) -> Option<Vec<IpAddr>> {
    // Pick the first compatible (DNS server, local source IP, interface index) pair(s).
    let target = iface.dns_servers.iter().find_map(|&dns| match dns {
        IpAddr::V4(_) => iface
            .ipv4
            .first()
            .map(|&v4| (dns, IpAddr::V4(v4), iface.if_index_v4)),
        IpAddr::V6(_) => iface
            .ipv6
            .first()
            .map(|&v6| (dns, IpAddr::V6(v6), iface.if_index_v6)),
    })?;
    let (dns_ip, local_ip, if_index) = target;
    let base_txid = fastrand::u16(..);
    let mut ips = Vec::new();
    if !iface.ipv4.is_empty() && !iface.ipv6.is_empty() {
        let (r4, r6) = tokio::join!(
            query_single_dns(dns_ip, local_ip, if_index, &iface.name, host, 1, base_txid, cancel),
            query_single_dns(
                dns_ip,
                local_ip,
                if_index,
                &iface.name,
                host,
                28,
                base_txid.wrapping_add(1),
                cancel
            ),
        );
        let v4 = r4.unwrap_or_default();
        let v6 = r6.unwrap_or_default();
        for i in 0..v4.len().max(v6.len()) {
            if let Some(&a) = v4.get(i) {
                ips.push(a);
            }
            if let Some(&b) = v6.get(i) {
                ips.push(b);
            }
        }
    } else if !iface.ipv4.is_empty() {
        if let Some(v4) =
            query_single_dns(dns_ip, local_ip, if_index, &iface.name, host, 1, base_txid, cancel)
                .await
        {
            ips.extend(v4);
        }
    } else if !iface.ipv6.is_empty()
        && let Some(v6) = query_single_dns(
            dns_ip,
            local_ip,
            if_index,
            &iface.name,
            host,
            28,
            base_txid.wrapping_add(1),
            cancel,
        )
        .await
    {
        ips.extend(v6);
    }
    (!ips.is_empty()).then_some(ips)
}

fn build_candidates(
    iface: Option<&NetInterface>,
    host: &str,
    port: u16,
    resolved: &[SocketAddr],
    route_cache: Option<&Arc<Mutex<HashMap<RouteCacheKey, RouteEntry>>>>,
) -> Vec<ConnectCandidate> {
    let Some(iface) = iface else {
        return resolved
            .iter()
            .copied()
            .map(|remote| ConnectCandidate {
                local: None,
                if_index: 0,
                remote,
            })
            .collect();
    };

    let all_loopback = resolved.iter().all(|s| s.ip().is_loopback());
    let loopback_override = iface.is_loopback_override();
    if all_loopback && !loopback_override {
        // Real OS adapters cannot route loopback packets across external NIC indices;
        // let local test servers and localhost services connect directly.
        return resolved
            .iter()
            .copied()
            .map(|remote| ConnectCandidate {
                local: None,
                if_index: 0,
                remote,
            })
            .collect();
    }

    let mut v4_pairs = Vec::new();
    let mut v6_pairs = Vec::new();
    for &remote in resolved {
        match remote.ip() {
            IpAddr::V4(_) => {
                for &v4 in &iface.ipv4 {
                    v4_pairs.push(ConnectCandidate {
                        local: Some(IpAddr::V4(v4)),
                        if_index: if v4.is_loopback() { 0 } else { iface.if_index_v4 },
                        remote,
                    });
                }
            }
            IpAddr::V6(_) => {
                for &v6 in &iface.ipv6 {
                    v6_pairs.push(ConnectCandidate {
                        local: Some(IpAddr::V6(v6)),
                        if_index: if v6.is_loopback() { 0 } else { iface.if_index_v6 },
                        remote,
                    });
                }
            }
        }
    }
    // Interleave IPv4 and IPv6 routes so slow/broken IPv6 never blocks IPv4 behind multiple AAAA retries.
    let mut pairs = Vec::with_capacity(v4_pairs.len() + v6_pairs.len());
    for i in 0..v4_pairs.len().max(v6_pairs.len()) {
        if let Some(c) = v4_pairs.get(i).copied() {
            pairs.push(c);
        }
        if let Some(c) = v6_pairs.get(i).copied() {
            pairs.push(c);
        }
    }

    if let Some(cache) = route_cache {
        let key = RouteCacheKey {
            iface_id: iface.id.clone(),
            host: host.to_string(),
            port,
        };
        if let Some(best) = cache.lock().expect("route cache lock poisoned").get(&key)
            && let Some(pos) = pairs
                .iter()
                .position(|c| c.remote == best.addr && c.local == best.local)
            && pos > 0
        {
            let favored = pairs.remove(pos);
            pairs.insert(0, favored);
        }
    }

    pairs
}

async fn race_candidates(
    candidates: Vec<ConnectCandidate>,
    iface_name: &str,
    connect_timeout: Duration,
    cancel: &CancellationToken,
) -> io::Result<TcpStream> {
    if candidates.len() == 1 {
        let c = candidates[0];
        return tokio::select! {
            _ = cancel.cancelled() => Err(io::Error::new(io::ErrorKind::Interrupted, "interface cancelled")),
            res = connect_single_candidate(c, iface_name, connect_timeout) => res,
        };
    }

    let mut set: JoinSet<io::Result<TcpStream>> = JoinSet::new();
    let mut last_err: Option<io::Error> = None;
    let total = candidates.len();
    let mut idx = 0usize;

    // Launch initial candidate immediately, then stagger remaining routes by 250 ms.
    let first = candidates[0];
    let name = iface_name.to_string();
    set.spawn(connect_single_candidate(first, name, connect_timeout));
    idx += 1;

    loop {
        if idx < total {
            let stagger = tokio::time::sleep(HAPPY_EYEBALLS_STAGGER);
            tokio::select! {
                _ = cancel.cancelled() => {
                    set.abort_all();
                    return Err(io::Error::new(io::ErrorKind::Interrupted, "interface cancelled"));
                }
                res = set.join_next() => {
                    match res {
                        Some(Ok(Ok(stream))) => {
                            set.abort_all();
                            return Ok(stream);
                        }
                        Some(Ok(Err(e))) => last_err = Some(e),
                        Some(Err(_)) | None => {}
                    }
                    // Previous attempt already failed before 250 ms elapsed -> start next immediately.
                    let next = candidates[idx];
                    idx += 1;
                    let name = iface_name.to_string();
                    set.spawn(connect_single_candidate(next, name, connect_timeout));
                }
                _ = stagger => {
                    let next = candidates[idx];
                    idx += 1;
                    let name = iface_name.to_string();
                    set.spawn(connect_single_candidate(next, name, connect_timeout));
                }
            }
        } else {
            tokio::select! {
                _ = cancel.cancelled() => {
                    set.abort_all();
                    return Err(io::Error::new(io::ErrorKind::Interrupted, "interface cancelled"));
                }
                res = set.join_next() => {
                    match res {
                        Some(Ok(Ok(stream))) => {
                            set.abort_all();
                            return Ok(stream);
                        }
                        Some(Ok(Err(e))) => last_err = Some(e),
                        Some(Err(_)) => {}
                        None => {
                            return Err(last_err.unwrap_or_else(|| {
                                io::Error::new(io::ErrorKind::NotConnected, "all interface routes failed")
                            }));
                        }
                    }
                }
            }
        }
    }
}

async fn connect_single_candidate(
    c: ConnectCandidate,
    iface_name: impl AsRef<str>,
    connect_timeout: Duration,
) -> io::Result<TcpStream> {
    let domain = if c.remote.is_ipv4() {
        socket2::Domain::IPV4
    } else {
        socket2::Domain::IPV6
    };
    let sock = socket2::Socket::new(domain, socket2::Type::STREAM, Some(socket2::Protocol::TCP))?;
    sock.set_nonblocking(true)?;
    sock.set_tcp_nodelay(true)?;
    let keepalive = socket2::TcpKeepalive::new()
        .with_time(Duration::from_secs(15))
        .with_interval(Duration::from_secs(5));
    let _ = sock.set_tcp_keepalive(&keepalive);

    if let Some(local_ip) = c.local {
        let local_addr = SocketAddr::new(local_ip, 0);
        sock.bind(&local_addr.into())?;
        if !local_ip.is_loopback() {
            pin_socket_to_interface(&sock, local_ip, c.if_index, iface_name.as_ref())?;
        }
    }

    let tcp_socket = into_tokio_socket(sock);
    let stream = tokio::time::timeout(connect_timeout, tcp_socket.connect(c.remote))
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "interface TCP connect timed out"))??;
    let _ = stream.set_nodelay(true);
    Ok(stream)
}

#[cfg(windows)]
fn into_tokio_socket(sock: socket2::Socket) -> TcpSocket {
    use std::os::windows::io::{FromRawSocket, IntoRawSocket};
    // SAFETY: `sock` owns the valid non-blocking WinSock descriptor; transferring ownership cleanly to `TcpSocket`.
    unsafe { TcpSocket::from_raw_socket(sock.into_raw_socket()) }
}

#[cfg(unix)]
fn into_tokio_socket(sock: socket2::Socket) -> TcpSocket {
    use std::os::fd::{FromRawFd, IntoRawFd};
    // SAFETY: `sock` owns the valid non-blocking file descriptor; transferring ownership cleanly to `TcpSocket`.
    unsafe { TcpSocket::from_raw_fd(sock.into_raw_fd()) }
}

#[cfg(windows)]
fn pin_socket_to_interface(
    sock: &socket2::Socket,
    local_ip: IpAddr,
    if_index: u32,
    _iface_name: &str,
) -> io::Result<()> {
    if if_index == 0 {
        return Ok(());
    }
    use std::os::windows::io::AsRawSocket;
    use windows_sys::Win32::Networking::WinSock::{
        IPPROTO_IP, IPPROTO_IPV6, IPV6_UNICAST_IF, IP_UNICAST_IF, SOCKET, SOCKET_ERROR,
        WSAGetLastError, setsockopt,
    };

    let raw = sock.as_raw_socket() as SOCKET;
    let (level, optname, val_bytes) = match local_ip {
        // Windows WinSock requires network byte order for IP_UNICAST_IF and host byte order for IPV6_UNICAST_IF.
        IpAddr::V4(_) => (IPPROTO_IP, IP_UNICAST_IF, if_index.to_be_bytes()),
        IpAddr::V6(_) => (IPPROTO_IPV6, IPV6_UNICAST_IF, if_index.to_ne_bytes()),
    };

    // SAFETY: `val_bytes` points to a valid 4-byte integer matching WinSock option length.
    let rc = unsafe {
        setsockopt(
            raw,
            level,
            optname,
            val_bytes.as_ptr(),
            std::mem::size_of::<u32>() as i32,
        )
    };
    if rc == SOCKET_ERROR {
        let code = unsafe { WSAGetLastError() };
        return Err(io::Error::from_raw_os_error(code));
    }
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn pin_socket_to_interface(
    sock: &socket2::Socket,
    _local_ip: IpAddr,
    _if_index: u32,
    iface_name: &str,
) -> io::Result<()> {
    if iface_name.is_empty() {
        return Ok(());
    }
    match sock.bind_device(Some(iface_name.as_bytes())) {
        Ok(()) => Ok(()),
        // Non-root Linux without CAP_NET_RAW still works via local source IP bind.
        Err(e) if e.raw_os_error() == Some(libc::EPERM) => Ok(()),
        Err(e) => Err(e),
    }
}

#[cfg(any(target_os = "macos", target_os = "ios", target_os = "freebsd"))]
fn pin_socket_to_interface(
    sock: &socket2::Socket,
    local_ip: IpAddr,
    if_index: u32,
    _iface_name: &str,
) -> io::Result<()> {
    let Some(idx) = std::num::NonZeroU32::new(if_index) else {
        return Ok(());
    };
    match local_ip {
        IpAddr::V4(_) => sock.bind_device_by_index_v4(Some(idx)),
        IpAddr::V6(_) => sock.bind_device_by_index_v6(Some(idx)),
    }
}

#[cfg(not(any(
    windows,
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd"
)))]
fn pin_socket_to_interface(
    _sock: &socket2::Socket,
    _local_ip: IpAddr,
    _if_index: u32,
    _iface_name: &str,
) -> io::Result<()> {
    Ok(())
}

async fn run_socks5_bridge(
    listener: TcpListener,
    iface: NetInterface,
    route_cache: Arc<Mutex<HashMap<RouteCacheKey, RouteEntry>>>,
    dns_cache: DnsCache,
    cancel: CancellationToken,
) {
    loop {
        let accepted = tokio::select! {
            _ = cancel.cancelled() => break,
            res = listener.accept() => res,
        };
        let Ok((stream, _)) = accepted else {
            break;
        };
        let iface = iface.clone();
        let cache = Arc::clone(&route_cache);
        let dns = Arc::clone(&dns_cache);
        let conn_cancel = cancel.child_token();
        tokio::spawn(async move {
            let _ = stream.set_nodelay(true);
            let _ = handle_socks5_client(stream, iface, cache, dns, conn_cancel).await;
        });
    }
}

async fn read_socks5_request(client: &mut TcpStream) -> io::Result<(String, u16)> {
    tokio::time::timeout(SOCKS5_HANDSHAKE_TIMEOUT, read_socks5_request_inner(client))
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "socks5 handshake timed out"))?
}

async fn read_socks5_request_inner(client: &mut TcpStream) -> io::Result<(String, u16)> {
    let mut greeting = [0u8; 2];
    client.read_exact(&mut greeting).await?;
    if greeting[0] != 0x05 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "bad socks version"));
    }
    let nmethods = greeting[1] as usize;
    let mut methods = vec![0u8; nmethods];
    client.read_exact(&mut methods).await?;
    if !methods.contains(&0x00) {
        let _ = client.write_all(&[0x05, 0xFF]).await;
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "socks5 no-auth not offered",
        ));
    }
    client.write_all(&[0x05, 0x00]).await?;

    let mut req_head = [0u8; 4];
    client.read_exact(&mut req_head).await?;
    if req_head[0] != 0x05 || req_head[1] != 0x01 {
        let _ = client
            .write_all(&[0x05, 0x07, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
            .await;
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "unsupported socks5 command",
        ));
    }

    let host = match req_head[3] {
        0x01 => {
            let mut b = [0u8; 4];
            client.read_exact(&mut b).await?;
            IpAddr::V4(Ipv4Addr::from(b)).to_string()
        }
        0x03 => {
            let len = client.read_u8().await? as usize;
            let mut domain = vec![0u8; len];
            client.read_exact(&mut domain).await?;
            String::from_utf8(domain).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?
        }
        0x04 => {
            let mut b = [0u8; 16];
            client.read_exact(&mut b).await?;
            IpAddr::V6(Ipv6Addr::from(b)).to_string()
        }
        _ => {
            let _ = client
                .write_all(&[0x05, 0x08, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
                .await;
            return Err(io::Error::new(io::ErrorKind::InvalidData, "bad socks5 atyp"));
        }
    };

    let mut port_buf = [0u8; 2];
    client.read_exact(&mut port_buf).await?;
    let port = u16::from_be_bytes(port_buf);
    Ok((host, port))
}

async fn write_socks5_error(client: &mut TcpStream, err: &io::Error) {
    let rep = match err.kind() {
        io::ErrorKind::ConnectionRefused => 0x05,
        io::ErrorKind::AddrNotAvailable | io::ErrorKind::TimedOut => 0x04,
        _ => 0x03,
    };
    let _ = client
        .write_all(&[0x05, rep, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
        .await;
}

async fn write_socks5_success(client: &mut TcpStream) -> io::Result<()> {
    client
        .write_all(&[0x05, 0x00, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
        .await
}

async fn handle_socks5_client(
    mut client: TcpStream,
    iface: NetInterface,
    route_cache: Arc<Mutex<HashMap<RouteCacheKey, RouteEntry>>>,
    dns_cache: DnsCache,
    cancel: CancellationToken,
) -> io::Result<()> {
    let (host, port) = read_socks5_request(&mut client).await?;

    let mut remote = match connect_for_interface_with_dns(
        &host,
        port,
        Some(&iface),
        Duration::from_secs(15),
        &cancel,
        Some(&route_cache),
        Some(&dns_cache),
    )
    .await
    {
        Ok(s) => s,
        Err(e) => {
            write_socks5_error(&mut client, &e).await;
            return Err(e);
        }
    };

    write_socks5_success(&mut client).await?;

    tokio::select! {
        _ = cancel.cancelled() => {
            let _ = remote.shutdown().await;
            let _ = client.shutdown().await;
        }
        res = tokio::io::copy_bidirectional_with_sizes(
            &mut client,
            &mut remote,
            BRIDGE_COPY_BUF,
            BRIDGE_COPY_BUF,
        ) => {
            res?;
        }
    }
    Ok(())
}

struct MeteredTcp {
    inner: TcpStream,
    iface_rx: Arc<AtomicU64>,
    last_answered_ms: Arc<AtomicU64>,
    dials_since_ok: Arc<AtomicU32>,
}

impl AsyncRead for MeteredTcp {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let before = buf.filled().len();
        let res = Pin::new(&mut self.inner).poll_read(cx, buf);
        if let Poll::Ready(Ok(())) = &res {
            let added = buf.filled().len().saturating_sub(before) as u64;
            if added > 0 {
                self.iface_rx.fetch_add(added, Ordering::Relaxed);
                // Live incoming bytes prove this adapter is healthy and prevent stale degraded state.
                self.dials_since_ok.store(0, Ordering::Relaxed);
                self.last_answered_ms
                    .store(monotonic_ms(Instant::now()), Ordering::Relaxed);
            }
        }
        res
    }
}

impl AsyncWrite for MeteredTcp {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write_vectored(cx, bufs)
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }
}

struct CounterGuard {
    counter: Arc<AtomicU32>,
}

impl Drop for CounterGuard {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, Ordering::Relaxed);
    }
}

fn canonical_peer_key(host: &str, port: u16) -> String {
    let clean = host.trim().trim_start_matches('[').trim_end_matches(']');
    if let Ok(ip) = clean.parse::<IpAddr>() {
        SocketAddr::new(ip, port).to_string()
    } else {
        format!("{clean}:{port}")
    }
}

fn iface_compatible_with_host(iface: &NetInterface, host: &str) -> bool {
    let clean = host.trim().trim_start_matches('[').trim_end_matches(']');
    match clean.parse::<IpAddr>() {
        Ok(ip) if ip.is_loopback() && !iface.is_loopback_override() => true,
        Ok(IpAddr::V4(_)) => !iface.ipv4.is_empty(),
        Ok(IpAddr::V6(_)) => !iface.ipv6.is_empty(),
        Err(_) => !iface.ipv4.is_empty() || !iface.ipv6.is_empty(),
    }
}

impl SocksBalancerInner {
    fn get_or_init_iface(&self, id: &str) -> Arc<BalancerIfaceState> {
        let mut map = self
            .iface_state
            .lock()
            .expect("socks balancer iface_state lock poisoned");
        map.entry(id.to_string())
            .or_insert_with(|| Arc::new(BalancerIfaceState::new(&self.monitor.shutdown)))
            .clone()
    }

    fn ordered_candidates(&self, host: &str) -> (Vec<NetInterface>, bool) {
        let snap = self.monitor.snapshot();
        let allowed = self
            .allowed
            .read()
            .expect("socks balancer allowed lock poisoned")
            .clone();
        let explicit_restriction = allowed.is_some() && !snap.interfaces.is_empty();
        let mut eligible: Vec<NetInterface> = snap
            .interfaces
            .into_iter()
            .filter(|iface| allowed.as_ref().is_none_or(|ids| ids.contains(&iface.id)))
            .filter(|iface| iface_compatible_with_host(iface, host))
            .collect();
        if eligible.is_empty() {
            return (eligible, explicit_restriction);
        }

        let now = Instant::now();
        let offset = self.rr.fetch_add(1, Ordering::Relaxed) % eligible.len();
        eligible.rotate_left(offset);

        let state_map = self
            .iface_state
            .lock()
            .expect("socks balancer iface_state lock poisoned");
        let total_active: u32 = state_map
            .values()
            .map(|s| s.active_conns.load(Ordering::Relaxed))
            .sum();
        eligible.sort_by_key(|iface| {
            let st = state_map.get(&iface.id);
            let active = st
                .map(|s| s.active_conns.load(Ordering::Relaxed))
                .unwrap_or(0);
            let dialling = st
                .map(|s| s.dialling.load(Ordering::Relaxed))
                .unwrap_or(0);
            let unreachable = st.is_some_and(|s| s.is_unreachable(now, active, total_active));
            let in_cooldown = unreachable && st.is_some_and(|s| s.probe_in_cooldown(now));
            // Match Plexo's TorrentTransfer::connect: distribute peers evenly by (active + dialling),
            // and never starve a degraded NIC forever — allow one probe dial once cooldown elapses.
            let hold_back = unreachable && (dialling > 0 || active > 0 || in_cooldown);
            (u8::from(hold_back), active + dialling)
        });

        (eligible, explicit_restriction)
    }

    fn record_peer_iface(&self, peer_key: String, iface_id: String) {
        let mut guard = self
            .peer_ifaces
            .write()
            .expect("socks balancer peer_ifaces lock poisoned");
        if guard.len() >= 4096 {
            guard.clear();
        }
        guard.insert(peer_key, iface_id);
    }
}

async fn run_socks5_balancer(listener: TcpListener, inner: Arc<SocksBalancerInner>) {
    let mut rx = inner.monitor.subscribe();
    let mut prev_ifaces = rx.borrow().interfaces.clone();
    let shutdown = inner.monitor.shutdown.clone();

    loop {
        tokio::select! {
            _ = shutdown.cancelled() => break,
            changed = rx.changed() => {
                if changed.is_err() {
                    break;
                }
                let next_ifaces = rx.borrow().interfaces.clone();
                let diff = diff_snapshots(&prev_ifaces, &next_ifaces);
                prev_ifaces = next_ifaces;
                let mut map = inner
                    .iface_state
                    .lock()
                    .expect("socks balancer iface_state lock poisoned");
                for id in diff.removed.iter().chain(diff.ip_changed.iter()) {
                    if let Some(st) = map.get_mut(id) {
                        st.replace_cancel(&shutdown);
                        st.note_dial_success();
                    }
                }
            }
            accepted = listener.accept() => {
                let Ok((stream, _)) = accepted else {
                    break;
                };
                let state = Arc::clone(&inner);
                tokio::spawn(async move {
                    let _ = stream.set_nodelay(true);
                    let _ = handle_balancer_client(stream, state).await;
                });
            }
        }
    }
}

async fn handle_balancer_client(
    mut client: TcpStream,
    state: Arc<SocksBalancerInner>,
) -> io::Result<()> {
    let (host, port) = read_socks5_request(&mut client).await?;
    let clean = host.trim().trim_start_matches('[').trim_end_matches(']');
    let is_literal_ip = clean.parse::<IpAddr>().is_ok();
    let (candidates, explicit_restriction) = state.ordered_candidates(&host);

    if candidates.is_empty() {
        if explicit_restriction {
            let err = io::Error::new(
                io::ErrorKind::AddrNotAvailable,
                "no enabled active network interfaces available",
            );
            write_socks5_error(&mut client, &err).await;
            return Err(err);
        }
        let mut remote = match connect_for_interface(
            &host,
            port,
            None,
            if is_literal_ip {
                BALANCER_PEER_CONNECT_TIMEOUT
            } else {
                BALANCER_HOST_CONNECT_TIMEOUT
            },
            &state.monitor.shutdown,
            Some(&state.monitor.route_cache),
        )
        .await
        {
            Ok(s) => s,
            Err(e) => {
                write_socks5_error(&mut client, &e).await;
                return Err(e);
            }
        };
        write_socks5_success(&mut client).await?;
        let cancel = state.monitor.shutdown.clone();
        tokio::select! {
            _ = cancel.cancelled() => {
                let _ = remote.shutdown().await;
                let _ = client.shutdown().await;
            }
            res = tokio::io::copy_bidirectional_with_sizes(
                &mut client,
                &mut remote,
                BRIDGE_COPY_BUF,
                BRIDGE_COPY_BUF,
            ) => {
                res?;
            }
        }
        return Ok(());
    }

    let mut chosen: Option<(NetInterface, Arc<BalancerIfaceState>, CancellationToken, TcpStream)> =
        None;
    let mut last_err: Option<io::Error> = None;
    let connect_timeout = if is_literal_ip {
        BALANCER_PEER_CONNECT_TIMEOUT
    } else {
        BALANCER_HOST_CONNECT_TIMEOUT
    };

    for cand in candidates {
        let st = state.get_or_init_iface(&cand.id);
        let cancel = st.cancel_token();
        if cancel.is_cancelled() {
            continue;
        }
        let was_unreachable = {
            let total_active: u32 = state
                .iface_state
                .lock()
                .expect("socks balancer iface_state lock poisoned")
                .values()
                .map(|s| s.active_conns.load(Ordering::Relaxed))
                .sum();
            st.is_unreachable(
                Instant::now(),
                st.active_conns.load(Ordering::Relaxed),
                total_active,
            )
        };
        st.dialling.fetch_add(1, Ordering::Relaxed);
        let dial_guard = CounterGuard {
            counter: Arc::clone(&st.dialling),
        };
        st.note_dial_attempt();
        let res = connect_for_interface_with_dns(
            &host,
            port,
            Some(&cand),
            connect_timeout,
            &cancel,
            Some(&state.monitor.route_cache),
            Some(&state.monitor.dns_cache),
        )
        .await;
        drop(dial_guard);

        match res {
            Ok(stream) => {
                st.note_dial_success();
                chosen = Some((cand, st, cancel, stream));
                break;
            }
            Err(e) => {
                if was_unreachable {
                    st.set_probe_cooldown(Instant::now());
                }
                let retry_next = !is_literal_ip
                    || was_unreachable
                    || e.kind() == io::ErrorKind::AddrNotAvailable
                    || cancel.is_cancelled();
                last_err = Some(e);
                if !retry_next {
                    break;
                }
            }
        }
    }

    let Some((iface, iface_state, cancel, remote)) = chosen else {
        let err = last_err.unwrap_or_else(|| {
            io::Error::new(
                io::ErrorKind::AddrNotAvailable,
                "all enabled interfaces failed to connect",
            )
        });
        write_socks5_error(&mut client, &err).await;
        return Err(err);
    };

    iface_state.active_conns.fetch_add(1, Ordering::Relaxed);
    let _guard = CounterGuard {
        counter: Arc::clone(&iface_state.active_conns),
    };
    state.record_peer_iface(canonical_peer_key(&host, port), iface.id);

    let mut metered = MeteredTcp {
        inner: remote,
        iface_rx: Arc::clone(&iface_state.rx_bytes),
        last_answered_ms: Arc::clone(&iface_state.last_answered_ms),
        dials_since_ok: Arc::clone(&iface_state.dials_since_ok),
    };

    write_socks5_success(&mut client).await?;

    tokio::select! {
        _ = cancel.cancelled() => {
            let _ = metered.shutdown().await;
            let _ = client.shutdown().await;
        }
        res = tokio::io::copy_bidirectional_with_sizes(
            &mut client,
            &mut metered,
            BRIDGE_COPY_BUF,
            BRIDGE_COPY_BUF,
        ) => {
            res?;
        }
    }
    Ok(())
}

/// Returns `true` when OS environment variables or Windows Internet Settings advertise a proxy.
pub(crate) fn system_proxy_configured() -> bool {
    for var in [
        "HTTP_PROXY",
        "http_proxy",
        "HTTPS_PROXY",
        "https_proxy",
        "ALL_PROXY",
        "all_proxy",
    ] {
        if std::env::var_os(var).is_some_and(|v| !v.is_empty()) {
            return true;
        }
    }
    #[cfg(windows)]
    {
        // Only treat system proxy as active when ProxyEnable != 0 and ProxyServer is non-empty.
        // Without winreg crate in priexo-engine, probe reqwest's behavior via registry-free check?
        // Actually check HKCU Internet Settings if needed via small RegGetValueW FFI.
        if win_registry_proxy_enabled() {
            return true;
        }
    }
    false
}

#[cfg(windows)]
fn win_registry_proxy_enabled() -> bool {
    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn RegGetValueW(
            hkey: isize,
            lpsubkey: *const u16,
            lpvalue: *const u16,
            dwflags: u32,
            pdwtype: *mut u32,
            pvdata: *mut core::ffi::c_void,
            pcbdata: *mut u32,
        ) -> u32;
    }

    const HKEY_CURRENT_USER: isize = -2147483647isize;
    const RRF_RT_REG_DWORD: u32 = 0x00000010;
    const RRF_RT_REG_SZ: u32 = 0x00000002;
    let subkey: Vec<u16> = "Software\\Microsoft\\Windows\\CurrentVersion\\Internet Settings\0"
        .encode_utf16()
        .collect();
    let val_enable: Vec<u16> = "ProxyEnable\0".encode_utf16().collect();
    let mut enabled: u32 = 0;
    let mut sz = std::mem::size_of::<u32>() as u32;
    let rc = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            subkey.as_ptr(),
            val_enable.as_ptr(),
            RRF_RT_REG_DWORD,
            std::ptr::null_mut(),
            (&raw mut enabled).cast(),
            &raw mut sz,
        )
    };
    if rc != 0 || enabled == 0 {
        return false;
    }

    let val_server: Vec<u16> = "ProxyServer\0".encode_utf16().collect();
    let mut buf = [0u16; 256];
    let mut bsz = (buf.len() * 2) as u32;
    let rc2 = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            subkey.as_ptr(),
            val_server.as_ptr(),
            RRF_RT_REG_SZ,
            std::ptr::null_mut(),
            buf.as_mut_ptr().cast(),
            &raw mut bsz,
        )
    };
    if rc2 != 0 || bsz <= 2 {
        return false;
    }
    let u16_len = (bsz as usize / 2).min(buf.len());
    !String::from_utf16_lossy(&buf[..u16_len])
        .trim_matches('\0')
        .trim()
        .is_empty()
}

/// Discovers active, usable non-loopback network interfaces on the current host.
pub(crate) fn list_active_interfaces() -> Vec<NetInterface> {
    #[cfg(windows)]
    {
        list_windows_interfaces()
    }
    #[cfg(unix)]
    {
        list_unix_interfaces()
    }
    #[cfg(not(any(windows, unix)))]
    {
        Vec::new()
    }
}

fn is_usable_ipv4(ip: Ipv4Addr) -> bool {
    !ip.is_unspecified() && !ip.is_loopback() && !ip.is_link_local() && !ip.is_multicast()
}

fn is_usable_ipv6(ip: Ipv6Addr) -> bool {
    let segs = ip.segments();
    let seg0 = segs[0];
    let link_local = (seg0 & 0xffc0) == 0xfe80;
    let site_local = (seg0 & 0xffc0) == 0xfec0;
    let ula = (seg0 & 0xfe00) == 0xfc00;
    let teredo = seg0 == 0x2001 && segs[1] == 0;
    let six_to_four = seg0 == 0x2002;
    !ip.is_unspecified()
        && !ip.is_loopback()
        && !link_local
        && !site_local
        && !ula
        && !teredo
        && !six_to_four
        && !ip.is_multicast()
}

fn classify_interface(name: &str, desc: &str, is_wifi: bool, is_ethernet: bool) -> InterfaceKind {
    let lower_name = name.to_ascii_lowercase();
    let lower_desc = desc.to_ascii_lowercase();
    if is_wifi || lower_name.contains("wi-fi") || lower_name.contains("wlan") {
        return InterfaceKind::Wifi;
    }
    if [
        "usb", "rndis", "cdc", "ncm", "ecm", "tether", "mobile", "iphone", "android",
    ]
    .iter()
    .any(|kw| lower_desc.contains(kw) || lower_name.contains(kw))
    {
        return InterfaceKind::Usb;
    }
    if is_ethernet || lower_name.contains("ethernet") || lower_name.starts_with("eth") {
        return InterfaceKind::Ethernet;
    }
    InterfaceKind::Other
}

fn kind_priority(kind: InterfaceKind) -> u8 {
    match kind {
        InterfaceKind::Ethernet => 0,
        InterfaceKind::Usb => 1,
        InterfaceKind::Wifi => 2,
        InterfaceKind::Other => 3,
    }
}

fn finalize_interface_list(mut raw: Vec<NetInterface>) -> Vec<NetInterface> {
    // Prefer gateway-backed adapters when at least one exists so disconnected host-only
    // virtual switches (VirtualBox Host-Only, VMware VMnet, WSL internal) don't steal slots.
    if raw.iter().any(|i| i.has_gateway) {
        raw.retain(|i| i.has_gateway);
    }
    raw.sort_by(|a, b| {
        kind_priority(a.kind)
            .cmp(&kind_priority(b.kind))
            .then_with(|| a.name.cmp(&b.name))
            .then_with(|| a.id.cmp(&b.id))
    });
    raw
}

#[cfg(windows)]
unsafe fn sockaddr_to_ip(ptr: *const windows_sys::Win32::Networking::WinSock::SOCKADDR) -> Option<IpAddr> {
    use windows_sys::Win32::Networking::WinSock::{AF_INET, AF_INET6, SOCKADDR_IN, SOCKADDR_IN6};
    if ptr.is_null() {
        return None;
    }
    let sa = unsafe { &*ptr };
    if sa.sa_family == AF_INET {
        let sin = unsafe { &*ptr.cast::<SOCKADDR_IN>() };
        Some(IpAddr::V4(Ipv4Addr::from(u32::from_be(unsafe { sin.sin_addr.S_un.S_addr }))))
    } else if sa.sa_family == AF_INET6 {
        let sin6 = unsafe { &*ptr.cast::<SOCKADDR_IN6>() };
        Some(IpAddr::V6(Ipv6Addr::from(unsafe { sin6.sin6_addr.u.Byte })))
    } else {
        None
    }
}

#[cfg(windows)]
fn list_windows_interfaces() -> Vec<NetInterface> {
    use windows_sys::Win32::Foundation::{ERROR_BUFFER_OVERFLOW, NO_ERROR};
    use windows_sys::Win32::NetworkManagement::IpHelper::{
        GAA_FLAG_INCLUDE_GATEWAYS, GetAdaptersAddresses, IF_TYPE_ETHERNET_CSMACD,
        IF_TYPE_IEEE80211, IF_TYPE_SOFTWARE_LOOPBACK, IP_ADAPTER_ADDRESSES_LH,
    };
    use windows_sys::Win32::NetworkManagement::Ndis::IfOperStatusUp;
    use windows_sys::Win32::Networking::WinSock::{AF_UNSPEC, IpDadStateInvalid};

    let mut len: u32 = 32 * 1024;
    let mut words: Vec<u64> = Vec::new();
    let mut status;
    let mut attempts = 0;
    loop {
        words.resize((len as usize).div_ceil(8), 0);
        // SAFETY: `words` is 8-byte aligned and holds `len` bytes for `GetAdaptersAddresses`.
        status = unsafe {
            GetAdaptersAddresses(
                AF_UNSPEC as u32,
                GAA_FLAG_INCLUDE_GATEWAYS,
                std::ptr::null(),
                words.as_mut_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>(),
                &raw mut len,
            )
        };
        attempts += 1;
        if status != ERROR_BUFFER_OVERFLOW || attempts >= 4 {
            break;
        }
    }
    if status != NO_ERROR || words.is_empty() {
        return Vec::new();
    }

    let mut out = Vec::new();
    let mut cur = words.as_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>();
    // SAFETY: Linked pointers come from OS buffer populated by `GetAdaptersAddresses`.
    unsafe {
        while !cur.is_null() {
            let ad = &*cur;
            cur = ad.Next;

            if ad.OperStatus != IfOperStatusUp || ad.IfType == IF_TYPE_SOFTWARE_LOOPBACK {
                continue;
            }

            let name = pwstr_to_string(ad.FriendlyName);
            let desc = pwstr_to_string(ad.Description);
            let id = pstr_to_string(ad.AdapterName);
            let if_index_v4 = ad.Anonymous1.Anonymous.IfIndex;
            let if_index_v6 = ad.Ipv6IfIndex;

            let mut ipv4 = Vec::new();
            let mut ipv6 = Vec::new();
            let mut ua = ad.FirstUnicastAddress;
            while !ua.is_null() {
                let entry = &*ua;
                ua = entry.Next;
                if entry.DadState == IpDadStateInvalid {
                    continue;
                }
                match sockaddr_to_ip(entry.Address.lpSockaddr) {
                    Some(IpAddr::V4(ip)) if is_usable_ipv4(ip) && !ipv4.contains(&ip) => {
                        ipv4.push(ip);
                    }
                    Some(IpAddr::V6(ip)) if is_usable_ipv6(ip) && !ipv6.contains(&ip) => {
                        ipv6.push(ip);
                    }
                    _ => {}
                }
            }

            let mut has_v4_gw = false;
            let mut has_v6_gw = false;
            let mut gw = ad.FirstGatewayAddress;
            while !gw.is_null() {
                let entry = &*gw;
                gw = entry.Next;
                match sockaddr_to_ip(entry.Address.lpSockaddr) {
                    Some(IpAddr::V4(_)) => has_v4_gw = true,
                    Some(IpAddr::V6(_)) => has_v6_gw = true,
                    None => {}
                }
            }
            let has_gateway = has_v4_gw || has_v6_gw || !ad.FirstGatewayAddress.is_null();

            // Do not attempt external IPv6 routes on an adapter that only advertises an IPv4
            // default gateway (prevents broken ULA/stale IPv6 prefixes from stalling Happy Eyeballs).
            if has_v4_gw && !has_v6_gw && !ipv4.is_empty() {
                ipv6.clear();
            }

            if ipv4.is_empty() && ipv6.is_empty() {
                continue;
            }

            let mut dns_servers = Vec::new();
            let mut dns = ad.FirstDnsServerAddress;
            while !dns.is_null() {
                let entry = &*dns;
                dns = entry.Next;
                match sockaddr_to_ip(entry.Address.lpSockaddr) {
                    Some(IpAddr::V4(ip)) if !ip.is_unspecified() && !ip.is_multicast() => {
                        let addr = IpAddr::V4(ip);
                        if !dns_servers.contains(&addr) {
                            dns_servers.push(addr);
                        }
                    }
                    Some(IpAddr::V6(ip)) if is_usable_ipv6(ip) => {
                        let addr = IpAddr::V6(ip);
                        if !dns_servers.contains(&addr) {
                            dns_servers.push(addr);
                        }
                    }
                    _ => {}
                }
            }

            let kind = classify_interface(
                &name,
                &desc,
                ad.IfType == IF_TYPE_IEEE80211,
                ad.IfType == IF_TYPE_ETHERNET_CSMACD,
            );

            out.push(NetInterface {
                id: if id.is_empty() { name.clone() } else { id },
                name,
                kind,
                ipv4,
                ipv6,
                dns_servers,
                if_index_v4,
                if_index_v6,
                has_gateway,
            });
        }
    }

    finalize_interface_list(out)
}

#[cfg(windows)]
unsafe fn pwstr_to_string(ptr: *const u16) -> String {
    if ptr.is_null() {
        return String::new();
    }
    let mut len = 0usize;
    unsafe {
        while *ptr.add(len) != 0 {
            len += 1;
        }
        String::from_utf16_lossy(std::slice::from_raw_parts(ptr, len))
    }
}

#[cfg(windows)]
unsafe fn pstr_to_string(ptr: *const u8) -> String {
    if ptr.is_null() {
        return String::new();
    }
    unsafe {
        std::ffi::CStr::from_ptr(ptr.cast())
            .to_string_lossy()
            .into_owned()
    }
}

#[cfg(unix)]
fn list_unix_interfaces() -> Vec<NetInterface> {
    use std::ffi::{CStr, CString};

    let mut ifap: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: OS allocates linked `ifaddrs` list freed below via `freeifaddrs`.
    if unsafe { libc::getifaddrs(&raw mut ifap) } != 0 || ifap.is_null() {
        return Vec::new();
    }

    let mut map: HashMap<String, NetInterface> = HashMap::new();
    unsafe {
        let mut cur = ifap;
        while !cur.is_null() {
            let ifa = &*cur;
            cur = ifa.ifa_next;

            let flags = ifa.ifa_flags as i32;
            let is_up = (flags & libc::IFF_UP) != 0 && (flags & libc::IFF_RUNNING) != 0;
            let is_loopback = (flags & libc::IFF_LOOPBACK) != 0;
            if !is_up || is_loopback || ifa.ifa_addr.is_null() || ifa.ifa_name.is_null() {
                continue;
            }

            let name = CStr::from_ptr(ifa.ifa_name).to_string_lossy().into_owned();
            let idx = CString::new(name.as_str())
                .ok()
                .map(|c| libc::if_nametoindex(c.as_ptr()))
                .unwrap_or(0);

            let sa = &*ifa.ifa_addr;
            if sa.sa_family as i32 == libc::AF_INET {
                let sin = &*ifa.ifa_addr.cast::<libc::sockaddr_in>();
                let ip = Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr));
                if is_usable_ipv4(ip) {
                    let entry = map.entry(name.clone()).or_insert_with(|| NetInterface {
                        id: name.clone(),
                        name: name.clone(),
                        kind: classify_interface(
                            &name,
                            "",
                            name.starts_with("wl") || name.contains("wifi"),
                            name.starts_with("en") || name.starts_with("eth"),
                        ),
                        ipv4: Vec::new(),
                        ipv6: Vec::new(),
                        dns_servers: Vec::new(),
                        if_index_v4: idx,
                        if_index_v6: idx,
                        has_gateway: false,
                    });
                    if !entry.ipv4.contains(&ip) {
                        entry.ipv4.push(ip);
                    }
                }
            } else if sa.sa_family as i32 == libc::AF_INET6 {
                let sin6 = &*ifa.ifa_addr.cast::<libc::sockaddr_in6>();
                let ip = Ipv6Addr::from(sin6.sin6_addr.s6_addr);
                if is_usable_ipv6(ip) {
                    let entry = map.entry(name.clone()).or_insert_with(|| NetInterface {
                        id: name.clone(),
                        name: name.clone(),
                        kind: classify_interface(
                            &name,
                            "",
                            name.starts_with("wl") || name.contains("wifi"),
                            name.starts_with("en") || name.starts_with("eth"),
                        ),
                        ipv4: Vec::new(),
                        ipv6: Vec::new(),
                        dns_servers: Vec::new(),
                        if_index_v4: idx,
                        if_index_v6: idx,
                        has_gateway: false,
                    });
                    if !entry.ipv6.contains(&ip) {
                        entry.ipv6.push(ip);
                    }
                }
            }
        }
        libc::freeifaddrs(ifap);
    }

    finalize_interface_list(map.into_values().collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_iface(id: &str, v4: Vec<Ipv4Addr>, gw: bool) -> NetInterface {
        NetInterface {
            id: id.into(),
            name: id.into(),
            kind: InterfaceKind::Ethernet,
            ipv4: v4,
            ipv6: Vec::new(),
            dns_servers: Vec::new(),
            if_index_v4: 10,
            if_index_v6: 0,
            has_gateway: gw,
        }
    }

    #[test]
    fn ipv6_filter_rejects_ula_teredo_6to4_and_allows_global() {
        assert!(!is_usable_ipv6("fe80::1".parse().unwrap()));
        assert!(!is_usable_ipv6("fd00::1".parse().unwrap()));
        assert!(!is_usable_ipv6("fc12::1".parse().unwrap()));
        assert!(!is_usable_ipv6("2001:0:4136:e378::1".parse().unwrap()));
        assert!(!is_usable_ipv6("2002:c000:0204::1".parse().unwrap()));
        assert!(is_usable_ipv6("2404:6800:4007::2001".parse().unwrap()));
    }

    #[test]
    fn build_candidates_interleaves_ipv4_and_ipv6() {
        let iface = NetInterface {
            id: "wifi".into(),
            name: "Wi-Fi".into(),
            kind: InterfaceKind::Wifi,
            ipv4: vec![Ipv4Addr::new(192, 168, 1, 50)],
            ipv6: vec!["2405:201::10".parse().unwrap()],
            dns_servers: Vec::new(),
            if_index_v4: 13,
            if_index_v6: 13,
            has_gateway: true,
        };
        let resolved = vec![
            SocketAddr::new("2404:6800::1".parse().unwrap(), 443),
            SocketAddr::new("2404:6800::2".parse().unwrap(), 443),
            SocketAddr::new("142.250.1.1".parse().unwrap(), 443),
        ];
        let cands = build_candidates(Some(&iface), "example.com", 443, &resolved, None);
        assert_eq!(cands.len(), 3);
        assert!(cands[0].remote.is_ipv4());
        assert!(cands[1].remote.is_ipv6());
        assert!(cands[2].remote.is_ipv6());
    }

    #[test]
    fn dns_query_encode_and_decode_extracts_a_record() {
        let q = encode_dns_query("example.com", 1, 0x1234).unwrap();
        assert_eq!(&q[0..2], &[0x12, 0x34]);
        // Craft minimal valid DNS response answering 93.184.216.34 using name pointer 0xC00C.
        let mut resp = q.clone();
        resp[2] = 0x81;
        resp[3] = 0x80;
        resp[6] = 0x00;
        resp[7] = 0x01; // ANCOUNT=1
        resp.extend_from_slice(&[
            0xC0, 0x0C, // pointer to QNAME at offset 12
            0x00, 0x01, // TYPE A
            0x00, 0x01, // CLASS IN
            0x00, 0x00, 0x00, 0x3C, // TTL 60
            0x00, 0x04, // RDLENGTH 4
            93, 184, 216, 34,
        ]);
        let ips = decode_dns_ips(&resp, 0x1234);
        assert_eq!(ips, vec![IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34))]);
    }

    #[test]
    fn diff_detects_added_removed_and_ip_change() {
        let a = mk_iface("eth0", vec![Ipv4Addr::new(192, 168, 1, 10)], true);
        let b = mk_iface("wlan0", vec![Ipv4Addr::new(192, 168, 2, 10)], true);
        let a_dhcp = mk_iface("eth0", vec![Ipv4Addr::new(192, 168, 1, 99)], true);
        let c = mk_iface("usb0", vec![Ipv4Addr::new(172, 20, 10, 2)], true);

        let diff = diff_snapshots(&[a, b], &[a_dhcp, c]);
        assert_eq!(diff.added, vec!["usb0"]);
        assert_eq!(diff.removed, vec!["wlan0"]);
        assert_eq!(diff.ip_changed, vec!["eth0"]);
    }

    #[test]
    fn gateway_filter_drops_host_only_when_gatewayed_exists() {
        let internet = mk_iface("wifi", vec![Ipv4Addr::new(192, 168, 1, 20)], true);
        let vbox = mk_iface("vbox", vec![Ipv4Addr::new(192, 168, 56, 1)], false);
        let out = finalize_interface_list(vec![vbox, internet]);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].id, "wifi");
    }

    #[tokio::test]
    async fn socks5_bridge_binds_specific_loopback_source_ips() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let target_port = listener.local_addr().unwrap().port();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen_srv = Arc::clone(&seen);
        let srv = tokio::spawn(async move {
            for _ in 0..2 {
                let (mut sock, peer) = listener.accept().await.unwrap();
                seen_srv.lock().unwrap().push(peer.ip());
                let mut buf = [0u8; 4];
                sock.read_exact(&mut buf).await.unwrap();
                sock.write_all(&buf).await.unwrap();
            }
        });

        let mon = NetworkMonitor::new();
        let if_a = mk_iface("net-a", vec![Ipv4Addr::new(127, 0, 0, 1)], true);
        let if_b = mk_iface("net-b", vec![Ipv4Addr::new(127, 0, 0, 2)], true);
        mon.set_test_interfaces(Some(vec![if_a.clone(), if_b.clone()]))
            .await;

        let (_, proxy_a) = mon.proxy_for_interface(&if_a).await.unwrap();
        let (_, proxy_b) = mon.proxy_for_interface(&if_b).await.unwrap();
        assert!(proxy_a.starts_with("socks5h://127.0.0.1:"));
        assert!(proxy_b.starts_with("socks5h://127.0.0.1:"));

        for (p_url, msg) in [(proxy_a, b"ping"), (proxy_b, b"pong")] {
            let addr = p_url.trim_start_matches("socks5h://");
            let mut s = TcpStream::connect(addr).await.unwrap();
            s.write_all(&[0x05, 0x01, 0x00]).await.unwrap();
            let mut r = [0u8; 2];
            s.read_exact(&mut r).await.unwrap();
            assert_eq!(r, [0x05, 0x00]);
            let port_b = target_port.to_be_bytes();
            s.write_all(&[0x05, 0x01, 0x00, 0x01, 127, 0, 0, 1, port_b[0], port_b[1]])
                .await
                .unwrap();
            let mut rep = [0u8; 10];
            s.read_exact(&mut rep).await.unwrap();
            assert_eq!(rep[1], 0x00);
            s.write_all(msg).await.unwrap();
            let mut echo = [0u8; 4];
            s.read_exact(&mut echo).await.unwrap();
            assert_eq!(&echo, msg);
        }

        srv.await.unwrap();
        let ips = seen.lock().unwrap().clone();
        assert_eq!(
            ips,
            vec![
                IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)),
                IpAddr::V4(Ipv4Addr::new(127, 0, 0, 2))
            ]
        );
    }

    #[tokio::test]
    async fn socks5_balancer_distributes_counts_bytes_and_honors_filter() {
        let listener = TcpListener::bind((Ipv4Addr::UNSPECIFIED, 0)).await.unwrap();
        let target_port = listener.local_addr().unwrap().port();
        let seen = Arc::new(Mutex::new(Vec::<IpAddr>::new()));
        let seen_srv = Arc::clone(&seen);
        let srv = tokio::spawn(async move {
            let mut handlers = Vec::new();
            for _ in 0..3 {
                let (mut sock, peer) = listener.accept().await.unwrap();
                seen_srv.lock().unwrap().push(peer.ip());
                handlers.push(tokio::spawn(async move {
                    sock.write_all(b"abcdef").await.unwrap();
                    let mut tmp = [0u8; 1];
                    let _ = sock.read(&mut tmp).await;
                }));
            }
            for h in handlers {
                let _ = h.await;
            }
        });

        let mon = NetworkMonitor::new();
        let if_a = mk_iface("net-a", vec![Ipv4Addr::new(127, 0, 0, 1)], true);
        let if_b = mk_iface("net-b", vec![Ipv4Addr::new(127, 0, 0, 2)], true);
        mon.set_test_interfaces(Some(vec![if_a, if_b])).await;

        let balancer = mon.start_socks_balancer().await.unwrap();
        assert!(balancer.proxy_url().starts_with("socks5://127.0.0.1:"));
        let proxy_addr = balancer.proxy_url().trim_start_matches("socks5://");

        let connect_once = |target_port: u16| async move {
            let mut s = TcpStream::connect(proxy_addr).await.unwrap();
            s.write_all(&[0x05, 0x01, 0x00]).await.unwrap();
            let mut r = [0u8; 2];
            s.read_exact(&mut r).await.unwrap();
            assert_eq!(r, [0x05, 0x00]);
            let port_b = target_port.to_be_bytes();
            s.write_all(&[0x05, 0x01, 0x00, 0x01, 127, 0, 0, 1, port_b[0], port_b[1]])
                .await
                .unwrap();
            let mut rep = [0u8; 10];
            s.read_exact(&mut rep).await.unwrap();
            assert_eq!(rep[1], 0x00);
            let mut payload = [0u8; 6];
            s.read_exact(&mut payload).await.unwrap();
            assert_eq!(&payload, b"abcdef");
            s
        };

        // First two connections should balance across net-a and net-b.
        let s1 = connect_once(target_port).await;
        let s2 = connect_once(target_port).await;
        let snap = balancer.snapshot();
        assert_eq!(snap.interfaces.iter().map(|i| i.rx_bytes).sum::<u64>(), 12);
        assert_eq!(
            snap.interfaces
                .iter()
                .map(|i| i.active_connections)
                .sum::<u32>(),
            2
        );
        drop((s1, s2));

        // Restricting to net-a routes subsequent connection only via 127.0.0.1.
        balancer.set_interfaces(Some(vec!["net-a".into()]));
        let s3 = connect_once(target_port).await;
        drop(s3);

        srv.await.unwrap();
        let ips = seen.lock().unwrap().clone();
        assert_eq!(ips.len(), 3);
        let distinct: HashSet<IpAddr> = ips[0..2].iter().copied().collect();
        assert_eq!(distinct.len(), 2, "expected both interfaces used: {ips:?}");
        assert_eq!(ips[2], IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)));
    }

    #[tokio::test]
    async fn socks5_balancer_does_not_cooldown_nic_on_dead_peers() {
        let live_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let live_port = live_listener.local_addr().unwrap().port();
        let live_srv = tokio::spawn(async move {
            let (mut sock, _) = live_listener.accept().await.unwrap();
            sock.write_all(b"ok").await.unwrap();
        });

        // Allocate closed port by dropping listener immediately.
        let dead_port = {
            let dead = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
            dead.local_addr().unwrap().port()
        };

        let mon = NetworkMonitor::new();
        let if_a = mk_iface("net-a", vec![Ipv4Addr::new(127, 0, 0, 1)], true);
        let if_b = mk_iface("net-b", vec![Ipv4Addr::new(127, 0, 0, 2)], true);
        mon.set_test_interfaces(Some(vec![if_a, if_b])).await;

        let balancer = mon.start_socks_balancer().await.unwrap();
        let proxy_addr = balancer.proxy_url().trim_start_matches("socks5://");

        // Six concurrent failed peer dials must complete in a single Windows connect-refused window (~2s)
        // without cross-NIC serial retries or triggering a NIC cooldown / degraded lockout.
        let t0 = Instant::now();
        let mut set = tokio::task::JoinSet::new();
        for _ in 0..6 {
            let addr = proxy_addr.to_string();
            set.spawn(async move {
                let mut s = TcpStream::connect(&addr).await.unwrap();
                s.write_all(&[0x05, 0x01, 0x00]).await.unwrap();
                let mut r = [0u8; 2];
                s.read_exact(&mut r).await.unwrap();
                let port_b = dead_port.to_be_bytes();
                s.write_all(&[0x05, 0x01, 0x00, 0x01, 127, 0, 0, 1, port_b[0], port_b[1]])
                    .await
                    .unwrap();
                let mut rep = [0u8; 10];
                s.read_exact(&mut rep).await.unwrap();
                assert_ne!(rep[1], 0x00);
            });
        }
        while let Some(res) = set.join_next().await {
            res.unwrap();
        }
        assert!(
            t0.elapsed() < Duration::from_secs(4),
            "dead peer dials stalled too long: {:?}",
            t0.elapsed()
        );

        let snap = balancer.snapshot();
        assert!(
            snap.interfaces.iter().all(|i| !i.degraded),
            "dead peers must not immediately mark interfaces degraded: {:?}",
            snap.interfaces
        );

        // Next live peer connects cleanly through the balancer without any cooldown delay.
        let mut s = TcpStream::connect(proxy_addr).await.unwrap();
        s.write_all(&[0x05, 0x01, 0x00]).await.unwrap();
        let mut r = [0u8; 2];
        s.read_exact(&mut r).await.unwrap();
        let port_b = live_port.to_be_bytes();
        s.write_all(&[0x05, 0x01, 0x00, 0x01, 127, 0, 0, 1, port_b[0], port_b[1]])
            .await
            .unwrap();
        let mut rep = [0u8; 10];
        s.read_exact(&mut rep).await.unwrap();
        assert_eq!(rep[1], 0x00);
        let mut ok = [0u8; 2];
        s.read_exact(&mut ok).await.unwrap();
        assert_eq!(&ok, b"ok");
        live_srv.await.unwrap();
    }

    #[tokio::test]
    async fn socks5_balancer_does_not_starve_degraded_adapter_when_other_is_busy() {
        let live_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let live_port = live_listener.local_addr().unwrap().port();
        let seen = Arc::new(Mutex::new(Vec::<IpAddr>::new()));
        let seen_srv = Arc::clone(&seen);
        let srv = tokio::spawn(async move {
            let mut handlers = Vec::new();
            for _ in 0..4 {
                let (mut sock, peer) = live_listener.accept().await.unwrap();
                seen_srv.lock().unwrap().push(peer.ip());
                handlers.push(tokio::spawn(async move {
                    sock.write_all(b"ok").await.unwrap();
                    let mut tmp = [0u8; 1];
                    let _ = sock.read(&mut tmp).await;
                }));
            }
            for h in handlers {
                let _ = h.await;
            }
        });

        let mon = NetworkMonitor::new();
        let if_a = mk_iface("net-a", vec![Ipv4Addr::new(127, 0, 0, 1)], true);
        let if_b = mk_iface("net-b", vec![Ipv4Addr::new(127, 0, 0, 2)], true);
        mon.set_test_interfaces(Some(vec![if_a, if_b])).await;

        let balancer = mon.start_socks_balancer().await.unwrap();
        // Hold one active tunnel on net-b and simulate net-a having aged out / hit failed dials.
        {
            let st_a = balancer.inner.get_or_init_iface("net-a");
            st_a.dials_since_ok
                .store(UNREACHABLE_AFTER_DIALS, Ordering::Relaxed);
            st_a.last_answered_ms.store(0, Ordering::Relaxed);
            let st_b = balancer.inner.get_or_init_iface("net-b");
            st_b.active_conns.store(3, Ordering::Relaxed);
        }

        let snap_before = balancer.snapshot();
        assert!(
            snap_before
                .interfaces
                .iter()
                .find(|i| i.iface_id == "net-a")
                .unwrap()
                .degraded,
            "net-a should initially report degraded"
        );

        // Next peer dial must probe net-a (127.0.0.1) rather than starving it behind busy net-b.
        let proxy_addr = balancer.proxy_url().trim_start_matches("socks5://");
        let mut s = TcpStream::connect(proxy_addr).await.unwrap();
        s.write_all(&[0x05, 0x01, 0x00]).await.unwrap();
        let mut r = [0u8; 2];
        s.read_exact(&mut r).await.unwrap();
        let port_b = live_port.to_be_bytes();
        s.write_all(&[0x05, 0x01, 0x00, 0x01, 127, 0, 0, 1, port_b[0], port_b[1]])
            .await
            .unwrap();
        let mut rep = [0u8; 10];
        s.read_exact(&mut rep).await.unwrap();
        assert_eq!(rep[1], 0x00);
        let mut ok = [0u8; 2];
        s.read_exact(&mut ok).await.unwrap();
        assert_eq!(&ok, b"ok");

        let snap_after = balancer.snapshot();
        assert!(
            !snap_after
                .interfaces
                .iter()
                .find(|i| i.iface_id == "net-a")
                .unwrap()
                .degraded,
            "successful probe must clear degraded state immediately"
        );
        assert_eq!(seen.lock().unwrap()[0], IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)));
        drop(s);
        srv.abort();
    }
}
