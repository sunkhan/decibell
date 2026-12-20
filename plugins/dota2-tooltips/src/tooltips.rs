//! Declarative tooltip card and Hero Inspector builders styled after Dota 2's
//! in-game tooltips (and the Dota 2 Tooltips Twitch extension).

use decibell_plugin_sdk::{
    InspectorPanel, OverlayCard, RichSpan, StatIcon, StatItem, StatusBadge, Tone, Widget,
};

use crate::datafeed::{humanize_internal_name, AbilityAttribute, GameDatabase};
use crate::gsi::{AbilityLive, HeroLiveState, ItemLive, LiveMatchState, MatchMode, Team};

fn span(text: impl Into<String>, bold: bool, dim: bool, tone: Option<Tone>) -> RichSpan {
    RichSpan {
        text: text.into(),
        bold,
        italic: false,
        dim,
        tone,
    }
}

fn italic_span(text: impl Into<String>, tone: Option<Tone>) -> RichSpan {
    RichSpan {
        text: text.into(),
        bold: false,
        italic: true,
        dim: false,
        tone,
    }
}

fn format_scaling_spans(values: &[String], active_level: u8, suffix: &str) -> Vec<RichSpan> {
    let active_idx = if active_level > 0 {
        Some(
            (active_level as usize)
                .saturating_sub(1)
                .min(values.len().saturating_sub(1)),
        )
    } else {
        None
    };
    let mut spans = Vec::with_capacity(values.len() * 2);
    for (i, v) in values.iter().enumerate() {
        if i > 0 {
            spans.push(span(" / ", false, false, Some(Tone::Muted)));
        }
        let is_active = active_idx == Some(i);
        let text = if !suffix.is_empty() && !v.ends_with(suffix) {
            format!("{v}{suffix}")
        } else {
            v.clone()
        };
        spans.push(span(
            text,
            is_active,
            false,
            if is_active {
                Some(Tone::Cooldown)
            } else {
                Some(Tone::Muted)
            },
        ));
    }
    spans
}

fn fmt_num(v: f32) -> String {
    if (v.fract()).abs() < 1e-3 {
        format!("{}", v.round() as i64)
    } else {
        format!("{v:.1}")
    }
}

fn format_float_scaling_spans(values: &[f32], active_level: u8, suffix: &str) -> Option<Vec<RichSpan>> {
    if values.is_empty() || values.iter().all(|&v| v <= 0.0) {
        return None;
    }
    let strs: Vec<String> = values.iter().map(|&v| fmt_num(v)).collect();
    // Collapse identical values like [15, 15, 15, 15] -> "15".
    if strs.iter().all(|s| s == &strs[0]) {
        let text = format!("{}{}", strs[0], suffix);
        return Some(vec![span(text, true, false, Some(Tone::Cooldown))]);
    }
    let active_idx = if active_level > 0 {
        Some(
            (active_level as usize)
                .saturating_sub(1)
                .min(strs.len() - 1),
        )
    } else {
        None
    };
    let mut spans = Vec::with_capacity(strs.len() * 2);
    for (i, s) in strs.iter().enumerate() {
        if i > 0 {
            spans.push(span(" / ", false, false, Some(Tone::Muted)));
        }
        let is_active = active_idx == Some(i);
        let text = if !suffix.is_empty() {
            format!("{s}{suffix}")
        } else {
            s.clone()
        };
        spans.push(span(
            text,
            is_active,
            false,
            if is_active {
                Some(Tone::Cooldown)
            } else {
                Some(Tone::Muted)
            },
        ));
    }
    Some(spans)
}

fn metadata_line(label: &str, value: impl Into<String>, value_tone: Tone, bold: bool) -> Widget {
    Widget::RichText {
        spans: vec![
            span(format!("{label}: "), false, false, Some(Tone::Muted)),
            span(value, bold, false, Some(value_tone)),
        ],
    }
}

fn is_all_zero(values: &[String]) -> bool {
    !values.is_empty() && values.iter().all(|v| v == "0" || v == "0%" || v == "0.0")
}

fn render_attribute_row(attr: &AbilityAttribute, level: u8) -> Widget {
    let mut spans = Vec::new();
    let header_upper = attr.header.to_ascii_uppercase();
    spans.push(span(format!("{header_upper}: "), false, false, Some(Tone::Muted)));
    let suffix = if attr.is_percentage { "%" } else { "" };
    spans.extend(format_scaling_spans(&attr.values, level, suffix));
    Widget::RichText { spans }
}

