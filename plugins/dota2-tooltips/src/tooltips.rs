//! Declarative tooltip card and Hero Inspector builders.

use decibell_plugin_sdk::{
    InspectorPanel, OverlayCard, RichSpan, StatusBadge, Tone, Widget,
};

use crate::datafeed::{humanize_internal_name, AbilityAttribute, GameDatabase};
use crate::gsi::{AbilityLive, HeroLiveState, ItemLive, LiveMatchState, MatchMode, Team};

fn format_scaling_spans(values: &[String], active_level: u8) -> Vec<RichSpan> {
    let active_idx = if active_level > 0 {
        Some((active_level as usize).saturating_sub(1).min(values.len().saturating_sub(1)))
    } else {
        None
    };
    let mut spans = Vec::with_capacity(values.len() * 2);
    for (i, v) in values.iter().enumerate() {
        if i > 0 {
            spans.push(RichSpan {
                text: " / ".into(),
                bold: false,
                dim: true,
                tone: Some(Tone::Muted),
            });
        }
        let is_active = active_idx == Some(i);
        spans.push(RichSpan {
            text: v.clone(),
            bold: is_active,
            dim: active_idx.is_some() && !is_active,
            tone: if is_active { Some(Tone::Gold) } else { Some(Tone::Muted) },
        });
    }
    spans
}

fn format_float_scaling(values: &[f32], active_level: u8) -> Option<String> {
    if values.is_empty() || values.iter().all(|&v| v <= 0.0) {
        return None;
    }
    let idx = if active_level > 0 {
        (active_level as usize).saturating_sub(1).min(values.len() - 1)
    } else {
        0
    };
    let v = values[idx];
    if (v.fract()).abs() < 1e-3 {
        Some(format!("{}", v.round() as i64))
    } else {
        Some(format!("{v:.1}"))
    }
}

fn render_attribute_row(attr: &AbilityAttribute, level: u8) -> Widget {
    let mut spans = Vec::new();
    if !attr.header.is_empty() {
        spans.push(RichSpan {
            text: format!("{}: ", attr.header),
            bold: false,
            dim: true,
            tone: Some(Tone::Muted),
        });
    }
    spans.extend(format_scaling_spans(&attr.values, level));
    Widget::RichText { spans }
}

