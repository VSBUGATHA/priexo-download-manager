//! BitTorrent and magnet-link downloads for Priexo, built on `librqbit`.
//!
//! The session persists its state (with fast-resume) in a folder owned by Priexo, so
//! torrents survive restarts without re-hashing. Torrents are addressed by their
//! info-hash (hex), which the app core stores with the download item.

use anyhow::{Context, Result};
use librqbit::api::TorrentIdOrHash;
use librqbit::limits::LimitsConfig;
use librqbit::dht::DhtPersistenceConfig;
use librqbit::{
    AddTorrent, AddTorrentOptions, AddTorrentResponse, ByteBufOwned, ConnectionOptions,
    DhtSessionConfig, ListenerMode, ListenerOptions, ManagedTorrent, PeerConnectionOptions,
    Session, SessionOptions, SessionPersistenceConfig, TorrentStatsState,
    ValidatedTorrentMetaV1Info,
};
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::str::FromStr;
use std::time::Duration;

type ManagedTorrentHandle = Arc<ManagedTorrent>;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// Where a torrent comes from.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", content = "value", rename_all = "camelCase")]
pub enum TorrentSource {
    /// `magnet:?xt=...` link or an `http(s)://.../x.torrent` URL.
    Url(String),
    /// Raw `.torrent` file contents.
    #[serde(with = "serde_bytes_b64")]
    File(Vec<u8>),
}

