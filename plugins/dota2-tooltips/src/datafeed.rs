//! Valve `www.dota2.com/datafeed/` JSON parser, per-entity cache model, and
//! localization formatting.
//!
//! Uses typed minimal `serde::Deserialize` structs instead of `serde_json::Value`
//! so parsing Valve's full 141 KB `itemlist` and 65 KB `herodata` payloads runs
//! fast and well within the `wasmi` fuel limit.

use std::collections::{BTreeMap, HashMap};

use serde::{Deserialize, Deserializer, Serialize};

pub const HERO_IDS_KEY: &str = "hero_ids_v3.json";
pub const ITEM_IDS_KEY: &str = "item_ids_v3.json";
pub const DB_TTL_MS: i64 = 86_400_000; // 24 hours

pub const URL_HEROLIST: &str = "https://www.dota2.com/datafeed/herolist?language=english";
pub const URL_ITEMLIST: &str = "https://www.dota2.com/datafeed/itemlist?language=english";

pub fn hero_storage_key(id: u32) -> String {
    format!("hero_v3_{id}.json")
}

pub fn item_storage_key(id: u32) -> String {
    format!("item_v3_{id}.json")
}

pub fn url_herodata(hero_id: u32) -> String {
    format!("https://www.dota2.com/datafeed/herodata?language=english&hero_id={hero_id}")
}

