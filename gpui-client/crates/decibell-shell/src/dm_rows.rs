//! The DM rows the shell draws from `model.dm.list` (the chat half's `DmList`): the conversation
//! list of the DM sidebar (`ConversationSidebar.tsx`' rows) and the server bar's unread-DM tiles
//! (`ServerBar.tsx`' `UnreadDmTiles`). The conversation itself is [`crate::Slot::Dm`]'s.
//!
//! Keyboard (audit 2, A-19): every row and every unread-DM tile is a tab stop with the kit's
//! focus ring (after keyboard input only); Enter / Space open the conversation; ↑ / ↓ (Home / End)
//! move along the list, which keeps the focused row in view. Nothing changes for the pointer.

use std::collections::HashMap;
use std::rc::Rc;

use decibell_common::{
    ActivityBadge, ActivityLine, AvatarDot, StatusMessageText, StreamingBadge, StreamingLine, UserAvatar, Watch,
    activity_of, is_streaming, presence_of, status_message_of,
};
use decibell_model::dm::Conversation;
use decibell_model::regional::Regional;
use decibell_model::stores::navigation::ActiveView;
use decibell_model::stores::notifications::{NotificationKey, NotificationSettingsEvent, unix_now_secs};
use decibell_model::{Model, Uid, actions};
use decibell_ui::{
    ActiveTheme as _, ContextMenu, DismissEvent, FontRole, Icon, IconName, Label, MenuEntry, MenuItem, ScrollAlign,
    ScrollArea, ScrollHandle, StripHandle, title_tooltip,
};
use gpui::{
    AnyElement, ClickEvent, Context, FocusHandle, IntoElement, KeyDownEvent, MouseButton, MouseDownEvent, Pixels, Point,
    Render, SharedString, Window, canvas, div, prelude::*, px,
};

use crate::ink::Ink;
use crate::notif_menu::{NotifMenuExpand, append_mute_entries};
use crate::server_bar::{FocusList, TILE_HEIGHT, arrow_target, is_activation, is_plain, ring};

/// `9` → "9", `120` → "99+".
fn unread_label(unread: i64) -> SharedString {
    if unread > 99 { "99+".into() } else { Regional::get().group_signed(unread).into() }
}

fn name_of(conversation: &Conversation, cx: &gpui::App) -> SharedString {
    decibell_common::user_name(conversation.peer, &conversation.username, cx)
}

/// The red count on a DM avatar (`-top-1 -right-1 h-[18px] rounded-full border-[2px] bg-error
/// text-[10px] font-semibold text-white`), its border the surface behind it. It places itself
/// against its parent (Taffy positions an absolute box against its direct parent, not the nearest
/// positioned ancestor): make it a direct child of the avatar's box, and give it the tooltip
/// itself, never a wrapper (a wrapper in the flow sits under the avatar, and the badge with it).
fn unread_badge(unread: i64, border: gpui::Hsla, ink: &Ink, min_width: bool) -> gpui::Div {
    div()
        .absolute()
        .top(px(-4.))
        .right(px(-4.))
        .flex()
        .h(px(18.))
        .when(min_width, |this| this.min_w(px(18.)).px_1())
        .when(!min_width, |this| this.w(px(18.)))
        .items_center()
        .justify_center()
        .rounded_full()
        .border_2()
        .border_color(border)
        .bg(ink.color_error)
        // `text-white` on the error red: a literal of the renderer.
        .child(Label::new(unread_label(unread)).size(10.).line_height(10.).weight(600.).color(gpui::white()))
}

/// The conversation list (the default of [`crate::Slot::DmList`]).
pub struct DmRows {
    scroll: ScrollHandle,
    /// Each row's focus handle.
    focus: HashMap<Uid, FocusHandle>,
    /// The rows in drawn order (the arrow keys' path).
    order: Vec<Uid>,
    /// The row that had the focus at the last render: a newly focused one is brought into view.
    focused: Option<Uid>,
    /// Right-click context menu on a DM row: `(position, peer_uid)`.
    dm_menu: Option<(Point<Pixels>, Uid)>,
    dm_menu_expand: NotifMenuExpand,
    _watch: Watch,
}

