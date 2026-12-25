//! The server bar (`features/servers/ServerBar.tsx`): the home button, the unread-DM tiles (a
//! slot: they need the DM store), one tile per community the account is connected to or
//! auto-rejoining, and the browse button. There is no tile context menu and no drag to reorder
//! (leaving is in the channel sidebar's server menu).
//!
//! Home and Browse are pinned; the unread-DM tiles and the community tiles between them scroll
//! sideways in a [`ScrollStrip`] when they don't fit (audit 2, A-15: from five communities in an
//! 800 px window the last tiles and Browse were past the window's edge): the wheel in either axis,
//! no scrollbar, an edge fade where tiles continue. The active community's tile is brought into
//! view when the active community changes, a new unread-DM tile when it appears, and a tile when
//! it takes the keyboard focus.
//!
//! Keyboard (A-19): Home, the unread-DM tiles, every tile a click does something on and Browse are
//! tab stops with the kit's focus ring (shown after keyboard input only, as on the kit's buttons);
//! Enter / Space open them, ← / → (Home / End) move along the bar. Nothing changes for the
//! pointer.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;

use base64::Engine as _;
use decibell_common::Watch;
use decibell_model::stores::navigation::ActiveView;
use decibell_model::stores::notifications::{NotificationKey, NotificationSettingsEvent, unix_now_secs};
use decibell_model::stores::read_state::ReadStateEvent;
use decibell_model::{Model, ServerId, actions};
use decibell_ui::identity::ramp_index;
use decibell_ui::{
    ActiveTheme as _, ContextMenu, DismissEvent, FontRole, Icon, IconName, Label, MenuEntry, MenuItem, ScrollStrip,
    StripHandle, hsla, title_tooltip,
};
use gpui::{
    AnyElement, App, BoxShadow, ClickEvent, Context, FocusHandle, Hsla, Image, ImageFormat, ImageSource, IntoElement,
    KeyDownEvent, MouseButton, MouseDownEvent, ObjectFit, Pixels, Point, Render, SharedString, Window, div, img,
    linear_color_stop, linear_gradient, prelude::*, px,
};

use crate::notif_menu::{NotifMenuExpand, append_level_entries, append_mute_entries, mention_pill};
use crate::slots::{PaneHost, Slot};

/// Focus handles a view fills as it renders, in drawn order, for the arrow keys of the view
/// around it (the unread-DM tiles' for the bar).
pub(crate) type FocusList = Rc<RefCell<Vec<FocusHandle>>>;

/// The move an arrow key (or Home / End) asks for along `len` focusable items from `at` (the
/// focused one), wrapping as the kit's menus do; `None` for any other key. `back` / `forward`
/// name the axis's keys ("left" / "right" for the bar, "up" / "down" for a list).
pub(crate) fn arrow_target(key: &str, back: &str, forward: &str, at: usize, len: usize) -> Option<usize> {
    if len == 0 {
        return None;
    }
    match key {
        k if k == forward => Some((at + 1) % len),
        k if k == back => Some((at + len - 1) % len),
        "home" => Some(0),
        "end" => Some(len - 1),
        _ => None,
    }
}

/// Unmodified Enter or Space: a focused item's own click takes it (on the key's release); the
/// window's "type to compose" must not take it first.
pub(crate) fn is_activation(event: &KeyDownEvent) -> bool {
    let m = event.keystroke.modifiers;
    matches!(event.keystroke.key.as_str(), "enter" | "space") && !(m.control || m.alt || m.platform || m.shift || m.function)
}

/// Unmodified (shift aside) arrow and Home / End keys.
pub(crate) fn is_plain(event: &KeyDownEvent) -> bool {
    let m = event.keystroke.modifiers;
    !(m.control || m.alt || m.platform || m.function || m.shift)
}

/// The kit's focus ring (`shadow_ring`), for `focus_visible`.
pub(crate) fn ring(cx: &App) -> Vec<BoxShadow> {
    cx.theme().shadow_ring.clone()
}

/// `TILE_WIDTH` × `TILE_HEIGHT` (`serverTileDimensions.ts`); the DM tiles and the home / browse
/// buttons share the height.
pub const TILE_WIDTH: f32 = 128.;
pub const TILE_HEIGHT: f32 = 44.;
/// `h-[64px]`.
pub const BAR_HEIGHT: f32 = 64.;

