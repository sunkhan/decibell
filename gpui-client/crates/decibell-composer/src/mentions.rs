//! `@` mention autocomplete for community channel composers.

use std::collections::HashMap;
use std::ops::Range;
use std::rc::Rc;

use decibell_common::{UserAvatar, display_name, person_name_color, user_name};
use decibell_model::stores::permissions::perm;
use decibell_model::{ChannelId, Model, ServerId, Uid};
use decibell_ui::{ActiveTheme as _, FontRole, Icon, IconName, Label};
use gpui::{AnyElement, App, Hsla, MouseButton, SharedString, Window, div, prelude::*, px};

/// One selectable mention item in the autocomplete popup.
#[derive(Clone, Debug, PartialEq)]
pub enum MentionCandidate {
    User {
        uid: Uid,
        display: SharedString,
        account: SharedString,
        name_color: Hsla,
    },
    Role {
        id: i64,
        name: SharedString,
        color: Option<Hsla>,
    },
    Everyone,
    Here,
}

impl MentionCandidate {
    /// Human-readable `@name` shown inside the composer text box (never exposes numeric UIDs).
    pub fn display_token(&self) -> String {
        match self {
            MentionCandidate::User { display, .. } => format!("@{display}"),
            MentionCandidate::Role { name, .. } => format!("@{name}"),
            MentionCandidate::Everyone => "@everyone".to_string(),
            MentionCandidate::Here => "@here".to_string(),
        }
    }

    /// Text inserted into the composer input box when the user picks this candidate.
    pub fn insert_text(&self) -> String {
        format!("{} ", self.display_token())
    }

    /// Canonical wire token (`<@uid>` / `<@&role_id>`) sent over the network, or `None` when
    /// `display_token()` is already canonical (`@everyone` / `@here`).
    pub fn canonical_token(&self) -> Option<String> {
        match self {
            MentionCandidate::User { uid, .. } => Some(format!("<@{uid}>")),
            MentionCandidate::Role { id, .. } => Some(format!("<@&{id}>")),
            MentionCandidate::Everyone | MentionCandidate::Here => None,
        }
    }
}

/// Finds non-overlapping byte ranges of resolved `@DisplayName` / `@RoleName` mentions in `text`,
/// skipping fenced code blocks and inline code, with longest-match priority and word boundaries.
pub fn find_resolved_mention_ranges(text: &str, resolved: &HashMap<String, String>) -> Vec<(Range<usize>, String)> {
    if resolved.is_empty() || !text.as_bytes().contains(&b'@') {
        return Vec::new();
    }
    let mut keys: Vec<(&str, &str)> = resolved
        .iter()
        .filter(|(k, _)| k.starts_with('@') && k.len() > 1)
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    if keys.is_empty() {
        return Vec::new();
    }
    // Longest keys first so `@Dark King` wins over `@Dark`.
    keys.sort_by(|a, b| b.0.len().cmp(&a.0.len()).then_with(|| a.0.cmp(b.0)));

    let bytes = text.as_bytes();
    let is_word = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    let mut out = Vec::new();
    let mut i = 0;
    let mut in_fence = false;
    let mut in_inline = false;
    while i < bytes.len() {
        if !in_inline && i + 2 < bytes.len() && bytes[i] == b'`' && bytes[i + 1] == b'`' && bytes[i + 2] == b'`' {
            in_fence = !in_fence;
            i += 3;
            continue;
        }
        if !in_fence && bytes[i] == b'`' {
            in_inline = !in_inline;
            i += 1;
            continue;
        }
        if !in_fence && !in_inline && bytes[i] == b'@' {
            let prev_ok = i == 0 || (!is_word(bytes[i - 1]) && bytes[i - 1] != b'<');
            if prev_ok {
                let rest = &text[i..];
                if let Some((key, canonical)) = keys.iter().find(|(k, _)| {
                    rest.starts_with(*k)
                        && bytes.get(i + k.len()).is_none_or(|&next| !is_word(next))
                }) {
                    let end = i + key.len();
                    out.push((i..end, (*canonical).to_string()));
                    i = end;
                    continue;
                }
            }
        }
        i += 1;
    }
    out
}

