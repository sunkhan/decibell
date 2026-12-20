//! End-to-end integration test running the real compiled
//! `org.decibell.dota2-tooltips` `wasm32-unknown-unknown` module inside two
//! sandboxed `wasmi` instances (streamer + viewer).

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use base64::Engine as _;
use decibell_plugins::runtime::{InstanceHost, WasmPluginInstance};
use decibell_plugins::{HostEvent, OverlayScene, PluginInitContext, PluginManifest, PluginRole};

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("..")
}

fn load_artifacts() -> (PluginManifest, Vec<u8>) {
    let dir = repo_root().join("plugins").join("dota2-tooltips");
    let toml_str = std::fs::read_to_string(dir.join("plugin.toml")).expect("read plugin.toml");
    let manifest = PluginManifest::parse_and_validate(&toml_str).expect("valid manifest");
    let wasm_path = dir
        .join("target")
        .join("wasm32-unknown-unknown")
        .join("release")
        .join("dota2_tooltips.wasm");
    let wasm_bytes = std::fs::read(&wasm_path)
        .unwrap_or_else(|e| panic!("build dota2-tooltips for wasm32 first ({}): {e}", wasm_path.display()));
    (manifest, wasm_bytes)
}

#[test]
fn dota2_plugin_streamer_to_viewer_wasmi_e2e() {
    let (manifest, wasm) = load_artifacts();

    // Streamer instance captures sideband packets and HTTP fetch requests.
    let sent_sideband = Arc::new(Mutex::new(Vec::<(Vec<u8>, bool)>::new()));
    let sent_clone = sent_sideband.clone();
    let streamer_host = InstanceHost {
        send_sideband: Arc::new(move |_id, body, snap| {
            sent_clone.lock().unwrap().push((body, snap));
        }),
        set_overlay: Arc::new(|_, _| {}),
        request_http_get: Arc::new(|_, _, _, _, _| {}),
        request_steam_config: Arc::new(|_| {}),
        steam_locator: Arc::new(|_| None),
        storage: None,
    };
    let mut streamer = WasmPluginInstance::load(manifest.clone(), &wasm, streamer_host).expect("load streamer");
    streamer
        .init(&PluginInitContext {
            role: PluginRole::Streamer,
            locale: "en-US".into(),
            stream_id: Some("101_screen".into()),
            frame_size: Some((1920, 1080)),
        })
        .expect("init streamer");

    // Viewer instance records published OverlayScenes and HTTP requests.
    let scenes = Arc::new(Mutex::new(Vec::<OverlayScene>::new()));
    let http_reqs = Arc::new(Mutex::new(Vec::<(i64, String)>::new()));
    let scenes_c = scenes.clone();
    let http_reqs_c = http_reqs.clone();
    let viewer_host = InstanceHost {
        send_sideband: Arc::new(|_, _, _| {}),
        set_overlay: Arc::new(move |_id, scene| {
            scenes_c.lock().unwrap().push(scene);
        }),
        request_http_get: Arc::new(move |_id, req_id, url, allow, _max| {
            assert!(allow.iter().any(|h| h == "www.dota2.com"));
            http_reqs_c.lock().unwrap().push((req_id, url));
        }),
        request_steam_config: Arc::new(|_| {}),
        steam_locator: Arc::new(|_| None),
        storage: None,
    };
    let mut viewer = WasmPluginInstance::load(manifest, &wasm, viewer_host).expect("load viewer");
    viewer
        .init(&PluginInitContext {
            role: PluginRole::Viewer,
            locale: "en-US".into(),
            stream_id: Some("101_screen".into()),
            frame_size: Some((1920, 1080)),
        })
        .expect("init viewer");

    // 1. Feed Player POV GSI JSON to streamer.
    let gsi_pov = r#"{
        "map": { "clock_time": 420 },
        "hero": {
            "name": "npc_dota_hero_juggernaut",
            "level": 12,
            "health": 1200,
            "facet": 1,
            "aghanims_scepter": false,
            "aghanims_shard": true,
            "talent_1": true
        },
        "abilities": {
            "ability0": { "name": "juggernaut_blade_fury", "level": 3, "passive": false, "ultimate": false },
            "ability1": { "name": "juggernaut_healing_ward", "level": 2 },
            "ability2": { "name": "juggernaut_blade_dance", "level": 4, "passive": true },
            "ability3": { "name": "juggernaut_omni_slash", "level": 2, "ultimate": true }
        },
        "items": {
            "slot0": { "name": "item_phase_boots" },
            "neutral0": { "name": "item_broom_handle", "item_level": 1 },
            "teleport0": { "name": "item_tpscroll", "charges": 2 }
        }
    }"#;
    streamer
        .on_event(&HostEvent::HttpIngest {
            path: "/ingest/org.decibell.dota2-tooltips".into(),
            body: gsi_pov.into(),
        })
        .expect("streamer ingest");

    // Duplicate volatile HP/clock update must NOT send a second sideband packet.
    streamer
        .on_event(&HostEvent::HttpIngest {
            path: "/ingest/org.decibell.dota2-tooltips".into(),
            body: gsi_pov.replace("1200", "850").replace("420", "430"),
        })
        .expect("streamer dedup ingest");
    assert_eq!(sent_sideband.lock().unwrap().len(), 1);
    let (pov_bytes, is_snap) = sent_sideband.lock().unwrap()[0].clone();
    assert!(is_snap);

    // 2. Deliver streamer snapshot to viewer.
    viewer
        .on_event(&HostEvent::SidebandMessage {
            from_uid: 101,
            stream_id: "101_screen".into(),
            seq: 1,
            is_snapshot: true,
            body_b64: base64::engine::general_purpose::STANDARD.encode(&pov_bytes),
        })
        .expect("viewer sideband");

    // Feed mock herolist + itemlist + herodata responses for requested URLs.
    let initial_reqs = std::mem::take(&mut *http_reqs.lock().unwrap());
    for (req_id, url) in initial_reqs {
        let body = if url.contains("herolist") {
            r#"{"result":{"data":{"heroes":[{"id":8,"name":"npc_dota_hero_juggernaut"}]}}}"#
        } else if url.contains("itemlist") {
            r#"{"result":{"data":{"itemabilities":[{"id":50,"name":"item_phase_boots"}]}}}"#
        } else {
            continue;
        };
        viewer
            .on_event(&HostEvent::HttpResponse {
                req_id,
                status: 200,
                body_b64: Some(base64::engine::general_purpose::STANDARD.encode(body)),
                error: None,
            })
            .expect("list response");
    }
    let detail_reqs = std::mem::take(&mut *http_reqs.lock().unwrap());
    for (req_id, url) in detail_reqs {
        let body = if url.contains("herodata") {
            r#"{"result":{"name":"npc_dota_hero_juggernaut","name_loc":"Juggernaut","primary_attr":1,"facets":[{"facet_id":1,"name":"bladestorm","title_loc":"Bladestorm","desc_loc":"Blade Fury crits."}],"abilities":[{"name":"juggernaut_blade_fury","name_loc":"Blade Fury","desc_loc":"Spins dealing %damage% DPS.","shard_loc":"Faster spin and bigger radius.","cooldowns":[42,34,26,18],"mana_costs":[120,110,100,90],"attributes":[{"key":"damage","header":"DAMAGE:","value":"90 / 120 / 150 / 180"}]}],"talents":[{"name_loc":"+5 All Stats"},{"name_loc":"+15% Crit"}]}}"#
        } else if url.contains("itemdata") {
            r#"{"result":{"name":"item_phase_boots","name_loc":"Phase Boots","cost":1500,"desc_loc":"Grants phase movement speed."}}"#
        } else {
            continue;
        };
        viewer
            .on_event(&HostEvent::HttpResponse {
                req_id,
                status: 200,
                body_b64: Some(base64::engine::general_purpose::STANDARD.encode(body)),
                error: None,
            })
            .expect("detail response");
    }

    // Verify published OverlayScene + hover cards.
    let last_scene = scenes.lock().unwrap().last().cloned().expect("overlay scene");
    assert_eq!(last_scene.status_badge.unwrap().label, "Dota 2 · Player POV");
    assert!(last_scene.inspector_panel.is_some());

    let ab_card = viewer.on_hover("ability:0").expect("hover ability").expect("card");
    assert_eq!(ab_card.title, "Blade Fury");
    assert_eq!(ab_card.badge.unwrap().label, "Level 3");

    let item_card = viewer.on_hover("item:slot0").expect("hover item").expect("card");
    assert_eq!(item_card.title, "Phase Boots");
    let gold_text = item_card
        .header_meta
        .as_ref()
        .and_then(|m| m.spans.first())
        .map(|s| s.text.as_str());
    assert_eq!(gold_text, Some("1500"));

    let talents_card = viewer.on_hover("hero:talents").expect("hover talents").expect("card");
    assert_eq!(talents_card.title, "Talent Tree");

    let aghs_card = viewer.on_hover("hero:aghs").expect("hover aghs").expect("card");
    assert_eq!(aghs_card.title, "Aghanim's Upgrades");

    // 3. Feed Spectator GSI JSON through streamer → viewer and hover Dire top bar card.
    let gsi_spec = r#"{
        "player": {
            "team2": { "player0": { "name": "Miracle" } },
            "team3": { "player5": { "name": "Topson" } }
        },
        "hero": {
            "team2": { "player0": { "name": "npc_dota_hero_juggernaut", "level": 16, "selected_unit": true } },
            "team3": { "player5": { "name": "npc_dota_hero_pugna", "level": 14, "alive": true } }
        }
    }"#;
    streamer
        .on_event(&HostEvent::HttpIngest {
            path: "/ingest/org.decibell.dota2-tooltips".into(),
            body: gsi_spec.into(),
        })
        .expect("spectator ingest");
    let (spec_bytes, _) = sent_sideband.lock().unwrap().last().cloned().unwrap();
    viewer
        .on_event(&HostEvent::SidebandMessage {
            from_uid: 101,
            stream_id: "101_screen".into(),
            seq: 2,
            is_snapshot: true,
            body_b64: base64::engine::general_purpose::STANDARD.encode(&spec_bytes),
        })
        .expect("viewer spectator sideband");
    let spec_scene = scenes.lock().unwrap().last().cloned().unwrap();
    assert_eq!(spec_scene.status_badge.unwrap().label, "Dota 2 · Spectating");

    let dire_card = viewer.on_hover("topbar:dire:0").expect("hover topbar").expect("card");
    assert!(dire_card.title.contains("Pugna"));
    assert_eq!(dire_card.subtitle.as_deref(), Some("Topson"));

    streamer.shutdown();
    viewer.shutdown();
}

