//! The attachments slot (`AttachmentList.tsx`): pictures and grids with the download button
//! beside them, video and audio cards at rest, documents, purged tombstones.
//!
//! [`layout`] is the one place the geometry is decided (the CSS of `AttachmentList.tsx`, box by
//! box); [`AttachmentSlot::height`] is its height and [`AttachmentSlot::element`] draws exactly
//! its boxes, absolutely positioned, so measuring and drawing can't disagree.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use decibell_attachments::AttachmentKind;
use decibell_chat::{RowSlot, SlotSpace};
use decibell_model::chat::{Attachment, Message, is_spoiler_filename, strip_spoiler_prefix};
use decibell_model::{Model, ServerId};
use decibell_ui::{ActiveTheme as _, Icon, IconName, Label as UiLabel, title_tooltip};
use gpui::{AnyElement, App, Bounds, Corners, EntityId, MouseButton, Pixels, SharedString, Task, Window, div, prelude::*, px};

use crate::pictures::{Fit, PicKey, Pictures, Source, Spec, Want};
use crate::sizing::{self, GRID_GAP, GRID_ROW};
use crate::style::{ContentStyle, label, label_in};
use crate::tile::Tile;

/// Uniform 8 px top gap below the username/body across every attachment type (single image,
/// multi-image grid, video, audio, document, tombstone), with 6 px between stacked attachments.
const LIST_MARGIN: f32 = 8.;
const LIST_GAP: f32 = 6.;
const MEDIA_MARGIN: f32 = 0.;
/// `max-w-[400px]` of the cards.
const CARD_MAX: f32 = 400.;
/// Outer radius for modern media frames and attachment cards.
const CARD_RADIUS: f32 = 10.;
/// How long the download button shows its tick after a click.
const SAVED: Duration = Duration::from_millis(1600);

/// Pure Black translucent overlay pill surface (native GPUI alpha, no backdrop blur needed).
pub(crate) fn pill_bg() -> gpui::Hsla {
    gpui::hsla(225. / 360., 0.28, 0.04, 0.84)
}

/// Crisp hairline border for translucent media pills.
pub(crate) fn pill_border() -> gpui::Hsla {
    gpui::white().opacity(0.13)
}

/// Extracts a short uppercase file extension (1–6 ASCII alphanumeric chars) for badges.
pub(crate) fn file_ext(filename: &str) -> Option<String> {
    let clean = strip_spoiler_prefix(filename);
    let ext = clean.rsplit_once('.')?.1.trim();
    if ext.is_empty() || ext.len() > 6 || !ext.chars().all(|c| c.is_ascii_alphanumeric()) {
        return None;
    }
    Some(ext.to_ascii_uppercase())
}

/// Restrained category tint for uppercase file extension badges.
pub(crate) fn ext_color(ext: &str, theme: &decibell_ui::Theme) -> gpui::Hsla {
    match ext {
        "PDF" | "DOC" | "DOCX" | "PPT" | "PPTX" | "XLS" | "XLSX" => theme.color_accent,
        "ZIP" | "TAR" | "GZ" | "7Z" | "RAR" | "BZ2" | "XZ" => theme.color_warning,
        "RS" | "TS" | "TSX" | "JS" | "JSX" | "PY" | "GO" | "C" | "CPP" | "H" | "TOML" | "JSON" | "YAML" | "YML" | "SH" => theme.color_success,
        _ => theme.color_text_secondary,
    }
}

/// A grid cell: its box inside the grid's border, and which of the grid's rounded corners it
/// touches (top-left, top-right, bottom-right, bottom-left).
#[derive(Clone, Debug, PartialEq)]
pub struct GridCell {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    pub index: usize,
    pub corners: [bool; 4],
}

#[derive(Clone, Debug, PartialEq)]
pub enum Media {
    /// A standalone picture: its bordered box.
    Image { x: f32, y: f32, w: f32, h: f32, index: usize },
    /// A standalone video card: the card (`mt-2` excluded) and the poster's height in it.
    Video { y: f32, w: f32, h: f32, poster: f32, index: usize },
    Grid { y: f32, w: f32, h: f32, cells: Vec<GridCell> },
}

#[derive(Clone, Debug, PartialEq)]
pub enum Piece {
    /// The pictures / videos of the message in a row of `row` px at `y`.
    /// Download actions live inside the media frame as a top-right hover pill.
    Media { y: f32, row: f32, media: Media, all: Vec<usize> },
    Audio { y: f32, w: f32, h: f32, index: usize },
    Document { y: f32, w: f32, h: f32, index: usize },
    Tombstone { y: f32, w: f32, h: f32, index: usize },
}

/// The list's geometry for a message.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Layout {
    pub height: f32,
    pub pieces: Vec<Piece>,
    /// The attachments in `position` order (what the indices point at).
    pub sorted: Vec<Attachment>,
}

/// Lays out `message`'s attachments for `space` (see the module doc).
pub fn layout(message: &Message, space: SlotSpace, style: &ContentStyle) -> Layout {
    layout_with(message, space, style, None)
}

/// [`layout`] while the audio attachment `failed.0` shows why it cannot be played: its card is
/// taller by that line (`AudioItem`'s `<p>` under the transport row).
pub fn layout_with(message: &Message, space: SlotSpace, style: &ContentStyle, failed: Option<&(i64, SharedString)>) -> Layout {
    if message.attachments.is_empty() {
        return Layout::default();
    }
    let mut sorted: Vec<Attachment> = message.attachments.to_vec();
    sorted.sort_by_key(|a| a.position);
    let gridable: Vec<usize> =
        (0..sorted.len()).filter(|&i| sorted[i].purged_at == 0 && matches!(sorted[i].kind, AttachmentKind::Image | AttachmentKind::Video)).collect();
    let rest: Vec<usize> = (0..sorted.len()).filter(|i| !gridable.contains(i)).collect();
    let mut pieces = Vec::new();
    let mut y = LIST_MARGIN;
    let mut first = true;
    let mut gap = |y: &mut f32| {
        if !std::mem::take(&mut first) {
            *y += LIST_GAP;
        }
    };
    if !gridable.is_empty() {
        gap(&mut y);
        if gridable.len() >= 2 {
            let w = sizing::grid_width(space.view_width);
            let rows = sizing::grid_rows(gridable.len());
            let h = rows.len() as f32 * GRID_ROW + (rows.len() - 1) as f32 * GRID_GAP + 2.;
            let mut cells = Vec::new();
            let (mut cy, mut next) = (0., 0);
            for (r, cols) in rows.iter().enumerate() {
                let cell_w = (w - 2. - (*cols - 1) as f32 * GRID_GAP) / *cols as f32;
                for c in 0..*cols {
                    let last_row = r + 1 == rows.len();
                    cells.push(GridCell {
                        x: c as f32 * (cell_w + GRID_GAP),
                        y: cy,
                        w: cell_w,
                        h: GRID_ROW,
                        index: gridable[next],
                        corners: [r == 0 && c == 0, r == 0 && c + 1 == *cols, last_row && c + 1 == *cols, last_row && c == 0],
                    });
                    next += 1;
                }
                cy += GRID_ROW + GRID_GAP;
            }
            let row = MEDIA_MARGIN + h;
            pieces.push(Piece::Media {
                y,
                row,
                media: Media::Grid { y: MEDIA_MARGIN, w, h, cells },
                all: gridable.clone(),
            });
            y += row;
        } else {
            let index = gridable[0];
            let a = &sorted[index];
            let (w, h) = sizing::reserve_box(a.width, a.height, &a.mime, space);
            if a.kind == AttachmentKind::Video {
                // Frameless cinema video card (Proposal A): poster fills the bordered box.
                let poster = (h - 2.).max(1.);
                let row = MEDIA_MARGIN + h;
                pieces.push(Piece::Media {
                    y,
                    row,
                    media: Media::Video { y: MEDIA_MARGIN, w, h, poster, index },
                    all: vec![index],
                });
                y += row;
            } else {
                let row = h;
                pieces.push(Piece::Media {
                    y,
                    row,
                    media: Media::Image { x: 0., y: 0., w, h, index },
                    all: vec![index],
                });
                y += row;
            }
        }
    }
    let card_w = space.width.min(CARD_MAX);
    for index in rest {
        gap(&mut y);
        let a = &sorted[index];
        if a.purged_at > 0 {
            // Compact hairline tombstone pill: 1 px border + 7 px vertical padding.
            let h = 2. + 14. + style.line(&style.tombstone).max(16.);
            pieces.push(Piece::Tombstone { y, w: card_w, h, index });
            y += h;
        } else if a.kind == AttachmentKind::Audio {
            let h = audio_card_height(a, card_w, style, failed);
            pieces.push(Piece::Audio { y: y + MEDIA_MARGIN, w: card_w, h, index });
            y += MEDIA_MARGIN + h;
        } else {
            // Document card: 1 px border + 10 px vertical padding + 36 px badge tile (or two text lines).
            let head = (style.line(&style.file_name) + style.line(&style.file_meta)).max(36.);
            let h = 2. + 20. + head;
            pieces.push(Piece::Document { y, w: card_w, h, index });
            y += h;
        }
    }
    Layout { height: y, pieces, sorted }
}

