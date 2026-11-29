<p align="center">
  <img src="app-icon-256.png" width="120" alt="Prexo Download Manager">
</p>

<h1 align="center">Prexo Download Manager</h1>

<p align="center">
  <b>Combine every network. Capture any video link. Download at full combined speed.</b><br>
  A fast, open-source multi-network &amp; universal video download manager built with Rust, Tokio, and Tauri 2.
</p>

<p align="center">
  <a href="https://github.com/VSBUGATHA/prexo-download-manager/releases/latest"><img alt="Release v1.0.0" src="https://img.shields.io/badge/release-v1.0.0-6366f1?style=flat-square"></a>
  <a href="LICENSE"><img alt="MIT License" src="https://img.shields.io/badge/license-MIT-2ecc71?style=flat-square"></a>
  <img alt="Platform" src="https://img.shields.io/badge/Windows%2010%2F11-x64-0ea5e9?style=flat-square">
  <img alt="Multi-Network" src="https://img.shields.io/badge/Multi--Network-Wi--Fi%20%2B%20Mobile%20%2B%20Ethernet-14b8a6?style=flat-square">
  <img alt="Video Engine" src="https://img.shields.io/badge/Video-YouTube%20%26%201%2C800%2B%20Sites-f59e0b?style=flat-square">
</p>

<p align="center">
  <a href="https://github.com/VSBUGATHA/prexo-download-manager/releases/latest"><b>⬇ Download v1.0.0 (Windows x64)</b></a> ·
  <a href="https://vsbugatha.github.io/prexo-download-manager/"><b>🎬 Interactive Presentation</b></a> ·
  <a href="#-multi-network-connection-aggregation"><b>Multi-Network Bonding</b></a> ·
  <a href="#-universal-video--audio-downloading"><b>Video Links &amp; YouTube</b></a> ·
  <a href="ARCHITECTURE.md"><b>Architecture</b></a>
</p>

---

**Prexo Download Manager** (packaged as `Priexo Download Manager_1.0.0_x64-setup.exe`) is a free, open-source download accelerator engineered to break single-connection and single-network bottlenecks. Built on a high-performance Rust engine (`prism-engine`, `prism-core`, `prism-video`) and a clean Liquid Glass React + Tauri desktop shell, it lets you **download video from almost any link—including YouTube—** while **combining multiple active network adapters (Wi-Fi, mobile data via USB tethering/broadband, and Ethernet)** into one unified download pipeline.

Free, open source (MIT License), no ads, no accounts, no telemetry.

---

## 🌟 Signature Capabilities

### 🌐 Multi-Network Connection Aggregation (Wi-Fi + Mobile Data + Ethernet)

Why let fast mobile data or a secondary Wi-Fi/Ethernet adapter sit idle while one connection bottlenecks your download?

Prexo discovers active local network interfaces in real time (`crates/prism-engine/src/network.rs`) and distributes dynamic download segments across every enabled adapter simultaneously (`NetScheduler` in `crates/prism-engine/src/segmented/net_pool.rs`):

- **OS-Level Socket Pinning:** Each adapter gets an isolated route selector and pinned local TCP sockets (`IP_UNICAST_IF` / `IPV6_UNICAST_IF` on Windows, `SO_BINDTODEVICE` on Linux/Android, `IP_BOUND_IF` on macOS/BSD), plus per-interface loopback SOCKS5h bridging where needed.
- **Combine Wi-Fi + Mobile Data + Ethernet:** Plug in your phone via USB tethering alongside home Wi-Fi or wired Ethernet—Prexo splits download segments across all active connections concurrently for combined aggregate bandwidth.
- **Live Adapter Selection in the UI:** Toggle any detected Ethernet, Wi-Fi, or USB adapter globally from the top-bar network selector or per download in the sidebar (`app/src/components/Networks.tsx`).
- **Smart Failover & Health Probing:** If one connection drops or DHCP changes, `NetworkMonitor` detects the diff immediately, reclaims affected segments without wasting retry budgets, and cools down degraded adapters with automatic single-probe recovery while healthy connections keep streaming.

---

### 🎬 Universal Video & Audio Downloading (YouTube & 1,800+ Sites)

Paste any video link—or let the browser extension detect embedded media on the page—and download in your chosen format (`crates/prism-video`):

- **YouTube & 1,800+ Supported Sites:** Powered by managed, SHA-256-verified `yt-dlp`, `ffmpeg`, and `deno` runtimes (`VideoService::probe` & `VideoService::plan`).
- **Accelerated Segmented Video Streams:** Plain HTTP video and audio streams are routed through Prexo's own multi-connection segmented engine (`Plan::Accelerated`) and automatically muxed via `ffmpeg`, combining multi-network acceleration with high-resolution video capture.
- **Format & Quality Control:** Choose MP4 up to 4K/8K HDR (`AV1`, `VP9`, `H.264`) or extract audio-only (`MP3 320 kbps`, `M4A / AAC`, `Opus`), complete with playlist handling, subtitles, chapters, and SponsorBlock support.