#[tokio::test]
async fn dcplugin_archive_installs_and_runs_install_gsi_while_idle() {
    let archive_path = repo_root()
        .join("plugins")
        .join("dota2-tooltips")
        .join("dist")
        .join("org.decibell.dota2-tooltips.dcplugin");
    assert!(
        archive_path.exists(),
        "run plugins/dota2-tooltips/package.ps1 first ({})",
        archive_path.display()
    );

    let root = std::env::temp_dir().join(format!(
        "decibell-dota2-archive-e2e-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    let fake_dota = root.join("steamapps").join("common").join("dota 2 beta");
    let cfg_dir = fake_dota.join("game").join("dota").join("cfg").join("gamestate_integration");
    std::fs::create_dir_all(&cfg_dir).unwrap();

    let (req_tx, req_rx) = std::sync::mpsc::channel();
    let hooks = decibell_plugins::manager::HostHooks {
        send_sideband: Arc::new(|_, _, _| {}),
        on_overlay_changed: Arc::new(|_, _| {}),
        on_status_changed: Arc::new(|_, _| {}),
        on_steam_config_request: Arc::new(move |req| {
            let _ = req_tx.send(req);
        }),
        steam_locator: Arc::new(move |app_id| (app_id == 570).then(|| fake_dota.clone())),
        tokio_handle: tokio::runtime::Handle::current(),
    };

    let mgr = decibell_plugins::manager::PluginManager::with_ingest_port(&root, hooks, 0);
    let installed = mgr.install_archive(&archive_path).expect("install .dcplugin archive");
    assert_eq!(installed.manifest.plugin.id, "org.decibell.dota2-tooltips");

    let fp = installed.manifest.capability_fingerprint();
    mgr.set_enabled("org.decibell.dota2-tooltips", true, Some(&fp))
        .expect("enable plugin");
    assert!(!mgr.has_worker_thread());

    mgr.trigger_action("org.decibell.dota2-tooltips", "install_gsi");

    let req = req_rx
        .recv_timeout(std::time::Duration::from_secs(5))
        .expect("expected Steam config request from idle install_gsi action");
    assert_eq!(req.app_id, 570);
    assert_eq!(
        req.relative_path,
        "game/dota/cfg/gamestate_integration/gamestate_integration_decibell.cfg"
    );
    assert!(!mgr.has_worker_thread());

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn dota2_plugin_handles_full_sized_itemlist_and_large_herodata_within_fuel() {
    let (manifest, wasm) = load_artifacts();

    let http_reqs = Arc::new(Mutex::new(Vec::<(i64, String)>::new()));
    let http_reqs_c = http_reqs.clone();
    let host = InstanceHost {
        send_sideband: Arc::new(|_, _, _| {}),
        set_overlay: Arc::new(|_, _| {}),
        request_http_get: Arc::new(move |_id, req_id, url, _allow, _max| {
            http_reqs_c.lock().unwrap().push((req_id, url));
        }),
        request_steam_config: Arc::new(|_| {}),
        steam_locator: Arc::new(|_| None),
        storage: None,
    };
    let mut inst = WasmPluginInstance::load(manifest, &wasm, host).expect("load plugin");
    inst.init(&PluginInitContext {
        role: PluginRole::Viewer,
        locale: "en-US".into(),
        stream_id: Some("101_screen".into()),
        frame_size: Some((2560, 1440)),
    })
    .expect("init plugin");

    // Feed a synthetic 566-item (~145 KB) itemlist matching Valve's live payload size.
    let mut items_json = String::with_capacity(160_000);
    items_json.push_str(r#"{"result":{"data":{"itemabilities":["#);
    for i in 1..=566 {
        if i > 1 {
            items_json.push(',');
        }
        let name = if i == 50 { "item_phase_boots".to_string() } else { format!("item_synthetic_{i}") };
        items_json.push_str(&format!(
            r#"{{"id":{i},"name":"{name}","name_loc":"Item {i}","name_english_loc":"Item {i}","neutral_item_tier":-1,"is_pregame_suggested":false,"is_earlygame_suggested":false,"is_lategame_suggested":true,"recipes":[],"is_innate":false}}"#
        ));
    }
    items_json.push_str(r#"]}}}"#);
    assert!(items_json.len() > 130_000);

    // Feed a matching 128-hero herolist (~17 KB).
    let mut heroes_json = String::with_capacity(20_000);
    heroes_json.push_str(r#"{"result":{"data":{"heroes":["#);
    for i in 1..=128 {
        if i > 1 {
            heroes_json.push(',');
        }
        let name = if i == 74 { "npc_dota_hero_invoker".to_string() } else { format!("npc_dota_hero_synth_{i}") };
        heroes_json.push_str(&format!(
            r#"{{"id":{i},"name":"{name}","name_loc":"Hero {i}","name_english_loc":"Hero {i}","primary_attr":1,"complexity":2}}"#
        ));
    }
    heroes_json.push_str(r#"]}}}"#);

    let init_reqs = std::mem::take(&mut *http_reqs.lock().unwrap());
    for (req_id, url) in init_reqs {
        let body = if url.contains("herolist") {
            &heroes_json
        } else if url.contains("itemlist") {
            &items_json
        } else {
            continue;
        };
        inst.on_event(&HostEvent::HttpResponse {
            req_id,
            status: 200,
            body_b64: Some(base64::engine::general_purpose::STANDARD.encode(body)),
            error: None,
        })
        .expect("list response must fit within fuel_per_call");
    }

    // Feed a snapshot containing Invoker and Phase Boots so detail fetches fire.
    let snap = r#"{
        "mode": "player_pov",
        "active_hero": {
            "name": "npc_dota_hero_invoker",
            "level": 18,
            "abilities": [
                { "name": "invoker_quas", "level": 4, "passive": false, "ultimate": false }
            ],
            "inventory": [
                { "name": "item_phase_boots" },
                null, null, null, null, null
            ],
            "backpack": [null, null, null]
        },
        "top_bar": []
    }"#;
    inst.on_event(&HostEvent::SidebandMessage {
        from_uid: 101,
        stream_id: "101_screen".into(),
        seq: 1,
        is_snapshot: true,
        body_b64: base64::engine::general_purpose::STANDARD.encode(snap),
    })
    .expect("sideband");

    let detail_reqs = std::mem::take(&mut *http_reqs.lock().unwrap());
    assert!(detail_reqs.iter().any(|(_, u)| u.contains("herodata") && u.contains("hero_id=74")));
    assert!(detail_reqs.iter().any(|(_, u)| u.contains("itemdata") && u.contains("item_id=50")));

    // Build a large 14-ability (~65 KB) herodata payload with unused bio/lore fields.
    let pad = "Lore text filling Valve payload size budget. ".repeat(60);
    let mut inv_json = format!(
        r#"{{"result":{{"data":{{"heroes":[{{"id":74,"name":"npc_dota_hero_invoker","name_loc":"Invoker","bio_loc":"{pad}","primary_attr":2,"abilities":["#,
    );
    for i in 0..14 {
        if i > 0 {
            inv_json.push(',');
        }
        let ab_name = if i == 0 { "invoker_quas".to_string() } else { format!("invoker_spell_{i}") };
        inv_json.push_str(&format!(
            r#"{{"name":"{ab_name}","name_loc":"Quas","desc_loc":"Manipulates ice energy.","lore_loc":"{pad}","behavior":"4","cooldowns":[0],"mana_costs":[0],"special_values":[{{"name":"strength_bonus","heading_loc":"BONUS STRENGTH:","values_float":[2,4,6,8]}}]}}"#
        ));
    }
    inv_json.push_str(r#"],"talents":[]}]}}}"#);
    assert!(inv_json.len() > 35_000);

    let phase_json = r#"{"result":{"data":{"items":[{"id":50,"name":"item_phase_boots","name_loc":"Phase Boots","item_cost":1450,"behavior":"4196356","desc_loc":"<h1>Active: Phase</h1>Gives %phase_movement_speed%%% speed.","cooldowns":[8],"special_values":[{"name":"bonus_damage","heading_loc":"+$damage","values_float":[15]},{"name":"phase_movement_speed","heading_loc":"","values_float":[20]}]}]}}}"#;

    for (req_id, url) in detail_reqs {
        let body = if url.contains("herodata") {
            &inv_json
        } else if url.contains("itemdata") {
            phase_json
        } else {
            continue;
        };
        inst.on_event(&HostEvent::HttpResponse {
            req_id,
            status: 200,
            body_b64: Some(base64::engine::general_purpose::STANDARD.encode(body)),
            error: None,
        })
        .expect("detail response must fit within fuel_per_call");
    }

    let ab = inst.on_hover("ability:0").expect("hover ab").expect("ab card");
    assert_eq!(ab.title, "Quas");
    let it = inst.on_hover("item:slot0").expect("hover item").expect("item card");
    assert_eq!(it.title, "Phase Boots");
    let body_dbg = format!("{:?}", it.body);
    assert!(
        body_dbg.contains("Attack Damage") && body_dbg.contains("\"15\""),
        "expected localized Attack Damage + 15 stat in {body_dbg}"
    );

    inst.shutdown();
}
