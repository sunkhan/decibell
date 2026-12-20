//! Official Decibell reference plugin: **Dota 2 Tooltips** (`org.decibell.dota2-tooltips`).
//!
//! Uses Valve's Game State Integration (GSI) on the streamer's machine, sends
//! compact tooltip snapshots over Decibell's E2EE `stream_sideband`, lazily
//! fetches patch-accurate descriptions from `www.dota2.com/datafeed/`, caches
//! each hero/item individually, and publishes declarative `OverlayScene`
//! hitboxes & hover cards rendered natively in GPUI.

pub mod datafeed;
pub mod gsi;
pub mod hud;
pub mod tooltips;

use std::collections::{BTreeMap, BTreeSet};

use base64::Engine as _;
use decibell_plugin_sdk::{
    export_plugin, host, CalibrationMeta, HostEvent, LogLevel, OverlayCard, OverlayScene, Plugin,
    PluginInitContext, PluginRole, StatusBadge, SteamConfigOp, SteamConfigRequestPayload, Tone,
};

use crate::datafeed::{
    hero_storage_key, item_storage_key, parse_herodata, parse_herolist, parse_itemdata,
    parse_itemlist, url_herodata, url_itemdata, CachedHero, CachedItem, GameDatabase, IdIndex,
    DB_TTL_MS, HERO_IDS_KEY, ITEM_IDS_KEY, URL_HEROLIST, URL_ITEMLIST,
};
use crate::gsi::{
    parse_gsi_json, render_gsi_cfg, LiveMatchState, MatchMode, DEFAULT_INGEST_PORT,
    GSI_CONFIG_PATH, STEAM_APP_ID_DOTA2,
};

const MAX_FETCH_ATTEMPTS: u8 = 3;

#[derive(Debug, Clone)]
enum PendingFetch {
    HeroList,
    ItemList,
    HeroData(String),
    ItemData(String),
}

impl PendingFetch {
    fn retry_key(&self) -> String {
        match self {
            PendingFetch::HeroList => "__herolist__".into(),
            PendingFetch::ItemList => "__itemlist__".into(),
            PendingFetch::HeroData(n) => format!("hero:{n}"),
            PendingFetch::ItemData(n) => format!("item:{n}"),
        }
    }
}

#[derive(Default)]
pub struct Dota2TooltipsPlugin {
    role: Option<PluginRole>,
    state: Option<LiveMatchState>,
    last_sent: Option<LiveMatchState>,
    db: GameDatabase,
    db_loaded: bool,
    next_req_id: i64,
    pending_fetches: BTreeMap<i64, PendingFetch>,
    failed_attempts: BTreeMap<String, u8>,
    requested_heroes: BTreeSet<String>,
    requested_items: BTreeSet<String>,
    herolist_requested: bool,
    itemlist_requested: bool,
}

impl Dota2TooltipsPlugin {
    fn load_indices_once(&mut self) {
        if self.db_loaded {
            return;
        }
        self.db_loaded = true;
        if let Some(bytes) = host::storage_read(HERO_IDS_KEY) {
            if let Ok(idx) = serde_json::from_slice::<IdIndex>(&bytes) {
                self.db.hero_ids_updated_at_ms = idx.updated_at_ms;
                self.db.hero_ids = idx.ids;
            }
        }
        if let Some(bytes) = host::storage_read(ITEM_IDS_KEY) {
            if let Ok(idx) = serde_json::from_slice::<IdIndex>(&bytes) {
                self.db.item_ids_updated_at_ms = idx.updated_at_ms;
                self.db.item_ids = idx.ids;
            }
        }
    }

    fn save_index(&self, key: &str, updated_at_ms: i64, ids: &BTreeMap<String, u32>) {
        let idx = IdIndex {
            updated_at_ms,
            ids: ids.clone(),
        };
        if let Ok(json) = serde_json::to_vec(&idx) {
            let _ = host::storage_write(key, &json);
        }
    }