/// The audio card's height at `w` px wide (Proposal A single-deck layout): 1 px border + 10 px
/// vertical padding + max(36 px circular transport button, filename row + 4 px gap + scrub row).
/// While `failed` names this attachment, adds the divider + error line below.
pub fn audio_card_height(a: &Attachment, w: f32, style: &ContentStyle, failed: Option<&(i64, SharedString)>) -> f32 {
    let row1 = style.line(&style.audio_name);
    let row2 = style.line(&style.meta_10).max(14.);
    let main = (row1 + 4. + row2).max(36.);
    let mut h = 2. + 20. + main;
    if let Some((_, reason)) = failed.filter(|failed| failed.0 == a.id) {
        h += 8. + 1. + 6. + style.height(&audio_error_text(reason), &style.error, decibell_text::Wrapping::NORMAL, (w - 2. - 24.).max(1.));
    }
    h
}

/// `Failed to load: {error}`.
fn audio_error_text(reason: &str) -> String {
    format!("Failed to load: {reason}")
}

/// The layout as the slot draws it now: with the failed audio attachment's line.
fn layout_now(message: &Message, space: SlotSpace, style: &ContentStyle, cx: &App) -> Layout {
    let playback = crate::playback::Playback::global(cx);
    let failed = playback.as_ref().and_then(|playback| playback.read(cx).failed_audio());
    layout_with(message, space, style, failed)
}

/// `formatFileSize`.
pub fn format_file_size(bytes: i64) -> String {
    let b = bytes as f64;
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KB", b / 1024.)
    } else if bytes < 1024 * 1024 * 1024 {
        format!("{:.1} MB", b / 1024. / 1024.)
    } else {
        format!("{:.1} GB", b / 1024. / 1024. / 1024.)
    }
}

/// `formatDuration`.
pub fn format_duration(ms: u32) -> String {
    if ms == 0 {
        return String::new();
    }
    let total = ((ms as f64) / 1000.).round() as u64;
    format!("{}:{:02}", total / 60, total % 60)
}

/// The source a picture box shows for an attachment: the thumbnail `previewUrlFor` picks for the
/// box at the device pixels, else the original.
pub fn picture_source(server: ServerId, a: &Attachment, box_w: f32, box_h: f32, scale: f32) -> Source {
    let thumb = sizing::preview_thumb(a.thumbnail_sizes_mask, a.thumbnail_size_bytes, &a.mime, box_w, box_h, scale).unwrap_or(0);
    Source::Attachment { server: server.wire().into(), id: a.id, thumb }
}

/// A video's poster: the server thumbnail picked for the box, none when it has none.
pub fn poster_source(server: ServerId, a: &Attachment, box_w: f32, box_h: f32, scale: f32) -> Option<Source> {
    if a.thumbnail_size_bytes == 0 {
        return None;
    }
    let target = sizing::js_round(box_w.max(box_h) * scale) as u32;
    let size = decibell_attachments::thumbs::pick_thumbnail_size(a.thumbnail_sizes_mask, target)?;
    Some(Source::Attachment { server: server.wire().into(), id: a.id, thumb: size })
}

/// Whether the community's attachment endpoint is known (`buildAttachmentUrl` gives null until
/// `COMMUNITY_AUTH_RES` named it): screens and tests say yes. The search results' tiles ask it too.
pub fn endpoint_known(server: ServerId, cx: &App) -> bool {
    if crate::fixture_mode(cx) {
        return true;
    }
    decibell_model::chat::composer::CoreAttachmentService::attachments().is_some_and(|svc| svc.target(&server.wire()).is_some())
}

/// The picture keys of a layout, with the box each is decoded for: (key, visible-able).
fn keys_of(layout: &Layout, server: ServerId, space: SlotSpace, out: &mut Vec<PicKey>) {
    let scale = space.scale;
    let key_for = |a: &Attachment, w: f32, h: f32, fit: Fit| -> Option<PicKey> {
        let source = match a.kind {
            AttachmentKind::Video => poster_source(server, a, w, h, scale)?,
            _ => picture_source(server, a, w, h, scale),
        };
        Some(PicKey::new(source, Spec { width: w, height: h, scale, fit, upscale: true }))
    };
    for piece in &layout.pieces {
        let Piece::Media { media, .. } = piece else { continue };
        match media {
            // The picture sits inside the button's 1 px border.
            Media::Image { w, h, index, .. } => out.extend(key_for(&layout.sorted[*index], w - 2., h - 2., Fit::Contain)),
            // The poster fills the card's inner width (`bg-cover`).
            Media::Video { w, poster, index, .. } => out.extend(key_for(&layout.sorted[*index], w - 2., *poster, Fit::Cover)),
            Media::Grid { cells, .. } => {
                for cell in cells {
                    out.extend(key_for(&layout.sorted[cell.index], cell.w, cell.h, Fit::Cover));
                }
            }
        }
    }
}

/// The attachments slot. See the module doc.
pub struct AttachmentSlot {
    /// The download buttons showing their tick: (first attachment id) → its timer.
    saved: Rc<RefCell<HashMap<i64, Task<()>>>>,
    /// Spoiler image/video attachment ids the reader has clicked to reveal.
    revealed_spoilers: Rc<RefCell<HashSet<i64>>>,
    /// The lists whose near rows hold an audio or video card (redrawn when playback or the
    /// media volume changes).
    media_lists: Rc<RefCell<std::collections::HashSet<EntityId>>>,
    /// Near rows told before their community's attachment endpoint was known, per list.
    later: Rc<RefCell<HashMap<EntityId, Later>>>,
    /// The watch for those endpoints (only while some list waits).
    watching: RefCell<Option<Task<()>>>,
    this: RefCell<std::rc::Weak<AttachmentSlot>>,
    _subscriptions: Vec<gpui::Subscription>,
}

type Later = (ServerId, SlotSpace, Vec<Arc<Message>>, std::ops::Range<usize>);

