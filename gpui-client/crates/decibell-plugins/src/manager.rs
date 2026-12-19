//! High-level plugin lifecycle manager with a **lazy** background worker
//! thread: zero threads, zero timers, and zero `wasmi` instances exist while no
//! plugin is active.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::JoinHandle;

use base64::Engine as _;

use crate::error::PluginError;
use crate::http_fetch::HttpFetcher;
use crate::ingest::{IngestMessage, LocalHttpIngest, DEFAULT_INGEST_PORT};
use crate::installer::{InstalledPlugin, PluginRegistry};
use crate::runtime::{InstanceHost, WasmPluginInstance};
use crate::schema::{HostEvent, OverlayCard, OverlayScene, PluginInitContext, PluginRole};
use crate::steam_config::{SteamAppLocator, ValidatedSteamConfigRequest};
use crate::storage::PluginStorage;

/// Consecutive traps / fuel faults before a plugin is auto-unloaded.
pub const MAX_CONSECUTIVE_FAULTS: u32 = 3;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PluginStatus {
    Disabled,
    NeedsConsent,
    Idle,
    Active,
    Faulted(String),
}

/// Host callbacks connecting `PluginManager` to `decibell-core` and the UI.
#[derive(Clone)]
pub struct HostHooks {
    pub send_sideband: Arc<dyn Fn(String, Vec<u8>, bool) + Send + Sync>,
    pub on_overlay_changed: Arc<dyn Fn(String, Option<OverlayScene>) + Send + Sync>,
    pub on_status_changed: Arc<dyn Fn(String, PluginStatus) + Send + Sync>,
    pub on_steam_config_request: Arc<dyn Fn(ValidatedSteamConfigRequest) + Send + Sync>,
    pub steam_locator: SteamAppLocator,
    pub tokio_handle: tokio::runtime::Handle,
}

enum WorkerCmd {
    Load {
        plugin_id: String,
        installed: InstalledPlugin,
        init_ctx: PluginInitContext,
        host: InstanceHost,
    },
    Unload {
        plugin_id: String,
    },
    Event {
        plugin_id: String,
        event: HostEvent,
    },
    Hover {
        plugin_id: String,
        hitbox_id: String,
        reply: mpsc::Sender<Option<OverlayCard>>,
    },
    Action {
        plugin_id: String,
        action_id: String,
    },
    Shutdown,
}

struct ActiveEntry {
    instance: WasmPluginInstance,
    faults: u32,
}

struct WorkerHandle {
    tx: mpsc::Sender<WorkerCmd>,
    join: JoinHandle<()>,
}

/// Coordinates installed plugins, lazy worker thread, loopback ingest, and
/// fault isolation.
pub struct PluginManager {
    registry: Mutex<PluginRegistry>,
    hooks: HostHooks,
    fetcher: Arc<HttpFetcher>,
    ingest: Arc<LocalHttpIngest>,
    worker: Mutex<Option<WorkerHandle>>,
    worker_alive: Arc<AtomicBool>,
    active_ids: Mutex<HashSet<String>>,
    ingest_paths: Mutex<HashMap<String, String>>,
    faulted: Arc<Mutex<HashMap<String, String>>>,
    ingest_port: u16,
}

impl PluginManager {
    pub fn new(user_data_dir: &Path, hooks: HostHooks) -> Self {
        Self::with_ingest_port(user_data_dir, hooks, DEFAULT_INGEST_PORT)
    }

    pub fn with_ingest_port(user_data_dir: &Path, hooks: HostHooks, ingest_port: u16) -> Self {
        let mut reg = PluginRegistry::new(user_data_dir);
        if let Err(e) = reg.scan() {
            log::warn!("[plugins] registry scan failed: {e}");
        }
        let ingest = Arc::new(LocalHttpIngest::new(ingest_port, hooks.tokio_handle.clone()));
        Self {
            registry: Mutex::new(reg),
            hooks,
            fetcher: Arc::new(HttpFetcher::new()),
            ingest,
            worker: Mutex::new(None),
            worker_alive: Arc::new(AtomicBool::new(false)),
            active_ids: Mutex::new(HashSet::new()),
            ingest_paths: Mutex::new(HashMap::new()),
            faulted: Arc::new(Mutex::new(HashMap::new())),
            ingest_port,
        }
    }