pub fn url_itemdata(item_id: u32) -> String {
    format!("https://www.dota2.com/datafeed/itemdata?language=english&item_id={item_id}")
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct IdIndex {
    pub updated_at_ms: i64,
    #[serde(default)]
    pub ids: BTreeMap<String, u32>,
}

impl IdIndex {
    pub fn is_stale(&self, now_ms: i64) -> bool {
        self.ids.is_empty()
            || self.updated_at_ms <= 0
            || now_ms.saturating_sub(self.updated_at_ms) > DB_TTL_MS
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CachedHero {
    pub updated_at_ms: i64,
    pub hero: HeroInfo,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CachedItem {
    pub updated_at_ms: i64,
    pub item: ItemInfo,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FacetInfo {
    pub facet_id: u32,
    pub name: String,
    pub title: String,
    pub description: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DescSection {
    #[serde(default)]
    pub header: Option<String>,
    pub body: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct AbilityAttribute {
    pub key: String,
    pub header: String,
    pub values: Vec<String>,
    #[serde(default)]
    pub is_percentage: bool,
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
    pub behavior: Option<String>,
    #[serde(default)]
    pub affects: Option<String>,
    #[serde(default)]
    pub damage_type: Option<String>,
    #[serde(default)]
    pub bkb_pierce: Option<String>,
    #[serde(default)]
    pub dispellable: Option<String>,
    #[serde(default)]
    pub cooldowns: Vec<f32>,
    #[serde(default)]
    pub mana_costs: Vec<f32>,
    #[serde(default)]
    pub cast_ranges: Vec<f32>,
    #[serde(default)]
    pub notes_loc: Vec<String>,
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
    pub sections: Vec<DescSection>,
    #[serde(default)]
    pub lore_loc: String,
    #[serde(default)]
    pub notes_loc: Vec<String>,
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
    pub hero_ids_updated_at_ms: i64,
    pub item_ids_updated_at_ms: i64,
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
    pub fn hero_ids_stale(&self, now_ms: i64) -> bool {
        self.hero_ids.is_empty()
            || self.hero_ids_updated_at_ms <= 0
            || now_ms.saturating_sub(self.hero_ids_updated_at_ms) > DB_TTL_MS
    }

    pub fn item_ids_stale(&self, now_ms: i64) -> bool {
        self.item_ids.is_empty()
            || self.item_ids_updated_at_ms <= 0
            || now_ms.saturating_sub(self.item_ids_updated_at_ms) > DB_TTL_MS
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

/// Maps Valve's `+$token` item stat headings into readable English labels.
pub fn localize_heading(raw: &str) -> String {
    let trimmed = raw.trim().trim_end_matches(':');
    let key = trimmed.strip_prefix("+$");
    if let Some(tok) = key {
        let label = match tok {
            "damage" => "Attack Damage",
            "armor" => "Armor",
            "str" => "Strength",
            "agi" => "Agility",
            "int" => "Intelligence",
            "all" => "All Attributes",
            "selected_attrib" => "Selected Attribute",
            "health" => "Health",
            "mana" => "Mana",
            "hp_regen" | "health_regen" => "Health Regeneration",
            "mana_regen" => "Mana Regeneration",
            "attack" => "Attack Speed",
            "move_speed" => "Movement Speed",
            "spell_resist" => "Magic Resistance",
            "evasion" => "Evasion",
            "lifesteal" => "Lifesteal",
            "cast_range" => "Cast Range",
            "spell_amp" => "Spell Amplification",
            "status_resistance" => "Status Resistance",
            "cooldown_reduction" => "Cooldown Reduction",
            other => return format!("+{}", humanize_internal_name(other)),
        };
        return format!("+{label}");
    }
    trimmed.to_string()
}

/// Replaces `%key%` and `{s:key}` placeholders using attribute values and strips basic HTML tags.
pub fn strip_html_and_expand(template: &str, attributes: &[AbilityAttribute]) -> String {
    let mut text = template.to_string();
    for attr in attributes {
        if attr.values.is_empty() {
            continue;
        }
        let joined = attr.values.join(" / ");
        let with_pct = if attr.is_percentage && !joined.ends_with('%') {
            format!("{joined}%")
        } else {
            joined.clone()
        };
        for token in [format!("%{}%", attr.key), format!("{{s:{}}}", attr.key)] {
            if let Some(pos) = text.find(&token) {
                let after = text.get(pos + token.len()..).unwrap_or("");
                let rep = if attr.is_percentage && !after.starts_with('%') && !after.starts_with("%%") {
                    &with_pct
                } else {
                    &joined
                };
                text = text.replace(&token, rep);
            }
        }
    }
    text = text
        .replace("<br>", "\n")
        .replace("<br/>", "\n")
        .replace("<br />", "\n")
        .replace("%%", "%");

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

/// Splits Valve item descriptions containing `<h1>Header</h1>Body` blocks into
/// structured sections so Active / Passive blocks render in separate inset panels.
pub fn parse_desc_sections(raw: &str, attributes: &[AbilityAttribute]) -> Vec<DescSection> {
    let mut sections = Vec::new();
    let mut rest = raw;

    while let Some(open_pos) = rest.find("<h1>") {
        let before = strip_html_and_expand(&rest[..open_pos], attributes);
        if !before.is_empty() {
            sections.push(DescSection {
                header: None,
                body: before,
            });
        }
        let after_open = &rest[open_pos + 4..];
        let Some(close_pos) = after_open.find("</h1>") else {
            let tail = strip_html_and_expand(after_open, attributes);
            if !tail.is_empty() {
                sections.push(DescSection {
                    header: None,
                    body: tail,
                });
            }
            return sections;
        };
        let header = strip_html_and_expand(&after_open[..close_pos], attributes);
        let after_close = &after_open[close_pos + 5..];
        let next_open = after_close.find("<h1>").unwrap_or(after_close.len());
        let body = strip_html_and_expand(&after_close[..next_open], attributes);
        if !header.is_empty() || !body.is_empty() {
            sections.push(DescSection {
                header: (!header.is_empty()).then_some(header),
                body,
            });
        }
        rest = &after_close[next_open..];
    }

    let tail = strip_html_and_expand(rest, attributes);
    if !tail.is_empty() {
        sections.push(DescSection {
            header: None,
            body: tail,
        });
    }
    sections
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

fn decode_behavior(mask: Option<u64>) -> Option<String> {
    let mask = mask?;
    let mut parts = Vec::new();
    if mask & 2 != 0 {
        parts.push("Passive");
    }
    if mask & 4 != 0 {
        parts.push("No Target");
    }
    if mask & 8 != 0 {
        parts.push("Unit Target");
    }
    if mask & 16 != 0 {
        parts.push("Point Target");
    }
    if mask & 128 != 0 {
        parts.push("Channeled");
    }
    if mask & 512 != 0 {
        parts.push("Toggle");
    }
    if mask & 4096 != 0 {
        parts.push("Autocast");
    }
    if mask & 65536 != 0 {
        parts.push("Aura");
    }
    if mask & 1_073_741_824 != 0 {
        parts.push("Vector Target");
    }
    (!parts.is_empty()).then(|| parts.join(", "))
}

fn decode_affects(team: Option<u64>, ttype: Option<u64>) -> Option<String> {
    let team_label = match team.unwrap_or(0) {
        1 => "Allied",
        2 => "Enemy",
        3 => "All",
        _ => return None,
    };
    let type_label = match ttype.unwrap_or(0) {
        1 => "Heroes",
        2 => "Creeps",
        3 | 19 => "Units",
        _ => "Units",
    };
    Some(format!("{team_label} {type_label}"))
}

fn format_num(v: f64) -> String {
    if (v.fract()).abs() < 1e-4 {
        format!("{}", v.round() as i64)
    } else {
        format!("{v:.1}")
    }
}

/// Deserializes an optional integer that Valve occasionally encodes as a string
/// (e.g. `"behavior": "274878432272"`).
fn de_opt_u64_lenient<'de, D>(deserializer: D) -> Result<Option<u64>, D::Error>
where
    D: Deserializer<'de>,
{
    struct Visitor;
    impl<'de> serde::de::Visitor<'de> for Visitor {
        type Value = Option<u64>;
        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("u64, numeric string, or null")
        }
        fn visit_none<E>(self) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_unit<E>(self) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_u64<E>(self, v: u64) -> Result<Self::Value, E> {
            Ok(Some(v))
        }
        fn visit_i64<E>(self, v: i64) -> Result<Self::Value, E> {
            Ok((v >= 0).then_some(v as u64))
        }
        fn visit_str<E>(self, v: &str) -> Result<Self::Value, E> {
            Ok(v.trim().parse::<u64>().ok())
        }
        fn visit_string<E>(self, v: String) -> Result<Self::Value, E> {
            Ok(v.trim().parse::<u64>().ok())
        }
        fn visit_some<D2>(self, d: D2) -> Result<Self::Value, D2::Error>
        where
            D2: Deserializer<'de>,
        {
            d.deserialize_any(Visitor)
        }
    }
    deserializer.deserialize_option(Visitor)
}

// ── Minimal typed wire structs (zero `serde_json::Value` allocations) ──

#[derive(Deserialize)]
struct RawListEntry {
    #[serde(default)]
    id: u32,
    #[serde(default)]
    name: String,
}

#[derive(Deserialize)]
struct RawHeroListEnvelope {
    #[serde(default)]
    result: Option<RawHeroListResult>,
}

#[derive(Deserialize)]
struct RawHeroListResult {
    #[serde(default)]
    data: Option<RawHeroListData>,
    #[serde(default)]
    heroes: Vec<RawListEntry>,
}

#[derive(Deserialize)]
struct RawHeroListData {
    #[serde(default)]
    heroes: Vec<RawListEntry>,
}

#[derive(Deserialize)]
struct RawItemListEnvelope {
    #[serde(default)]
    result: Option<RawItemListResult>,
}

#[derive(Deserialize)]
struct RawItemListResult {
    #[serde(default)]
    data: Option<RawItemListData>,
    #[serde(default)]
    items: Vec<RawListEntry>,
    #[serde(default)]
    itemabilities: Vec<RawListEntry>,
}

#[derive(Deserialize)]
struct RawItemListData {
    #[serde(default)]
    itemabilities: Vec<RawListEntry>,
    #[serde(default)]
    items: Vec<RawListEntry>,
}

#[derive(Deserialize)]
struct RawBonus {
    #[serde(default)]
    name: String,
    #[serde(default)]
    value: f64,
}

#[derive(Deserialize)]
struct RawSpecialValue {
    #[serde(default)]
    name: String,
    #[serde(default)]
    key: String,
    #[serde(default)]
    heading_loc: String,
    #[serde(default)]
    header: String,
    #[serde(default)]
    values_float: Vec<f64>,
    #[serde(default)]
    value: Option<String>,
    #[serde(default)]
    is_percentage: bool,
    #[serde(default)]
    bonuses: Vec<RawBonus>,
}

#[derive(Deserialize)]
struct RawFacet {
    #[serde(default)]
    facet_id: Option<u32>,
    #[serde(default)]
    name: String,
    #[serde(default)]
    title_loc: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    desc_loc: String,
    #[serde(default)]
    description: String,
}

#[derive(Deserialize)]
struct RawAbility {
    #[serde(default)]
    name: String,
    #[serde(default)]
    name_loc: String,
    #[serde(default)]
    desc_loc: String,
    #[serde(default)]
    lore_loc: String,
    #[serde(default)]
    shard_loc: String,
    #[serde(default)]
    scepter_loc: String,
    #[serde(default)]
    notes_loc: Vec<String>,
    #[serde(default)]
    ability_is_innate: bool,
    #[serde(default, deserialize_with = "de_opt_u64_lenient")]
    behavior: Option<u64>,
    #[serde(default, deserialize_with = "de_opt_u64_lenient")]
    target_team: Option<u64>,
    #[serde(default, deserialize_with = "de_opt_u64_lenient")]
    target_type: Option<u64>,
    #[serde(default, deserialize_with = "de_opt_u64_lenient")]
    damage: Option<u64>,
    #[serde(default, deserialize_with = "de_opt_u64_lenient")]
    immunity: Option<u64>,
    #[serde(default, deserialize_with = "de_opt_u64_lenient")]
    dispellable: Option<u64>,
    #[serde(default)]
    cooldowns: Vec<f32>,
    #[serde(default)]
    mana_costs: Vec<f32>,
    #[serde(default)]
    cast_ranges: Vec<f32>,
    #[serde(default)]
    special_values: Vec<RawSpecialValue>,
    #[serde(default)]
    attributes: Vec<RawSpecialValue>,
}

#[derive(Deserialize)]
struct RawHero {
    #[serde(default)]
    id: u32,
    #[serde(default)]
    hero_id: u32,
    #[serde(default)]
    name: String,
    #[serde(default)]
    name_loc: String,
    #[serde(default)]
    primary_attr: Option<u64>,
    #[serde(default)]
    facets: Vec<RawFacet>,
    #[serde(default)]
    abilities: Vec<RawAbility>,
    #[serde(default)]
    talents: Vec<RawAbility>,
}

#[derive(Deserialize)]
struct RawHeroDataEnvelope {
    #[serde(default)]
    result: Option<RawHeroDataResult>,
}

#[derive(Deserialize)]
struct RawHeroDataResult {
    #[serde(default)]
    data: Option<RawHeroDataData>,
    #[serde(flatten)]
    flat: Option<RawHero>,
}

#[derive(Deserialize)]
struct RawHeroDataData {
    #[serde(default)]
    heroes: Vec<RawHero>,
}

#[derive(Deserialize)]
struct RawItem {
    #[serde(default)]
    id: u32,
    #[serde(default)]
    item_id: u32,
    #[serde(default)]
    name: String,
    #[serde(default)]
    name_loc: String,
    #[serde(default)]
    desc_loc: String,
    #[serde(default)]
    lore_loc: String,
    #[serde(default)]
    notes_loc: Vec<String>,
    #[serde(default)]
    item_cost: u32,
    #[serde(default)]
    cost: u32,
    #[serde(default)]
    cooldowns: Vec<f32>,
    #[serde(default)]
    mana_costs: Vec<f32>,
    #[serde(default)]
    special_values: Vec<RawSpecialValue>,
    #[serde(default)]
    attributes: Vec<RawSpecialValue>,
}

#[derive(Deserialize)]
struct RawItemDataEnvelope {
    #[serde(default)]
    result: Option<RawItemDataResult>,
}

#[derive(Deserialize)]
struct RawItemDataResult {
    #[serde(default)]
    data: Option<RawItemDataData>,
    #[serde(flatten)]
    flat: Option<RawItem>,
}

#[derive(Deserialize)]
struct RawItemDataData {
    #[serde(default)]
    items: Vec<RawItem>,
    #[serde(default)]
    itemabilities: Vec<RawItem>,
}

fn convert_special_values(raw: &[RawSpecialValue]) -> Vec<AbilityAttribute> {
    raw.iter()
        .filter_map(|sv| {
            let key = if !sv.name.is_empty() {
                sv.name.clone()
            } else if !sv.key.is_empty() {
                sv.key.clone()
            } else {
                return None;
            };
            let raw_heading = if !sv.heading_loc.is_empty() {
                &sv.heading_loc
            } else {
                &sv.header
            };
            let header = localize_heading(raw_heading);
            let values = if !sv.values_float.is_empty() {
                sv.values_float.iter().copied().map(format_num).collect()
            } else if let Some(s) = &sv.value {
                s.split('/')
                    .map(|p| p.trim().to_string())
                    .filter(|p| !p.is_empty())
                    .collect()
            } else {
                Vec::new()
            };
            Some(AbilityAttribute {
                key,
                header,
                values,
                is_percentage: sv.is_percentage,
            })
        })
        .collect()
}

pub fn parse_herolist(raw: &str) -> BTreeMap<String, u32> {
    let mut map = BTreeMap::new();
    let Ok(env) = serde_json::from_str::<RawHeroListEnvelope>(raw) else {
        return map;
    };
    let Some(res) = env.result else {
        return map;
    };
    let entries = res
        .data
        .map(|d| d.heroes)
        .filter(|v| !v.is_empty())
        .unwrap_or(res.heroes);
    for h in entries {
        if h.id > 0 && !h.name.is_empty() {
            map.insert(h.name, h.id);
        }
    }
    map
}

pub fn parse_itemlist(raw: &str) -> BTreeMap<String, u32> {
    let mut map = BTreeMap::new();
    let Ok(env) = serde_json::from_str::<RawItemListEnvelope>(raw) else {
        return map;
    };
    let Some(res) = env.result else {
        return map;
    };
    let entries = if let Some(data) = res.data {
        if !data.itemabilities.is_empty() {
            data.itemabilities
        } else {
            data.items
        }
    } else if !res.itemabilities.is_empty() {
        res.itemabilities
    } else {
        res.items
    };
    for it in entries {
        if it.id > 0 && !it.name.is_empty() {
            map.insert(it.name, it.id);
        }
    }
    map
}

pub fn parse_herodata(raw: &str) -> Option<HeroInfo> {
    let env = serde_json::from_str::<RawHeroDataEnvelope>(raw).ok()?;
    let res = env.result?;
    let h = res
        .data
        .and_then(|mut d| (!d.heroes.is_empty()).then(|| d.heroes.remove(0)))
        .or(res.flat)?;
    if h.name.is_empty() {
        return None;
    }

    let id = if h.id > 0 { h.id } else { h.hero_id };
    let name_loc = if !h.name_loc.is_empty() {
        h.name_loc
    } else {
        humanize_internal_name(&h.name)
    };
    let primary_attr = primary_attr_label(h.primary_attr);

    let facets = h
        .facets
        .into_iter()
        .enumerate()
        .map(|(idx, f)| {
            let facet_id = f.facet_id.unwrap_or(idx as u32);
            let title_raw = if !f.title_loc.is_empty() {
                &f.title_loc
            } else {
                &f.title
            };
            let title = if title_raw.is_empty() {
                humanize_internal_name(&f.name)
            } else {
                title_raw.clone()
            };
            let desc_raw = if !f.desc_loc.is_empty() {
                &f.desc_loc
            } else {
                &f.description
            };
            FacetInfo {
                facet_id,
                name: f.name,
                title,
                description: strip_html_and_expand(desc_raw, &[]),
            }
        })
        .collect();

    // Collect talent bonus values from every ability's `special_values[].bonuses[]`
    // so talent labels like `+{s:bonus_speed_duration}s ...` expand cleanly.
    let mut talent_bonuses: HashMap<String, Vec<(String, String)>> = HashMap::new();
    let mut abilities = BTreeMap::new();
    let mut innate_name = None;

    for ab in h.abilities {
        if ab.name.is_empty() {
            continue;
        }
        let raw_sv = if !ab.special_values.is_empty() {
            &ab.special_values
        } else {
            &ab.attributes
        };
        for sv in raw_sv {
            let sv_key = if !sv.name.is_empty() {
                &sv.name
            } else {
                &sv.key
            };
            for bonus in &sv.bonuses {
                if !bonus.name.is_empty() {
                    let val_str = format_num(bonus.value);
                    let entry = talent_bonuses.entry(bonus.name.clone()).or_default();
                    if !sv_key.is_empty() {
                        entry.push((sv_key.clone(), val_str.clone()));
                        entry.push((format!("bonus_{sv_key}"), val_str.clone()));
                    }
                    entry.push(("value".into(), val_str));
                }
            }
        }
        let attributes = convert_special_values(raw_sv);
        let name_loc = if !ab.name_loc.is_empty() {
            ab.name_loc
        } else {
            humanize_internal_name(&ab.name)
        };
        let damage_type = ab.damage.and_then(|d| match d {
            1 => Some("Physical".into()),
            2 => Some("Magical".into()),
            4 => Some("Pure".into()),
            _ => None,
        });
        let bkb_pierce = ab.immunity.and_then(|i| match i {
            3 => Some("Yes".into()),
            4 => Some("No".into()),
            _ => None,
        });
        let dispellable = ab.dispellable.and_then(|d| match d {
            1 => Some("Strong Dispels Only".into()),
            2 => Some("Yes".into()),
            3 => Some("No".into()),
            _ => None,
        });
        let notes_loc = ab
            .notes_loc
            .iter()
            .map(|n| strip_html_and_expand(n, &attributes))
            .filter(|n| !n.is_empty())
            .collect();

        if ab.ability_is_innate {
            innate_name = Some(ab.name.clone());
        }
        let key = ab.name.clone();
        abilities.insert(
            key,
            AbilityInfo {
                name: ab.name,
                name_loc,
                desc_loc: strip_html_and_expand(&ab.desc_loc, &attributes),
                lore_loc: strip_html_and_expand(&ab.lore_loc, &attributes),
                shard_loc: strip_html_and_expand(&ab.shard_loc, &attributes),
                scepter_loc: strip_html_and_expand(&ab.scepter_loc, &attributes),
                behavior: decode_behavior(ab.behavior),
                affects: decode_affects(ab.target_team, ab.target_type),
                damage_type,
                bkb_pierce,
                dispellable,
                cooldowns: ab.cooldowns,
                mana_costs: ab.mana_costs,
                cast_ranges: ab.cast_ranges,
                notes_loc,
                attributes,
            },
        );
    }

    let talents = h
        .talents
        .into_iter()
        .map(|t| {
            let mut t_attrs = convert_special_values(if !t.special_values.is_empty() {
                &t.special_values
            } else {
                &t.attributes
            });
            if let Some(pairs) = talent_bonuses.get(&t.name) {
                for (k, v) in pairs {
                    t_attrs.push(AbilityAttribute {
                        key: k.clone(),
                        header: String::new(),
                        values: vec![v.clone()],
                        is_percentage: false,
                    });
                }
            }
            strip_html_and_expand(&t.name_loc, &t_attrs)
        })
        .collect();

    Some(HeroInfo {
        id,
        name: h.name,
        name_loc,
        primary_attr,
        facets,
        innate_name,
        abilities,
        talents,
    })
}

pub fn parse_itemdata(raw: &str) -> Option<ItemInfo> {
    let env = serde_json::from_str::<RawItemDataEnvelope>(raw).ok()?;
    let res = env.result?;
    let it = res
        .data
        .and_then(|mut d| {
            if !d.items.is_empty() {
                Some(d.items.remove(0))
            } else if !d.itemabilities.is_empty() {
                Some(d.itemabilities.remove(0))
            } else {
                None
            }
        })
        .or(res.flat)?;
    if it.name.is_empty() {
        return None;
    }

    let id = if it.id > 0 { it.id } else { it.item_id };
    let name_loc = if !it.name_loc.is_empty() {
        it.name_loc
    } else {
        humanize_internal_name(&it.name)
    };
    let cost = if it.item_cost > 0 {
        it.item_cost
    } else {
        it.cost
    };
    let raw_sv = if !it.special_values.is_empty() {
        &it.special_values
    } else {
        &it.attributes
    };
    let attributes = convert_special_values(raw_sv);
    let sections = parse_desc_sections(&it.desc_loc, &attributes);
    let notes_loc = it
        .notes_loc
        .iter()
        .map(|n| strip_html_and_expand(n, &attributes))
        .filter(|n| !n.is_empty())
        .collect();

    Some(ItemInfo {
        id,
        name: it.name,
        name_loc,
        desc_loc: strip_html_and_expand(&it.desc_loc, &attributes),
        sections,
        lore_loc: strip_html_and_expand(&it.lore_loc, &attributes),
        notes_loc,
        cost,
        cooldowns: it.cooldowns,
        mana_costs: it.mana_costs,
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
                                "behavior": 4,
                                "target_team": 2,
                                "target_type": 19,
                                "dispellable": 2,
                                "notes_loc": ["Cannot be cast while rooted."],
                                "cooldowns": [42, 34, 26, 18],
                                "mana_costs": [120, 110, 100, 90],
                                "special_values": [
                                    {
                                        "name": "damage",
                                        "heading_loc": "DAMAGE:",
                                        "values_float": [90, 120, 150, 180],
                                        "bonuses": [
                                            { "name": "special_bonus_unique_jugg_dmg", "value": 40 }
                                        ]
                                    }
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
                            { "name": "special_bonus_unique_jugg_dmg", "name_loc": "+{s:bonus_damage} Blade Fury DPS" },
                            { "name": "t2", "name_loc": "+15% Blade Dance Crit" }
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
        assert_eq!(bf.behavior.as_deref(), Some("No Target"));
        assert_eq!(bf.affects.as_deref(), Some("Enemy Units"));
        assert_eq!(bf.dispellable.as_deref(), Some("Yes"));
        assert_eq!(bf.notes_loc, vec!["Cannot be cast while rooted."]);
        assert!(!bf.shard_loc.is_empty());
        assert_eq!(hero.talents[0], "+40 Blade Fury DPS");
    }

    #[test]
    fn parses_item_h1_sections_tokens_and_percentage_placeholders() {
        let raw = r#"{
            "result": {
                "data": {
                    "items": [{
                        "id": 50,
                        "name": "item_phase_boots",
                        "name_loc": "Phase Boots",
                        "item_cost": 1450,
                        "behavior": "4196356",
                        "desc_loc": "<h1>Active: Phase</h1>Gives %bonus_ms% increased movement speed.",
                        "notes_loc": ["Stacks with boots."],
                        "special_values": [
                            { "name": "bonus_ms", "heading_loc": "MOVE SPEED:", "values_float": [20], "is_percentage": true },
                            { "name": "bonus_damage", "heading_loc": "+$damage", "values_float": [15] },
                            { "name": "bonus_armor", "heading_loc": "+$armor", "values_float": [4] },
                            { "name": "bonus_str", "heading_loc": "+$str", "values_float": [6] },
                            { "name": "bonus_all", "heading_loc": "+$all", "values_float": [2] }
                        ]
                    }]
                }
            }
        }"#;
        let item = parse_itemdata(raw).expect("phase boots");
        assert_eq!(item.sections.len(), 1);
        assert_eq!(item.sections[0].header.as_deref(), Some("Active: Phase"));
        assert_eq!(item.sections[0].body, "Gives 20% increased movement speed.");
        assert_eq!(item.notes_loc, vec!["Stacks with boots."]);
        assert!(item.attributes[0].is_percentage);
        assert_eq!(item.attributes[1].header, "+Attack Damage");
        assert_eq!(item.attributes[2].header, "+Armor");
        assert_eq!(item.attributes[3].header, "+Strength");
        assert_eq!(item.attributes[4].header, "+All Attributes");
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
