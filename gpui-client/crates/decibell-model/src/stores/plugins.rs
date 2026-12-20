//! GPUI bridge around `decibell_plugins::PluginManager`.
//!
//! Zero idle cost: `PluginManager` is created lazily on first use once the core
//! runtime is running, and spawns its worker thread only when at least one
//! plugin is actively running.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use decibell_core::activity::steam::SteamIndex;
use decibell_core::events::StreamPluginDataPayload;
use decibell_plugins::steam_config::{apply_confirmed_steam_config, ValidatedSteamConfigRequest};
use decibell_plugins::{
    HostHooks, InstalledPlugin, OverlayCard, OverlayScene, PluginError, PluginManager, PluginStatus,
};
use gpui::{Context, Task};
use tokio::sync::mpsc;

use crate::core;

enum PluginUiUpdate {
    Overlay {
        plugin_id: String,
        scene: Option<OverlayScene>,
    },
    Status {
        plugin_id: String,
        status: PluginStatus,
    },
    SteamConfig(ValidatedSteamConfigRequest),
}

/// Holds installed plugins, active overlay scenes, consent state, and the
/// viewer's per-stream overlay/inspector toggles.
pub struct PluginsStore {
    user_data_dir: Option<PathBuf>,
    manager: Option<Arc<PluginManager>>,
    overlays: BTreeMap<String, OverlayScene>,
    statuses: BTreeMap<String, PluginStatus>,
    overlay_visible: bool,
    inspector_open: bool,
    unknown_stream_plugins: BTreeSet<String>,
    pending_steam_config: Option<ValidatedSteamConfigRequest>,
    watched_streams: BTreeSet<String>,
    focused_stream: Option<String>,
    display_stream: Option<String>,
    viewer_active: bool,
    last_snapshots: HashMap<(String, String), StreamPluginDataPayload>,
    local_streaming: bool,
    _pump: Option<Task<()>>,
}

impl PluginsStore {
    pub fn new(user_data_dir: Option<PathBuf>) -> Self {
        Self {
            user_data_dir,
            manager: None,
            overlays: BTreeMap::new(),
            statuses: BTreeMap::new(),
            overlay_visible: true,
            inspector_open: false,
            unknown_stream_plugins: BTreeSet::new(),
            pending_steam_config: None,
            watched_streams: BTreeSet::new(),
            focused_stream: None,
            display_stream: None,
            viewer_active: false,
            last_snapshots: HashMap::new(),
            local_streaming: false,
            _pump: None,
        }
    }

    fn ensure_manager(&mut self, cx: &mut Context<Self>) -> Option<Arc<PluginManager>> {
        if let Some(m) = &self.manager {
            return Some(m.clone());
        }
        let dir = self.user_data_dir.clone().or_else(core::user_data_dir)?;
        let handle = core::runtime_handle()?;
        let (tx, mut rx) = mpsc::unbounded_channel::<PluginUiUpdate>();

        let steam_index = Arc::new(Mutex::new(SteamIndex::new()));
        let tx_overlay = tx.clone();
        let tx_status = tx.clone();
        let tx_steam = tx;
        let send_handle = handle.clone();

        let hooks = HostHooks {
            send_sideband: Arc::new(move |plugin_id, body, is_snapshot| {
                send_handle.spawn(async move {
                    let _ = decibell_core::api::plugin_sideband::send_stream_plugin_data(
                        plugin_id,
                        body,
                        is_snapshot,
                    )
                    .await;
                });
            }),
            on_overlay_changed: Arc::new(move |plugin_id, scene| {
                let _ = tx_overlay.send(PluginUiUpdate::Overlay { plugin_id, scene });
            }),
            on_status_changed: Arc::new(move |plugin_id, status| {
                let _ = tx_status.send(PluginUiUpdate::Status { plugin_id, status });
            }),
            on_steam_config_request: Arc::new(move |req| {
                let _ = tx_steam.send(PluginUiUpdate::SteamConfig(req));
            }),
            steam_locator: Arc::new(move |app_id| {
                let mut idx = steam_index.lock().unwrap_or_else(|e| e.into_inner());
                idx.refresh_if_needed();
                idx.find_by_app_id(app_id)
                    .filter(|g| !g.install_path.as_os_str().is_empty())
                    .map(|g| g.install_path.clone())
            }),
            tokio_handle: handle,
        };

        let mgr = Arc::new(PluginManager::new(&dir, hooks));
        self.manager = Some(mgr.clone());

        // Event-driven drain task (zero polling timers): wakes only when a
        // plugin worker callback pushes a UI update.
        let task = cx.spawn(async move |this, cx| {
            while let Some(update) = rx.recv().await {
                let keep = this.update(cx, |store, cx| {
                    store.apply_update(update, cx);
                });
                if keep.is_err() {
                    break;
                }
            }
        });
        self._pump = Some(task);
        Some(mgr)
    }

