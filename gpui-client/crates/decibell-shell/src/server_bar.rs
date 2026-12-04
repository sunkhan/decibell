//! The server bar (`features/servers/ServerBar.tsx`): the home button, the unread-DM tiles (a
//! slot: they need the DM store), one tile per community the account is connected to or
//! auto-rejoining, and the browse button. The renderer has no tile context menu and no drag to
//! reorder (leaving is in the channel sidebar's server menu).

use std::collections::HashMap;
use std::sync::Arc;

use base64::Engine as _;
use decibell_common::Watch;
use decibell_model::stores::navigation::ActiveView;
use decibell_model::{Model, ServerId, actions};
use decibell_ui::identity::ramp_index;
use decibell_ui::{ActiveTheme as _, FontRole, Icon, IconName, Label, hsla, title_tooltip};
use gpui::{
    AnyElement, App, ClickEvent, Context, Hsla, Image, ImageFormat, ImageSource, IntoElement, ObjectFit, Render,
    SharedString, Window, div, img, linear_color_stop, linear_gradient, prelude::*, px,
};

use crate::glow::{active_tile_glow, glow_svg};
use crate::slots::{PaneHost, Slot};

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
    /// The glow's SVG for the theme's tile radius.
    glow: Option<(f32, Vec<u8>)>,
    unread_dms: PaneHost,
    _watch: Watch,
    _activation: gpui::Subscription,
}

impl ServerBar {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let model = Model::global(cx).clone();
        let mut watch = Watch::new();
        watch.store(&model.servers, cx).store(&model.connections, cx).store_if(&model.nav, cx, |this, nav, _| {
            let next = (nav.active_view, nav.active_server);
            std::mem::replace(&mut this.nav, next) != next
        });
        let nav = model.nav.read(cx);
        Self {
            nav: (nav.active_view, nav.active_server),
            asked: HashMap::new(),
            pictures: HashMap::new(),
            glow: None,
            unread_dms: PaneHost::default(),
            _watch: watch,
            // The glow breathes only while the window is focused.
            _activation: cx.observe_window_activation(window, |_, _, cx| cx.notify()),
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
        let image = decode_data_url(&data).map(Arc::new);
        if image.is_none() {
            log::warn!("[server bar] community {server}'s picture isn't a data URL of an image");
        }
        self.pictures.insert(server, Picture { version: version.clone(), image: image.clone() });
        image
    }

    fn glow_data(&mut self, radius: f32) -> &[u8] {
        if self.glow.as_ref().is_none_or(|(r, _)| *r != radius) {
            self.glow = Some((radius, glow_svg(TILE_WIDTH, TILE_HEIGHT, radius)));
        }
        &self.glow.as_ref().expect("just set").1
    }
}