/// A community picture, decoded from central's `data:` URL once per version.
struct Picture {
    version: SharedString,
    image: Option<Arc<Image>>,
}

pub struct ServerBar {
    /// What of the navigation the bar shows: the view and the active community.
    nav: (ActiveView, Option<ServerId>),
    /// Picture versions asked for (the renderer's module-level `inflightFetches`).
    asked: HashMap<ServerId, SharedString>,
    pictures: HashMap<ServerId, Picture>,
    unread_dms: PaneHost,
    /// The scroll position of the tiles between Home and Browse.
    strip: StripHandle,
    /// The active community changed: its tile is brought into view as soon as it is drawn.
    reveal_active: bool,
    home_focus: FocusHandle,
    browse_focus: FocusHandle,
    tile_focus: HashMap<ServerId, FocusHandle>,
    /// The tiles a click does something on, in drawn order (the arrow keys' path).
    focusable_tiles: Vec<ServerId>,
    /// The unread-DM tiles' handles (their view fills it).
    unread_focus: FocusList,
    /// The tile that had the focus at the last render (a newly focused one is brought into view).
    focused_tile: Option<FocusTarget>,
    /// Right-click context menu on a server tile: `(position, server_id)`.
    tile_menu: Option<(Point<Pixels>, ServerId)>,
    tile_menu_expand: NotifMenuExpand,
    _watch: Watch,
}

/// What of the strip holds the focus.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum FocusTarget {
    Unread(usize),
    Tile(ServerId),
}

impl ServerBar {
    pub fn new(_window: &mut Window, cx: &mut Context<Self>) -> Self {
        let model = Model::global(cx).clone();
        let mut watch = Watch::new();
        watch
            .store(&model.servers, cx)
            .store(&model.connections, cx)
            .event(&model.read_state, cx, |_, _: &ReadStateEvent| true)
            .event(&model.notifications, cx, |_, _: &NotificationSettingsEvent| true)
            .store_if(&model.nav, cx, |this, nav, _| {
            let next = (nav.active_view, nav.active_server);
            let changed = std::mem::replace(&mut this.nav, next) != next;
            if changed {
                this.reveal_active = true;
            }
            changed
        });
        let nav = model.nav.read(cx);
        Self {
            nav: (nav.active_view, nav.active_server),
            asked: HashMap::new(),
            pictures: HashMap::new(),
            unread_dms: PaneHost::default(),
            strip: StripHandle::new(),
            reveal_active: true,
            home_focus: cx.focus_handle().tab_stop(true),
            browse_focus: cx.focus_handle().tab_stop(true),
            tile_focus: HashMap::new(),
            focusable_tiles: Vec::new(),
            unread_focus: FocusList::default(),
            focused_tile: None,
            tile_menu: None,
            tile_menu_expand: NotifMenuExpand::default(),
            _watch: watch,
        }
    }

    /// Every focusable item of the bar in order: Home, the unread-DM tiles, the tiles, Browse.
    fn focus_order(&self) -> Vec<FocusHandle> {
        let mut order = vec![self.home_focus.clone()];
        order.extend(self.unread_focus.borrow().iter().cloned());
        order.extend(self.focusable_tiles.iter().filter_map(|id| self.tile_focus.get(id).cloned()));
        order.push(self.browse_focus.clone());
        order
    }

    /// ← / → / Home / End move along the bar; Enter / Space are the focused item's (its click).
    fn key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let order = self.focus_order();
        let Some(at) = order.iter().position(|h| h.is_focused(window)) else { return };
        if is_activation(event) {
            cx.stop_propagation();
            return;
        }
        if !is_plain(event) {
            return;
        }
        let key = event.keystroke.key.as_str();
        if let Some(next) = arrow_target(key, "left", "right", at, order.len()) {
            order[next].focus(window, cx);
            cx.stop_propagation();
        } else if matches!(key, "up" | "down") {
            // Not the composer's "edit the last message" while the bar has the focus.
            cx.stop_propagation();
        }
    }

    /// The decoded picture of `server` at `version`, fetching it (once per version) when central
    /// hasn't sent the bytes yet.
    fn picture(&mut self, server: ServerId, version: &SharedString, cx: &mut Context<Self>) -> Option<Arc<Image>> {
        let model = Model::global(cx).clone();
        let data = model.servers.read(cx).picture(server).cloned();
        let Some(data) = data else {
            if self.asked.get(&server) != Some(version) {
                self.asked.insert(server, version.clone());
                cx.defer(move |cx| actions::servers::fetch_server_picture(server, cx));
            }
            return None;
        };
        if let Some(picture) = self.pictures.get(&server)
            && picture.version == *version
        {
            return picture.image.clone();
        }
        let image = decode_data_url(&data);
        if image.is_none() {
            log::warn!("[server bar] community {server}'s picture isn't a data URL of an image within the picture caps");
        }
        self.pictures.insert(server, Picture { version: version.clone(), image: image.clone() });
        image
    }
}

