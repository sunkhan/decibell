//! Valve `www.dota2.com/datafeed/` JSON parser, cache model, and name formatting.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const DB_STORAGE_KEY: &str = "dota2_db_v1.json";
pub const DB_TTL_MS: i64 = 86_400_000; // 24 hours

pub const URL_HEROLIST: &str = "https://www.dota2.com/datafeed/herolist?language=english";
pub const URL_ITEMLIST: &str = "https://www.dota2.com/datafeed/itemlist?language=english";

pub fn url_herodata(hero_id: u32) -> String {
    format!("https://www.dota2.com/datafeed/herodata?language=english&hero_id={hero_id}")
}

pub fn url_itemdata(item_id: u32) -> String {
    format!("https://www.dota2.com/datafeed/itemdata?language=english&item_id={item_id}")
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FacetInfo {
    pub facet_id: u32,
    pub name: String,
    pub title: String,
    pub description: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct AbilityAttribute {
    pub key: String,
    pub header: String,
    pub values: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct AbilityInfo {
    pub name: String,
    pub name_loc: String,
    pub desc_loc: String,
    #[serde(default)]
    pub lore_loc: String,
    #[serde(default)]
    pub shard_loc: String,
    #[serde(default)]
    pub scepter_loc: String,
    #[serde(default)]
    pub damage_type: Option<String>,
    #[serde(default)]
    pub bkb_pierce: Option<String>,
    #[serde(default)]
    pub cooldowns: Vec<f32>,
    #[serde(default)]
    pub mana_costs: Vec<f32>,
    #[serde(default)]
    pub attributes: Vec<AbilityAttribute>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct HeroInfo {
    pub id: u32,
    pub name: String,
    pub name_loc: String,
    pub primary_attr: String,
    #[serde(default)]
    pub facets: Vec<FacetInfo>,
    #[serde(default)]
    pub innate_name: Option<String>,
    #[serde(default)]
    pub abilities: BTreeMap<String, AbilityInfo>,
    #[serde(default)]
    pub talents: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ItemInfo {
    pub id: u32,
    pub name: String,
    pub name_loc: String,
    pub desc_loc: String,
    #[serde(default)]
    pub lore_loc: String,
    #[serde(default)]
    pub cost: u32,
    #[serde(default)]
    pub cooldowns: Vec<f32>,
    #[serde(default)]
    pub mana_costs: Vec<f32>,
    #[serde(default)]
    pub attributes: Vec<AbilityAttribute>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct GameDatabase {
    pub updated_at_ms: i64,
    #[serde(default)]
    pub hero_ids: BTreeMap<String, u32>,
    #[serde(default)]
    pub item_ids: BTreeMap<String, u32>,
    #[serde(default)]
    pub heroes: BTreeMap<String, HeroInfo>,
    #[serde(default)]
    pub items: BTreeMap<String, ItemInfo>,
}

impl GameDatabase {
    pub fn is_stale(&self, now_ms: i64) -> bool {
        self.updated_at_ms <= 0 || now_ms.saturating_sub(self.updated_at_ms) > DB_TTL_MS
    }

    pub fn hero(&self, internal_name: &str) -> Option<&HeroInfo> {
        self.heroes.get(internal_name)
    }

    pub fn ability(&self, hero_name: &str, ability_name: &str) -> Option<&AbilityInfo> {
        self.heroes
            .get(hero_name)
            .and_then(|h| h.abilities.get(ability_name))
    }

    pub fn item(&self, internal_name: &str) -> Option<&ItemInfo> {
        self.items.get(internal_name)
    }
}

/// Converts an internal Valve identifier into a clean readable fallback name.
pub fn humanize_internal_name(internal: &str) -> String {
    let stripped = internal
        .strip_prefix("npc_dota_hero_")
        .or_else(|| internal.strip_prefix("item_"))
        .unwrap_or(internal);
    stripped
        .split('_')
        .filter(|s| !s.is_empty())
        .map(|part| {
            let mut chars = part.chars();
            match chars.next() {
                Some(first) => format!("{}{}", first.to_ascii_uppercase(), chars.as_str()),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Replaces `%key%` placeholders using attribute values and strips basic HTML tags.
pub fn strip_html_and_expand(template: &str, attributes: &[AbilityAttribute]) -> String {
    let mut text = template.to_string();
    for attr in attributes {
        let token = format!("%{}%", attr.key);
        if text.contains(&token) && !attr.values.is_empty() {
            let replacement = attr.values.join(" / ");
            text = text.replace(&token, &replacement);
        }
    }
    text = text
        .replace("<br>", "\n")
        .replace("<br/>", "\n")
        .replace("<br />", "\n")
        .replace("%%", "%");

    // Strip simple `<...>` HTML tags.
    let mut out = String::with_capacity(text.len());
    let mut in_tag = false;
    for ch in text.chars() {
        match ch {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    out.trim().to_string()
}

fn primary_attr_label(raw: Option<u64>) -> String {
    match raw {
        Some(0) => "Strength",
        Some(1) => "Agility",
        Some(2) => "Intelligence",
        Some(3) => "Universal",
        _ => "Hero",
    }
    .to_string()
}

fn parse_float_array(val: Option<&Value>) -> Vec<f32> {
    val.and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|x| x.as_f64().map(|f| f as f32))
                .collect()
        })
        .unwrap_or_default()
}

fn parse_attributes(val: Option<&Value>) -> Vec<AbilityAttribute> {
    let Some(arr) = val.and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    arr.iter()
        .filter_map(|item| {
            let key = item.get("key").or_else(|| item.get("name"))?.as_str()?.to_string();
            let header = item
                .get("header")
                .or_else(|| item.get("heading_loc"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .trim_end_matches(':')
                .to_string();
            let values = if let Some(arr_vals) = item.get("values_float").and_then(|v| v.as_array()) {
                arr_vals
                    .iter()
                    .filter_map(|v| v.as_f64().map(format_num))
                    .collect()
            } else if let Some(s) = item.get("value").and_then(|v| v.as_str()) {
                s.split('/')
                    .map(|p| p.trim().to_string())
                    .filter(|p| !p.is_empty())
                    .collect()
            } else {
                Vec::new()
            };
            Some(AbilityAttribute { key, header, values })
        })
        .collect()
}

fn format_num(v: f64) -> String {
    if (v.fract()).abs() < 1e-4 {
        format!("{}", v.round() as i64)
    } else {
        format!("{v:.1}")
    }
}

fn parse_ability(val: &Value) -> Option<AbilityInfo> {
    let name = val.get("name")?.as_str()?.to_string();
    let name_loc = val
        .get("name_loc")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(String::from)
        .unwrap_or_else(|| humanize_internal_name(&name));
    let attributes = parse_attributes(
        val.get("attributes")
            .or_else(|| val.get("special_values")),
    );
    let desc_raw = val.get("desc_loc").and_then(|v| v.as_str()).unwrap_or("");
    let shard_raw = val.get("shard_loc").and_then(|v| v.as_str()).unwrap_or("");
    let scepter_raw = val.get("scepter_loc").and_then(|v| v.as_str()).unwrap_or("");
    let lore_raw = val.get("lore_loc").and_then(|v| v.as_str()).unwrap_or("");
    let damage_type = val
        .get("damage")
        .and_then(|v| v.as_u64().or_else(|| v.as_str().and_then(|s| s.parse().ok())))
        .and_then(|d| match d {
            1 => Some("Physical".into()),
            2 => Some("Magical".into()),
            4 => Some("Pure".into()),
            _ => None,
        });
    let bkb_pierce = val
        .get("immunity")
        .and_then(|v| v.as_u64().or_else(|| v.as_str().and_then(|s| s.parse().ok())))
        .and_then(|i| match i {
            3 => Some("Yes".into()),
            4 => Some("No".into()),
            _ => None,
        });

    Some(AbilityInfo {
        name,
        name_loc,
        desc_loc: strip_html_and_expand(desc_raw, &attributes),
        lore_loc: strip_html_and_expand(lore_raw, &attributes),
        shard_loc: strip_html_and_expand(shard_raw, &attributes),
        scepter_loc: strip_html_and_expand(scepter_raw, &attributes),
        damage_type,
        bkb_pierce,
        cooldowns: parse_float_array(val.get("cooldowns")),
        mana_costs: parse_float_array(val.get("mana_costs")),
        attributes,
    })
}

pub fn parse_herolist(raw: &str) -> BTreeMap<String, u32> {
    let mut map = BTreeMap::new();
    let Ok(root) = serde_json::from_str::<Value>(raw) else {
        return map;
    };
    let arr = root
        .pointer("/result/data/heroes")
        .or_else(|| root.pointer("/result/heroes"))
        .and_then(|v| v.as_array());
    if let Some(heroes) = arr {
        for h in heroes {
            if let (Some(name), Some(id)) = (
                h.get("name").and_then(|v| v.as_str()),
                h.get("id").and_then(|v| v.as_u64()),
            ) {
                map.insert(name.to_string(), id as u32);
            }
        }
    }
    map
}

pub fn parse_itemlist(raw: &str) -> BTreeMap<String, u32> {
    let mut map = BTreeMap::new();
    let Ok(root) = serde_json::from_str::<Value>(raw) else {
        return map;
    };
    let arr = root
        .pointer("/result/data/itemabilities")
        .or_else(|| root.pointer("/result/items"))
        .and_then(|v| v.as_array());
    if let Some(items) = arr {
        for it in items {
            if let (Some(name), Some(id)) = (
                it.get("name").and_then(|v| v.as_str()),
                it.get("id").and_then(|v| v.as_u64()),
            ) {
                map.insert(name.to_string(), id as u32);
            }
        }
    }
    map
}

pub fn parse_herodata(raw: &str) -> Option<HeroInfo> {
    let root: Value = serde_json::from_str(raw).ok()?;
    let h = root
        .pointer("/result/data/heroes/0")
        .or_else(|| root.get("result"))?;
    let name = h.get("name")?.as_str()?.to_string();
    let id = h
        .get("id")
        .or_else(|| h.get("hero_id"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0) as u32;
    let name_loc = h
        .get("name_loc")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(String::from)
        .unwrap_or_else(|| humanize_internal_name(&name));
    let primary_attr = primary_attr_label(h.get("primary_attr").and_then(|v| v.as_u64()));

    let mut facets = Vec::new();
    if let Some(arr) = h.get("facets").and_then(|v| v.as_array()) {
        for (idx, f) in arr.iter().enumerate() {
            let facet_id = f
                .get("facet_id")
                .and_then(|v| v.as_u64())
                .map(|v| v as u32)
                .unwrap_or(idx as u32);
            let fname = f.get("name").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let title = f
                .get("title_loc")
                .or_else(|| f.get("title"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let desc = f
                .get("desc_loc")
                .or_else(|| f.get("description"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            facets.push(FacetInfo {
                facet_id,
                name: fname.clone(),
                title: if title.is_empty() { humanize_internal_name(&fname) } else { title },
                description: strip_html_and_expand(desc, &[]),
            });
        }
    }

    let mut abilities = BTreeMap::new();
    let mut innate_name = None;
    if let Some(arr) = h.get("abilities").and_then(|v| v.as_array()) {
        for ab_val in arr {
            if let Some(ab) = parse_ability(ab_val) {
                if ab_val
                    .get("ability_is_innate")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false)
                {
                    innate_name = Some(ab.name.clone());
                }
                abilities.insert(ab.name.clone(), ab);
            }
        }
    }

    let talents = h
        .get("talents")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|t| {
                    t.get("name_loc")
                        .and_then(|v| v.as_str())
                        .map(|s| strip_html_and_expand(s, &[]))
                })
                .collect()
        })
        .unwrap_or_default();

    Some(HeroInfo {
        id,
        name,
        name_loc,
        primary_attr,
        facets,
        innate_name,
        abilities,
        talents,
    })
}

pub fn parse_itemdata(raw: &str) -> Option<ItemInfo> {
    let root: Value = serde_json::from_str(raw).ok()?;
    let it = root
        .pointer("/result/data/items/0")
        .or_else(|| root.pointer("/result/data/itemabilities/0"))
        .or_else(|| root.get("result"))?;
    let name = it.get("name")?.as_str()?.to_string();
    let id = it
        .get("id")
        .or_else(|| it.get("item_id"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0) as u32;
    let name_loc = it
        .get("name_loc")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(String::from)
        .unwrap_or_else(|| humanize_internal_name(&name));
    let cost = it
        .get("item_cost")
        .or_else(|| it.get("cost"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0) as u32;
    let attributes = parse_attributes(
        it.get("attributes")
            .or_else(|| it.get("special_values")),
    );
    let desc_raw = it.get("desc_loc").and_then(|v| v.as_str()).unwrap_or("");
    let lore_raw = it.get("lore_loc").and_then(|v| v.as_str()).unwrap_or("");
    let cooldowns = parse_float_array(it.get("cooldowns"));
    let mana_costs = parse_float_array(it.get("mana_costs"));

    Some(ItemInfo {
        id,
        name,
        name_loc,
        desc_loc: strip_html_and_expand(desc_raw, &attributes),
        lore_loc: strip_html_and_expand(lore_raw, &attributes),
        cost,
        cooldowns,
        mana_costs,
        attributes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_herodata_facets_expansion_and_html_strip() {
        let raw = r#"{
            "result": {
                "data": {
                    "heroes": [{
                        "id": 8,
                        "name": "npc_dota_hero_juggernaut",
                        "name_loc": "Juggernaut",
                        "primary_attr": 1,
                        "facets": [
                            { "facet_id": 1, "name": "juggernaut_bladestorm", "title_loc": "Bladestorm", "desc_loc": "Blade Fury deals <b>critical</b> damage." }
                        ],
                        "abilities": [
                            {
                                "name": "juggernaut_blade_fury",
                                "name_loc": "Blade Fury",
                                "desc_loc": "Deals %damage% DPS.<br>Immune to magic.",
                                "shard_loc": "Increases radius and movement speed.",
                                "scepter_loc": "",
                                "damage": 2,
                                "immunity": 4,
                                "cooldowns": [42, 34, 26, 18],
                                "mana_costs": [120, 110, 100, 90],
                                "attributes": [
                                    { "key": "damage", "header": "DAMAGE:", "value": "90 / 120 / 150 / 180" }
                                ]
                            },
                            {
                                "name": "juggernaut_duelist",
                                "name_loc": "Duelist",
                                "ability_is_innate": true,
                                "desc_loc": "Bonus damage vs units facing Juggernaut."
                            }
                        ],
                        "talents": [
                            { "name_loc": "+5 All Stats" },
                            { "name_loc": "+15% Blade Dance Crit" }
                        ]
                    }]
                }
            }
        }"#;
        let hero = parse_herodata(raw).expect("herodata");
        assert_eq!(hero.name_loc, "Juggernaut");
        assert_eq!(hero.primary_attr, "Agility");
        assert_eq!(hero.innate_name.as_deref(), Some("juggernaut_duelist"));
        assert_eq!(hero.facets[0].title, "Bladestorm");
        let bf = hero.abilities.get("juggernaut_blade_fury").unwrap();
        assert_eq!(bf.desc_loc, "Deals 90 / 120 / 150 / 180 DPS.\nImmune to magic.");
        assert_eq!(bf.damage_type.as_deref(), Some("Magical"));
        assert_eq!(bf.bkb_pierce.as_deref(), Some("No"));
        assert!(!bf.shard_loc.is_empty());
    }

    #[test]
    fn parses_herolist_itemlist_and_itemdata() {
        let hl = parse_herolist(r#"{"result":{"data":{"heroes":[{"id":8,"name":"npc_dota_hero_juggernaut"}]}}}"#);
        assert_eq!(hl.get("npc_dota_hero_juggernaut"), Some(&8));
        let il = parse_itemlist(r#"{"result":{"data":{"itemabilities":[{"id":1,"name":"item_blink"}]}}}"#);
        assert_eq!(il.get("item_blink"), Some(&1));
        let it = parse_itemdata(r#"{"result":{"name":"item_blink","name_loc":"Blink Dagger","cost":2250,"desc_loc":"Teleport to a target point.","cooldowns":[15]}}"#).unwrap();
        assert_eq!(it.name_loc, "Blink Dagger");
        assert_eq!(it.cost, 2250);
        let it2 = parse_itemdata(r#"{"result":{"data":{"itemabilities":[{"id":116,"name":"item_black_king_bar","name_loc":"Black King Bar","item_cost":4050,"desc_loc":"Grants Debuff Immunity.","cooldowns":[95]}]}}}"#).unwrap();
        assert_eq!(it2.name, "item_black_king_bar");
        assert_eq!(it2.name_loc, "Black King Bar");
        assert_eq!(it2.cost, 4050);
    }

    #[test]
    fn humanizes_internal_names() {
        assert_eq!(humanize_internal_name("npc_dota_hero_juggernaut"), "Juggernaut");
        assert_eq!(humanize_internal_name("item_black_king_bar"), "Black King Bar");
        assert_eq!(humanize_internal_name("juggernaut_blade_fury"), "Juggernaut Blade Fury");
    }
}
