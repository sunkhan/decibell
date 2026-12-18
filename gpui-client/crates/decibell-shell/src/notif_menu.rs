//! Shared notification & mute context-menu entries and mention pill badges for the shell.

use std::rc::Rc;

use decibell_model::regional::Regional;
use decibell_model::stores::notifications::{NotificationKey, NotificationLevel, unix_now_secs};
use decibell_model::{Model, actions};
use decibell_ui::{IconName, Label, MenuEntry, MenuItem};
use gpui::{App, Hsla, SharedString, div, prelude::*, px};

/// Preset mute durations offered in Server / Channel / DM mute submenus.
pub const MUTE_DURATIONS: &[(&str, Option<i64>)] = &[
    ("For 15 minutes", Some(15 * 60)),
    ("For 1 hour", Some(60 * 60)),
    ("For 8 hours", Some(8 * 60 * 60)),
    ("For 24 hours", Some(24 * 60 * 60)),
    ("Until I turn it back on", None),
];

/// Inline submenu expansion flags held by a sidebar/bar while a context menu is open.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NotifMenuExpand {
    pub mute: bool,
    pub level: bool,
}

/// Formats `1..=99` with the user's locale grouping and caps above 99 at `"99+"`.
pub fn badge_count_label(count: i64) -> SharedString {
    if count > 99 {
        SharedString::new_static("99+")
    } else {
        Regional::get().group_signed(count).into()
    }
}

/// Compact red mention pill (`1`..`99+`) for channel rows, categories, and server tiles.
pub fn mention_pill(count: i32, bg: Hsla) -> gpui::Div {
    div()
        .flex()
        .flex_none()
        .h(px(16.))
        .min_w(px(16.))
        .px_1()
        .items_center()
        .justify_center()
        .rounded_full()
        .bg(bg)
        .child(
            Label::new(badge_count_label(count as i64))
                .size(10.)
                .line_height(10.)
                .weight(700.)
                .color(gpui::white())
                .nowrap(),
        )
}

/// Appends either "Unmute …" (if currently muted) or an expandable "Mute …" section with preset
/// durations to `entries`.
pub fn append_mute_entries(
    entries: &mut Vec<MenuEntry>,
    key: NotificationKey,
    mute_label: &'static str,
    unmute_label: &'static str,
    expanded: bool,
    on_toggle_expand: Rc<dyn Fn(&mut App)>,
    cx: &App,
) {
    let now = unix_now_secs();
    let is_muted = cx
        .try_global::<Model>()
        .is_some_and(|m| m.notifications.read(cx).raw(&key).is_muted_at(now));

    if is_muted {
        let k = key.clone();
        entries.push(
            MenuItem::new(unmute_label)
                .icon(IconName::ContentVolume)
                .on_click(move |_, _, cx| actions::notifications::unmute_key(k.clone(), cx))
                .into(),
        );
        return;
    }

    entries.push(
        MenuItem::new(mute_label)
            .icon(IconName::ContentVolumeMuted)
            .expander(expanded)
            .on_click(move |_, _, cx| on_toggle_expand(cx))
            .into(),
    );
    if expanded {
        for &(label, secs) in MUTE_DURATIONS {
            let k = key.clone();
            entries.push(
                MenuItem::new(format!("    {label}"))
                    .on_click(move |_, _, cx| actions::notifications::mute_key(k.clone(), secs, cx))
                    .into(),
            );
        }
    }
}

/// Appends an expandable "Notification Settings" section (levels + suppress toggles) to `entries`.
pub fn append_level_entries(
    entries: &mut Vec<MenuEntry>,
    key: NotificationKey,
    allow_inherit: bool,
    expanded: bool,
    on_toggle_expand: Rc<dyn Fn(&mut App)>,
    cx: &App,
) {
    let raw = cx
        .try_global::<Model>()
        .map(|m| m.notifications.read(cx).raw(&key))
        .unwrap_or_default();

    entries.push(
        MenuItem::new("Notification Settings")
            .expander(expanded)
            .on_click(move |_, _, cx| on_toggle_expand(cx))
            .into(),
    );
    if !expanded {
        return;
    }

    let levels: &[(&str, NotificationLevel)] = if allow_inherit {
        &[
            ("Use Server Default", NotificationLevel::Inherit),
            ("All Messages", NotificationLevel::All),
            ("Only @mentions", NotificationLevel::Mentions),
            ("Markers Only", NotificationLevel::Markers),
            ("Nothing", NotificationLevel::Nothing),
        ]
    } else {
        &[
            ("All Messages", NotificationLevel::All),
            ("Only @mentions", NotificationLevel::Mentions),
            ("Markers Only", NotificationLevel::Markers),
            ("Nothing", NotificationLevel::Nothing),
        ]
    };

    let current_level = if !allow_inherit && raw.level == NotificationLevel::Inherit {
        NotificationLevel::All
    } else {
        raw.level
    };

    for &(label, level) in levels {
        let k = key.clone();
        entries.push(
            MenuItem::new(label)
                .checked(current_level == level)
                .keep_open()
                .on_click(move |_, _, cx| actions::notifications::set_level(k.clone(), level, cx))
                .into(),
        );
    }

    entries.push(MenuEntry::Separator);

    let k_ev = key.clone();
    let sup_ev = raw.suppress_everyone;
    entries.push(
        MenuItem::new("Suppress @everyone & @here")
            .checked(sup_ev)
            .keep_open()
            .on_click(move |_, _, cx| actions::notifications::set_suppress_everyone(k_ev.clone(), !sup_ev, cx))
            .into(),
    );

    let k_ro = key;
    let sup_ro = raw.suppress_roles;
    entries.push(
        MenuItem::new("Suppress Role Mentions")
            .checked(sup_ro)
            .keep_open()
            .on_click(move |_, _, cx| actions::notifications::set_suppress_roles(k_ro.clone(), !sup_ro, cx))
            .into(),
    );
}