    fn apply_update(&mut self, update: PluginUiUpdate, cx: &mut Context<Self>) {
        match update {
            PluginUiUpdate::Overlay { plugin_id, scene } => {
                match scene {
                    Some(s) => {
                        self.overlays.insert(plugin_id, s);
                    }
                    None => {
                        self.overlays.remove(&plugin_id);
                    }
                }
                cx.notify();
            }
            PluginUiUpdate::Status { plugin_id, status } => {
                self.statuses.insert(plugin_id, status);
                cx.notify();
            }
            PluginUiUpdate::SteamConfig(req) => {
                self.pending_steam_config = Some(req);
                cx.notify();
            }
        }
    }

    pub fn list(&mut self, cx: &mut Context<Self>) -> Vec<(InstalledPlugin, PluginStatus)> {
        let Some(mgr) = self.ensure_manager(cx) else {
            return Vec::new();
        };
        mgr.list_plugins()
    }

    pub fn install_path(
        &mut self,
        path: &Path,
        cx: &mut Context<Self>,
    ) -> Result<InstalledPlugin, PluginError> {
        let mgr = self
            .ensure_manager(cx)
            .ok_or_else(|| PluginError::Io("plugin runtime not ready (core not started)".into()))?;
        let installed = if path.is_dir() {
            mgr.install_directory(path)?
        } else {
            mgr.install_archive(path)?
        };
        cx.notify();
        Ok(installed)
    }

    pub fn set_enabled(
        &mut self,
        plugin_id: &str,
        enabled: bool,
        consent_fp: Option<&str>,
        cx: &mut Context<Self>,
    ) -> Result<(), PluginError> {
        let mgr = self
            .ensure_manager(cx)
            .ok_or_else(|| PluginError::Io("plugin runtime not ready".into()))?;
        mgr.set_enabled(plugin_id, enabled, consent_fp)?;
        if !enabled {
            self.overlays.remove(plugin_id);
        }
        cx.notify();
        Ok(())
    }

    pub fn uninstall(
        &mut self,
        plugin_id: &str,
        delete_data: bool,
        cx: &mut Context<Self>,
    ) -> Result<(), PluginError> {
        let mgr = self
            .ensure_manager(cx)
            .ok_or_else(|| PluginError::Io("plugin runtime not ready".into()))?;
        mgr.uninstall(plugin_id, delete_data)?;
        self.overlays.remove(plugin_id);
        self.statuses.remove(plugin_id);
        cx.notify();
        Ok(())
    }

    pub fn trigger_action(&mut self, plugin_id: &str, action_id: &str, cx: &mut Context<Self>) {
        if let Some(mgr) = self.ensure_manager(cx) {
            mgr.trigger_action(plugin_id, action_id);
        }
    }

    pub fn pending_steam_config(&self) -> Option<&ValidatedSteamConfigRequest> {
        self.pending_steam_config.as_ref()
    }

    pub fn resolve_steam_config(
        &mut self,
        approve: bool,
        cx: &mut Context<Self>,
    ) -> Result<(), PluginError> {
        let Some(req) = self.pending_steam_config.take() else {
            return Ok(());
        };
        cx.notify();
        if approve {
            apply_confirmed_steam_config(&req)?;
        }
        Ok(())
    }

    fn replay_snapshots_for(&self, uid_str: &str) {
        let Some(mgr) = self.manager.as_ref() else {
            return;
        };
        let active_ids: BTreeSet<String> = mgr
            .list_plugins()
            .into_iter()
            .filter(|(_, st)| *st == PluginStatus::Active)
            .map(|(inst, _)| inst.manifest.plugin.id)
            .collect();
        for ((from_uid, plugin_id), p) in &self.last_snapshots {
            if from_uid == uid_str && active_ids.contains(plugin_id) {
                mgr.dispatch_sideband(
                    &p.plugin_id,
                    p.from_uid,
                    p.stream_id.clone(),
                    p.seq,
                    p.is_snapshot,
                    &p.body,
                );
            }
        }
    }

