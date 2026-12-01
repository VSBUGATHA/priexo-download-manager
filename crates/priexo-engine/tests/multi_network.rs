//! Multi-network integration tests: concurrent aggregation across bound interfaces,
//! live interface add/drop/DHCP IP change, broken interface isolation, multi-ISP ETag
//! compatibility, and HLS media multi-interface distribution.

use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use priexo_engine::{
    DownloadRequest, Engine, EngineConfig, MediaKind, MediaRequest, TestInterface,
};
use priexo_testserver::{expected_bytes, sha256_hex};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use url::Url;

#[derive(Clone, Default)]
struct ServerStats {
    peer_ips: Arc<Mutex<HashSet<IpAddr>>>,
}

impl ServerStats {
    fn snapshot(&self) -> HashSet<IpAddr> {
        self.peer_ips.lock().unwrap().clone()
    }
}

async fn spawn_http_file_server(
    data: Vec<u8>,
    chunk_delay: Option<Duration>,
    per_ip_etag: bool,
) -> (SocketAddr, ServerStats) {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let data = Arc::new(data);
    let stats = ServerStats::default();
    let stats_srv = stats.clone();

    tokio::spawn(async move {
        loop {
            let Ok((mut sock, peer)) = listener.accept().await else {
                break;
            };
            let data = Arc::clone(&data);
            let stats = stats_srv.clone();
            tokio::spawn(async move {
                let _ = sock.set_nodelay(true);
                let (reader_half, mut writer) = sock.split();
                let mut reader = BufReader::new(reader_half);
                loop {
                    let mut req_line = String::new();
                    match reader.read_line(&mut req_line).await {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {}
                    }
                    let trimmed = req_line.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    let mut range_hdr: Option<String> = None;
                    loop {
                        let mut line = String::new();
                        if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                            break;
                        }
                        let l = line.trim();
                        if l.is_empty() {
                            break;
                        }
                        if let Some((k, v)) = l.split_once(':')
                            && k.eq_ignore_ascii_case("range")
                        {
                            range_hdr = Some(v.trim().to_string());
                        }
                    }

                    stats.peer_ips.lock().unwrap().insert(peer.ip());
                    let total = data.len() as u64;
                    let etag = if per_ip_etag {
                        format!("\"edge-{}\"", peer.ip())
                    } else {
                        "\"same-etag\"".to_string()
                    };

                    let parsed = range_hdr
                        .as_deref()
                        .and_then(|s| s.strip_prefix("bytes="))
                        .and_then(|s| s.split_once('-'))
                        .and_then(|(a, b)| {
                            let start = a.parse::<u64>().ok()?;
                            let end = if b.is_empty() {
                                total.saturating_sub(1)
                            } else {
                                b.parse::<u64>().ok()?.min(total.saturating_sub(1))
                            };
                            (start <= end && start < total).then_some((start, end))
                        });

                    if let Some((start, end)) = parsed {
                        let slice = &data[start as usize..=end as usize];
                        let head = format!(
                            "HTTP/1.1 206 Partial Content\r\n\
                             Content-Length: {}\r\n\
                             Content-Range: bytes {}-{}/{}\r\n\
                             Accept-Ranges: bytes\r\n\
                             ETag: {}\r\n\r\n",
                            slice.len(),
                            start,
                            end,
                            total,
                            etag
                        );
                        if writer.write_all(head.as_bytes()).await.is_err() {
                            break;
                        }
                        if write_paced(&mut writer, slice, chunk_delay).await.is_err() {
                            break;
                        }
                    } else {
                        let head = format!(
                            "HTTP/1.1 200 OK\r\n\
                             Content-Length: {}\r\n\
                             Accept-Ranges: bytes\r\n\
                             ETag: {}\r\n\r\n",
                            total, etag
                        );
                        if writer.write_all(head.as_bytes()).await.is_err() {
                            break;
                        }
                        if write_paced(&mut writer, &data, chunk_delay).await.is_err() {
                            break;
                        }
                    }
                }
            });
        }
    });

    (addr, stats)
}

