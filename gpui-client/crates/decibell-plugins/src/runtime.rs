//! Sandboxed `wasmi` runtime executing one plugin instance under fuel and
//! linear-memory limits, exposing only capability-gated `decibell_v1` imports.

use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use wasmi::{Caller, Config, Engine, Instance, Linker, Memory, Module, Store, StoreLimits, StoreLimitsBuilder, TypedFunc};

use crate::error::PluginError;
use crate::manifest::PluginManifest;
use crate::schema::{HostEvent, OverlayCard, OverlayScene, PluginInitContext, SteamConfigRequestPayload};
use crate::steam_config::{prepare_steam_config_request, SteamAppLocator, ValidatedSteamConfigRequest};
use crate::storage::PluginStorage;

pub const ABI_VERSION: u32 = 1;
pub const MAX_SIDEBAND_BODY_BYTES: usize = 16_000;
pub const MAX_HOST_SLICE_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_OVERLAY_JSON_BYTES: usize = 512 * 1024;

pub const ERR_OK: i32 = 0;
pub const ERR_CAPABILITY_DENIED: i32 = -1;
pub const ERR_INVALID_ARG: i32 = -2;
pub const ERR_RATE_LIMITED: i32 = -3;
pub const ERR_TOO_LARGE: i32 = -4;
pub const ERR_INTERNAL: i32 = -5;

/// Simple token bucket for per-plugin sideband send pacing (10 burst / 5 per s).
struct TokenBucket {
    tokens: f64,
    cap: f64,
    rate_per_sec: f64,
    last: Instant,
}

impl TokenBucket {
    fn new(cap: f64, rate_per_sec: f64) -> Self {
        Self {
            tokens: cap,
            cap,
            rate_per_sec,
            last: Instant::now(),
        }
    }

    fn take(&mut self) -> bool {
        let now = Instant::now();
        let elapsed = now.saturating_duration_since(self.last).as_secs_f64();
        self.last = now;
        self.tokens = (self.tokens + elapsed * self.rate_per_sec).min(self.cap);
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            true
        } else {
            false
        }
    }
}

/// Host callbacks supplied by `PluginManager` to a running WASM instance.
pub struct InstanceHost {
    pub send_sideband: Arc<dyn Fn(String, Vec<u8>, bool) + Send + Sync>,
    pub set_overlay: Arc<dyn Fn(String, OverlayScene) + Send + Sync>,
    pub request_http_get: Arc<dyn Fn(String, i64, String, Vec<String>, usize) + Send + Sync>,
    pub request_steam_config: Arc<dyn Fn(ValidatedSteamConfigRequest) + Send + Sync>,
    pub steam_locator: SteamAppLocator,
    pub storage: Option<PluginStorage>,
}

struct HostState {
    manifest: PluginManifest,
    host: InstanceHost,
    limits: StoreLimits,
    sideband_bucket: TokenBucket,
    log_bucket: TokenBucket,
}

fn read_guest(memory: &Memory, store: &impl wasmi::AsContext, ptr: i32, len: i32) -> Result<Vec<u8>, i32> {
    if ptr < 0 || len < 0 {
        return Err(ERR_INVALID_ARG);
    }
    let len = len as usize;
    if len > MAX_HOST_SLICE_BYTES {
        return Err(ERR_TOO_LARGE);
    }
    let mut buf = vec![0u8; len];
    memory
        .read(store, ptr as usize, &mut buf)
        .map_err(|_| ERR_INVALID_ARG)?;
    Ok(buf)
}

fn read_guest_str(memory: &Memory, store: &impl wasmi::AsContext, ptr: i32, len: i32) -> Result<String, i32> {
    let bytes = read_guest(memory, store, ptr, len)?;
    String::from_utf8(bytes).map_err(|_| ERR_INVALID_ARG)
}

fn pack_ptr_len(ptr: i32, len: usize) -> u64 {
    ((ptr as u32 as u64) << 32) | (len as u32 as u64)
}

fn unpack_ptr_len(packed: u64) -> (i32, i32) {
    ((packed >> 32) as u32 as i32, (packed & 0xffff_ffff) as u32 as i32)
}