    pub fn on_inbound_sideband(&mut self, p: &StreamPluginDataPayload, cx: &mut Context<Self>) {
        let from_str = p.from_uid.to_string();
        self.last_snapshots
            .insert((from_str.clone(), p.plugin_id.clone()), p.clone());

        if self.display_stream.is_none() && self.watched_streams.contains(&from_str) {
            self.display_stream = Some(from_str.clone());
        }
        let should_dispatch =
            self.display_stream.is_none() || self.display_stream.as_deref() == Some(from_str.as_str());
        if !should_dispatch {
            return;
        }

        let Some(mgr) = self.manager.as_ref() else {
            if self.unknown_stream_plugins.insert(p.plugin_id.clone()) {
                cx.notify();
            }
            return;
        };
        let known_active = mgr
            .list_plugins()
            .into_iter()
            .any(|(inst, st)| inst.manifest.plugin.id == p.plugin_id && st == PluginStatus::Active);
        if known_active {
            mgr.dispatch_sideband(
                &p.plugin_id,
                p.from_uid,
                p.stream_id.clone(),
                p.seq,
                p.is_snapshot,
                &p.body,
            );
        } else if self.unknown_stream_plugins.insert(p.plugin_id.clone()) {
            cx.notify();
        }
    }

    pub fn query_hover(&self, plugin_id: &str, hitbox_id: &str) -> Option<OverlayCard> {
        self.manager
            .as_ref()
            .and_then(|m| m.query_hover(plugin_id, hitbox_id))
    }

    pub fn active_overlay(&self) -> Option<(&str, &OverlayScene)> {
        self.overlays.iter().next().map(|(k, v)| (k.as_str(), v))
    }

    pub fn unknown_plugins(&self) -> &BTreeSet<String> {
        &self.unknown_stream_plugins
    }

    pub fn status_of(&self, plugin_id: &str) -> Option<&PluginStatus> {
        self.statuses.get(plugin_id)
    }

    pub fn overlay_visible(&self) -> bool {
        self.overlay_visible
    }

    pub fn toggle_overlay_visible(&mut self, cx: &mut Context<Self>) {
        self.overlay_visible = !self.overlay_visible;
        cx.notify();
    }

    pub fn inspector_open(&self) -> bool {
        self.inspector_open
    }

    pub fn toggle_inspector(&mut self, cx: &mut Context<Self>) {
        self.inspector_open = !self.inspector_open;
        cx.notify();
    }

    pub fn set_inspector_open(&mut self, open: bool, cx: &mut Context<Self>) {
        if self.inspector_open != open {
            self.inspector_open = open;
            cx.notify();
        }
    }

    /// Keeps viewer plugins and the active overlay alive as long as the user is
    /// still subscribed to the stream (even if unfocused back to the grid),
    /// while preventing own-stream preview from downgrading a `Streamer` plugin
    /// into `Viewer` mode.
    pub fn on_watch_state_changed(
        &mut self,
        watched: Vec<String>,
        focused: Option<String>,
        own_uid: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let remote_watched: BTreeSet<String> = watched
            .into_iter()
            .filter(|u| !(self.local_streaming && own_uid.as_deref() == Some(u.as_str())))
            .collect();
        self.last_snapshots
            .retain(|(uid, _), _| remote_watched.contains(uid));

        let mut changed = self.watched_streams != remote_watched || self.focused_stream != focused;
        self.focused_stream = focused.clone();

        if remote_watched.is_empty() {
            self.watched_streams.clear();
            if !self.local_streaming {
                if self.display_stream.take().is_some() {
                    changed = true;
                }
                if !self.overlays.is_empty() {
                    self.overlays.clear();
                    changed = true;
                }
                if !self.unknown_stream_plugins.is_empty() {
                    self.unknown_stream_plugins.clear();
                    changed = true;
                }
                if self.inspector_open {
                    self.inspector_open = false;
                    changed = true;
                }
                if self.viewer_active {
                    self.viewer_active = false;
                    if let Some(mgr) = &self.manager {
                        mgr.deactivate_all();
                    }
                    changed = true;
                }
            }
            if changed {
                cx.notify();
            }
            return;
        }

        self.watched_streams = remote_watched;
        let next_display = if let Some(f) = focused.as_ref().filter(|f| self.watched_streams.contains(*f)) {
            Some(f.clone())
        } else if let Some(d) = self.display_stream.as_ref().filter(|d| self.watched_streams.contains(*d)) {
            Some(d.clone())
        } else {
            self.watched_streams.iter().next().cloned()
        };

        if !self.viewer_active && !self.local_streaming {
            if let Some(mgr) = self.ensure_manager(cx) {
                mgr.activate_for_stream_watch(next_display.clone().unwrap_or_default(), None);
                self.viewer_active = true;
                changed = true;
            }
        }

        if next_display != self.display_stream {
            self.display_stream = next_display.clone();
            self.overlays.clear();
            self.unknown_stream_plugins.clear();
            if let Some(uid_str) = &self.display_stream {
                self.replay_snapshots_for(uid_str);
            }
            changed = true;
        }

        if changed {
            cx.notify();
        }
    }

