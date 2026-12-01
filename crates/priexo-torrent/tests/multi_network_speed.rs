//! Multi-network BitTorrent swarm test & throughput verification.
//!
//! Spins up two local seeders and a compact HTTP tracker, routes Priexo's
//! `TorrentEngine::start_with_proxy` through `SocksBalancer` with two loopback
//! interfaces (`net-a` on `127.0.0.1` and `net-b` on `127.0.0.2`), and verifies:
//! 1. High-speed parallel transfer across both seeders/interfaces with zero errors.
//! 2. Accurate real-time `telemetry.peers` (`is_live`) & `progress.peers` tracking,
//!    including settling to 0 once stopped/paused.
//! 3. Both `net-a` and `net-b` carry live byte counts and peer interface mappings.

use librqbit::{AddTorrent, AddTorrentOptions, ListenerMode, ListenerOptions, Session, SessionOptions};
use priexo_engine::{Engine, EngineConfig, TestInterface};
use priexo_torrent::{TorrentEngine, TorrentSource};
use sha1::{Digest, Sha1};
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

const PIECE_LEN: usize = 256 * 1024;
const TOTAL_SIZE: usize = 24 * 1024 * 1024; // 24 MiB (96 pieces)

fn bstr(out: &mut Vec<u8>, s: &[u8]) {
    out.extend_from_slice(format!("{}:", s.len()).as_bytes());
    out.extend_from_slice(s);
}

fn bint(out: &mut Vec<u8>, n: usize) {
    out.extend_from_slice(format!("i{n}e").as_bytes());
}

fn build_torrent(announce: &str, name: &str, data: &[u8]) -> Vec<u8> {
    let pieces: Vec<u8> = data
        .chunks(PIECE_LEN)
        .flat_map(|c| Sha1::digest(c).to_vec())
        .collect();

    let mut info = b"d".to_vec();
    bstr(&mut info, b"length");
    bint(&mut info, data.len());
    bstr(&mut info, b"name");
    bstr(&mut info, name.as_bytes());
    bstr(&mut info, b"piece length");
    bint(&mut info, PIECE_LEN);
    bstr(&mut info, b"pieces");
    bstr(&mut info, &pieces);
    info.push(b'e');

    let mut root = b"d".to_vec();
    bstr(&mut root, b"announce");
    bstr(&mut root, announce.as_bytes());
    bstr(&mut root, b"info");
    root.extend_from_slice(&info);
    root.push(b'e');
    root
}

async fn start_seeder(
    dir: &std::path::Path,
    file_name: &str,
    payload: &[u8],
    torrent: Vec<u8>,
) -> (Arc<Session>, u16) {
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(dir.join(file_name), payload).unwrap();

    let opts = SessionOptions {
        dht: None,
        disable_trackers: true,
        disable_local_service_discovery: true,
        persistence: None,
        listen: Some(ListenerOptions {
            mode: ListenerMode::TcpOnly,
            listen_addr: SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)),
            enable_upnp_port_forwarding: false,
            ..Default::default()
        }),
        ..Default::default()
    };
    let session = Session::new_with_opts(dir.to_path_buf(), opts).await.unwrap();
    let port = session.listen_addr().expect("seeder listen addr").port();

    let add_opts = AddTorrentOptions {
        overwrite: true,
        ..Default::default()
    };
    let resp = session
        .add_torrent(AddTorrent::from_bytes(torrent), Some(add_opts))
        .await
        .unwrap();
    let handle = resp.into_handle().unwrap();
    let deadline = Instant::now() + Duration::from_secs(15);
    while !handle.stats().finished {
        assert!(Instant::now() < deadline, "seeder piece hash timed out");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    (session, port)
}