fn build_ability_card(ab: &AbilityLive, hero: &HeroLiveState, db: &GameDatabase) -> OverlayCard {
    let info = db.ability(&hero.name, &ab.name);
    let title = info
        .map(|i| i.name_loc.clone())
        .unwrap_or_else(|| humanize_internal_name(&ab.name));
    let badge = if ab.level > 0 {
        Some(StatusBadge {
            label: format!("Lv. {}", ab.level),
            tone: Tone::Gold,
        })
    } else {
        Some(StatusBadge {
            label: "Unlearned".into(),
            tone: Tone::Muted,
        })
    };

    let mut body = Vec::new();
    let mut tags = Vec::new();
    if ab.passive {
        tags.push(StatusBadge { label: "Passive".into(), tone: Tone::Muted });
    }
    if ab.ultimate {
        tags.push(StatusBadge { label: "Ultimate".into(), tone: Tone::Facet });
    }
    if let Some(info) = info {
        if let Some(dt) = &info.damage_type {
            let tone = match dt.as_str() {
                "Pure" => Tone::Gold,
                "Magical" => Tone::Mana,
                _ => Tone::Warning,
            };
            tags.push(StatusBadge { label: dt.clone(), tone });
        }
        if let Some(bkb) = &info.bkb_pierce {
            tags.push(StatusBadge {
                label: format!("Pierces BKB: {bkb}"),
                tone: if bkb == "Yes" { Tone::Positive } else { Tone::Muted },
            });
        }
    }
    if !tags.is_empty() {
        body.push(Widget::TagRow { tags });
    }

    if let Some(info) = info {
        if !info.desc_loc.is_empty() {
            body.push(Widget::Text {
                content: info.desc_loc.clone(),
                tone: Some(Tone::Primary),
                bold: false,
                dim: false,
            });
        }
        for attr in info.attributes.iter().take(6) {
            if !attr.values.is_empty() {
                body.push(render_attribute_row(attr, ab.level));
            }
        }
        if let Some(mana) = format_float_scaling(&info.mana_costs, ab.level) {
            body.push(Widget::KeyValue {
                label: "Mana Cost".into(),
                value: mana,
                tone: Some(Tone::Mana),
            });
        }
        if let Some(cd) = format_float_scaling(&info.cooldowns, ab.level) {
            body.push(Widget::KeyValue {
                label: "Cooldown".into(),
                value: format!("{cd}s"),
                tone: Some(Tone::Cooldown),
            });
        }
        if !info.scepter_loc.is_empty() {
            body.push(Widget::Divider);
            body.push(Widget::Header {
                title: "Aghanim's Scepter".into(),
                subtitle: None,
                icon: None,
                tone: Some(Tone::Scepter),
                badge: Some(StatusBadge {
                    label: if hero.has_scepter { "Owned" } else { "Not owned" }.into(),
                    tone: if hero.has_scepter { Tone::Positive } else { Tone::Muted },
                }),
            });
            body.push(Widget::Text {
                content: info.scepter_loc.clone(),
                tone: Some(Tone::Primary),
                bold: false,
                dim: !hero.has_scepter,
            });
        }
        if !info.shard_loc.is_empty() {
            body.push(Widget::Divider);
            body.push(Widget::Header {
                title: "Aghanim's Shard".into(),
                subtitle: None,
                icon: None,
                tone: Some(Tone::Shard),
                badge: Some(StatusBadge {
                    label: if hero.has_shard { "Owned" } else { "Not owned" }.into(),
                    tone: if hero.has_shard { Tone::Positive } else { Tone::Muted },
                }),
            });
            body.push(Widget::Text {
                content: info.shard_loc.clone(),
                tone: Some(Tone::Primary),
                bold: false,
                dim: !hero.has_shard,
            });
        }
    } else {
        body.push(Widget::Text {
            content: "Ability details will appear once patch data finishes loading.".into(),
            tone: Some(Tone::Muted),
            bold: false,
            dim: true,
        });
    }

    if let Some(charges) = ab.charges {
        body.push(Widget::KeyValue {
            label: "Charges".into(),
            value: charges.to_string(),
            tone: Some(Tone::Gold),
        });
    }

    OverlayCard {
        title,
        subtitle: Some(
            db.hero(&hero.name)
                .map(|h| h.name_loc.clone())
                .unwrap_or_else(|| humanize_internal_name(&hero.name)),
        ),
        badge,
        body,
    }
}

fn build_item_card(item: &ItemLive, db: &GameDatabase) -> OverlayCard {
    let info = db.item(&item.name);
    let title = info
        .map(|i| i.name_loc.clone())
        .unwrap_or_else(|| humanize_internal_name(&item.name));
    let badge = info
        .filter(|i| i.cost > 0)
        .map(|i| StatusBadge {
            label: format!("{}g", i.cost),
            tone: Tone::Gold,
        });

    let mut body = Vec::new();
    if let Some(charges) = item.charges {
        body.push(Widget::KeyValue {
            label: "Charges".into(),
            value: charges.to_string(),
            tone: Some(Tone::Gold),
        });
    }
    if let Some(lvl) = item.item_level {
        body.push(Widget::KeyValue {
            label: "Tier / Level".into(),
            value: lvl.to_string(),
            tone: Some(Tone::Accent),
        });
    }
    if let Some(info) = info {
        if !info.desc_loc.is_empty() {
            body.push(Widget::Text {
                content: info.desc_loc.clone(),
                tone: Some(Tone::Primary),
                bold: false,
                dim: false,
            });
        }
        for attr in info.attributes.iter().take(6) {
            if !attr.values.is_empty() {
                body.push(render_attribute_row(attr, item.item_level.unwrap_or(1)));
            }
        }
        if let Some(mana) = format_float_scaling(&info.mana_costs, 1) {
            body.push(Widget::KeyValue {
                label: "Mana Cost".into(),
                value: mana,
                tone: Some(Tone::Mana),
            });
        }
        if let Some(cd) = format_float_scaling(&info.cooldowns, 1) {
            body.push(Widget::KeyValue {
                label: "Cooldown".into(),
                value: format!("{cd}s"),
                tone: Some(Tone::Cooldown),
            });
        }
    } else {
        body.push(Widget::Text {
            content: "Item details will appear once patch data finishes loading.".into(),
            tone: Some(Tone::Muted),
            bold: false,
            dim: true,
        });
    }

    OverlayCard {
        title,
        subtitle: None,
        badge,
        body,
    }
}