/// One loaded and initialized `wasmi` plugin instance.
pub struct WasmPluginInstance {
    manifest: PluginManifest,
    store: Store<HostState>,
    memory: Memory,
    alloc_fn: TypedFunc<i32, i32>,
    dealloc_fn: TypedFunc<(i32, i32), ()>,
    init_fn: TypedFunc<(i32, i32), i32>,
    shutdown_fn: TypedFunc<(), ()>,
    on_event_fn: TypedFunc<(i32, i32), i32>,
    on_hover_fn: TypedFunc<(i32, i32), u64>,
    on_action_fn: TypedFunc<(i32, i32), i32>,
}

impl WasmPluginInstance {
    pub fn load(
        manifest: PluginManifest,
        wasm_bytes: &[u8],
        host: InstanceHost,
    ) -> Result<Self, PluginError> {
        let mut config = Config::default();
        config.consume_fuel(true);
        let engine = Engine::new(&config);

        let module = Module::new(&engine, wasm_bytes)
            .map_err(|e| PluginError::Wasm(format!("invalid wasm module: {e}")))?;

        let mem_limit = (manifest.runtime.memory_limit_mb as usize) * 1024 * 1024;
        let limits = StoreLimitsBuilder::new()
            .memory_size(mem_limit)
            .instances(1)
            .tables(8)
            .build();

        let state = HostState {
            manifest: manifest.clone(),
            host,
            limits,
            sideband_bucket: TokenBucket::new(10.0, 5.0),
            log_bucket: TokenBucket::new(30.0, 10.0),
        };
        let mut store = Store::new(&engine, state);
        store.limiter(|s| &mut s.limits);
        store
            .set_fuel(manifest.runtime.fuel_per_call)
            .map_err(|e| PluginError::Wasm(e.to_string()))?;

        let mut linker = <Linker<HostState>>::new(&engine);
        Self::register_imports(&mut linker)?;

        let pre = linker
            .instantiate(&mut store, &module)
            .map_err(|e| PluginError::Wasm(format!("instantiation failed: {e}")))?;
        let instance: Instance = pre
            .ensure_no_start(&mut store)
            .map_err(|e| PluginError::Wasm(format!("start fn rejected or trapped: {e}")))?;

        let memory = instance
            .get_memory(&store, "memory")
            .ok_or_else(|| PluginError::Wasm("guest must export linear 'memory'".into()))?;

        let abi_fn = instance
            .get_typed_func::<(), u32>(&store, "decibell_abi_version")
            .map_err(|e| PluginError::Wasm(format!("missing decibell_abi_version: {e}")))?;
        let version = abi_fn
            .call(&mut store, ())
            .map_err(|e| PluginError::Wasm(format!("decibell_abi_version trapped: {e}")))?;
        if version != ABI_VERSION {
            return Err(PluginError::Wasm(format!(
                "unsupported guest ABI version {version} (expected {ABI_VERSION})"
            )));
        }

        let alloc_fn = instance
            .get_typed_func::<i32, i32>(&store, "alloc")
            .map_err(|e| PluginError::Wasm(format!("missing alloc: {e}")))?;
        let dealloc_fn = instance
            .get_typed_func::<(i32, i32), ()>(&store, "dealloc")
            .map_err(|e| PluginError::Wasm(format!("missing dealloc: {e}")))?;
        let init_fn = instance
            .get_typed_func::<(i32, i32), i32>(&store, "plugin_init")
            .map_err(|e| PluginError::Wasm(format!("missing plugin_init: {e}")))?;
        let shutdown_fn = instance
            .get_typed_func::<(), ()>(&store, "plugin_shutdown")
            .map_err(|e| PluginError::Wasm(format!("missing plugin_shutdown: {e}")))?;
        let on_event_fn = instance
            .get_typed_func::<(i32, i32), i32>(&store, "on_event")
            .map_err(|e| PluginError::Wasm(format!("missing on_event: {e}")))?;
        let on_hover_fn = instance
            .get_typed_func::<(i32, i32), u64>(&store, "on_hover")
            .map_err(|e| PluginError::Wasm(format!("missing on_hover: {e}")))?;
        let on_action_fn = instance
            .get_typed_func::<(i32, i32), i32>(&store, "on_action")
            .map_err(|e| PluginError::Wasm(format!("missing on_action: {e}")))?;

        Ok(Self {
            manifest,
            store,
            memory,
            alloc_fn,
            dealloc_fn,
            init_fn,
            shutdown_fn,
            on_event_fn,
            on_hover_fn,
            on_action_fn,
        })
    }