/// `data:image/<type>;base64,<bytes>` → an image GPUI decodes when drawn, through the bound every
/// picture from the network passes (`network_picture::image`: a header over the caps is refused
/// before GPUI decodes anything; audit 2, B-16).
pub fn decode_data_url(url: &str) -> Option<Arc<Image>> {
    let rest = url.strip_prefix("data:")?;
    let (meta, payload) = rest.split_once(',')?;
    let mime = meta.strip_suffix(";base64")?;
    let format = match mime {
        "image/jpeg" | "image/jpg" => ImageFormat::Jpeg,
        "image/png" => ImageFormat::Png,
        "image/webp" => ImageFormat::Webp,
        "image/gif" => ImageFormat::Gif,
        _ => return None,
    };
    let bytes = base64::engine::general_purpose::STANDARD.decode(payload).ok()?;
    decibell_model::network_picture::image(format, bytes)
}

/// A square button of the bar (home, browse): `TILE_HEIGHT` square.
fn square(id: &'static str) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .flex()
        .flex_none()
        .size(px(TILE_HEIGHT))
        .items_center()
        .justify_center()
        .cursor_pointer()
}

impl Render for ServerBar {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let model = Model::global(cx).clone();
        let chrome = crate::ink::base(cx);
        let (view, active_server) = self.nav;

        // The tiles: memberships connected or still connecting, in the order central listed them.
        let tiles: Vec<(ServerId, SharedString, Pending, SharedString)> = {
            let servers = model.servers.read(cx);
            let connections = model.connections.read(cx);
            servers
                .servers()
                .iter()
                .filter(|s| connections.is_connected(s.id) || connections.is_pending(s.id))
                .map(|s| {
                    let pending = match (connections.is_pending(s.id), connections.trouble(s.id)) {
                        (false, _) => Pending::No,
                        (true, None) => Pending::Connecting,
                        (true, Some(t)) if t.cert.is_some() => Pending::CertChanged,
                        (true, Some(t)) if t.waiting_for_sign_in => Pending::WaitingForSignIn,
                        (true, Some(_)) => Pending::Unreachable,
                    };
                    (s.id, s.name.clone(), pending, servers.picture_version(s.id).to_string().into())
                })
                .collect()
        };

        self.pictures.retain(|id, _| tiles.iter().any(|(tid, _, _, _)| tid == id));
        self.asked.retain(|id, _| tiles.iter().any(|(tid, _, _, _)| tid == id));
        self.tile_focus.retain(|id, _| tiles.iter().any(|(tid, _, _, _)| tid == id));
        for (id, _, _, _) in &tiles {
            if !self.tile_focus.contains_key(id) {
                self.tile_focus.insert(*id, cx.focus_handle());
            }
        }
        // A "Connecting…" tile takes no click, so no focus either.
        self.focusable_tiles = tiles.iter().filter(|(_, _, state, _)| *state != Pending::Connecting).map(|(id, _, _, _)| *id).collect();