fn render_bonus_stat_row(attr: &AbilityAttribute, level: u8) -> Widget {
    let suffix = if attr.is_percentage { "%" } else { "" };
    let val_spans = format_scaling_spans(&attr.values, level, suffix);
    let mut spans = vec![span("+ ", true, false, Some(Tone::Positive))];
    spans.extend(val_spans);
    let label = attr.header.trim_start_matches('+').trim();
    if !label.is_empty() {
        spans.push(span(format!(" {label}"), false, false, Some(Tone::Primary)));
    }
    Widget::RichText { spans }
}

fn build_notes_panel(notes: &[String]) -> Widget {
    Widget::Panel {
        title: None,
        badge: None,
        tone: None,
        recessed: false,
        children: notes
            .iter()
            .map(|n| Widget::Text {
                content: n.clone(),
                tone: Some(Tone::Primary),
                bold: false,
                italic: false,
                dim: false,
            })
            .collect(),
    }
}

fn build_lore_panel(lore: &str) -> Widget {
    Widget::Panel {
        title: None,
        badge: None,
        tone: None,
        recessed: true,
        children: vec![Widget::RichText {
            spans: vec![italic_span(lore, Some(Tone::Muted))],
        }],
    }
}

fn build_ability_card(ab: &AbilityLive, hero: &HeroLiveState, db: &GameDatabase) -> OverlayCard {
    let info = db.ability(&hero.name, &ab.name);
    let title = info
        .map(|i| i.name_loc.clone())
        .unwrap_or_else(|| humanize_internal_name(&ab.name))
        .to_ascii_uppercase();
    let badge = Some(StatusBadge {
        label: format!("Level {}", ab.level),
        tone: Tone::Primary,
    });

    let mut body = Vec::new();
    let mut meta_lines = Vec::new();

    if let Some(info) = info {
        let behavior = info
            .behavior
            .as_deref()
            .or_else(|| ab.passive.then_some("Passive"));
        if let Some(b) = behavior {
            meta_lines.push(metadata_line("ABILITY", b, Tone::Primary, false));
        }
        if let Some(affects) = &info.affects {
            meta_lines.push(metadata_line("AFFECTS", affects, Tone::Primary, false));
        }
        if let Some(dt) = &info.damage_type {
            let tone = match dt.as_str() {
                "Pure" => Tone::Gold,
                "Magical" => Tone::Mana,
                _ => Tone::Warning,
            };
            meta_lines.push(metadata_line("DAMAGE TYPE", dt, tone, true));
        }
        if let Some(bkb) = &info.bkb_pierce {
            let (tone, bold) = if bkb == "Yes" {
                (Tone::Positive, true)
            } else {
                (Tone::Primary, false)
            };
            meta_lines.push(metadata_line("PIERCES DEBUFF IMMUNITY", bkb, tone, bold));
        }
        if let Some(disp) = &info.dispellable {
            meta_lines.push(metadata_line("DISPELLABLE", disp, Tone::Primary, false));
        }
    } else if ab.passive {
        meta_lines.push(metadata_line("ABILITY", "Passive", Tone::Primary, false));
    }

    if !meta_lines.is_empty() {
        body.push(Widget::VStack {
            gap: 2.0,
            children: meta_lines,
        });
        body.push(Widget::Divider);
    }

    if let Some(info) = info {
        if !info.desc_loc.is_empty() {
            body.push(Widget::Text {
                content: info.desc_loc.clone(),
                tone: Some(Tone::Primary),
                bold: false,
                italic: false,
                dim: false,
            });
        }

        let labelled: Vec<&AbilityAttribute> = info
            .attributes
            .iter()
            .filter(|a| !a.header.is_empty() && !a.values.is_empty() && !is_all_zero(&a.values))
            .take(8)
            .collect();
        if !labelled.is_empty() {
            body.push(Widget::VStack {
                gap: 2.0,
                children: labelled
                    .into_iter()
                    .map(|attr| render_attribute_row(attr, ab.level))
                    .collect(),
            });
        }

        let mut stats = Vec::new();
        if let Some(spans) = format_float_scaling_spans(&info.cooldowns, ab.level, "") {
            stats.push(StatItem {
                icon: StatIcon::Cooldown,
                spans,
            });
        }
        if let Some(spans) = format_float_scaling_spans(&info.mana_costs, ab.level, "") {
            stats.push(StatItem {
                icon: StatIcon::Mana,
                spans,
            });
        }
        if let Some(spans) = format_float_scaling_spans(&info.cast_ranges, ab.level, "") {
            stats.push(StatItem {
                icon: StatIcon::CastRange,
                spans,
            });
        }
        if let Some(charges) = ab.charges {
            stats.push(StatItem {
                icon: StatIcon::Charges,
                spans: vec![span(charges.to_string(), true, false, Some(Tone::Gold))],
            });
        }
        if !stats.is_empty() {
            body.push(Widget::StatRow { items: stats });
        }

        if !info.notes_loc.is_empty() {
            body.push(build_notes_panel(&info.notes_loc));
        }

        if !info.scepter_loc.is_empty() {
            body.push(Widget::Panel {
                title: Some("SCEPTER".into()),
                badge: Some(StatusBadge {
                    label: if hero.has_scepter {
                        "Owned"
                    } else {
                        "Not Owned"
                    }
                    .into(),
                    tone: if hero.has_scepter {
                        Tone::Positive
                    } else {
                        Tone::Muted
                    },
                }),
                tone: Some(Tone::Scepter),
                recessed: false,
                children: vec![Widget::Text {
                    content: info.scepter_loc.clone(),
                    tone: Some(Tone::Primary),
                    bold: false,
                    italic: false,
                    dim: !hero.has_scepter,
                }],
            });
        }
        if !info.shard_loc.is_empty() {
            body.push(Widget::Panel {
                title: Some("SHARD".into()),
                badge: Some(StatusBadge {
                    label: if hero.has_shard {
                        "Owned"
                    } else {
                        "Not Owned"
                    }
                    .into(),
                    tone: if hero.has_shard {
                        Tone::Positive
                    } else {
                        Tone::Muted
                    },
                }),
                tone: Some(Tone::Shard),
                recessed: false,
                children: vec![Widget::Text {
                    content: info.shard_loc.clone(),
                    tone: Some(Tone::Primary),
                    bold: false,
                    italic: false,
                    dim: !hero.has_shard,
                }],
            });
        }
        if !info.lore_loc.is_empty() {
            body.push(build_lore_panel(&info.lore_loc));
        }
    } else {
        body.push(Widget::Text {
            content: "Ability details will appear once patch data finishes loading.".into(),
            tone: Some(Tone::Muted),
            bold: false,
            italic: false,
            dim: true,
        });
    }

    OverlayCard {
        title,
        subtitle: None,
        badge,
        accent: None,
        header_meta: None,
        body,
    }
}