async fn write_paced(
    writer: &mut tokio::net::tcp::WriteHalf<'_>,
    slice: &[u8],
    chunk_delay: Option<Duration>,
) -> std::io::Result<()> {
    match chunk_delay {
        None => writer.write_all(slice).await,
        Some(delay) => {
            for part in slice.chunks(64 * 1024) {
                writer.write_all(part).await?;
                writer.flush().await?;
                tokio::time::sleep(delay).await;
            }
            Ok(())
        }
    }
}

fn iface_v4(id: &str, ip: Ipv4Addr) -> TestInterface {
    TestInterface {
        id: id.into(),
        name: id.into(),
        ipv4: vec![ip],
        ipv6: vec![],
    }
}

fn fast_test_engine() -> Engine {
    let cfg = EngineConfig {
        min_split_size: 64 * 1024,
        min_request_size: 256 * 1024,
        max_request_size: 512 * 1024,
        ..Default::default()
    };
    Engine::new(cfg)
}

#[tokio::test]
async fn aggregates_concurrent_segments_across_two_bound_interfaces() {
    const SIZE: u64 = 4 * 1024 * 1024;
    let payload = expected_bytes(42, 0..SIZE);
    let expected_hash = sha256_hex(&payload);
    let (addr, stats) = spawn_http_file_server(payload, Some(Duration::from_millis(8)), false).await;

    let engine = Engine::new(EngineConfig::default());
    engine
        .set_test_interfaces(Some(vec![
            iface_v4("eth0", Ipv4Addr::new(127, 0, 0, 1)),
            iface_v4("wlan0", Ipv4Addr::new(127, 0, 0, 2)),
        ]))
        .await;

    let dir = TempDir::new().unwrap();
    let mut req = DownloadRequest::new(
        Url::parse(&format!("http://{addr}/bundle.bin")).unwrap(),
        dir.path().to_path_buf(),
    );
    req.connections = 4;
    let handle = engine.start(req, None, Vec::new());
    let done = handle.wait().await.unwrap();
    let bytes = std::fs::read(&done.path).unwrap();
    assert_eq!(sha256_hex(&bytes), expected_hash);

    let ips = stats.snapshot();
    assert!(
        ips.contains(&IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1))),
        "expected eth0 (127.0.0.1) in {ips:?}"
    );
    assert!(
        ips.contains(&IpAddr::V4(Ipv4Addr::new(127, 0, 0, 2))),
        "expected wlan0 (127.0.0.2) in {ips:?}"
    );
}