        // What to bring into view: the strip's children are the unread-DM tiles' view, then the
        // tiles. A tile that just took the focus first, else the active community's after a switch.
        let focused = {
            let unread = self.unread_focus.borrow().iter().position(|h| h.is_focused(window)).map(FocusTarget::Unread);
            unread.or_else(|| tiles.iter().find(|(id, ..)| self.tile_focus[id].is_focused(window)).map(|(id, ..)| FocusTarget::Tile(*id)))
        };
        let index_of = |id: ServerId| tiles.iter().position(|(tid, ..)| *tid == id).map(|i| i + 1);
        if focused != self.focused_tile {
            self.focused_tile = focused;
            match focused {
                Some(FocusTarget::Unread(_)) => self.strip.reveal(0),
                Some(FocusTarget::Tile(id)) => {
                    if let Some(index) = index_of(id) {
                        self.strip.reveal(index);
                    }
                }
                None => {}
            }
        }
        // The self-tests read what has the focus, and whether its ring shows (keyboard only).
        if crate::probes::enabled() {
            let what = if self.home_focus.is_focused(window) {
                "home".to_string()
            } else if self.browse_focus.is_focused(window) {
                "browse".to_string()
            } else {
                match focused {
                    Some(FocusTarget::Unread(i)) => format!("unread:{i}"),
                    Some(FocusTarget::Tile(id)) => format!("tile:{}", id.get()),
                    None => String::new(),
                }
            };
            let ring = !what.is_empty() && window.last_input_was_keyboard();
            crate::probes::text("server-bar-focus", &format!("{what}{}", if ring { " ring" } else { "" }).into());
        }
        if self.reveal_active {
            match active_server.filter(|_| matches!(view, ActiveView::Server | ActiveView::Voice | ActiveView::Clips)) {
                // Not drawn yet (its membership is on its way): kept until it is.
                Some(id) => {
                    if let Some(index) = index_of(id) {
                        self.strip.reveal(index);
                        self.reveal_active = false;
                    }
                }
                None => self.reveal_active = false,
            }
        }

        let ring = ring(cx);
        let home_active = matches!(view, ActiveView::Home | ActiveView::Dm);
        let home = square("server-bar-home")
            .track_focus(&self.home_focus)
            .focus_visible({
                let ring = ring.clone();
                move |s| s.shadow(ring)
            })
            .relative()
            .children(crate::probes::probe("home"))
            .rounded(chrome.radius_md)
            .map(|this| {
                if home_active {
                    this.bg(chrome.color_accent)
                } else {
                    this.bg(chrome.color_bg_dark)
                        .border_1()
                        .border_color(chrome.color_border_divider)
                        .hover(|s| s.bg(chrome.color_surface_hover).border_color(chrome.color_border))
                }
            })
            .group("server-bar-home")
            .on_click(|_: &ClickEvent, _, cx| actions::servers::open_home(cx))
            .child(
                Icon::new(IconName::ShellHome)
                    .size(px(22.))
                    .color(if home_active { chrome.color_on_accent } else { chrome.color_text_secondary })
                    .group_hover(
                        "server-bar-home",
                        if home_active { chrome.color_on_accent } else { chrome.color_text_primary },
                    ),
            );

        let image_cache = decibell_common::shared_image_cache(cx);
        let now = unix_now_secs();
        let mut tile_elements: Vec<AnyElement> = Vec::with_capacity(tiles.len());
        for (id, name, state, version) in tiles {
            // Active only while the user looks at it (server or voice view): on home / browse /
            // dm the active community is remembered but not shown as active.
            let active = active_server == Some(id) && matches!(view, ActiveView::Server | ActiveView::Voice | ActiveView::Clips);
            let picture = if version.is_empty() { None } else { Some(self.picture(id, &version, cx)) };
            let focus = self.tile_focus[&id].clone();
            let (has_unread, mentions, is_muted) = {
                let notif = model.notifications.read(cx);
                let (unread, mentions) = model.read_state.read(cx).server_summary(id, &notif, now);
                (unread, mentions, notif.is_server_muted(id, now))
            };
            let weak = cx.weak_entity();
            let on_right_click: Rc<dyn Fn(Point<Pixels>, &mut App)> = Rc::new(move |pos, cx| {
                let _ = weak.update(cx, |this, cx| {
                    this.tile_menu = Some((pos, id));
                    this.tile_menu_expand = NotifMenuExpand::default();
                    cx.notify();
                });
            });
            tile_elements.push(tile(
                id,
                name,
                state,
                active,
                has_unread,
                mentions,
                is_muted,
                picture,
                &image_cache,
                focus,
                on_right_click,
                cx,
            ));
        }
        let any_tiles = !tile_elements.is_empty();

