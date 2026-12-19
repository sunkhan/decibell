# Plugin Framework & Dota 2 Tooltips Overlay (Native Client)

Status: design 2026-12-19. Native client (`gpui-client/` + `crates/decibell-core/`),
minimal generic wire/relay additions (`proto/messages.proto`, `src/community/`,
`src/server/`), and open-source plugin SDK & official reference plugin (`plugins/`).
Electron is abandoned and not targeted.

## Goals & Owner Decisions (2026-12-19)

Lay the groundwork for a lightweight, sandboxed, open-source plugin framework for
Decibell, validated end-to-end by its first official external-format plugin: a
**Dota 2 Tooltips** stream overlay (equivalent to the Twitch Dota 2 Tooltips
extension) powered by Valve's official Game State Integration (GSI).

- **Runtime**: WebAssembly via **`wasmi`** (~1–2 MB binary overhead, pure Rust,
  zero JIT / W^X memory, deterministic fuel and linear-memory sandboxing). Supports
  plugins written in Rust, TypeScript/AssemblyScript, Go (TinyGo), Zig, or any
  language targeting `wasm32`.
- **Stream contexts**: Works in both **community voice channel streams** and
  **P2P DM call streams** via a generic, opaque, end-to-end encrypted
  `StreamPluginData` wire transport.
- **Dota 2 packaging**: Shipped as the **first official external-format plugin**
  (`org.decibell.dota2-tooltips`, distributed as a `.dcplugin` / directory bundle
  using the exact same `plugin.toml` manifest, capability gates, and SDK as
  third-party plugins).
- **Dota 2 scope (v1)**: Both **player POV** and **spectator** Valve Game State
  Integration (GSI), plus a collapsible **Hero Inspector Drawer** fallback when
  stream HUD geometry does not align with the frame. No computer-vision / frame
  pixel scraping.

### Explicit Non-Goals

- Unsandboxed native dynamic libraries (`.dll` / `.so`) or arbitrary OS process
  spawning by plugins.
- Exposing GPUI's Rust API directly to plugins: all plugin UI is declarative and
  rendered natively by GPUI, so overlays automatically follow Decibell's themes,
  survive GPUI pin upgrades, and cannot crash the host.