    pub fn has_worker_thread(&self) -> bool {
        self.worker_alive.load(Ordering::Acquire)
    }

    pub fn ingest_port(&self) -> u16 {
        self.ingest_port
    }

    pub fn list_plugins(&self) -> Vec<(InstalledPlugin, PluginStatus)> {
        let reg = self.registry.lock().unwrap_or_else(|e| e.into_inner());
        let active = self.active_ids.lock().unwrap_or_else(|e| e.into_inner());
        let faulted = self.faulted.lock().unwrap_or_else(|e| e.into_inner());
        reg.list()
            .map(|p| {
                let id = &p.manifest.plugin.id;
                let status = if let Some(reason) = faulted.get(id) {
                    PluginStatus::Faulted(reason.clone())
                } else if active.contains(id) {
                    PluginStatus::Active
                } else if p.needs_reconsent {
                    PluginStatus::NeedsConsent
                } else if p.enabled {
                    PluginStatus::Idle
                } else {
                    PluginStatus::Disabled
                };
                (p.clone(), status)
            })
            .collect()
    }

    pub fn install_archive(&self, zip_path: &Path) -> Result<InstalledPlugin, PluginError> {
        self.registry
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .install_archive(zip_path)
    }

    pub fn install_directory(&self, dir_path: &Path) -> Result<InstalledPlugin, PluginError> {
        self.registry
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .install_directory(dir_path)
    }

    pub fn set_enabled(
        &self,
        plugin_id: &str,
        enabled: bool,
        consent_fingerprint: Option<&str>,
    ) -> Result<(), PluginError> {
        self.registry
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .set_enabled(plugin_id, enabled, consent_fingerprint)?;
        if enabled {
            self.faulted.lock().unwrap_or_else(|e| e.into_inner()).remove(plugin_id);
            (self.hooks.on_status_changed)(plugin_id.to_string(), PluginStatus::Idle);
        } else {
            self.deactivate_plugin(plugin_id);
            (self.hooks.on_status_changed)(plugin_id.to_string(), PluginStatus::Disabled);
        }
        Ok(())
    }

    pub fn uninstall(&self, plugin_id: &str, delete_data: bool) -> Result<(), PluginError> {
        self.deactivate_plugin(plugin_id);
        self.faulted.lock().unwrap_or_else(|e| e.into_inner()).remove(plugin_id);
        self.registry
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .uninstall(plugin_id, delete_data)
    }

    fn ensure_worker_tx(&self) -> mpsc::Sender<WorkerCmd> {
        let mut guard = self.worker.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(w) = guard.as_ref() {
            return w.tx.clone();
        }
        let (tx, rx) = mpsc::channel::<WorkerCmd>();
        let alive = self.worker_alive.clone();
        let hooks = self.hooks.clone();
        let faulted = self.faulted.clone();
        alive.store(true, Ordering::Release);
        let join = std::thread::Builder::new()
            .name("decibell-plugins".into())
            .spawn(move || {
                run_worker_loop(rx, hooks, faulted);
                alive.store(false, Ordering::Release);
            })
            .expect("spawn plugin worker thread");
        let ret = tx.clone();
        *guard = Some(WorkerHandle { tx, join });
        ret
    }

    fn maybe_stop_worker(&self) {
        let empty = self.active_ids.lock().unwrap_or_else(|e| e.into_inner()).is_empty();
        if !empty {
            return;
        }
        let handle = self.worker.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(w) = handle {
            let _ = w.tx.send(WorkerCmd::Shutdown);
            let _ = w.join.join();
        }
    }