    fn can_retry(&self, key: &str) -> bool {
        self.failed_attempts.get(key).copied().unwrap_or(0) < MAX_FETCH_ATTEMPTS
    }

    fn record_failure(&mut self, kind: &PendingFetch) {
        let rk = kind.retry_key();
        let count = self.failed_attempts.entry(rk).or_insert(0);
        *count = count.saturating_add(1);
        match kind {
            PendingFetch::HeroList => self.herolist_requested = false,
            PendingFetch::ItemList => self.itemlist_requested = false,
            PendingFetch::HeroData(name) => {
                self.requested_heroes.remove(name);
            }
            PendingFetch::ItemData(name) => {
                self.requested_items.remove(name);
            }
        }
    }

    fn dispatch_fetch(&mut self, kind: PendingFetch, url: String) {
        self.next_req_id += 1;
        let req_id = self.next_req_id;
        if host::http_get(req_id, &url).is_ok() {
            self.pending_fetches.insert(req_id, kind);
        } else {
            self.record_failure(&kind);
        }
    }

    fn load_cached_hero(&mut self, name: &str, id: u32, now: i64) -> bool {
        if let Some(bytes) = host::storage_read(&hero_storage_key(id)) {
            if let Ok(cached) = serde_json::from_slice::<CachedHero>(&bytes) {
                if cached.updated_at_ms > 0 && now.saturating_sub(cached.updated_at_ms) <= DB_TTL_MS {
                    self.db.heroes.insert(name.to_string(), cached.hero);
                    return true;
                }
            }
        }
        false
    }

    fn load_cached_item(&mut self, name: &str, id: u32, now: i64) -> bool {
        if let Some(bytes) = host::storage_read(&item_storage_key(id)) {
            if let Ok(cached) = serde_json::from_slice::<CachedItem>(&bytes) {
                if cached.updated_at_ms > 0 && now.saturating_sub(cached.updated_at_ms) <= DB_TTL_MS {
                    self.db.items.insert(name.to_string(), cached.item);
                    return true;
                }
            }
        }
        false
    }

    fn ensure_patch_data(&mut self) {
        let now = host::now_ms();
        if self.db.hero_ids_stale(now) && !self.herolist_requested && self.can_retry("__herolist__") {
            self.herolist_requested = true;
            self.dispatch_fetch(PendingFetch::HeroList, URL_HEROLIST.into());
        }
        if self.db.item_ids_stale(now) && !self.itemlist_requested && self.can_retry("__itemlist__") {
            self.itemlist_requested = true;
            self.dispatch_fetch(PendingFetch::ItemList, URL_ITEMLIST.into());
        }
        let Some(state) = self.state.clone() else {
            return;
        };
        let mut hero_names = vec![state.active_hero.name.clone()];
        for p in &state.top_bar {
            hero_names.push(p.hero.name.clone());
        }
        for name in hero_names {
            if self.db.heroes.contains_key(&name) {
                continue;
            }
            let Some(&id) = self.db.hero_ids.get(&name) else {
                continue;
            };
            if self.load_cached_hero(&name, id, now) {
                continue;
            }
            let rk = format!("hero:{name}");
            if !self.requested_heroes.contains(&name) && self.can_retry(&rk) {
                self.requested_heroes.insert(name.clone());
                self.dispatch_fetch(PendingFetch::HeroData(name), url_herodata(id));
            }
        }

        let mut item_names = Vec::new();
        for it in state
            .active_hero
            .inventory
            .iter()
            .chain(state.active_hero.backpack.iter())
            .flatten()
        {
            item_names.push(it.name.clone());
        }
        if let Some(it) = &state.active_hero.neutral {
            item_names.push(it.name.clone());
        }
        if let Some(it) = &state.active_hero.teleport {
            item_names.push(it.name.clone());
        }
        for name in item_names {
            if self.db.items.contains_key(&name) {
                continue;
            }
            let Some(&id) = self.db.item_ids.get(&name) else {
                continue;
            };
            if self.load_cached_item(&name, id, now) {
                continue;
            }
            let rk = format!("item:{name}");
            if !self.requested_items.contains(&name) && self.can_retry(&rk) {
                self.requested_items.insert(name.clone());
                self.dispatch_fetch(PendingFetch::ItemData(name), url_itemdata(id));
            }
        }
    }