    pub fn on_local_streaming_changed(
        &mut self,
        streaming: bool,
        stream_id: Option<String>,
        cx: &mut Context<Self>,
    ) {
        if self.local_streaming == streaming {
            return;
        }
        self.local_streaming = streaming;
        if streaming {
            self.viewer_active = false;
            if let Some(mgr) = self.ensure_manager(cx) {
                mgr.activate_for_stream_send(stream_id, None);
            }
        } else if self.watched_streams.is_empty() {
            self.display_stream = None;
            self.overlays.clear();
            self.unknown_stream_plugins.clear();
            self.inspector_open = false;
            if let Some(mgr) = &self.manager {
                mgr.deactivate_all();
            }
        } else if let Some(mgr) = self.ensure_manager(cx) {
            mgr.deactivate_all();
            if let Some(uid_str) = self.display_stream.clone().or_else(|| self.watched_streams.iter().next().cloned()) {
                self.display_stream = Some(uid_str.clone());
                mgr.activate_for_stream_watch(uid_str.clone(), None);
                self.viewer_active = true;
                self.replay_snapshots_for(&uid_str);
            }
        }
        cx.notify();
    }

    pub fn set_overlay_for_test(
        &mut self,
        plugin_id: String,
        scene: Option<OverlayScene>,
        cx: &mut Context<Self>,
    ) {
        match scene {
            Some(s) => {
                self.overlays.insert(plugin_id, s);
            }
            None => {
                self.overlays.remove(&plugin_id);
            }
        }
        cx.notify();
    }

    pub fn shutdown(&mut self) {
        if let Some(mgr) = &self.manager {
            mgr.shutdown();
        }
        self._pump = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{AppContext as _, TestAppContext};

    #[gpui::test]
    fn plugins_store_toggles_and_overlay_state(cx: &mut TestAppContext) {
        let store = cx.new(|_| PluginsStore::new(None));
        store.update(cx, |s, cx| {
            assert!(s.overlay_visible());
            assert!(!s.inspector_open());
            assert!(s.active_overlay().is_none());

            s.toggle_overlay_visible(cx);
            assert!(!s.overlay_visible());
            s.toggle_inspector(cx);
            assert!(s.inspector_open());

            s.on_watch_state_changed(vec!["101".into()], Some("101".into()), None, cx);
            s.set_overlay_for_test(
                "org.decibell.dota2-tooltips".into(),
                Some(OverlayScene::default()),
                cx,
            );
            assert_eq!(s.active_overlay().unwrap().0, "org.decibell.dota2-tooltips");

            s.on_watch_state_changed(vec![], None, None, cx);
            assert!(s.active_overlay().is_none());
        });
    }

    #[gpui::test]
    fn unfocus_and_refocus_preserves_overlay_until_unwatch(cx: &mut TestAppContext) {
        let store = cx.new(|_| PluginsStore::new(None));
        store.update(cx, |s, cx| {
            s.on_watch_state_changed(vec!["101".into()], Some("101".into()), Some("999".into()), cx);
            s.set_overlay_for_test(
                "org.decibell.dota2-tooltips".into(),
                Some(OverlayScene::default()),
                cx,
            );
            assert_eq!(s.active_overlay().unwrap().0, "org.decibell.dota2-tooltips");

            // Unfocus back to grid while still subscribed: overlay must remain intact.
            s.on_watch_state_changed(vec!["101".into()], None, Some("999".into()), cx);
            assert_eq!(s.active_overlay().unwrap().0, "org.decibell.dota2-tooltips");

            // Refocus the same stream: overlay is still immediately present.
            s.on_watch_state_changed(vec!["101".into()], Some("101".into()), Some("999".into()), cx);
            assert_eq!(s.active_overlay().unwrap().0, "org.decibell.dota2-tooltips");

            // Stop watching entirely: overlay clears cleanly.
            s.on_watch_state_changed(vec![], None, Some("999".into()), cx);
            assert!(s.active_overlay().is_none());
        });
    }
}
