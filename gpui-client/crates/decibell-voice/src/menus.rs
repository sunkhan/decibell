//! The voice feature's menus and popovers:
//!
//! - The user menu's voice sections (`UserContextMenu.tsx`): local mute and the volume slider
//!   ([`user_menu_mute`], [`user_menu_volume`]) and voice moderation ([`user_menu_moderation`]:
//!   server mute / deafen, move to a voice channel, disconnect) gated exactly as the renderer gates
//!   it (permissions v3: the bits in the target's channel, the hierarchy's "manage", never
//!   ourselves or the owner). The menu itself is the people crate's (`decibell_home::menu`, one
//!   menu per right click); the app joins these sections into it at `order::VOICE` /
//!   `VOICE_MODERATION` (`registry::join_features`: neither crate depends on the other), with
//!   [`watch_user_menu`] for what they read and [`MenuKit`] for the host's row look.
//! - [`PanelPopovers`]: what the user panel's voice controls open — the connection-stats popover
//!   (`ConnectionStatsPopover.tsx`, the ping / loss graph drawn as paths), the device menu on a
//!   right click of mute / deafen (`DeviceContextMenu.tsx`), the stream-audio app picker
//!   (`StreamAudioPopover.tsx`).

use std::time::{Duration, Instant};

use decibell_common::Watch;
use decibell_model::live::voice::gain::{self, DEFAULT_DB, DEFAULT_PERCENT, MAX_PERCENT, MIN_PERCENT};
use decibell_model::live::voice::stats::StatsSample;
use decibell_model::stores::community::ChannelKind;
use decibell_model::stores::permissions::{Hierarchy, has_bits, perm};
use decibell_model::{ChannelId, Model, ServerId, Uid, actions};
use decibell_ui::{
    ActiveTheme as _, DismissEvent, FontRole, Icon, IconName, Label, LinkButton, Placed, Placement, Popover,
    SectionLabel, Segment, SegmentedControl, Side, Slider, Spinner, Switch, hsla,
};
use gpui::{
    AnyElement, App, Bounds, ClickEvent, Context, DispatchPhase, Div, Entity, FocusHandle, IntoElement, KeyDownEvent,
    MouseButton, PathBuilder, Pixels, Render, SharedString, Stateful, Subscription, Task, Window, canvas, div,
    linear_color_stop, linear_gradient, point, prelude::*, px, relative,
};

use crate::soundboard_popover::SoundboardPopover;
use crate::spatial::SpatialStage;
use crate::state::{PanelPopover, VoiceUi};

// ── the user context menu's voice sections ─────────────────────────────────────────────

/// The row look of the menu that hosts the voice sections (the people crate's user menu: the app
/// hands its builders in, `registry::join_features`, so neither crate depends on the other).
#[derive(Clone, Copy)]
pub struct MenuKit {
    /// `flex w-full items-center rounded-md px-2.5 py-[7px] text-[13px] text-text-primary
    /// hover:bg-surface-hover`.
    pub row: fn(SharedString, SharedString, &App) -> Stateful<Div>,
    /// The same in `text-error hover:bg-error/10`.
    pub danger: fn(SharedString, SharedString, &App) -> Stateful<Div>,
    /// A section heading ("MODERATION").
    pub label: fn(&str, &App) -> AnyElement,
    /// Close the menu (a row's action ends with it).
    pub close: fn(&mut App),
}

/// What the voice sections keep while the menu is open: "Move to…" unfolded (a dropdown nested
/// in the menu would be a second floating layer).
#[derive(Default)]
pub struct VoiceMenuState {
    move_open: bool,
}

struct VoiceMenuGlobal(Entity<VoiceMenuState>);

impl gpui::Global for VoiceMenuGlobal {}

fn menu_state(cx: &mut App) -> Entity<VoiceMenuState> {
    if let Some(state) = cx.try_global::<VoiceMenuGlobal>() {
        return state.0.clone();
    }
    let state = cx.new(|_| VoiceMenuState::default());
    cx.set_global(VoiceMenuGlobal(state.clone()));
    state
}

/// The stores the voice sections read, observed while the menu is open (the menu calls this when it
/// opens: a new menu starts with "Move to…" folded). Each change redraws the menu.
pub fn watch_user_menu<T: 'static>(cx: &mut Context<T>) -> Vec<Subscription> {
    let model = Model::global(cx).clone();
    let state = menu_state(cx);
    state.update(cx, |s, _| s.move_open = false);
    let mut subscriptions = vec![
        // The volume, local mute (settings); who is in which voice channel and their server
        // mute / deafen (rosters); the moderation gate (channels, roles, roster, ownership).
        cx.observe(&model.settings, |_, _, cx| cx.notify()),
        cx.observe(&model.live.voice.rosters, |_, _, cx| cx.notify()),
        cx.observe(&model.live.voice.session, |_, _, cx| cx.notify()),
        cx.observe(&model.live.voice.whisper_list, |_, _, cx| cx.notify()),
        cx.observe(&state, |_, _, cx| cx.notify()),
    ];
    if let Some(open) = model.overlays.read(cx).context_menu.clone()
        && let Some(community) = open.server.and_then(|server| model.community(server, cx))
    {
        subscriptions.push(cx.observe(&community.channels, |_, _, cx| cx.notify()));
    }
    subscriptions
}

/// Local mute (`px-[5px] py-1` around one row): none for ourselves.
pub fn user_menu_mute(uid: Uid, own: bool, cx: &App) -> Option<AnyElement> {
    if own {
        return None;
    }
    let settings = Model::global(cx).settings.read(cx).get();
    let locally_muted = gain::locally_muted(settings, uid);
    let theme = cx.theme();
    let (fg, bg) = if locally_muted { (theme.color_error, theme.color_error.opacity(0.1)) } else { (theme.color_text_secondary, gpui::transparent_black()) };
    let (hover_bg, hover_fg) = (theme.color_surface_hover, theme.color_text_primary);
    let row = div()
        .id("user-menu-mute")
        .relative()
        .children(decibell_shell::probes::probe("user-menu:user-menu-mute"))
        .flex()
        .w_full()
        .items_center()
        .gap_2()
        .rounded(theme.radius_md)
        .bg(bg)
        .px_2p5()
        .py_2()
        .when(!locally_muted, |this| this.hover(move |s| s.bg(hover_bg).text_color(hover_fg)))
        .text_color(fg)
        .cursor_pointer()
        .on_click(move |_: &ClickEvent, _, cx| actions::voice::toggle_local_mute(uid, cx))
        .child(
            Icon::new(if locally_muted { IconName::StageSpeaker } else { IconName::StageSpeakerMuted })
                .size(px(16.))
                .color(if locally_muted { theme.color_error } else { theme.color_text_muted }),
        )
        .child(Label::new(if locally_muted { "Unmute" } else { "Mute" }).size(13.).weight(500.));
    Some(div().px(px(5.)).py_1().child(row).into_any_element())
}

/// Toggle adding/removing a peer from our in-session whisper list: shown only while
/// connected to a community voice channel and never for ourselves.
pub fn user_menu_whisper(uid: Uid, own: bool, cx: &App) -> Option<AnyElement> {
    if own {
        return None;
    }
    let model = Model::global(cx);
    if model.live.voice.session.read(cx).channel.is_none() {
        return None;
    }
    let listed = model.live.voice.whisper_list.read(cx).contains(uid);
    let theme = cx.theme();
    let whisper_col = theme.color_whisper;
    let (fg, bg) = if listed {
        (whisper_col, whisper_col.opacity(0.12))
    } else {
        (theme.color_text_secondary, gpui::transparent_black())
    };
    let (hover_bg, hover_fg) = (theme.color_surface_hover, theme.color_text_primary);
    let row = div()
        .id("user-menu-whisper")
        .relative()
        .children(decibell_shell::probes::probe("user-menu:user-menu-whisper"))
        .flex()
        .w_full()
        .items_center()
        .gap_2()
        .rounded(theme.radius_md)
        .bg(bg)
        .px_2p5()
        .py_2()
        .when(!listed, |this| this.hover(move |s| s.bg(hover_bg).text_color(hover_fg)))
        .text_color(fg)
        .cursor_pointer()
        .on_click(move |_: &ClickEvent, _, cx| actions::voice::toggle_whisper_target(uid, cx))
        .child(
            Icon::new(IconName::StageMic)
                .size(px(16.))
                .color(if listed { whisper_col } else { theme.color_text_muted }),
        )
        .child(
            Label::new(if listed { "Remove from whisper list" } else { "Add to whisper list" })
                .size(13.)
                .weight(500.),
        );
    Some(div().px(px(5.)).py_1().child(row).into_any_element())
}

/// Global per-user "Block annotations" toggle (`px-[5px] py-1`): none for ourselves.
/// Persists globally across all communities and DM calls, clears their existing
/// annotations when toggled on during a live stream, and smoothly hides/shows
/// their Annotate button in real time.
pub fn user_menu_block_annotations(uid: Uid, own: bool, cx: &App) -> Option<AnyElement> {
    if own {
        return None;
    }
    let settings = Model::global(cx).settings.read(cx).get();
    let blocked = actions::annotations::is_user_blocked(settings, uid);
    let theme = cx.theme();
    let (fg, bg) = if blocked {
        (theme.color_error, theme.color_error.opacity(0.1))
    } else {
        (theme.color_text_secondary, gpui::transparent_black())
    };
    let (hover_bg, hover_fg) = (theme.color_surface_hover, theme.color_text_primary);
    let row = div()
        .id("user-menu-block-annotations")
        .relative()
        .children(decibell_shell::probes::probe("user-menu:user-menu-block-annotations"))
        .flex()
        .w_full()
        .items_center()
        .gap_2()
        .rounded(theme.radius_md)
        .bg(bg)
        .px_2p5()
        .py_2()
        .when(!blocked, |this| this.hover(move |s| s.bg(hover_bg).text_color(hover_fg)))
        .text_color(fg)
        .cursor_pointer()
        .on_click(move |_: &ClickEvent, _, cx| actions::annotations::toggle_block_annotations(uid, cx))
        .child(
            Icon::new(if blocked { IconName::SettingsBan } else { IconName::SettingsPencil })
                .size(px(16.))
                .color(if blocked { theme.color_error } else { theme.color_text_muted }),
        )
        .child(
            Label::new(if blocked { "Unblock annotations" } else { "Block annotations" })
                .size(13.)
                .weight(500.),
        );
    Some(div().px(px(5.)).py_1().child(row).into_any_element())
}

