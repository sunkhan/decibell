<div align="center">

<img src="gpui-client/assets/app/icon.png" alt="Decibell" width="112" height="112" />

<h1>Decibell</h1>

<p>
  <strong>A native, end-to-end encrypted, self-hostable voice, video, and messaging platform built in Rust and C++20.</strong>
</p>

<p>
  <a href="https://github.com/sunkhan/decibell/releases"><img src="https://img.shields.io/badge/release-v0.9.15-74ADE8?style=flat-square&labelColor=0F141E" alt="Release v0.9.15" /></a>
  <img src="https://img.shields.io/badge/client-Rust%20%C2%B7%20GPUI%20%2B%20wgpu-E6EAF0?style=flat-square&labelColor=0F141E" alt="Client: Rust, GPUI + wgpu" />
  <img src="https://img.shields.io/badge/servers-C%2B%2B20%20%C2%B7%20Boost.Asio-E6EAF0?style=flat-square&labelColor=0F141E" alt="Servers: C++20, Boost.Asio" />
  <img src="https://img.shields.io/badge/crypto-MLS%20%C2%B7%20X25519%20%C2%B7%20AES--256--GCM-6EE7B7?style=flat-square&labelColor=0F141E" alt="Crypto: MLS, X25519, AES-256-GCM" />
  <img src="https://img.shields.io/badge/platforms-Linux%20%C2%B7%20Windows-94A3B8?style=flat-square&labelColor=0F141E" alt="Platforms: Linux & Windows" />
</p>

<p>
  <a href="#preview">Preview</a> &middot;
  <a href="#architecture">Architecture</a> &middot;
  <a href="#key-capabilities">Capabilities</a> &middot;
  <a href="#security--cryptography">Cryptography</a> &middot;
  <a href="#wasm-plugin-system">Plugins</a> &middot;
  <a href="#getting-started">Getting Started</a> &middot;
  <a href="#testing--verification">Testing</a>
</p>

</div>

---

Decibell is an end-to-end encrypted communication platform designed from first principles around **native GPU-accelerated performance**, **studio-grade real-time media**, and **self-hostable community servers**.