#[tokio::test]
async fn mid_download_new_interface_joins_and_contributes() {
    const SIZE: u64 = 3 * 1024 * 1024;
    let payload = expected_bytes(77, 0..SIZE);
    let expected_hash = sha256_hex(&payload);
    let (addr, stats) =
        spawn_http_file_server(payload, Some(Duration::from_millis(25)), false).await;

    let engine = fast_test_engine();
    engine
        .set_test_interfaces(Some(vec![iface_v4("wlan0", Ipv4Addr::new(127, 0, 0, 1))]))
        .await;

    let dir = TempDir::new().unwrap();
    let mut req = DownloadRequest::new(
        Url::parse(&format!("http://{addr}/join.bin")).unwrap(),
        dir.path().to_path_buf(),
    );
    req.connections = 4;
    let handle = engine.start(req, None, Vec::new());

    // Wait until some bytes download over wlan0, then plug in eth0 mid-download.
    while handle.snapshot().downloaded < 128 * 1024 {
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    engine
        .set_test_interfaces(Some(vec![
            iface_v4("wlan0", Ipv4Addr::new(127, 0, 0, 1)),
            iface_v4("eth0", Ipv4Addr::new(127, 0, 0, 2)),
        ]))
        .await;

    let done = handle.wait().await.unwrap();
    let bytes = std::fs::read(&done.path).unwrap();
    assert_eq!(sha256_hex(&bytes), expected_hash);
    assert!(
        stats
            .snapshot()
            .contains(&IpAddr::V4(Ipv4Addr::new(127, 0, 0, 2))),
        "newly plugged interface did not contribute"
    );
}

#[tokio::test]
async fn mid_download_interface_drop_and_ip_change_recover_cleanly() {
    const SIZE: u64 = 2 * 1024 * 1024;
    let payload = expected_bytes(99, 0..SIZE);
    let expected_hash = sha256_hex(&payload);
    let (addr, stats) =
        spawn_http_file_server(payload, Some(Duration::from_millis(25)), false).await;

    let engine = Engine::new(EngineConfig::default());
    engine
        .set_test_interfaces(Some(vec![
            iface_v4("eth0", Ipv4Addr::new(127, 0, 0, 1)),
            iface_v4("wlan0", Ipv4Addr::new(127, 0, 0, 2)),
        ]))
        .await;

    let dir = TempDir::new().unwrap();
    let mut req = DownloadRequest::new(
        Url::parse(&format!("http://{addr}/dhcp.bin")).unwrap(),
        dir.path().to_path_buf(),
    );
    req.connections = 4;
    let handle = engine.start(req, None, Vec::new());

    while handle.snapshot().downloaded < 256 * 1024 {
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    // Drop wlan0 AND rotate eth0 IP via DHCP to 127.0.0.3 mid-download.
    engine
        .set_test_interfaces(Some(vec![iface_v4("eth0", Ipv4Addr::new(127, 0, 0, 3))]))
        .await;

    let done = handle.wait().await.unwrap();
    let bytes = std::fs::read(&done.path).unwrap();
    assert_eq!(sha256_hex(&bytes), expected_hash);
    assert!(
        stats
            .snapshot()
            .contains(&IpAddr::V4(Ipv4Addr::new(127, 0, 0, 3))),
        "expected traffic on rotated IP 127.0.0.3"
    );
}

#[tokio::test]
async fn broken_interface_fails_over_without_failing_healthy_interface() {
    const SIZE: u64 = 1024 * 1024;
    let payload = expected_bytes(11, 0..SIZE);
    let expected_hash = sha256_hex(&payload);
    let (addr, stats) = spawn_http_file_server(payload, Some(Duration::from_millis(5)), false).await;

    let engine = Engine::new(EngineConfig::default());
    let broken_v6_only = TestInterface {
        id: "broken0".into(),
        name: "broken0".into(),
        ipv4: vec![],
        ipv6: vec![Ipv6Addr::LOCALHOST],
    };
    let healthy_v4 = iface_v4("eth0", Ipv4Addr::new(127, 0, 0, 1));
    engine
        .set_test_interfaces(Some(vec![broken_v6_only, healthy_v4]))
        .await;

    let dir = TempDir::new().unwrap();
    let mut req = DownloadRequest::new(
        Url::parse(&format!("http://{addr}/failover.bin")).unwrap(),
        dir.path().to_path_buf(),
    );
    req.connections = 4;
    req.max_retries = Some(0);
    let handle = engine.start(req, None, Vec::new());
    let done = handle.wait().await.unwrap();
    let bytes = std::fs::read(&done.path).unwrap();
    assert_eq!(sha256_hex(&bytes), expected_hash);
    assert!(
        stats
            .snapshot()
            .contains(&IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)))
    );
}