impl DmRows {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let model = Model::global(cx).clone();
        let mut watch = Watch::new();
        watch
            .store(&model.dm.list, cx)
            .event(&model.notifications, cx, |_, ev: &NotificationSettingsEvent| {
                matches!(ev, NotificationSettingsEvent::Loaded | NotificationSettingsEvent::Changed(NotificationKey::Dm(_)))
            })
            .store_if(&model.nav, cx, |_, nav, _| nav.active_view == ActiveView::Dm || nav.active_view == ActiveView::Home)
            .people(cx, |_, _| true);
        Self {
            scroll: ScrollHandle::new(),
            focus: HashMap::new(),
            order: Vec::new(),
            focused: None,
            dm_menu: None,
            dm_menu_expand: NotifMenuExpand::default(),
            _watch: watch,
        }
    }

    /// ↑ / ↓ / Home / End move along the rows; Enter / Space are the focused row's (its click).
    fn key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let Some(at) = self.order.iter().position(|p| self.focus.get(p).is_some_and(|h| h.is_focused(window))) else { return };
        if is_activation(event) {
            cx.stop_propagation();
            return;
        }
        if !is_plain(event) {
            return;
        }
        if let Some(next) = arrow_target(&event.keystroke.key, "up", "down", at, self.order.len())
            && let Some(handle) = self.focus.get(&self.order[next])
        {
            handle.focus(window, cx);
            cx.stop_propagation();
        }
    }
}

/// A canvas over the newly focused row that brings it into the list's view (once: the next
/// frame applies it).
fn reveal_row(scroll: ScrollHandle) -> impl IntoElement {
    canvas(
        move |bounds, window, _| {
            let viewport = scroll.viewport_bounds();
            let top = bounds.top() - viewport.top() + scroll.offset();
            scroll.scroll_into_view(top, bounds.size.height, ScrollAlign::Nearest);
            window.request_animation_frame();
        },
        |_, _, _, _| {},
    )
    .absolute()
    .top_0()
    .left_0()
    .size_full()
}