        let browse_active = view == ActiveView::Browse;
        let browse = square("server-bar-browse")
            .track_focus(&self.browse_focus)
            .focus_visible(move |s| s.shadow(ring))
            .relative()
            .children(crate::probes::probe("browse"))
            .rounded(chrome.radius_md)
            .group("server-bar-browse")
            .map(|this| {
                if browse_active {
                    this.bg(chrome.color_success)
                } else {
                    this.border_1()
                        .border_dashed()
                        .border_color(chrome.color_border)
                        .hover(|s| s.border_color(chrome.color_accent).bg(chrome.color_accent_soft))
                }
            })
            .tooltip(title_tooltip("Browse servers"))
            .on_click({
                let nav = model.nav.clone();
                move |_: &ClickEvent, _, cx| nav.update(cx, |nav, cx| nav.set_active_view(ActiveView::Browse, cx))
            })
            .child(
                Icon::new(IconName::SettingsPlus)
                    .size(px(20.))
                    .color(if browse_active { chrome.color_on_accent } else { chrome.color_text_muted })
                    .group_hover("server-bar-browse", if browse_active { chrome.color_on_accent } else { chrome.color_accent }),
            );

        let tiles = {
            let (focus, strip) = (self.unread_focus.clone(), self.strip.clone());
            move |_: &mut Window, cx: &mut App| -> gpui::AnyView {
                let (focus, strip) = (focus.clone(), strip.clone());
                cx.new(move |cx| crate::dm_rows::UnreadDmTiles::in_bar(focus, strip, cx)).into()
            }
        };
        let unread = self.unread_dms.view(Slot::UnreadDms, window, cx, Some(&tiles));

        // The tiles between Home and Browse scroll; spaced as one row with Browse used to be (the
        // unread view's slot takes a gap even while it draws nothing), so a bar that fits looks
        // the same as before.
        let strip = ScrollStrip::new("server-bar-strip")
            .track_scroll(&self.strip)
            .probe("server-bar-strip")
            .flex_initial()
            .h_full()
            .item_gap(px(8.))
            .item_padding(px(8.))
            .fade(chrome.color_bg_darkest)
            .bleed(px(4.))
            .child(unread)
            .children(tile_elements);

        let tile_menu = self.tile_menu.map(|(at, server_id)| {
            let mut entries: Vec<MenuEntry> = Vec::new();
            entries.push(
                MenuItem::new("Mark Server as Read")
                    .icon(IconName::SettingsCheck)
                    .hint("Shift+Esc")
                    .on_click(move |_, _, cx| actions::notifications::mark_server_read(server_id, cx))
                    .into(),
            );
            entries.push(MenuEntry::Separator);
            let weak_mute = cx.weak_entity();
            append_mute_entries(
                &mut entries,
                NotificationKey::Server(server_id),
                "Mute Server",
                "Unmute Server",
                self.tile_menu_expand.mute,
                Rc::new(move |cx| {
                    let _ = weak_mute.update(cx, |this, cx| {
                        this.tile_menu_expand.mute = !this.tile_menu_expand.mute;
                        cx.notify();
                    });
                }),
                cx,
            );
            let weak_level = cx.weak_entity();
            append_level_entries(
                &mut entries,
                NotificationKey::Server(server_id),
                false,
                self.tile_menu_expand.level,
                Rc::new(move |cx| {
                    let _ = weak_level.update(cx, |this, cx| {
                        this.tile_menu_expand.level = !this.tile_menu_expand.level;
                        cx.notify();
                    });
                }),
                cx,
            );
            ContextMenu::new("server-tile-menu", at)
                .width(px(230.))
                .entries(entries)
                .on_dismiss(cx.listener(|this, _: &DismissEvent, _, cx| {
                    this.tile_menu = None;
                    this.tile_menu_expand = NotifMenuExpand::default();
                    cx.notify();
                }))
        });

        div()
            .relative()
            .flex()
            .w_full()
            .h(px(BAR_HEIGHT))
            .items_center()
            .bg(chrome.color_bg_darkest)
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| this.key_down(event, window, cx)))
            .child(div().flex().flex_none().items_center().px_2().child(home))
            .child(div().flex_none().h_7().w(px(1.)).bg(chrome.color_border_divider))
            .child(strip)
            .when(any_tiles, |this| this.child(div().mx_1().flex_none().h_6().w(px(1.)).bg(chrome.color_border_divider)))
            .child(div().flex().flex_none().items_center().when(any_tiles, |this| this.pl_2()).pr_2().child(browse))
            .children(tile_menu)
    }
}