impl AttachmentSlot {
    pub fn new(cx: &mut App) -> AttachmentSlot {
        let media_lists: Rc<RefCell<std::collections::HashSet<EntityId>>> = Rc::default();
        let mut subscriptions = Vec::new();
        if let Some(model) = cx.try_global::<Model>().cloned() {
            let redraw = |lists: Rc<RefCell<std::collections::HashSet<EntityId>>>| {
                move |cx: &mut App| {
                    let lists: Vec<EntityId> = lists.borrow().iter().copied().collect();
                    for list in lists {
                        cx.notify(list);
                    }
                }
            };
            let (a, v) = (redraw(media_lists.clone()), redraw(media_lists.clone()));
            subscriptions.push(cx.observe(&model.chat.audio, move |_, cx| a(cx)));
            subscriptions.push(cx.observe(&model.chat.video, move |_, cx| v(cx)));
            if let Some(playback) = crate::playback::Playback::global(cx) {
                // The playing video's controls and time, its status, the "Paused at" labels.
                let p = redraw(media_lists.clone());
                subscriptions.push(cx.observe(&playback, move |_, cx| p(cx)));
            }
            let s = redraw(media_lists.clone());
            let mut was = { let v = model.settings.read(cx).get(); (v.media_audio_volume, v.media_audio_muted) };
            subscriptions.push(cx.observe(&model.settings, move |settings, cx| {
                let now = { let v = settings.read(cx).get(); (v.media_audio_volume, v.media_audio_muted) };
                if now != was {
                    was = now;
                    s(cx);
                }
            }));
        }
        AttachmentSlot {
            saved: Rc::default(),
            revealed_spoilers: Rc::default(),
            media_lists,
            later: Rc::default(),
            watching: RefCell::default(),
            this: RefCell::default(),
            _subscriptions: subscriptions,
        }
    }

    /// The slot in its `Rc` (so the endpoint watch can call back into it).
    pub fn shared(self) -> Rc<AttachmentSlot> {
        let slot = Rc::new(self);
        *slot.this.borrow_mut() = Rc::downgrade(&slot);
        slot
    }

    /// Checks every 250 ms, while some list waits, whether its community's endpoint arrived
    /// (the core says so through no event); tells the list's rows again when it has.
    fn watch_endpoints(&self, cx: &mut App) {
        if self.watching.borrow().is_some() {
            return;
        }
        let this = self.this.borrow().clone();
        let task = cx.spawn(async move |cx| {
            for _ in 0..240 {
                cx.background_executor().timer(Duration::from_millis(250)).await;
                let Some(slot) = this.upgrade() else { return };
                let done = cx.update(|cx| {
                    let ready: Vec<(EntityId, Later)> = {
                        let mut later = slot.later.borrow_mut();
                        let lists: Vec<EntityId> = later.iter().filter(|(_, (server, ..))| endpoint_known(*server, cx)).map(|(list, _)| *list).collect();
                        lists.into_iter().filter_map(|list| later.remove(&list).map(|l| (list, l))).collect()
                    };
                    for (list, (server, space, near, visible)) in ready {
                        slot.near(list, Some(server), space, &near, visible, cx);
                    }
                    slot.later.borrow().is_empty()
                });
                if done {
                    break;
                }
            }
            if let Some(slot) = this.upgrade() {
                slot.later.borrow_mut().clear();
                slot.watching.borrow_mut().take();
            }
        });
        *self.watching.borrow_mut() = Some(task);
    }
}

impl RowSlot for AttachmentSlot {
    fn height(&self, message: &Message, _: Option<ServerId>, space: SlotSpace, cx: &App) -> f32 {
        if message.attachments.is_empty() {
            return 0.;
        }
        layout_now(message, space, &ContentStyle::get(cx, space.scale), cx).height
    }

    fn element(&self, message: &Arc<Message>, server: Option<ServerId>, space: SlotSpace, window: &mut Window, cx: &mut App) -> AnyElement {
        let style = ContentStyle::get(cx, space.scale);
        let layout = layout_now(message, space, &style, cx);
        let list = window.current_view();
        let mut root = div().relative().w(px(space.width)).h(px(layout.height));
        for piece in &layout.pieces {
            root = root.child(self.piece(message, server, &layout, piece, space, list, &style, window, cx));
        }
        root.into_any_element()
    }

    fn near(&self, list: EntityId, server: Option<ServerId>, space: SlotSpace, near: &[Arc<Message>], visible: std::ops::Range<usize>, cx: &mut App) {
        if near.is_empty() {
            self.media_lists.borrow_mut().remove(&list);
            self.later.borrow_mut().remove(&list);
        }
        let (Some(server), Some(pictures)) = (server, Pictures::global(cx)) else { return };
        if !endpoint_known(server, cx) {
            // The channel opened before the community said where its files are (a restored
            // channel at start-up): told again once it has.
            pictures.update(cx, |p, cx| p.set_wants((list, 0), Vec::new(), cx));
            if !near.is_empty() {
                self.later.borrow_mut().insert(list, (server, space, near.to_vec(), visible));
                self.watch_endpoints(cx);
            }
            return;
        }
        self.later.borrow_mut().remove(&list);
        let style = ContentStyle::get(cx, space.scale);
        let media = near.iter().any(|m| m.attachments.iter().any(|a| matches!(a.kind, AttachmentKind::Audio | AttachmentKind::Video)));
        if media {
            self.media_lists.borrow_mut().insert(list);
        } else {
            self.media_lists.borrow_mut().remove(&list);
        }
        if let Some(playback) = crate::playback::Playback::global(cx) {
            // A playing attachment whose row this list does not draw now shows nothing: its
            // player decodes on without pictures, and its time is not mirrored.
            let (video, audio) = playback.read(cx).active_ids();
            let drawn = |id: Option<i64>| {
                id.map(|id| near.iter().enumerate().any(|(i, m)| visible.contains(&i) && m.attachments.iter().any(|a| a.id == id)))
            };
            let (video, audio) = (drawn(video), drawn(audio));
            if video.is_some() || audio.is_some() {
                playback.update(cx, |playback, cx| playback.set_visible(video, audio, cx));
            }
        }
        let mut wants = Vec::new();
        let mut keys = Vec::new();
        for (i, message) in near.iter().enumerate() {
            if message.attachments.is_empty() {
                continue;
            }
            keys.clear();
            keys_of(&layout(message, space, &style), server, space, &mut keys);
            wants.extend(keys.drain(..).map(|key| Want { key, visible: visible.contains(&i) }));
        }
        pictures.update(cx, |p, cx| p.set_wants((list, 0), wants, cx));
    }
}

/// What a click on a picture opens: the message's images (`galleryFor`: the clicked message only,
/// owner decision 2026-10-28), from the tile's box on screen.
pub struct OpenRequest {
    pub server: ServerId,
    pub message: Arc<Message>,
    pub attachment_id: i64,
    pub bounds: Bounds<Pixels>,
    pub cover: bool,
    /// The list the tile is in (redrawn when the viewer hides / shows the thumbnail).
    pub list: EntityId,
    /// Spoiler attachment ids already revealed (unrevealed spoilers in the same message are skipped).
    pub revealed_spoilers: HashSet<i64>,
}

fn is_attachment_spoiler(a: &Attachment) -> bool {
    matches!(a.kind, AttachmentKind::Image | AttachmentKind::Video) && is_spoiler_filename(&a.filename)
}