impl Render for DmRows {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let model = Model::global(cx).clone();
        let ink = crate::ink::base(cx);
        let (scale, text_member, text_micro) = (
            cx.theme().scaled.list_row_avatar_scale,
            cx.theme().scaled.text_member,
            cx.theme().scaled.text_micro,
        );
        let dmbar = cx.theme().color_bg_dmbar;
        let ring = ring(cx);
        let in_dm = model.nav.read(cx).active_view == ActiveView::Dm;
        let list = model.dm.list.read(cx);
        let active = list.active_peer.filter(|_| in_dm);
        let mut rows: Vec<AnyElement> = Vec::new();
        let order: Vec<Uid> = list.sorted().iter().copied().filter(|p| list.get(*p).is_some()).collect();
        self.focus.retain(|p, _| order.contains(p));
        for peer in &order {
            if !self.focus.contains_key(peer) {
                self.focus.insert(*peer, cx.focus_handle().tab_stop(true));
            }
        }
        let focused = order.iter().copied().find(|p| self.focus[p].is_focused(window));
        let reveal = (focused != self.focused).then_some(focused).flatten();
        self.focused = focused;
        if crate::probes::enabled() {
            let ring = focused.is_some() && window.last_input_was_keyboard();
            let what = focused.map_or(String::new(), |p| format!("{p}{}", if ring { " ring" } else { "" }));
            crate::probes::text("dm-rows-focus", &what.into());
        }
        let now = unix_now_secs();
        let notif = model.notifications.read(cx);
        for peer in list.sorted().iter() {
            let Some(c) = list.get(*peer) else { continue };
            let name = name_of(c, cx);
            let is_active = active == Some(*peer);
            let is_muted = notif.is_dm_muted(*peer, now);
            let status = presence_of(*peer, false, cx);
            let message = status_message_of(*peer, cx);
            let activity = activity_of(*peer, cx);
            let streaming = is_streaming(*peer, cx);
            let (peer, unread) = (*peer, if is_muted { 0 } else { c.unread });
            let open_name = name.clone();
            let ring = ring.clone();
            rows.push(
                div()
                    .id(("dm-row", peer as u64))
                    .track_focus(&self.focus[&peer])
                    .focus_visible(move |s| s.shadow(ring))
                    .when(reveal == Some(peer), |this| this.child(reveal_row(self.scroll.clone())))
                    .flex()
                    .w_full()
                    .items_center()
                    .py(px(8. * scale))
                    .px(px(10. * scale))
                    .gap(px(10. * scale))
                    .rounded(ink.radius_md)
                    .cursor_pointer()
                    .when(is_muted && !is_active, |this| this.opacity(0.45))
                    .text_color(if is_active {
                        ink.color_text_bright
                    } else if is_muted {
                        ink.color_text_muted
                    } else {
                        ink.color_text_secondary
                    })
                    .map(|this| {
                        if is_active {
                            this.bg(ink.color_accent_soft)
                        } else {
                            let (bg, fg) = (ink.color_surface_hover, ink.color_text_primary);
                            this.hover(move |s| s.bg(bg).text_color(fg))
                        }
                    })
                    .relative()
                    .children(crate::probes::probe(format!("dm-row:{peer}")))
                    .on_click(move |_: &ClickEvent, _, cx| actions::dm::open_dm(peer, open_name.clone(), cx))
                    .on_mouse_down(MouseButton::Right, cx.listener(move |this, e: &MouseDownEvent, _, cx| {
                        cx.stop_propagation();
                        this.dm_menu = Some((e.position, peer));
                        this.dm_menu_expand = NotifMenuExpand::default();
                        cx.notify();
                    }))
                    .child(
                        div()
                            .relative()
                            .flex_none()
                            .children(crate::probes::probe(format!("dm-row-avatar:{peer}")))
                            .child(
                                // The dot's ring is `--color-bg-dmbar` (the chrome ground), as the renderer's.
                                UserAvatar::new(peer, name.clone(), 34. * scale)
                                    .dot(AvatarDot::new(status, dmbar, 12. * scale).ring_width(2.)),
                            )
                            .when(unread > 0, |this| {
                                // The badge at the avatar's top-right corner, clear of the status dot
                                // (audit2-themes T-1: a tooltip wrapper had put it on the dot).
                                this.child(
                                    unread_badge(unread, ink.color_bg_dark, &ink, false)
                                        .id(("dm-row-unread", peer as u64))
                                        .children(crate::probes::probe(format!("dm-row-unread:{peer}")))
                                        .tooltip(title_tooltip(SharedString::from(format!("{unread} unread")))),
                                )
                            }),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_w_0()
                            .child(
                                Label::new(name)
                                    .font(FontRole::Channel)
                                    .size(text_member + 1.5)
                                    .line_height(20.)
                                    .weight(400.)
                                    .truncate(),
                            )
                            .children(match (message, streaming, activity) {
                                (Some(message), streaming, activity) => Some(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap_1()
                                        .min_w_0()
                                        .when(streaming, |row| {
                                            row.child(StreamingBadge::new(("dm-row-live", peer as u64)).size(14.))
                                        })
                                        .when_some((!streaming).then_some(activity).flatten(), |row, act| {
                                            row.child(
                                                ActivityBadge::new(("dm-row-act", peer as u64), act)
                                                    .size(16.)
                                                    .glyph_size(14.),
                                            )
                                        })
                                        .child(
                                            div().min_w_0().child(
                                                StatusMessageText::new(message)
                                                    .size(text_micro + 1.5)
                                                    .line_height(16.)
                                                    .emoji_size(14.)
                                                    .color(ink.color_text_secondary),
                                            ),
                                        )
                                        .into_any_element(),
                                ),
                                (None, true, _) => Some(
                                    StreamingLine::new()
                                        .size(text_micro)
                                        .line_height(16.)
                                        .icon_size(14.)
                                        .into_any_element(),
                                ),
                                (None, false, Some(activity)) => Some(
                                    ActivityLine::new(activity)
                                        .size(text_micro)
                                        .line_height(16.)
                                        .icon_size(14.)
                                        .color(ink.color_text_muted)
                                        .into_any_element(),
                                ),
                                (None, false, None) => None,
                            }),
                    )
                    .when(is_muted, |this| {
                        this.child(
                            Icon::new(IconName::ContentVolumeMuted)
                                .size(px(13.))
                                .color(ink.color_text_muted),
                        )
                    })
                    .into_any_element(),
            );
        }
        // The self-tests read the drawn order (only with probes on: nothing is built otherwise).
        if crate::probes::enabled() {
            let drawn: String = order.iter().map(|peer| format!("{peer}\n")).collect();
            crate::probes::text("dm-rows", &drawn.into());
        }
        let empty = rows.is_empty();
        self.order = order;
        let dm_menu = self.dm_menu.map(|(at, peer)| {
            let (unread_count, last_id) = {
                let dm = model.dm.list.read(cx);
                let unread = dm.get(peer).map_or(0, |c| c.unread);
                let from_slice = dm.newest_loaded_id(peer, cx);
                let from_last = dm.get(peer).and_then(|c| c.last_message.as_ref()).map_or(0, |m| m.id);
                (unread, from_slice.max(from_last))
            };
            let mut entries: Vec<MenuEntry> = Vec::new();
            if unread_count > 0 {
                entries.push(
                    MenuItem::new("Mark as Read")
                        .icon(IconName::SettingsCheck)
                        .on_click(move |_, _, cx| actions::notifications::mark_dm_read_now(peer, cx))
                        .into(),
                );
            } else if last_id > 0 {
                entries.push(
                    MenuItem::new("Mark as Unread")
                        .on_click(move |_, _, cx| actions::notifications::mark_dm_unread(peer, last_id, cx))
                        .into(),
                );
            }
            if !entries.is_empty() {
                entries.push(MenuEntry::Separator);
            }
            let weak_mute = cx.weak_entity();
            append_mute_entries(
                &mut entries,
                NotificationKey::Dm(peer),
                "Mute User",
                "Unmute User",
                self.dm_menu_expand.mute,
                Rc::new(move |cx| {
                    let _ = weak_mute.update(cx, |this, cx| {
                        this.dm_menu_expand.mute = !this.dm_menu_expand.mute;
                        cx.notify();
                    });
                }),
                cx,
            );
            ContextMenu::new("dm-row-menu", at)
                .width(px(210.))
                .entries(entries)
                .on_dismiss(cx.listener(|this, _: &DismissEvent, _, cx| {
                    this.dm_menu = None;
                    this.dm_menu_expand = NotifMenuExpand::default();
                    cx.notify();
                }))
        });
        div()
            .relative()
            .size_full()
            .child(
                ScrollArea::new("dm-list").track_scroll(&self.scroll).size_full().child(
                    div()
                        .px_2()
                        .py_2p5()
                        .flex()
                        .flex_col()
                        .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| this.key_down(event, window, cx)))
                        .children(rows)
                        .when(empty, |this| {
                            this.child(
                                div()
                                    .flex()
                                    .justify_center()
                                    .pt_8()
                                    .child(Label::new("No conversations yet").size(12.).color(ink.color_text_muted)),
                            )
                        }),
                ),
            )
            .children(dm_menu)
    }
}

