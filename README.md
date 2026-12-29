 <div align="center">

# ⚡ SwiftChunk

**A high-speed, 6.3 MB open-source download manager for Windows built in Rust & `egui`.**

<img width="1242" height="1005" alt="SwiftChunk benchmark" src="https://github.com/user-attachments/assets/760ce401-a7e0-4b75-9eeb-304848c4e9d4" />

**RAW IMAGE FOOTAGE — NO EDITS. SAME FILE, SAME INTERNET, SAME START TIME. SWIFTCHUNK FINISHED WHILE IDM WAS AT 39%.**

[![License: GPL v3](https://img.shields.io/badge/License-GPL%20v3-blue.svg)](LICENSE)
[![Platform: Windows x64](https://img.shields.io/badge/Platform-Windows%20x64-blue)](#installation)
[![Release: Open Beta](https://img.shields.io/badge/Release-Open%20Beta-orange)](../../releases)
[![Built With: Rust](https://img.shields.io/badge/Built%20With-Rust-orange)](https://rust-lang.org)

[Download Open Beta](../../releases) · [Features](#-key-features) · [Security & Privacy](#-security--trust) · [Browser Extension](#-browser-extension) · [Build from Source](#-building-from-source)

</div>

---

## Overview

**SwiftChunk** is a lightweight, zero-bloat download accelerator designed to saturate your available bandwidth without trials, ads, telemetry, or closed-source binaries.

Instead of downloading files over a single slow browser stream, SwiftChunk splits files into up to **64 parallel connections** (default `32`) and writes incoming data straight to pre-allocated disk offsets—eliminating slow file-merging delays at 99% while using **under 20 MB of RAM**.

> **Public Open Beta (`v0.9.0-beta`):** Core multi-chunk downloading, YouTube/streaming video extraction, scheduling, speed limiting, and the Chromium browser extension are live for testing. Found a bug or have a feature idea? Please open an [Issue](../../issues).

---

## ✨ Key Features

- **Multi-Chunk Acceleration (`16 / 32 / 64` Connections):** Splits downloads across parallel HTTP range requests with automatic work-stealing on slow tail chunks and automatic step-down (`-> 16` chunks) if a server rate-limits connections.
- **Zero-Merge Direct Disk I/O:** Pre-allocates file space upfront and writes chunks directly to their final byte offsets, avoiding extra SSD wear and 99% merge freezes.
- **Tiny Native Footprint (~6.3 MB):** Compiled directly to native Windows machine code in Rust with GPU-rendered `egui`—starts instantly with no installer or background bloat.
- **On-Demand Video & Media Grabber:** Supports YouTube and 1,000+ sites powered by industry-standard open-source tools ([yt-dlp](https://github.com/yt-dlp/yt-dlp), [Deno](https://github.com/denoland/deno), and [FFmpeg](https://ffmpeg.org)), fetched only when needed and merged cleanly into a single `.mp4`.
- **Built-In Download Scheduler:** Queue files to start and stop automatically at set hours, limit simultaneous downloads, or put your PC to sleep/shut down when the queue finishes.
- **Global Bandwidth Speed Limiter:** Cap transfer rates on the fly so gaming, video calls, and browsing stay responsive on shared networks.
- **Expired Link Refresher:** Resume broken `403` / `410` downloads from their exact saved byte offsets by pasting a fresh link—no progress lost.
- **Classic & Dark Themes:** Clean, high-density desktop layout with customizable Light, Dark, and System themes, batch URL import, and system tray support.

<img width="1205" height="718" alt="SwiftChunk interface" src="https://github.com/user-attachments/assets/d1b61d10-cb1b-4cc5-ab6a-8336dc2e85c6" />

<img width="1197" height="703" alt="SwiftChunk interface" src="https://github.com/user-attachments/assets/b8e26924-6a09-42d8-ac1d-7e6e82cee38f" />

---

## 🔒 Security & Trust

Download managers handle your network traffic and files, so transparency comes first:

- **100% Free & Open Source (GNU GPL v3.0):** Every line of Rust and JavaScript code is public in this repository and backed by automated unit and integration tests (`cargo test`).
- **Zero Telemetry or Tracking:** SwiftChunk makes **no** background analytics requests. All download history (`downloads_history.json`) and settings stay strictly on your local drive.
- **Local-Only Browser Bridge:** The browser extension communicates exclusively with `127.0.0.1:16800` on your own machine—nothing is ever sent to external servers.
- **Official Upstream Binaries Only:** When downloading optional video engines (`yt-dlp.exe`, `deno.exe`, `ffmpeg.exe`), SwiftChunk fetches them directly from their official GitHub Releases repositories and verifies Windows `MZ` executable headers.

### Why Windows SmartScreen May Appear on First Run

<img width="597" height="335" alt="Windows SmartScreen warning" src="https://github.com/user-attachments/assets/8adf675e-99e6-4a7b-bbbe-be3bd1377cf5" />

Because SwiftChunk is an independent, free open-source project without a paid commercial code-signing certificate, Windows Defender SmartScreen may display an *"Unknown publisher"* warning the first time you run `SwiftChunk.exe`.

- To launch, click **More info → Run anyway**, or [compile the `.exe` yourself](#-building-from-source) directly from the source code.

---

## 📦 Installation

Download the latest **Lite release** from the **[Releases](../../releases)** page and extract it into a regular user folder (such as `Desktop` or `C:\SwiftChunk` — avoid `C:\Program Files` so background updates work without Administrator prompts).

| Package | Recommended For |
| :--- | :--- |
| **`SwiftChunk-v0.9.0-beta-Windows-x64-Lite.zip`** | **All users.** Contains `SwiftChunk.exe` and the browser `extension/`. Video tools are downloaded on-demand only when you grab a video. |

Double-click **`SwiftChunk.exe`** to start immediately.

---

## 🌐 Browser Extension

SwiftChunk includes a lightweight **Manifest V3** extension for **Google Chrome, Microsoft Edge, Brave, Opera, and Vivaldi** that automatically hands off browser downloads (along with session cookies for authenticated sites) to the desktop app.

1. Open `chrome://extensions` (or `edge://extensions` / `brave://extensions`).
2. Toggle **Developer mode** ON in the top-right corner.

<img width="1857" height="117" alt="Browser developer mode" src="https://github.com/user-attachments/assets/8695ad75-ac4b-4a39-8e77-6371eee13aee" />

3. Click **Load unpacked** and select the **`extension`** folder included in your SwiftChunk download.
4. Click the **SwiftChunk** icon in your browser toolbar to verify the green **Connected** status.

<img width="430" height="257" alt="SwiftChunk browser extension" src="https://github.com/user-attachments/assets/66db2263-2e76-4cf5-a2ca-b7370c6b9c90" />

---

## 🛠️ Building from Source

### Prerequisites

- Windows 10/11 (x64)
- [Rust toolchain](https://rustup.rs) (`x86_64-pc-windows-msvc` with Visual Studio C++ Build Tools)

### Compile & Run

```bash
git clone https://github.com/mucyofrank/SwiftChunk.git
cd SwiftChunk
cargo test
cargo build --release
```

The compiled binary will be output to `target/release/swiftchunk.exe` (approximately 6.3 MB).

---

## 📄 License

Distributed under the **GNU General Public License v3.0 (GPL-3.0)**. See [LICENSE](LICENSE) for full details.