/// Interactive cover over an unrevealed spoiler image or video tile with a centered reveal pill.
fn spoiler_cover(
    id: i64,
    corners: Corners<Pixels>,
    list: EntityId,
    revealed: Rc<RefCell<HashSet<i64>>>,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let accent = theme.color_accent;
    div()
        .id(SharedString::from(format!("spoiler-reveal-{id}")))
        .absolute()
        .inset_0()
        .rounded_tl(corners.top_left)
        .rounded_tr(corners.top_right)
        .rounded_bl(corners.bottom_left)
        .rounded_br(corners.bottom_right)
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .tooltip(title_tooltip("Click to reveal spoiler"))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(move |_, _, cx| {
            cx.stop_propagation();
            revealed.borrow_mut().insert(id);
            cx.notify(list);
        })
        .child(
            div()
                .flex()
                .items_center()
                .gap_1p5()
                .rounded(theme.radius_md)
                .border_1()
                .border_color(pill_border())
                .bg(pill_bg())
                .px(px(12.))
                .py(px(6.))
                .hover(move |s| s.bg(gpui::hsla(225. / 360., 0.24, 0.11, 0.94)).border_color(accent.opacity(0.55)))
                .child(Icon::new(IconName::StageEyeOff).size(px(13.)).color(theme.color_text_muted))
                .child(
                    UiLabel::new("SPOILER")
                        .size(11.)
                        .weight(600.)
                        .tracking(0.06)
                        .color(theme.color_text_primary)
                        .nowrap(),
                ),
        )
        .into_any_element()
}

impl AttachmentSlot {
    #[allow(clippy::too_many_arguments)]
    fn piece(
        &self,
        message: &Arc<Message>,
        server: Option<ServerId>,
        layout: &Layout,
        piece: &Piece,
        space: SlotSpace,
        list: EntityId,
        style: &Rc<ContentStyle>,
        window: &mut Window,
        cx: &mut App,
    ) -> AnyElement {
        let (color_border, color_text_muted) = {
            let theme = cx.theme();
            (theme.color_border, theme.color_text_muted)
        };
        let at = |x: f32, y: f32, w: f32, h: f32| div().absolute().left(px(x)).top(px(y)).w(px(w)).h(px(h));
        match piece {
            Piece::Media { y, row, media, all } => {
                let group: SharedString = format!("media-{}", message.id.max(0)).into();
                let mut row_div = at(0., *y, space.width, *row).id(SharedString::from(format!("media-row-{}", message.id)));
                let items: Option<(ServerId, Vec<Attachment>)> = server.map(|s| (s, all.iter().map(|i| layout.sorted[*i].clone()).collect()));
                match media {
                    Media::Image { x, y, w, h, index } => {
                        let a = &layout.sorted[*index];
                        let spoiler_hidden = is_attachment_spoiler(a) && !self.revealed_spoilers.borrow().contains(&a.id);
                        let mut wrap = at(*x, *y, *w, *h).group(group.clone());
                        wrap = wrap.child(self.image(message, server, a, 0., 0., *w, *h, space, list, false, Corners::all(px(CARD_RADIUS - 1.)), cx));
                        if !spoiler_hidden {
                            // Subtle bottom-left filename & size pill on hover.
                            let display_name = SharedString::from(strip_spoiler_prefix(&a.filename).to_string());
                            let meta = format_file_size(a.size_bytes);
                            wrap = wrap.child(
                                div()
                                    .absolute()
                                    .left(px(8.))
                                    .bottom(px(8.))
                                    .max_w(px((w - 16.).max(40.)))
                                    .flex()
                                    .items_center()
                                    .gap(px(6.))
                                    .px(px(8.))
                                    .py(px(3.))
                                    .rounded(px(6.))
                                    .border_1()
                                    .border_color(pill_border())
                                    .bg(pill_bg())
                                    .opacity(0.)
                                    .group_hover(group.clone(), |s| s.opacity(1.))
                                    .child(div().min_w_0().child(label(display_name, &style.scrim, decibell_text::Wrapping::TRUNCATE)))
                                    .child(div().flex_none().child(label_in(meta, &style.scrim_numbers, decibell_text::Wrapping::NOWRAP, color_text_muted))),
                            );
                        }
                        if let Some((srv, items)) = items {
                            wrap = wrap.child(self.hover_download_pill(srv, items, &group, list, cx));
                        }
                        row_div = row_div.child(wrap);
                    }
                    Media::Video { y, w, h, poster, index } => {
                        let a = &layout.sorted[*index];
                        let spoiler_hidden = is_attachment_spoiler(a) && !self.revealed_spoilers.borrow().contains(&a.id);
                        let stage_active = !spoiler_hidden && crate::playback::is_stage_active(a.id, cx);
                        let mut wrap = at(0., *y, *w, *h).group(group.clone());
                        wrap = wrap.child(video_card(
                            message,
                            server,
                            a,
                            0.,
                            *w,
                            *h,
                            *poster,
                            space,
                            list,
                            spoiler_hidden,
                            self.revealed_spoilers.clone(),
                            style,
                            window,
                            cx,
                        ));
                        // Active video stage draws its own fading top-right download button.
                        if !stage_active && let Some((srv, items)) = items {
                            wrap = wrap.child(self.hover_download_pill(srv, items, &group, list, cx));
                        }
                        row_div = row_div.child(wrap);
                    }
                    Media::Grid { y, w, h, cells } => {
                        let radius = px(CARD_RADIUS - 1.);
                        let mut frame = at(0., *y, *w, *h)
                            .group(group.clone())
                            .rounded(px(CARD_RADIUS))
                            .border_1()
                            .border_color(color_border)
                            .bg(color_border)
                            .overflow_hidden();
                        for cell in cells {
                            let a = &layout.sorted[cell.index];
                            let corners = Corners {
                                top_left: if cell.corners[0] { radius } else { px(0.) },
                                top_right: if cell.corners[1] { radius } else { px(0.) },
                                bottom_right: if cell.corners[2] { radius } else { px(0.) },
                                bottom_left: if cell.corners[3] { radius } else { px(0.) },
                            };
                            let child = if a.kind == AttachmentKind::Video {
                                let spoiler_hidden = is_attachment_spoiler(a) && !self.revealed_spoilers.borrow().contains(&a.id);
                                grid_video(message, server, a, cell, corners, space, list, spoiler_hidden, self.revealed_spoilers.clone(), style, window, cx)
                            } else {
                                self.image(message, server, a, cell.x, cell.y, cell.w, cell.h, space, list, true, corners, cx)
                            };
                            frame = frame.child(child);
                        }
                        if let Some((srv, items)) = items {
                            frame = frame.child(self.hover_download_pill(srv, items, &group, list, cx));
                        }
                        row_div = row_div.child(frame);
                    }
                }
                row_div.into_any_element()
            }
            Piece::Audio { y, w, h, index } => {
                audio_card(message, server, &layout.sorted[*index], *w, *h, style, cx).absolute().left(px(0.)).top(px(*y)).into_any_element()
            }
            Piece::Document { y, w, h, index } => document_card(server, &layout.sorted[*index], *y, *w, *h, style, cx),
            Piece::Tombstone { y, w, h, index } => {
                let a = &layout.sorted[*index];
                let name = if a.filename.is_empty() { "Attachment".to_string() } else { a.filename.to_string() };
                let text = format!("{name} (deleted by retention policy)");
                if decibell_harness::probes::enabled() {
                    // The self-tests read what a purged attachment says (`content-retention`).
                    decibell_harness::probes::text(format!("tombstone:{}", a.id), &SharedString::from(text.clone()));
                }
                let theme = cx.theme();
                at(0., *y, *w, *h)
                    .flex()
                    .items_center()
                    .gap(px(7.))
                    .px(px(10.))
                    .py(px(7.))
                    .rounded(px(8.))
                    .border_1()
                    .border_color(theme.color_border_divider)
                    .bg(theme.color_bg_dark)
                    .child(Icon::new(IconName::SettingsClock).size(px(13.)).color(theme.color_text_muted))
                    .child(div().min_w_0().flex_1().child(label(text, &style.tombstone, decibell_text::Wrapping::TRUNCATE)))
                    .into_any_element()
            }
        }
    }