    fn publish_overlay(&self) {
        let Some(state) = &self.state else {
            return;
        };
        let badge = match state.mode {
            MatchMode::PlayerPov => StatusBadge {
                label: "Dota 2 · Player POV".into(),
                tone: Tone::Accent,
            },
            MatchMode::Spectator => StatusBadge {
                label: "Dota 2 · Spectating".into(),
                tone: Tone::Positive,
            },
        };
        let scene = OverlayScene {
            status_badge: Some(badge),
            calibration: Some(CalibrationMeta {
                mode: "panorama_bottom_top".into(),
                note: (state.mode == MatchMode::PlayerPov)
                    .then(|| "Player POV exposes only the streamer's own hero.".into()),
            }),
            hitboxes: hud::build_hitboxes(state, &self.db),
            inspector_panel: Some(tooltips::build_inspector_panel(state, &self.db)),
        };
        let _ = host::set_overlay(&scene);
    }

    fn handle_ingest(&mut self, body: &str) {
        let Some(next) = parse_gsi_json(body) else {
            return;
        };
        if self.last_sent.as_ref() == Some(&next) {
            return;
        }
        self.last_sent = Some(next.clone());
        self.state = Some(next.clone());
        if let Ok(bytes) = serde_json::to_vec(&next) {
            let _ = host::send_sideband(&bytes, true);
        }
        self.ensure_patch_data();
        self.publish_overlay();
    }

    fn handle_sideband(&mut self, body_b64: &str) {
        let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(body_b64) else {
            return;
        };
        let Ok(next) = serde_json::from_slice::<LiveMatchState>(&bytes) else {
            return;
        };
        self.state = Some(next);
        self.ensure_patch_data();
        self.publish_overlay();
    }

    fn handle_http_response(
        &mut self,
        req_id: i64,
        status: u16,
        body_b64: Option<String>,
        error: Option<String>,
    ) {
        let Some(kind) = self.pending_fetches.remove(&req_id) else {
            return;
        };
        if let Some(err) = error {
            host::log(LogLevel::Warn, &format!("datafeed fetch failed ({}): {err}", kind.retry_key()));
            self.record_failure(&kind);
            return;
        }
        if !(200..300).contains(&status) {
            host::log(
                LogLevel::Warn,
                &format!("datafeed fetch HTTP {status} ({})", kind.retry_key()),
            );
            self.record_failure(&kind);
            return;
        }
        let Some(b64) = body_b64 else {
            self.record_failure(&kind);
            return;
        };
        let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(b64) else {
            self.record_failure(&kind);
            return;
        };
        let Ok(raw) = String::from_utf8(bytes) else {
            self.record_failure(&kind);
            return;
        };

        let now = host::now_ms();
        let mut changed = false;
        match &kind {
            PendingFetch::HeroList => {
                let ids = parse_herolist(&raw);
                if !ids.is_empty() {
                    self.db.hero_ids_updated_at_ms = now;
                    self.db.hero_ids = ids;
                    self.save_index(HERO_IDS_KEY, now, &self.db.hero_ids);
                    self.failed_attempts.remove("__herolist__");
                    changed = true;
                } else {
                    self.record_failure(&kind);
                }
            }
            PendingFetch::ItemList => {
                let ids = parse_itemlist(&raw);
                if !ids.is_empty() {
                    self.db.item_ids_updated_at_ms = now;
                    self.db.item_ids = ids;
                    self.save_index(ITEM_IDS_KEY, now, &self.db.item_ids);
                    self.failed_attempts.remove("__itemlist__");
                    changed = true;
                } else {
                    self.record_failure(&kind);
                }
            }
            PendingFetch::HeroData(req_name) => {
                if let Some(hero) = parse_herodata(&raw) {
                    if let Ok(json) = serde_json::to_vec(&CachedHero {
                        updated_at_ms: now,
                        hero: hero.clone(),
                    }) {
                        let _ = host::storage_write(&hero_storage_key(hero.id), &json);
                    }
                    self.db.heroes.insert(hero.name.clone(), hero);
                    self.failed_attempts.remove(&format!("hero:{req_name}"));
                    changed = true;
                } else {
                    self.record_failure(&kind);
                }
            }
            PendingFetch::ItemData(req_name) => {
                if let Some(item) = parse_itemdata(&raw) {
                    if let Ok(json) = serde_json::to_vec(&CachedItem {
                        updated_at_ms: now,
                        item: item.clone(),
                    }) {
                        let _ = host::storage_write(&item_storage_key(item.id), &json);
                    }
                    self.db.items.insert(item.name.clone(), item);
                    self.failed_attempts.remove(&format!("item:{req_name}"));
                    changed = true;
                } else {
                    self.record_failure(&kind);
                }
            }
        }
        if changed {
            self.ensure_patch_data();
            self.publish_overlay();
        }
    }
}