<p align="center">
  <img src="video-dialog.png" width="760" alt="Prexo Download Manager Video Quality & Audio Selection Dialog">
</p>

---

## ⚡ Core Download Engine Highlights

| Capability | Details |
|---|---|
| **Dynamic Work-Stealing Segments** | Splits downloads across up to **32 parallel connections**. Idle workers steal half of the largest remaining segment so slow tails finish rapidly instead of stalling on one socket. |
| **Crash-Safe Resume** | Checkpoints segment state after disk flush (`fsync`) and validates `ETag` / `Last-Modified` via `If-Range` on resume—survives sleep, crashes, and pulled cables. |
| **Direct Sparse-File Disk I/O** | Writes positioned chunks straight into `<filename>.prismpart` (NTFS sparse files on Windows, `fallocate` on Linux) with zero slow final file-assembly wait. |
| **All Major Protocols** | `HTTP/1.1`, `HTTP/2`, `FTP/FTPS`, `HLS` (`.m3u8` with AES-128 & fMP4), `DASH` (`.mpd`), `BitTorrent` & `magnet:` links (`crates/prism-torrent`), plus Hugging Face AI models (`GGUF`, `safetensors`) with SHA-256 checks. |
| **Browser Integration** | Manifest V3 extension + stateless `prism-native-host` bridge for Google Chrome, Microsoft Edge, Brave, Opera, Vivaldi, and Firefox. |
| **Queues, Scheduler & Site Grabber** | Concurrent queues, per-download/global token-bucket speed limits, scheduled start/stop times, batch URL patterns, clipboard monitor, and post-download power actions. |

<p align="center">
  <img src="details-window.png" width="800" alt="Prexo Download Manager Segmented Connections and Live Speed Graph">
</p>

---

## ⬇ Download & Verification (v1.0.0)

Get the Windows x64 installer and complete source archive from **[Releases → v1.0.0](https://github.com/VSBUGATHA/prexo-download-manager/releases/latest)**:

| Artifact | Platform | Size | SHA-256 |
|---|---|---|---|
| `Priexo Download Manager_1.0.0_x64-setup.exe` | Windows 10 / 11 (x64 NSIS Installer) | 13.8 MB (`13,848,668` bytes) | `E34E7A85D53545B015FBF0B15EE217A1CE64B3B30546EEE9FE2CC0C4709D9621` |
| `prexo-download-manager-1.0.0-source.zip` | Full Rust + React + Tauri + Extension Source | 10.6 MB (`11,135,570` bytes) | `43B9B02C3781C8DF395707EB87799AE5E57D157A35AACE1995801D71AB785AA8` |

Verify on Windows PowerShell before running:

```powershell
Get-FileHash ".\Priexo Download Manager_1.0.0_x64-setup.exe" -Algorithm SHA256
```

> **Windows SmartScreen note:** The open-source v1.0.0 setup binary is not EV code-signed. If SmartScreen prompts on first launch, choose **More info → Run anyway**, or build directly from source using [BUILD.md](BUILD.md).

---

## 🧱 Architecture Overview

```text
crates/prism-engine       Segmented HTTP/FTP/HLS/DASH engine, multi-network discovery & socket pinning (network.rs, net_pool.rs)
crates/prism-core         App manager, SQLite WAL state, queues, scheduler, site grabber, browser IPC
crates/prism-video        Managed yt-dlp / ffmpeg / deno integration, format probing, muxing, SponsorBlock
crates/prism-torrent      Pure-Rust BitTorrent & magnet engine (librqbit)
crates/prism-native-host  Browser <-> desktop app native messaging bridge
app/                      React 19 + TypeScript UI inside a Tauri 2 native desktop shell
extension/                Manifest V3 browser extension (Chromium & Firefox)
```

See [ARCHITECTURE.md](ARCHITECTURE.md) for sequence diagrams and deep technical notes, and [BUILD.md](BUILD.md) for instructions to compile from source.

---

## 📄 License & Upstream Attribution

**Prexo Download Manager** is open-source software licensed under the **[MIT License](LICENSE)**.
Built upon the open-source [Prism Download Manager](https://github.com/FortoGraphy/prism-download-manager) codebase (`Copyright (c) 2026 Jan Sechovec and Prism contributors`), extended with multi-network adapter aggregation and Prexo desktop packaging. See [THIRD_PARTY.md](THIRD_PARTY.md) for third-party component notices (`yt-dlp`, `FFmpeg`, `Deno`, and Rust/npm dependencies).