/// The server bar's unread-DM tiles: one avatar tile per conversation with unread messages, most
/// recent first, then a divider; nothing while everything is read. A click opens the
/// conversation (which marks it read, and the tile goes).
pub struct UnreadDmTiles {
    /// Each tile's focus handle (Enter / Space open the conversation).
    focus: HashMap<Uid, FocusHandle>,
    /// In the server bar: its list of these handles in drawn order (its arrow keys), and its strip
    /// (a conversation that becomes unread is brought into view).
    bar: Option<(FocusList, StripHandle)>,
    /// The conversations drawn at the last render.
    shown: Vec<Uid>,
    _watch: Watch,
}

impl UnreadDmTiles {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let model = Model::global(cx).clone();
        let mut watch = Watch::new();
        watch
            .store(&model.dm.list, cx)
            .event(&model.notifications, cx, |_, ev: &NotificationSettingsEvent| {
                matches!(ev, NotificationSettingsEvent::Loaded | NotificationSettingsEvent::Changed(NotificationKey::Dm(_)))
            })
            .people(cx, |_, _| true);
        Self { focus: HashMap::new(), bar: None, shown: Vec::new(), _watch: watch }
    }

    /// The tiles in the server bar's strip.
    pub(crate) fn in_bar(focus: FocusList, strip: StripHandle, cx: &mut Context<Self>) -> Self {
        Self { bar: Some((focus, strip)), ..Self::new(cx) }
    }
}