/// "USER VOLUME" with Reset, a linear `0%–300%` perceptual loudness slider (tick at 100%,
/// within 3% of 100% snaps to it; every move applies at once) and the percent / dB readout
/// (`px-3.5 py-3`): none for ourselves.
pub fn user_menu_volume(uid: Uid, own: bool, cx: &App) -> Option<AnyElement> {
    if own {
        return None;
    }
    let db = gain::user_db(Model::global(cx).settings.read(cx).get(), uid).unwrap_or(DEFAULT_DB);
    let theme = cx.theme();
    let pct = gain::db_to_loudness_percent(db) as f32;
    Some(
        div()
            .px_3p5()
            .py_3()
            .child(
                div()
                    .mb_2p5()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(Label::new("USER VOLUME").size(11.).weight(600.).tracking(0.07).color(theme.color_text_muted))
                    .child(
                        // The stream menu's idiom: a tab stop that Enter / Space press (audit 2, D-20).
                        div().id("user-menu-volume-reset-tip").tooltip(decibell_ui::title_tooltip("Reset to 100%")).child(
                            LinkButton::new("user-menu-volume-reset", "Reset")
                                .size(11.)
                                .weight(500.)
                                .recolor()
                                .on_click(move |_: &ClickEvent, _, cx| actions::voice::set_user_volume(uid, DEFAULT_DB, cx)),
                        ),
                    ),
            )
            .child(
                div()
                    .relative()
                    .children(decibell_shell::probes::probe("user-menu:user-menu-volume"))
                    .mb_2()
                    .py(px(5.))
                    .child(
                        Slider::new("user-menu-volume", pct, MIN_PERCENT as f32, MAX_PERCENT as f32)
                            .ticks([DEFAULT_PERCENT as f32])
                            .on_change(move |v, window, cx| {
                                let pct = v.round() as f64;
                                let pct = if !window.last_input_was_keyboard() && (pct - DEFAULT_PERCENT).abs() <= 3.0 {
                                    DEFAULT_PERCENT
                                } else {
                                    pct
                                };
                                actions::voice::set_user_volume(uid, gain::percent_to_db(pct), cx);
                            }),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(Label::new(SharedString::from(gain::db_to_percent(db))).size(11.).weight(500.).color(theme.color_text_primary))
                    .child(Label::new(SharedString::from(gain::format_db(db))).size(11.).color(theme.color_text_muted)),
            )
            .into_any_element(),
    )
}

/// Separate per-peer "Mute soundboard" toggle row: none for ourselves.
pub fn user_menu_soundboard_mute(uid: Uid, own: bool, cx: &App) -> Option<AnyElement> {
    if own {
        return None;
    }
    let settings = Model::global(cx).settings.read(cx).get();
    let sb_muted = gain::soundboard_locally_muted(settings, uid);
    let theme = cx.theme();
    let (fg, bg) = if sb_muted {
        (theme.color_error, theme.color_error.opacity(0.1))
    } else {
        (theme.color_text_secondary, gpui::transparent_black())
    };
    let (hover_bg, hover_fg) = (theme.color_surface_hover, theme.color_text_primary);
    let row = div()
        .id("user-menu-soundboard-mute")
        .relative()
        .children(decibell_shell::probes::probe("user-menu:user-menu-soundboard-mute"))
        .flex()
        .w_full()
        .items_center()
        .gap_2()
        .rounded(theme.radius_md)
        .bg(bg)
        .px_2p5()
        .py_2()
        .when(!sb_muted, |this| this.hover(move |s| s.bg(hover_bg).text_color(hover_fg)))
        .text_color(fg)
        .cursor_pointer()
        .on_click(move |_: &ClickEvent, _, cx| actions::soundboard::toggle_soundboard_local_mute(uid, cx))
        .child(
            Icon::new(if sb_muted { IconName::SettingsMusic } else { IconName::StageSpeakerMuted })
                .size(px(16.))
                .color(if sb_muted { theme.color_error } else { theme.color_text_muted }),
        )
        .child(Label::new(if sb_muted { "Unmute soundboard" } else { "Mute soundboard" }).size(13.).weight(500.));
    Some(div().px(px(5.)).py_1().child(row).into_any_element())
}

/// Separate per-peer "SOUNDBOARD VOLUME" slider (`0%–300%`, snap ±3% around 100%, Reset): none for ourselves.
pub fn user_menu_soundboard_volume(uid: Uid, own: bool, cx: &App) -> Option<AnyElement> {
    if own {
        return None;
    }
    let db = gain::soundboard_user_db(Model::global(cx).settings.read(cx).get(), uid).unwrap_or(DEFAULT_DB);
    let theme = cx.theme();
    let pct = gain::db_to_loudness_percent(db) as f32;
    Some(
        div()
            .px_3p5()
            .py_3()
            .child(
                div()
                    .mb_2p5()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(Label::new("SOUNDBOARD VOLUME").size(11.).weight(600.).tracking(0.07).color(theme.color_text_muted))
                    .child(
                        div()
                            .id("user-menu-sb-volume-reset-tip")
                            .tooltip(decibell_ui::title_tooltip("Reset to 100%"))
                            .child(
                                LinkButton::new("user-menu-sb-volume-reset", "Reset")
                                    .size(11.)
                                    .weight(500.)
                                    .recolor()
                                    .on_click(move |_: &ClickEvent, _, cx| {
                                        actions::soundboard::set_user_soundboard_volume(uid, DEFAULT_DB, cx);
                                    }),
                            ),
                    ),
            )
            .child(
                div()
                    .relative()
                    .children(decibell_shell::probes::probe("user-menu:user-menu-sb-volume"))
                    .mb_2()
                    .py(px(5.))
                    .child(
                        Slider::new("user-menu-sb-volume", pct, MIN_PERCENT as f32, MAX_PERCENT as f32)
                            .ticks([DEFAULT_PERCENT as f32])
                            .on_change(move |v, window, cx| {
                                let pct = v.round() as f64;
                                let pct = if !window.last_input_was_keyboard() && (pct - DEFAULT_PERCENT).abs() <= 3.0 {
                                    DEFAULT_PERCENT
                                } else {
                                    pct
                                };
                                actions::soundboard::set_user_soundboard_volume(uid, gain::percent_to_db(pct), cx);
                            }),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(Label::new(SharedString::from(gain::db_to_percent(db))).size(11.).weight(500.).color(theme.color_text_primary))
                    .child(Label::new(SharedString::from(gain::format_db(db))).size(11.).color(theme.color_text_muted)),
            )
            .into_any_element(),
    )
}

/// "Moderation" (`border-t … px-[5px] py-1`): server mute / deafen, Move to… (unfolding the voice
/// channels in place), Disconnect from voice, gated as the renderer gates them
/// ([`voice_moderation`]). Each action closes the menu (`runVoiceMod`).
pub fn user_menu_moderation(uid: Uid, server: Option<ServerId>, kit: MenuKit, cx: &App) -> Option<AnyElement> {
    let server = server?;
    let m = voice_moderation(server, uid, cx)?;
    let move_open = cx.try_global::<VoiceMenuGlobal>().is_some_and(|s| s.0.read(cx).move_open);
    let close = kit.close;
    let run = move |action: &'static str, channel: Option<ChannelId>| {
        move |_: &ClickEvent, _: &mut Window, cx: &mut App| {
            actions::voice::voice_mod(server, uid, action, channel.clone(), cx);
            close(cx);
        }
    };
    let theme = cx.theme();
    let (muted, accent, divider, secondary, primary, hover) =
        (theme.color_text_muted, theme.color_accent, theme.color_border_divider, theme.color_text_secondary, theme.color_text_primary, theme.color_surface_hover);
    let radius = theme.radius_md;
    let mut rows: Vec<AnyElement> = vec![(kit.label)("Moderation", cx)];
    if m.can_mute {
        let (label, action) = if m.server_muted { ("Server unmute", "server_unmute") } else { ("Server mute", "server_mute") };
        rows.push((kit.row)("menu-voice-mute".into(), label.into(), cx).on_click(run(action, None)).into_any_element());
    }
    if m.can_deafen {
        let (label, action) = if m.server_deafened { ("Server undeafen", "server_undeafen") } else { ("Server deafen", "server_deafen") };
        rows.push((kit.row)("menu-voice-deafen".into(), label.into(), cx).on_click(run(action, None)).into_any_element());
    }
    if m.can_move && !m.move_targets.is_empty() {
        rows.push(
            (kit.row)("menu-voice-move".into(), "Move to…".into(), cx)
                .child(Icon::new(IconName::ChevronRight).size(px(12.)).stroke_width(2.5).color(if move_open { accent } else { muted }))
                .on_click(|_: &ClickEvent, _, cx| {
                    let state = menu_state(cx);
                    state.update(cx, |s, cx| {
                        s.move_open = !s.move_open;
                        cx.notify();
                    });
                })
                .into_any_element(),
        );
        if move_open {
            let mut list = div().id("menu-voice-move-list").mb_1().ml_2p5().max_h(px(192.)).overflow_y_scroll().border_l_1().border_color(divider).pl_1();
            for (channel, name) in m.move_targets {
                let id = SharedString::from(format!("menu-voice-move:{channel}"));
                list = list.child(
                    div()
                        .id(gpui::ElementId::Name(id.clone()))
                        .relative()
                        .children(decibell_shell::probes::probe(format!("user-menu:{id}")))
                        .flex()
                        .w_full()
                        .items_center()
                        .gap_2()
                        .rounded(radius)
                        .px_2()
                        .py_1p5()
                        .cursor_pointer()
                        .text_color(secondary)
                        .hover(move |s| s.bg(hover).text_color(primary))
                        .on_click(run("move", Some(channel.clone())))
                        .child(Icon::new(IconName::SettingsSpeaker).size(px(12.)).color(muted))
                        .child(div().flex_1().min_w_0().child(Label::new(name).size(13.).truncate())),
                );
            }
            rows.push(list.into_any_element());
        }
    }
    if m.can_move {
        const DIGITS: [&str; 10] = ["0", "1", "2", "3", "4", "5", "6", "7", "8", "9"];
        let current_freq = m.frequency;
        let accent_bright = theme.color_accent_bright;
        let bg_dark = theme.color_bg_dark;
        let border = theme.color_border;
        let success = theme.color_success;
        let freq_counts = m.freq_counts;
        let cells = (0..10usize).map(move |f| {
            let active = f as u8 == current_freq;
            let count = freq_counts[f];
            let tip = if active {
                format!("Currently on frequency {f}")
            } else if count > 0 {
                format!("Move to frequency {f} ({count} in channel)")
            } else {
                format!("Move to frequency {f}")
            };
            let color = if active {
                accent_bright
            } else if count > 0 {
                primary
            } else {
                muted
            };
            div()
                .id(("menu-voice-freq", f))
                .relative()
                .flex()
                .flex_1()
                .min_w_0()
                .h_full()
                .items_center()
                .justify_center()
                .rounded(theme.radius_sm)
                .when(active, |this| this.bg(accent.opacity(0.22)))
                .when(!active, |this| {
                    this.cursor_pointer()
                        .hover(move |s| s.bg(hover).text_color(primary))
                        .on_click(move |_: &ClickEvent, _, cx| {
                            actions::voice::set_member_voice_frequency(server, uid, f as u8, cx);
                            close(cx);
                        })
                })
                .tooltip(decibell_ui::title_tooltip(tip))
                .child(
                    Label::new(DIGITS[f])
                        .font(FontRole::Meta)
                        .size(11.)
                        .line_height(12.)
                        .weight(if active { 700. } else { 500. })
                        .tabular()
                        .color(color)
                        .nowrap(),
                )
                .when(active, |this| {
                    this.child(
                        div()
                            .absolute()
                            .left(px(4.))
                            .right(px(4.))
                            .bottom(px(1.))
                            .h(px(2.))
                            .rounded_full()
                            .bg(accent),
                    )
                })
                .when(!active && count > 0, |this| {
                    this.child(
                        div()
                            .absolute()
                            .bottom(px(2.))
                            .w(px(3.))
                            .h(px(3.))
                            .rounded_full()
                            .bg(success),
                    )
                })
        });
        rows.push(
            div()
                .px_2p5()
                .pt_1p5()
                .pb_1()
                .child(
                    div()
                        .mb_1()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(Label::new("Frequency").size(12.).weight(500.).color(secondary))
                        .child(
                            Label::new(SharedString::from(format!("F{current_freq}")))
                                .font(FontRole::Meta)
                                .size(10.5)
                                .weight(600.)
                                .color(accent_bright),
                        ),
                )
                .child(
                    div()
                        .id("menu-voice-freq-bar")
                        .flex()
                        .w_full()
                        .h(px(26.))
                        .items_center()
                        .rounded(radius)
                        .border_1()
                        .border_color(border)
                        .bg(bg_dark)
                        .p(px(2.))
                        .children(cells),
                )
                .into_any_element(),
        );
    }
    if m.can_move {
        rows.push(div().mt_1().child((kit.danger)("menu-voice-disconnect".into(), "Disconnect from voice".into(), cx).on_click(run("disconnect", None))).into_any_element());
    }
    Some(div().px(px(5.)).py_1().children(rows).into_any_element())
}

/// What voice moderation the menu offers for `uid` in `server` (`showVoiceMod` and its parts).
#[derive(Debug, Clone, PartialEq)]
pub struct VoiceModeration {
    pub channel: ChannelId,
    pub server_muted: bool,
    pub server_deafened: bool,
    pub frequency: u8,
    /// Other members in `channel` currently on each frequency (`0..=9`).
    pub freq_counts: [u16; 10],
    pub can_mute: bool,
    pub can_deafen: bool,
    /// MOVE_MEMBERS in the target's channel (or owner): allows moving channels, changing
    /// frequency, and disconnecting any member regardless of role hierarchy.
    pub can_move: bool,
    /// Every other voice channel we can see (the target needs nothing there: a voice pass).
    pub move_targets: Vec<(ChannelId, SharedString)>,
}

/// Voice moderation gating:
/// - Server mute / deafen require the corresponding permission in the target's channel plus role
///   hierarchy (`can_manage`), and never apply to the owner.
/// - Moving between channels, changing frequency, and disconnecting (`can_move`) require only
///   `MOVE_MEMBERS` in the target's channel (or being owner), ignoring role hierarchy and owner.
pub fn voice_moderation(server: ServerId, uid: Uid, cx: &App) -> Option<VoiceModeration> {
    let model = Model::global(cx);
    let me = model.auth.read(cx).uid;
    let community = model.community(server, cx)?;
    let owner = community.meta.read(cx).owner;
    if uid == me {
        return None;
    }
    let channels = community.channels.read(cx);
    let voice_channels: Vec<_> = channels.list().iter().filter(|c| c.kind == ChannelKind::Voice).collect();
    let rosters = model.live.voice.rosters.read(cx);
    let target = voice_channels.iter().find(|c| rosters.roster(&(server, c.id.clone())).contains(&uid))?;
    let target_roster = rosters.channel(&(server, target.id.clone()));
    let state = target_roster.map(|c| c.state(uid)).unwrap_or_default();
    let mut freq_counts = [0u16; 10];
    if let Some(ch_roster) = target_roster {
        for &other_uid in &ch_roster.roster {
            if other_uid == uid {
                continue;
            }
            let f = (ch_roster.state(other_uid).frequency as usize).min(9);
            freq_counts[f] = freq_counts[f].saturating_add(1);
        }
    }
    let roles = community.roles.read(cx);
    let roster = community.roster.read(cx);
    let hierarchy = Hierarchy::new(me, owner, roles.list(), Some(roster.members()));
    let holds = |bit: u64| hierarchy.is_owner || has_bits(target.my_permissions, bit);
    let can_manage = uid != owner && hierarchy.can_manage(uid);
    let can_mute = can_manage && holds(perm::MUTE_MEMBERS);
    let can_deafen = can_manage && holds(perm::DEAFEN_MEMBERS);
    let can_move = holds(perm::MOVE_MEMBERS);
    if !(can_mute || can_deafen || can_move) {
        return None;
    }
    Some(VoiceModeration {
        channel: target.id.clone(),
        server_muted: state.server_muted,
        server_deafened: state.server_deafened,
        frequency: state.frequency.min(9),
        freq_counts,
        can_mute,
        can_deafen,
        can_move,
        move_targets: voice_channels.iter().filter(|c| c.id != target.id).map(|c| (c.id.clone(), c.name.clone())).collect(),
    })
}

// ── the user panel's popovers ───────────────────────────────────────────────────────────

/// Active tab inside the combined Mic & Spatial Audio popover.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AudioTab {
    Mic,
    Spatial,
}

