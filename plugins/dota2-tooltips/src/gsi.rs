//! Valve Dota 2 Game State Integration (GSI) parser and config generator.
//!
//! Supports both:
//! - **Player POV**: Valve exposes only the streamer's own hero (`hero`, `abilities`, `items`).
//! - **Spectator mode**: Valve exposes `allplayers` / `team2` (Radiant) & `team3` (Dire) maps.
//!
//! Volatile fields (HP, mana, gold, game clock) are intentionally omitted from
//! [`LiveMatchState`] so `PartialEq` deduplicates redundant updates and keeps
//! sideband traffic near zero.

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const STEAM_APP_ID_DOTA2: u32 = 570;
pub const GSI_CONFIG_PATH: &str =
    "game/dota/cfg/gamestate_integration/gamestate_integration_decibell.cfg";
pub const DEFAULT_INGEST_PORT: u16 = 41970;

pub fn render_gsi_cfg(port: u16) -> String {
    format!(
        r#""Decibell Dota 2 Tooltips"
{{
    "uri"        "http://127.0.0.1:{port}/ingest/org.decibell.dota2-tooltips"
    "timeout"    "5.0"
    "buffer"     "0.1"
    "throttle"   "0.1"
    "heartbeat"  "10.0"
    "data"
    {{
        "provider"    "1"
        "map"         "1"
        "player"      "1"
        "hero"        "1"
        "abilities"   "1"
        "items"       "1"
        "draft"       "1"
        "allplayers"  "1"
    }}
}}
"#
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MatchMode {
    PlayerPov,
    Spectator,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Team {
    Radiant,
    Dire,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AbilityLive {
    pub name: String,
    pub level: u8,
    #[serde(default)]
    pub passive: bool,
    #[serde(default)]
    pub ultimate: bool,
    #[serde(default)]
    pub charges: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ItemLive {
    pub name: String,
    #[serde(default)]
    pub charges: Option<u32>,
    #[serde(default)]
    pub item_level: Option<u8>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeroLiveState {
    pub name: String,
    pub level: u8,
    #[serde(default)]
    pub facet_id: Option<u32>,
    #[serde(default)]
    pub has_scepter: bool,
    #[serde(default)]
    pub has_shard: bool,
    /// Bitmask for `talent_1` (bit 0) through `talent_8` (bit 7).
    #[serde(default)]
    pub talents_mask: u8,
    #[serde(default)]
    pub abilities: Vec<AbilityLive>,
    #[serde(default)]
    pub inventory: [Option<ItemLive>; 6],
    #[serde(default)]
    pub backpack: [Option<ItemLive>; 3],
    #[serde(default)]
    pub teleport: Option<ItemLive>,
    #[serde(default)]
    pub neutral: Option<ItemLive>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpectatorPlayer {
    pub team: Team,
    pub slot: u8,
    pub player_name: String,
    #[serde(default)]
    pub selected: bool,
    #[serde(default = "default_true")]
    pub alive: bool,
    pub hero: HeroLiveState,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LiveMatchState {
    pub mode: MatchMode,
    pub active_hero: HeroLiveState,
    #[serde(default)]
    pub top_bar: Vec<SpectatorPlayer>,
}

fn is_valid_name(s: &str) -> bool {
    !s.is_empty() && s != "empty" && s != "generic_hidden"
}

fn parse_item(val: &Value) -> Option<ItemLive> {
    let name = val.get("name")?.as_str()?;
    if !is_valid_name(name) {
        return None;
    }
    let charges = val
        .get("charges")
        .and_then(|v| v.as_u64())
        .filter(|&c| c > 0)
        .map(|c| c as u32);
    let item_level = val
        .get("item_level")
        .and_then(|v| v.as_u64())
        .filter(|&l| l > 0)
        .map(|l| l.min(255) as u8);
    Some(ItemLive {
        name: name.to_string(),
        charges,
        item_level,
    })
}

fn parse_talents_mask(hero: &Value) -> u8 {
    let mut mask = 0u8;
    for i in 1..=8u8 {
        let key = format!("talent_{i}");
        if hero
            .get(&key)
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
        {
            mask |= 1 << (i - 1);
        }
    }
    mask
}

fn is_non_hud_ability(name: &str) -> bool {
    name.starts_with("special_bonus_")
        || name.starts_with("plus_")
        || name.starts_with("seasonal_")
        || matches!(
            name,
            "generic_hidden"
                | "ability_capture"
                | "ability_lamp_use"
                | "ability_pluck_famango"
                | "twin_gate_portal_warp"
                | "high_five"
                | "guild_banner"
        )
}

fn parse_abilities(val: Option<&Value>) -> Vec<AbilityLive> {
    let Some(obj) = val.and_then(|v| v.as_object()) else {
        return Vec::new();
    };
    let mut entries: Vec<(usize, AbilityLive)> = Vec::new();
    for (key, ab) in obj {
        let Some(idx_str) = key.strip_prefix("ability") else {
            continue;
        };
        let Ok(idx) = idx_str.parse::<usize>() else {
            continue;
        };
        let Some(name) = ab.get("name").and_then(|v| v.as_str()) else {
            continue;
        };
        if !is_valid_name(name) || is_non_hud_ability(name) {
            continue;
        }
        let level = ab.get("level").and_then(|v| v.as_u64()).unwrap_or(0).min(255) as u8;
        let passive = ab.get("passive").and_then(|v| v.as_bool()).unwrap_or(false);
        let ultimate = ab.get("ultimate").and_then(|v| v.as_bool()).unwrap_or(false);
        let charges = ab
            .get("charges")
            .and_then(|v| v.as_u64())
            .filter(|&c| c > 0)
            .map(|c| c as u32);
        entries.push((
            idx,
            AbilityLive {
                name: name.to_string(),
                level,
                passive,
                ultimate,
                charges,
            },
        ));
    }
    entries.sort_by_key(|(idx, _)| *idx);
    entries.into_iter().map(|(_, ab)| ab).collect()
}

fn parse_items_into(hero: &mut HeroLiveState, val: Option<&Value>) {
    let Some(obj) = val.and_then(|v| v.as_object()) else {
        return;
    };
    for i in 0..6 {
        let key = format!("slot{i}");
        hero.inventory[i] = obj.get(&key).and_then(parse_item);
    }
    for i in 0..3 {
        let key = format!("slot{}", i + 6);
        hero.backpack[i] = obj.get(&key).and_then(parse_item);
    }
    hero.teleport = obj.get("teleport0").and_then(parse_item);
    hero.neutral = obj.get("neutral0").and_then(parse_item);
}

fn parse_hero(hero_val: &Value, abilities_val: Option<&Value>, items_val: Option<&Value>) -> Option<HeroLiveState> {
    let name = hero_val.get("name")?.as_str()?;
    if !is_valid_name(name) {
        return None;
    }
    let level = hero_val
        .get("level")
        .and_then(|v| v.as_u64())
        .unwrap_or(1)
        .min(30) as u8;
    let facet_id = hero_val
        .get("facet")
        .and_then(|v| v.as_u64())
        .map(|f| f as u32);
    let has_scepter = hero_val
        .get("aghanims_scepter")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let has_shard = hero_val
        .get("aghanims_shard")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let talents_mask = parse_talents_mask(hero_val);
    let mut hero = HeroLiveState {
        name: name.to_string(),
        level,
        facet_id,
        has_scepter,
        has_shard,
        talents_mask,
        abilities: parse_abilities(abilities_val),
        ..Default::default()
    };
    parse_items_into(&mut hero, items_val);
    Some(hero)
}

fn parse_team_players(
    root: &Value,
    team_key: &str,
    team: Team,
    out: &mut Vec<SpectatorPlayer>,
) {
    let Some(heroes_team) = root.get("hero").and_then(|h| h.get(team_key)).and_then(|v| v.as_object()) else {
        return;
    };
    let players_team = root.get("player").and_then(|p| p.get(team_key)).and_then(|v| v.as_object());
    let abilities_team = root.get("abilities").and_then(|a| a.get(team_key)).and_then(|v| v.as_object());
    let items_team = root.get("items").and_then(|i| i.get(team_key)).and_then(|v| v.as_object());

    let mut keys: Vec<&String> = heroes_team.keys().collect();
    keys.sort_by_key(|k| {
        k.strip_prefix("player")
            .and_then(|s| s.parse::<usize>().ok())
            .unwrap_or(99)
    });

    for (slot_idx, player_key) in keys.into_iter().take(5).enumerate() {
        let Some(h_val) = heroes_team.get(player_key) else {
            continue;
        };
        let ab_val = abilities_team.and_then(|m| m.get(player_key));
        let it_val = items_team.and_then(|m| m.get(player_key));
        let Some(hero) = parse_hero(h_val, ab_val, it_val) else {
            continue;
        };
        let p_val = players_team.and_then(|m| m.get(player_key));
        let player_name = p_val
            .and_then(|p| p.get("name"))
            .and_then(|n| n.as_str())
            .unwrap_or("")
            .to_string();
        let selected = h_val
            .get("selected_unit")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let alive = h_val
            .get("alive")
            .and_then(|v| v.as_bool())
            .unwrap_or(true);

        out.push(SpectatorPlayer {
            team,
            slot: slot_idx as u8,
            player_name,
            selected,
            alive,
            hero,
        });
    }
}

/// Parses a raw Valve Dota 2 GSI JSON payload into a compact [`LiveMatchState`].
/// Returns `None` if no valid hero is active (e.g. main menu / loading screen).
pub fn parse_gsi_json(raw: &str) -> Option<LiveMatchState> {
    let root: Value = serde_json::from_str(raw).ok()?;

    // Player POV: top-level `hero.name` is present.
    if let Some(hero_val) = root.get("hero") {
        if hero_val.get("name").and_then(|v| v.as_str()).is_some() {
            let hero = parse_hero(hero_val, root.get("abilities"), root.get("items"))?;
            return Some(LiveMatchState {
                mode: MatchMode::PlayerPov,
                active_hero: hero,
                top_bar: Vec::new(),
            });
        }
    }

    // Spectator mode: `hero.team2` / `hero.team3`.
    let mut top_bar = Vec::with_capacity(10);
    parse_team_players(&root, "team2", Team::Radiant, &mut top_bar);
    parse_team_players(&root, "team3", Team::Dire, &mut top_bar);

    if top_bar.is_empty() {
        return None;
    }

    let active_hero = top_bar
        .iter()
        .find(|p| p.selected)
        .or_else(|| top_bar.first())
        .map(|p| p.hero.clone())?;

    Some(LiveMatchState {
        mode: MatchMode::Spectator,
        active_hero,
        top_bar,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    pub const PLAYER_POV_FIXTURE: &str = r#"{
        "provider": { "name": "Dota 2", "appid": 570 },
        "map": { "clock_time": 612, "game_state": "DOTA_GAMERULES_STATE_GAME_IN_PROGRESS" },
        "hero": {
            "name": "npc_dota_hero_juggernaut",
            "level": 12,
            "health": 1320,
            "max_health": 1500,
            "facet": 1,
            "aghanims_scepter": false,
            "aghanims_shard": true,
            "talent_1": true,
            "talent_2": false,
            "talent_3": false,
            "talent_4": false
        },
        "abilities": {
            "ability0": { "name": "juggernaut_blade_fury", "level": 4, "passive": false, "ultimate": false },
            "ability1": { "name": "juggernaut_healing_ward", "level": 2, "passive": false, "ultimate": false },
            "ability2": { "name": "juggernaut_blade_dance", "level": 4, "passive": true, "ultimate": false },
            "ability3": { "name": "juggernaut_omni_slash", "level": 2, "passive": false, "ultimate": true },
            "ability4": { "name": "special_bonus_all_stats_5", "level": 1 }
        },
        "items": {
            "slot0": { "name": "item_phase_boots" },
            "slot1": { "name": "item_maelstrom" },
            "slot2": { "name": "item_magic_wand", "charges": 14 },
            "slot3": { "name": "empty" },
            "slot4": { "name": "empty" },
            "slot5": { "name": "empty" },
            "slot6": { "name": "item_tango", "charges": 2 },
            "slot7": { "name": "empty" },
            "slot8": { "name": "empty" },
            "teleport0": { "name": "item_tpscroll", "charges": 3 },
            "neutral0": { "name": "item_broom_handle", "item_level": 1 }
        }
    }"#;

    #[test]
    fn parses_player_pov_and_deduplicates_volatile_fields() {
        let s1 = parse_gsi_json(PLAYER_POV_FIXTURE).expect("player pov");
        assert_eq!(s1.mode, MatchMode::PlayerPov);
        assert_eq!(s1.active_hero.name, "npc_dota_hero_juggernaut");
        assert_eq!(s1.active_hero.level, 12);
        assert_eq!(s1.active_hero.facet_id, Some(1));
        assert!(s1.active_hero.has_shard);
        assert!(!s1.active_hero.has_scepter);
        assert_eq!(s1.active_hero.talents_mask, 0b0000_0001);
        assert_eq!(s1.active_hero.abilities.len(), 4);
        assert_eq!(s1.active_hero.inventory[2].as_ref().unwrap().charges, Some(14));
        assert_eq!(s1.active_hero.backpack[0].as_ref().unwrap().name, "item_tango");
        assert_eq!(s1.active_hero.teleport.as_ref().unwrap().name, "item_tpscroll");
        assert_eq!(s1.active_hero.neutral.as_ref().unwrap().name, "item_broom_handle");

        // Changing HP and clock_time must produce an identical LiveMatchState.
        let modified = PLAYER_POV_FIXTURE
            .replace("1320", "900")
            .replace("612", "650");
        let s2 = parse_gsi_json(&modified).unwrap();
        assert_eq!(s1, s2);
    }

    #[test]
    fn parses_spectator_ten_player_match_and_selected_hero() {
        let raw = r#"{
            "player": {
                "team2": {
                    "player0": { "name": "Miracle" },
                    "player1": { "name": "GH" }
                },
                "team3": {
                    "player5": { "name": "Topson" }
                }
            },
            "hero": {
                "team2": {
                    "player0": { "name": "npc_dota_hero_invoker", "level": 18, "alive": true, "selected_unit": true, "aghanims_scepter": true },
                    "player1": { "name": "npc_dota_hero_earthshaker", "level": 11, "alive": false }
                },
                "team3": {
                    "player5": { "name": "npc_dota_hero_pugna", "level": 15, "alive": true }
                }
            },
            "abilities": {
                "team2": {
                    "player0": {
                        "ability0": { "name": "invoker_quas", "level": 4 },
                        "ability1": { "name": "invoker_wex", "level": 4 },
                        "ability2": { "name": "invoker_exort", "level": 6 },
                        "ability3": { "name": "invoker_empty1", "level": 0 },
                        "ability4": { "name": "invoker_empty2", "level": 0 },
                        "ability5": { "name": "invoker_invoke", "level": 1, "ultimate": true }
                    }
                }
            },
            "items": {
                "team3": {
                    "player5": { "slot0": { "name": "item_aether_lens" } }
                }
            }
        }"#;
        let state = parse_gsi_json(raw).expect("spectator");
        assert_eq!(state.mode, MatchMode::Spectator);
        assert_eq!(state.top_bar.len(), 3);
        assert_eq!(state.active_hero.name, "npc_dota_hero_invoker");
        assert_eq!(state.active_hero.abilities.len(), 6);
        assert!(state.active_hero.has_scepter);
        assert_eq!(state.top_bar[2].team, Team::Dire);
        assert_eq!(state.top_bar[2].player_name, "Topson");
        assert_eq!(state.top_bar[2].hero.inventory[0].as_ref().unwrap().name, "item_aether_lens");
    }

    #[test]
    fn renders_gsi_config_for_configured_port() {
        let cfg = render_gsi_cfg(41970);
        assert!(cfg.contains("http://127.0.0.1:41970/ingest/org.decibell.dota2-tooltips"));
        assert!(cfg.contains("\"allplayers\""));
    }

    #[test]
    fn filters_non_hud_utility_abilities() {
        let raw = r#"{
            "hero": { "name": "npc_dota_hero_axe", "level": 1 },
            "abilities": {
                "ability0": { "name": "axe_berserkers_call", "level": 1 },
                "ability1": { "name": "axe_battle_hunger", "level": 0 },
                "ability2": { "name": "axe_counter_helix", "level": 0 },
                "ability3": { "name": "axe_culling_blade", "level": 0, "ultimate": true },
                "ability4": { "name": "plus_high_five", "level": 1 },
                "ability5": { "name": "plus_guild_banner", "level": 1 },
                "ability6": { "name": "seasonal_festive_firework", "level": 1 },
                "ability7": { "name": "generic_hidden", "level": 0 },
                "ability8": { "name": "special_bonus_unique_axe", "level": 0 }
            }
        }"#;
        let state = parse_gsi_json(raw).expect("axe");
        let names: Vec<&str> = state
            .active_hero
            .abilities
            .iter()
            .map(|a| a.name.as_str())
            .collect();
        assert_eq!(
            names,
            vec![
                "axe_berserkers_call",
                "axe_battle_hunger",
                "axe_counter_helix",
                "axe_culling_blade",
            ]
        );
    }
}