    /// One picture: the bordered box (standalone) or a grid cell.
    #[allow(clippy::too_many_arguments)]
    fn image(
        &self,
        message: &Arc<Message>,
        server: Option<ServerId>,
        a: &Attachment,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        space: SlotSpace,
        list: EntityId,
        cell: bool,
        corners: Corners<Pixels>,
        cx: &mut App,
    ) -> AnyElement {
        let theme = cx.theme();
        let (inner_w, inner_h) = if cell { (w, h) } else { (w - 2., h - 2.) };
        let spoiler_hidden = is_attachment_spoiler(a) && !self.revealed_spoilers.borrow().contains(&a.id);
        let key = (!spoiler_hidden)
            .then(|| {
                server.filter(|s| endpoint_known(*s, cx)).map(|server| {
                    let fit = if cell { Fit::Cover } else { Fit::Contain };
                    PicKey::new(picture_source(server, a, inner_w, inner_h, space.scale), Spec { width: inner_w, height: inner_h, scale: space.scale, fit, upscale: true })
                })
            })
            .flatten();
        let hidden = crate::viewer::hides(server, a.id, cx);
        let display_name = SharedString::from(strip_spoiler_prefix(&a.filename).to_string());
        let tile = Tile {
            key,
            placeholder: a.placeholder.clone(),
            corners,
            background: Some(theme.color_bg_secondary),
            alt: display_name,
            veil: spoiler_hidden.then_some(gpui::Hsla { a: 0.78, ..gpui::black() }),
        };
        let bounds: Rc<Cell<Bounds<Pixels>>> = Rc::default();
        let clip: Rc<Cell<Bounds<Pixels>>> = Rc::default();
        let (painted, painted_clip) = (bounds.clone(), clip.clone());
        let viewer_key = server.map(|s| crate::viewer::attachment_key(s, a.id));
        let probe_id = a.id;
        let canvas = gpui::canvas(
            |_, _, _| {},
            move |b, _, window, cx| {
                let mask = window.content_mask().bounds;
                painted.set(b);
                painted_clip.set(mask);
                if let Some(key) = &viewer_key {
                    crate::viewer::target_drawn(key.clone(), b, mask, cx);
                }
                crate::probes::record(probe_id, b);
                if !hidden {
                    tile.paint(b, window, cx);
                }
            },
        )
        .size_full();
        let mut tile_div = div()
            .id(SharedString::from(format!("attachment-{}", a.id)))
            .absolute()
            .left(px(x))
            .top(px(y))
            .w(px(w))
            .h(px(h))
            .cursor_pointer();
        if !cell {
            tile_div = tile_div.rounded(px(CARD_RADIUS)).border_1().border_color(theme.color_border);
        }
        if hidden {
            // The viewer flies the picture out of / back into this box: the box hides meanwhile.
            tile_div = tile_div.opacity(0.);
        }
        let attachment = a.clone();
        let (open_message, open_bounds, open_clip) = (message.clone(), bounds.clone(), clip.clone());
        let revealed = self.revealed_spoilers.clone();
        tile_div
            .child(canvas)
            .when(spoiler_hidden, |d| d.child(spoiler_cover(a.id, corners, list, revealed.clone(), cx)))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(move |_, _, cx| {
                if spoiler_hidden {
                    revealed.borrow_mut().insert(attachment.id);
                    cx.notify(list);
                    return;
                }
                if let Some(server) = server {
                    crate::viewer::record_origin_clip(open_clip.get(), cx);
                    crate::viewer::open_attachment(
                        OpenRequest {
                            server,
                            message: open_message.clone(),
                            attachment_id: attachment.id,
                            bounds: open_bounds.get(),
                            cover: cell,
                            list,
                            revealed_spoilers: revealed.borrow().clone(),
                        },
                        cx,
                    );
                }
            })
            .on_mouse_down(MouseButton::Right, {
                let a = a.clone();
                move |event, _, cx| {
                    cx.stop_propagation();
                    if let Some(server) = server {
                        crate::menu::show_for_attachment(server, &a, event.position, decibell_model::chat::viewers::MediaMenuKind::Image, cx);
                    }
                }
            })
            .into_any_element()
    }

    /// Top-right translucent hover download pill inside an image, video, or grid frame.
    fn hover_download_pill(
        &self,
        server: ServerId,
        items: Vec<Attachment>,
        group: &SharedString,
        list: EntityId,
        cx: &mut App,
    ) -> AnyElement {
        let theme = cx.theme();
        let first = items.first().map_or(0, |a| a.id);
        let saved = self.saved.borrow().contains_key(&first);
        let title: SharedString = if items.len() > 1 { format!("Download all {}", items.len()).into() } else { SharedString::new_static("Download") };
        let color = if saved { theme.color_accent } else { theme.color_text_primary };
        let saved_map = self.saved.clone();
        div()
            .id(SharedString::from(format!("download-{first}")))
            .absolute()
            .top(px(8.))
            .right(px(8.))
            .w(px(30.))
            .h(px(30.))
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(7.))
            .border_1()
            .border_color(pill_border())
            .bg(pill_bg())
            .cursor_pointer()
            .when(!saved, |d| d.opacity(0.).group_hover(group.clone(), |s| s.opacity(1.)))
            .hover(|s| s.bg(gpui::hsla(225. / 360., 0.24, 0.12, 0.94)))
            .tooltip(title_tooltip(title))
            .child(Icon::new(if saved { IconName::ContentCheck } else { IconName::ViewerDownload }).size(px(14.)).color(color))
            .when(decibell_harness::probes::enabled(), |d| d.children(crate::player::probe(format!("download-{first}"))))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(move |_, _, cx| {
                cx.stop_propagation();
                // One at a time: with "ask where to save" on, each opens its own dialog.
                let items = items.clone();
                let saved_map = saved_map.clone();
                let task = cx.spawn(async move |cx| {
                    let mut any = false;
                    for a in items {
                        let started = cx.update(|cx| crate::downloads::start(server, &a, false, cx));
                        if started.await {
                            any = true;
                        }
                    }
                    if !any {
                        return;
                    }
                    let clear = saved_map.clone();
                    let timer = cx.spawn(async move |cx| {
                        cx.background_executor().timer(SAVED).await;
                        clear.borrow_mut().remove(&first);
                        cx.update(|cx| cx.notify(list));
                    });
                    saved_map.borrow_mut().insert(first, timer);
                    cx.update(|cx| cx.notify(list));
                });
                task.detach();
            })
            .into_any_element()
    }
}