/// `data:image/<type>;base64,<bytes>` → an image GPUI decodes when drawn.
fn decode_data_url(url: &str) -> Option<Image> {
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
    Some(Image::from_bytes(format, bytes))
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
        let breathing = window.is_window_active();
        log::debug!("[server bar] render, window active: {breathing}");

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
                        (true, Some(_)) => Pending::Unreachable,
                    };
                    (s.id, s.name.clone(), pending, servers.picture_version(s.id).to_string().into())
                })
                .collect()
        };

        self.pictures.retain(|id, _| tiles.iter().any(|(tid, _, _, _)| tid == id));
        self.asked.retain(|id, _| tiles.iter().any(|(tid, _, _, _)| tid == id));

        let zed_tiles = cx.theme().style.zed_server_tiles;
        let home_active = view == ActiveView::Home;
        let home = square("server-bar-home")
            .relative()
            .children(crate::probes::probe("home"))
            .rounded(if zed_tiles { chrome.radius_md } else { chrome.radius_sm })
            .map(|this| {
                if home_active {
                    this.bg(chrome.color_accent)
                } else if zed_tiles {
                    this.bg(chrome.color_bg_dark)
                        .border_1()
                        .border_color(chrome.color_border_divider)
                        .hover(|s| s.bg(chrome.color_surface_hover).border_color(chrome.color_border))
                } else {
                    this.bg(chrome.color_surface_active)
                        .hover(|s| s.bg(chrome.color_accent))
                }
            })
            .group("server-bar-home")
            .tooltip(title_tooltip("Home"))
            .on_click(|_: &ClickEvent, _, cx| actions::servers::go_home(cx))
            .child(
                Icon::new(IconName::ShellHome)
                    .size(px(22.))
                    .color(if home_active { chrome.color_on_accent } else { chrome.color_text_secondary })
                    .group_hover(
                        "server-bar-home",
                        if home_active || !zed_tiles { chrome.color_on_accent } else { chrome.color_text_primary },
                    ),
            );

        let image_cache = decibell_common::shared_image_cache(cx);
        let radius = f32::from(chrome.radius_md);
        let mut tile_elements: Vec<AnyElement> = Vec::with_capacity(tiles.len());
        for (id, name, state, version) in tiles {
            let pending = state != Pending::No;
            // Active only while the user looks at it (server or voice view): on home / browse /
            // dm the active community is remembered but not shown as active.
            let active = active_server == Some(id) && matches!(view, ActiveView::Server | ActiveView::Voice);
            let picture = if version.is_empty() { None } else { Some(self.picture(id, &version, cx)) };
            // Zed-style server tiles use a crisp static active border + bottom accent bar (0 idle FPS).
            let glow = (!zed_tiles && active && !pending).then(|| self.glow_data(radius).to_vec());
            tile_elements.push(tile(id, name, state, active, picture, glow, breathing, &image_cache, cx));
        }
        let any_tiles = !tile_elements.is_empty();

        let browse_active = view == ActiveView::Browse;
        let browse = square("server-bar-browse")
            .rounded(chrome.radius_md)
            .group("server-bar-browse")
            .map(|this| {
                if browse_active {
                    this.bg(chrome.color_success)
                } else if zed_tiles {
                    this.border_1()
                        .border_dashed()
                        .border_color(chrome.color_border)
                        .hover(|s| s.border_color(chrome.color_accent).bg(chrome.color_accent_soft))
                } else {
                    this.border(px(1.5))
                        .border_dashed()
                        .border_color(chrome.color_text_muted)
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
                    .when(!zed_tiles, |icon| icon.stroke_width(2.5))
                    .color(if browse_active { chrome.color_on_accent } else { chrome.color_text_muted })
                    .group_hover("server-bar-browse", if browse_active { chrome.color_on_accent } else { chrome.color_accent }),
            );

        let tiles = |_: &mut Window, cx: &mut App| -> gpui::AnyView { cx.new(crate::dm_rows::UnreadDmTiles::new).into() };
        let unread = self.unread_dms.view(Slot::UnreadDms, window, cx, Some(&tiles));

        div()
            .relative()
            .flex()
            .w_full()
            .h(px(BAR_HEIGHT))
            .items_center()
            .bg(chrome.color_bg_darkest)
            .child(div().flex().flex_none().items_center().px_2().child(home))
            .child(div().flex_none().h_7().w(px(1.)).bg(chrome.color_border_divider))
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_w_0()
                    .items_center()
                    .gap_2()
                    .px_2()
                    .child(unread)
                    .children(tile_elements)
                    .when(any_tiles, |this| {
                        this.child(div().mx_1().flex_none().h_6().w(px(1.)).bg(chrome.color_border_divider))
                    })
                    .child(browse),
            )
    }
}

/// The 20 × 3 px accent bar 9 px under an active tile, centred (`-bottom-[9px] left-1/2 h-[3px]
/// w-5 -translate-x-1/2 rounded-t`).
fn active_indicator(accent: Hsla) -> impl IntoElement + use<> {
    div()
        .absolute()
        .bottom(px(-9.))
        .left(px((TILE_WIDTH - 20.) / 2.))
        .w_5()
        .h(px(3.))
        .rounded_t(px(4.))
        .bg(accent)
}

/// Zed-style crisp 2 px bottom accent bar flush inside an active server tile.
fn zed_active_rail(accent: Hsla) -> impl IntoElement + use<> {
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
}

impl Pending {
    /// The tile's title (its tooltip) while it isn't connected.
    fn title(self, name: &str) -> Option<SharedString> {
        match self {
            Pending::No => None,
            Pending::Connecting => Some("Connecting…".into()),
            Pending::Unreachable => Some(format!("Can't reach {name}. Retrying… Click to try now.").into()),
            Pending::CertChanged => Some(format!("{name}'s certificate changed. Click to review it.").into()),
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
    picture: Option<Option<Arc<Image>>>,
    glow: Option<Vec<u8>>,
    breathing: bool,
    image_cache: &gpui::Entity<decibell_common::BoundedImageCache>,
    cx: &App,
) -> AnyElement {
    let chrome = crate::ink::base(cx);
    let style = cx.theme().style;
    let zed_tiles = style.zed_server_tiles;
    let group: SharedString = format!("server-tile-{}", id.get()).into();
    let pending = state != Pending::No;
    let title: SharedString = state.title(&name).unwrap_or_else(|| name.clone());
    if crate::probes::enabled() {
        crate::probes::text(format!("server-tile-title:{}", id.get()), &title);
    }
    let mut button = div()
        .id(("server-tile", id.get() as u64))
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
            this.children(crate::probes::probe(format!("server-tile:{}", id.get())))
                .cursor_pointer()
                .on_click(move |_: &ClickEvent, _, cx| actions::servers::open_server(id, cx))
        })
        .when(matches!(state, Pending::Unreachable | Pending::CertChanged), |this| {
            this.children(crate::probes::probe(format!("server-tile-retry:{}", id.get())))
                .cursor_pointer()
                .on_click(move |_: &ClickEvent, _, cx| actions::servers::retry_connect(id, cx))
        });