fn build_hero_portrait_card(hero: &HeroLiveState, db: &GameDatabase) -> OverlayCard {
    let info = db.hero(&hero.name);
    let title = info
        .map(|h| h.name_loc.clone())
        .unwrap_or_else(|| humanize_internal_name(&hero.name));
    let mut tags = Vec::new();
    if let Some(h) = info {
        tags.push(StatusBadge {
            label: h.primary_attr.clone(),
            tone: Tone::Accent,
        });
    }
    tags.push(StatusBadge {
        label: if hero.has_scepter { "Scepter Owned" } else { "No Scepter" }.into(),
        tone: if hero.has_scepter { Tone::Scepter } else { Tone::Muted },
    });
    tags.push(StatusBadge {
        label: if hero.has_shard { "Shard Owned" } else { "No Shard" }.into(),
        tone: if hero.has_shard { Tone::Shard } else { Tone::Muted },
    });

    let mut body = vec![Widget::TagRow { tags }];
    if let Some(h) = info {
        if let Some(fid) = hero.facet_id {
            if let Some(facet) = h.facets.iter().find(|f| f.facet_id == fid) {
                body.push(Widget::KeyValue {
                    label: "Facet".into(),
                    value: facet.title.clone(),
                    tone: Some(Tone::Facet),
                });
            }
        }
        if let Some(innate_key) = &h.innate_name {
            if let Some(innate) = h.abilities.get(innate_key) {
                body.push(Widget::KeyValue {
                    label: "Innate".into(),
                    value: innate.name_loc.clone(),
                    tone: Some(Tone::Positive),
                });
            }
        }
    }

    OverlayCard {
        title,
        subtitle: Some(format!("Level {}", hero.level)),
        badge: None,
        body,
    }
}

fn build_facet_card(hero: &HeroLiveState, db: &GameDatabase) -> OverlayCard {
    let info = db.hero(&hero.name);
    let mut body = Vec::new();
    if let Some(h) = info {
        if let Some(facet) = hero
            .facet_id
            .and_then(|fid| h.facets.iter().find(|f| f.facet_id == fid))
            .or_else(|| h.facets.first())
        {
            body.push(Widget::Header {
                title: facet.title.clone(),
                subtitle: None,
                icon: None,
                tone: Some(Tone::Facet),
                badge: Some(StatusBadge {
                    label: "Facet".into(),
                    tone: Tone::Facet,
                }),
            });
            if !facet.description.is_empty() {
                body.push(Widget::Text {
                    content: facet.description.clone(),
                    tone: Some(Tone::Primary),
                    bold: false,
                    dim: false,
                });
            }
        }
        if let Some(innate) = h.innate_name.as_ref().and_then(|k| h.abilities.get(k)) {
            if !body.is_empty() {
                body.push(Widget::Divider);
            }
            body.push(Widget::Header {
                title: innate.name_loc.clone(),
                subtitle: None,
                icon: None,
                tone: Some(Tone::Positive),
                badge: Some(StatusBadge {
                    label: "Innate".into(),
                    tone: Tone::Positive,
                }),
            });
            if !innate.desc_loc.is_empty() {
                body.push(Widget::Text {
                    content: innate.desc_loc.clone(),
                    tone: Some(Tone::Primary),
                    bold: false,
                    dim: false,
                });
            }
        }
    }
    if body.is_empty() {
        body.push(Widget::Text {
            content: "Facet and innate details are loading.".into(),
            tone: Some(Tone::Muted),
            bold: false,
            dim: true,
        });
    }
    OverlayCard {
        title: "Facet & Innate".into(),
        subtitle: Some(
            info.map(|h| h.name_loc.clone())
                .unwrap_or_else(|| humanize_internal_name(&hero.name)),
        ),
        badge: None,
        body,
    }
}

