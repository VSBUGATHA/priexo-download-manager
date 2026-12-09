<p align="right">
  <a href="https://vsbugatha.github.io/priexo-download-manager/#support">
    <img alt="Support me by buying me a coffee" src="https://img.shields.io/badge/%E2%98%95%20Support%20me%20by%20buying%20me%20a%20coffee%20%E2%99%A5-f5c451?style=for-the-badge&labelColor=261e14">
  </a>
</p>

<p align="center">
  <img src="app-icon-256.png" width="120" alt="Priexo Download Manager">
</p>

<h1 align="center">Priexo Download Manager</h1>

<p align="center">
  <b>Combine every network. Capture any video link. Download at full combined speed.</b><br>
  A fast, open-source multi-network &amp; universal video download manager built with Rust, Tokio, and Tauri 2.
</p>

<p align="center">
  <a href="https://github.com/VSBUGATHA/priexo-download-manager/releases/latest"><img alt="Release v1.0.1" src="https://img.shields.io/badge/release-v1.0.1-6461f2?style=flat-square"></a>
  <a href="LICENSE"><img alt="MIT License" src="https://img.shields.io/badge/license-MIT-3dd68c?style=flat-square"></a>
  <img alt="Platform" src="https://img.shields.io/badge/Windows%2010%2F11-x64-5fb4ff?style=flat-square">
  <img alt="Multi-Network" src="https://img.shields.io/badge/Multi--Network-Wi--Fi%20%2B%20Mobile%20%2B%20Ethernet-2ed3a9?style=flat-square">
  <img alt="Video Engine" src="https://img.shields.io/badge/Video-YouTube%20%26%201%2C800%2B%20Sites-f5b544?style=flat-square">
</p>

<p align="center">
  <a href="https://github.com/VSBUGATHA/priexo-download-manager/releases/latest"><b>⬇ Download v1.0.1 (Windows x64)</b></a> ·
  <a href="https://vsbugatha.github.io/priexo-download-manager/"><b>🎬 Interactive Presentation</b></a> ·
  <a href="#-multi-network-connection-aggregation"><b>Multi-Network Bonding</b></a> ·
  <a href="#-universal-video--audio-downloading"><b>Video Links &amp; YouTube</b></a> ·
  <a href="ARCHITECTURE.md"><b>Architecture</b></a>
</p>

---

**Priexo Download Manager** (`Priexo Download Manager_1.0.1_x64-setup.exe`) is a free, open-source download accelerator engineered to break single-connection and single-network bottlenecks. Built on a high-performance Rust engine (`priexo-engine`, `priexo-core`, `priexo-video`) and an Iridescent Liquid Glass React + Tauri desktop shell, it lets you **download video from almost any link—including YouTube—** while **combining multiple active network adapters (Wi-Fi, mobile data via USB tethering/broadband, and Ethernet)** into one unified download pipeline.

Free, open source (MIT License), no ads, no accounts, no telemetry.

---

## 🌟 Signature Capabilities

### 🌐 Multi-Network Connection Aggregation (Wi-Fi + Mobile Data + Ethernet)

Why let fast mobile data or a secondary Wi-Fi/Ethernet adapter sit idle while one connection bottlenecks your download?

Priexo discovers active local network interfaces in real time (`crates/priexo-engine/src/network.rs`) and distributes dynamic download segments across every enabled adapter simultaneously (`NetScheduler` in `crates/priexo-engine/src/segmented/net_pool.rs`):

- **OS-Level Socket Pinning:** Each adapter gets an isolated route selector and pinned local TCP sockets (`IP_UNICAST_IF` / `IPV6_UNICAST_IF` on Windows, `SO_BINDTODEVICE` on Linux/Android, `IP_BOUND_IF` on macOS/BSD), plus per-interface loopback SOCKS5h bridging where needed.
- **Combine Wi-Fi + Mobile Data + Ethernet:** Plug in your phone via USB tethering alongside home Wi-Fi or wired Ethernet—Priexo splits download segments across all active connections concurrently for combined aggregate bandwidth.
- **Live Adapter Selection in the UI:** Toggle any detected Ethernet, Wi-Fi, or USB adapter globally from the top-bar network selector or per download in the sidebar (`app/src/components/Networks.tsx`).
- **Smart Failover & Health Probing:** If one connection drops or DHCP changes, `NetworkMonitor` detects the diff immediately, reclaims affected segments without wasting retry budgets, and cools down degraded adapters with automatic single-probe recovery while healthy connections keep streaming.

---

### 🎬 Universal Video & Audio Downloading (YouTube & 1,800+ Sites)

Paste any video link—or let the browser extension detect embedded media on the page—and download in your chosen format (`crates/priexo-video`):

- **YouTube & 1,800+ Supported Sites:** Powered by managed, SHA-256-verified `yt-dlp`, `ffmpeg`, and `deno` runtimes (`VideoService::probe` & `VideoService::plan`).
- **Accelerated Segmented Video Streams:** Plain HTTP video and audio streams are routed through Priexo's own multi-connection segmented engine (`Plan::Accelerated`) and automatically muxed via `ffmpeg`, combining multi-network acceleration with high-resolution video capture.
- **Format & Quality Control:** Choose MP4 up to 4K/8K HDR (`AV1`, `VP9`, `H.264`) or extract audio-only (`MP3 320 kbps`, `M4A / AAC`, `Opus`), complete with playlist handling, subtitles, chapters, and SponsorBlock support.