#[tokio::test]
async fn multi_isp_different_etags_for_identical_bytes_do_not_fail() {
    const SIZE: u64 = 2 * 1024 * 1024;
    let payload = expected_bytes(55, 0..SIZE);
    let expected_hash = sha256_hex(&payload);
    let (addr, stats) = spawn_http_file_server(payload, Some(Duration::from_millis(8)), true).await;

    let engine = fast_test_engine();
    engine
        .set_test_interfaces(Some(vec![
            iface_v4("eth0", Ipv4Addr::new(127, 0, 0, 1)),
            iface_v4("usb0", Ipv4Addr::new(127, 0, 0, 2)),
        ]))
        .await;

    let dir = TempDir::new().unwrap();
    let mut req = DownloadRequest::new(
        Url::parse(&format!("http://{addr}/cdn.bin")).unwrap(),
        dir.path().to_path_buf(),
    );
    req.connections = 4;
    let handle = engine.start(req, None, Vec::new());
    let done = handle.wait().await.unwrap();
    let bytes = std::fs::read(&done.path).unwrap();
    assert_eq!(sha256_hex(&bytes), expected_hash);

    let ips = stats.snapshot();
    assert!(ips.contains(&IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1))));
    assert!(ips.contains(&IpAddr::V4(Ipv4Addr::new(127, 0, 0, 2))));
}

#[tokio::test]
async fn media_hls_distributes_segments_across_multiple_interfaces() {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let seen_ips = Arc::new(Mutex::new(HashSet::new()));
    let seen_srv = Arc::clone(&seen_ips);

    let segments: Vec<Vec<u8>> = (0..6u64)
        .map(|i| expected_bytes(100 + i, 0..(64 * 1024)))
        .collect();
    let expected_concat: Vec<u8> = segments.iter().flatten().copied().collect();
    let expected_hash = sha256_hex(&expected_concat);
    let segs_arc = Arc::new(segments);

    tokio::spawn(async move {
        let playlist = "\
#EXTM3U\n\
#EXT-X-VERSION:3\n\
#EXT-X-TARGETDURATION:4\n\
#EXTINF:4.0,\nseg0.ts\n\
#EXTINF:4.0,\nseg1.ts\n\
#EXTINF:4.0,\nseg2.ts\n\
#EXTINF:4.0,\nseg3.ts\n\
#EXTINF:4.0,\nseg4.ts\n\
#EXTINF:4.0,\nseg5.ts\n\
#EXT-X-ENDLIST\n";
        loop {
            let Ok((mut sock, peer)) = listener.accept().await else {
                break;
            };
            let segs = Arc::clone(&segs_arc);
            let seen = Arc::clone(&seen_srv);
            tokio::spawn(async move {
                let (r, mut w) = sock.split();
                let mut br = BufReader::new(r);
                loop {
                    let mut req_line = String::new();
                    if br.read_line(&mut req_line).await.unwrap_or(0) == 0 {
                        break;
                    }
                    if req_line.trim().is_empty() {
                        continue;
                    }
                    let path = req_line
                        .split_whitespace()
                        .nth(1)
                        .unwrap_or("/")
                        .to_string();
                    loop {
                        let mut line = String::new();
                        if br.read_line(&mut line).await.unwrap_or(0) == 0
                            || line.trim().is_empty()
                        {
                            break;
                        }
                    }
                    seen.lock().unwrap().insert(peer.ip());
                    if path == "/index.m3u8" {
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/vnd.apple.mpegurl\r\nContent-Length: {}\r\n\r\n{}",
                            playlist.len(),
                            playlist
                        );
                        if w.write_all(resp.as_bytes()).await.is_err() {
                            break;
                        }
                    } else if let Some(idx) = path
                        .strip_prefix("/seg")
                        .and_then(|s| s.strip_suffix(".ts"))
                        .and_then(|s| s.parse::<usize>().ok())
                        && let Some(body) = segs.get(idx)
                    {
                        let head = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: video/mp2t\r\nContent-Length: {}\r\n\r\n",
                            body.len()
                        );
                        if w.write_all(head.as_bytes()).await.is_err()
                            || w.write_all(body).await.is_err()
                        {
                            break;
                        }
                    } else {
                        let _ = w
                            .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n")
                            .await;
                    }
                }
            });
        }
    });

    let engine = Engine::new(EngineConfig::default());
    engine
        .set_test_interfaces(Some(vec![
            iface_v4("eth0", Ipv4Addr::new(127, 0, 0, 1)),
            iface_v4("wlan0", Ipv4Addr::new(127, 0, 0, 2)),
        ]))
        .await;

    let dir = TempDir::new().unwrap();
    let mut req = MediaRequest::new(
        Url::parse(&format!("http://{addr}/index.m3u8")).unwrap(),
        dir.path().to_path_buf(),
    );
    req.kind = MediaKind::Hls;
    req.remux = false;
    req.connections = 4;
    let handle = engine.start_media(req, None, Vec::new());
    let done = handle.wait().await.unwrap();
    let bytes = std::fs::read(&done.path).unwrap();
    assert_eq!(sha256_hex(&bytes), expected_hash);

    let ips = seen_ips.lock().unwrap().clone();
    assert!(ips.contains(&IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1))));
    assert!(ips.contains(&IpAddr::V4(Ipv4Addr::new(127, 0, 0, 2))));
}