impl AudioTab {
    fn from_setting(value: &str) -> Self {
        match value {
            "spatial" => Self::Spatial,
            _ => Self::Mic,
        }
    }

    fn as_setting(self) -> &'static str {
        match self {
            Self::Mic => "mic",
            Self::Spatial => "spatial",
        }
    }

    fn index(self) -> usize {
        match self {
            Self::Mic => 0,
            Self::Spatial => 1,
        }
    }

    fn width(self) -> f32 {
        match self {
            Self::Mic => MIC_TAB_WIDTH,
            Self::Spatial => crate::spatial::POPOVER_WIDTH,
        }
    }
}

const MIC_TAB_WIDTH: f32 = 276.;
const TAB_MORPH_DURATION: Duration = Duration::from_millis(240);
const TAB_MORPH_EASE: decibell_ui::motion::CubicBezier =
    decibell_ui::motion::CubicBezier::new(0.22, 1.0, 0.36, 1.0);

/// Smooth width + height resize transition when switching between tabs in the Audio Controls popover.
struct AudioTabMorph {
    from_w: f32,
    from_h: f32,
    to_w: f32,
    to_h: Option<f32>,
    started: Option<Instant>,
}

pub struct PanelPopovers {
    ui: Entity<VoiceUi>,
    spatial: Entity<SpatialStage>,
    soundboard: Option<Entity<SoundboardPopover>>,
    apps_timer: Option<Task<()>>,
    /// The device menu is open: the model's device lists are watched (read again as it opens,
    /// then on every device change the core reports; nothing while it is closed).
    devices_watched: bool,
    /// The Mic tab of the Audio Controls popover is open: `InputLevel` reporting is retained.
    mic_meter_held: bool,
    /// In-voice "Hear myself" loopback active while the Mic tab is open.
    mic_loopback: bool,
    /// True if starting "Hear myself" deafened the user (so stopping restores undeafened).
    mic_test_deafened: bool,
    /// Smoothed input level (dBFS) for the Mic tab meter.
    mic_level_db: f32,
    mic_clipping: bool,
    /// Natural body height measured for the active Audio Controls tab.
    audio_tab_measured: std::rc::Rc<std::cell::Cell<(AudioTab, f32)>>,
    /// Last measured body height per tab (`[Mic, Spatial]`), for instant smooth tab resizing.
    audio_tab_cached_h: [Option<f32>; 2],
    /// Most recently rendered body `(width, height)` so mid-flight tab switches reverse seamlessly.
    audio_last_body_size: (f32, f32),
    /// Active width + height morph animation when switching tabs inside Audio Controls.
    audio_morph: Option<AudioTabMorph>,
    /// The open stream menu's keyboard focus.
    stream_menu_focus: Option<StreamMenuFocus>,
    _watch: Watch,
    _subscriptions: Vec<gpui::Subscription>,
}

impl PanelPopovers {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let model = Model::global(cx).clone();
        let ui = VoiceUi::global(cx);
        let encoders = crate::codecs::Encoders::global(cx);
        let spatial = cx.new(SpatialStage::new);
        let mut watch = Watch::new();
        watch
            .store(&ui, cx)
            .store_if(&encoders, cx, |this: &mut Self, _, cx| matches!(this.ui.read(cx).popover, Some(PanelPopover::StreamControls(_))))
            .store_if(&model.live.voice.stats, cx, |this: &mut Self, _, cx| matches!(this.ui.read(cx).popover, Some(PanelPopover::Stats(_))))
            .store_if(&model.live.voice.devices, cx, |this: &mut Self, _, cx| matches!(this.ui.read(cx).popover, Some(PanelPopover::Devices { .. })))
            .store_if(&model.settings, cx, |this: &mut Self, _, cx| this.ui.read(cx).popover.is_some())
            .store_if(&model.live.voice.streams, cx, |this: &mut Self, _, cx| matches!(this.ui.read(cx).popover, Some(PanelPopover::StreamMenu { .. })))
            .store_if(&model.live.voice.watching, cx, |this: &mut Self, _, cx| matches!(this.ui.read(cx).popover, Some(PanelPopover::StreamMenu { .. })))
            .store_if(&model.live.voice.annotations, cx, |this: &mut Self, _, cx| matches!(this.ui.read(cx).popover, Some(PanelPopover::StreamMenu { .. })))
            .store_if(&model.live.voice.stream_audio_apps, cx, |this: &mut Self, _, cx| {
                matches!(this.ui.read(cx).popover, Some(PanelPopover::StreamAudio(_)))
            })
            .store_if(&model.live.voice.speaking, cx, |this: &mut Self, _, cx| this.mic_tab_open(cx))
            .store_if(&model.live.voice.own_stream, cx, |this: &mut Self, own, cx| {
                // The stream ended: its sound picker goes.
                if !own.is_live() && matches!(this.ui.read(cx).popover, Some(PanelPopover::StreamAudio(_))) {
                    let ui = this.ui.clone();
                    let _ = ui;
                }
                true
            });
        let subscriptions = vec![
            cx.observe(&ui, |this: &mut Self, ui, cx| {
                let popover = ui.read(cx).popover;
                this.watch_devices(matches!(popover, Some(PanelPopover::Devices { .. })), cx);
                this.watch_mic_meter(this.mic_tab_open(cx), cx);
            }),
            cx.observe(&model.settings, |this: &mut Self, _, cx| {
                this.watch_mic_meter(this.mic_tab_open(cx), cx);
            }),
            cx.observe(&model.live.voice.input_level, |this: &mut Self, level, cx| {
                if !this.mic_meter_held {
                    return;
                }
                let l = level.read(cx);
                this.mic_level_db = smooth_db(this.mic_level_db, l.db);
                this.mic_clipping = l.clipping;
                cx.notify();
            }),
            cx.observe(&model.overlays, |this: &mut Self, overlays, cx| {
                if overlays.read(cx).context_menu.is_some()
                    && matches!(this.ui.read(cx).popover, Some(PanelPopover::StreamMenu { .. }))
                {
                    this.ui.update(cx, |u, cx| u.close_popover(cx));
                }
            }),
            cx.on_release(|this: &mut Self, cx| {
                this.watch_devices(false, cx);
                this.watch_mic_meter(false, cx);
            }),
        ];
        let mut this = Self {
            ui,
            spatial,
            soundboard: None,
            apps_timer: None,
            devices_watched: false,
            mic_meter_held: false,
            mic_loopback: false,
            mic_test_deafened: false,
            mic_level_db: -96.,
            mic_clipping: false,
            audio_tab_measured: std::rc::Rc::new(std::cell::Cell::new((AudioTab::Mic, 0.))),
            audio_tab_cached_h: [None, None],
            audio_last_body_size: (0., 0.),
            audio_morph: None,
            stream_menu_focus: None,
            _watch: watch,
            _subscriptions: subscriptions,
        };
        let popover = this.ui.read(cx).popover;
        this.watch_devices(matches!(popover, Some(PanelPopover::Devices { .. })), cx);
        this.watch_mic_meter(this.mic_tab_open(cx), cx);
        this
    }

    fn active_audio_tab(&self, cx: &App) -> AudioTab {
        AudioTab::from_setting(&Model::global(cx).settings.read(cx).get().audio_popover_tab)
    }

    fn mic_tab_open(&self, cx: &App) -> bool {
        matches!(self.ui.read(cx).popover, Some(PanelPopover::AudioControls(_)))
            && self.active_audio_tab(cx) == AudioTab::Mic
    }

    fn switch_audio_tab(&mut self, next: AudioTab, cx: &mut Context<Self>) {
        let current = self.active_audio_tab(cx);
        if next == current {
            return;
        }
        let (m_tab, m_h) = self.audio_tab_measured.get();
        if m_h > 1. {
            self.audio_tab_cached_h[m_tab.index()] = Some(m_h);
        }
        let (from_w, from_h) = if self.audio_last_body_size.1 > 1. {
            self.audio_last_body_size
        } else {
            (current.width(), self.audio_tab_cached_h[current.index()].unwrap_or(0.))
        };
        actions::voice::set_audio_popover_tab(next.as_setting(), cx);
        self.watch_mic_meter(next == AudioTab::Mic, cx);
        if !cx.reduce_motion() && from_h > 1. {
            self.audio_morph = Some(AudioTabMorph {
                from_w,
                from_h,
                to_w: next.width(),
                to_h: self.audio_tab_cached_h[next.index()],
                started: None,
            });
        } else {
            self.audio_morph = None;
        }
        cx.notify();
    }

    fn watch_devices(&mut self, on: bool, cx: &mut App) {
        if on == self.devices_watched {
            return;
        }
        self.devices_watched = on;
        let devices = Model::global(cx).live.voice.devices.clone();
        devices.update(cx, |d, cx| if on { d.watch(cx) } else { d.unwatch() });
    }

    fn stop_mic_loopback(&mut self, cx: &mut App) {
        if !self.mic_loopback {
            return;
        }
        self.mic_loopback = false;
        actions::voice::set_mic_loopback(false, cx);
        if std::mem::take(&mut self.mic_test_deafened) {
            let session = Model::global(cx).live.voice.session.read(cx);
            if session.media_session_active() && session.deafened {
                actions::voice::set_deafen(false, cx);
            }
        }
    }

    fn watch_mic_meter(&mut self, on: bool, cx: &mut App) {
        if on == self.mic_meter_held {
            return;
        }
        self.mic_meter_held = on;
        let input_level = Model::global(cx).live.voice.input_level.clone();
        input_level.update(cx, |l, cx| if on { l.retain_meter() } else { l.release_meter(cx) });
        if !on {
            self.mic_level_db = -96.;
            self.mic_clipping = false;
            self.stop_mic_loopback(cx);
        }
    }

    fn toggle_mic_loopback(&mut self, cx: &mut Context<Self>) {
        if self.mic_loopback {
            self.stop_mic_loopback(cx);
        } else {
            let already_deafened = Model::global(cx).live.voice.session.read(cx).deafened;
            self.mic_loopback = true;
            if !already_deafened {
                self.mic_test_deafened = true;
                actions::voice::set_deafen(true, cx);
            } else {
                self.mic_test_deafened = false;
            }
            actions::voice::set_mic_loopback(true, cx);
        }
        cx.notify();
    }
}