- GPU→CPU video frame readback or computer-vision HUD scraping (preserves
  `decibell-video`'s zero-copy hardware decode pipeline).
- Server-side plugin execution, payload inspection, or persistence: community and
  central servers relay opaque E2EE ciphertext only.
- Remote plugin marketplace, signing PKI, or auto-updater in v1 (local directory /
  `.dcplugin` zip import and official bundled/imported plugin first).

### Resource Invariants

Consistent with `CLAUDE.md`, plugins must preserve Decibell's lean native footprint:

- **Zero idle cost**: While no plugins are enabled, there are zero plugin threads,
  zero timers, zero `wasmi` instances, and zero loopback HTTP listeners.
- **Lazy activation**: A plugin's `wasmi` instance and declared ingress hooks spin
  up only when its activation trigger matches (streaming, watching a stream, or
  running a matching Steam game via `activity::steam`) and tear down cleanly when
  the trigger ends.
- **Zero per-frame overhead**: Hit-testing runs purely in Rust against cached
  normalized hitboxes on the viewer side. Moving the mouse across the video causes
  zero WASM calls and zero GPUI redraws unless the pointer crosses a hitbox boundary
  or the overlay scene changes.

---

## Architecture Overview

```
Streamer (gpui-client)                                Viewer (gpui-client)
┌──────────────────────────────┐                      ┌──────────────────────────────┐
│ Game (e.g. Dota 2 GSI)       │                      │ FocusView / CallStage        │
│  └─ HTTP POST 127.0.0.1      │                      │  ├─ StreamZoom inverse map   │
└──────────────┬───────────────┘                      │  ├─ Pure-Rust hitbox test    │
               ▼                                      │  └─ Native GPUI tooltips     │
┌──────────────────────────────┐                      └──────────────▲───────────────┘
│ decibell-plugins (Host)      │                                     │ OverlayScene
│  ├─ Loopback HTTP ingest     │                      ┌──────────────┴───────────────┐
│  ├─ Capability gate          │                      │ decibell-plugins (Host)      │
│  └─ wasmi Worker Thread      │                      │  ├─ wasmi Worker Thread      │
│      └─ on_event(HttpIngest) │                      │  │   ├─ on_event(Sideband)   │
└──────────────┬───────────────┘                      │  │   └─ on_hover(hitbox_id)  │
               │ host_send_sideband                   │  ├─ Allow-listed http_fetch  │
               ▼                                      │  └─ plugin_storage cache     │
┌──────────────────────────────┐                      └──────────────▲───────────────┘
│ decibell-core                │                                     │ plaintext
│  ├─ Frame [ver|id|body]      │                      ┌──────────────┴───────────────┐
│  └─ E2EE seal                │                      │ decibell-core                │
│     • MLS Kind::PluginData   │                      │  └─ E2EE open + replay check │
│     • DM X25519 call key     │                      └──────────────▲───────────────┘
└──────────────┬───────────────┘                                     │
               │ TCP (STREAM_PLUGIN_DATA / CallSignal::PLUGIN_DATA)  │
               └──────────────► Community / Central Relay ───────────┘
                                • stamps from_uid
                                • enforces 16 KB & 5/s burst 10
                                • forwards to stream_watchers_ / call peer only
                                • never persists, never sees plugin_id
```

### Module Split

| Layer | Location | Responsibility |
|---|---|---|
| Wire contract | `proto/messages.proto` | `STREAM_PLUGIN_DATA` (225), `CallSignal::Kind::PLUGIN_DATA` (14), `StreamPluginData` message |
| Servers | `src/community/main.cpp`, `src/server/main.cpp` | Authenticated `from_uid` stamping, size/rate caps, forwarding to `stream_watchers_` (voice) or call peer (DM), zero persistence |
| Core E2EE & routing | `crates/decibell-core/src/media/frame_crypto.rs`, `crates/decibell-core/src/net/`, `crates/decibell-core/src/api/` | `Kind::PluginData` MLS sealing, DM call HKDF key derivation, inner framing (`plugin_id` hidden inside ciphertext), `STREAM_WATCHER_NOTIFY` late-joiner hook |
| Steam discovery | `crates/decibell-core/src/activity/steam.rs` | Reuse `SteamIndex::find_by_app_id` for consented `steam_game_config` writes |
| Plugin runtime & UI | `gpui-client/crates/decibell-plugins/` *(new crate)* | `plugin.toml` manifest, `.dcplugin` installer, capability gate, `wasmi` host/ABI, worker thread, loopback HTTP ingest, allow-listed HTTPS fetch, sandboxed storage, declarative `OverlayScene` + GPUI renderer |
| Stream integration | `gpui-client/crates/decibell-voice/src/{focus.rs,calls.rs,zoom.rs}` | Mount `StreamOverlayLayer`, inverse zoom/pan coordinate transform, hover hit-testing, scrim toggle & inspector drawer, suppression during Remote Game Takeover / pan-drag |
| Settings UI | `gpui-client/crates/decibell-settings/src/tabs/` *(new `plugins.rs`)* | `Plugins` tab: install, enable/disable, permission consent prompts, per-plugin setup actions, runtime status |
| Open-source SDK | `plugins/sdk/` *(new)* | `decibell-plugin-sdk` Rust crate + ABI specification for non-Rust WASM toolchains |
| Reference plugin #1 | `plugins/dota2-tooltips/` *(new)* | `org.decibell.dota2-tooltips` WASM plugin, GSI config template, HUD hitbox table, patch data loader, tooltip builder |

---

## Part I — Wire Contract & E2EE Sideband (`StreamPluginData`)

### Why TCP Instead of UDP

Unlike `REMOTE_INPUT` (small, latency-critical 125 Hz state packets capped at 256 B
in `src/common/udp_packet.hpp`), plugin stream metadata such as a full 10-player
Dota 2 spectator snapshot is several kilobytes (exceeding the 1200 B UDP MTU) and
updates infrequently (~0.5–2 Hz). Routing it over the existing reliable, ordered
TCP signaling channel avoids manual fragmentation/reassembly and guarantees diffs
never apply out of order or silently drop.

### Protobuf Additions (`proto/messages.proto`)

Current highest identifiers verified in `proto/messages.proto`:
- `Packet::Type` max: `DM_REACTION_UPDATED = 224`
- `Packet` oneof max: `dm_reaction_updated = 224`
- `CallSignal::Kind` max: `TAKEOVER = 13`
- `CallSignal` max field: `takeover = 13`

Additions:

```protobuf
message Packet {
  enum Type {
    // ...
    STREAM_PLUGIN_DATA = 225;  // streamer→community→stream_watchers_; opaque E2EE sideband
  }
  oneof payload {
    // ...
    StreamPluginData stream_plugin_data = 225;
  }
}

message StreamPluginData {
  int64  from_uid       = 1;  // server-stamped; clients never trust sender value
  string stream_id      = 2;  // active stream identifier (or call_id in DM calls)
  uint64 seq            = 3;  // monotonic per-streamer sequence number
  bool   is_snapshot    = 4;  // true when payload is a full replaceable state snapshot
  bytes  sealed_payload = 5;  // E2EE envelope (<= 16384 bytes)
}

message CallSignal {
  enum Kind {
    // ...
    PLUGIN_DATA = 14;  // streamer→peer in an answered call: opaque stream plugin sideband
  }
  // ...
  StreamPluginData plugin_data = 14;  // PLUGIN_DATA only
}
```

### Inner Plaintext Framing (Hides `plugin_id` from Servers)

`plugin_id` lives **inside** `sealed_payload` so neither community nor central
servers can observe which game or add-on a streamer is running:

```
[version: u8 = 1]
[plugin_id_len: u16 LE]
[plugin_id: UTF-8 bytes (validated reverse-DNS, max 64 B)]
[body: opaque plugin bytes (max 16000 B)]
```

### E2EE Sealing

1. **Community voice channel (MLS)**:
   - Extend `Kind` in `crates/decibell-core/src/media/frame_crypto.rs` with
     `Kind::PluginData` (`label = b"plugin-data"`, `index = 4`, derived from the
     channel MLS exporter `KeyRing` just like `Voice` / `StreamAudio` / `Video` /
     `RemoteInput`).
   - Ciphertext layout inside `sealed_payload`:
     `[epoch: u32 LE][counter: u64 LE][AES-256-GCM ct][tag: 16 B]` (28 B overhead).
   - Nonce: `counter` (LE, zero-prefixed to 12 B) from `next_audio_counter` (unique
     process-wide sequence so restarting a stream never reuses a nonce inside an epoch).
   - AAD: `b"plugin-data" || from_uid (i64 LE) || seq (u64 LE)`.
   - Keeps the existing `PREVIOUS_EPOCH_GRACE` (2 s) and `SEALING_GRACE` (500 ms)
     epoch-rotation semantics unchanged, plus replay checking.
   - Because `Kind::PluginData` travels over TCP (no UDP packet type byte), it does
     not allocate a new `UdpPacketType` in `src/common/udp_packet.hpp`.

2. **P2P DM call (X25519 call key)**:
   - Derive a dedicated directional key via HKDF-Expand from the call's X25519 shared
     secret with info `b"decibell-call-plugin-data"`.
   - Ciphertext layout inside `sealed_payload`:
     `[counter: u64 LE][AES-256-GCM ct][tag: 16 B]` (24 B overhead).
   - AAD: `b"plugin-data" || from_uid (i64 LE) || seq (u64 LE)`.

### Server Validation & Limits

- **Community server (`src/community/main.cpp`)**:
  - Sender must be in a voice channel and own an active stream matching `stream_id`.
  - Server overwrites `from_uid` with the authenticated session's UID.
  - Rejects `sealed_payload.size() > 16384` (16 KB).
  - Per-streamer token bucket: **5 messages/sec sustained, burst 10**; excess dropped.
  - Forwards **only** to sessions currently subscribed in that stream's
    `stream_watchers_` set. Never persists or logs payload contents.
- **Central server (`src/server/main.cpp`)**:
  - Validates the sender is the active streamer in an answered call matching `call_id`.
  - Overwrites `from_uid`; enforces the same 16 KB cap and 5/s burst-10 token bucket.
  - Forwards strictly to the call peer's active session. Never persists.

### Late-Joiner Snapshot Sync

- Whenever a streamer sends a message with `is_snapshot = true`, the host caches the
  latest snapshot bytes per `(plugin_id, stream_id)` in memory (bounded to 16 KB per
  active plugin; cleared when the stream ends).
- On `STREAM_WATCHER_NOTIFY` (community) or peer stream-start/watch (DM), the host
  re-sends the cached `is_snapshot = true` payload after a **500 ms debounce** so
  multiple viewers joining together coalesce into a single broadcast.

---

## Part II — Plugin Framework (`decibell-plugins`)

### Package Format & Directory Layout

A plugin is either an unpacked directory or a `.dcplugin` zip archive containing
`plugin.toml`, the compiled `.wasm` module, and optional static assets (icons).

- **Install directory**: `<user_data_dir>/plugins/<plugin_id>/`
- **Writable storage / cache**: `<user_data_dir>/plugin-data/<plugin_id>/`
  (isolated per plugin; default quota **32 MB**)
- **Archive safety**: `.dcplugin` import enforces an uncompressed size cap (32 MB),
  rejects `..` / absolute paths (zip-slip protection), rejects symlinks, and
  validates `plugin_id` matches `^[a-z0-9][a-z0-9._-]{2,63}$` (reverse-DNS recommended).

### Manifest Schema (`plugin.toml`)

```toml
[plugin]
id = "org.decibell.dota2-tooltips"
name = "Dota 2 Tooltips"
version = "0.1.0"
api_version = 1
entry = "plugin.wasm"
description = "Interactive hover tooltips for Dota 2 streams powered by Valve GSI."
author = "Decibell Contributors"
license = "MIT"
homepage = "https://github.com/sunkhan/decibell"

[runtime]
memory_limit_mb = 16   # default 16, hard cap 64
fuel_per_call = 5000000 # ~5 ms budget per invocation

[activation]
on_stream_start = true
on_stream_watch = true
steam_app_ids = [570]  # optional fast hint via activity::steam

[capabilities]
stream_sideband = true
stream_overlay = true
local_http_ingest = { path = "/ingest/org.decibell.dota2-tooltips", max_body_kb = 256 }
http_fetch = { allow_hosts = ["www.dota2.com"], max_response_mb = 8 }
steam_game_config = { app_id = 570, allowed_paths = ["game/dota/cfg/gamestate_integration/gamestate_integration_decibell.cfg"] }
plugin_storage = { max_mb = 32 }

[ui]
overlay_toggle_label = "Dota 2 Tooltips"
inspector_title = "Hero Inspector"
```

### Capability-Based Permission Model

All capabilities are **deny-by-default**. Decibell displays human-readable permission
prompts when installing or enabling a plugin, and automatically pauses + re-prompts
if an upgraded version adds a new capability.

| Capability | Manifest Parameters | Runtime Enforcement | User Consent UX |
|---|---|---|---|
| `stream_sideband` | `bool` | Allows `host_send_sideband` (≤ 16 KB, rate-limited 5/s burst 10) and receiving decrypted messages matching `plugin_id`. | Shown in install/enable dialog ("Send & receive encrypted stream data"). |
| `stream_overlay` | `bool` | Allows `host_set_overlay` to publish hitboxes, status badge, hover cards, and inspector drawer content. | Shown in install/enable dialog ("Draw interactive overlays on watched streams"). |
| `local_http_ingest` | `path`, `max_body_kb` | Shared single loopback HTTP server on `127.0.0.1:41970` (configurable port if occupied; starts only when ≥ 1 enabled ingest plugin is active). Routes `POST <path>` only; rejects non-loopback `RemoteAddr`, enforces body cap and `Content-Type: application/json`. | Shown in install/enable dialog ("Accept local data from games on this PC"). |
| `http_fetch` | `allow_hosts`, `max_response_mb` | Allows HTTPS-only `GET` via `host_http_get` strictly to exact allow-listed hostnames. Rejects redirects off the allow-list, private/link-local/loopback IPs (SSRF guard), and oversized responses. | Lists exact hostnames in install/enable dialog. |
| `steam_game_config` | `app_id`, `allowed_paths` | Resolves install dir via `SteamIndex::find_by_app_id` (`crates/decibell-core/src/activity/steam.rs`). Rejects `..`, absolute paths, and symlinks escaping the app directory; validates canonicalized containment before any write/delete. | **Explicit per-action modal** showing the exact destination path and file contents before writing or removing. |
| `plugin_storage` | `max_mb` | Scoped key-value / file store inside `<user_data_dir>/plugin-data/<plugin_id>/`. Rejects traversal keys; enforces byte quota (default 32 MB, max 128 MB). | Shown in install/enable dialog ("Store cached data locally (up to N MB)"). |

### WASM Runtime (`wasmi`) & ABI (`decibell_v1`)

#### Execution & Fault Isolation

- **Engine**: `wasmi` interpreter with fuel metering enabled and linear memory capped
  at `runtime.memory_limit_mb` (default 16 MB, hard cap 64 MB).
- **Threading**: Active plugins run on a dedicated background plugin worker thread
  managed by `decibell-plugins` — never on the GPUI UI thread and never on
  `decibell-core`'s audio/video threads. When zero plugins are active, the worker
  thread does not exist.
- **Fault handling**: Each guest invocation receives a fresh fuel budget
  (`runtime.fuel_per_call`, default ~5 ms). Traps (fuel exhaustion, OOM, unreachable,
  bad pointer/length) are caught cleanly without affecting Decibell; after **3
  consecutive faults**, the host unloads the plugin, marks it faulted, and emits a
  toast explaining why.

#### ABI Calling Convention

Length-prefixed UTF-8 / binary slices encoded as `(ptr: i32, len: i32)` in guest
linear memory. Complex payloads use JSON (or MessagePack for compact sideband bodies
if a plugin prefers — the host never parses `body`). Return values write a packed
`(ptr << 32) | len` (`u64`) or status code (`i32`, `0` = OK, negative = error code).

**Guest Exports (implemented by every plugin):**

| Export | Signature | Purpose |
|---|---|---|
| `decibell_abi_version` | `() -> u32` | Must return `1` (`decibell_v1`). |
| `alloc` | `(len: i32) -> i32` | Reserve `len` bytes in guest memory for host writes. |
| `dealloc` | `(ptr: i32, len: i32)` | Release a previously allocated buffer. |
| `plugin_init` | `(ctx_ptr: i32, ctx_len: i32) -> i32` | Called on activation with role (`streamer` / `viewer` / `both`), locale, and plugin settings. |
| `plugin_shutdown` | `()` | Called on stream end, disable, or app exit (flush state if needed). |
| `on_event` | `(event_ptr: i32, event_len: i32) -> i32` | Receives host events: `HttpIngest`, `SidebandMessage`, `StreamContextChanged`, `HttpResponse`, `Action`, `TimerTick` (if requested). |
| `on_hover` | `(id_ptr: i32, id_len: i32) -> u64` | Called lazily **only when the hovered hitbox ID changes**; returns a serialized `OverlayCard` JSON (or empty to hide). |
| `on_action` | `(id_ptr: i32, id_len: i32) -> i32` | Handles user-clicked setup/inspector actions (e.g. `install_gsi`, `refresh_data`). |

**Host Imports (module `"decibell_v1"`):**

| Import | Signature | Capability | Purpose |
|---|---|---|---|
| `host_log` | `(level: i32, ptr: i32, len: i32)` | *(always)* | Rate-limited log sink tagged with `[plugin:<id>]`. |
| `host_now_ms` | `() -> i64` | *(always)* | Monotonic / wall clock milliseconds for throttling & cache TTL. |
| `host_send_sideband` | `(is_snapshot: i32, ptr: i32, len: i32) -> i32` | `stream_sideband` | Enqueues opaque `body` bytes for E2EE framing & TCP relay. |
| `host_set_overlay` | `(ptr: i32, len: i32) -> i32` | `stream_overlay` | Publishes a new declarative `OverlayScene` to the active stream view. |
| `host_http_get` | `(req_id: i64, url_ptr: i32, url_len: i32) -> i32` | `http_fetch` | Dispatches an async allow-listed HTTPS GET; result returns via `on_event(HttpResponse)`. |
| `host_storage_read` | `(key_ptr: i32, key_len: i32) -> u64` | `plugin_storage` | Reads a stored blob (returns `0` if absent). |
| `host_storage_write` | `(key_ptr: i32, key_len: i32, val_ptr: i32, val_len: i32) -> i32` | `plugin_storage` | Writes a blob inside the plugin's quota. |
| `host_storage_delete` | `(key_ptr: i32, key_len: i32) -> i32` | `plugin_storage` | Deletes a stored blob. |
| `host_request_steam_config` | `(ptr: i32, len: i32) -> i32` | `steam_game_config` | Opens the host consent modal to write/remove an allow-listed config file in the Steam app dir. |

#### Multi-Language SDK (`plugins/sdk/`)

- `plugins/sdk/rust/decibell-plugin-sdk`: Safe ergonomic Rust wrapper crate that
  handles `alloc`/`dealloc`, ABI shims, serde types for `OverlayScene` / `OverlayCard`
  / `Widget`, and a `decibell_plugin!(MyPlugin)` macro.
- `plugins/sdk/ABI.md`: Language-neutral specification with minimal examples for
  AssemblyScript/TypeScript, TinyGo, and Zig.

### Declarative Overlay & UI Schema (GPUI-Rendered)

Plugins never emit HTML, CSS, or pixels. They publish an immutable `OverlayScene`:

```json
{
  "status_badge": { "label": "Dota 2 · Spectating", "tone": "accent" },
  "calibration": { "mode": "panorama_bottom_top", "note": null },
  "hitboxes": [
    {
      "id": "ability:0",
      "label": "Blade Fury",
      "anchor": {
        "kind": "panorama_height_anchored",
        "ref_height": 1080.0,
        "origin": "bottom_center",
        "dx": -186.0, "dy": -108.0, "w": 64.0, "h": 64.0
      }
    }
  ],
  "inspector_panel": { "title": "Juggernaut (Lv. 12)", "body": { "kind": "v_stack", "children": [] } }
}
```

#### Coordinate Anchoring Modes

1. **`frame_normalized`**: `{ x, y, w, h }` in `[0.0, 1.0]` relative to the decoded
   video frame. Ideal for general overlays.
2. **`panorama_height_anchored`**: `{ ref_height, origin, dx, dy, w, h }` where
   `origin` is one of `bottom_center`, `top_center`, `top_left`, `top_right`.
   The host computes `scale = frame_h / ref_height` and anchors `(dx * scale, dy * scale)`
   relative to that edge/center of the decoded video frame. This matches how Valve's
   Panorama UI actually scales across **16:9, 16:10, 21:9, and 4:3** without the
   plugin needing to know the viewer's window or monitor resolution.

#### Widget Vocabulary

Rendered natively by GPUI using Decibell's active theme (`Pure Black`, `Pure Black
(OLED)`, `Nocturne`, `Matinee`):

| Widget | Properties |
|---|---|
| `VStack` / `HStack` | `gap`, `align`, `children` |
| `Header` | `title`, `subtitle?`, `icon?`, `tone?`, `badge?` |
| `Text` / `RichText` | `spans` with `bold`, `dim`, and semantic `tone` |
| `KeyValue` | `label`, `value`, `tone?` |
| `TagRow` | compact pills (e.g. `Scepter Owned`, `Pierces BKB`, `Magical`) |
| `ProgressBar` | `value`, `max`, `tone` (e.g. mana/cooldown/stats) |
| `Divider` | horizontal separator |
| `IconRef` | references a cached plugin image (allow-listed path inside `plugin-data` or bundle; decoded safely within strict dimension caps) |

**Semantic tones**: `Primary`, `Muted`, `Accent`, `Positive`, `Warning`, `Danger`,
`Gold`, `Mana`, `Cooldown`, `Scepter`, `Shard`, `Facet`.

### Integration with `FocusView`, `CallStage`, and `StreamZoom`

- Mount a lightweight `StreamOverlayLayer` over the video quad in both
  `gpui-client/crates/decibell-voice/src/focus.rs` (`FocusView`) and
  `gpui-client/crates/decibell-voice/src/calls.rs` (`CallStage`).
- Reuse `StreamZoom` (`gpui-client/crates/decibell-voice/src/zoom.rs`) to compute
  the exact inverse mapping from window pointer `(x, y)` → video viewport →
  zoomed/panned decoded frame `(u, v) ∈ [0, 1]²`. Hover hitboxes remain accurately
  aligned even at `5.0×` zoom!
- **Pure-Rust hit-testing**: Mouse moves only test `(u, v)` against the cached
  hitbox rects. Only when `new_hitbox_id != current_hitbox_id` does the host send
  `on_hover(id)` to the WASM worker and show/update the tooltip card positioned near
  the hitbox (clamped inside the stage bounds).
- **Suppression rules**:
  - Automatically hidden and non-interactive while **Remote Game Takeover** is
    engaged on the viewer side (never steals clicks or keys from gameplay).
  - Automatically hidden during an active `StreamZoom` pan-drag or minimap drag.
- **Controls in the stream scrim**:
  - When a watched stream has an active plugin overlay, add a compact overlay toggle
    pill (on/off per stream) and an Inspector Drawer button alongside existing scrim
    controls.
  - Tooltip cards are `pointer-events: none` (never swallow scroll-wheel zoom or
    click-to-focus/exit).

### Settings UI (`gpui-client/crates/decibell-settings/src/tabs/plugins.rs`)

Add a new **`Plugins`** tab to `SettingsOverlay` (`window.rs`):

- Installed plugins list with icon, name, version, author, enable/disable toggle,
  and live runtime status (`Idle`, `Active · Streamer`, `Active · Viewer`, `Faulted`).
- **Capability badges** (expandable to show exact allow-listed hosts, loopback paths,
  and Steam app IDs).
- **"Install plugin…"** action supporting both `.dcplugin` archives and unpacked
  development folders (with hot-reload button in dev builds for contributors).
- **Plugin actions panel** rendering buttons declared by the plugin (e.g.
  "Install Dota 2 GSI config", "Remove GSI config", "Refresh patch data") and
  status notices (e.g. "Waiting for Dota 2 GSI heartbeat…").

---

## Part III — Reference Plugin #1: Dota 2 Tooltips (`org.decibell.dota2-tooltips`)

### Manifest (`plugins/dota2-tooltips/plugin.toml`)

Uses the exact `plugin.toml` format shown in Part II with:
- `id = "org.decibell.dota2-tooltips"`
- `steam_app_ids = [570]`
- `local_http_ingest` on `/ingest/org.decibell.dota2-tooltips` (256 KB max body)
- `http_fetch` allow-listed to `["www.dota2.com"]` (8 MB max response)
- `steam_game_config` scoped strictly to AppID `570` and
  `game/dota/cfg/gamestate_integration/gamestate_integration_decibell.cfg`

### GSI Setup & Ingestion

When the streamer clicks **"Install Dota 2 GSI config"**, the plugin invokes
`host_request_steam_config`, which locates Dota 2 via `SteamIndex::find_by_app_id(570)`,
shows the user the exact path and contents below, and writes it only after consent:

```cfg
"Decibell Dota 2 Tooltips"
{
    "uri"        "http://127.0.0.1:41970/ingest/org.decibell.dota2-tooltips"
    "timeout"    "5.0"
    "buffer"     "0.1"
    "throttle"   "0.1"
    "heartbeat"  "10.0"
    "data"
    {
        "provider"    "1"
        "map"         "1"
        "player"      "1"
        "hero"        "1"
        "abilities"   "1"
        "items"       "1"
        "draft"       "1"
        "allplayers"  "1"
    }
}
```

- If `activity` detects Dota 2 running while streaming and no GSI heartbeat arrives
  within **10 seconds**, the streamer UI shows a gentle one-line hint: *"No GSI data
  received yet — restart Dota 2 after installing the config (or add
  `-gamestateintegration` to Steam launch options)."*
- Removing or disabling the plugin offers one-click cleanup of the `.cfg` file.

### Live State Schema (Player POV & Spectator)

Because the compacted state is small (~400 B for Player POV; ~2–3 KB for full
10-player Spectator mode), the plugin emits coalesced **`is_snapshot = true`**
payloads strictly when semantic tooltip fields change (ignoring rapid HP/mana/clock
jitter to keep bandwidth near zero — typically 0.1–1 Hz).

#### Player POV Snapshot
- `mode`: `"player"`
- `hero`: internal name (e.g. `npc_dota_hero_juggernaut`), `level`, `facet_id`,
  `aghanim_scepter`, `aghanim_shard`, `talents_mask` (u8 bitfield for the 8 talent nodes)
- `abilities`: ordered list (`ability0..N`) of `{ name, level, passive, ultimate, charges }`
- `items`:
  - `inventory[6]` (`slot0..5`): `{ name, charges, item_level }`
  - `backpack[3]` (`slot6..8`)
  - `teleport` (`teleport0`)
  - `neutral` (`neutral0`, optional enchantment id)

#### Spectator Mode Additions
- `mode`: `"spectator"`
- `selected_slot`: player slot currently focused in the bottom HUD
- `players[10]`: flattened from `allplayers` (team `radiant` / `dire`, slot `0..4`,
  hero, level, alive, facet, Aghs/Shard, talents, abilities, items) so hovering any
  of the **10 top-bar hero cards** shows that hero's summary card (and clicking
  opens them in the Inspector Drawer), while hovering the **bottom HUD** shows the
  currently spectated hero's abilities, items, facet, and talents.

#### Player POV Anti-Cheat Limitation (Explicit UX)
Valve intentionally restricts GSI while actively playing so only the streamer's own
hero is exposed. If the streamer clicks an enemy or ally hero in-game, the bottom
HUD shows that unit while GSI continues reporting the streamer's own hero.
- In Player POV mode, the status badge explicitly reads **`Dota 2 · Player POV`**.
- The tooltip header shows the hero name so a mismatch is immediately obvious.
- A collapsible **Hero Inspector Drawer** lets viewers browse the streamer's hero,
  abilities, facet, talents, and items at any time — including when the streamer
  captures a windowed desktop, ultrawide crop, or puts a webcam over part of the HUD.

### HUD Hitbox Geometry (`panorama_height_anchored`, `ref_height = 1080`)

Initial baseline rectangles (center-relative offsets tuned during Phase 4
calibration against live 16:9, 16:10, and 21:9 captures):

| Element | Origin | Approx. Geometry (1080p ref) | Notes |
|---|---|---|---|
| Bottom Hero Portrait | `bottom_center` | `dx: -360, dy: -136, w: 120, h: 128` | Shows hero overview, stats, and innate |
| Facet / Innate Badge | `bottom_center` | `dx: -242, dy: -138, w: 32, h: 32` | Shows active facet + innate description |
| Talent Tree Button | `bottom_center` | `dx: -232, dy: -102, w: 54, h: 54` | Highlights learned left/right talents |
| Ability Bar (4 / 5 / 6 slots) | `bottom_center` | Centered row starting `dx: -176` (4-slot), `-206` (5-slot), `-228` (6-slot); `dy: -102`, `w: 62, h: 62`, step `66` | Adapts dynamically to `abilities.len()` |
| Aghs Scepter / Shard Indicator | `bottom_center` | `dx: +128, dy: -102, w: 32, h: 58` | Shows Scepter & Shard upgrades + owned state |
| Inventory (`slot0..5`) | `bottom_center` | 3×2 grid starting `dx: +172, dy: -128`, `w: 60, h: 44`, col step `64`, row step `48` | Main 6 items |
| Backpack (`slot6..8`) | `bottom_center` | 3×1 row below inventory `dx: +172, dy: -32`, `w: 60, h: 32`, col step `64` | 3 backpack slots |
| Neutral Item (`neutral0`) | `bottom_center` | `dx: +368, dy: -122, w: 46, h: 46` | Neutral item + enchantment |
| TP Scroll (`teleport0`) | `bottom_center` | `dx: +368, dy: -62, w: 46, h: 46` | Town Portal Scroll slot |
| Top Bar — Radiant (5 cards) | `top_center` | 5 cards `w: 64, h: 38`, right-aligned to `-56` (mirror around timer) | Spectator mode only |
| Top Bar — Dire (5 cards) | `top_center` | 5 cards `w: 64, h: 38`, left-aligned from `+56` (mirror around timer) | Spectator mode only |

Viewers also get a per-stream toggle for **Inspector Drawer** and a simple vertical/scale
nudge if a streamer has a slightly cropped window capture.

### Patch Tooltip Database

- Zero bytes of Dota 2 data ship inside Decibell's base binary/installer.
- On first activation (or via **"Refresh patch data"**), the plugin fetches patch
  JSON via allow-listed `host_http_get` from `www.dota2.com/datafeed/` (`herolist`,
  `herodata` for active heroes on demand or batched, and `itemlist`), normalizes it
  into compact lookup tables, and stores it in `plugin_storage` with a 24-hour TTL.
- Tooltip cards render using the declarative widget vocabulary:
  - **Ability card**: Name, current level highlighted inside scaling value arrays
    (e.g. `90 / 120 / [150] / 180`), mana cost, cooldown, damage type, spell
    immunity piercing, description, and Aghanim's Scepter / Shard sections badged
    **Owned** or **Not owned**.
  - **Item card**: Name, gold cost, stats, active/passive effects, charges/level.
  - **Hero / Facet / Talent card**: Hero role tags, primary attribute, active facet,
    innate ability, and full 4-tier talent tree with selected choices highlighted.

---

## Part IV — Phased Rollout & Verification Plan

| Phase | Scope | Key Verification |
|---|---|---|
| **1 — Generic E2EE Sideband** | `proto/messages.proto`, `src/community/main.cpp`, `src/server/main.cpp`, `crates/decibell-core/src/media/frame_crypto.rs` (`Kind::PluginData`), DM call HKDF key, `STREAM_WATCHER_NOTIFY` late-joiner hook. | `cargo test --lib` (MLS + DM round-trip, replay rejection, inner `plugin_id` framing, oversize rejection); `src/community/tests/e2e.py` (watcher-only delivery, rate limit, 16 KB cap, `from_uid` stamping); `src/server/tests/e2e.py` + TSan/ASan. |
| **2 — Plugin Runtime & SDK** | `gpui-client/crates/decibell-plugins/` (`wasmi` engine, manifest parser, `.dcplugin` zip installer, capability gate, loopback HTTP ingest, allow-listed `http_fetch`, `steam_game_config` containment check, `plugin_storage`) + `plugins/sdk/rust/decibell-plugin-sdk` + `plugins/sdk/ABI.md`. | Unit tests for fuel exhaustion, linear memory cap, 3-fault auto-disable, zip-slip rejection, SSRF / redirect blocking, Steam symlink/traversal rejection, and loopback-only HTTP ingest. Verify `decibell-plugins` binary-size delta. |
| **3 — GPUI Overlay & Settings** | Declarative `OverlayScene` / widget GPUI renderer, `StreamOverlayLayer` in `FocusView` (`focus.rs`) and `CallStage` (`calls.rs`) wired to `StreamZoom` (`zoom.rs`), Inspector Drawer, and `decibell-settings` `Plugins` tab with consent modals. | GPUI selftests for `panorama_height_anchored` math across 16:9 / 16:10 / 21:9, inverse zoom/pan hit-testing, suppression during takeover & pan-drag, zero WASM calls during intra-hitbox mouse moves, and zero frames rendered while idle. |
| **4 — Dota 2 Tooltips Plugin** | `plugins/dota2-tooltips/` (`plugin.toml`, GSI parser for Player POV & Spectator, compact snapshot diffing, `dota2.com/datafeed` fetcher/cache, HUD hitbox layouts, tooltip & inspector builders). | Replay fixture tests with recorded Player POV & Spectator GSI JSON payloads (4/5/6-ability heroes, Scepter/Shard, Facets, Talents, Neutral items); manual live check with Dota 2 GSI across 16:9, 16:10, and 21:9; `tools/perf/` idle/active overhead check. |

### Open Details to Confirm Before Phase 1

1. **Default loopback ingest port**: `41970` with automatic fallback prompt if already
   in use (updating the generated `.cfg` URI to match).
2. **Official plugin distribution**: Ship `org.decibell.dota2-tooltips.dcplugin` as an
   optional resource alongside Decibell (never auto-enabled) or keep it as a separate
   GitHub release asset downloaded on demand from the `Plugins` tab.
3. **Overlay permission default for viewers**: Require a one-click "Enable overlay
   for this plugin" the first time a friend streams with a plugin you haven't
   installed, while never silently auto-installing or auto-running remote code.