#[tokio::test]
async fn non_resumable_download_switches_interface_without_range_not_supported_error() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    const SIZE: u64 = 1024 * 1024;
    let payload = expected_bytes(202, 0..SIZE);
    let expected_hash = sha256_hex(&payload);
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let data = Arc::new(payload);
    let drop_eth_once = Arc::new(AtomicBool::new(false));
    let seen_ips = Arc::new(Mutex::new(Vec::<IpAddr>::new()));
    let wlan_hits = Arc::new(AtomicUsize::new(0));

    let data_s = Arc::clone(&data);
    let drop_s = Arc::clone(&drop_eth_once);
    let ips_s = Arc::clone(&seen_ips);
    let wlan_s = Arc::clone(&wlan_hits);
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, peer)) = listener.accept().await else {
                break;
            };
            let data = Arc::clone(&data_s);
            let drop_once = Arc::clone(&drop_s);
            let ips = Arc::clone(&ips_s);
            let wlan = Arc::clone(&wlan_s);
            tokio::spawn(async move {
                let (r, mut w) = sock.split();
                let mut br = BufReader::new(r);
                let mut line = String::new();
                while br.read_line(&mut line).await.unwrap_or(0) > 0 {
                    if line.trim().is_empty() {
                        break;
                    }
                    line.clear();
                }
                ips.lock().unwrap().push(peer.ip());
                if peer.ip() == IpAddr::V4(Ipv4Addr::new(127, 0, 0, 2)) {
                    wlan.fetch_add(1, Ordering::Relaxed);
                }
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n",
                    data.len()
                );
                let _ = w.write_all(head.as_bytes()).await;
                for (idx, chunk) in data.chunks(64 * 1024).enumerate() {
                    if peer.ip() == IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1))
                        && idx >= 3
                        && !drop_once.swap(true, Ordering::Relaxed)
                    {
                        // Simulate mid-transfer interface/connection drop on eth0 after >192 KiB.
                        break;
                    }
                    if w.write_all(chunk).await.is_err() {
                        break;
                    }
                    let _ = w.flush().await;
                    tokio::time::sleep(Duration::from_millis(8)).await;
                }
            });
        }
    });

    let engine = fast_test_engine();
    engine
        .set_test_interfaces(Some(vec![
            iface_v4("eth0", Ipv4Addr::new(127, 0, 0, 1)),
            iface_v4("wlan0", Ipv4Addr::new(127, 0, 0, 2)),
        ]))
        .await;

    let dir = TempDir::new().unwrap();
    let mut req = DownloadRequest::new(
        Url::parse(&format!("http://{addr}/nonresumable.mkv")).unwrap(),
        dir.path().to_path_buf(),
    );
    req.connections = 8;
    let handle = engine.start(req, None, Vec::new());

    while !drop_eth_once.load(Ordering::Relaxed) {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    // Remove eth0 while non-resumable stream was in flight: must switch to wlan0 and restart at 0.
    engine
        .set_test_interfaces(Some(vec![iface_v4("wlan0", Ipv4Addr::new(127, 0, 0, 2))]))
        .await;

    let done = handle.wait().await.unwrap();
    let bytes = std::fs::read(&done.path).unwrap();
    assert_eq!(sha256_hex(&bytes), expected_hash);
    assert!(wlan_hits.load(Ordering::Relaxed) >= 1);
}