    fn register_imports(linker: &mut Linker<HostState>) -> Result<(), PluginError> {
        linker
            .func_wrap(
                "decibell_v1",
                "host_log",
                |mut caller: Caller<'_, HostState>, level: i32, ptr: i32, len: i32| {
                    if !caller.data_mut().log_bucket.take() {
                        return;
                    }
                    let Some(wasmi::Extern::Memory(mem)) = caller.get_export("memory") else {
                        return;
                    };
                    let Ok(msg) = read_guest_str(&mem, &caller, ptr, len) else {
                        return;
                    };
                    let id = &caller.data().manifest.plugin.id;
                    let clipped: String = msg.chars().take(512).collect();
                    match level {
                        0 => log::error!("[plugin:{id}] {clipped}"),
                        1 => log::warn!("[plugin:{id}] {clipped}"),
                        2 => log::info!("[plugin:{id}] {clipped}"),
                        _ => log::debug!("[plugin:{id}] {clipped}"),
                    }
                },
            )
            .map_err(|e| PluginError::Wasm(e.to_string()))?;

        linker
            .func_wrap("decibell_v1", "host_now_ms", || -> i64 {
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map(|d| d.as_millis() as i64)
                    .unwrap_or(0)
            })
            .map_err(|e| PluginError::Wasm(e.to_string()))?;