fn build_talents_card(hero: &HeroLiveState, db: &GameDatabase) -> OverlayCard {
    let info = db.hero(&hero.name);
    let levels = [25, 20, 15, 10];
    let mut body = Vec::new();
    for (row_idx, lvl) in levels.iter().enumerate() {
        let right_bit = (3 - row_idx) * 2 + 1;
        let left_bit = (3 - row_idx) * 2;
        let right_picked = (hero.talents_mask & (1 << right_bit)) != 0;
        let left_picked = (hero.talents_mask & (1 << left_bit)) != 0;
        let left_label = info
            .and_then(|h| h.talents.get(left_bit))
            .cloned()
            .unwrap_or_else(|| format!("Lv. {lvl} Left"));
        let right_label = info
            .and_then(|h| h.talents.get(right_bit))
            .cloned()
            .unwrap_or_else(|| format!("Lv. {lvl} Right"));
        body.push(Widget::RichText {
            spans: vec![
                RichSpan {
                    text: format!("Lv.{lvl}  "),
                    bold: true,
                    dim: false,
                    tone: Some(Tone::Accent),
                },
                RichSpan {
                    text: left_label,
                    bold: left_picked,
                    dim: !left_picked,
                    tone: if left_picked { Some(Tone::Gold) } else { Some(Tone::Muted) },
                },
                RichSpan {
                    text: "  |  ".into(),
                    bold: false,
                    dim: true,
                    tone: Some(Tone::Muted),
                },
                RichSpan {
                    text: right_label,
                    bold: right_picked,
                    dim: !right_picked,
                    tone: if right_picked { Some(Tone::Gold) } else { Some(Tone::Muted) },
                },
            ],
        });
    }
    OverlayCard {
        title: "Talent Tree".into(),
        subtitle: Some(
            info.map(|h| h.name_loc.clone())
                .unwrap_or_else(|| humanize_internal_name(&hero.name)),
        ),
        badge: None,
        body,
    }
}

fn build_aghs_card(hero: &HeroLiveState, db: &GameDatabase) -> OverlayCard {
    let info = db.hero(&hero.name);
    let mut body = vec![Widget::TagRow {
        tags: vec![
            StatusBadge {
                label: if hero.has_scepter { "Scepter: Owned" } else { "Scepter: Not owned" }.into(),
                tone: if hero.has_scepter { Tone::Scepter } else { Tone::Muted },
            },
            StatusBadge {
                label: if hero.has_shard { "Shard: Owned" } else { "Shard: Not owned" }.into(),
                tone: if hero.has_shard { Tone::Shard } else { Tone::Muted },
            },
        ],
    }];

    if let Some(h) = info {
        for ab in h.abilities.values() {
            if !ab.scepter_loc.is_empty() {
                body.push(Widget::Divider);
                body.push(Widget::Text {
                    content: format!("Scepter — {}", ab.name_loc),
                    tone: Some(Tone::Scepter),
                    bold: true,
                    dim: false,
                });
                body.push(Widget::Text {
                    content: ab.scepter_loc.clone(),
                    tone: Some(Tone::Primary),
                    bold: false,
                    dim: !hero.has_scepter,
                });
            }
            if !ab.shard_loc.is_empty() {
                body.push(Widget::Divider);
                body.push(Widget::Text {
                    content: format!("Shard — {}", ab.name_loc),
                    tone: Some(Tone::Shard),
                    bold: true,
                    dim: false,
                });
                body.push(Widget::Text {
                    content: ab.shard_loc.clone(),
                    tone: Some(Tone::Primary),
                    bold: false,
                    dim: !hero.has_shard,
                });
            }
        }
    }

    OverlayCard {
        title: "Aghanim's Upgrades".into(),
        subtitle: Some(
            info.map(|h| h.name_loc.clone())
                .unwrap_or_else(|| humanize_internal_name(&hero.name)),
        ),
        badge: None,
        body,
    }
}