/// Frameless cinema standalone video card (Proposal A): poster fills the bordered box with calm
/// translucent overlay pills for play, filename/size, and duration/resume position.
#[allow(clippy::too_many_arguments)]
fn video_card(
    message: &Arc<Message>,
    server: Option<ServerId>,
    a: &Attachment,
    y: f32,
    w: f32,
    h: f32,
    poster: f32,
    space: SlotSpace,
    list: EntityId,
    spoiler_hidden: bool,
    revealed: Rc<RefCell<HashSet<i64>>>,
    style: &Rc<ContentStyle>,
    window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    let inner = px(CARD_RADIUS - 1.);
    let surface = video_surface(
        message,
        server,
        a,
        w - 2.,
        poster,
        false,
        Corners::all(inner),
        space,
        list,
        spoiler_hidden,
        revealed,
        style,
        window,
        cx,
    );
    let theme = cx.theme();
    div()
        .absolute()
        .left(px(0.))
        .top(px(y))
        .w(px(w))
        .h(px(h))
        .rounded(px(CARD_RADIUS))
        .border_1()
        .border_color(theme.color_border)
        .bg(gpui::black())
        .overflow_hidden()
        .child(div().size_full().child(surface))
        .into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn grid_video(
    message: &Arc<Message>,
    server: Option<ServerId>,
    a: &Attachment,
    cell: &GridCell,
    corners: Corners<Pixels>,
    space: SlotSpace,
    list: EntityId,
    spoiler_hidden: bool,
    revealed: Rc<RefCell<HashSet<i64>>>,
    style: &Rc<ContentStyle>,
    window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    div()
        .absolute()
        .left(px(cell.x))
        .top(px(cell.y))
        .w(px(cell.w))
        .h(px(cell.h))
        .child(video_surface(message, server, a, cell.w, cell.h, true, corners, space, list, spoiler_hidden, revealed, style, window, cx))
        .into_any_element()
}

/// The poster / play surface the persistent video player overlays when it plays this attachment:
/// it covers exactly this box (see `crate::player` for what the player needs from it).
#[allow(clippy::too_many_arguments)]
fn video_surface(
    message: &Arc<Message>,
    server: Option<ServerId>,
    a: &Attachment,
    w: f32,
    h: f32,
    cell: bool,
    corners: Corners<Pixels>,
    space: SlotSpace,
    list: EntityId,
    spoiler_hidden: bool,
    revealed: Rc<RefCell<HashSet<i64>>>,
    style: &Rc<ContentStyle>,
    window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    // Playing: the picture and its controls take the box (`PersistentVideoLayer`).
    if !spoiler_hidden
        && let Some(stage) = crate::playback::video_stage(a.id, server.map(|server| (server, a.clone())), corners, false, style, window, cx)
    {
        return stage;
    }
    let theme = cx.theme();
    let black = gpui::black();
    let display_name = SharedString::from(strip_spoiler_prefix(&a.filename).to_string());
    // After it was played: the frame it stopped on (`setVideoPoster`), kept in the slot it was
    // decoded into and drawn from there. It replaces the upload's thumbnail, which is then not
    // fetched for this box.
    let played = (!spoiler_hidden).then(|| crate::playback::poster(&message.channel, a.id, cx)).flatten();
    let key = (!spoiler_hidden)
        .then(|| {
            server
                .filter(|s| played.is_none() && endpoint_known(*s, cx))
                .and_then(|server| poster_source(server, a, w, h, space.scale))
                .map(|source| PicKey::new(source, Spec { width: w, height: h, scale: space.scale, fit: Fit::Cover, upscale: true }))
        })
        .flatten();
    let has_poster = key.is_some();
    let active = cx.try_global::<Model>().is_some_and(|m| m.chat.video.read(cx).active.as_ref().is_some_and(|v| v.attachment_id == a.id));
    let tile = Tile {
        key,
        placeholder: a.placeholder.clone(),
        corners,
        background: Some(black),
        alt: SharedString::default(),
        veil: if spoiler_hidden {
            Some(gpui::Hsla { a: 0.78, ..black })
        } else {
            has_poster.then_some(gpui::Hsla { a: 0.20, ..black })
        },
    };
    let bounds: Rc<Cell<Bounds<Pixels>>> = Rc::default();
    let painted = bounds.clone();
    let host = a.id;
    let surface = gpui::canvas(
        |_, _, _| {},
        move |b, _, window, cx| {
            painted.set(b);
            crate::player::host_drawn(host, b, window, cx);
            tile.paint(b, window, cx);
        },
    )
    .absolute()
    .size_full();
    let meta = format_file_size(a.size_bytes);
    let paused_time = crate::playback::paused_clock(&message.channel, a.id, cx);
    let dur_str = format_duration(a.duration_ms);
    let (attachment, message, a_id) = (a.clone(), message.clone(), a.id);
    let accent = theme.color_accent;
    let mut out = div()
        .id(SharedString::from(format!("video-{a_id}")))
        .relative()
        .size_full()
        .flex()
        .items_center()
        .justify_center()
        .when(!active || spoiler_hidden, |d| d.cursor_pointer())
        .when(!spoiler_hidden, |d| d.tooltip(title_tooltip(display_name.clone())))
        .child(surface)
        .children(played.map(|still| {
            div()
                .absolute()
                .inset_0()
                .child(decibell_video::StillView::new(&still).fit(decibell_video::Fit::Cover).corner_radii(corners))
                .child(
                    div()
                        .absolute()
                        .inset_0()
                        .rounded_tl(corners.top_left)
                        .rounded_tr(corners.top_right)
                        .rounded_bl(corners.bottom_left)
                        .rounded_br(corners.bottom_right)
                        .bg(gpui::Hsla { a: 0.20, ..black }),
                )
        }));
    if spoiler_hidden {
        out = out.child(spoiler_cover(a_id, corners, list, revealed.clone(), cx));
    } else if !active {
        let (btn_w, btn_h, icon_size) = if cell { (48., 34., 15.) } else { (60., 42., 20.) };
        out = out.child(
            div()
                .relative()
                .w(px(btn_w))
                .h(px(btn_h))
                .flex()
                .items_center()
                .justify_center()
                .pl(px(2.))
                .rounded(theme.radius_lg)
                .border_1()
                .border_color(gpui::white().opacity(0.18))
                .bg(pill_bg())
                .hover(move |s| s.bg(gpui::hsla(225. / 360., 0.24, 0.11, 0.94)).border_color(accent.opacity(0.55)))
                .child(Icon::new(IconName::ContentPlay).size(px(icon_size)).color(theme.color_text_bright)),
        );
    }
    if !spoiler_hidden && !active {
        if cell {
            // Grid video cell: clean bottom-right duration/size pill instead of a heavy bottom scrim.
            let chip_text = if !dur_str.is_empty() { dur_str } else { meta };
            out = out.child(
                div()
                    .absolute()
                    .right(px(7.))
                    .bottom(px(7.))
                    .px(px(7.))
                    .py(px(2.))
                    .rounded(px(5.))
                    .border_1()
                    .border_color(pill_border())
                    .bg(pill_bg())
                    .child(label_in(chip_text, &style.scrim_numbers, decibell_text::Wrapping::NOWRAP, theme.color_text_primary)),
            );
        } else {
            // Standalone frameless video: bottom-left filename + size pill, bottom-right resume/duration pill.
            let right_pill: Option<(bool, String)> = match (paused_time, !dur_str.is_empty()) {
                (Some(at), true) => Some((true, format!("{at} / {dur_str}"))),
                (Some(at), false) => Some((true, format!("Paused {at}"))),
                (None, true) => Some((false, dur_str)),
                (None, false) => None,
            };
            out = out.child(
                div()
                    .absolute()
                    .left(px(10.))
                    .right(px(10.))
                    .bottom(px(10.))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(8.))
                    .child(
                        div()
                            .min_w_0()
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .px(px(9.))
                            .py(px(4.))
                            .rounded(px(6.))
                            .border_1()
                            .border_color(pill_border())
                            .bg(pill_bg())
                            .child(div().min_w_0().child(label(display_name, &style.scrim, decibell_text::Wrapping::TRUNCATE)))
                            .child(div().flex_none().child(label_in(meta, &style.scrim_numbers, decibell_text::Wrapping::NOWRAP, theme.color_text_muted))),
                    )
                    .children(right_pill.map(|(paused, text)| {
                        div()
                            .flex_none()
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .px(px(8.))
                            .py(px(4.))
                            .rounded(px(6.))
                            .border_1()
                            .border_color(pill_border())
                            .bg(pill_bg())
                            .when(paused, |d| d.child(div().size(px(6.)).rounded_full().bg(accent)))
                            .child(label_in(text, &style.scrim_numbers, decibell_text::Wrapping::NOWRAP, theme.color_text_primary))
                    })),
            );
        }
    }
    out.on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(move |_, window, cx| {
            if spoiler_hidden {
                revealed.borrow_mut().insert(a_id);
                cx.notify(list);
                return;
            }
            if let Some(server) = server {
                crate::player::play_video(server, &message, &attachment, bounds.get(), cx);
                if let Some(playback) = crate::playback::Playback::global(cx) {
                    playback.update(cx, |playback, cx| playback.focus_video(window, cx));
                }
            }
        })
        .on_mouse_down(MouseButton::Right, {
            let a = a.clone();
            move |event, _, cx| {
                cx.stop_propagation();
                if let Some(server) = server {
                    crate::menu::show_for_attachment(server, &a, event.position, decibell_model::chat::viewers::MediaMenuKind::Video, cx);
                }
            }
        })
        .into_any_element()
}