fn close_popover(cx: &mut App) {
    let ui = VoiceUi::global(cx);
    ui.update(cx, |u, cx| u.close_popover(cx));
}

/// Escape closes what is open (a key listener only while it is).
fn escape_closes() -> impl IntoElement {
    canvas(|_, _, _| {}, |_, _, window, _| {
        window.on_key_event(|e: &KeyDownEvent, phase, _, cx| {
            if phase == DispatchPhase::Bubble && e.keystroke.key == "escape" {
                close_popover(cx);
            }
        })
    })
    .absolute()
    .size_0()
}

impl Render for PanelPopovers {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        crate::trace("PanelPopovers");
        let popover = self.ui.read(cx).popover;
        let live = Model::global(cx).live.voice.own_stream.read(cx).is_live();
        let audio_open = matches!(popover, Some(PanelPopover::StreamAudio(_))) && live;
        if audio_open != self.apps_timer.is_some() {
            self.apps_timer = audio_open.then(|| {
                cx.spawn(async |this, cx| {
                    loop {
                        if this.update(cx, |_, cx| crate::go_live::refresh_apps(cx)).is_err() {
                            break;
                        }
                        cx.background_executor().timer(crate::go_live::APPS_POLL).await;
                    }
                })
            });
        }
        let body: Option<AnyElement> = match popover {
            None => None,
            Some(PanelPopover::Stats(anchor)) => Some(stats_popover(anchor, cx).into_any_element()),
            Some(PanelPopover::StreamControls(anchor)) if live => Some(stream_controls_popover(anchor, window, cx).into_any_element()),
            Some(PanelPopover::StreamControls(_)) => None,
            Some(PanelPopover::Devices { input, anchor }) => Some(device_menu(input, anchor, cx).into_any_element()),
            Some(PanelPopover::StreamAudio(anchor)) if live => Some(stream_audio_popover(anchor, window, cx).into_any_element()),
            Some(PanelPopover::StreamAudio(_)) => None,
            Some(PanelPopover::Soundboard(anchor)) => {
                let sb = self
                    .soundboard
                    .get_or_insert_with(|| cx.new(|cx| SoundboardPopover::new(window, cx)))
                    .clone();
                Some(
                    Popover::new("soundboard-popover", point(anchor.left(), anchor.top() - px(8.)))
                        .prefer(Side::Above)
                        .trigger(anchor)
                        .on_dismiss(|_: &DismissEvent, _, cx| close_popover(cx))
                        .child(sb)
                        .into_any_element(),
                )
            }
            Some(PanelPopover::AudioControls(anchor)) => Some(self.audio_controls_popover(anchor, window, cx).into_any_element()),
            Some(PanelPopover::StreamMenu { owner, anchor, seq }) => {
                if self.stream_menu_focus.as_ref().is_none_or(|f| f.seq != seq) {
                    self.stream_menu_focus = Some(StreamMenuFocus::new(seq, cx));
                }
                let focus = self.stream_menu_focus.as_mut().expect("made above");
                stream_menu(owner, anchor, focus, window, cx)
            }
        };
        if !matches!(popover, Some(PanelPopover::Soundboard(_))) {
            self.soundboard = None;
        }
        if !matches!(popover, Some(PanelPopover::AudioControls(_))) {
            self.audio_morph = None;
            self.audio_last_body_size = (0., 0.);
        }
        if !matches!(popover, Some(PanelPopover::StreamMenu { .. })) && self.stream_menu_focus.take().is_some() {
            MENU_FOCUS.with(|m| m.borrow_mut().clear());
        }
        // The window is the floating cards' containing box: an absolute `Placed` inside a box of
        // no height had none to lay out in, so the device list (a scroll box, which may shrink to
        // nothing) collapsed while the card was placed, and the card was placed as if it were its
        // header alone: its rows then ran from the button down past the window's bottom.
        div()
            .absolute()
            .top_0()
            .left_0()
            .size_full()
            .children(body)
            .when(popover.is_some(), |this| this.child(escape_closes()))
    }
}

/// `ConnectionStatsPopover`: the latest ping and loss, a 244 × 120 graph of the last five
/// minutes (ping as a line over a gradient, loss dashed), a note on sustained loss.
fn stats_popover(anchor: Bounds<Pixels>, cx: &mut Context<PanelPopovers>) -> impl IntoElement + use<> {
    const WIDTH: f32 = 244.;
    const HEIGHT: f32 = 120.;
    const PAD_X: f32 = 8.;
    const PAD_TOP: f32 = 12.;
    const PAD_BOTTOM: f32 = 16.;
    const WINDOW: Duration = Duration::from_secs(300);
    let model = Model::global(cx).clone();
    let samples: Vec<StatsSample> = model.live.voice.stats.read(cx).samples().iter().copied().collect();
    let theme = cx.theme();
    let now = Instant::now();
    let ping_max = {
        let max = samples.iter().filter_map(|s| s.ping_ms).max().unwrap_or(0).max(100);
        max.div_ceil(50) * 50
    } as f32;
    let latest = samples.last().copied();
    let latest_ping = latest.and_then(|s| s.ping_ms);
    let latest_loss = latest.map(|s| s.loss_pct).unwrap_or(0.);
    let pings: Vec<u32> = samples.iter().filter_map(|s| s.ping_ms).collect();
    let avg_ping = (!pings.is_empty()).then(|| (pings.iter().sum::<u32>() as f32 / pings.len() as f32).round() as u32);
    let avg_loss = if samples.is_empty() { 0. } else { samples.iter().map(|s| s.loss_pct).sum::<f32>() / samples.len() as f32 };
    let format_loss = |p: f32| if p < 0.1 { "0%".to_string() } else if p < 10. { format!("{p:.1}%") } else { format!("{}%", p.round()) };
    let (accent, error, border, muted) = (theme.color_accent, theme.color_error, theme.color_border, theme.color_text_muted);
    let h = HEIGHT - PAD_TOP - PAD_BOTTOM;
    let w = WIDTH - PAD_X * 2.;
    let point_of = move |s: &StatsSample, v: f32, max: f32| -> Option<(f32, f32)> {
        let age = now.saturating_duration_since(s.at).as_secs_f32();
        let t = 1. - age / WINDOW.as_secs_f32();
        if !(0. ..=1.).contains(&t) {
            return None;
        }
        Some((PAD_X + t * w, PAD_TOP + (1. - (v / max).clamp(0., 1.)) * h))
    };
    let graph_samples = samples.clone();
    let graph = canvas(
        |_, _, _| {},
        move |bounds, _, window, _| {
            let origin = bounds.origin;
            let at = |(x, y): (f32, f32)| point(origin.x + px(x), origin.y + px(y));
            // The grid: three hairlines.
            for frac in [0., 0.5, 1.] {
                let y = PAD_TOP + h * frac;
                let mut line = PathBuilder::stroke(px(0.5));
                line.move_to(at((PAD_X, y)));
                line.line_to(at((WIDTH - PAD_X, y)));
                if let Ok(path) = line.build() {
                    window.paint_path(path, border);
                }
            }
            // Ping: the area under it, then the line (a gap where a sample had no ping).
            let ping_points: Vec<(f32, f32)> =
                graph_samples.iter().filter_map(|s| s.ping_ms.and_then(|p| point_of(s, p as f32, ping_max))).collect();
            if ping_points.len() >= 2 {
                let bottom = PAD_TOP + h;
                let mut area = PathBuilder::fill();
                area.move_to(at((ping_points[0].0, bottom)));
                for p in &ping_points {
                    area.line_to(at(*p));
                }
                area.line_to(at((ping_points[ping_points.len() - 1].0, bottom)));
                area.close();
                if let Ok(path) = area.build() {
                    window.paint_path(
                        path,
                        linear_gradient(180., linear_color_stop(accent.opacity(0.15), 0.), linear_color_stop(accent.opacity(0.), 1.)),
                    );
                }
            }
            let mut line = PathBuilder::stroke(px(1.5));
            let mut pen_up = true;
            let mut drew = false;
            for s in &graph_samples {
                let Some(p) = s.ping_ms.and_then(|p| point_of(s, p as f32, ping_max)) else {
                    pen_up = true;
                    continue;
                };
                if pen_up { line.move_to(at(p)) } else { line.line_to(at(p)) }
                pen_up = false;
                drew = true;
            }
            if drew && let Ok(path) = line.build() {
                window.paint_path(path, accent);
            }
            // Loss: dashed.
            let mut loss = PathBuilder::stroke(px(1.5)).dash_array(&[px(3.), px(3.)]);
            let mut first = true;
            let mut drew = false;
            for s in &graph_samples {
                let Some(p) = point_of(s, s.loss_pct, 100.) else { continue };
                if first { loss.move_to(at(p)) } else { loss.line_to(at(p)) }
                first = false;
                drew = true;
            }
            if drew && let Ok(path) = loss.build() {
                window.paint_path(path, error);
            }
            // What the graph drew, for the self-tests (`voice-stats-popover`): the points of
            // each line (the ping line skips samples without a ping).
            if decibell_shell::probes::enabled() {
                let ping_drawn = graph_samples.iter().filter(|s| s.ping_ms.and_then(|p| point_of(s, p as f32, ping_max)).is_some()).count();
                let loss_drawn = graph_samples.iter().filter(|s| point_of(s, s.loss_pct, 100.).is_some()).count();
                decibell_shell::probes::text("stats-graph", &SharedString::from(format!("ping {ping_drawn} loss {loss_drawn}")));
            }
            // The current ping: a dot with a halo at the right edge.
            if let Some(ping) = latest_ping {
                let y = PAD_TOP + (1. - (ping as f32 / ping_max).clamp(0., 1.)) * h;
                for (r, color) in [(4., accent.opacity(0.2)), (2.5, accent)] {
                    let c = at((WIDTH - PAD_X, y));
                    let mut dot = PathBuilder::fill();
                    dot.move_to(point(c.x + px(r), c.y));
                    dot.arc_to(point(px(r), px(r)), px(0.), false, true, point(c.x - px(r), c.y));
                    dot.arc_to(point(px(r), px(r)), px(0.), false, true, point(c.x + px(r), c.y));
                    dot.close();
                    if let Ok(path) = dot.build() {
                        window.paint_path(path, color);
                    }
                }
            }
        },
    )
    .absolute()
    .size_full();
    let axis = |text: String, x: f32, y: f32, right: bool| {
        div()
            .absolute()
            .top(px(y - 10.))
            .when(!right, |this| this.left(px(x)))
            .when(right, |this| this.right(px(WIDTH - x)))
            .child(Label::new(SharedString::from(text)).size(10.).line_height(12.).color(muted).nowrap())
    };
    let dot = |color| div().size(px(7.)).flex_none().rounded_full().bg(color);
    let ping_text = SharedString::from(latest_ping.map_or("—".into(), |p| format!("{p} ms")));
    let loss_text = SharedString::from(format_loss(latest_loss));
    // The readings as drawn, for the self-tests (`voice-stats-popover`).
    decibell_shell::probes::text("stats-ping", &ping_text);
    decibell_shell::probes::text("stats-loss", &loss_text);
    let content = div()
        .w(px(260.))
        .relative()
        .children(decibell_shell::probes::probe("connection-stats"))
        .child(
            div()
                .border_b_1()
                .border_color(theme.color_border_divider)
                .px_4()
                .py_3()
                .child(div().mb_2p5().child(Label::new("CONNECTION").size(11.).weight(600.).tracking(0.07).color(muted)))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_4()
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_1p5()
                                .child(dot(accent))
                                .child(Label::new("Ping").size(12.).color(theme.color_text_secondary))
                                .child(
                                    Label::new(ping_text)
                                        .size(13.)
                                        .weight(600.)
                                        .color(theme.color_text_primary)
                                        .nowrap(),
                                )
                                .when_some(avg_ping.filter(|a| Some(*a) != latest_ping), |this, avg| {
                                    this.child(Label::new(SharedString::from(format!("(avg {avg} ms)"))).size(11.).color(muted).nowrap())
                                }),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_1p5()
                                .child(dot(error))
                                .child(Label::new("Loss").size(12.).color(theme.color_text_secondary))
                                .child(
                                    Label::new(loss_text)
                                        .size(13.)
                                        .weight(600.)
                                        .color(theme.color_text_primary)
                                        .nowrap(),
                                ),
                        ),
                ),
        )
        .child(
            div().px_4().pb_3().pt_2p5().child(
                div()
                    .relative()
                    .overflow_hidden()
                    .rounded(theme.radius_md)
                    .border_1()
                    .border_color(theme.color_border_divider)
                    .bg(theme.color_bg_mid)
                    .w(px(WIDTH + 2.))
                    .h(px(HEIGHT + 2.))
                    .child(
                        div()
                            .relative()
                            .w(px(WIDTH))
                            .h(px(HEIGHT))
                            .child(graph)
                            .child(axis(format!("{} ms", ping_max as u32), PAD_X + 2., PAD_TOP + 8., false))
                            .child(axis(format!("{} ms", (ping_max / 2.).round() as u32), PAD_X + 2., PAD_TOP + h * 0.5 + 3., false))
                            .child(axis("0 ms".into(), PAD_X + 2., HEIGHT - PAD_BOTTOM - 2., false))
                            .child(axis("last 5 min".into(), WIDTH - PAD_X - 2., HEIGHT - 3., true)),
                    ),
            ),
        )
        .when(samples.is_empty(), |this| {
            this.child(div().px_4().pb_3().flex().justify_center().child(Label::new("Collecting samples…").size(11.).color(muted)))
        })
        .when(!samples.is_empty() && avg_loss > 0.5, |this| {
            this.child(
                div().px_4().pb_3().child(
                    Label::new(SharedString::from(format!(
                        "Avg loss {} over window — sustained loss above 1% can cause stuttering.",
                        format_loss(avg_loss)
                    )))
                    .size(11.)
                    .line_height(17.)
                    .color(muted),
                ),
            )
        });
    Popover::new("connection-stats", point(anchor.left(), anchor.top() - px(6.)))
        .prefer(Side::Above)
        .trigger(anchor)
        .on_dismiss(|_: &DismissEvent, _, cx| close_popover(cx))
        .child(content)
}