/// Crisp 2 px bottom accent bar flush inside an active server tile.
fn active_rail(accent: Hsla) -> impl IntoElement + use<> {
    div()
        .absolute()
        .bottom_0()
        .left_0()
        .right_0()
        .h(px(2.))
        .bg(accent)
}

/// A tile's community while the core connects to it on its own (the sign-in's auto-rejoin).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Pending {
    /// Connected: the tile opens the community.
    No,
    /// On its way in: inert.
    Connecting,
    /// Its connect keeps failing; the core retries on its back-off. A click tries now (A-13).
    Unreachable,
    /// It presents a certificate that no longer matches its pin: the core waits for the user.
    /// A click opens the re-trust prompt.
    CertChanged,
    /// It refused this sign-in's token (expired after a long sleep, say): the core tries again
    /// with central's next one, the membership stays (audit 2, V-1). A click tries now.
    WaitingForSignIn,
}

impl Pending {
    /// The tile's title (its tooltip) while it isn't connected.
    fn title(self, name: &str) -> Option<SharedString> {
        match self {
            Pending::No => None,
            Pending::Connecting => Some("Connecting…".into()),
            Pending::Unreachable => Some(format!("Can't reach {name}. Retrying… Click to try now.").into()),
            Pending::CertChanged => Some(format!("{name}'s certificate changed. Click to review it.").into()),
            Pending::WaitingForSignIn => {
                Some(format!("Can't get into {name} yet: waiting for a fresh sign-in. Retrying… Click to try now.").into())
            }
        }
    }
}