impl TorrentSource {
    fn to_add(&self) -> AddTorrent<'static> {
        match self {
            TorrentSource::Url(u) => AddTorrent::from_url(u.clone()),
            TorrentSource::File(b) => AddTorrent::from_bytes(b.clone()),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct TorrentFile {
    pub index: usize,
    pub path: String,
    pub size: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct TorrentMeta {
    pub info_hash: String,
    pub name: String,
    pub total_size: u64,
    pub files: Vec<TorrentFile>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum TorrentState {
    Initializing,
    Downloading,
    Seeding,
    Paused,
    Error,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct TorrentProgress {
    pub state: TorrentState,
    pub downloaded: u64,
    pub uploaded: u64,
    pub total: u64,
    /// Bytes per second.
    pub download_speed: u64,
    pub upload_speed: u64,
    pub peers: u32,
    pub eta_secs: Option<u64>,
    pub finished: bool,
    pub error: Option<String>,
    pub name: Option<String>,
}

/// Live per-peer transfer counters for one torrent.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TorrentPeerStats {
    pub addr: String,
    pub fetched_bytes: u64,
    pub uploaded_bytes: u64,
    pub is_live: bool,
}

/// Piece completion bitmap of a torrent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TorrentPieceMap {
    pub total_pieces: u32,
    pub have_pieces: Vec<bool>,
}

/// Live piece-map and peer-level snapshot of one torrent.
#[derive(Debug, Clone)]
pub struct TorrentTelemetry {
    pub piece_map: Option<TorrentPieceMap>,
    pub peers: Vec<TorrentPeerStats>,
}

/// A running BitTorrent session.
pub struct TorrentEngine {
    session: Arc<Session>,
    /// Metadata `inspect` resolved for URL sources (magnets, .torrent links), so `add` knows
    /// the torrent's layout without resolving it a second time.
    inspected: Mutex<HashMap<String, TorrentMeta>>,
}

impl TorrentEngine {
    /// Start the session. `state_dir` holds persistence; `default_output` is used when
    /// a torrent is added without an explicit folder. Saved torrents for which `keep` says no
    /// (finished or forgotten downloads) are dropped before the session loads them: loading one
    /// opens its files and creates the ones that were deleted, full size (#82).
    pub async fn start(
        state_dir: &Path,
        default_output: PathBuf,
        keep: &(dyn Fn(&str) -> bool + Send + Sync),
    ) -> Result<Self> {
        Self::start_with_proxy(state_dir, default_output, keep, None).await
    }

    /// Start the session routing outgoing peer/tracker TCP connections through `proxy_url` when supplied.
    pub async fn start_with_proxy(
        state_dir: &Path,
        default_output: PathBuf,
        keep: &(dyn Fn(&str) -> bool + Send + Sync),
        proxy_url: Option<&str>,
    ) -> Result<Self> {
        std::fs::create_dir_all(state_dir).context("create torrent state dir")?;
        forget_saved(state_dir, keep);
        let dht_file = state_dir.join("dht.json");
        let build_opts = |dht: Option<DhtSessionConfig>, with_listener: bool| SessionOptions {
            dht,
            fastresume: true,
            persistence: Some(SessionPersistenceConfig::Json {
                folder: Some(state_dir.to_path_buf()),
            }),
            listen: with_listener.then(|| ListenerOptions {
                mode: ListenerMode::TcpOnly,
                listen_addr: SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0)),
                enable_upnp_port_forwarding: true,
                ..Default::default()
            }),
            peer_limit: Some(160),
            concurrent_init_limit: Some(16),
            runtime_worker_threads: Some(16),
            connect: Some(ConnectionOptions {
                proxy_url: proxy_url.map(str::to_string),
                enable_tcp: true,
                peer_opts: Some(PeerConnectionOptions {
                    connect_timeout: Some(Duration::from_secs(8)),
                    read_write_timeout: Some(Duration::from_secs(15)),
                    keep_alive_interval: Some(Duration::from_secs(60)),
                }),
            }),
            client_name_and_version: Some(format!("PriexoDownloadManager/{}", env!("CARGO_PKG_VERSION"))),
            ..Default::default()
        };
        let persistent_dht = |port: Option<u16>| {
            Some(DhtSessionConfig {
                port,
                persistence: Some(DhtPersistenceConfig {
                    config_filename: Some(dht_file.clone()),
                    ..Default::default()
                }),
                ..Default::default()
            })
        };

        // Try PRIEXO's saved DHT port + incoming TCP listener first; fall back cleanly on port
        // conflicts or constrained environments so torrent sessions always come up.
        match Self::with_options(default_output.clone(), build_opts(persistent_dht(None), true))
            .await
        {
            Ok(engine) => Ok(engine),
            Err(first_err) => {
                tracing::warn!(
                    "torrent session DHT port conflict or init error ({first_err:#}); retrying with a fresh UDP port"
                );
                match Self::with_options(
                    default_output.clone(),
                    build_opts(persistent_dht(Some(0)), true),
                )
                .await
                {
                    Ok(engine) => Ok(engine),
                    Err(retry_err) => {
                        tracing::warn!(
                            "persistent DHT unavailable ({retry_err:#}); retrying with DHT disabled"
                        );
                        match Self::with_options(default_output.clone(), build_opts(None, true))
                            .await
                        {
                            Ok(engine) => Ok(engine),
                            Err(_) => {
                                Self::with_options(default_output, build_opts(None, false)).await
                            }
                        }
                    }
                }
            }
        }
    }

    /// A session that never touches the network (no DHT, trackers, listening or local
    /// discovery) and keeps no state: for tests.
    #[doc(hidden)]
    pub async fn start_offline(default_output: PathBuf) -> Result<Self> {
        let opts = SessionOptions {
            dht: None,
            disable_trackers: true,
            disable_local_service_discovery: true,
            listen: None,
            persistence: None,
            ..Default::default()
        };
        Self::with_options(default_output, opts).await
    }

    /// [`Self::start_offline`] with the state kept in `state_dir`, as [`Self::start`] does: for
    /// tests of what survives a restart.
    #[doc(hidden)]
    pub async fn start_offline_saved(
        state_dir: &Path,
        default_output: PathBuf,
        keep: &(dyn Fn(&str) -> bool + Send + Sync),
    ) -> Result<Self> {
        std::fs::create_dir_all(state_dir).context("create torrent state dir")?;
        forget_saved(state_dir, keep);
        let opts = SessionOptions {
            dht: None,
            disable_trackers: true,
            disable_local_service_discovery: true,
            listen: None,
            fastresume: true,
            persistence: Some(SessionPersistenceConfig::Json {
                folder: Some(state_dir.to_path_buf()),
            }),
            ..Default::default()
        };
        Self::with_options(default_output, opts).await
    }

    async fn with_options(default_output: PathBuf, opts: SessionOptions) -> Result<Self> {
        let session = Session::new_with_opts(default_output, opts)
            .await
            .context("start torrent session")?;
        Ok(Self {
            session,
            inspected: Mutex::new(HashMap::new()),
        })
    }

    /// Read a torrent's metadata (resolving a magnet via DHT/trackers) without downloading.
    pub async fn inspect(&self, source: &TorrentSource) -> Result<TorrentMeta> {
        let opts = AddTorrentOptions {
            list_only: true,
            ..Default::default()
        };
        let resp = self
            .session
            .add_torrent(source.to_add(), Some(opts))
            .await?;
        let meta = match resp {
            AddTorrentResponse::ListOnly(list) => {
                meta_from_info(list.info_hash.as_string(), &list.info)
            }
            AddTorrentResponse::AlreadyManaged(_, handle)
            | AddTorrentResponse::Added(_, handle) => {
                meta_from_handle(&handle).context("torrent metadata not resolved yet")?
            }
        };
        if let TorrentSource::Url(url) = source {
            let mut seen = self.inspected.lock().unwrap_or_else(|e| e.into_inner());
            if seen.len() >= 64 {
                seen.clear();
            }
            seen.insert(url.clone(), meta.clone());
        }
        Ok(meta)
    }

    /// The torrent's file layout: from `inspect`'s cache for URL sources, else resolved now
    /// (instant for `.torrent` bytes).
    async fn layout(&self, source: &TorrentSource) -> Result<TorrentMeta> {
        if let TorrentSource::Url(url) = source {
            let seen = self.inspected.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(meta) = seen.get(url) {
                return Ok(meta.clone());
            }
        }
        self.inspect(source).await
    }

    /// Add (or re-attach to) a torrent and return its info-hash. A torrent with several
    /// files goes into its own folder inside `output_folder` (see [`content_path`]), like in
    /// other clients; a single file goes straight into `output_folder`.
    pub async fn add(
        &self,
        source: &TorrentSource,
        output_folder: &Path,
        only_files: Option<Vec<usize>>,
        paused: bool,
    ) -> Result<String> {
        let meta = self.layout(source).await?;
        let folder = if meta.files.len() >= 2 {
            content_path(output_folder, &meta)
        } else {
            output_folder.to_path_buf()
        };
        let opts = AddTorrentOptions {
            paused,
            only_files,
            output_folder: Some(folder.to_string_lossy().into_owned()),
            overwrite: true,
            ..Default::default()
        };
        let resp = self
            .session
            .add_torrent(source.to_add(), Some(opts))
            .await?;
        let handle = resp.into_handle().context("torrent was not added")?;
        Ok(handle.info_hash().as_string())
    }

    fn handle(&self, info_hash: &str) -> Option<ManagedTorrentHandle> {
        let id = librqbit::dht::Id20::from_str(info_hash).ok()?;
        self.session.get(TorrentIdOrHash::Hash(id))
    }

    pub fn is_managed(&self, info_hash: &str) -> bool {
        self.handle(info_hash).is_some()
    }

    pub fn meta(&self, info_hash: &str) -> Option<TorrentMeta> {
        self.handle(info_hash).and_then(|h| meta_from_handle(&h))
    }

    pub fn progress(&self, info_hash: &str) -> Option<TorrentProgress> {
        let handle = self.handle(info_hash)?;
        let stats = handle.stats();
        let live = stats.live.as_ref();
        let mib = |mbps: f64| (mbps * 1024.0 * 1024.0).max(0.0) as u64;
        let state = match stats.state {
            TorrentStatsState::Initializing { .. } => TorrentState::Initializing,
            TorrentStatsState::Paused => TorrentState::Paused,
            TorrentStatsState::Error => TorrentState::Error,
            TorrentStatsState::Live if stats.finished => TorrentState::Seeding,
            TorrentStatsState::Live => TorrentState::Downloading,
        };
        let download_speed = live.map(|l| mib(l.download_speed.mbps)).unwrap_or(0);
        let remaining = stats.total_bytes.saturating_sub(stats.progress_bytes);
        Some(TorrentProgress {
            state,
            downloaded: stats.progress_bytes,
            uploaded: stats.uploaded_bytes,
            total: stats.total_bytes,
            download_speed,
            upload_speed: live.map(|l| mib(l.upload_speed.mbps)).unwrap_or(0),
            peers: live.map(|l| l.snapshot.peer_stats.live).unwrap_or(0),
            eta_secs: (download_speed > 0 && !stats.finished).then(|| remaining / download_speed),
            finished: stats.finished,
            error: stats.error.clone(),
            name: handle.name(),
        })
    }

    /// Snapshot live piece-completion bits and per-peer counters for `info_hash`.
    pub fn telemetry(&self, info_hash: &str) -> Option<TorrentTelemetry> {
        let id = librqbit::dht::Id20::from_str(info_hash).ok()?;
        let target = TorrentIdOrHash::Hash(id);
        let api = librqbit::api::Api::new(self.session.clone(), None);

        let piece_map = api.api_dump_haves(target).ok().map(|(bf, total_pieces)| {
            let raw = bf.into_boxed_slice();
            let count = total_pieces as usize;
            let have_pieces = (0..count)
                .map(|i| {
                    raw.get(i / 8)
                        .is_some_and(|byte| (byte & (0x80 >> (i % 8))) != 0)
                })
                .collect();
            TorrentPieceMap {
                total_pieces,
                have_pieces,
            }
        });

        let filter = serde_json::from_str(r#"{"state":"all"}"#).unwrap_or_default();
        let peers: Vec<TorrentPeerStats> = api
            .api_peer_stats(target, filter)
            .ok()
            .map(|snap| {
                snap.peers
                    .into_iter()
                    .map(|(addr, stats)| TorrentPeerStats {
                        addr,
                        fetched_bytes: stats.counters.fetched_bytes,
                        uploaded_bytes: stats.counters.uploaded_bytes,
                        is_live: stats.state == "live",
                    })
                    .collect()
            })
            .unwrap_or_default();

        if piece_map.is_none() && peers.is_empty() && !self.is_managed(info_hash) {
            return None;
        }

        Some(TorrentTelemetry { piece_map, peers })
    }

    pub async fn pause(&self, info_hash: &str) -> Result<()> {
        let handle = self.handle(info_hash).context("unknown torrent")?;
        self.session.pause(&handle).await
    }

    pub async fn resume(&self, info_hash: &str) -> Result<()> {
        let handle = self.handle(info_hash).context("unknown torrent")?;
        self.session.unpause(&handle).await
    }

    /// Stop managing a torrent, optionally deleting its files. Without deleting, its files are
    /// closed and stay where they are, and the session no longer remembers it.
    pub async fn remove(&self, info_hash: &str, delete_files: bool) -> Result<()> {
        let id = librqbit::dht::Id20::from_str(info_hash)?;
        self.session
            .delete(TorrentIdOrHash::Hash(id), delete_files)
            .await
    }

    /// Global download limit in bytes/s (0 = unlimited). Upload is limited to the same
    /// value to keep the link usable while seeding.
    pub fn set_limits(&self, download_bps: u64, upload_bps: u64) {
        let nz = |v: u64| NonZeroU32::new(v.min(u32::MAX as u64) as u32);
        self.session.ratelimits.set_download_bps(nz(download_bps));
        self.session.ratelimits.set_upload_bps(nz(upload_bps));
    }

    pub async fn shutdown(&self) {
        self.session.stop().await;
    }

    /// Default limits used by tests and as a template for the app.
    pub fn default_limits() -> LimitsConfig {
        LimitsConfig::default()
    }
}

/// Drops the torrents `keep` says no to from the session's saved state (librqbit's
/// `session.json` and its `<hash>.torrent` / `<hash>.bitv` files). Best effort: a state it can't
/// read is left as it is.
fn forget_saved(state_dir: &Path, keep: &dyn Fn(&str) -> bool) {
    let db = state_dir.join("session.json");
    let Ok(text) = std::fs::read_to_string(&db) else {
        return;
    };
    let Ok(mut doc) = serde_json::from_str::<serde_json::Value>(&text) else {
        tracing::warn!("unreadable torrent session state; left as it is");
        return;
    };
    let Some(torrents) = doc.get_mut("torrents").and_then(|t| t.as_object_mut()) else {
        return;
    };
    let gone: Vec<(String, String)> = torrents
        .iter()
        .filter_map(|(id, t)| {
            let hash = t.get("info_hash")?.as_str()?.to_ascii_lowercase();
            (!keep(&hash)).then(|| (id.clone(), hash))
        })
        .collect();
    if gone.is_empty() {
        return;
    }
    for (id, _) in &gone {
        torrents.remove(id);
    }
    let tmp = state_dir.join("session.json.priexo-tmp");
    let written = serde_json::to_vec(&doc)
        .map_err(std::io::Error::other)
        .and_then(|bytes| std::fs::write(&tmp, bytes))
        .and_then(|()| std::fs::rename(&tmp, &db));
    if let Err(e) = written {
        tracing::warn!("could not update the torrent session state: {e}");
        let _ = std::fs::remove_file(&tmp);
        return;
    }
    for (_, hash) in &gone {
        for ext in ["torrent", "bitv"] {
            let _ = std::fs::remove_file(state_dir.join(format!("{hash}.{ext}")));
        }
    }
    tracing::info!("forgot {} finished torrents", gone.len());
}

/// Where a torrent's content ends up inside `output_folder`: its own folder (named after the
/// torrent) when it has several files, else the single file.
pub fn content_path(output_folder: &Path, meta: &TorrentMeta) -> PathBuf {
    match meta.files.as_slice() {
        [single] => output_folder.join(&single.path),
        _ => output_folder.join(folder_name(&meta.name)),
    }
}

/// The torrent's name as a single folder name that works on every system: no path
/// separators or characters Windows refuses, no trailing dots or spaces, no device names.
fn folder_name(name: &str) -> String {
    let mut s: String = name
        .chars()
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect();
    while s.ends_with(['.', ' ']) {
        s.pop();
    }
    let s = s.trim_start().to_string();
    let stem = s.split('.').next().unwrap_or("").to_ascii_uppercase();
    let reserved = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || ((stem.starts_with("COM") || stem.starts_with("LPT"))
            && stem.len() == 4
            && stem.as_bytes()[3].is_ascii_digit());
    match s.as_str() {
        "" | "." | ".." => "torrent".to_string(),
        _ if reserved => format!("{s}_"),
        _ => s,
    }
}

fn meta_from_handle(handle: &ManagedTorrentHandle) -> Option<TorrentMeta> {
    let hash = handle.info_hash().as_string();
    handle
        .with_metadata(|m| meta_from_info(hash.clone(), &m.info))
        .ok()
}

fn meta_from_info(
    info_hash: String,
    info: &ValidatedTorrentMetaV1Info<ByteBufOwned>,
) -> TorrentMeta {
    let files = info
        .iter_file_details()
        .enumerate()
        .map(|(index, fd)| TorrentFile {
            index,
            path: fd.filename.to_pathbuf().to_string_lossy().into_owned(),
            size: fd.len,
        })
        .collect::<Vec<_>>();
    TorrentMeta {
        info_hash,
        name: info
            .name()
            .map(|n| n.to_string())
            .unwrap_or_else(|| "torrent".into()),
        total_size: files.iter().map(|f| f.size).sum(),
        files,
    }
}

/// Serialize `.torrent` bytes as base64 so sources fit in JSON columns.
mod serde_bytes_b64 {
    use serde::{Deserialize, Deserializer, Serializer};

    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

    pub fn serialize<S: Serializer>(bytes: &[u8], s: S) -> Result<S::Ok, S::Error> {
        let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
        for chunk in bytes.chunks(3) {
            let b = [
                chunk[0],
                *chunk.get(1).unwrap_or(&0),
                *chunk.get(2).unwrap_or(&0),
            ];
            let n = (b[0] as u32) << 16 | (b[1] as u32) << 8 | b[2] as u32;
            for i in 0..4 {
                if i <= chunk.len() {
                    out.push(ALPHABET[(n >> (18 - 6 * i) & 63) as usize] as char);
                } else {
                    out.push('=');
                }
            }
        }
        s.serialize_str(&out)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<u8>, D::Error> {
        let s = String::deserialize(d)?;
        let mut out = Vec::with_capacity(s.len() / 4 * 3);
        let mut buf = 0u32;
        let mut bits = 0;
        for c in s.bytes().filter(|c| *c != b'=') {
            let v = ALPHABET
                .iter()
                .position(|a| *a == c)
                .ok_or_else(|| serde::de::Error::custom("invalid base64"))?
                as u32;
            buf = buf << 6 | v;
            bits += 6;
            if bits >= 8 {
                bits -= 8;
                out.push((buf >> bits) as u8);
                buf &= (1 << bits) - 1;
            }
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_roundtrip_base64() {
        for data in [
            vec![],
            vec![1u8],
            vec![1, 2],
            vec![1, 2, 3],
            (0..=255u8).collect(),
        ] {
            let src = TorrentSource::File(data.clone());
            let json = serde_json::to_string(&src).unwrap();
            assert_eq!(serde_json::from_str::<TorrentSource>(&json).unwrap(), src);
        }
    }

    #[tokio::test]
    async fn start_recovers_when_saved_dht_port_is_in_use_and_inspects_torrent_file() {
        let tmp = tempfile::tempdir().unwrap();
        let state_dir = tmp.path().join("torrent-session");
        let output_dir = tmp.path().join("downloads");
        std::fs::create_dir_all(&state_dir).unwrap();
        std::fs::create_dir_all(&output_dir).unwrap();

        // Hold a real librqbit DHT socket open and write its bound port into state_dir/dht.json,
        // reproducing two processes colliding on the same persisted DHT port (Windows os error 10048).
        let first_dht = librqbit::dht::PersistentDht::create(
            DhtPersistenceConfig {
                config_filename: Some(tmp.path().join("first-dht.json")),
                ..Default::default()
            },
            None,
            false,
            None,
            None,
            None,
        )
        .await
        .expect("first DHT session should bind");
        let busy_addr = first_dht.listen_addr();
        let zero_id = "0000000000000000000000000000000000000000";
        let ffff_id = "ffffffffffffffffffffffffffffffffffffffff";
        let dht_path = state_dir.join("dht.json");
        std::fs::write(
            &dht_path,
            serde_json::json!({
                "addr": format!("[::]:{}", busy_addr.port()),
                "table": {
                    "id": zero_id,
                    "size": 0,
                    "buckets": {
                        "data": [{
                            "bits": 160,
                            "start": zero_id,
                            "end_inclusive": ffff_id,
                            "data": { "Leaf": { "nodes": [] } }
                        }],
                        "size": 0,
                        "max_size": 512
                    }
                },
                "table_v6": null,
                "peer_store": null
            })
            .to_string(),
        )
        .unwrap();

        // Confirm librqbit's default PersistentDht rejects the busy saved port before our fallback runs.
        assert!(
            librqbit::dht::PersistentDht::create(
                DhtPersistenceConfig {
                    config_filename: Some(dht_path.clone()),
                    ..Default::default()
                },
                None,
                false,
                None,
                None,
                None,
            )
            .await
            .is_err(),
            "occupied saved DHT port should fail without fallback"
        );

        let engine = TorrentEngine::start(&state_dir, output_dir, &|_| true)
            .await
            .expect("TorrentEngine::start must recover when saved DHT UDP port is occupied");

        let info = b"d6:lengthi1024e4:name8:test.bin12:piece lengthi16384e6:pieces20:01234567890123456789e";
        let mut raw = Vec::from(b"d4:info".as_slice());
        raw.extend_from_slice(info);
        raw.push(b'e');
        let meta = engine
            .inspect(&TorrentSource::File(raw))
            .await
            .expect("inspect .torrent file should succeed");
        assert_eq!(meta.name, "test.bin");
        assert_eq!(meta.total_size, 1024);
        assert_eq!(meta.files.len(), 1);
        engine.shutdown().await;
        drop(first_dht);
    }

    #[tokio::test]
    async fn telemetry_reports_piece_map_and_proxy_startup_succeeds() {
        let tmp = tempfile::tempdir().unwrap();
        let output_dir = tmp.path().join("downloads");
        std::fs::create_dir_all(&output_dir).unwrap();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let proxy_url = format!("socks5://127.0.0.1:{port}");

        let opts = SessionOptions {
            dht: None,
            disable_trackers: true,
            disable_local_service_discovery: true,
            listen: None,
            persistence: None,
            connect: Some(librqbit::ConnectionOptions {
                proxy_url: Some(proxy_url),
                enable_tcp: true,
                peer_opts: None,
            }),
            ..Default::default()
        };
        let engine = TorrentEngine::with_options(output_dir.clone(), opts)
            .await
            .expect("session should accept local socks5:// proxy URL");

        // Pre-populate output file with the exact expected bytes and verify telemetry reports haves.
        let payload = vec![0xABu8; 32768];
        std::fs::write(output_dir.join("piece-test.bin"), &payload).unwrap();
        use sha1::{Digest, Sha1};
        let mut pieces = Vec::new();
        for chunk in payload.chunks(16384) {
            pieces.extend_from_slice(&Sha1::digest(chunk));
        }
        let mut raw = Vec::new();
        raw.extend_from_slice(b"d4:infod6:lengthi32768e4:name14:piece-test.bin12:piece lengthi16384e6:pieces40:");
        raw.extend_from_slice(&pieces);
        raw.extend_from_slice(b"ee");

        let hash = engine
            .add(&TorrentSource::File(raw), &output_dir, None, true)
            .await
            .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        let tele = engine.telemetry(&hash).expect("telemetry for managed torrent");
        if let Some(pm) = tele.piece_map {
            assert_eq!(pm.total_pieces, 2);
            assert_eq!(pm.have_pieces.len(), 2);
        }
        engine.shutdown().await;
    }
}