/// A floating card that a press outside closes (the device menu, the stream-audio picker):
/// `rounded-lg border border-border bg-bg-secondary shadow-modal`.
///
/// A press that `on_trigger` claims is left to the button that opened the card, so clicking it again
/// toggles the popover closed instead of reopening it.
fn floating<F: Fn(&gpui::MouseDownEvent) -> bool + 'static>(
    id: &'static str,
    anchor: gpui::Point<Pixels>,
    prefer: Side,
    on_trigger: F,
    content: AnyElement,
    cx: &App,
) -> impl IntoElement + use<F> {
    let theme = cx.theme();
    let card = div()
        .id(id)
        .occlude()
        .rounded(theme.radius_lg)
        .border_1()
        .border_color(theme.color_border)
        .bg(theme.color_bg_secondary)
        .shadow(theme.shadow_modal.clone())
        .on_mouse_down_out(move |e: &gpui::MouseDownEvent, _, cx| {
            if on_trigger(e) {
                return;
            }
            close_popover(cx);
        })
        .relative()
        .children(decibell_shell::probes::probe(id))
        .child(content);
    decibell_ui::layer(4, Placed::new(Placement::Menu { anchor, prefer }).child(card))
}

/// A press of `button` inside `bounds`.
fn press_in(bounds: Bounds<Pixels>, button: MouseButton) -> impl Fn(&gpui::MouseDownEvent) -> bool + 'static {
    move |e| e.button == button && bounds.contains(&e.position)
}

/// The presses that toggle a device menu, `button` being mute or deafen with its arrow: a right click
/// on it, or a left click on the arrow. A left click beside the arrow mutes, and closes the menu.
fn toggles_device_menu(button: Bounds<Pixels>) -> impl Fn(&gpui::MouseDownEvent) -> bool + 'static {
    let arrow = Bounds::from_corners(point(button.right() - px(decibell_shell::DEVICE_ARROW), button.top()), button.bottom_right());
    move |e| press_in(button, MouseButton::Right)(e) || press_in(arrow, MouseButton::Left)(e)
}

/// `DeviceContextMenu`: "INPUT DEVICE" / "OUTPUT DEVICE", Default then each device, a tick on
/// the chosen one. Opens upward from the button.
fn device_menu(input: bool, anchor: Bounds<Pixels>, cx: &mut Context<PanelPopovers>) -> impl IntoElement + use<> {
    let model = Model::global(cx).clone();
    let devices = model.live.voice.devices.read(cx);
    let list = if input { devices.inputs.clone() } else { devices.outputs.clone() };
    let settings = model.settings.read(cx).get();
    let selected = if input { settings.input_device.clone() } else { settings.output_device.clone() };
    let theme = cx.theme();
    let row = |id: SharedString, name: Option<String>, label: SharedString, on: bool| {
        let probe = decibell_shell::probes::probe(id.clone());
        div()
            .id(id)
            .relative()
            .children(probe)
            .flex()
            .w_full()
            .items_center()
            .gap_2()
            .px_3()
            .py_2()
            .hover(|s| s.bg(theme.color_surface_hover))
            .cursor_pointer()
            .on_click(move |_: &ClickEvent, _, cx| {
                if input {
                    actions::voice::set_input_device(name.clone(), cx);
                } else {
                    actions::voice::set_output_device(name.clone(), cx);
                }
                close_popover(cx);
            })
            .when(on, |this| this.child(Icon::new(IconName::SettingsCheck).size(px(12.)).stroke_width(3.).color(theme.color_accent)))
            .child(
                div().when(!on, |this| this.pl_5()).child(
                    Label::new(label)
                        .size(12.)
                        .weight(if on { 600. } else { 400. })
                        .color(if on { theme.color_accent_bright } else { theme.color_text_secondary }),
                ),
            )
            .into_any_element()
    };
    use decibell_model::actions::voice::DEFAULT_COMMUNICATIONS_DEVICE;
    let is_default_on = selected.is_none()
        || (cfg!(not(target_os = "windows")) && selected.as_deref() == Some(DEFAULT_COMMUNICATIONS_DEVICE));
    let mut rows = vec![row("device-default".into(), None, "Default".into(), is_default_on)];
    #[cfg(target_os = "windows")]
    rows.push(row(
        "device-default-comms".into(),
        Some(DEFAULT_COMMUNICATIONS_DEVICE.to_string()),
        "Default (Communications)".into(),
        selected.as_deref() == Some(DEFAULT_COMMUNICATIONS_DEVICE),
    ));
    for d in &list {
        let on = selected.as_deref() == Some(&*d.name);
        let label = if d.label.is_empty() { d.name.clone() } else { d.label.clone() };
        rows.push(row(SharedString::from(format!("device-{}", d.name)), Some(d.name.to_string()), label, on));
    }
    let content = div()
        .w(px(240.))
        .child(
            div().border_b_1().border_color(theme.color_border).px_3().py_2p5().child(
                Label::new(if input { "INPUT DEVICE" } else { "OUTPUT DEVICE" }).size(11.).weight(600.).tracking(0.07).color(theme.color_text_muted),
            ),
        )
        .child(
            div()
                .relative()
                .child(div().id("device-list").max_h(px(240.)).overflow_y_scroll().py_1().children(rows))
                .children(decibell_shell::probes::probe("device-list")),
        )
        .into_any_element();
    floating(
        "device-menu",
        point(anchor.left(), anchor.top()),
        Side::Above,
        toggles_device_menu(anchor),
        content,
        cx,
    )
}

/// Compact on-the-go stream controls popover anchored to the lit Stream button (user panel,
/// voice dock, DM call dock, or top stream banner): Resolution, FPS, Share sound toggle,
/// Change source, and Stop streaming.
fn stream_controls_popover(anchor: Bounds<Pixels>, window: &mut Window, cx: &mut Context<PanelPopovers>) -> impl IntoElement + use<> {
    use decibell_model::live::voice::go_live::{StreamQuality, StreamResolution, StreamSettings, step_bitrate};

    let model = Model::global(cx).clone();
    let s = StreamSettings::of(model.settings.read(cx).get());
    let (live_spec, reconfiguring, is_window) = {
        let own = model.live.voice.own_stream.read(cx);
        let spec = own
            .live()
            .map(|l| {
                if l.height > 0 {
                    SharedString::from(format!("{}p · {} fps", l.height, l.fps))
                } else {
                    SharedString::from(format!("{} fps", l.fps))
                }
            })
            .unwrap_or_default();
        (spec, own.reconfiguring, own.source_is_window)
    };
    let encoders = crate::codecs::Encoders::global(cx).read(cx);
    let sound_available = actions::voice::can_pick_stream_audio_apps();
    let share_audio = sound_available && s.share_audio;
    let may_not_keep_up = encoders.may_not_keep_up(&s);
    let theme = cx.theme();

    let resolution = SegmentedControl::new(
        "stream-controls-resolution",
        [StreamResolution::P720, StreamResolution::P1080, StreamResolution::P1440, StreamResolution::Source]
            .into_iter()
            .map(|r| Segment::new(r, r.label()).disabled(!encoders.can_encode(r, s.fps)))
            .collect(),
        s.resolution,
    )
    .probe("stream-controls-resolution")
    .disabled(reconfiguring)
    .on_change(|v, _, cx| {
        let v = *v;
        actions::voice::update_stream_settings(
            |st| {
                st.resolution = v;
                if st.quality != StreamQuality::Custom {
                    st.video_bitrate_kbps = step_bitrate(v, st.quality);
                }
            },
            cx,
        );
        actions::voice::update_live_stream_params(cx);
    });

    let fps = SegmentedControl::new(
        "stream-controls-fps",
        [5u32, 15, 30, 60, 120]
            .into_iter()
            .map(|f| Segment::new(f, SharedString::from(f.to_string())).disabled(!encoders.can_encode(s.resolution, f)))
            .collect(),
        s.fps,
    )
    .probe("stream-controls-fps")
    .disabled(reconfiguring)
    .on_change(|v, _, cx| {
        let v = *v;
        actions::voice::update_stream_settings(|st| st.fps = v, cx);
        actions::voice::update_live_stream_params(cx);
    });

    let header = div()
        .flex()
        .items_center()
        .justify_between()
        .gap_2()
        .child(Label::new("STREAM CONTROLS").size(11.).weight(600.).tracking(0.07).color(theme.color_text_muted))
        .child(
            div()
                .flex()
                .items_center()
                .gap_1p5()
                .when(reconfiguring, |this| this.child(Spinner::ring().size(px(11.)).color(theme.color_accent)))
                .child(
                    Label::new(if reconfiguring { SharedString::new_static("Updating…") } else { live_spec })
                        .size(11.)
                        .weight(500.)
                        .color(if reconfiguring { theme.color_accent_bright } else { theme.color_text_secondary })
                        .nowrap(),
                ),
        );

    let sound_row = div()
        .flex()
        .items_center()
        .justify_between()
        .gap_3()
        .rounded(theme.radius_md)
        .border_1()
        .border_color(theme.color_border_divider)
        .bg(theme.color_bg_light)
        .px_2p5()
        .py_2()
        .child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(
                    Icon::new(IconName::SettingsSpeaker)
                        .size(px(15.))
                        .color(if share_audio { theme.color_accent } else { theme.color_text_muted }),
                )
                .child(Label::new("Share sound").size(13.).weight(500.).color(theme.color_text_primary)),
        )
        .child(
            div()
                .relative()
                .children(decibell_shell::probes::probe("stream-controls-sound"))
                .child(
                    Switch::new("stream-controls-sound", share_audio)
                        .disabled(!sound_available)
                        .on_toggle(|on, _, cx| actions::voice::set_live_stream_audio(*on, cx)),
                ),
        );

    let change_source = div()
        .id("stream-controls-change-source")
        .group("stream-controls-change-source")
        .relative()
        .children(decibell_shell::probes::probe("stream-controls-change-source"))
        .flex()
        .w_full()
        .items_center()
        .justify_between()
        .gap_2()
        .rounded(theme.radius_md)
        .px_2p5()
        .py_2()
        .hover(|st| st.bg(theme.color_surface_hover))
        .cursor_pointer()
        .on_click(|_: &ClickEvent, _, cx| {
            close_popover(cx);
            if crate::sources::supported() {
                crate::state::open_go_live_switch_source(cx);
            } else {
                actions::voice::switch_stream_source(None, None, None, false, None, cx);
            }
        })
        .child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(
                    Icon::new(if is_window { IconName::SettingsAppWindow } else { IconName::SettingsMonitor })
                        .size(px(15.))
                        .color(theme.color_text_secondary)
                        .group_hover("stream-controls-change-source", theme.color_text_bright),
                )
                .child(Label::new("Change source").size(13.).weight(500.).color(theme.color_text_primary)),
        )
        .child(
            Icon::new(IconName::ChevronRight)
                .size(px(13.))
                .color(theme.color_text_muted)
                .group_hover("stream-controls-change-source", theme.color_text_primary),
        );

    let stop_row = div()
        .id("stream-controls-stop")
        .relative()
        .children(decibell_shell::probes::probe("stream-controls-stop"))
        .flex()
        .w_full()
        .items_center()
        .gap_2()
        .rounded(theme.radius_md)
        .px_2p5()
        .py_2()
        .hover(|st| st.bg(theme.color_error.opacity(0.12)))
        .cursor_pointer()
        .on_click(|_: &ClickEvent, _, cx| {
            close_popover(cx);
            actions::voice::stop_stream(cx);
        })
        .child(Icon::new(IconName::StageStopShare).size(px(15.)).color(theme.color_error))
        .child(Label::new("Stop streaming").size(13.).weight(500.).color(theme.color_error));

    let content = div()
        .w(px(284.))
        .p_3()
        .flex()
        .flex_col()
        .gap_3()
        .child(header)
        .child(
            div()
                .flex()
                .flex_col()
                .gap_1p5()
                .child(Label::new("Resolution").size(11.5).weight(500.).color(theme.color_text_secondary))
                .child(resolution),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .gap_1p5()
                .child(Label::new("Frame rate").size(11.5).weight(500.).color(theme.color_text_secondary))
                .child(fps)
                .when(may_not_keep_up, |this| {
                    this.child(Label::new(crate::go_live::FPS_NOTE).size(11.).line_height(15.5).color(theme.color_text_muted))
                }),
        )
        .child(sound_row)
        .child(div().h(px(1.)).bg(theme.color_border_divider))
        .child(div().flex().flex_col().gap_0p5().child(change_source).child(stop_row))
        .into_any_element();

    let viewport = decibell_ui::visible_window_bounds(window, cx);
    let est = px(310.);
    let above = anchor.bottom() + est + px(8.) > viewport.bottom() && anchor.top() - viewport.top() > est;
    let at = if above { point(anchor.left(), anchor.top() - px(8.)) } else { point(anchor.left(), anchor.bottom() + px(8.)) };
    floating(
        "stream-controls",
        at,
        if above { Side::Above } else { Side::Below },
        press_in(anchor, MouseButton::Left),
        content,
        cx,
    )
}

