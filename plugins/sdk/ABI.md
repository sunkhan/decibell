# Decibell Plugin ABI (`decibell_v1`)

Language-neutral specification for WebAssembly plugins running inside Decibell's
sandboxed **`wasmi`** host (`gpui-client/crates/decibell-plugins`).

## Package Layout (`.dcplugin` or Directory)

A `.dcplugin` file is a standard ZIP archive (Stored or Deflate, max 256 files,
max 32 MB uncompressed, no symlinks, no `..` traversal) containing:

- `plugin.toml` — manifest and capability declarations
- `plugin.wasm` — compiled `wasm32` module (path set by `plugin.entry`)
- optional static icons/assets referenced via clean relative paths

### Minimal `plugin.toml`

```toml
[plugin]
id = "org.example.my-overlay"   # 3..=64 chars: [a-z0-9][a-z0-9._-]*
name = "My Overlay"
version = "0.1.0"
api_version = 1
entry = "plugin.wasm"
description = "Interactive overlay."
author = "You"
license = "MIT"

[runtime]
memory_limit_mb = 16            # default 16, max 64
fuel_per_call = 5000000         # default 5M, range 10K..=50M

[activation]
on_stream_start = true
on_stream_watch = true
steam_app_ids = []

[capabilities]
stream_sideband = true
stream_overlay = true
# local_http_ingest = { path = "/ingest/org.example.my-overlay", max_body_kb = 256 }
# http_fetch = { allow_hosts = ["api.example.com"], max_response_mb = 4 }
# steam_game_config = { app_id = 570, allowed_paths = ["game/dota/cfg/gamestate_integration/my.cfg"] }
# plugin_storage = { max_mb = 32 }
```

## Memory & Calling Convention

- Guest must export linear memory named `"memory"`.
- Byte slices pass as `(ptr: i32, len: i32)` in guest linear memory.
- Host-allocated return values pack as `u64`: `(ptr << 32) | len` (`0` = empty/absent).
  The host calls the guest's `alloc(len)` to reserve space and `dealloc(ptr, len)`
  after reading guest-returned buffers.

## Required Guest Exports

| Export | Signature | Notes |
|---|---|---|
| `decibell_abi_version` | `() -> u32` | Must return `1`. |
| `alloc` | `(len: i32) -> i32` | Reserve `len` bytes in linear memory. |
| `dealloc` | `(ptr: i32, len: i32)` | Free buffer returned by `alloc`. |
| `plugin_init` | `(ptr: i32, len: i32) -> i32` | JSON `PluginInitContext`; return `0` for OK. |
| `plugin_shutdown` | `()` | Cleanup hook before unload. |
| `on_event` | `(ptr: i32, len: i32) -> i32` | JSON `HostEvent`; return `0` for OK. |
| `on_hover` | `(ptr: i32, len: i32) -> u64` | UTF-8 `hitbox_id`; returns packed JSON `OverlayCard` or `0`. |
| `on_action` | `(ptr: i32, len: i32) -> i32` | UTF-8 `action_id`; return `0` for OK. |

## Host Imports (module `"decibell_v1"`)

| Import | Signature | Capability |
|---|---|---|
| `host_log` | `(level: i32, ptr: i32, len: i32)` | always (`0`=error, `1`=warn, `2`=info, `3`=debug) |
| `host_now_ms` | `() -> i64` | always |
| `host_send_sideband` | `(is_snapshot: i32, ptr: i32, len: i32) -> i32` | `stream_sideband` (≤ 16,000 B, 10 burst / 5 per s) |
| `host_set_overlay` | `(ptr: i32, len: i32) -> i32` | `stream_overlay` (JSON `OverlayScene`, ≤ 512 KB) |
| `host_http_get` | `(req_id: i64, ptr: i32, len: i32) -> i32` | `http_fetch` (HTTPS only, allow-listed exact hosts, SSRF-guarded) |
| `host_storage_read` | `(key_ptr: i32, key_len: i32) -> u64` | `plugin_storage` |
| `host_storage_write` | `(key_ptr: i32, key_len: i32, val_ptr: i32, val_len: i32) -> i32` | `plugin_storage` |
| `host_storage_delete` | `(key_ptr: i32, key_len: i32) -> i32` | `plugin_storage` |
| `host_request_steam_config` | `(ptr: i32, len: i32) -> i32` | `steam_game_config` (opens explicit user consent prompt) |

### Error Codes

| Value | Name |
|---|---|
| `0` | `ERR_OK` |
| `-1` | `ERR_CAPABILITY_DENIED` |
| `-2` | `ERR_INVALID_ARG` |
| `-3` | `ERR_RATE_LIMITED` |
| `-4` | `ERR_TOO_LARGE` |
| `-5` | `ERR_INTERNAL` |

## Overlay Card Schema Extensions

In addition to `vstack`, `hstack`, `header`, `text`, `rich_text`, `key_value`,
`tag_row`, `progress_bar`, `divider`, and `icon_ref`, `decibell_v1` supports:

- `panel`: `{ title?, badge?, tone?, recessed?, children }` — inset shaded or
  recessed sub-card (validated recursively against widget depth/node limits).
- `choice_row`: `{ center_label, left, right, left_active?, right_active? }` —
  two-sided choice row with a centered circular level badge (e.g. talent trees).
- `stat_row`: `{ items: [{ icon, spans }] }` — inline icon + scaling text row.
  `icon` is one of `mana`, `cooldown`, `gold`, `health`, `charges`, `cast_range`.
- Optional `italic: bool` on `rich_span` and `text`.
- Optional `accent: Tone` (2px top edge bar) and `header_meta: StatItem` on `OverlayCard`.

## Fault Isolation

Every guest call runs with a fresh fuel budget (`runtime.fuel_per_call`). Traps,
OOM, and fuel exhaustion are caught without affecting Decibell; after **3
consecutive faults**, the host unloads the plugin and marks it `Faulted`.

## Authoring in Other Languages

- **Rust**: Use [`rust/decibell-plugin-sdk`](./rust/decibell-plugin-sdk) with `cargo build --target wasm32-unknown-unknown --release`.
- **AssemblyScript / TypeScript**: Declare imports with `@external("decibell_v1", "...")`, export the 8 functions above, compile with `asc`.
- **TinyGo**: Use `//go:wasmimport decibell_v1 <name>` and `//export <name>`, compile with `tinygo build -target=wasm-unknown`.
- **Zig**: Use `extern "decibell_v1" fn ...` and `export fn ...`, compile with `-Dtarget=wasm32-freestanding`.