/// Converts human-readable `@DisplayName` / `@RoleName` mentions back into canonical wire tokens
/// (`<@uid>` / `<@&role_id>`) using `resolved`, leaving code spans and unmatched `@` text intact.
pub fn serialize_mentions(text: &str, resolved: &HashMap<String, String>) -> String {
    let matches = find_resolved_mention_ranges(text, resolved);
    if matches.is_empty() {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0;
    for (range, canonical) in matches {
        out.push_str(&text[cursor..range.start]);
        out.push_str(&canonical);
        cursor = range.end;
    }
    out.push_str(&text[cursor..]);
    out
}

/// Converts canonical `<@uid>` / `<@&role_id>` wire mentions in a restored draft into readable
/// `@DisplayName` / `@RoleName` text for the composer input, returning `(display_text, map)`.
pub fn humanize_mentions(
    text: &str,
    server: Option<ServerId>,
    cx: &App,
) -> (String, HashMap<String, String>) {
    let Some(server) = server else {
        return (text.to_string(), HashMap::new());
    };
    if !text.contains("<@") {
        return (text.to_string(), HashMap::new());
    }
    let Some(model) = cx.try_global::<Model>() else {
        return (text.to_string(), HashMap::new());
    };
    let Some(community) = model.community(server, cx) else {
        return (text.to_string(), HashMap::new());
    };

    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut map = HashMap::new();
    let mut cursor = 0;
    let mut i = 0;
    let mut in_fence = false;
    let mut in_inline = false;

    while i < bytes.len() {
        if !in_inline && i + 2 < bytes.len() && bytes[i] == b'`' && bytes[i + 1] == b'`' && bytes[i + 2] == b'`' {
            in_fence = !in_fence;
            i += 3;
            continue;
        }
        if !in_fence && bytes[i] == b'`' {
            in_inline = !in_inline;
            i += 1;
            continue;
        }
        if !in_fence && !in_inline && i + 3 < bytes.len() && bytes[i] == b'<' && bytes[i + 1] == b'@' {
            let is_role = bytes[i + 2] == b'&';
            let num_start = if is_role { i + 3 } else { i + 2 };
            let mut j = num_start;
            while j < bytes.len() && bytes[j].is_ascii_digit() {
                j += 1;
            }
            if j > num_start && j < bytes.len() && bytes[j] == b'>' {
                let raw_token = &text[i..=j];
                let resolved_display = if is_role {
                    text[num_start..j]
                        .parse::<i64>()
                        .ok()
                        .and_then(|rid| community.roles.read(cx).list().iter().find(|r| r.id == rid).map(|r| r.name.clone()))
                } else {
                    text[num_start..j].parse::<Uid>().ok().and_then(|uid| {
                        let fallback = community
                            .roster
                            .read(cx)
                            .member(uid)
                            .map(|m| m.username.clone())
                            .unwrap_or_default();
                        let shown = display_name(Some(server), uid, &fallback, cx);
                        (!shown.is_empty()).then_some(shown)
                    })
                };
                if let Some(name) = resolved_display {
                    let display_tok = format!("@{name}");
                    out.push_str(&text[cursor..i]);
                    out.push_str(&display_tok);
                    map.insert(display_tok, raw_token.to_string());
                    cursor = j + 1;
                    i = j + 1;
                    continue;
                }
            }
        }
        i += 1;
    }
    out.push_str(&text[cursor..]);
    (out, map)
}

/// Detects an active `@query` mention trigger immediately before `caret` (byte offset).
/// Returns `Some((at_offset, query))` when outside code blocks/inline code and `@` is at a word
/// boundary.
pub fn active_mention_query(text: &str, caret: usize) -> Option<(usize, &str)> {
    let caret = caret.min(text.len());
    if !text.is_char_boundary(caret) || caret == 0 {
        return None;
    }
    let before = &text[..caret];
    // Do not trigger inside an unclosed fenced code block or unclosed inline backtick.
    if inside_code(before) {
        return None;
    }
    let bytes = before.as_bytes();
    let mut i = bytes.len();
    while i > 0 {
        let b = bytes[i - 1];
        if b == b'@' {
            let at = i - 1;
            // Reject mid-word `@` (e.g. `foo@bar`).
            if at > 0 {
                let prev = bytes[at - 1];
                if prev.is_ascii_alphanumeric() || prev == b'_' || prev == b'<' {
                    return None;
                }
            }
            let query = &before[at + 1..];
            if query.len() > 32 {
                return None;
            }
            return Some((at, query));
        }
        if b.is_ascii_whitespace() || matches!(b, b'<' | b'>' | b'`') {
            return None;
        }
        i -= 1;
    }
    None
}

fn inside_code(before: &str) -> bool {
    let b = before.as_bytes();
    let mut i = 0;
    let mut in_fence = false;
    let mut in_inline = false;
    while i < b.len() {
        if !in_inline && i + 2 < b.len() && b[i] == b'`' && b[i + 1] == b'`' && b[i + 2] == b'`' {
            in_fence = !in_fence;
            i += 3;
            continue;
        }
        if !in_fence && b[i] == b'`' {
            in_inline = !in_inline;
        }
        i += 1;
    }
    in_fence || in_inline
}

/// Builds up to 10 matching mention candidates for a community channel.
pub fn candidates(server: ServerId, channel: &ChannelId, query: &str, cx: &App) -> Vec<MentionCandidate> {
    let Some(model) = cx.try_global::<Model>() else {
        return Vec::new();
    };
    let Some(community) = model.community(server, cx) else {
        return Vec::new();
    };
    let q = query.trim().to_ascii_lowercase();
    let can_everyone = model.channel_permission(server, channel, perm::MENTION_EVERYONE, cx);

    let mut out = Vec::with_capacity(10);

    // 1. Matching members (starts-with prioritized over contains).
    let roster = community.roster.read(cx);
    let mut scored_users: Vec<(u8, SharedString, MentionCandidate)> = Vec::new();
    for m in roster.members().values() {
        let shown = display_name(Some(server), m.uid, &m.username, cx);
        let account = user_name(m.uid, &m.username, cx);
        let rank = if q.is_empty() {
            1
        } else {
            let sl = shown.to_ascii_lowercase();
            let al = account.to_ascii_lowercase();
            if sl.starts_with(&q) || al.starts_with(&q) {
                0
            } else if sl.contains(&q) || al.contains(&q) {
                1
            } else {
                continue;
            }
        };
        let name_color = person_name_color(Some(server), m.uid, cx);
        scored_users.push((
            rank,
            shown.to_ascii_lowercase().into(),
            MentionCandidate::User {
                uid: m.uid,
                display: shown,
                account,
                name_color,
            },
        ));
    }
    scored_users.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    for (_, _, item) in scored_users.into_iter().take(7) {
        out.push(item);
    }

    // 2. Mentionable roles (or all non-default roles if user has PERM_MENTION_EVERYONE).
    let roles = community.roles.read(cx);
    let mut scored_roles: Vec<(u8, i32, MentionCandidate)> = Vec::new();
    for r in roles.list() {
        if r.is_default || (!r.mentionable && !can_everyone) {
            continue;
        }
        let rl = r.name.to_ascii_lowercase();
        let rank = if q.is_empty() {
            1
        } else if rl.starts_with(&q) {
            0
        } else if rl.contains(&q) {
            1
        } else {
            continue;
        };
        scored_roles.push((
            rank,
            -r.position,
            MentionCandidate::Role {
                id: r.id,
                name: r.name.clone(),
                color: (r.color != 0).then(|| gpui::rgb(r.color as u32).into()),
            },
        ));
    }
    scored_roles.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    for (_, _, item) in scored_roles.into_iter().take(3) {
        if out.len() < 10 {
            out.push(item);
        }
    }

    // 3. @everyone and @here (only if permitted).
    if can_everyone {
        if (q.is_empty() || "everyone".starts_with(&q) || "everyone".contains(&q)) && out.len() < 10 {
            out.push(MentionCandidate::Everyone);
        }
        if (q.is_empty() || "here".starts_with(&q) || "here".contains(&q)) && out.len() < 10 {
            out.push(MentionCandidate::Here);
        }
    }

    out
}

/// Renders the mention autocomplete popup card anchored above the composer.
pub fn render_popup(
    items: &[MentionCandidate],
    selected: usize,
    on_pick: Rc<dyn Fn(usize, &mut Window, &mut App)>,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let bg = theme.color_bg_light;
    let border = theme.color_border;
    let hover = theme.color_surface_hover;
    let active = theme.color_accent_soft;
    let accent = theme.color_accent_bright;
    let bright = theme.color_text_bright;
    let muted = theme.color_text_muted;
    let radius_lg = theme.radius_lg;
    let radius_sm = theme.radius_sm;
    let shadow = theme.shadow_float.clone();

    let mut list = div()
        .id("mention-autocomplete")
        .occlude()
        .w(px(320.))
        .max_w_full()
        .flex()
        .flex_col()
        .p_1p5()
        .gap_0p5()
        .rounded(radius_lg)
        .border_1()
        .border_color(border)
        .bg(bg)
        .shadow(shadow)
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation());

    for (idx, item) in items.iter().enumerate() {
        let is_selected = idx == selected;
        let pick = on_pick.clone();
        let row = div()
            .id(("mention-item", idx))
            .flex()
            .items_center()
            .justify_between()
            .gap_2()
            .px_2p5()
            .py_1p5()
            .rounded(radius_sm)
            .cursor_pointer()
            .when(is_selected, |d| d.bg(active))
            .when(!is_selected, |d| d.hover(move |s| s.bg(hover)))
            .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                cx.stop_propagation();
                window.prevent_default();
                pick(idx, window, cx);
            });

        let row = match item {
            MentionCandidate::User { uid, display, account, name_color } => row
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .min_w_0()
                        .child(UserAvatar::new(*uid, account.clone(), 22.))
                        .child(
                            Label::new(display.clone())
                                .font(FontRole::Channel)
                                .size(13.)
                                .weight(500.)
                                .color(*name_color)
                                .truncate(),
                        ),
                )
                .child(Label::new(format!("@{account}")).size(11.5).color(muted).nowrap()),
            MentionCandidate::Role { name, color, .. } => {
                let dot_color = color.unwrap_or(accent);
                row.child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .min_w_0()
                        .child(div().size(px(10.)).rounded_full().bg(dot_color).flex_none())
                        .child(
                            Label::new(format!("@{name}"))
                                .font(FontRole::Channel)
                                .size(13.)
                                .weight(500.)
                                .color(color.unwrap_or(bright))
                                .truncate(),
                        ),
                )
                .child(Label::new("Role").size(11.).color(muted).nowrap())
            }
            MentionCandidate::Everyone => row
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(Icon::new(IconName::SettingsUsers).size(px(14.)).color(accent))
                        .child(Label::new("@everyone").font(FontRole::Channel).size(13.).weight(600.).color(bright).nowrap()),
                )
                .child(Label::new("Notify everyone").size(11.).color(muted).nowrap()),
            MentionCandidate::Here => row
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(Icon::new(IconName::SettingsUsers).size(px(14.)).color(accent))
                        .child(Label::new("@here").font(FontRole::Channel).size(13.).weight(600.).color(bright).nowrap()),
                )
                .child(Label::new("Notify online members").size(11.).color(muted).nowrap()),
        };

        list = list.child(row);
    }

    decibell_ui::layer(3, crate::panel::Above::new(px(6.), false, list)).into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_mention_trigger_and_skips_code_and_emails() {
        assert_eq!(active_mention_query("@", 1), Some((0, "")));
        assert_eq!(active_mention_query("hello @al", 9), Some((6, "al")));
        assert_eq!(active_mention_query("(@bob", 5), Some((1, "bob")));
        assert_eq!(active_mention_query("user@example", 12), None);
        assert_eq!(active_mention_query("<@123", 5), None);
        assert_eq!(active_mention_query("`@al", 4), None);
        assert_eq!(active_mention_query("`code` @al", 10), Some((7, "al")));
        assert_eq!(active_mention_query("```\n@al", 7), None);
        assert_eq!(active_mention_query("hello @bob ", 11), None);
    }

    #[test]
    fn serialize_mentions_maps_display_names_and_skips_code() {
        let mut map = HashMap::new();
        map.insert("@Dark King".to_string(), "<@42>".to_string());
        map.insert("@Dark".to_string(), "<@7>".to_string());
        map.insert("@Mods".to_string(), "<@&9>".to_string());

        assert_eq!(
            serialize_mentions("hey @Dark King and @Dark, ping @Mods!", &map),
            "hey <@42> and <@7>, ping <@&9>!"
        );
        // Word boundary & inline/fenced code are respected.
        assert_eq!(
            serialize_mentions("`@Dark` and @Darkness and foo@Dark", &map),
            "`@Dark` and @Darkness and foo@Dark"
        );
    }
}