/// `StreamAudioPopover`: "STREAM SOUND" over the app picker, 300 px wide, above its button when
/// the button sits low on the screen.
fn stream_audio_popover(anchor: Bounds<Pixels>, window: &mut Window, cx: &mut Context<PanelPopovers>) -> impl IntoElement + use<> {
    let theme = cx.theme();
    let viewport = decibell_ui::visible_window_bounds(window, cx);
    let est = px(280.);
    let above = anchor.bottom() + est + px(8.) > viewport.bottom() && anchor.top() - viewport.top() > est;
    let content = div()
        .w(px(300.))
        .p_3()
        .flex()
        .flex_col()
        .gap_2()
        .child(Label::new("STREAM SOUND").size(11.).weight(600.).tracking(0.07).color(theme.color_text_muted))
        .child(crate::go_live::audio_app_picker(true, window, cx))
        .into_any_element();
    let at = if above { point(anchor.left(), anchor.top() - px(8.)) } else { point(anchor.left(), anchor.bottom() + px(8.)) };
    floating(
        "stream-audio",
        at,
        if above { Side::Above } else { Side::Below },
        press_in(anchor, MouseButton::Left),
        content,
        cx,
    )
}

/// Fast-attack / slow-decay dB meter smoothing at ~16 Hz (`mic_test::smooth`).
fn smooth_db(previous: f32, target: f32) -> f32 {
    let per_report = |k: f32| 1. - (1. - k).powf(60. / 16.);
    if (target - previous).abs() < 0.001 {
        return target;
    }
    let speed = if target > previous { per_report(0.5) } else { per_report(0.15) };
    previous + (target - previous) * speed
}

impl PanelPopovers {
    /// Combined tabbed Mic & Spatial Audio popover anchored above the user panel's Audio Controls button.
    /// Remembers the last active tab in `AppSettings::audio_popover_tab` and smoothly animates width
    /// and height when switching between tabs.
    fn audio_controls_popover(&mut self, anchor: Bounds<Pixels>, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let tab = self.active_audio_tab(cx);
        let target_w = tab.width();

        let (m_tab, m_h) = self.audio_tab_measured.get();
        if m_h > 1. {
            self.audio_tab_cached_h[m_tab.index()] = Some(m_h);
        }

        let mut display_w = target_w;
        let mut anim_body_h: Option<f32> = None;
        let mut content_opacity = 1.0f32;
        let mut content_offset_y = 0.0f32;
        let mut needs_next_frame = false;

        if let Some(morph) = &mut self.audio_morph {
            if let Some(fresh_h) = self.audio_tab_cached_h[tab.index()]
                && morph.to_h.is_none_or(|prev| (prev - fresh_h).abs() >= 0.5)
            {
                morph.to_h = Some(fresh_h);
            }
            if cx.reduce_motion() {
                self.audio_morph = None;
            } else if let Some(to_h) = morph.to_h {
                let now = decibell_ui::motion::now(cx);
                let started = *morph.started.get_or_insert(now);
                let raw = (now.saturating_duration_since(started).as_secs_f32() / TAB_MORPH_DURATION.as_secs_f32()).min(1.0);
                if raw >= 1.0 {
                    self.audio_morph = None;
                } else {
                    let e = TAB_MORPH_EASE.y(raw as f64) as f32;
                    display_w = morph.from_w + (morph.to_w - morph.from_w) * e;
                    anim_body_h = Some(morph.from_h + (to_h - morph.from_h) * e);
                    content_opacity = ((raw - 0.08) / 0.62).clamp(0.0, 1.0);
                    content_offset_y = 6.0 * (1.0 - e);
                    needs_next_frame = true;
                }
            } else {
                // Waiting one frame for the newly selected tab's natural height probe.
                display_w = morph.from_w;
                anim_body_h = Some(morph.from_h);
                content_opacity = 0.0;
                content_offset_y = 6.0;
                needs_next_frame = true;
            }
        }
        if needs_next_frame {
            let weak = cx.weak_entity();
            window.on_next_frame(move |_, cx| {
                let _ = weak.update(cx, |_, cx| cx.notify());
            });
            window.request_animation_frame();
        }
        let current_h = anim_body_h.or(self.audio_tab_cached_h[tab.index()]).unwrap_or(0.);
        self.audio_last_body_size = (display_w, current_h);

        let (spatial_enabled, suppressing) = {
            let cfg = Model::global(cx).settings.read(cx).get();
            (cfg.spatial_audio_enabled, cfg.noise_suppression_level > 0 && !cfg.studio_mode)
        };
        let theme = cx.theme();
        let tab_button = |id: &'static str, which: AudioTab, icon: IconName, label: &'static str, active_dot: Option<gpui::Hsla>| {
            let selected = tab == which;
            let on_click = cx.listener(move |this, _: &ClickEvent, _, cx| this.switch_audio_tab(which, cx));
            div()
                .id(id)
                .relative()
                .children(decibell_shell::probes::probe(id))
                .flex()
                .flex_1()
                .min_w_0()
                .h(px(26.))
                .items_center()
                .justify_center()
                .gap_1p5()
                .rounded(theme.radius_sm)
                .border_1()
                .border_color(if selected { theme.color_border } else { gpui::transparent_black() })
                .bg(if selected { theme.color_bg_lighter } else { gpui::transparent_black() })
                .when(!selected, |this| this.hover(|s| s.bg(theme.color_surface_hover)))
                .cursor_pointer()
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(on_click)
                .child(Icon::new(icon).size(px(13.)).color(if selected {
                    theme.color_accent_bright
                } else {
                    theme.color_text_muted
                }))
                .child(
                    Label::new(label)
                        .size(12.)
                        .weight(if selected { 600. } else { 500. })
                        .color(if selected {
                            theme.color_text_bright
                        } else {
                            theme.color_text_secondary
                        })
                        .nowrap(),
                )
                .when_some(active_dot, |this, dot_color| {
                    this.child(div().size(px(5.)).flex_none().rounded_full().bg(dot_color))
                })
        };

        let tab_bar = div()
            .flex()
            .w_full()
            .border_b_1()
            .border_color(theme.color_border_divider)
            .px_2p5()
            .py_2()
            .child(
                div()
                    .flex()
                    .w_full()
                    .items_center()
                    .gap(px(2.))
                    .rounded(theme.radius_md)
                    .border_1()
                    .border_color(theme.color_border_divider)
                    .bg(theme.color_bg_darkest)
                    .p(px(2.))
                    .child(tab_button(
                        "audio-tab-mic",
                        AudioTab::Mic,
                        IconName::SettingsWaves,
                        "Mic",
                        suppressing.then_some(theme.color_accent),
                    ))
                    .child(tab_button(
                        "audio-tab-spatial",
                        AudioTab::Spatial,
                        IconName::StageSpatial,
                        "Spatial Audio",
                        spatial_enabled.then_some(theme.color_success),
                    )),
            );

        let tab_content: AnyElement = match tab {
            AudioTab::Mic => self.mic_tab_content(cx).into_any_element(),
            AudioTab::Spatial => self.spatial.clone().into_any_element(),
        };

        let measured_cell = self.audio_tab_measured.clone();
        let body_probe = canvas(
            move |bounds, _, _| {
                let h = f32::from(bounds.size.height);
                if h > 1. {
                    measured_cell.set((tab, h));
                }
            },
            |_, _, _, _| {},
        )
        .absolute()
        .size_full();

        let body = div()
            .flex()
            .flex_col()
            .w(px(display_w))
            .when_some(anim_body_h, |this, h| this.h(px(h)).overflow_hidden())
            .child(
                div()
                    .relative()
                    .flex_none()
                    .w(px(target_w))
                    .opacity(content_opacity)
                    .top(px(content_offset_y))
                    .child(body_probe)
                    .child(tab_content),
            );

        let card = div()
            .id("audio-controls-card")
            .relative()
            .children(decibell_shell::probes::probe("audio-controls-popover"))
            .w(px(display_w))
            .flex()
            .flex_col()
            .child(tab_bar)
            .child(body);

        Popover::new("audio-controls", point(anchor.left(), anchor.top() - px(8.)))
            .prefer(Side::Above)
            .trigger(anchor)
            .on_dismiss(|_: &DismissEvent, _, cx| close_popover(cx))
            .child(card)
    }