fn section_tone(header: &str) -> Tone {
    let lower = header.to_ascii_lowercase();
    if lower.starts_with("active") || lower.starts_with("use") || lower.starts_with("toggle") {
        Tone::Mana
    } else {
        Tone::Cooldown
    }
}

fn build_item_card(item: &ItemLive, db: &GameDatabase) -> OverlayCard {
    let info = db.item(&item.name);
    let title = info
        .map(|i| i.name_loc.clone())
        .unwrap_or_else(|| humanize_internal_name(&item.name))
        .to_ascii_uppercase();
    let header_meta = info.filter(|i| i.cost > 0).map(|i| StatItem {
        icon: StatIcon::Gold,
        spans: vec![span(i.cost.to_string(), true, false, Some(Tone::Gold))],
    });
    let badge = item.item_level.map(|lvl| StatusBadge {
        label: format!("Tier {lvl}"),
        tone: Tone::Accent,
    });

    let mut body = Vec::new();
    let lvl = item.item_level.unwrap_or(1);

    if let Some(info) = info {
        // Bonus stat lines (`+ 15 Strength`, `+ 24 Damage`, etc.) at the top.
        let bonus_attrs: Vec<&AbilityAttribute> = info
            .attributes
            .iter()
            .filter(|a| {
                a.header.trim_start().starts_with('+')
                    && !a.values.is_empty()
                    && !is_all_zero(&a.values)
            })
            .collect();
        if !bonus_attrs.is_empty() {
            body.push(Widget::VStack {
                gap: 2.0,
                children: bonus_attrs
                    .into_iter()
                    .map(|a| render_bonus_stat_row(a, lvl))
                    .collect(),
            });
        }

        // Structured Active / Passive sections.
        if !info.sections.is_empty() {
            for sec in &info.sections {
                if let Some(hdr) = &sec.header {
                    body.push(Widget::Panel {
                        title: Some(hdr.clone()),
                        badge: None,
                        tone: Some(section_tone(hdr)),
                        recessed: false,
                        children: if sec.body.is_empty() {
                            Vec::new()
                        } else {
                            vec![Widget::Text {
                                content: sec.body.clone(),
                                tone: Some(Tone::Primary),
                                bold: false,
                                italic: false,
                                dim: false,
                            }]
                        },
                    });
                } else if !sec.body.is_empty() {
                    body.push(Widget::Text {
                        content: sec.body.clone(),
                        tone: Some(Tone::Primary),
                        bold: false,
                        italic: false,
                        dim: false,
                    });
                }
            }
        } else if !info.desc_loc.is_empty() {
            body.push(Widget::Text {
                content: info.desc_loc.clone(),
                tone: Some(Tone::Primary),
                bold: false,
                italic: false,
                dim: false,
            });
        }

        let other_attrs: Vec<&AbilityAttribute> = info
            .attributes
            .iter()
            .filter(|a| {
                !a.header.is_empty()
                    && !a.header.trim_start().starts_with('+')
                    && !a.values.is_empty()
                    && !is_all_zero(&a.values)
            })
            .take(6)
            .collect();
        if !other_attrs.is_empty() {
            body.push(Widget::VStack {
                gap: 2.0,
                children: other_attrs
                    .into_iter()
                    .map(|a| render_attribute_row(a, lvl))
                    .collect(),
            });
        }

        let mut stats = Vec::new();
        if let Some(spans) = format_float_scaling_spans(&info.cooldowns, 1, "") {
            stats.push(StatItem {
                icon: StatIcon::Cooldown,
                spans,
            });
        }
        if let Some(spans) = format_float_scaling_spans(&info.mana_costs, 1, "") {
            stats.push(StatItem {
                icon: StatIcon::Mana,
                spans,
            });
        }
        if let Some(charges) = item.charges {
            stats.push(StatItem {
                icon: StatIcon::Charges,
                spans: vec![span(charges.to_string(), true, false, Some(Tone::Gold))],
            });
        }
        if !stats.is_empty() {
            body.push(Widget::StatRow { items: stats });
        }

        if !info.notes_loc.is_empty() {
            body.push(build_notes_panel(&info.notes_loc));
        }
        if !info.lore_loc.is_empty() {
            body.push(build_lore_panel(&info.lore_loc));
        }
    } else {
        if let Some(charges) = item.charges {
            body.push(Widget::StatRow {
                items: vec![StatItem {
                    icon: StatIcon::Charges,
                    spans: vec![span(charges.to_string(), true, false, Some(Tone::Gold))],
                }],
            });
        }
        body.push(Widget::Text {
            content: "Item details will appear once patch data finishes loading.".into(),
            tone: Some(Tone::Muted),
            bold: false,
            italic: false,
            dim: true,
        });
    }

    OverlayCard {
        title,
        subtitle: None,
        badge,
        accent: None,
        header_meta,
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
        label: if hero.has_scepter {
            "Scepter Owned"
        } else {
            "No Scepter"
        }
        .into(),
        tone: if hero.has_scepter {
            Tone::Scepter
        } else {
            Tone::Muted
        },
    });
    tags.push(StatusBadge {
        label: if hero.has_shard {
            "Shard Owned"
        } else {
            "No Shard"
        }
        .into(),
        tone: if hero.has_shard {
            Tone::Shard
        } else {
            Tone::Muted
        },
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
        accent: None,
        header_meta: None,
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
            body.push(Widget::Panel {
                title: Some(facet.title.clone()),
                badge: Some(StatusBadge {
                    label: "Facet".into(),
                    tone: Tone::Facet,
                }),
                tone: Some(Tone::Facet),
                recessed: false,
                children: if facet.description.is_empty() {
                    Vec::new()
                } else {
                    vec![Widget::Text {
                        content: facet.description.clone(),
                        tone: Some(Tone::Primary),
                        bold: false,
                        italic: false,
                        dim: false,
                    }]
                },
            });
        }
        if let Some(innate) = h.innate_name.as_ref().and_then(|k| h.abilities.get(k)) {
            body.push(Widget::Panel {
                title: Some(innate.name_loc.clone()),
                badge: Some(StatusBadge {
                    label: "Innate".into(),
                    tone: Tone::Positive,
                }),
                tone: Some(Tone::Positive),
                recessed: false,
                children: if innate.desc_loc.is_empty() {
                    Vec::new()
                } else {
                    vec![Widget::Text {
                        content: innate.desc_loc.clone(),
                        tone: Some(Tone::Primary),
                        bold: false,
                        italic: false,
                        dim: false,
                    }]
                },
            });
        }
    }
    if body.is_empty() {
        body.push(Widget::Text {
            content: "Facet and innate details are loading.".into(),
            tone: Some(Tone::Muted),
            bold: false,
            italic: false,
            dim: true,
        });
    }
    OverlayCard {
        title: "FACET & INNATE".into(),
        subtitle: Some(
            info.map(|h| h.name_loc.clone())
                .unwrap_or_else(|| humanize_internal_name(&hero.name)),
        ),
        badge: None,
        accent: Some(Tone::Facet),
        header_meta: None,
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
        body.push(Widget::ChoiceRow {
            center_label: lvl.to_string(),
            left: left_label,
            right: right_label,
            left_active: left_picked,
            right_active: right_picked,
        });
    }
    OverlayCard {
        title: "TALENT TREE".into(),
        subtitle: Some(
            info.map(|h| h.name_loc.clone())
                .unwrap_or_else(|| humanize_internal_name(&hero.name)),
        ),
        badge: None,
        accent: Some(Tone::Facet),
        header_meta: None,
        body,
    }
}