/// One community's tile (`ServerTile`): the letter branch (a gradient square with the initial and
/// the name) or the picture branch (the picture, dimmed with the name over it until hovered or
/// active). Pending tiles ("Connecting…") are inert; one the core can't get into says why and
/// takes a click to try again (or to review a changed certificate).
#[allow(clippy::too_many_arguments)]
fn tile(
    id: ServerId,
    name: SharedString,
    state: Pending,
    active: bool,
    has_unread: bool,
    mentions: i32,
    is_muted: bool,
    picture: Option<Option<Arc<Image>>>,
    image_cache: &gpui::Entity<decibell_common::BoundedImageCache>,
    focus: FocusHandle,
    on_right_click: Rc<dyn Fn(Point<Pixels>, &mut App)>,
    cx: &App,
) -> AnyElement {
    let chrome = crate::ink::base(cx);
    let style = cx.theme().style;
    let group: SharedString = format!("server-tile-{}", id.get()).into();
    let pending = state != Pending::No;
    let title: SharedString = state.title(&name).unwrap_or_else(|| name.clone());
    if crate::probes::enabled() {
        crate::probes::text(format!("server-tile-title:{}", id.get()), &title);
    }
    let ring = ring(cx);
    let mut button = div()
        .id(("server-tile", id.get() as u64))
        // A tab stop while a click does something on it (A-19); the ring after keyboard input only.
        .when(state != Pending::Connecting, |this| {
            this.track_focus(&focus.tab_stop(true)).focus_visible(move |s| s.shadow(ring))
        })
        .group(group.clone())
        .relative()
        .flex()
        .size_full()
        .items_center()
        .rounded(chrome.radius_md)
        .px_3()
        .tooltip(title_tooltip(title))
        .when(!pending, |this| {
            // The probe marks a tile a click opens: a pending one ("Connecting…") is inert, and a
            // self-test clicking it in the frame before the bar redraws it live opened nothing.
            let right_click = on_right_click.clone();
            this.children(crate::probes::probe(format!("server-tile:{}", id.get())))
                .cursor_pointer()
                .on_click(move |_: &ClickEvent, _, cx| actions::servers::open_server(id, cx))
                .on_mouse_down(MouseButton::Right, move |e: &MouseDownEvent, _, cx| {
                    cx.stop_propagation();
                    right_click(e.position, cx);
                })
        })
        .when(matches!(state, Pending::Unreachable | Pending::CertChanged | Pending::WaitingForSignIn), |this| {
            this.children(crate::probes::probe(format!("server-tile-retry:{}", id.get())))
                .cursor_pointer()
                .on_click(move |_: &ClickEvent, _, cx| actions::servers::retry_connect(id, cx))
        });

    button = match picture {
        // The picture branch: the picture under a 45 % black veil and the name, both fading out
        // on hover and while active.
        Some(image) => {
            let veiled = !active;
            let inner = (chrome.radius_md - px(1.)).max(px(0.));
            let mut face = div().absolute().inset_0().rounded(inner).overflow_hidden();
            if let Some(image) = image {
                face = face.child(
                    img(ImageSource::Image(image))
                        .image_cache(image_cache)
                        .size_full()
                        .object_fit(ObjectFit::Cover)
                        .rounded(inner),
                );
            }
            button
                .justify_center()
                .overflow_hidden()
                .border_1()
                .border_color(if active && !pending {
                    hsla(style.server_tile_active_border)
                } else {
                    chrome.color_border_divider
                })
                .when(pending, |this| this.opacity(0.6))
                .child(face)
                .when(veiled, |this| {
                    // A literal of the renderer: `bg-black/45` over the picture.
                    let veil = div().absolute().inset_0().rounded(inner).bg(gpui::black().opacity(0.45));
                    this.child(if pending { veil } else { veil.group_hover(group.clone(), |s| s.opacity(0.)) })
                })
                .when(veiled, |this| {
                    let label = div()
                        .relative()
                        .max_w_full()
                        .child(
                            Label::new(name.clone())
                                .font(FontRole::Tile)
                                .size(13.)
                                .weight(600.)
                                // `text-white` over the veil.
                                .color(gpui::white())
                                .truncate(),
                        );
                    this.child(if pending { label } else { label.group_hover(group.clone(), |s| s.opacity(0.)) })
                })
                .when(active && !pending, |this| this.child(active_rail(chrome.color_accent)))
        }
        // The letter branch.
        None => {
            let (bg, text) = if pending {
                (chrome.color_surface_hover, chrome.color_text_muted)
            } else if active {
                (hsla(style.server_tile_active_bg), chrome.color_text_bright)
            } else {
                (hsla(style.server_tile_bg), chrome.color_text_secondary)
            };
            let base = {
                let t = cx.theme();
                [t.color_av_1, t.color_av_2, t.color_av_3, t.color_av_4, t.color_av_5, t.color_av_6, t.color_av_7, t.color_av_8]
                    [ramp_index(&name).clamp(1, 8) - 1]
            };
            let initial: SharedString =
                name.chars().next().map(|c| c.to_uppercase().collect::<String>()).unwrap_or_default().into();
            button
                .gap_2()
                .bg(bg)
                .overflow_hidden()
                .border_1()
                .border_color(if active && !pending {
                    hsla(style.server_tile_active_border)
                } else {
                    chrome.color_border_divider
                })
                .when(pending, |this| this.opacity(0.6))
                .when(!pending && !active, |this| {
                    this.hover(|s| s.bg(chrome.color_surface_hover).border_color(chrome.color_border))
                })
                .child(
                    div()
                        .flex()
                        .flex_none()
                        .size_5()
                        .items_center()
                        .justify_center()
                        .rounded(chrome.radius_sm)
                        .bg(linear_gradient(135., linear_color_stop(base, 0.), linear_color_stop(darker(base), 1.)))
                        .child(Label::new(initial).size(11.).line_height(16.5).weight(600.).color(chrome.color_av_fg)),
                )
                .child(
                    // The label inherits its colour, so the tile's hover can recolour it.
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_color(text)
                        .when(!pending && !active, |this| {
                            let hover_fg = chrome.color_text_primary;
                            this.group_hover(group.clone(), move |s| s.text_color(hover_fg))
                        })
                        .child(Label::new(name).font(FontRole::Tile).size(13.).weight(500.).truncate()),
                )
                .when(active && !pending, |this| this.child(active_rail(chrome.color_accent)))
        }
    };

    div()
        .relative()
        .flex_none()
        .w(px(TILE_WIDTH))
        .h(px(TILE_HEIGHT))
        .when(is_muted && !active && !pending, |this| this.opacity(0.55))
        .child(button)
        // Left-edge white unread indicator dot when the server has unmuted unreads.
        .when(has_unread && !active && !pending, |this| {
            this.child(
                div()
                    .absolute()
                    .left(px(-3.))
                    .top(px((TILE_HEIGHT - 12.) / 2.))
                    .w(px(4.))
                    .h(px(12.))
                    .rounded_full()
                    .bg(gpui::white()),
            )
        })
        // Top-right red mention badge when the server has unmuted mentions.
        .when(mentions > 0 && !pending, |this| {
            this.child(
                div()
                    .absolute()
                    .top(px(-4.))
                    .right(px(-4.))
                    .rounded_full()
                    .border_2()
                    .border_color(chrome.color_bg_darkest)
                    .child(mention_pill(mentions, chrome.color_error)),
            )
        })
        .into_any_element()
}