    /// Quick Mic Test & Noise Cancelling tab content inside the Audio Controls popover.
    fn mic_tab_content(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let model = Model::global(cx);
        let cfg = model.settings.read(cx).get();
        let (ns_level, studio) = (cfg.noise_suppression_level, cfg.studio_mode);
        let me = model.auth.read(cx).uid;
        let speaking = model.live.voice.speaking.read(cx).is_speaking(me);
        let loopback = self.mic_loopback;
        let level_frac = ((self.mic_level_db + 60.) / 60.).clamp(0., 1.);
        let clipping = self.mic_clipping;
        let toggle_loopback = cx.listener(|this, _: &ClickEvent, _, cx| this.toggle_mic_loopback(cx));

        let ns_mode = ns_level.min(2);

        let theme = cx.theme();
        let style = theme.style;
        let active_bg = hsla(style.server_tile_active_bg);
        let active_border = hsla(style.server_tile_active_border);

        let meter_color = if clipping {
            theme.color_error
        } else if speaking || level_frac > 0.12 {
            theme.color_success
        } else {
            theme.color_text_muted
        };

        let test_btn = div()
            .id("mic-control-loopback")
            .flex()
            .flex_none()
            .items_center()
            .gap_1p5()
            .rounded(theme.radius_sm)
            .border_1()
            .border_color(if loopback { active_border } else { theme.color_border })
            .bg(if loopback { active_bg } else { theme.color_bg_light })
            .px_2()
            .py_1()
            .hover(|s| s.bg(if loopback { active_bg } else { theme.color_surface_hover }))
            .cursor_pointer()
            .on_click(toggle_loopback)
            .child(
                Icon::new(IconName::StageMic)
                    .size(px(12.))
                    .color(if loopback { theme.color_accent_bright } else { theme.color_text_secondary }),
            )
            .child(
                Label::new(if loopback { "Stop test" } else { "Hear myself" })
                    .size(11.)
                    .weight(500.)
                    .color(if loopback { theme.color_accent_bright } else { theme.color_text_primary }),
            );

        let meter_box = div()
            .flex()
            .flex_col()
            .gap_2()
            .rounded(theme.radius_md)
            .border_1()
            .border_color(theme.color_border_divider)
            .bg(theme.color_bg_darkest)
            .p_2p5()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1p5()
                            .child(Label::new("Input level").size(12.).weight(500.).color(theme.color_text_primary))
                            .when(clipping, |this| {
                                this.child(
                                    Label::new("Clipping")
                                        .size(10.5)
                                        .weight(600.)
                                        .color(theme.color_error),
                                )
                            }),
                    )
                    .child(test_btn),
            )
            .child(
                div()
                    .h(px(7.))
                    .w_full()
                    .overflow_hidden()
                    .rounded_full()
                    .border_1()
                    .border_color(theme.color_border_divider)
                    .bg(theme.color_bg_lighter)
                    .child(div().h_full().w(relative(level_frac)).rounded_full().bg(meter_color)),
            );

        let ns_seg = SegmentedControl::new(
            "mic-control-ns",
            vec![
                Segment::new(0u8, "Off"),
                Segment::new(1u8, "Standard"),
                Segment::new(2u8, "Enhanced"),
            ],
            ns_mode,
        )
        .disabled(studio)
        .on_change(move |next: &u8, _, cx| {
            if !studio {
                actions::voice::set_noise_suppression_level(*next, cx);
            }
        });

        div()
            .id("mic-control-card")
            .relative()
            .children(decibell_shell::probes::probe("mic-control-tab"))
            .w(px(MIC_TAB_WIDTH))
            .p_3()
            .flex()
            .flex_col()
            .gap_2p5()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(meter_box)
            .when(studio, |this| {
                this.child(
                    div()
                        .rounded(theme.radius_sm)
                        .border_1()
                        .border_color(theme.color_warning.opacity(0.25))
                        .bg(theme.color_warning.opacity(0.08))
                        .px_2()
                        .py_1p5()
                        .child(
                            Label::new("Processing is bypassed while Studio Mode is active.")
                                .size(11.)
                                .line_height(15.)
                                .color(theme.color_warning),
                        ),
                )
            })
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1p5()
                    .when(studio, |this| this.opacity(0.45))
                    .child(SectionLabel::new("Noise suppression"))
                    .child(ns_seg),
            )
    }
}

/// The stream menu's keyboard focus, as the kit's menus have it (`decibell_ui::ContextMenu`): a
/// handle per control, none a tab stop (↑ / ↓ move between them), made when a menu opens (`seq`);
/// the first control takes focus as it opens.
struct StreamMenuFocus {
    seq: u64,
    mute: FocusHandle,
    volume: FocusHandle,
    reset: FocusHandle,
    duck: FocusHandle,
    amount: FocusHandle,
    stats: FocusHandle,
    clear_annotations: FocusHandle,
    stop: FocusHandle,
    focused_first: bool,
}

impl StreamMenuFocus {
    fn new(seq: u64, cx: &mut App) -> Self {
        let handle = || cx.focus_handle().tab_stop(false);
        Self {
            seq,
            mute: handle(),
            volume: handle(),
            reset: handle(),
            duck: handle(),
            amount: handle(),
            stats: handle(),
            clear_annotations: handle(),
            stop: handle(),
            focused_first: false,
        }
    }
}