/// Fixed width beside the audio seek track + time in Proposal A's single-deck row:
/// 36 px play button + 12 px gap + 12 px gap + 8 px divider pad + 1 px divider + 26 px mute
/// + 2 px gap + 44 px volume + 2 px gap + 26 px download + 8 px seek-to-time gap.
const AUDIO_FIXED_WITH_VOL: f32 = 36. + 12. + 12. + 9. + 26. + 2. + 44. + 2. + 26. + 8.;
/// The narrowest seek track the inline volume track leaves beside it.
const SEEK_MIN: f32 = 56.;

/// Compact single-deck audio player (Proposal A): calm monochrome circular transport button
/// (accent only while playing), filename + extension chip + size, precision hairline scrub rail
/// with tabular Sans timestamp, and right-aligned mute/volume/download controls.
pub fn audio_card(message: &Arc<Message>, server: Option<ServerId>, a: &Attachment, w: f32, h: f32, style: &Rc<ContentStyle>, cx: &mut App) -> gpui::Stateful<gpui::Div> {
    let theme = cx.theme();
    let model = cx.try_global::<Model>().cloned();
    let (_active, playing, time, duration) = model.as_ref().map_or((false, false, 0., 0.), |m| {
        let audio = m.chat.audio.read(cx);
        let active = audio.active.as_ref().is_some_and(|x| x.attachment_id == a.id);
        (active, active && audio.playing, if active { audio.time_secs } else { 0. }, if active { audio.duration_secs } else { 0. })
    });
    let seeded = if a.duration_ms > 0 { a.duration_ms as f64 / 1000. } else { 0. };
    let shown = if duration > 0. { duration } else { seeded };
    let progress = if shown > 0. { (time / shown).clamp(0., 1.) as f32 } else { 0. };
    let fmt = |s: f64| if !s.is_finite() || s < 0. { "0:00".to_string() } else { format!("{}:{:02}", (s / 60.).floor() as u64, (s % 60.).floor() as u64) };
    let size_text = format_file_size(a.size_bytes);
    let ext = file_ext(&a.filename);
    let (volume, muted) = model.as_ref().map_or((1., false), |m| {
        let s = m.settings.read(cx).get();
        (s.media_audio_volume.unwrap_or(1.) as f32, s.media_audio_muted)
    });
    let shown_volume = if muted { 0. } else { volume };
    let playback = crate::playback::Playback::global(cx);
    let error = playback.as_ref().and_then(|playback| playback.read(cx).audio_error(a.id));
    let focus = playback.as_ref().and_then(|playback| {
        let (handle, focused) = playback.read(cx).audio_focus();
        (focused == Some(a.id)).then(|| handle.clone())
    });
    let (seek_group, volume_group): (SharedString, SharedString) = (format!("audio-seek-{}", a.id).into(), format!("audio-volume-{}", a.id).into());
    let widest_time = format!("{} / {}", fmt(shown), fmt(shown));
    let time_w = style.engine.label_layout(&widest_time, &style.meta_10, decibell_text::Wrapping::NOWRAP, f32::INFINITY, style.scale).width();
    let volume_track = w - 2. - 24. - (AUDIO_FIXED_WITH_VOL + time_w) >= SEEK_MIN;
    let id = a.id;
    let play: Rc<dyn Fn(&mut App)> = {
        let (attachment, message) = (a.clone(), message.clone());
        Rc::new(move |cx| {
            if let Some(server) = server {
                crate::player::play_audio(server, &message, &attachment, cx);
            }
        })
    };
    let download = {
        let a = a.clone();
        move |_: &gpui::ClickEvent, _: &mut Window, cx: &mut App| {
            if let Some(server) = server {
                crate::downloads::start(server, &a, false, cx).detach();
            }
        }
    };
    let (play_bg, play_border, play_hover, play_fg) = if error.is_some() {
        (theme.color_error.opacity(0.16), theme.color_error.opacity(0.45), theme.color_error.opacity(0.24), theme.color_error)
    } else if playing {
        (theme.color_accent, theme.color_accent, theme.color_accent_hover, theme.color_on_accent)
    } else {
        (theme.color_bg_secondary, theme.color_border, theme.color_surface_hover, theme.color_text_bright)
    };
    let fill_color = if playing { theme.color_accent } else { theme.color_text_secondary };
    let mut card = div()
        .id(("audio-card", id as u64))
        .w(px(w))
        .h(px(h))
        .flex()
        .flex_col()
        .gap(px(8.))
        .px(px(12.))
        .py(px(10.))
        .rounded(px(CARD_RADIUS))
        .border_1()
        .border_color(theme.color_border)
        .bg(theme.color_bg_light)
        .children(crate::player::probe(format!("audio-card-{id}")))
        .capture_any_mouse_down({
            let playback = playback.clone();
            move |_, window, cx| {
                if let Some(playback) = &playback {
                    playback.update(cx, |playback, cx| playback.focus_audio(id, window, cx));
                }
            }
        })
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_key_down({
            let play = play.clone();
            move |event, _, cx| {
                if event.keystroke.key == "space" {
                    cx.stop_propagation();
                    play(cx);
                }
            }
        });
    if let Some(focus) = &focus {
        card = card.track_focus(focus);
    }
    card.child(
        div()
            .flex()
            .items_center()
            .gap(px(12.))
            .child(
                div()
                    .id(SharedString::from(format!("audio-play-{}", a.id)))
                    .size(px(36.))
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_center()
                    .when(!playing && error.is_none(), |d| d.pl(px(2.)))
                    .rounded_full()
                    .border_1()
                    .border_color(play_border)
                    .bg(play_bg)
                    .hover(move |s| s.bg(play_hover))
                    .cursor_pointer()
                    .tooltip(title_tooltip(if error.is_some() {
                        "Try again"
                    } else if playing {
                        "Pause"
                    } else {
                        "Play"
                    }))
                    .child(if error.is_some() {
                        Icon::new(IconName::ContentErrorX).size(px(12.)).color(play_fg)
                    } else {
                        Icon::new(if playing { IconName::ContentPause } else { IconName::ContentPlay }).size(px(14.)).color(play_fg)
                    })
                    .children(crate::player::probe(format!("audio-play-{id}")))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(move |_, _, cx| play(cx)),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(4.))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(8.))
                            .child(
                                div()
                                    .min_w_0()
                                    .flex()
                                    .items_center()
                                    .gap(px(6.))
                                    .child(div().min_w_0().child(label(a.filename.clone(), &style.audio_name, decibell_text::Wrapping::TRUNCATE)))
                                    .children(ext.map(|ext| {
                                        div()
                                            .flex_none()
                                            .px(px(5.))
                                            .py(px(1.))
                                            .rounded(px(4.))
                                            .border_1()
                                            .border_color(theme.color_border)
                                            .bg(theme.color_bg_secondary)
                                            .child(label_in(ext, &style.ext_badge, decibell_text::Wrapping::NOWRAP, theme.color_text_muted))
                                    })),
                            )
                            .child(div().flex_none().child(label(size_text, &style.meta_105_numbers, decibell_text::Wrapping::NOWRAP))),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.))
                            .child(
                                div()
                                    .group(seek_group.clone())
                                    .relative()
                                    .h(px(14.))
                                    .flex_1()
                                    .flex()
                                    .items_center()
                                    .child(div().absolute().left_0().right_0().h(px(3.)).rounded_full().bg(theme.color_bg_secondary))
                                    .child(div().absolute().left_0().h(px(3.)).w(gpui::relative(progress)).rounded_full().bg(fill_color))
                                    .child(crate::playback::thumb(progress, 9., theme.color_text_bright, false, seek_group, cx))
                                    .children(crate::playback::audio_scrub(a.id, cx)),
                            )
                            .child(
                                div().flex_none().child(label_in(
                                    format!("{} / {}", fmt(time), fmt(shown)),
                                    &style.meta_10,
                                    decibell_text::Wrapping::NOWRAP,
                                    if playing { theme.color_text_primary } else { theme.color_text_muted },
                                )),
                            ),
                    ),
            )
            .child(
                div()
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap(px(2.))
                    .pl(px(8.))
                    .border_l_1()
                    .border_color(theme.color_border_divider)
                    .child(
                        div()
                            .id(SharedString::from(format!("audio-mute-{}", a.id)))
                            .size(px(26.))
                            .flex_none()
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(px(6.))
                            .cursor_pointer()
                            .hover(|s| s.bg(theme.color_surface_hover))
                            .tooltip(title_tooltip(if muted { "Unmute" } else { "Mute" }))
                            .child(
                                Icon::new(if muted || volume == 0. { IconName::ContentVolumeMuted } else { IconName::ContentVolume })
                                    .size(px(14.))
                                    .color(if muted || volume == 0. { theme.color_text_faint } else { theme.color_text_secondary }),
                            )
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_click(|_, _, cx| {
                                if let Some(model) = cx.try_global::<Model>().cloned() {
                                    model.settings.update(cx, |s, cx| s.change(|v| v.media_audio_muted = !v.media_audio_muted, cx));
                                }
                            }),
                    )
                    .when(volume_track, |row| {
                        row.child(
                            div()
                                .group(volume_group.clone())
                                .relative()
                                .h(px(14.))
                                .w(px(44.))
                                .flex_none()
                                .flex()
                                .items_center()
                                .child(div().absolute().left_0().right_0().h(px(3.)).rounded_full().bg(theme.color_bg_secondary))
                                .child(div().absolute().left_0().h(px(3.)).w(gpui::relative(shown_volume)).rounded_full().bg(theme.color_text_secondary))
                                .child(crate::playback::thumb(shown_volume, 8., theme.color_text_bright, false, volume_group, cx))
                                .children(crate::playback::audio_volume_track(cx)),
                        )
                    })
                    .child(
                        div()
                            .id(SharedString::from(format!("audio-download-{}", a.id)))
                            .size(px(26.))
                            .flex_none()
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(px(6.))
                            .cursor_pointer()
                            .hover(|s| s.bg(theme.color_surface_hover))
                            .tooltip(title_tooltip("Download"))
                            .child(Icon::new(IconName::ViewerDownload).size(px(14.)).color(theme.color_text_secondary))
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_click(download),
                    ),
            ),
    )
    .children(error.map(|reason| {
        div()
            .pt(px(6.))
            .border_t_1()
            .border_color(theme.color_border_divider)
            .child(label(audio_error_text(&reason), &style.error, decibell_text::Wrapping::NORMAL))
    }))
}