fn build_topbar_card(team: Team, slot: u8, state: &LiveMatchState, db: &GameDatabase) -> Option<OverlayCard> {
    let p = state
        .top_bar
        .iter()
        .find(|p| p.team == team && p.slot == slot)?;
    let h_name = db
        .hero(&p.hero.name)
        .map(|h| h.name_loc.clone())
        .unwrap_or_else(|| humanize_internal_name(&p.hero.name));
    let mut tags = vec![StatusBadge {
        label: if p.alive { "Alive" } else { "Dead" }.into(),
        tone: if p.alive { Tone::Positive } else { Tone::Danger },
    }];
    if p.hero.has_scepter {
        tags.push(StatusBadge { label: "Scepter".into(), tone: Tone::Scepter });
    }
    if p.hero.has_shard {
        tags.push(StatusBadge { label: "Shard".into(), tone: Tone::Shard });
    }
    let mut body = vec![Widget::TagRow { tags }];

    let items: Vec<String> = p
        .hero
        .inventory
        .iter()
        .flatten()
        .map(|it| {
            db.item(&it.name)
                .map(|i| i.name_loc.clone())
                .unwrap_or_else(|| humanize_internal_name(&it.name))
        })
        .collect();
    if !items.is_empty() {
        body.push(Widget::Divider);
        body.push(Widget::KeyValue {
            label: "Items".into(),
            value: items.join(", "),
            tone: Some(Tone::Gold),
        });
    }

    Some(OverlayCard {
        title: format!("{} (Lv. {})", h_name, p.hero.level),
        subtitle: (!p.player_name.is_empty()).then(|| p.player_name.clone()),
        badge: Some(StatusBadge {
            label: match team {
                Team::Radiant => "Radiant",
                Team::Dire => "Dire",
            }
            .into(),
            tone: match team {
                Team::Radiant => Tone::Positive,
                Team::Dire => Tone::Danger,
            },
        }),
        body,
    })
}