thread_local! {
    /// With test probes on: the open stream menu's controls by name, for the self-tests to tell
    /// which one has the keyboard focus ([`focused_stream_menu_row`]).
    static MENU_FOCUS: std::cell::RefCell<Vec<(&'static str, FocusHandle)>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Which control of the open stream menu has the keyboard focus (with test probes on; none
/// otherwise): "mute", "volume", "reset", "duck", "amount", "stop".
pub fn focused_stream_menu_row(window: &Window) -> Option<&'static str> {
    MENU_FOCUS.with(|m| m.borrow().iter().find(|(_, handle)| handle.is_focused(window)).map(|(name, _)| *name))
}

/// Right-click context menu on a watched stream tile: stream mute + volume slider (when the stream
/// has audio and isn't our own preview) and Stop watching. The keyboard opens it too (the
/// context-menu key or Shift+F10 on a focused stream: `decibell_ui::opens_context_menu`) and works
/// it as the kit's menus: the first control takes focus, ↑ / ↓ (a slider's too) and Home / End move
/// between the controls, Enter / Space press a row, ← / → move a slider, Escape closes it.
fn stream_menu(
    owner: Uid,
    anchor: gpui::Point<Pixels>,
    focus: &mut StreamMenuFocus,
    window: &mut Window,
    cx: &mut Context<PanelPopovers>,
) -> Option<AnyElement> {
    let seq = focus.seq;
    let model = Model::global(cx).clone();
    let me = model.auth.read(cx).uid;
    let (connected, in_call) = {
        let s = model.live.voice.session.read(cx);
        (s.connected(), s.call_peer.is_some())
    };
    if !model.live.voice.watching.read(cx).list().contains(&owner) {
        return None;
    }
    let is_focused = model.live.voice.watching.read(cx).focused == Some(owner);
    let info = model.live.voice.streams.read(cx).session(connected.as_ref(), in_call).into_iter().find(|s| s.owner_uid == owner)?;
    let show_audio = owner != me && info.has_audio;
    let volume = VoiceUi::global(cx).read(cx).stream_gain.volume;
    let muted = volume == 0;
    let (ducking_enabled, ducking_amount, show_stream_stats) = {
        let s = model.settings.read(cx).get();
        (s.stream_ducking_enabled, s.stream_ducking_amount.min(100), s.show_stream_stats)
    };
    // The controls in order, for the arrow keys; the first takes focus as the menu opens (after a
    // right click too, as the kit's menus: drawn focused only while the keyboard is in use).
    let mut order: Vec<(&'static str, FocusHandle)> = Vec::new();
    if show_audio {
        order.push(("mute", focus.mute.clone()));
        order.push(("volume", focus.volume.clone()));
        order.push(("reset", focus.reset.clone()));
        order.push(("duck", focus.duck.clone()));
        if ducking_enabled {
            order.push(("amount", focus.amount.clone()));
        }
    }
    let own = owner == me && me > 0;
    let show_clear_annotations = own && actions::annotations::has_own_stream_annotations(cx);
    if is_focused {
        order.push(("stats", focus.stats.clone()));
    }
    if show_clear_annotations {
        order.push(("clear-annotations", focus.clear_annotations.clone()));
    }
    order.push(("stop", focus.stop.clone()));
    if !focus.focused_first {
        focus.focused_first = true;
        let first = order[0].1.clone();
        window.defer(cx, move |window, cx| first.focus(window, cx));
    }
    if decibell_shell::probes::enabled() {
        MENU_FOCUS.with(|m| *m.borrow_mut() = order.clone());
    }
    let handles: std::rc::Rc<[FocusHandle]> = order.iter().map(|(_, h)| h.clone()).collect();
    let theme = cx.theme();
    let (accent, accent_bright, divider, error, hover_bg, primary, secondary, muted_fg, radius) = (
        theme.color_accent,
        theme.color_accent_bright,
        theme.color_border_divider,
        theme.color_error,
        theme.color_surface_hover,
        theme.color_text_primary,
        theme.color_text_secondary,
        theme.color_text_muted,
        theme.radius_md,
    );
    let focus_ring = theme.shadow_ring.clone();

    let nav = handles.clone();
    let ends = handles.clone();
    let mut content = div()
        .id("stream-menu-body")
        .w(px(220.))
        // ↑ / ↓ move between the controls before a focused slider can take them (it keeps ← / →);
        // Home / End reach a row only when no slider took them (a slider's own ends).
        .capture_key_down(move |e: &KeyDownEvent, window, cx| {
            if matches!(e.keystroke.key.as_str(), "up" | "down") && decibell_ui::move_menu_focus(&nav, &e.keystroke, window, cx) {
                cx.stop_propagation();
            }
        })
        .on_key_down(move |e: &KeyDownEvent, window, cx| {
            if matches!(e.keystroke.key.as_str(), "home" | "end") && decibell_ui::move_menu_focus(&ends, &e.keystroke, window, cx) {
                cx.stop_propagation();
            }
        });
    if show_audio {
        let (fg, bg) = if muted { (error, error.opacity(0.1)) } else { (secondary, gpui::transparent_black()) };
        let ring = focus_ring.clone();
        let mute_row = div()
            .id("stream-menu-mute")
            .track_focus(&focus.mute)
            .relative()
            .children(decibell_shell::probes::probe("stream-menu:mute"))
            .flex()
            .w_full()
            .items_center()
            .gap_2()
            .rounded(radius)
            .bg(bg)
            .px_2p5()
            .py_2()
            .when(!muted, |this| this.hover(move |s| s.bg(hover_bg).text_color(primary)))
            // From the keyboard it looks as it does under the pointer (a muted row, which has no
            // hover look, takes the focus ring).
            .focus_visible(move |s| if muted { s.shadow(ring) } else { s.bg(hover_bg).text_color(primary) })
            .text_color(fg)
            .cursor_pointer()
            .on_click(|_: &ClickEvent, _, cx| {
                VoiceUi::global(cx).update(cx, |u, cx| u.toggle_stream_mute(cx));
            })
            .child(
                Icon::new(if muted { IconName::StageSpeaker } else { IconName::StageSpeakerMuted })
                    .size(px(16.))
                    .color(if muted { error } else { muted_fg }),
            )
            .child(Label::new(if muted { "Unmute stream" } else { "Mute stream" }).size(13.).weight(500.));

        let ring = focus_ring.clone();
        let volume_section = div()
            .px_3p5()
            .py_3()
            .child(
                div()
                    .mb_2p5()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(Label::new("STREAM VOLUME").size(11.).weight(600.).tracking(0.07).color(muted_fg))
                    .child(
                        // A tab stop that Enter / Space press, with the focus ring (audit 2, D-20).
                        div()
                            .id("stream-menu-volume-reset")
                            .track_focus(&focus.reset)
                            .relative()
                            .children(decibell_shell::probes::probe("stream-menu:volume-reset"))
                            .rounded(theme.radius_sm)
                            .cursor_pointer()
                            .text_color(accent_bright)
                            .hover(move |s| s.text_color(accent))
                            .focus_visible(move |s| s.text_color(accent).shadow(ring))
                            .tooltip(decibell_ui::title_tooltip("Reset to 100%"))
                            .on_click(|_: &ClickEvent, _, cx| {
                                VoiceUi::global(cx).update(cx, |u, cx| u.set_stream_volume(100, cx));
                            })
                            .child(Label::new("Reset").size(11.).weight(500.)),
                    ),
            )
            .child(
                div()
                    .relative()
                    .children(decibell_shell::probes::probe("stream-menu:volume"))
                    .mb_2()
                    .py(px(5.))
                    .child(
                        Slider::new("stream-menu-volume", volume as f32, MIN_PERCENT as f32, MAX_PERCENT as f32)
                            .step(1.)
                            .ticks([DEFAULT_PERCENT as f32])
                            .fill()
                            .focus_handle(focus.volume.clone())
                            .on_change(|v, window, cx| {
                                let pct = v.round() as u16;
                                let pct = if !window.last_input_was_keyboard() && pct.abs_diff(100) <= 3 { 100 } else { pct };
                                VoiceUi::global(cx).update(cx, |u, cx| u.set_stream_volume(pct, cx));
                            }),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(Label::new(SharedString::from(format!("{volume}%"))).size(11.).weight(500.).color(theme.color_text_primary))
                    .child(
                        Label::new(SharedString::from(gain::format_db(gain::percent_to_db(volume as f64))))
                            .size(11.)
                            .color(muted_fg),
                    ),
            );

        let (on_accent, surface_alt) = (theme.color_on_accent, theme.color_bg_lighter);
        let duck_row = div()
            .id("stream-menu-ducking")
            .track_focus(&focus.duck)
            .relative()
            .children(decibell_shell::probes::probe("stream-menu:ducking"))
            .flex()
            .w_full()
            .items_center()
            .justify_between()
            .gap_2()
            .rounded(radius)
            .px_2p5()
            .py_2()
            .text_color(if ducking_enabled { primary } else { secondary })
            .hover(move |s| s.bg(hover_bg).text_color(primary))
            .focus_visible(move |s| s.bg(hover_bg).text_color(primary))
            .cursor_pointer()
            .on_click(move |_: &ClickEvent, _, cx| {
                actions::voice::set_stream_ducking_enabled(!ducking_enabled, cx);
            })
            .child(Label::new("Duck when others speak").size(13.).weight(500.))
            .child(
                div()
                    .flex()
                    .flex_none()
                    .size_4()
                    .items_center()
                    .justify_center()
                    .rounded(theme.radius_sm)
                    .border_1()
                    .border_color(if ducking_enabled { accent } else { divider })
                    .bg(if ducking_enabled { accent } else { surface_alt })
                    .when(ducking_enabled, |this| {
                        this.child(Icon::new(IconName::SettingsCheck).size(px(10.)).stroke_width(3.).color(on_accent))
                    }),
            );

        content = content
            .child(div().px(px(5.)).py_1().child(mute_row))
            .child(div().mx_2p5().h(px(1.)).bg(divider))
            .child(volume_section)
            .child(div().mx_2p5().h(px(1.)).bg(divider))
            .child(div().px(px(5.)).py_1().child(duck_row))
            .when(ducking_enabled, |this| {
                this.child(
                    div()
                        .px_3p5()
                        .pb_3()
                        .pt_1()
                        .child(
                            div()
                                .mb_2()
                                .flex()
                                .items_center()
                                .justify_between()
                                .child(Label::new("DUCKING AMOUNT").size(11.).weight(600.).tracking(0.07).color(muted_fg))
                                .child(Label::new(SharedString::from(format!("{ducking_amount}%"))).size(11.).weight(500.).color(primary)),
                        )
                        .child(
                            div()
                                .relative()
                                .children(decibell_shell::probes::probe("stream-menu:ducking-amount"))
                                .py(px(5.))
                                .child(
                                    Slider::new("stream-menu-ducking-amount", ducking_amount as f32, 0., 100.)
                                        .step(1.)
                                        .fill()
                                        .focus_handle(focus.amount.clone())
                                        .on_change(|v, _, cx| {
                                            actions::voice::set_stream_ducking_amount(v.round() as u8, cx);
                                        }),
                                ),
                        ),
                )
            });
    }

    if is_focused {
        let (on_accent, surface_alt) = (theme.color_on_accent, theme.color_bg_lighter);
        let stats_row = div()
            .id("stream-menu-stats")
            .track_focus(&focus.stats)
            .relative()
            .children(decibell_shell::probes::probe("stream-menu:stats"))
            .flex()
            .w_full()
            .items_center()
            .justify_between()
            .gap_2()
            .rounded(radius)
            .px_2p5()
            .py_2()
            .text_color(if show_stream_stats { primary } else { secondary })
            .hover(move |s| s.bg(hover_bg).text_color(primary))
            .focus_visible(move |s| s.bg(hover_bg).text_color(primary))
            .cursor_pointer()
            .on_click(move |_: &ClickEvent, _, cx| {
                actions::voice::set_show_stream_stats(!show_stream_stats, cx);
            })
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(Icon::new(IconName::StageStats).size(px(15.)).color(if show_stream_stats { accent } else { muted_fg }))
                    .child(Label::new("Show stream stats").size(13.).weight(500.)),
            )
            .child(
                div()
                    .flex()
                    .flex_none()
                    .size_4()
                    .items_center()
                    .justify_center()
                    .rounded(theme.radius_sm)
                    .border_1()
                    .border_color(if show_stream_stats { accent } else { divider })
                    .bg(if show_stream_stats { accent } else { surface_alt })
                    .when(show_stream_stats, |this| {
                        this.child(Icon::new(IconName::SettingsCheck).size(px(10.)).stroke_width(3.).color(on_accent))
                    }),
            );
        content = content.child(
            div()
                .when(show_audio, |this| this.border_t_1().border_color(divider))
                .px(px(5.))
                .py_1()
                .child(stats_row),
        );
    }

    if show_clear_annotations {
        let clear_row = div()
            .id("stream-menu-clear-annotations")
            .track_focus(&focus.clear_annotations)
            .relative()
            .children(decibell_shell::probes::probe("stream-menu:clear-annotations"))
            .flex()
            .w_full()
            .items_center()
            .gap_2()
            .rounded(radius)
            .px_2p5()
            .py_2()
            .text_color(secondary)
            .hover(move |s| s.bg(hover_bg).text_color(primary))
            .focus_visible(move |s| s.bg(hover_bg).text_color(primary))
            .cursor_pointer()
            .on_click(|_: &ClickEvent, _, cx| {
                actions::annotations::clear_own_stream_annotations(cx);
                close_popover(cx);
            })
            .child(Icon::new(IconName::SettingsTrash).size(px(15.)).color(muted_fg))
            .child(Label::new("Clear all annotations").size(13.).weight(500.));
        content = content.child(
            div()
                .when(show_audio || is_focused, |this| this.border_t_1().border_color(divider))
                .px(px(5.))
                .py_1()
                .child(clear_row),
        );
    }

    let stop_bg = error.opacity(0.1);
    let stop_row = div()
        .id("stream-menu-stop")
        .track_focus(&focus.stop)
        .relative()
        .children(decibell_shell::probes::probe("stream-menu:stop"))
        .flex()
        .w_full()
        .items_center()
        .gap_2()
        .rounded(radius)
        .px_2p5()
        .py_2()
        .text_color(error)
        .hover(move |s| s.bg(stop_bg))
        .focus_visible(move |s| s.bg(stop_bg))
        .cursor_pointer()
        .on_click(move |_: &ClickEvent, _, cx| {
            if own {
                actions::voice::stop_stream(cx);
            } else {
                crate::focus::stop_watching(owner, cx);
            }
            close_popover(cx);
        })
        .child(Icon::new(if own { IconName::StageStopShare } else { IconName::StageEyeOff }).size(px(16.)).color(error))
        .child(Label::new(if own { "Stop sharing" } else { "Stop watching" }).size(13.).weight(500.));

    content = content.child(
        div()
            .when(show_audio || is_focused || show_clear_annotations, |this| this.border_t_1().border_color(divider))
            .px(px(5.))
            .py_1()
            .child(stop_row),
    );

    Some(
        Popover::new(("stream-menu", seq), anchor)
            .on_dismiss(|_: &DismissEvent, _, cx| close_popover(cx))
            .child(content)
            .into_any_element(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_arrow_and_a_right_click_toggle_a_device_menu_and_the_button_closes_it() {
        // Mute with its arrow: 46 px wide from 100, the arrow its last 14.
        let toggles = toggles_device_menu(Bounds::new(point(px(100.), px(500.)), gpui::size(px(46.), px(32.))));
        let press = |button, x: f32, y: f32| gpui::MouseDownEvent { button, position: point(px(x), px(y)), ..Default::default() };
        assert!(toggles(&press(MouseButton::Left, 139., 516.)), "the arrow");
        assert!(toggles(&press(MouseButton::Right, 139., 516.)), "a right click on the arrow");
        assert!(toggles(&press(MouseButton::Right, 110., 516.)), "a right click on mute");
        assert!(!toggles(&press(MouseButton::Left, 110., 516.)), "a click on mute closes the menu");
        assert!(!toggles(&press(MouseButton::Left, 139., 480.)), "a click above the arrow closes it");
    }

    #[gpui::test]
    fn audio_controls_popover_remembers_tab_and_smoothly_resizes(cx: &mut gpui::TestAppContext) {
        use decibell_shell::probes;
        use gpui::{Modifiers, size};

        probes::enable_for_selftest();
        probes::forget_all();
        let model = cx.update(|cx| {
            decibell_ui::init(cx, decibell_theme::ThemeId::default()).expect("theme and fonts");
            cx.set_reduce_motion(false);
            Model::init(cx, None)
        });
        let (_, cx) = cx.add_window_view(|_, cx| PanelPopovers::new(cx));
        cx.simulate_resize(size(px(900.), px(720.)));

        let anchor = Bounds::new(point(px(160.), px(640.)), size(px(28.), px(30.)));
        cx.update(|_, cx| {
            VoiceUi::global(cx).update(cx, |u, cx| u.toggle_popover(PanelPopover::AudioControls(anchor), cx));
        });
        cx.run_until_parked();

        // Defaults to the Mic tab.
        assert!(probes::bounds("mic-control-tab").is_some(), "mic tab should be shown first");
        assert!(probes::bounds("spatial-stage").is_none(), "spatial stage should not be shown on mic tab");
        let mic_card = probes::bounds("audio-controls-popover").expect("audio popover drawn");
        assert!((f32::from(mic_card.size.width) - MIC_TAB_WIDTH).abs() <= 1.);

        // Switching to Spatial Audio saves the setting and starts a smooth resize animation.
        let spatial_tab = probes::bounds("audio-tab-spatial").expect("spatial tab button");
        cx.simulate_click(spatial_tab.center(), Modifiers::none());
        cx.run_until_parked();
        cx.update(|_, cx| {
            assert_eq!(model.settings.read(cx).get().audio_popover_tab, "spatial");
        });
        // Frame 1 measures Spatial Audio's natural height and arms the morph clock.
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();

        // Advance partway through the 240 ms morph and verify intermediate interpolated dimensions.
        cx.background_executor.advance_clock(Duration::from_millis(80));
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();
        let mid_card = probes::bounds("audio-controls-popover").expect("audio popover mid-morph");
        assert!(
            f32::from(mid_card.size.width) > MIC_TAB_WIDTH && f32::from(mid_card.size.width) < crate::spatial::POPOVER_WIDTH,
            "expected smooth intermediate width between {MIC_TAB_WIDTH} and {}, got {:?}",
            crate::spatial::POPOVER_WIDTH,
            mid_card.size
        );
        assert!(
            f32::from(mid_card.size.height) > f32::from(mic_card.size.height),
            "expected height to grow smoothly during transition: mic={:?} mid={:?}",
            mic_card.size,
            mid_card.size
        );

        // Advance past the duration so the morph settles cleanly on Spatial Audio.
        cx.background_executor.advance_clock(Duration::from_millis(300));
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();
        let spatial_card = probes::bounds("audio-controls-popover").expect("audio popover settled");
        assert!((f32::from(spatial_card.size.width) - crate::spatial::POPOVER_WIDTH).abs() <= 1.);
        assert!(f32::from(spatial_card.size.height) > f32::from(mid_card.size.height));
        assert!(probes::bounds("spatial-stage").is_some(), "spatial stage should be drawn");

        // Close and reopen: remembers Spatial Audio immediately.
        probes::forget_all();
        cx.update(|_, cx| {
            let ui = VoiceUi::global(cx);
            ui.update(cx, |u, cx| u.close_popover(cx));
        });
        cx.run_until_parked();
        cx.update(|_, cx| {
            let ui = VoiceUi::global(cx);
            ui.update(cx, |u, cx| u.toggle_popover(PanelPopover::AudioControls(anchor), cx));
        });
        cx.run_until_parked();
        assert!(probes::bounds("spatial-stage").is_some(), "should reopen on remembered spatial tab");
        assert!(probes::bounds("mic-control-tab").is_none());

        // Switching back to Mic updates the remembered setting.
        let mic_tab = probes::bounds("audio-tab-mic").expect("mic tab button");
        cx.simulate_click(mic_tab.center(), Modifiers::none());
        cx.run_until_parked();
        cx.background_executor.advance_clock(Duration::from_millis(350));
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();
        cx.update(|_, cx| {
            assert_eq!(model.settings.read(cx).get().audio_popover_tab, "mic");
        });
        assert!(probes::bounds("mic-control-tab").is_some());
    }
}