impl Plugin for Dota2TooltipsPlugin {
    fn init(&mut self, ctx: PluginInitContext) -> i32 {
        self.role = Some(ctx.role);
        self.load_indices_once();
        self.ensure_patch_data();
        0
    }

    fn on_event(&mut self, event: HostEvent) -> i32 {
        match event {
            HostEvent::HttpIngest { body, .. } => self.handle_ingest(&body),
            HostEvent::SidebandMessage { body_b64, .. } => self.handle_sideband(&body_b64),
            HostEvent::HttpResponse {
                req_id,
                status,
                body_b64,
                error,
            } => self.handle_http_response(req_id, status, body_b64, error),
            HostEvent::Action { id } => return self.on_action(&id),
            HostEvent::StreamContextChanged { .. } | HostEvent::SteamConfigResult { .. } => {}
        }
        0
    }

    fn on_hover(&mut self, hitbox_id: &str) -> Option<OverlayCard> {
        let state = self.state.as_ref()?;
        tooltips::build_card(hitbox_id, state, &self.db)
    }

    fn on_action(&mut self, action_id: &str) -> i32 {
        match action_id {
            "install_gsi" => {
                let req = SteamConfigRequestPayload {
                    app_id: STEAM_APP_ID_DOTA2,
                    relative_path: GSI_CONFIG_PATH.into(),
                    op: SteamConfigOp::Write {
                        content: render_gsi_cfg(DEFAULT_INGEST_PORT),
                    },
                };
                let _ = host::request_steam_config(&req);
            }
            "remove_gsi" => {
                let req = SteamConfigRequestPayload {
                    app_id: STEAM_APP_ID_DOTA2,
                    relative_path: GSI_CONFIG_PATH.into(),
                    op: SteamConfigOp::Remove,
                };
                let _ = host::request_steam_config(&req);
            }
            "refresh_data" => {
                self.db.hero_ids_updated_at_ms = 0;
                self.db.item_ids_updated_at_ms = 0;
                self.db.heroes.clear();
                self.db.items.clear();
                self.failed_attempts.clear();
                self.herolist_requested = false;
                self.itemlist_requested = false;
                self.requested_heroes.clear();
                self.requested_items.clear();
                self.ensure_patch_data();
            }
            _ => {}
        }
        0
    }

    fn shutdown(&mut self) {
        self.state = None;
        self.last_sent = None;
    }
}

export_plugin!(Dota2TooltipsPlugin);