    button = match picture {
        // The picture branch: the picture under a 45 % black veil and the name, both fading out
        // on hover and while active.
        Some(image) => {
            let veiled = !active;
            let mut face = div().absolute().inset_0().rounded(chrome.radius_md).overflow_hidden();
            if let Some(image) = image {
                face = face.child(
                    img(ImageSource::Image(image))
                        .image_cache(image_cache)
                        .size_full()
                        .object_fit(ObjectFit::Cover)
                        .rounded(chrome.radius_md),
                );
            }
            button
                .justify_center()
                .when(zed_tiles, |this| {
                    this.overflow_hidden()
                        .border_1()
                        .border_color(if active && !pending {
                            hsla(style.server_tile_active_border)
                        } else {
                            chrome.color_border_divider
                        })
                })
                .when(pending, |this| this.opacity(0.6))
                .child(face)
                .when(veiled, |this| {
                    // A literal of the renderer: `bg-black/45` over the picture.
                    let veil = div().absolute().inset_0().rounded(chrome.radius_md).bg(gpui::black().opacity(0.45));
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
                .when(active && !pending, |this| {
                    if zed_tiles {
                        this.child(zed_active_rail(chrome.color_accent))
                    } else {
                        this.child(active_indicator(chrome.color_accent))
                    }
                })
        }
        // The letter branch.
        None => {
            let (bg, text) = if pending {
                (chrome.color_surface_hover, chrome.color_text_muted)
            } else if zed_tiles {
                if active {
                    (hsla(style.server_tile_active_bg), chrome.color_text_bright)
                } else {
                    (hsla(style.server_tile_bg), chrome.color_text_secondary)
                }
            } else if active {
                (chrome.color_accent, chrome.color_on_accent)
            } else {
                (chrome.color_surface_active, chrome.color_text_secondary)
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
                .when(zed_tiles, |this| {
                    this.overflow_hidden()
                        .border_1()
                        .border_color(if active && !pending {
                            hsla(style.server_tile_active_border)
                        } else {
                            chrome.color_border_divider
                        })
                })
                .when(pending, |this| this.opacity(0.6))
                .when(!pending && !active, |this| {
                    if zed_tiles {
                        this.hover(|s| s.bg(chrome.color_surface_hover).border_color(chrome.color_border))
                    } else {
                        this.hover(|s| s.bg(chrome.color_accent))
                    }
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
                            let hover_fg = if zed_tiles { chrome.color_text_primary } else { chrome.color_on_accent };
                            this.group_hover(group.clone(), move |s| s.text_color(hover_fg))
                        })
                        .child(Label::new(name).font(FontRole::Tile).size(13.).weight(if zed_tiles { 500. } else { 600. }).truncate()),
                )
                .when(active && !pending, |this| {
                    if zed_tiles {
                        this.child(zed_active_rail(chrome.color_accent))
                    } else {
                        this.child(active_indicator(chrome.color_accent))
                    }
                })
        }
    };

    div()
        .relative()
        .flex_none()
        .w(px(TILE_WIDTH))
        .h(px(TILE_HEIGHT))
        .when_some(glow, |this, data| {
            this.child(active_tile_glow(&data, TILE_WIDTH, TILE_HEIGHT, chrome.color_accent, breathing))
        })
        .child(button)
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

    #[test]
    fn pictures_come_as_data_urls() {
        // A 1×1 PNG.
        let url = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNkYAAAAAYAAjCB0C8AAAAASUVORK5CYII=";
        let image = decode_data_url(url).unwrap();
        assert_eq!(image.format, ImageFormat::Png);
        assert!(decode_data_url("https://example.test/a.png").is_none());
        assert!(decode_data_url("data:text/plain;base64,aGk=").is_none());
    }
}