impl Render for UnreadDmTiles {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let model = Model::global(cx).clone();
        let ink = crate::ink::base(cx);
        let now = unix_now_secs();
        let notif = model.notifications.read(cx);
        let list = model.dm.list.read(cx);
        let unread: Vec<(Uid, SharedString, i64)> = list
            .sorted()
            .iter()
            .filter_map(|peer| list.get(*peer))
            .filter(|c| c.unread > 0 && !notif.is_dm_muted(c.peer, now))
            .map(|c| (c.peer, name_of(c, cx), c.unread))
            .collect();
        self.focus.retain(|p, _| unread.iter().any(|(u, ..)| u == p));
        for (peer, ..) in &unread {
            if !self.focus.contains_key(peer) {
                self.focus.insert(*peer, cx.focus_handle().tab_stop(true));
            }
        }
        if let Some((focus, strip)) = &self.bar {
            *focus.borrow_mut() = unread.iter().map(|(peer, ..)| self.focus[peer].clone()).collect();
            if unread.iter().any(|(peer, ..)| !self.shown.contains(peer)) {
                strip.reveal(0);
            }
        }
        self.shown = unread.iter().map(|(peer, ..)| *peer).collect();
        if unread.is_empty() {
            return div().into_any_element();
        }
        let ring = ring(cx);
        div()
            .flex()
            .items_center()
            .gap_2()
            .children(unread.into_iter().map(|(peer, name, count)| {
                let title: SharedString = format!("{name} — {} unread", unread_label(count)).into();
                let open_name = name.clone();
                let ring = ring.clone();
                div()
                    .id(("unread-dm", peer as u64))
                    .track_focus(&self.focus[&peer])
                    .focus_visible(move |s| s.shadow(ring))
                    .rounded_full()
                    .relative()
                    .children(crate::probes::probe(format!("unread-dm:{peer}")))
                    .flex_none()
                    .cursor_pointer()
                    .tooltip(title_tooltip(title))
                    .on_click(move |_: &ClickEvent, _, cx| actions::dm::open_dm(peer, open_name.clone(), cx))
                    .child(UserAvatar::new(peer, name, TILE_HEIGHT))
                    .child(unread_badge(count, ink.color_bg_darkest, &ink, true))
            }))
            .child(div().mx_1().flex_none().h_6().w(px(1.)).bg(ink.color_border_divider))
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unread_label_caps_at_99_plus() {
        assert_eq!(unread_label(9).as_ref(), "9");
        assert_eq!(unread_label(120).as_ref(), "99+");
    }
}
