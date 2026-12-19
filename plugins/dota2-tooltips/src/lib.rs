//! Official Decibell reference plugin: **Dota 2 Tooltips** (`org.decibell.dota2-tooltips`).
//!
//! Uses Valve's Game State Integration (GSI) on the streamer's machine, sends
//! compact tooltip snapshots over Decibell's E2EE `stream_sideband`, lazily
//! fetches patch-accurate descriptions from `www.dota2.com/datafeed/`, and
//! publishes declarative `OverlayScene` hitboxes & hover cards rendered
//! natively in GPUI.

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
    parse_herodata, parse_herolist, parse_itemdata, parse_itemlist, url_herodata, url_itemdata,
    GameDatabase, DB_STORAGE_KEY, URL_HEROLIST, URL_ITEMLIST,
};
use crate::gsi::{
    parse_gsi_json, render_gsi_cfg, LiveMatchState, MatchMode, DEFAULT_INGEST_PORT,
    GSI_CONFIG_PATH, STEAM_APP_ID_DOTA2,
};

#[derive(Debug, Clone)]
enum PendingFetch {
    HeroList,
    ItemList,
    HeroData,
    ItemData,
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
    requested_heroes: BTreeSet<String>,
    requested_items: BTreeSet<String>,
    herolist_requested: bool,
    itemlist_requested: bool,
}

impl Dota2TooltipsPlugin {
    fn load_db_once(&mut self) {
        if self.db_loaded {
            return;
        }
        self.db_loaded = true;
        if let Some(bytes) = host::storage_read(DB_STORAGE_KEY) {
            if let Ok(db) = serde_json::from_slice::<GameDatabase>(&bytes) {
                self.db = db;
            }
        }
    }

    fn save_db(&mut self) {
        self.db.updated_at_ms = host::now_ms();
        if let Ok(json) = serde_json::to_vec(&self.db) {
            let _ = host::storage_write(DB_STORAGE_KEY, &json);
        }
    }

    fn dispatch_fetch(&mut self, kind: PendingFetch, url: String) {
        self.next_req_id += 1;
        let req_id = self.next_req_id;
        if host::http_get(req_id, &url).is_ok() {
            self.pending_fetches.insert(req_id, kind);
        }
    }

    fn ensure_patch_data(&mut self) {
        let now = host::now_ms();
        let stale = self.db.is_stale(now);
        if (stale || self.db.hero_ids.is_empty()) && !self.herolist_requested {
            self.herolist_requested = true;
            self.dispatch_fetch(PendingFetch::HeroList, URL_HEROLIST.into());
        }
        if (stale || self.db.item_ids.is_empty()) && !self.itemlist_requested {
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
            if !self.db.heroes.contains_key(&name) && !self.requested_heroes.contains(&name) {
                if let Some(&id) = self.db.hero_ids.get(&name) {
                    self.requested_heroes.insert(name);
                    self.dispatch_fetch(PendingFetch::HeroData, url_herodata(id));
                }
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
            if !self.db.items.contains_key(&name) && !self.requested_items.contains(&name) {
                if let Some(&id) = self.db.item_ids.get(&name) {
                    self.requested_items.insert(name);
                    self.dispatch_fetch(PendingFetch::ItemData, url_itemdata(id));
                }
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
        // Skip unchanged snapshots so sideband stays quiet during idle farming.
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
            host::log(LogLevel::Warn, &format!("datafeed fetch failed: {err}"));
            return;
        }
        if !(200..300).contains(&status) {
            return;
        }
        let Some(b64) = body_b64 else {
            return;
        };
        let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(b64) else {
            return;
        };
        let Ok(raw) = String::from_utf8(bytes) else {
            return;
        };

        let mut changed = false;
        match kind {
            PendingFetch::HeroList => {
                let ids = parse_herolist(&raw);
                if !ids.is_empty() {
                    self.db.hero_ids = ids;
                    changed = true;
                }
            }
            PendingFetch::ItemList => {
                let ids = parse_itemlist(&raw);
                if !ids.is_empty() {
                    self.db.item_ids = ids;
                    changed = true;
                }
            }
            PendingFetch::HeroData => {
                if let Some(hero) = parse_herodata(&raw) {
                    self.db.heroes.insert(hero.name.clone(), hero);
                    changed = true;
                }
            }
            PendingFetch::ItemData => {
                if let Some(item) = parse_itemdata(&raw) {
                    self.db.items.insert(item.name.clone(), item);
                    changed = true;
                }
            }
        }
        if changed {
            self.save_db();
            self.ensure_patch_data();
            self.publish_overlay();
        }
    }
}

impl Plugin for Dota2TooltipsPlugin {
    fn init(&mut self, ctx: PluginInitContext) -> i32 {
        self.role = Some(ctx.role);
        self.load_db_once();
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
                self.db.updated_at_ms = 0;
                self.db.heroes.clear();
                self.db.items.clear();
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