    fn make_instance_host(&self, plugin: &InstalledPlugin, data_root: &Path) -> InstanceHost {
        let storage = plugin.manifest.capabilities.plugin_storage.as_ref().and_then(|cap| {
            let max_bytes = (cap.max_mb as u64) * 1024 * 1024;
            PluginStorage::new(data_root.to_path_buf(), &plugin.manifest.plugin.id, max_bytes).ok()
        });
        let hooks = self.hooks.clone();
        let fetcher = self.fetcher.clone();
        let worker_tx_ref = self.worker.lock().unwrap_or_else(|e| e.into_inner()).as_ref().map(|w| w.tx.clone());
        InstanceHost {
            send_sideband: hooks.send_sideband.clone(),
            set_overlay: Arc::new(move |id, scene| {
                (hooks.on_overlay_changed)(id, Some(scene));
            }),
            request_http_get: Arc::new(move |id, req_id, url, allow_hosts, max_bytes| {
                let Some(tx) = worker_tx_ref.clone() else {
                    return;
                };
                let fetcher = fetcher.clone();
                let handle = hooks.tokio_handle.clone();
                handle.spawn(async move {
                    let event = match fetcher.get_allowed(&url, &allow_hosts, max_bytes).await {
                        Ok(resp) => HostEvent::HttpResponse {
                            req_id,
                            status: resp.status,
                            body_b64: Some(
                                base64::engine::general_purpose::STANDARD.encode(&resp.body),
                            ),
                            error: None,
                        },
                        Err(e) => HostEvent::HttpResponse {
                            req_id,
                            status: 0,
                            body_b64: None,
                            error: Some(e.to_string()),
                        },
                    };
                    let _ = tx.send(WorkerCmd::Event {
                        plugin_id: id,
                        event,
                    });
                });
            }),
            request_steam_config: self.hooks.on_steam_config_request.clone(),
            steam_locator: self.hooks.steam_locator.clone(),
            storage,
        }
    }

    pub fn activate_plugin(&self, plugin_id: &str, init_ctx: PluginInitContext) -> Result<(), PluginError> {
        let (installed, data_root) = {
            let reg = self.registry.lock().unwrap_or_else(|e| e.into_inner());
            let p = reg
                .get(plugin_id)
                .ok_or_else(|| PluginError::Manifest(format!("plugin '{plugin_id}' not installed")))?;
            if !p.can_activate() {
                return Err(PluginError::CapabilityDenied(
                    "plugin is disabled or needs permission consent".into(),
                ));
            }
            (p.clone(), reg.data_dir().to_path_buf())
        };

        let tx = self.ensure_worker_tx();
        let host = self.make_instance_host(&installed, &data_root);
        self.active_ids
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(plugin_id.to_string());
        self.faulted.lock().unwrap_or_else(|e| e.into_inner()).remove(plugin_id);

        let bind_ingest = init_ctx.role != PluginRole::Viewer;
        let _ = tx.send(WorkerCmd::Load {
            plugin_id: plugin_id.to_string(),
            installed: installed.clone(),
            init_ctx,
            host,
        });

        // Register loopback HTTP ingest route if declared (streamer role only).
        if bind_ingest {
            if let Some(ingest_cap) = installed.manifest.capabilities.local_http_ingest.clone() {
                let (msg_tx, mut msg_rx) = tokio::sync::mpsc::channel::<IngestMessage>(16);
                let ingest = self.ingest.clone();
                let path = ingest_cap.path.clone();
                let max_bytes = (ingest_cap.max_body_kb as usize) * 1024;
                let pid = plugin_id.to_string();
                let wtx = tx.clone();
                self.ingest_paths
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(pid.clone(), path.clone());
                self.hooks.tokio_handle.spawn(async move {
                    if let Err(e) = ingest.register(path, max_bytes, msg_tx).await {
                        log::warn!("[plugins] ingest bind failed for {pid}: {e}");
                        return;
                    }
                    while let Some(msg) = msg_rx.recv().await {
                        let _ = wtx.send(WorkerCmd::Event {
                            plugin_id: pid.clone(),
                            event: HostEvent::HttpIngest {
                                path: msg.path,
                                body: msg.body,
                            },
                        });
                    }
                });
            }
        }

        (self.hooks.on_status_changed)(plugin_id.to_string(), PluginStatus::Active);
        Ok(())
    }

    pub fn activate_for_stream_send(&self, stream_id: Option<String>, frame_size: Option<(u32, u32)>) {
        let ids: Vec<String> = {
            let reg = self.registry.lock().unwrap_or_else(|e| e.into_inner());
            reg.list()
                .filter(|p| p.can_activate() && p.manifest.activation.on_stream_start)
                .map(|p| p.manifest.plugin.id.clone())
                .collect()
        };
        for id in ids {
            let _ = self.activate_plugin(
                &id,
                PluginInitContext {
                    role: PluginRole::Streamer,
                    locale: "en-US".into(),
                    stream_id: stream_id.clone(),
                    frame_size,
                },
            );
        }
    }