#[tokio::test]
async fn per_ip_403_on_second_interface_keeps_primary_multi_connection() {
    const SIZE: u64 = 2 * 1024 * 1024;
    let payload = expected_bytes(303, 0..SIZE);
    let expected_hash = sha256_hex(&payload);
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let data = Arc::new(payload);

    let data_s = Arc::clone(&data);
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, peer)) = listener.accept().await else {
                break;
            };
            let data = Arc::clone(&data_s);
            tokio::spawn(async move {
                let _ = sock.set_nodelay(true);
                let (r, mut w) = sock.split();
                let mut br = BufReader::new(r);
                loop {
                    let mut req_line = String::new();
                    if br.read_line(&mut req_line).await.unwrap_or(0) == 0 {
                        break;
                    }
                    if req_line.trim().is_empty() {
                        continue;
                    }
                    let mut range_hdr = None;
                    loop {
                        let mut line = String::new();
                        if br.read_line(&mut line).await.unwrap_or(0) == 0 || line.trim().is_empty() {
                            break;
                        }
                        if let Some((k, v)) = line.trim().split_once(':')
                            && k.eq_ignore_ascii_case("range")
                        {
                            range_hdr = Some(v.trim().to_string());
                        }
                    }
                    // Block second public IP (wlan0 127.0.0.2) with HTTP 403 while eth0 works freely.
                    if peer.ip() == IpAddr::V4(Ipv4Addr::new(127, 0, 0, 2)) {
                        let _ = w
                            .write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n")
                            .await;
                        break;
                    }
                    let total = data.len() as u64;
                    if let Some((start, end)) = range_hdr
                        .as_deref()
                        .and_then(|s| s.strip_prefix("bytes="))
                        .and_then(|s| s.split_once('-'))
                        .and_then(|(a, b)| {
                            let st = a.parse::<u64>().ok()?;
                            let en = if b.is_empty() {
                                total - 1
                            } else {
                                b.parse::<u64>().ok()?.min(total - 1)
                            };
                            (st <= en && st < total).then_some((st, en))
                        })
                    {
                        let slice = &data[start as usize..=end as usize];
                        let head = format!(
                            "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {}-{}/{}\r\nAccept-Ranges: bytes\r\n\r\n",
                            slice.len(),
                            start,
                            end,
                            total
                        );
                        if w.write_all(head.as_bytes()).await.is_err()
                            || w.write_all(slice).await.is_err()
                        {
                            break;
                        }
                    }
                }
            });
        }
    });

    let engine = fast_test_engine();
    engine
        .set_test_interfaces(Some(vec![
            iface_v4("eth0", Ipv4Addr::new(127, 0, 0, 1)),
            iface_v4("wlan0", Ipv4Addr::new(127, 0, 0, 2)),
        ]))
        .await;

    let dir = TempDir::new().unwrap();
    let mut req = DownloadRequest::new(
        Url::parse(&format!("http://{addr}/ip-locked.bin")).unwrap(),
        dir.path().to_path_buf(),
    );
    req.connections = 4;
    let handle = engine.start(req, None, Vec::new());
    let done = handle.wait().await.unwrap();
    let bytes = std::fs::read(&done.path).unwrap();
    assert_eq!(sha256_hex(&bytes), expected_hash);
    // Ensure eth0 was NOT throttled to 1 connection by wlan0's per-IP 403.
    assert!(handle.snapshot().target_connections >= 2);
}