fn build_aghs_card(hero: &HeroLiveState, db: &GameDatabase) -> OverlayCard {
    let info = db.hero(&hero.name);
    let mut body = Vec::new();

    if let Some(h) = info {
        for ab in h.abilities.values() {
            if !ab.scepter_loc.is_empty() {
                body.push(Widget::Panel {
                    title: Some(format!("Scepter — {}", ab.name_loc)),
                    badge: Some(StatusBadge {
                        label: if hero.has_scepter {
                            "Owned"
                        } else {
                            "Not Owned"
                        }
                        .into(),
                        tone: if hero.has_scepter {
                            Tone::Positive
                        } else {
                            Tone::Muted
                        },
                    }),
                    tone: Some(Tone::Scepter),
                    recessed: false,
                    children: vec![Widget::Text {
                        content: ab.scepter_loc.clone(),
                        tone: Some(Tone::Primary),
                        bold: false,
                        italic: false,
                        dim: !hero.has_scepter,
                    }],
                });
            }
            if !ab.shard_loc.is_empty() {
                body.push(Widget::Panel {
                    title: Some(format!("Shard — {}", ab.name_loc)),
                    badge: Some(StatusBadge {
                        label: if hero.has_shard {
                            "Owned"
                        } else {
                            "Not Owned"
                        }
                        .into(),
                        tone: if hero.has_shard {
                            Tone::Positive
                        } else {
                            Tone::Muted
                        },
                    }),
                    tone: Some(Tone::Shard),
                    recessed: false,
                    children: vec![Widget::Text {
                        content: ab.shard_loc.clone(),
                        tone: Some(Tone::Primary),
                        bold: false,
                        italic: false,
                        dim: !hero.has_shard,
                    }],
                });
            }
        }
    }

    if body.is_empty() {
        body.push(Widget::Text {
            content: "No Aghanim's upgrade details loaded yet.".into(),
            tone: Some(Tone::Muted),
            bold: false,
            italic: false,
            dim: true,
        });
    }

    OverlayCard {
        title: "AGHANIM'S UPGRADES".into(),
        subtitle: Some(
            info.map(|h| h.name_loc.clone())
                .unwrap_or_else(|| humanize_internal_name(&hero.name)),
        ),
        badge: None,
        accent: Some(Tone::Scepter),
        header_meta: None,
        body,
    }
}