        linker
            .func_wrap(
                "decibell_v1",
                "host_send_sideband",
                |mut caller: Caller<'_, HostState>, is_snapshot: i32, ptr: i32, len: i32| -> i32 {
                    if !caller.data().manifest.capabilities.stream_sideband {
                        return ERR_CAPABILITY_DENIED;
                    }
                    if len < 0 || (len as usize) > MAX_SIDEBAND_BODY_BYTES {
                        return ERR_TOO_LARGE;
                    }
                    if !caller.data_mut().sideband_bucket.take() {
                        return ERR_RATE_LIMITED;
                    }
                    let Some(wasmi::Extern::Memory(mem)) = caller.get_export("memory") else {
                        return ERR_INTERNAL;
                    };
                    let Ok(body) = read_guest(&mem, &caller, ptr, len) else {
                        return ERR_INVALID_ARG;
                    };
                    let id = caller.data().manifest.plugin.id.clone();
                    let cb = caller.data().host.send_sideband.clone();
                    cb(id, body, is_snapshot != 0);
                    ERR_OK
                },
            )
            .map_err(|e| PluginError::Wasm(e.to_string()))?;

        linker
            .func_wrap(
                "decibell_v1",
                "host_set_overlay",
                |caller: Caller<'_, HostState>, ptr: i32, len: i32| -> i32 {
                    if !caller.data().manifest.capabilities.stream_overlay {
                        return ERR_CAPABILITY_DENIED;
                    }
                    if len < 0 || (len as usize) > MAX_OVERLAY_JSON_BYTES {
                        return ERR_TOO_LARGE;
                    }
                    let Some(wasmi::Extern::Memory(mem)) = caller.get_export("memory") else {
                        return ERR_INTERNAL;
                    };
                    let Ok(bytes) = read_guest(&mem, &caller, ptr, len) else {
                        return ERR_INVALID_ARG;
                    };
                    let Ok(scene) = serde_json::from_slice::<OverlayScene>(&bytes) else {
                        return ERR_INVALID_ARG;
                    };
                    if scene.validate().is_err() {
                        return ERR_INVALID_ARG;
                    }
                    let id = caller.data().manifest.plugin.id.clone();
                    let cb = caller.data().host.set_overlay.clone();
                    cb(id, scene);
                    ERR_OK
                },
            )
            .map_err(|e| PluginError::Wasm(e.to_string()))?;

        linker
            .func_wrap(
                "decibell_v1",
                "host_http_get",
                |caller: Caller<'_, HostState>, req_id: i64, ptr: i32, len: i32| -> i32 {
                    let Some(cap) = caller.data().manifest.capabilities.http_fetch.clone() else {
                        return ERR_CAPABILITY_DENIED;
                    };
                    let Some(wasmi::Extern::Memory(mem)) = caller.get_export("memory") else {
                        return ERR_INTERNAL;
                    };
                    let Ok(url) = read_guest_str(&mem, &caller, ptr, len) else {
                        return ERR_INVALID_ARG;
                    };
                    let id = caller.data().manifest.plugin.id.clone();
                    let max_bytes = (cap.max_response_mb as usize) * 1024 * 1024;
                    let cb = caller.data().host.request_http_get.clone();
                    cb(id, req_id, url, cap.allow_hosts, max_bytes);
                    ERR_OK
                },
            )
            .map_err(|e| PluginError::Wasm(e.to_string()))?;

        linker
            .func_wrap(
                "decibell_v1",
                "host_storage_read",
                |mut caller: Caller<'_, HostState>, key_ptr: i32, key_len: i32| -> u64 {
                    let Some(storage) = caller.data().host.storage.clone() else {
                        return 0;
                    };
                    let Some(wasmi::Extern::Memory(mem)) = caller.get_export("memory") else {
                        return 0;
                    };
                    let Ok(key) = read_guest_str(&mem, &caller, key_ptr, key_len) else {
                        return 0;
                    };
                    let Ok(Some(bytes)) = storage.read(&key) else {
                        return 0;
                    };
                    let Some(wasmi::Extern::Func(alloc)) = caller.get_export("alloc") else {
                        return 0;
                    };
                    let Ok(alloc_fn) = alloc.typed::<i32, i32>(&caller) else {
                        return 0;
                    };
                    let Ok(ptr) = alloc_fn.call(&mut caller, bytes.len() as i32) else {
                        return 0;
                    };
                    if ptr < 0 || mem.write(&mut caller, ptr as usize, &bytes).is_err() {
                        return 0;
                    }
                    pack_ptr_len(ptr, bytes.len())
                },
            )
            .map_err(|e| PluginError::Wasm(e.to_string()))?;

        linker
            .func_wrap(
                "decibell_v1",
                "host_storage_write",
                |caller: Caller<'_, HostState>,
                 key_ptr: i32,
                 key_len: i32,
                 val_ptr: i32,
                 val_len: i32|
                 -> i32 {
                    let Some(storage) = caller.data().host.storage.clone() else {
                        return ERR_CAPABILITY_DENIED;
                    };
                    let Some(wasmi::Extern::Memory(mem)) = caller.get_export("memory") else {
                        return ERR_INTERNAL;
                    };
                    let Ok(key) = read_guest_str(&mem, &caller, key_ptr, key_len) else {
                        return ERR_INVALID_ARG;
                    };
                    let Ok(val) = read_guest(&mem, &caller, val_ptr, val_len) else {
                        return ERR_INVALID_ARG;
                    };
                    match storage.write(&key, &val) {
                        Ok(()) => ERR_OK,
                        Err(PluginError::StorageQuota(_)) => ERR_TOO_LARGE,
                        Err(PluginError::PathEscape(_)) => ERR_INVALID_ARG,
                        Err(_) => ERR_INTERNAL,
                    }
                },
            )
            .map_err(|e| PluginError::Wasm(e.to_string()))?;

        linker
            .func_wrap(
                "decibell_v1",
                "host_storage_delete",
                |caller: Caller<'_, HostState>, key_ptr: i32, key_len: i32| -> i32 {
                    let Some(storage) = caller.data().host.storage.clone() else {
                        return ERR_CAPABILITY_DENIED;
                    };
                    let Some(wasmi::Extern::Memory(mem)) = caller.get_export("memory") else {
                        return ERR_INTERNAL;
                    };
                    let Ok(key) = read_guest_str(&mem, &caller, key_ptr, key_len) else {
                        return ERR_INVALID_ARG;
                    };
                    match storage.delete(&key) {
                        Ok(_) => ERR_OK,
                        Err(PluginError::PathEscape(_)) => ERR_INVALID_ARG,
                        Err(_) => ERR_INTERNAL,
                    }
                },
            )
            .map_err(|e| PluginError::Wasm(e.to_string()))?;

        linker
            .func_wrap(
                "decibell_v1",
                "host_request_steam_config",
                |caller: Caller<'_, HostState>, ptr: i32, len: i32| -> i32 {
                    let Some(cap) = caller.data().manifest.capabilities.steam_game_config.clone()
                    else {
                        return ERR_CAPABILITY_DENIED;
                    };
                    let Some(wasmi::Extern::Memory(mem)) = caller.get_export("memory") else {
                        return ERR_INTERNAL;
                    };
                    let Ok(bytes) = read_guest(&mem, &caller, ptr, len) else {
                        return ERR_INVALID_ARG;
                    };
                    let Ok(req) = serde_json::from_slice::<SteamConfigRequestPayload>(&bytes) else {
                        return ERR_INVALID_ARG;
                    };
                    let id = caller.data().manifest.plugin.id.clone();
                    let locator = caller.data().host.steam_locator.clone();
                    let validated = match prepare_steam_config_request(&id, Some(&cap), &locator, req) {
                        Ok(v) => v,
                        Err(PluginError::CapabilityDenied(_)) => return ERR_CAPABILITY_DENIED,
                        Err(PluginError::PathEscape(_)) => return ERR_INVALID_ARG,
                        Err(_) => return ERR_INTERNAL,
                    };
                    let cb = caller.data().host.request_steam_config.clone();
                    cb(validated);
                    ERR_OK
                },
            )
            .map_err(|e| PluginError::Wasm(e.to_string()))?;

        Ok(())
    }

    fn reset_fuel(&mut self) -> Result<(), PluginError> {
        self.store
            .set_fuel(self.manifest.runtime.fuel_per_call)
            .map_err(|e| PluginError::Wasm(e.to_string()))
    }

    fn write_guest(&mut self, bytes: &[u8]) -> Result<(i32, i32), PluginError> {
        let len = bytes.len() as i32;
        let ptr = self
            .alloc_fn
            .call(&mut self.store, len)
            .map_err(|e| PluginError::Wasm(format!("guest alloc trapped: {e}")))?;
        if ptr < 0 {
            return Err(PluginError::Wasm("guest alloc returned negative ptr".into()));
        }
        self.memory
            .write(&mut self.store, ptr as usize, bytes)
            .map_err(|e| PluginError::Wasm(format!("guest memory write OOB: {e}")))?;
        Ok((ptr, len))
    }

    fn free_guest(&mut self, ptr: i32, len: i32) {
        let _ = self.dealloc_fn.call(&mut self.store, (ptr, len));
    }

    pub fn init(&mut self, ctx: &PluginInitContext) -> Result<(), PluginError> {
        let bytes = serde_json::to_vec(ctx).map_err(|e| PluginError::Wasm(e.to_string()))?;
        self.reset_fuel()?;
        let (ptr, len) = self.write_guest(&bytes)?;
        let rc = self
            .init_fn
            .call(&mut self.store, (ptr, len))
            .map_err(|e| PluginError::Wasm(format!("plugin_init trapped: {e}")))?;
        self.free_guest(ptr, len);
        if rc != 0 {
            return Err(PluginError::Wasm(format!("plugin_init returned {rc}")));
        }
        Ok(())
    }

    pub fn on_event(&mut self, event: &HostEvent) -> Result<(), PluginError> {
        let bytes = serde_json::to_vec(event).map_err(|e| PluginError::Wasm(e.to_string()))?;
        self.reset_fuel()?;
        let (ptr, len) = self.write_guest(&bytes)?;
        let rc = self
            .on_event_fn
            .call(&mut self.store, (ptr, len))
            .map_err(|e| PluginError::Wasm(format!("on_event trapped: {e}")))?;
        self.free_guest(ptr, len);
        if rc != 0 {
            return Err(PluginError::Wasm(format!("on_event returned {rc}")));
        }
        Ok(())
    }

    pub fn on_hover(&mut self, hitbox_id: &str) -> Result<Option<OverlayCard>, PluginError> {
        self.reset_fuel()?;
        let (ptr, len) = self.write_guest(hitbox_id.as_bytes())?;
        let packed = self
            .on_hover_fn
            .call(&mut self.store, (ptr, len))
            .map_err(|e| PluginError::Wasm(format!("on_hover trapped: {e}")))?;
        self.free_guest(ptr, len);
        if packed == 0 {
            return Ok(None);
        }
        let (out_ptr, out_len) = unpack_ptr_len(packed);
        let bytes = read_guest(&self.memory, &self.store, out_ptr, out_len)
            .map_err(|_| PluginError::Wasm("on_hover returned invalid buffer".into()))?;
        self.free_guest(out_ptr, out_len);
        if bytes.is_empty() {
            return Ok(None);
        }
        let card: OverlayCard = serde_json::from_slice(&bytes)
            .map_err(|e| PluginError::Wasm(format!("invalid OverlayCard JSON: {e}")))?;
        card.validate()?;
        Ok(Some(card))
    }

    pub fn on_action(&mut self, action_id: &str) -> Result<(), PluginError> {
        self.reset_fuel()?;
        let (ptr, len) = self.write_guest(action_id.as_bytes())?;
        let rc = self
            .on_action_fn
            .call(&mut self.store, (ptr, len))
            .map_err(|e| PluginError::Wasm(format!("on_action trapped: {e}")))?;
        self.free_guest(ptr, len);
        if rc != 0 {
            return Err(PluginError::Wasm(format!("on_action returned {rc}")));
        }
        Ok(())
    }

    pub fn shutdown(&mut self) {
        if self.reset_fuel().is_ok() {
            let _ = self.shutdown_fn.call(&mut self.store, ());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::PluginManifest;
    use crate::schema::PluginRole;
    use std::sync::Mutex;

    fn manifest_with_caps(caps_toml: &str, fuel: u64, mem_mb: u32) -> PluginManifest {
        let raw = format!(
            r#"
[plugin]
id = "org.decibell.test-wasm"
name = "Test WASM"
version = "0.1.0"
api_version = 1
entry = "plugin.wasm"

[runtime]
memory_limit_mb = {mem_mb}
fuel_per_call = {fuel}

[capabilities]
{caps_toml}
"#
        );
        PluginManifest::parse_and_validate(&raw).unwrap()
    }

    fn noop_host() -> InstanceHost {
        InstanceHost {
            send_sideband: Arc::new(|_, _, _| {}),
            set_overlay: Arc::new(|_, _| {}),
            request_http_get: Arc::new(|_, _, _, _, _| {}),
            request_steam_config: Arc::new(|_| {}),
            steam_locator: Arc::new(|_| None),
            storage: None,
        }
    }

    #[test]
    fn happy_path_sideband_overlay_and_hover() {
        let card_json = br#"{"title":"Blade Fury","body":[]}"#;
        let scene_json = br#"{"hitboxes":[{"id":"ab0","anchor":{"kind":"frame_normalized","x":0.1,"y":0.1,"w":0.2,"h":0.2}}]}"#;
        let mut wat_src = String::from(
            r#"(module
  (import "decibell_v1" "host_send_sideband" (func $send (param i32 i32 i32) (result i32)))
  (import "decibell_v1" "host_set_overlay" (func $overlay (param i32 i32) (result i32)))
  (memory (export "memory") 2)
  (global $bump (mut i32) (i32.const 4096))
"#,
        );
        wat_src.push_str(&format!(
            "  (data (i32.const 0) \"{}\")\n",
            String::from_utf8_lossy(scene_json).replace('"', "\\\"")
        ));
        wat_src.push_str(&format!(
            "  (data (i32.const 512) \"{}\")\n",
            String::from_utf8_lossy(card_json).replace('"', "\\\"")
        ));
        wat_src.push_str(&format!(
            r#"  (func (export "decibell_abi_version") (result i32) (i32.const 1))
  (func (export "alloc") (param $n i32) (result i32)
    (local $p i32)
    (local.set $p (global.get $bump))
    (global.set $bump (i32.add (local.get $p) (local.get $n)))
    (local.get $p))
  (func (export "dealloc") (param i32 i32))
  (func (export "plugin_init") (param i32 i32) (result i32) (i32.const 0))
  (func (export "plugin_shutdown"))
  (func (export "on_event") (param i32 i32) (result i32)
    (drop (call $send (i32.const 1) (i32.const 0) (i32.const {slen})))
    (call $overlay (i32.const 0) (i32.const {slen})))
  (func (export "on_hover") (param i32 i32) (result i64)
    (i64.or (i64.shl (i64.const 512) (i64.const 32)) (i64.const {clen})))
  (func (export "on_action") (param i32 i32) (result i32) (i32.const 0))
)"#,
            slen = scene_json.len(),
            clen = card_json.len()
        ));

        let wasm = wat::parse_str(&wat_src).unwrap();
        let sent = Arc::new(Mutex::new(Vec::new()));
        let overlays = Arc::new(Mutex::new(Vec::new()));
        let sent_c = sent.clone();
        let overlays_c = overlays.clone();
        let host = InstanceHost {
            send_sideband: Arc::new(move |id, body, snap| sent_c.lock().unwrap().push((id, body, snap))),
            set_overlay: Arc::new(move |id, scene| overlays_c.lock().unwrap().push((id, scene))),
            ..noop_host()
        };

        let manifest = manifest_with_caps("stream_sideband = true\nstream_overlay = true", 5_000_000, 16);
        let mut inst = WasmPluginInstance::load(manifest, &wasm, host).unwrap();
        inst.init(&PluginInitContext {
            role: PluginRole::Both,
            locale: "en-US".into(),
            stream_id: Some("s1".into()),
            frame_size: Some((1920, 1080)),
        })
        .unwrap();
        inst.on_event(&HostEvent::Action { id: "ping".into() }).unwrap();
        assert_eq!(sent.lock().unwrap().len(), 1);
        assert!(sent.lock().unwrap()[0].2);
        assert_eq!(overlays.lock().unwrap().len(), 1);

        let card = inst.on_hover("ab0").unwrap().expect("card");
        assert_eq!(card.title, "Blade Fury");
        inst.shutdown();
    }

    #[test]
    fn capability_denial_returns_negative_one() {
        let wasm = wat::parse_str(
            r#"(module
  (import "decibell_v1" "host_send_sideband" (func $send (param i32 i32 i32) (result i32)))
  (memory (export "memory") 1)
  (func (export "decibell_abi_version") (result i32) (i32.const 1))
  (func (export "alloc") (param i32) (result i32) (i32.const 0))
  (func (export "dealloc") (param i32 i32))
  (func (export "plugin_init") (param i32 i32) (result i32) (i32.const 0))
  (func (export "plugin_shutdown"))
  (func (export "on_event") (param i32 i32) (result i32)
    (call $send (i32.const 0) (i32.const 0) (i32.const 4)))
  (func (export "on_hover") (param i32 i32) (result i64) (i64.const 0))
  (func (export "on_action") (param i32 i32) (result i32) (i32.const 0))
)"#,
        )
        .unwrap();
        let manifest = manifest_with_caps("", 5_000_000, 16);
        let mut inst = WasmPluginInstance::load(manifest, &wasm, noop_host()).unwrap();
        let err = inst.on_event(&HostEvent::Action { id: "x".into() }).unwrap_err();
        assert!(err.to_string().contains("-1"), "{err}");
    }

    #[test]
    fn infinite_loop_hits_fuel_limit_and_memory_grow_is_capped() {
        let wasm = wat::parse_str(
            r#"(module
  (memory (export "memory") 1)
  (func (export "decibell_abi_version") (result i32) (i32.const 1))
  (func (export "alloc") (param i32) (result i32) (i32.const 0))
  (func (export "dealloc") (param i32 i32))
  (func (export "plugin_init") (param i32 i32) (result i32) (i32.const 0))
  (func (export "plugin_shutdown"))
  (func (export "on_event") (param i32 i32) (result i32)
    (loop $l (br $l))
    (i32.const 0))
  (func (export "on_hover") (param i32 i32) (result i64) (i64.const 0))
  (func (export "on_action") (param i32 i32) (result i32)
    ;; Try growing by 64 pages (4 MB) when limit is 1 MB → returns -1.
    (memory.grow (i32.const 64)))
)"#,
        )
        .unwrap();
        let manifest = manifest_with_caps("", 10_000, 1);
        let mut inst = WasmPluginInstance::load(manifest, &wasm, noop_host()).unwrap();
        assert!(inst.on_event(&HostEvent::Action { id: "spin".into() }).is_err());
        // `memory.grow` past 1 MB returns -1 (reported as error).
        assert!(inst.on_action("grow").unwrap_err().to_string().contains("-1"));
    }
}