/// Resolves a declarative [`OverlayCard`] for the given hitbox ID.
pub fn build_card(hitbox_id: &str, state: &LiveMatchState, db: &GameDatabase) -> Option<OverlayCard> {
    let hero = &state.active_hero;
    if let Some(idx_s) = hitbox_id.strip_prefix("ability:") {
        let idx: usize = idx_s.parse().ok()?;
        let ab = hero.abilities.get(idx)?;
        return Some(build_ability_card(ab, hero, db));
    }
    if let Some(idx_s) = hitbox_id.strip_prefix("item:slot") {
        let idx: usize = idx_s.parse().ok()?;
        let item = hero.inventory.get(idx)?.as_ref()?;
        return Some(build_item_card(item, db));
    }
    if let Some(idx_s) = hitbox_id.strip_prefix("item:backpack") {
        let idx: usize = idx_s.parse().ok()?;
        let item = hero.backpack.get(idx)?.as_ref()?;
        return Some(build_item_card(item, db));
    }
    if hitbox_id == "item:neutral" {
        return hero.neutral.as_ref().map(|it| build_item_card(it, db));
    }
    if hitbox_id == "item:tp" {
        return hero.teleport.as_ref().map(|it| build_item_card(it, db));
    }
    if hitbox_id == "hero:portrait" {
        return Some(build_hero_portrait_card(hero, db));
    }
    if hitbox_id == "hero:facet" {
        return Some(build_facet_card(hero, db));
    }
    if hitbox_id == "hero:talents" {
        return Some(build_talents_card(hero, db));
    }
    if hitbox_id == "hero:aghs" {
        return Some(build_aghs_card(hero, db));
    }
    if let Some(rest) = hitbox_id.strip_prefix("topbar:") {
        let mut parts = rest.split(':');
        let team = match parts.next()? {
            "radiant" => Team::Radiant,
            "dire" => Team::Dire,
            _ => return None,
        };
        let slot: u8 = parts.next()?.parse().ok()?;
        return build_topbar_card(team, slot, state, db);
    }
    None
}