    pub fn activate_for_stream_watch(&self, stream_id: String, frame_size: Option<(u32, u32)>) {
        let ids: Vec<String> = {
            let reg = self.registry.lock().unwrap_or_else(|e| e.into_inner());
            reg.list()
                .filter(|p| p.can_activate() && p.manifest.activation.on_stream_watch)
                .map(|p| p.manifest.plugin.id.clone())
                .collect()
        };
        for id in ids {
            let _ = self.activate_plugin(
                &id,
                PluginInitContext {
                    role: PluginRole::Viewer,
                    locale: "en-US".into(),
                    stream_id: Some(stream_id.clone()),
                    frame_size,
                },
            );
        }
    }

    pub fn deactivate_plugin(&self, plugin_id: &str) {
        let path = self
            .ingest_paths
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(plugin_id);
        if let Some(p) = path {
            let ingest = self.ingest.clone();
            self.hooks.tokio_handle.spawn(async move {
                ingest.unregister(&p).await;
            });
        }

        let removed = self
            .active_ids
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(plugin_id);
        if removed {
            if let Some(w) = self.worker.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
                let _ = w.tx.send(WorkerCmd::Unload {
                    plugin_id: plugin_id.to_string(),
                });
            }
            (self.hooks.on_overlay_changed)(plugin_id.to_string(), None);
            self.maybe_stop_worker();
        }
    }

    pub fn deactivate_all(&self) {
        let ids: Vec<String> = self
            .active_ids
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .cloned()
            .collect();
        for id in ids {
            self.deactivate_plugin(&id);
        }
        let ingest = self.ingest.clone();
        self.hooks.tokio_handle.spawn(async move {
            ingest.shutdown().await;
        });
    }

    pub fn dispatch_sideband(
        &self,
        plugin_id: &str,
        from_uid: i64,
        stream_id: String,
        seq: u64,
        is_snapshot: bool,
        body: &[u8],
    ) {
        let tx = {
            let guard = self.worker.lock().unwrap_or_else(|e| e.into_inner());
            guard.as_ref().map(|w| w.tx.clone())
        };
        if let Some(tx) = tx {
            let _ = tx.send(WorkerCmd::Event {
                plugin_id: plugin_id.to_string(),
                event: HostEvent::SidebandMessage {
                    from_uid,
                    stream_id,
                    seq,
                    is_snapshot,
                    body_b64: base64::engine::general_purpose::STANDARD.encode(body),
                },
            });
        }
    }

    pub fn query_hover(&self, plugin_id: &str, hitbox_id: &str) -> Option<OverlayCard> {
        let tx = {
            let guard = self.worker.lock().unwrap_or_else(|e| e.into_inner());
            guard.as_ref().map(|w| w.tx.clone())
        }?;
        let (reply_tx, reply_rx) = mpsc::channel();
        tx.send(WorkerCmd::Hover {
            plugin_id: plugin_id.to_string(),
            hitbox_id: hitbox_id.to_string(),
            reply: reply_tx,
        })
        .ok()?;
        reply_rx.recv_timeout(std::time::Duration::from_millis(50)).ok().flatten()
    }

    #[cfg(test)]
    fn has_ingest_route(&self, plugin_id: &str) -> bool {
        self.ingest_paths
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(plugin_id)
    }

    pub fn trigger_action(&self, plugin_id: &str, action_id: &str) {
        let is_active = self
            .active_ids
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(plugin_id);
        if is_active {
            let tx = {
                let guard = self.worker.lock().unwrap_or_else(|e| e.into_inner());
                guard.as_ref().map(|w| w.tx.clone())
            };
            if let Some(tx) = tx {
                let _ = tx.send(WorkerCmd::Action {
                    plugin_id: plugin_id.to_string(),
                    action_id: action_id.to_string(),
                });
            }
            return;
        }

        // Plugin is idle: run the action on a short-lived one-shot instance
        // so setup actions (e.g. installing GSI config, refreshing patch data)
        // work from Settings without leaving a background worker thread alive.
        let (installed, data_root) = {
            let reg = self.registry.lock().unwrap_or_else(|e| e.into_inner());
            let Some(p) = reg.get(plugin_id) else {
                return;
            };
            if !p.can_activate() {
                return;
            }
            (p.clone(), reg.data_dir().to_path_buf())
        };

        let hooks = self.hooks.clone();
        let fetcher = self.fetcher.clone();
        let handle = self.hooks.tokio_handle.clone();
        let action_id = action_id.to_string();
        let pid = plugin_id.to_string();

        handle.spawn_blocking(move || {
            let bytes = match fs::read(&installed.wasm_path) {
                Ok(b) => b,
                Err(e) => {
                    log::warn!("[plugins] failed to read wasm for idle action on '{pid}': {e}");
                    return;
                }
            };

            let storage = installed
                .manifest
                .capabilities
                .plugin_storage
                .as_ref()
                .and_then(|cap| {
                    let max_bytes = (cap.max_mb as u64) * 1024 * 1024;
                    PluginStorage::new(data_root, &installed.manifest.plugin.id, max_bytes).ok()
                });

            let (resp_tx, resp_rx) = mpsc::channel::<HostEvent>();
            let in_flight = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let in_flight_cb = in_flight.clone();
            let http_handle = hooks.tokio_handle.clone();

            let host = InstanceHost {
                send_sideband: Arc::new(|_, _, _| {}),
                set_overlay: Arc::new(|_, _| {}),
                request_http_get: Arc::new(move |_id, req_id, url, allow_hosts, max_bytes| {
                    in_flight_cb.fetch_add(1, Ordering::AcqRel);
                    let fetcher = fetcher.clone();
                    let tx = resp_tx.clone();
                    http_handle.spawn(async move {
                        let event = match fetcher.get_allowed(&url, &allow_hosts, max_bytes).await {
                            Ok(resp) => HostEvent::HttpResponse {
                                req_id,
                                status: resp.status,
                                body_b64: Some(
                                    base64::engine::general_purpose::STANDARD.encode(&resp.body),
                                ),
                                error: None,
                            },
                            Err(e) => HostEvent::HttpResponse {
                                req_id,
                                status: 0,
                                body_b64: None,
                                error: Some(e.to_string()),
                            },
                        };
                        let _ = tx.send(event);
                    });
                }),
                request_steam_config: hooks.on_steam_config_request.clone(),
                steam_locator: hooks.steam_locator.clone(),
                storage,
            };

            let mut instance = match WasmPluginInstance::load(installed.manifest, &bytes, host) {
                Ok(i) => i,
                Err(e) => {
                    log::warn!("[plugins] idle load failed for '{pid}': {e}");
                    return;
                }
            };
            let init_ctx = PluginInitContext {
                role: PluginRole::Streamer,
                locale: "en-US".into(),
                stream_id: None,
                frame_size: None,
            };
            if let Err(e) = instance.init(&init_ctx) {
                log::warn!("[plugins] idle init failed for '{pid}': {e}");
                instance.shutdown();
                return;
            }
            if let Err(e) = instance.on_action(&action_id) {
                log::warn!("[plugins] idle action '{action_id}' failed for '{pid}': {e}");
            }

            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
            let mut handled = 0usize;
            while in_flight.load(Ordering::Acquire) > 0 && handled < 32 {
                let Some(rem) = deadline.checked_duration_since(std::time::Instant::now()) else {
                    break;
                };
                match resp_rx.recv_timeout(rem) {
                    Ok(ev) => {
                        in_flight.fetch_sub(1, Ordering::AcqRel);
                        handled += 1;
                        let _ = instance.on_event(&ev);
                    }
                    Err(_) => break,
                }
            }
            instance.shutdown();
        });
    }

    pub fn shutdown(&self) {
        self.deactivate_all();
    }
}