fn build_topbar_card(
    team: Team,
    slot: u8,
    state: &LiveMatchState,
    db: &GameDatabase,
) -> Option<OverlayCard> {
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
        tone: if p.alive {
            Tone::Positive
        } else {
            Tone::Danger
        },
    }];
    if p.hero.has_scepter {
        tags.push(StatusBadge {
            label: "Scepter".into(),
            tone: Tone::Scepter,
        });
    }
    if p.hero.has_shard {
        tags.push(StatusBadge {
            label: "Shard".into(),
            tone: Tone::Shard,
        });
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
        accent: Some(match team {
            Team::Radiant => Tone::Positive,
            Team::Dire => Tone::Danger,
        }),
        header_meta: None,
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

/// Builds the collapsible fallback Hero Inspector drawer.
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
            italic: false,
            dim: true,
        },
        Widget::TagRow {
            tags: vec![
                StatusBadge {
                    label: if hero.has_scepter {
                        "Scepter Owned"
                    } else {
                        "No Scepter"
                    }
                    .into(),
                    tone: if hero.has_scepter {
                        Tone::Scepter
                    } else {
                        Tone::Muted
                    },
                },
                StatusBadge {
                    label: if hero.has_shard {
                        "Shard Owned"
                    } else {
                        "No Shard"
                    }
                    .into(),
                    tone: if hero.has_shard {
                        Tone::Shard
                    } else {
                        Tone::Muted
                    },
                },
            ],
        },
        Widget::Divider,
        Widget::Text {
            content: "Abilities".into(),
            tone: Some(Tone::Accent),
            bold: true,
            italic: false,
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
            value: if ab.level > 0 {
                format!("Lv. {}", ab.level)
            } else {
                "—".into()
            },
            tone: if ab.level > 0 {
                Some(Tone::Gold)
            } else {
                Some(Tone::Muted)
            },
        });
    }

    body.push(Widget::Divider);
    body.push(Widget::Text {
        content: "Items".into(),
        tone: Some(Tone::Accent),
        bold: true,
        italic: false,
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
            value: tp.charges.map(|c| format!("{t} (x{c})")).unwrap_or(t),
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
                    "lore_loc": "A fierce blade.",
                    "shard_loc": "Extra radius.",
                    "behavior": 4,
                    "target_team": 2,
                    "target_type": 19,
                    "damage": 2,
                    "immunity": 4,
                    "dispellable": 3,
                    "cooldowns": [42, 34, 26, 18],
                    "mana_costs": [120, 110, 100, 90],
                    "attributes": [{ "key": "damage", "header": "DAMAGE:", "value": "90 / 120 / 150 / 180" }]
                }]
            }
        }"#;
        let mut db = GameDatabase::default();
        db.heroes.insert(
            "npc_dota_hero_juggernaut".into(),
            parse_herodata(hero_json).unwrap(),
        );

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
                    Some(ItemLive {
                        name: "item_phase_boots".into(),
                        charges: None,
                        item_level: None,
                    }),
                    None,
                    None,
                    None,
                    None,
                    None,
                ],
                ..Default::default()
            },
            top_bar: vec![SpectatorPlayer {
                team: Team::Dire,
                slot: 0,
                player_name: "Topson".into(),
                selected: false,
                alive: false,
                hero: HeroLiveState {
                    name: "npc_dota_hero_pugna".into(),
                    level: 15,
                    ..Default::default()
                },
            }],
        };

        let card = build_card("ability:0", &state, &db).expect("ability card");
        assert_eq!(card.title, "BLADE FURY");
        assert_eq!(card.badge.as_ref().unwrap().label, "Level 3");

        // Verify level 3 value "150" is bolded inside the attributes VStack.
        let has_bold_150 = card.body.iter().any(|w| match w {
            Widget::VStack { children, .. } => children.iter().any(|c| match c {
                Widget::RichText { spans } => spans.iter().any(|s| s.text == "150" && s.bold),
                _ => false,
            }),
            Widget::RichText { spans } => spans.iter().any(|s| s.text == "150" && s.bold),
            _ => false,
        });
        assert!(has_bold_150);

        // Verify Cooldown/Mana StatRow is present.
        assert!(card.body.iter().any(|w| matches!(w, Widget::StatRow { .. })));

        // Verify Shard panel is marked Owned.
        let has_shard_owned = card.body.iter().any(|w| match w {
            Widget::Panel {
                title, badge, ..
            } => {
                title.as_deref() == Some("SHARD")
                    && badge.as_ref().map(|b| b.label.as_str()) == Some("Owned")
            }
            _ => false,
        });
        assert!(has_shard_owned);

        // Verify lore panel is recessed italic.
        let has_lore = card.body.iter().any(|w| match w {
            Widget::Panel {
                recessed: true,
                children,
                ..
            } => children.iter().any(|c| match c {
                Widget::RichText { spans } => spans.iter().any(|s| s.italic && s.text.contains("fierce")),
                _ => false,
            }),
            _ => false,
        });
        assert!(has_lore);

        // Talent tree emits 4 ChoiceRows.
        let talents = build_card("hero:talents", &state, &db).expect("talents");
        assert_eq!(
            talents
                .body
                .iter()
                .filter(|w| matches!(w, Widget::ChoiceRow { .. }))
                .count(),
            4
        );

        // Top bar card works too.
        let tb = build_card("topbar:dire:0", &state, &db).expect("topbar card");
        assert!(tb.title.contains("Pugna"));

        // Inspector panel reflects mode.
        let ins = build_inspector_panel(&state, &db);
        assert!(ins.title.contains("Juggernaut"));
    }
}