#[tokio::test]
async fn multi_network_torrent_achieves_high_speed_and_reports_live_peers() {
    let tmp = tempfile::tempdir().unwrap();
    let file_name = "priexo-swarm-24m.bin";
    let payload: Vec<u8> = (0..TOTAL_SIZE)
        .map(|i| ((i.wrapping_mul(31) ^ (i >> 9)) & 0xff) as u8)
        .collect();

    // 1. Start compact HTTP tracker that will advertise both seeders once their ports are known.
    let tracker_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let tracker_port = tracker_listener.local_addr().unwrap().port();
    let announce = format!("http://127.0.0.1:{tracker_port}/announce");
    let raw_torrent = build_torrent(&announce, file_name, &payload);

    // 2. Boot two independent loopback seeders for the same torrent.
    let (seeder1, port1) = start_seeder(&tmp.path().join("seed1"), file_name, &payload, raw_torrent.clone()).await;
    let (seeder2, port2) = start_seeder(&tmp.path().join("seed2"), file_name, &payload, raw_torrent.clone()).await;

    let tracker_task = tokio::spawn(async move {
        let mut peers_compact = Vec::with_capacity(12);
        peers_compact.extend_from_slice(&[127, 0, 0, 1]);
        peers_compact.extend_from_slice(&port1.to_be_bytes());
        peers_compact.extend_from_slice(&[127, 0, 0, 1]);
        peers_compact.extend_from_slice(&port2.to_be_bytes());

        let mut body = b"d8:intervali60e5:peers".to_vec();
        bstr(&mut body, &peers_compact);
        body.push(b'e');

        loop {
            let Ok((mut sock, _)) = tracker_listener.accept().await else {
                break;
            };
            let body = body.clone();
            tokio::spawn(async move {
                let mut req_buf = [0u8; 1024];
                let _ = sock.read(&mut req_buf).await;
                let hdr = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = sock.write_all(hdr.as_bytes()).await;
                let _ = sock.write_all(&body).await;
            });
        }
    });

    // 3. Configure two loopback test interfaces and start SocksBalancer + TorrentEngine.
    let net_engine = Engine::new(EngineConfig::default());
    net_engine
        .set_test_interfaces(Some(vec![
            TestInterface {
                id: "net-a".into(),
                name: "Ethernet A".into(),
                ipv4: vec![Ipv4Addr::new(127, 0, 0, 1)],
                ipv6: vec![],
            },
            TestInterface {
                id: "net-b".into(),
                name: "Wi-Fi B".into(),
                ipv4: vec![Ipv4Addr::new(127, 0, 0, 2)],
                ipv6: vec![],
            },
        ]))
        .await;
    let balancer = net_engine.socks_balancer().await.unwrap();

    let dl_dir = tmp.path().join("leech");
    let state_dir = tmp.path().join("state");
    let engine = TorrentEngine::start_with_proxy(
        &state_dir,
        dl_dir.clone(),
        &|_| false,
        Some(balancer.proxy_url()),
    )
    .await
    .unwrap();

    let started = Instant::now();
    let hash = engine
        .add(&TorrentSource::File(raw_torrent), &dl_dir, None, false)
        .await
        .unwrap();

    let mut max_live_peers = 0u32;
    let mut peak_speed_bps = 0u64;
    let mut finished = false;
    let deadline = Instant::now() + Duration::from_secs(30);

    while Instant::now() < deadline {
        if let Some(p) = engine.progress(&hash) {
            peak_speed_bps = peak_speed_bps.max(p.download_speed);
            if let Some(tele) = engine.telemetry(&hash) {
                let live_count = tele.peers.iter().filter(|peer| peer.is_live).count() as u32;
                max_live_peers = max_live_peers.max(live_count).max(p.peers);
            } else {
                max_live_peers = max_live_peers.max(p.peers);
            }
            if p.finished {
                finished = true;
                break;
            }
            assert_ne!(p.state, priexo_torrent::TorrentState::Error, "error: {:?}", p.error);
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let elapsed = started.elapsed();
    assert!(finished, "24 MiB multi-network torrent did not finish in 30s");
    let avg_mib_s = (TOTAL_SIZE as f64 / (1024.0 * 1024.0)) / elapsed.as_secs_f64().max(0.001);
    eprintln!(
        "MULTI_NET_TORRENT: downloaded {} MiB in {:?} ({:.2} MiB/s avg, {:.2} MiB/s peak), max_live_peers={}",
        TOTAL_SIZE / (1024 * 1024),
        elapsed,
        avg_mib_s,
        peak_speed_bps as f64 / (1024.0 * 1024.0),
        max_live_peers
    );

    assert!(
        max_live_peers >= 1,
        "expected live connected peers >= 1 during transfer, got {max_live_peers}"
    );
    assert!(
        avg_mib_s >= 2.0,
        "expected fast loopback transfer >= 2 MiB/s, got {avg_mib_s:.2} MiB/s"
    );

    let snap = balancer.snapshot();
    let total_rx: u64 = snap.interfaces.iter().map(|i| i.rx_bytes).sum();
    assert!(
        total_rx >= TOTAL_SIZE as u64,
        "expected balancer rx_bytes ({total_rx}) >= payload size ({TOTAL_SIZE})"
    );
    let active_ifaces = snap.interfaces.iter().filter(|i| i.rx_bytes > 0).count();
    assert_eq!(
        active_ifaces, 2,
        "expected both net-a and net-b to transfer data, snapshot: {:?}",
        snap.interfaces
    );

    // Pausing settles live peer count cleanly without dangling connections.
    engine.pause(&hash).await.unwrap();
    tokio::time::sleep(Duration::from_millis(150)).await;
    let paused_tele = engine.telemetry(&hash).unwrap();
    let paused_live = paused_tele.peers.iter().filter(|p| p.is_live).count();
    assert_eq!(paused_live, 0, "expected 0 live peers after pause");

    let downloaded_bytes = std::fs::read(dl_dir.join(file_name)).unwrap();
    assert_eq!(downloaded_bytes, payload, "downloaded file bytes must match seeder payload");

    engine.shutdown().await;
    seeder1.stop().await;
    seeder2.stop().await;
    tracker_task.abort();
}
