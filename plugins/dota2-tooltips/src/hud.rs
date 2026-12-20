//! Dota 2 Panorama HUD hitbox layout (`panorama_height_anchored`, 1080p ref).
//!
//! Because Valve's Panorama UI scales strictly from viewport height, these
//! offsets align across 16:9, 16:10, 21:9, and 4:3 without needing to know the
//! viewer's window or monitor resolution.

use decibell_plugin_sdk::{Anchor, AnchorOrigin, Hitbox};

use crate::datafeed::{humanize_internal_name, GameDatabase};
use crate::gsi::{LiveMatchState, MatchMode, Team};

pub const REF_HEIGHT: f32 = 1080.0;

fn bottom(dx: f32, dy: f32, w: f32, h: f32) -> Anchor {
    Anchor::PanoramaHeightAnchored {
        ref_height: REF_HEIGHT,
        origin: AnchorOrigin::BottomCenter,
        dx,
        dy,
        w,
        h,
    }
}

fn top(dx: f32, dy: f32, w: f32, h: f32) -> Anchor {
    Anchor::PanoramaHeightAnchored {
        ref_height: REF_HEIGHT,
        origin: AnchorOrigin::TopCenter,
        dx,
        dy,
        w,
        h,
    }
}

/// Builds all active hover hitboxes for the current [`LiveMatchState`].
pub fn build_hitboxes(state: &LiveMatchState, db: &GameDatabase) -> Vec<Hitbox> {
    let mut hitboxes = Vec::with_capacity(32);
    let hero = &state.active_hero;
    let hero_info = db.hero(&hero.name);

    // Collect visible ability-bar entries while excluding the hero's innate
    // (which lives in the facet/innate badge, not as an ability slot).
    // Preserve original indices so `ability:{orig_idx}` matches `hero.abilities`.
    let innate_name = hero_info.and_then(|h| h.innate_name.as_deref());
    let bar_abilities: Vec<(usize, &crate::gsi::AbilityLive)> = hero
        .abilities
        .iter()
        .enumerate()
        .filter(|(_, ab)| innate_name != Some(ab.name.as_str()))
        .collect();
    let ab_count = bar_abilities.len().min(6);
    let (half_expand, slot_w, step) = match ab_count {
        0..=4 => (0.0, 58.0, 65.0),
        5 => (32.0, 58.0, 65.0),
        _ => (44.0, 52.0, 58.0),
    };
    let ab_start_dx = -136.0 - half_expand;

    // Hero portrait, talent tree button, facet/innate badge, Aghs indicator.
    hitboxes.push(Hitbox {
        id: "hero:portrait".into(),
        label: Some(
            hero_info
                .map(|h| h.name_loc.clone())
                .unwrap_or_else(|| humanize_internal_name(&hero.name)),
        ),
        anchor: bottom(-420.0 - half_expand, -145.0, 158.0, 145.0),
        layer: 0,
        card: None,
    });
    hitboxes.push(Hitbox {
        id: "hero:talents".into(),
        label: Some("Talents".into()),
        anchor: bottom(-246.0 - half_expand, -138.0, 60.0, 60.0),
        layer: 1,
        card: None,
    });
    hitboxes.push(Hitbox {
        id: "hero:facet".into(),
        label: Some("Facet & Innate".into()),
        anchor: bottom(-182.0 - half_expand, -138.0, 40.0, 58.0),
        layer: 2,
        card: None,
    });
    hitboxes.push(Hitbox {
        id: "hero:aghs".into(),
        label: Some("Aghanim's Upgrades".into()),
        anchor: bottom(122.0 + half_expand, -138.0, 44.0, 60.0),
        layer: 1,
        card: None,
    });

    // Dynamic ability bar (adapts to 4-, 5-, 6-slot heroes cleanly).
    for (bar_idx, (orig_idx, ab)) in bar_abilities.into_iter().take(ab_count).enumerate() {
        let label = hero_info
            .and_then(|h| h.abilities.get(&ab.name))
            .map(|a| a.name_loc.clone())
            .unwrap_or_else(|| humanize_internal_name(&ab.name));
        hitboxes.push(Hitbox {
            id: format!("ability:{orig_idx}"),
            label: Some(label),
            anchor: bottom(ab_start_dx + (bar_idx as f32) * step, -136.0, slot_w, 58.0),
            layer: 1,
            card: None,
        });
    }

    // Inventory (3x2 grid: slot0..5).
    for (idx, slot) in hero.inventory.iter().enumerate() {
        let Some(item) = slot else {
            continue;
        };
        let col = (idx % 3) as f32;
        let row = (idx / 3) as f32;
        let label = db
            .item(&item.name)
            .map(|it| it.name_loc.clone())
            .unwrap_or_else(|| humanize_internal_name(&item.name));
        hitboxes.push(Hitbox {
            id: format!("item:slot{idx}"),
            label: Some(label),
            anchor: bottom(181.0 + half_expand + col * 67.0, -138.0 + row * 49.0, 60.0, 45.0),
            layer: 1,
            card: None,
        });
    }

    // Backpack (3x1 row: slot6..8).
    for (idx, slot) in hero.backpack.iter().enumerate() {
        let Some(item) = slot else {
            continue;
        };
        let label = db
            .item(&item.name)
            .map(|it| it.name_loc.clone())
            .unwrap_or_else(|| humanize_internal_name(&item.name));
        hitboxes.push(Hitbox {
            id: format!("item:backpack{idx}"),
            label: Some(label),
            anchor: bottom(181.0 + half_expand + (idx as f32) * 67.0, -40.0, 60.0, 33.0),
            layer: 1,
            card: None,
        });
    }

    // Neutral item slot.
    if let Some(item) = &hero.neutral {
        let label = db
            .item(&item.name)
            .map(|it| it.name_loc.clone())
            .unwrap_or_else(|| humanize_internal_name(&item.name));
        hitboxes.push(Hitbox {
            id: "item:neutral".into(),
            label: Some(label),
            anchor: bottom(382.0 + half_expand, -104.0, 44.0, 44.0),
            layer: 1,
            card: None,
        });
    }

    // TP scroll slot.
    if let Some(item) = &hero.teleport {
        let label = db
            .item(&item.name)
            .map(|it| it.name_loc.clone())
            .unwrap_or_else(|| humanize_internal_name(&item.name));
        hitboxes.push(Hitbox {
            id: "item:tp".into(),
            label: Some(label),
            anchor: bottom(382.0 + half_expand, -58.0, 44.0, 44.0),
            layer: 1,
            card: None,
        });
    }

    // Spectator top bar: 5 Radiant left of clock, 5 Dire right of clock.
    if state.mode == MatchMode::Spectator {
        for p in &state.top_bar {
            let slot = (p.slot as usize).min(4);
            let label = db
                .hero(&p.hero.name)
                .map(|h| h.name_loc.clone())
                .unwrap_or_else(|| humanize_internal_name(&p.hero.name));
            let (team_str, dx) = match p.team {
                Team::Radiant => ("radiant", -96.0 - ((5 - slot) as f32) * 64.0 + 2.0),
                Team::Dire => ("dire", 96.0 + (slot as f32) * 64.0),
            };
            hitboxes.push(Hitbox {
                id: format!("topbar:{team_str}:{slot}"),
                label: Some(label),
                anchor: top(dx, 0.0, 62.0, 38.0),
                layer: 1,
                card: None,
            });
        }
    }

    hitboxes
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gsi::{AbilityLive, HeroLiveState, ItemLive, SpectatorPlayer};

    #[test]
    fn builds_hitboxes_for_4_and_6_slot_heroes_and_spectator_topbar() {
        let db = GameDatabase::default();
        let mut state = LiveMatchState {
            mode: MatchMode::Spectator,
            active_hero: HeroLiveState {
                name: "npc_dota_hero_invoker".into(),
                level: 18,
                abilities: (0..6)
                    .map(|i| AbilityLive {
                        name: format!("ab_{i}"),
                        level: 1,
                        passive: false,
                        ultimate: i == 5,
                        charges: None,
                    })
                    .collect(),
                inventory: [
                    Some(ItemLive { name: "item_blink".into(), charges: None, item_level: None }),
                    None, None, None, None, None,
                ],
                backpack: [None, None, None],
                teleport: Some(ItemLive { name: "item_tpscroll".into(), charges: Some(2), item_level: None }),
                neutral: Some(ItemLive { name: "item_broom_handle".into(), charges: None, item_level: Some(1) }),
                ..Default::default()
            },
            top_bar: vec![
                SpectatorPlayer {
                    team: Team::Radiant,
                    slot: 0,
                    player_name: "R1".into(),
                    selected: true,
                    alive: true,
                    hero: HeroLiveState { name: "npc_dota_hero_invoker".into(), level: 18, ..Default::default() },
                },
                SpectatorPlayer {
                    team: Team::Dire,
                    slot: 0,
                    player_name: "D1".into(),
                    selected: false,
                    alive: true,
                    hero: HeroLiveState { name: "npc_dota_hero_pugna".into(), level: 15, ..Default::default() },
                },
            ],
        };

        let hbs = build_hitboxes(&state, &db);
        let ids: Vec<&str> = hbs.iter().map(|h| h.id.as_str()).collect();
        for expected in [
            "hero:portrait",
            "hero:facet",
            "hero:talents",
            "hero:aghs",
            "ability:0",
            "ability:5",
            "item:slot0",
            "item:neutral",
            "item:tp",
            "topbar:radiant:0",
            "topbar:dire:0",
        ] {
            assert!(ids.contains(&expected), "missing {expected} in {ids:?}");
        }
        assert!(!ids.contains(&"item:slot1"));

        // Player POV omits top bar hitboxes.
        state.mode = MatchMode::PlayerPov;
        let pov_hbs = build_hitboxes(&state, &db);
        assert!(pov_hbs.iter().all(|h| !h.id.starts_with("topbar:")));
    }
}