/// `color-mix(in srgb, c 72%, #000)`.
fn darker(color: Hsla) -> Hsla {
    let mut rgba: gpui::Rgba = color.into();
    rgba.r *= 0.72;
    rgba.g *= 0.72;
    rgba.b *= 0.72;
    rgba.into()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A-19: the arrows move along the bar (and a list) and wrap, as the kit's menus do; other
    /// keys aren't theirs.
    #[test]
    fn arrows_move_along_and_wrap() {
        assert_eq!(arrow_target("right", "left", "right", 0, 4), Some(1));
        assert_eq!(arrow_target("right", "left", "right", 3, 4), Some(0));
        assert_eq!(arrow_target("left", "left", "right", 0, 4), Some(3));
        assert_eq!(arrow_target("end", "left", "right", 1, 4), Some(3));
        assert_eq!(arrow_target("home", "left", "right", 2, 4), Some(0));
        assert_eq!(arrow_target("down", "up", "down", 1, 3), Some(2));
        assert_eq!(arrow_target("down", "left", "right", 1, 4), None);
        assert_eq!(arrow_target("right", "left", "right", 0, 0), None);
    }

    #[test]
    fn pictures_come_as_data_urls() {
        // A 1×1 PNG.
        let url = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNkYAAAAAYAAjCB0C8AAAAASUVORK5CYII=";
        let image = decode_data_url(url).unwrap();
        assert_eq!(image.format, ImageFormat::Png);
        assert!(decode_data_url("https://example.test/a.png").is_none());
        assert!(decode_data_url("data:text/plain;base64,aGk=").is_none());
    }

    /// A community's picture is a network picture: a PNG whose header claims 30 000 × 30 000
    /// (3.6 GB decoded) is refused before GPUI decodes it, as an avatar's would be.
    #[test]
    fn a_picture_over_the_caps_is_refused_before_it_is_decoded() {
        use base64::Engine as _;
        fn chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
            out.extend_from_slice(&(data.len() as u32).to_be_bytes());
            let start = out.len();
            out.extend_from_slice(kind);
            out.extend_from_slice(data);
            let crc = crc32(&out[start..]);
            out.extend_from_slice(&crc.to_be_bytes());
        }
        fn crc32(bytes: &[u8]) -> u32 {
            let mut crc = !0u32;
            for &b in bytes {
                crc ^= b as u32;
                for _ in 0..8 {
                    crc = if crc & 1 != 0 { (crc >> 1) ^ 0xEDB8_8320 } else { crc >> 1 };
                }
            }
            !crc
        }
        let mut bomb = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        let mut ihdr = Vec::new();
        ihdr.extend_from_slice(&30_000u32.to_be_bytes());
        ihdr.extend_from_slice(&30_000u32.to_be_bytes());
        ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
        chunk(&mut bomb, b"IHDR", &ihdr);
        chunk(&mut bomb, b"IDAT", &[0x78, 0x01, 0x01, 0x04, 0x00, 0xFB, 0xFF, 0, 0, 0, 0, 0x00, 0x04, 0x00, 0x01]);
        chunk(&mut bomb, b"IEND", &[]);
        let url = format!("data:image/png;base64,{}", base64::engine::general_purpose::STANDARD.encode(&bomb));
        assert!(decode_data_url(&url).is_none(), "the bomb became an image GPUI would decode");
    }
}