/// Builds the collapsible fallback Hero Inspector drawer (always works even if
/// the streamer captures a windowed desktop or puts a webcam over the HUD).
pub fn build_inspector_panel(state: &LiveMatchState, db: &GameDatabase) -> InspectorPanel {
    let hero = &state.active_hero;
    let info = db.hero(&hero.name);
    let hero_name = info
        .map(|h| h.name_loc.clone())
        .unwrap_or_else(|| humanize_internal_name(&hero.name));
    let mode_note = match state.mode {
        MatchMode::PlayerPov => "Player POV — showing streamer's hero",
        MatchMode::Spectator => "Spectating — showing selected hero",
    };

    let mut body = vec![
        Widget::Text {
            content: mode_note.into(),
            tone: Some(Tone::Muted),
            bold: false,
            dim: true,
        },
        Widget::TagRow {
            tags: vec![
                StatusBadge {
                    label: if hero.has_scepter { "Scepter Owned" } else { "No Scepter" }.into(),
                    tone: if hero.has_scepter { Tone::Scepter } else { Tone::Muted },
                },
                StatusBadge {
                    label: if hero.has_shard { "Shard Owned" } else { "No Shard" }.into(),
                    tone: if hero.has_shard { Tone::Shard } else { Tone::Muted },
                },
            ],
        },
        Widget::Divider,
        Widget::Text {
            content: "Abilities".into(),
            tone: Some(Tone::Accent),
            bold: true,
            dim: false,
        },
    ];

    for ab in &hero.abilities {
        let ab_name = info
            .and_then(|h| h.abilities.get(&ab.name))
            .map(|a| a.name_loc.clone())
            .unwrap_or_else(|| humanize_internal_name(&ab.name));
        body.push(Widget::KeyValue {
            label: ab_name,
            value: if ab.level > 0 { format!("Lv. {}", ab.level) } else { "—".into() },
            tone: if ab.level > 0 { Some(Tone::Gold) } else { Some(Tone::Muted) },
        });
    }

    body.push(Widget::Divider);
    body.push(Widget::Text {
        content: "Items".into(),
        tone: Some(Tone::Accent),
        bold: true,
        dim: false,
    });
    for item in hero.inventory.iter().flatten() {
        let item_name = db
            .item(&item.name)
            .map(|i| i.name_loc.clone())
            .unwrap_or_else(|| humanize_internal_name(&item.name));
        body.push(Widget::KeyValue {
            label: item_name,
            value: item
                .charges
                .map(|c| format!("x{c}"))
                .unwrap_or_else(|| "Equipped".into()),
            tone: Some(Tone::Primary),
        });
    }
    if let Some(neutral) = &hero.neutral {
        let n = db
            .item(&neutral.name)
            .map(|i| i.name_loc.clone())
            .unwrap_or_else(|| humanize_internal_name(&neutral.name));
        body.push(Widget::KeyValue {
            label: "Neutral".into(),
            value: n,
            tone: Some(Tone::Shard),
        });
    }
    if let Some(tp) = &hero.teleport {
        let t = db
            .item(&tp.name)
            .map(|i| i.name_loc.clone())
            .unwrap_or_else(|| humanize_internal_name(&tp.name));
        body.push(Widget::KeyValue {
            label: "TP".into(),
            value: tp
                .charges
                .map(|c| format!("{t} (x{c})"))
                .unwrap_or(t),
            tone: Some(Tone::Muted),
        });
    }

    InspectorPanel {
        title: format!("{hero_name} (Lv. {})", hero.level),
        subtitle: Some("Hero Inspector".into()),
        body,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::datafeed::parse_herodata;
    use crate::gsi::{AbilityLive, HeroLiveState, ItemLive, SpectatorPlayer};

    #[test]
    fn ability_card_highlights_active_level_and_aghs_badges() {
        let hero_json = r#"{
            "result": {
                "name": "npc_dota_hero_juggernaut",
                "name_loc": "Juggernaut",
                "primary_attr": 1,
                "abilities": [{
                    "name": "juggernaut_blade_fury",
                    "name_loc": "Blade Fury",
                    "desc_loc": "Spin to win.",
                    "shard_loc": "Extra radius.",
                    "cooldowns": [42, 34, 26, 18],
                    "mana_costs": [120, 110, 100, 90],
                    "attributes": [{ "key": "damage", "header": "DAMAGE:", "value": "90 / 120 / 150 / 180" }]
                }]
            }
        }"#;
        let mut db = GameDatabase::default();
        db.heroes.insert("npc_dota_hero_juggernaut".into(), parse_herodata(hero_json).unwrap());

        let state = LiveMatchState {
            mode: MatchMode::Spectator,
            active_hero: HeroLiveState {
                name: "npc_dota_hero_juggernaut".into(),
                level: 12,
                has_shard: true,
                has_scepter: false,
                abilities: vec![AbilityLive {
                    name: "juggernaut_blade_fury".into(),
                    level: 3,
                    passive: false,
                    ultimate: false,
                    charges: None,
                }],
                inventory: [
                    Some(ItemLive { name: "item_phase_boots".into(), charges: None, item_level: None }),
                    None, None, None, None, None,
                ],
                ..Default::default()
            },
            top_bar: vec![SpectatorPlayer {
                team: Team::Dire,
                slot: 0,
                player_name: "Topson".into(),
                selected: false,
                alive: false,
                hero: HeroLiveState { name: "npc_dota_hero_pugna".into(), level: 15, ..Default::default() },
            }],
        };

        let card = build_card("ability:0", &state, &db).expect("ability card");
        assert_eq!(card.title, "Blade Fury");
        assert_eq!(card.badge.as_ref().unwrap().label, "Lv. 3");
        // Verify level 3 value "150" is bolded.
        let has_bold_150 = card.body.iter().any(|w| match w {
            Widget::RichText { spans } => spans.iter().any(|s| s.text == "150" && s.bold),
            _ => false,
        });
        assert!(has_bold_150);
        // Verify Shard is marked Owned.
        let has_shard_owned = card.body.iter().any(|w| match w {
            Widget::Header { title, badge, .. } => {
                title == "Aghanim's Shard"
                    && badge.as_ref().map(|b| b.label.as_str()) == Some("Owned")
            }
            _ => false,
        });
        assert!(has_shard_owned);

        // Top bar card works too.
        let tb = build_card("topbar:dire:0", &state, &db).expect("topbar card");
        assert!(tb.title.contains("Pugna"));

        // Inspector panel reflects mode.
        let ins = build_inspector_panel(&state, &db);
        assert!(ins.title.contains("Juggernaut"));
    }
}