/// Document card (Proposal A): crisp extension badge tile matching the composer tray, clean Sans
/// filename + tabular size, and an explicit right-aligned download button.
fn document_card(server: Option<ServerId>, a: &Attachment, y: f32, w: f32, h: f32, style: &Rc<ContentStyle>, cx: &mut App) -> AnyElement {
    let theme = cx.theme();
    let available = server.is_some_and(|s| endpoint_known(s, cx)) && a.purged_at == 0;
    let attachment = a.clone();
    let ext = file_ext(&a.filename);
    let badge: AnyElement = match ext {
        Some(ext) => {
            let tint = ext_color(&ext, theme);
            div()
                .size(px(36.))
                .flex_none()
                .flex()
                .items_center()
                .justify_center()
                .rounded(px(8.))
                .border_1()
                .border_color(theme.color_border)
                .bg(theme.color_bg_secondary)
                .child(label_in(ext, &style.ext_badge, decibell_text::Wrapping::NOWRAP, tint))
                .into_any_element()
        }
        None => div()
            .size(px(36.))
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(8.))
            .border_1()
            .border_color(theme.color_border)
            .bg(theme.color_bg_secondary)
            .child(Icon::new(IconName::TransfersKindDocument).size(px(18.)).color(theme.color_text_secondary))
            .into_any_element(),
    };
    div()
        .id(SharedString::from(format!("document-{}", a.id)))
        .absolute()
        .left(px(0.))
        .top(px(y))
        .w(px(w))
        .h(px(h))
        .flex()
        .items_center()
        .gap(px(12.))
        .px(px(12.))
        .py(px(10.))
        .rounded(px(CARD_RADIUS))
        .border_1()
        .border_color(theme.color_border)
        .bg(theme.color_bg_light)
        .when(available, |d| d.cursor_pointer().hover(|s| s.bg(theme.color_bg_secondary)))
        .when(!available, |d| d.opacity(0.5))
        .tooltip(title_tooltip(format!("Download {}", a.filename)))
        .child(badge)
        .child(
            div()
                .flex_1()
                .min_w_0()
                .child(label(a.filename.clone(), &style.file_name, decibell_text::Wrapping::TRUNCATE))
                .child(label(format_file_size(a.size_bytes), &style.file_meta, decibell_text::Wrapping::NOWRAP)),
        )
        .child(
            div()
                .size(px(30.))
                .flex_none()
                .flex()
                .items_center()
                .justify_center()
                .rounded(px(7.))
                .hover(|s| s.bg(theme.color_surface_hover))
                .child(Icon::new(IconName::ViewerDownload).size(px(14.)).color(theme.color_text_secondary)),
        )
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(move |_, _, cx| {
            if available && let Some(server) = server {
                crate::downloads::start(server, &attachment, false, cx).detach();
            }
        })
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_format_like_the_renderer() {
        assert_eq!(format_file_size(512), "512 B");
        assert_eq!(format_file_size(240_000), "234.4 KB");
        assert_eq!(format_file_size(5 * 1024 * 1024 + 1), "5.0 MB");
        assert_eq!(format_duration(61_000), "1:01");
        assert_eq!(format_duration(59_600), "1:00");
        assert_eq!(format_duration(0), "");
    }
}