#[tokio::test]
async fn single_transient_glitch_keeps_wifi_active_and_aggregates_both_interfaces() {
    use std::sync::atomic::{AtomicBool, Ordering};
    const SIZE: u64 = 3 * 1024 * 1024;
    let payload = expected_bytes(404, 0..SIZE);
    let expected_hash = sha256_hex(&payload);
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let data = Arc::new(payload);
    let glitched_wlan = Arc::new(AtomicBool::new(false));
    let wlan_bytes = Arc::new(std::sync::atomic::AtomicU64::new(0));

    let data_s = Arc::clone(&data);
    let glitch_s = Arc::clone(&glitched_wlan);
    let wb_s = Arc::clone(&wlan_bytes);
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, peer)) = listener.accept().await else {
                break;
            };
            let data = Arc::clone(&data_s);
            let glitch = Arc::clone(&glitch_s);
            let wb = Arc::clone(&wb_s);
            tokio::spawn(async move {
                let _ = sock.set_nodelay(true);
                let (r, mut w) = sock.split();
                let mut br = BufReader::new(r);
                loop {
                    let mut req_line = String::new();
                    if br.read_line(&mut req_line).await.unwrap_or(0) == 0 {
                        break;
                    }
                    if req_line.trim().is_empty() {
                        continue;
                    }
                    let mut range_hdr = None;
                    loop {
                        let mut line = String::new();
                        if br.read_line(&mut line).await.unwrap_or(0) == 0 || line.trim().is_empty() {
                            break;
                        }
                        if let Some((k, v)) = line.trim().split_once(':')
                            && k.eq_ignore_ascii_case("range")
                        {
                            range_hdr = Some(v.trim().to_string());
                        }
                    }
                    // Inject a single transient 503 on wlan0's first request only.
                    if peer.ip() == IpAddr::V4(Ipv4Addr::new(127, 0, 0, 2))
                        && !glitch.swap(true, Ordering::Relaxed)
                    {
                        let _ = w
                            .write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\r\n")
                            .await;
                        break;
                    }
                    let total = data.len() as u64;
                    if let Some((start, end)) = range_hdr
                        .as_deref()
                        .and_then(|s| s.strip_prefix("bytes="))
                        .and_then(|s| s.split_once('-'))
                        .and_then(|(a, b)| {
                            let st = a.parse::<u64>().ok()?;
                            let en = if b.is_empty() {
                                total - 1
                            } else {
                                b.parse::<u64>().ok()?.min(total - 1)
                            };
                            (st <= en && st < total).then_some((st, en))
                        })
                    {
                        let slice = &data[start as usize..=end as usize];
                        if peer.ip() == IpAddr::V4(Ipv4Addr::new(127, 0, 0, 2)) {
                            wb.fetch_add(slice.len() as u64, Ordering::Relaxed);
                        }
                        let head = format!(
                            "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {}-{}/{}\r\nAccept-Ranges: bytes\r\n\r\n",
                            slice.len(),
                            start,
                            end,
                            total
                        );
                        if w.write_all(head.as_bytes()).await.is_err()
                            || write_paced(&mut w, slice, Some(Duration::from_millis(6)))
                                .await
                                .is_err()
                        {
                            break;
                        }
                    }
                }
            });
        }
    });

    let engine = fast_test_engine();
    engine
        .set_test_interfaces(Some(vec![
            iface_v4("eth0", Ipv4Addr::new(127, 0, 0, 1)),
            iface_v4("wlan0", Ipv4Addr::new(127, 0, 0, 2)),
        ]))
        .await;

    let dir = TempDir::new().unwrap();
    let mut req = DownloadRequest::new(
        Url::parse(&format!("http://{addr}/glitch-recover.bin")).unwrap(),
        dir.path().to_path_buf(),
    );
    req.connections = 8;
    let handle = engine.start(req, None, Vec::new());
    let done = handle.wait().await.unwrap();
    let bytes = std::fs::read(&done.path).unwrap();
    assert_eq!(sha256_hex(&bytes), expected_hash);
    assert!(
        wlan_bytes.load(Ordering::Relaxed) >= 256 * 1024,
        "wlan0 should recover/continue downloading multiple chunks after a transient glitch"
    );
}