<p align="center">
  <img src="video-dialog.png" width="760" alt="Priexo Download Manager Video Quality & Audio Selection Dialog">
</p>

---

## ⚡ Core Download Engine Highlights

| Capability | Details |
|---|---|
| **Dynamic Work-Stealing Segments** | Splits downloads across up to **32 parallel connections**. Idle workers steal half of the largest remaining segment so slow tails finish rapidly instead of stalling on one socket. |
| **Crash-Safe Resume** | Checkpoints segment state after disk flush (`fsync`) and validates `ETag` / `Last-Modified` via `If-Range` on resume—survives sleep, crashes, and pulled cables. |
| **Direct Sparse-File Disk I/O** | Writes positioned chunks straight into `<filename>.priexopart` (NTFS sparse files on Windows, `fallocate` on Linux) with zero slow final file-assembly wait. |
| **All Major Protocols** | `HTTP/1.1`, `HTTP/2`, `FTP/FTPS`, `HLS` (`.m3u8` with AES-128 & fMP4), `DASH` (`.mpd`), `BitTorrent` & `magnet:` links (`crates/priexo-torrent`), plus Hugging Face AI models (`GGUF`, `safetensors`) with SHA-256 checks. |
| **Browser Integration** | Manifest V3 extension + stateless `priexo-native-host` bridge for Google Chrome, Microsoft Edge, Brave, Opera, Vivaldi, and Firefox. |
| **Queues, Scheduler & Site Grabber** | Concurrent queues, per-download/global token-bucket speed limits, scheduled start/stop times, batch URL patterns, clipboard monitor, and post-download power actions. |

<p align="center">
  <img src="details-window.png" width="800" alt="Priexo Download Manager Segmented Connections and Live Speed Graph">
</p>

---

## ⬇ Download & Verification (v1.0.1)

Get the Windows x64 installer and complete source archive from **[Releases → v1.0.1](https://github.com/VSBUGATHA/priexo-download-manager/releases/latest)**:

| Artifact | Platform | Size | SHA-256 |
|---|---|---|---|
| `Priexo.Download.Manager_1.0.1_x64-setup.exe` | Windows 10 / 11 (x64 NSIS Installer) | 13.33 MB (`13,973,976` bytes) | `37D7196DF12D3F5DA759A1FB68D734E70021A790539BDF55088497181A7116BA` |
| `Priexo.Download.Manager_1.0.1_x64-portable.exe` | Windows 10 / 11 (x64 Standalone Portable `.exe`) | 45.49 MB (`47,700,992` bytes) | `A637E2575C78870474151E5BF875D5147283C009029744C5542E86A087980F0A` |
| `priexo-download-manager-1.0.1-source.zip` | Full Rust + React + Tauri + Extension Source | Source archive | Listed in the [v1.0.1 release notes](https://github.com/VSBUGATHA/priexo-download-manager/releases/tag/v1.0.1) |

Verify on Windows PowerShell before running:

```powershell
Get-FileHash ".\Priexo Download Manager_1.0.1_x64-setup.exe" -Algorithm SHA256
```

> **What's fixed in v1.0.1:** Multi-network Wi-Fi + Ethernet/USB reliability overhaul—per-adapter UDP DNS resolution & interleaved IPv4/IPv6 failover (`network.rs`), sibling glitch tolerance & live degraded recovery + worker rebalancing (`net_pool.rs`, `supervisor.rs`), per-IP `403` isolation, non-resumable (`200 OK`) failover reset & single-stream UI indicators (`Networks.tsx`, `DetailsWindow.tsx`), dynamic HLS/DASH interface refresh (`media/mod.rs`), and bounded overlap checks.

> **Windows SmartScreen note:** The open-source v1.0.1 setup binary is not EV code-signed. If SmartScreen prompts on first launch, choose **More info → Run anyway**, or build directly from source using [BUILD.md](BUILD.md).

---

## 🧱 Architecture Overview

```text
crates/priexo-engine       Segmented HTTP/FTP/HLS/DASH engine, multi-network discovery & socket pinning (network.rs, net_pool.rs)
crates/priexo-core         App manager, SQLite WAL state, queues, scheduler, site grabber, browser IPC
crates/priexo-video        Managed yt-dlp / ffmpeg / deno integration, format probing, muxing, SponsorBlock
crates/priexo-torrent      Pure-Rust BitTorrent & magnet engine (librqbit)
crates/priexo-native-host  Browser <-> desktop app native messaging bridge
app/                       React 19 + TypeScript UI inside a Tauri 2 native desktop shell
extension/                 Manifest V3 browser extension (Chromium & Firefox)
```

See [ARCHITECTURE.md](ARCHITECTURE.md) for sequence diagrams and deep technical notes, and [BUILD.md](BUILD.md) for instructions to compile from source.

---

## 📄 License & Upstream Attribution

**Priexo Download Manager** is open-source software licensed under the **[MIT License](LICENSE)** (`Copyright (c) 2026 VSBUGATHA and Priexo Download Manager contributors`, `Copyright (c) 2026 Jan Sechovec and Priexo contributors`). See [THIRD_PARTY.md](THIRD_PARTY.md) for third-party component notices (`yt-dlp`, `FFmpeg`, `Deno`, and Rust/npm dependencies).

---

## ☕ Support Priexo Download Manager ♥

- **PayPal:** [https://www.paypal.me/bvsnarayana](https://www.paypal.me/bvsnarayana)

**OR**

<p>
  <img src="assets/qr.png" width="240" alt="Scan to pay with any UPI app">
</p>