Instead of wrapping a browser engine, the desktop client is written in **Rust** on top of [Zed's GPUI](https://www.gpui.rs/) (`wgpu` / Vulkan / DirectX), sharing a UI-agnostic networking, cryptography, and media core (`decibell-core`) against a dual-tier **C++20 / Boost.Asio** server architecture.

---

## Preview

<div align="center">
<table>
  <tr>
    <td align="center" width="50%">
      <img src="gpui-client/docs/captures/voice-stage-streams-pure-black.jpg" alt="Unified voice stage with multiple live hardware-decoded streams" width="400" /><br />
      <sub><strong>Voice &amp; Multi-Stream Stage</strong> &mdash; MLS-encrypted voice, 1080p60 H.264 &amp; 1440p120 AV1 streams</sub>
    </td>
    <td align="center" width="50%">
      <img src="gpui-client/docs/captures/voice-spatial-pure-black.jpg" alt="Interactive 2D binaural spatial audio stage" width="400" /><br />
      <sub><strong>2D Binaural Spatial Audio</strong> &mdash; Draggable listener stage with ITD/ILD &amp; head-shadow filtering</sub>
    </td>
  </tr>
  <tr>
    <td align="center" width="50%">
      <img src="gpui-client/docs/captures/go-live-4k120-pure-black.jpg" alt="Go Live dialog configured for 4K at 120 fps with hardware NVENC" width="400" /><br />
      <sub><strong>Hardware Screen Sharing</strong> &mdash; Up to 4K @ 120 fps, Crisp 4:4:4, H.264 / HEVC / AV1</sub>
    </td>
    <td align="center" width="50%">
      <img src="gpui-client/docs/captures/settings-audio-processing-pure-black.jpg" alt="Audio processing settings with Studio Mode, Spatial Audio, and AEC3" width="400" /><br />
      <sub><strong>Voice DSP &amp; Studio Mode</strong> &mdash; DeepFilterNet3, system-wide AEC3, stereo Opus</sub>
    </td>
  </tr>
</table>
</div>

---

## Engineering Highlights

- **Native GPU UI, zero Electron overhead** &mdash; 31 modular Rust crates over GPUI with event-driven rendering (no idle polling loops, no per-frame hot-path allocations), a bounded 24 MiB texture/image cache, and OS-native regional date/time/number formatting.
- **Zero-knowledge end-to-end encryption** &mdash; Servers store and relay opaque ciphertext. Voice channels and screen shares use **MLS (RFC 9420)** group key agreement; DMs, encrypted channels, P2P calls, and P2P file transfers use authenticated **X25519 / Ed25519 + AES-256-GCM**.
- **Multi-vendor hardware media pipeline** &mdash; Real-time screen capture, encode, and decode across **NVIDIA, AMD, and Intel** on both Linux and Windows (`NVENC`, `AMF`, `Quick Sync`, `VA-API`, `Vulkan Video`, `NVDEC`, `D3D11VA`), with software `SVT-AV1` / `dav1d` fallback and `XOR FEC` + `NACK` loss recovery.
- **Federated self-hostable communities** &mdash; A lightweight single-process C++20 community server backed by **SQLite (WAL + FTS5)** hosts channels, roles, voice relays, attachments, soundboards, and clips, while a multi-threaded **PostgreSQL** central server handles identity, multi-device sync, presence, and signaling.
- **Sandboxed WebAssembly plugins** &mdash; Language-neutral `decibell_v1` ABI inside a fuel-metered, capability-gated `wasmi` runtime capable of streaming live game telemetry over an E2EE stream sideband to render native GPUI overlays.

---

## Architecture

```mermaid
flowchart LR
    subgraph Client["Native Desktop Client (Rust)"]
        UI["GPUI + wgpu UI<br/>(gpui-client/)"]
        Core["Shared Core<br/>(crates/decibell-core/)<br/>TLS · UDP Media · DSP · E2EE · MLS"]
        Wasm["WASM Sandbox<br/>(wasmi · decibell_v1)"]
        UI <-->|"EventSink / Commands"| Core
        UI <-->|"OverlayScene"| Wasm
        Wasm <-->|"E2EE Sideband"| Core
    end

    subgraph Central["Central Server (src/server/)"]
        CS["C++20 · Boost.Asio<br/>IO / DB / CPU Pools<br/>Ed25519 JWTs · Abuse Limits"]
        PG[("PostgreSQL 16<br/>(libpqxx)")]
        CS <--> PG
    end

    subgraph Community["Self-Hosted Community (src/community/)"]
        Comm["C++20 · Boost.Asio<br/>Single-Thread Hot Path<br/>+ Search & Sync Workers"]
        SQL[("SQLite<br/>WAL + FTS5")]
        Comm <--> SQL
    end

    Peer["Peer Client<br/>(DM Calls & P2P Files)"]

    Core <-->|"TLS :8080<br/>Auth · DMs · Presence · Signaling"| CS
    Core <-->|"TLS :8082 Chat · HTTPS :8085 Files<br/>UDP :8083 Voice · :8084 Video"| Comm
    Comm <-->|"TLS :8080<br/>Heartbeats · Invites · Memberships"| CS
    Core <-->|"Sealed UDP (AES-256-GCM)<br/>STUN + Hole Punch"| Peer
```

| Tier | Path | Stack | Responsibilities |
| :--- | :--- | :--- | :--- |
| **Native Desktop Client** | [`gpui-client/`](gpui-client/) | Rust 2024, GPUI, `wgpu`, FFmpeg 8 | Hardware-rendered UI, 4 themes, KaTeX math, syntax highlighting, GPU video decode, compositor overlay, updater |
| **Shared Native Core** | [`crates/decibell-core/`](crates/decibell-core/) | Rust, Tokio, `prost`, `rustls`, OpenMLS, `cpal`, Opus | Protocol state machines, TLS + cert pinning, voice DSP, capture + hardware encode, E2EE/MLS, P2P transfers, hotkeys |
| **Central Server** | [`src/server/`](src/server/) | C++20, Boost.Asio, OpenSSL, `libpqxx`, PostgreSQL | Accounts, UID-keyed identity, Ed25519 JWTs, multi-device sync (up to 8), DMs, friends, presence subscriptions, E2EE key directory & backups, call signaling |
| **Community Server** | [`src/community/`](src/community/) | C++20, Boost.Asio, OpenSSL, SQLite (WAL + FTS5) | Self-hostable server per community: channels, RBAC permissions, FTS5 search, UDP voice/video relay, tus-style HTTPS attachments, soundboards, DVR clips |
| **Wire Contract** | [`proto/messages.proto`](proto/messages.proto) | Protocol Buffers (`protoc` / `prost`) | Authoritative length-prefixed TCP wire contract shared across C++ servers and Rust core (3,600+ lines) |
| **WASM Plugins** | [`plugins/`](plugins/) | `wasmi`, Rust SDK (`wasm32`) | Sandboxed, capability-gated plugins with native GPUI overlay rendering and E2EE stream sideband |

---

## Key Capabilities

### Real-Time Voice & Audio DSP
- **48 kHz Opus Pipeline** &mdash; Up to 320 kbps per channel, VBR with in-band FEC, adaptive jitter buffer with packet-loss concealment (PLC), and zero per-packet heap allocations on the audio receive path via SPSC byte rings.
- **Neural Noise Suppression & System-Wide AEC3** &mdash; Choose between **Enhanced** ([DeepFilterNet3](https://github.com/Rikorose/DeepFilterNet)), **Standard** (RNNoise), or Off, paired with AEC3 echo cancellation referencing the entire system output (PipeWire on Linux, WASAPI loopback on Windows) plus AGC2 and speech-probability auto-gating.
- **2D Binaural Spatial Audio** &mdash; Interactive listener stage with per-speaker interaural time delay (ITD up to 0.65 ms), level difference (ILD), head-shadow/rear filtering, distance attenuation, and per-UID saved layouts.
- **Music / Studio Mode** &mdash; Live-switchable stereo 48 kHz Opus (music mode, complexity 10) bypassing speech DSP while preserving input gain, safety limiting, and clipping detection.
- **Community Soundboards & Privacy-Safe Hotkeys** &mdash; Compact tactile soundboard pad deck with live preview; global hotkeys use OS shortcut portals / exact passive grabs (`GlobalShortcuts` portal on Wayland, `RegisterHotKey` on Windows) and never install global keylogger hooks.

### Hardware Screen Sharing, Clipping & Annotations
- **Multi-Vendor GPU Encode & Decode** &mdash; Supports up to **4K @ 120 fps** and **Crisp 4:4:4** full-chroma HEVC RExt streaming. Hardware encode probes `NVENC`, `AMF`, `Quick Sync`, and `VA-API` (with `SVT-AV1` fallback); hardware decode prioritizes `Vulkan Video`, `NVDEC`, `VA-API`, and `D3D11VA` (with `dav1d` fallback).
- **Resilient UDP Video Transport** &mdash; MTU-safe 1200 B chunking with `XOR FEC` parity (budgeted inside the chosen bitrate) and bounded `NACK` selective retransmission before falling back to throttled keyframe requests.
- **Per-Application Audio Capture** &mdash; Share audio from selected applications, all apps, or all except specific apps via PipeWire taps (Linux) and WASAPI process-tree loopback (Windows), automatically excluding Decibell's own output.
- **Instant-Replay Clipping & Server Clips Gallery** &mdash; Zero-re-encode rolling replay buffers with a built-in trimmer, multi-track MP4 muxing, privacy opt-out (`FLAG_NO_CLIP`), and a zero-knowledge encrypted community Clips Gallery.
- **Live Collaborative Stream Annotations** &mdash; Real-time pen and laser annotations over shared streams with late-joiner sync and clip recording support.

### Messaging, Rich Media & Direct P2P Transfers
- **Rich Text, Code & Math** &mdash; Native Markdown formatting, 27-language syntax highlighting (`decibell-highlight`), native KaTeX math rendering (`decibell-tex`), Twemoji & GIF pickers, message reactions, replies, drafts, and SSRF-guarded link previews.
- **Resumable Chunked Attachments & FTS5 Search** &mdash; Off-band HTTPS attachment server with tus-style resumable uploads, ThumbHash placeholders, persistent inline audio/video players, and community-wide SQLite FTS5 search with structured filter chips (`from:`, `in:`, `has:`, `before:`, `after:`).
- **Direct E2EE P2P File Transfers** &mdash; Direct peer-to-peer file sharing over WAN-optimized sealed UDP with inline DM cards, auto-resume, speed caps, privacy controls, and Dual Self-HMAC persisted receipts.
- **Native Compositor Overlay & Curated Themes** &mdash; Click-through game HUD overlay for Windows and Wayland (`decibell-overlay`) gated to detected games, plus 4 built-in themes (`Pure Black`, `Pure Black (OLED)`, `Nocturne`, `Matinee`) with bundled IBM Plex Sans.

---

## Security & Cryptography

All cryptographic primitives run exclusively on clients inside [`crates/decibell-core/src/e2ee/`](crates/decibell-core/src/e2ee/). Central and community servers never hold private keys.

| Surface | Mechanism | Key Properties |
| :--- | :--- | :--- |
| **Authentication & Transport** | Ed25519 (EdDSA) JWTs + TLS 1.2+ | 24 h session tokens; 30-day audience-scoped resume tokens; SHA-256 certificate pinning (TOFU for central, central-pinned for communities) with explicit mismatch prompts |
| **Direct Messages** | Static X25519 + Ed25519, HKDF-SHA256, AES-256-GCM | Identity bundles bound to immutable account `uid`; TOFU safety numbers & downgrade protection; Argon2id (64 MiB) passphrase backups on central; OS keychain at-rest key |
| **Encrypted Text Channels** | Per-channel epoch keys + client-side chunked AEAD | Epoch keys escrowed via identity-sealed envelopes; attachments encrypted client-side in 64 KiB AES-256-GCM chunks with real metadata inside the message envelope |
| **Voice Channels & Streams** | **MLS (RFC 9420)** via OpenMLS | Per-session MLS group with periodic staggered epoch rotation; per-sender per-epoch AEAD media sealing; 20-digit **Voice Privacy Code**; fail-closed (no keys &rarr; no media) |
| **P2P Calls & File Transfers** | Identity-signed ephemeral X25519 + AES-256-GCM UDP | Ephemeral call keys signed by Ed25519 identity (fail-closed); outer `0xE5` AEAD framing with monotonic counters & replay window over STUN + UDP hole punching |
| **UDP Relay Abuse Protection** | Return-routability cookie handshake | Community relays require `BIND_CHALLENGE` / `BIND_ECHO` before forwarding any UDP traffic to an endpoint, preventing reflection and spoofed routing |

---

## WASM Plugin System

Decibell includes a sandboxed WebAssembly plugin framework ([`plugins/sdk/ABI.md`](plugins/sdk/ABI.md)) backed by **`wasmi`** (`decibell-plugins`):

- **Capability-based security** &mdash; Plugins declare explicit permissions in `plugin.toml` (`stream_sideband`, `stream_overlay`, `http_fetch` with exact host allow-lists & SSRF guards, `local_http_ingest`, `plugin_storage`, `steam_game_config` with user consent).
- **Deterministic fault isolation** &mdash; Every guest invocation executes under a configurable fuel ceiling (`fuel_per_call`) and memory cap (`memory_limit_mb`); traps or fuel exhaustion never crash the host, and 3 consecutive faults unload the plugin cleanly.
- **Language-neutral `decibell_v1` ABI** &mdash; Author plugins in Rust ([`decibell-plugin-sdk`](plugins/sdk/rust/decibell-plugin-sdk/)), AssemblyScript, TinyGo, or Zig.
- **Reference plugin** &mdash; [`plugins/dota2-tooltips/`](plugins/dota2-tooltips/) ingests Valve Game State Integration (GSI) telemetry and broadcasts it over Decibell's E2EE stream sideband so viewers get interactive hover tooltips and a Hero Inspector drawer directly on top of the live video stream.

---

## Repository Layout

```text
decibell/
├── crates/decibell-core/   # UI-agnostic Rust core (networking, TLS, media/DSP, E2EE, MLS, P2P, hotkeys)
├── gpui-client/            # Native Rust + GPUI desktop client (31 crates, themes, video decode, overlay, packaging)
│   ├── crates/             # Modular UI & subsystem crates (chat, voice, video, tex, highlight, plugins, overlay, ...)
│   ├── packaging/          # Linux (AppImage, .deb, tarball) and Windows (NSIS) packagers & verification
│   └── tools/              # GPUI patcher, static LGPL FFmpeg builder, vcpkg overlays, self-test runner
├── src/
│   ├── server/             # Central server (C++20, Boost.Asio, PostgreSQL, thread pools, abuse limits) + e2e/load tests
│   ├── community/          # Community server (C++20, Boost.Asio, SQLite WAL/FTS5, UDP relay, DVR clips) + e2e tests
│   └── common/             # Shared C++ framing, UDP packet definitions, Ed25519 helpers
├── proto/messages.proto    # Authoritative Protobuf wire contract (C++ protoc & Rust prost)
├── plugins/                # WASM plugin ABI spec, Rust SDK, and reference plugins (dota2-tooltips)
├── tools/
│   ├── dev/                # One-command local full-stack dev harness (PostgreSQL + central + 3 seeded communities)
│   ├── perf/               # Cross-platform memory, CPU, GPU, wakeup, and startup benchmarking suite
│   └── windows/            # Automated Windows developer toolchain bootstrap script
├── aur/                    # Arch Linux AUR packaging recipes (decibell-native-bin)
└── docs/                   # Feature catalogue, architecture specs, mobile native design specs, review logs
```

---

## Getting Started

### Prebuilt Binaries

Download prebuilt packages from [GitHub Releases](https://github.com/sunkhan/decibell/releases):
- **Linux**: `AppImage` (with self-update), `.deb` (Ubuntu 24.04 / Debian 13), `.tar.xz`, or AUR (`aur/decibell-native-bin/`)
- **Windows**: Per-user NSIS installer (`.exe`)

---

### Building the Native Client from Source

<details>
<summary><strong>Linux (Ubuntu 24.04 / Debian 13 or equivalent)</strong></summary>

1. **Install system prerequisites** (Rust stable, Node.js 20+, `protoc` 27.x, CMake, Ninja, pkg-config, and audio/display/VA-API headers):
   ```sh
   sudo apt-get update && sudo apt-get install -y --no-install-recommends \
     libxkbcommon-dev libxkbcommon-x11-dev libxcb1-dev libxcb-xkb-dev \
     libwayland-dev libvulkan-dev libasound2-dev libpipewire-0.3-dev \
     libspa-0.2-dev libclang-dev libopus-dev libdbus-1-dev \
     libfontconfig-dev libfreetype-dev libva-dev libdrm-dev \
     pkg-config cmake ninja-build python3-venv protobuf-compiler
   ```

2. **Fetch pinned GPUI sources, build static LGPL FFmpeg (NVENC/VA-API/dav1d/SVT-AV1), and fetch pinned assets**:
   ```sh
   cd gpui-client
   ./tools/fetch-gpui.sh
   ./tools/build-ffmpeg.sh
   node tools/fetch-assets.mjs
   ```

3. **Build the client**:
   ```sh
   # Development build (supports DECIBELL_CENTRAL for the local test stack)
   cargo build --release -p decibell-app --features dev-local

   # Production "ship" build (strips dev hooks and pins OS keychain storage)
   cargo build --locked --release -p decibell-app --no-default-features --features ship
   ```

</details>

<details>
<summary><strong>Windows (x64, MSVC)</strong></summary>

1. **Bootstrap the toolchain** (installs VS 2022 Build Tools, Node 20, CMake, `protoc`, LLVM/`libclang`, Rust stable, and pinned vcpkg FFmpeg with `nvcodec`, `amf`, `qsv`, `dav1d`, and `svt-av1`):
   ```powershell
   .\tools\windows\setup-dev.ps1
   ```

2. **Open a new shell, fetch GPUI & assets, and build**:
   ```powershell
   cd gpui-client
   bash tools/fetch-gpui.sh
   node tools/fetch-assets.mjs
   $env:CMAKE_POLICY_VERSION_MINIMUM = "3.5"

   # Development build
   cargo build --release -p decibell-app --features dev-local

   # Production "ship" build
   cargo build --locked --release -p decibell-app --no-default-features --features ship
   ```

</details>

---

### Running a Local Full-Stack Environment (Linux / WSL2)

Spin up an isolated local PostgreSQL 16 instance, Central server, and three seeded Community servers (*Daily Gaming* with 10,000 fixture messages, *Rustaceans*, and *Design Lab*) without touching any production server:

```sh
tools/dev/local-stack.sh setup    # build C++ servers & test dependencies
tools/dev/local-stack.sh up       # start PostgreSQL, central, and 3 communities
tools/dev/local-stack.sh seed     # seed accounts, DMs, channels, roles, and attachments
tools/dev/local-stack.sh smoke    # verify TLS pinning, auth, history, and HTTPS Range fetches

eval "$(tools/dev/local-stack.sh client-env)"   # exports DECIBELL_CENTRAL=127.0.0.1:18080
```

Launch a `dev-local` client build and sign in with any seeded test account (e.g., `alice` / `decibell-test-1`). See [`tools/dev/README.md`](tools/dev/README.md) for details.

---

### Building & Self-Hosting the C++20 Servers

Requires a C++20 compiler, CMake &ge; 3.20, Boost, Protobuf, OpenSSL, `jwt-cpp`, `nlohmann_json`, and `libpqxx` (SQLite is fetched/pinned automatically via [`cmake/DecibellSQLite.cmake`](cmake/DecibellSQLite.cmake)):

```sh
cmake -B build -DCMAKE_BUILD_TYPE=Release
cmake --build build --target decibell_server decibell_community -j
```

See [`ARCHITECTURE.md`](ARCHITECTURE.md) §1 for required environment variables (`DECIBELL_DB_CONN`, `DECIBELL_COMMUNITY_SECRET`, `DECIBELL_JWT_PUBLIC_KEY_FILE`, TLS certificates, and port bindings).

---

## Testing & Verification

Decibell maintains automated verification across every tier of the stack:

```sh
# 1. Shared Rust core unit tests (crypto, TLS pins, STUN/hole-punch, jitter, DSP)
cd crates/decibell-core && cargo test --lib

# 2. Native GPUI client workspace & sample-exact audio tests
cd gpui-client && cargo test --locked --workspace --lib --bins

# 3. Verify pinned asset hashes
node gpui-client/tools/fetch-assets.mjs --check

# 4. Community server black-box E2E suite (780+ assertions)
cd src/community/tests && D=/tmp/decibell-deps && ./setup_deps.sh "$D" ../../.. \
  && ./build.sh "$D" ../../.. "$D/community_server" \
  && DECIBELL_E2E_PB="$D/pb" DECIBELL_E2E_SERVER="$D/community_server" DECIBELL_E2E_RUN="$D/run" python3 e2e.py

# 5. Central server black-box E2E suite against bundled PostgreSQL 16 (420+ assertions)
#    (Also supports ThreadSanitizer, ASan+UBSan, and load testing via load.py)
cd src/server/tests && D=/tmp/decibell-central-deps && ./setup_deps.sh "$D" ../../.. \
  && ./build.sh "$D" ../../.. "$D/central_server" \
  && DECIBELL_E2E_PB="$D/pb" DECIBELL_E2E_SERVER="$D/central_server" DECIBELL_E2E_RUN="$D/run" "$D/pgvenv/bin/python" -I e2e.py
```

Additional tooling includes private-display headless UI self-tests (`gpui-client/tools/selftest.sh --private-display`) and a cross-platform resource/latency benchmark harness (`tools/perf/`).

---

## Documentation

| Document | Contents |
| :--- | :--- |
| [`ARCHITECTURE.md`](ARCHITECTURE.md) | Complete system reference: servers, tokens, wire protocol, E2EE/MLS, UDP media plane |
| [`docs/FEATURES.md`](docs/FEATURES.md) | Exhaustive user-visible feature catalogue mapped to source files and specs |
| [`docs/README.md`](docs/README.md) | Index of architectural design specs (including mobile SwiftUI/Compose & remote game takeover) |
| [`gpui-client/PACKAGING.md`](gpui-client/PACKAGING.md) | Ship builds, Linux & Windows packaging, Ed25519-signed updates, LGPL compliance |
| [`plugins/sdk/ABI.md`](plugins/sdk/ABI.md) | `decibell_v1` WebAssembly plugin ABI, host imports, and capability model |
| [`THIRD_PARTY_LICENSES.md`](THIRD_PARTY_LICENSES.md) | Third-party attributions and LGPL v2.1+ FFmpeg compliance notices |

---

## Licensing & Third-Party Notices

The Decibell project license has not yet been finalized (source is currently visible for review; no open-source license grant is implied). Third-party libraries and redistributable components &mdash; including LGPL v2.1+ FFmpeg builds (with no GPL components linked), dav1d, SVT-AV1, and permissive Rust/C++ dependencies &mdash; are documented in [`THIRD_PARTY_LICENSES.md`](THIRD_PARTY_LICENSES.md) and bundled with every release.