fn record_fault(
    id: &str,
    err: PluginError,
    active: &mut HashMap<String, ActiveEntry>,
    hooks: &HostHooks,
    faulted: &Mutex<HashMap<String, String>>,
) {
    log::warn!("[plugins] fault in '{id}': {err}");
    let trip = if let Some(entry) = active.get_mut(id) {
        entry.faults += 1;
        entry.faults >= MAX_CONSECUTIVE_FAULTS
    } else {
        false
    };
    if trip {
        if let Some(mut entry) = active.remove(id) {
            entry.instance.shutdown();
        }
        let reason = err.to_string();
        faulted
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id.to_string(), reason.clone());
        (hooks.on_overlay_changed)(id.to_string(), None);
        (hooks.on_status_changed)(id.to_string(), PluginStatus::Faulted(reason));
    }
}

fn run_worker_loop(
    rx: mpsc::Receiver<WorkerCmd>,
    hooks: HostHooks,
    faulted: Arc<Mutex<HashMap<String, String>>>,
) {
    let mut active: HashMap<String, ActiveEntry> = HashMap::new();
    while let Ok(cmd) = rx.recv() {
        match cmd {
            WorkerCmd::Load {
                plugin_id,
                installed,
                init_ctx,
                host,
            } => {
                let bytes = match fs::read(&installed.wasm_path) {
                    Ok(b) => b,
                    Err(e) => {
                        let reason = e.to_string();
                        faulted
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .insert(plugin_id.clone(), reason.clone());
                        (hooks.on_status_changed)(plugin_id, PluginStatus::Faulted(reason));
                        continue;
                    }
                };
                match WasmPluginInstance::load(installed.manifest, &bytes, host) {
                    Ok(mut instance) => {
                        if let Err(e) = instance.init(&init_ctx) {
                            let reason = e.to_string();
                            faulted
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .insert(plugin_id.clone(), reason.clone());
                            (hooks.on_status_changed)(plugin_id, PluginStatus::Faulted(reason));
                            continue;
                        }
                        active.insert(plugin_id, ActiveEntry { instance, faults: 0 });
                    }
                    Err(e) => {
                        let reason = e.to_string();
                        faulted
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .insert(plugin_id.clone(), reason.clone());
                        (hooks.on_status_changed)(plugin_id, PluginStatus::Faulted(reason));
                    }
                }
            }
            WorkerCmd::Unload { plugin_id } => {
                if let Some(mut entry) = active.remove(&plugin_id) {
                    entry.instance.shutdown();
                }
            }
            WorkerCmd::Event { plugin_id, event } => {
                let res = active
                    .get_mut(&plugin_id)
                    .map(|e| e.instance.on_event(&event));
                match res {
                    Some(Ok(())) => {
                        if let Some(e) = active.get_mut(&plugin_id) {
                            e.faults = 0;
                        }
                    }
                    Some(Err(err)) => record_fault(&plugin_id, err, &mut active, &hooks, &faulted),
                    None => {}
                }
            }
            WorkerCmd::Hover {
                plugin_id,
                hitbox_id,
                reply,
            } => {
                let res = active
                    .get_mut(&plugin_id)
                    .map(|e| e.instance.on_hover(&hitbox_id));
                match res {
                    Some(Ok(card)) => {
                        if let Some(e) = active.get_mut(&plugin_id) {
                            e.faults = 0;
                        }
                        let _ = reply.send(card);
                    }
                    Some(Err(err)) => {
                        let _ = reply.send(None);
                        record_fault(&plugin_id, err, &mut active, &hooks, &faulted);
                    }
                    None => {
                        let _ = reply.send(None);
                    }
                }
            }
            WorkerCmd::Action {
                plugin_id,
                action_id,
            } => {
                let res = active
                    .get_mut(&plugin_id)
                    .map(|e| e.instance.on_action(&action_id));
                match res {
                    Some(Ok(())) => {
                        if let Some(e) = active.get_mut(&plugin_id) {
                            e.faults = 0;
                        }
                    }
                    Some(Err(err)) => record_fault(&plugin_id, err, &mut active, &hooks, &faulted),
                    None => {}
                }
            }
            WorkerCmd::Shutdown => {
                for (_, mut entry) in active.drain() {
                    entry.instance.shutdown();
                }
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "decibell-plugins-mgr-{}-{}",
            name,
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[tokio::test]
    async fn zero_idle_threads_and_three_fault_auto_disable() {
        let root = temp_dir("faults");
        let pkg = root.join("src-pkg");
        fs::create_dir_all(&pkg).unwrap();
        fs::write(
            pkg.join("plugin.toml"),
            r#"
[plugin]
id = "org.decibell.trap-test"
name = "Trap Test"
version = "0.1.0"
api_version = 1
entry = "plugin.wasm"
[activation]
on_stream_watch = true
"#,
        )
        .unwrap();
        let wasm = wat::parse_str(
            r#"(module
  (memory (export "memory") 1)
  (func (export "decibell_abi_version") (result i32) (i32.const 1))
  (func (export "alloc") (param i32) (result i32) (i32.const 0))
  (func (export "dealloc") (param i32 i32))
  (func (export "plugin_init") (param i32 i32) (result i32) (i32.const 0))
  (func (export "plugin_shutdown"))
  (func (export "on_event") (param i32 i32) (result i32) (unreachable))
  (func (export "on_hover") (param i32 i32) (result i64) (i64.const 0))
  (func (export "on_action") (param i32 i32) (result i32) (i32.const 0))
)"#,
        )
        .unwrap();
        fs::write(pkg.join("plugin.wasm"), &wasm).unwrap();

        let statuses = Arc::new(Mutex::new(Vec::new()));
        let statuses_c = statuses.clone();
        let hooks = HostHooks {
            send_sideband: Arc::new(|_, _, _| {}),
            on_overlay_changed: Arc::new(|_, _| {}),
            on_status_changed: Arc::new(move |id, st| statuses_c.lock().unwrap().push((id, st))),
            on_steam_config_request: Arc::new(|_| {}),
            steam_locator: Arc::new(|_| None),
            tokio_handle: tokio::runtime::Handle::current(),
        };

        let mgr = PluginManager::with_ingest_port(&root, hooks, 0);
        // Zero idle worker thread before activation.
        assert!(!mgr.has_worker_thread());

        let inst = mgr.install_directory(&pkg).unwrap();
        let fp = inst.manifest.capability_fingerprint();
        mgr.set_enabled("org.decibell.trap-test", true, Some(&fp)).unwrap();
        assert!(!mgr.has_worker_thread());

        mgr.activate_for_stream_watch("s1".into(), Some((1920, 1080)));
        assert!(mgr.has_worker_thread());

        // Trigger 3 consecutive traps.
        for seq in 1..=3 {
            mgr.dispatch_sideband("org.decibell.trap-test", 1, "s1".into(), seq, false, b"x");
        }
        // Wait for worker to process and trip fault status.
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        let saw_faulted = statuses
            .lock()
            .unwrap()
            .iter()
            .any(|(id, st)| id == "org.decibell.trap-test" && matches!(st, PluginStatus::Faulted(_)));
        assert!(saw_faulted, "expected PluginStatus::Faulted after 3 traps");

        mgr.deactivate_all();
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(!mgr.has_worker_thread());
        let _ = fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn viewer_activation_does_not_bind_local_http_ingest() {
        let root = temp_dir("viewer-ingest");
        let pkg = root.join("src-pkg");
        fs::create_dir_all(&pkg).unwrap();
        fs::write(
            pkg.join("plugin.toml"),
            r#"
[plugin]
id = "org.decibell.ingest-test"
name = "Ingest Test"
version = "0.1.0"
api_version = 1
entry = "plugin.wasm"
[activation]
on_stream_start = true
on_stream_watch = true
[capabilities.local_http_ingest]
path = "/ingest/org.decibell.ingest-test"
max_body_kb = 64
"#,
        )
        .unwrap();
        let wasm = wat::parse_str(
            r#"(module
  (memory (export "memory") 1)
  (func (export "decibell_abi_version") (result i32) (i32.const 1))
  (func (export "alloc") (param i32) (result i32) (i32.const 0))
  (func (export "dealloc") (param i32 i32))
  (func (export "plugin_init") (param i32 i32) (result i32) (i32.const 0))
  (func (export "plugin_shutdown"))
  (func (export "on_event") (param i32 i32) (result i32) (i32.const 0))
  (func (export "on_hover") (param i32 i32) (result i64) (i64.const 0))
  (func (export "on_action") (param i32 i32) (result i32) (i32.const 0))
)"#,
        )
        .unwrap();
        fs::write(pkg.join("plugin.wasm"), &wasm).unwrap();

        let hooks = HostHooks {
            send_sideband: Arc::new(|_, _, _| {}),
            on_overlay_changed: Arc::new(|_, _| {}),
            on_status_changed: Arc::new(|_, _| {}),
            on_steam_config_request: Arc::new(|_| {}),
            steam_locator: Arc::new(|_| None),
            tokio_handle: tokio::runtime::Handle::current(),
        };

        let mgr = PluginManager::with_ingest_port(&root, hooks, 0);
        let inst = mgr.install_directory(&pkg).unwrap();
        let fp = inst.manifest.capability_fingerprint();
        mgr.set_enabled("org.decibell.ingest-test", true, Some(&fp)).unwrap();

        mgr.activate_for_stream_watch("s1".into(), Some((1920, 1080)));
        assert!(!mgr.has_ingest_route("org.decibell.ingest-test"));

        mgr.deactivate_all();
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        mgr.activate_for_stream_send(Some("s1".into()), Some((1920, 1080)));
        assert!(mgr.has_ingest_route("org.decibell.ingest-test"));

        mgr.deactivate_all();
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let _ = fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn idle_trigger_action_runs_without_leaving_worker_thread() {
        let root = temp_dir("idle-action");
        let pkg = root.join("src-pkg");
        fs::create_dir_all(&pkg).unwrap();
        fs::write(
            pkg.join("plugin.toml"),
            r#"
[plugin]
id = "org.decibell.idle-action"
name = "Idle Action Test"
version = "0.1.0"
api_version = 1
entry = "plugin.wasm"
[capabilities.plugin_storage]
max_mb = 1
"#,
        )
        .unwrap();
        // on_action calls host_storage_write(key="ran", val="ok") and returns 0.
        let wasm = wat::parse_str(
            r#"(module
  (import "decibell_v1" "host_storage_write" (func $storage_write (param i32 i32 i32 i32) (result i32)))
  (memory (export "memory") 1)
  (data (i32.const 16) "ran")
  (data (i32.const 32) "ok")
  (func (export "decibell_abi_version") (result i32) (i32.const 1))
  (func (export "alloc") (param i32) (result i32) (i32.const 128))
  (func (export "dealloc") (param i32 i32))
  (func (export "plugin_init") (param i32 i32) (result i32) (i32.const 0))
  (func (export "plugin_shutdown"))
  (func (export "on_event") (param i32 i32) (result i32) (i32.const 0))
  (func (export "on_hover") (param i32 i32) (result i64) (i64.const 0))
  (func (export "on_action") (param i32 i32) (result i32)
    (call $storage_write (i32.const 16) (i32.const 3) (i32.const 32) (i32.const 2))
  )
)"#,
        )
        .unwrap();
        fs::write(pkg.join("plugin.wasm"), &wasm).unwrap();

        let hooks = HostHooks {
            send_sideband: Arc::new(|_, _, _| {}),
            on_overlay_changed: Arc::new(|_, _| {}),
            on_status_changed: Arc::new(|_, _| {}),
            on_steam_config_request: Arc::new(|_| {}),
            steam_locator: Arc::new(|_| None),
            tokio_handle: tokio::runtime::Handle::current(),
        };

        let mgr = PluginManager::with_ingest_port(&root, hooks, 0);
        let inst = mgr.install_directory(&pkg).unwrap();
        let fp = inst.manifest.capability_fingerprint();
        mgr.set_enabled("org.decibell.idle-action", true, Some(&fp)).unwrap();
        assert!(!mgr.has_worker_thread());

        mgr.trigger_action("org.decibell.idle-action", "do_setup");

        let storage = PluginStorage::new(
            root.join("plugin-data"),
            "org.decibell.idle-action",
            1024 * 1024,
        )
        .unwrap();
        let mut found = None;
        for _ in 0..40 {
            if let Ok(Some(bytes)) = storage.read("ran") {
                found = Some(bytes);
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        assert_eq!(found.as_deref(), Some(b"ok".as_slice()));
        assert!(!mgr.has_worker_thread());
        let _ = fs::remove_dir_all(&root);
    }
}
