//! The image viewer (`ImageViewer.tsx` + `imageViewer/*`): an overlay over the main layout that
//! opens out of the clicked thumbnail and closes back into it, on the theme's stage (the viewer's
//! own scope: light in the light themes) washed with the picture's colours; real-pixel zoom with
//! the minimap, drag to pan with a glide, wheel zoom toward the pointer, the message's pictures
//! only (owner decision 2026-10-28), arrows / keys, Copy, Save, Esc / a click outside.
//!
//! **Pictures.** What the chat shows is painted at once (the chat's decode, scaled); the picture
//! decoded for the stage replaces it (the "preview" for the fit box from the chat's thumbnail, then
//! the original: both through the pipeline, decoded off the UI thread at the fit box's device
//! pixels and never larger than the file). Zoomed past that, **detail** renders the visible part
//! of the original at the zoom's device pixels in the background (nearest-neighbour from 300 %,
//! as the renderer's `image-rendering: pixelated`). Policy for large originals: the GPU never holds
//! more than the stage's area twice (the fit decode and one detail); the full-resolution decode
//! lives in CPU memory only while the picture is zoomed past its fit decode, and is dropped when it
//! zooms back, steps to another picture or closes (an 8000 × 6000 JPEG costs its 144 MB RGB decode
//! then, never 192 MB of RGBA on the GPU; Chromium keeps the RGBA decode for as long as it shows).
//!
//! **A picture too large to show** (over `decibell_attachments::picture_limits`' caps; owner
//! decision a14, 2026-12-05): the stage keeps the preview (the chat's thumbnail, scaled up; the
//! placeholder when there is none) and the header says "Too large to show at full size" with a
//! "Save original" link that does what the Save tool does (the original file, unchanged). When the
//! message declares a size over the caps, the original isn't fetched for viewing at all; one that
//! declares less and whose header says more is refused by the pipeline's header probe and looks
//! the same. Zoom, pan, the minimap and Rotate work on the preview: no detail render, no fetch, no
//! decode of the original. Copy image says it is too large to copy.
//!
//! **Motion**: the flights (300 ms, `cubic-bezier(0.2, 0.8, 0.2, 1)`), zoom tweens and the glide
//! draw frames only while they run; reduced motion fades instead of flying. GPUI has no transforms:
//! the flight is the picture painted in the interpolated box with the thumbnail's crop as a clip,
//! and a quarter turn swaps to a rotated decode at once (no turning animation).

pub mod geometry;
mod stage;

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use decibell_common::{UserAvatar, Watch, display_name};
use decibell_model::chat::Message;
use decibell_model::chat::viewers::{ViewerImage, ViewerOrigin};
use decibell_model::{Model, ServerId};
use decibell_text::Wrapping;
use decibell_ui::{ActiveTheme as _, Icon, IconName, Spinner, title_tooltip};
use gpui::{
    AnyView, App, AppContext as _, Bounds, Context, Corners, EntityId, FocusHandle, Global, Hsla, KeyDownEvent, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, Pixels, Point, Render, RenderImage, ScrollDelta, ScrollEvent, SharedString, Task, Window, canvas, div,
    point, prelude::*, px, size,
};

use self::geometry::{Area, MAX_SCALE, Size, View, clamp_scale, clamp_view, ease, fit_area, fit_scale, mix, overflows, shown, step_scale, zoom_at};
use crate::actions::{self, Target};
use crate::attachments::OpenRequest;
use crate::pictures::{Fit, Look, PicKey, Pictures, Source, Spec, Want};
use crate::style::{ContentStyle, label_in};

const FLY: Duration = Duration::from_millis(300);
const IDLE: Duration = Duration::from_millis(2500);
const SLOW: Duration = Duration::from_millis(400);

/// A link picture to open (`ImageEmbed`'s click).
pub struct LinkOpen {
    pub key: SharedString,
    pub url: SharedString,
    pub page_url: SharedString,
    pub filename: SharedString,
    pub size: (u32, u32),
    pub server: Option<ServerId>,
    pub message: Arc<Message>,
    pub bounds: Bounds<Pixels>,
    pub list: EntityId,
}

/// Where a thumbnail was painted last and the chat canvas clip that masked it.
#[derive(Clone, Copy, PartialEq)]
struct FlightTarget {
    bounds: Bounds<Pixels>,
    clip: Bounds<Pixels>,
}

fn has_area(b: Bounds<Pixels>) -> bool {
    f32::from(b.size.width) > 0. && f32::from(b.size.height) > 0.
}

/// Clip mask for the flying picture so thumbnails scrolled partially outside the chat canvas
/// slide cleanly behind the header, composer, and side panels instead of painting in front of them.
fn flight_viewport_clip(
    stage: Bounds<Pixels>,
    picture_box: Bounds<Pixels>,
    thumb: Bounds<Pixels>,
    canvas_clip: Bounds<Pixels>,
    t: f32,
) -> Bounds<Pixels> {
    let k = (t * 2.5).clamp(0., 1.);
    let lerp = |a: f32, b: f32, u: f32| a + (b - a) * u;
    let clip_min = |stage_min: f32, pic_min: f32, thumb_min: f32, canvas_min: f32| -> f32 {
        if thumb_min >= canvas_min {
            return stage_min;
        }
        let start = pic_min.max(stage_min);
        if start >= canvas_min { canvas_min } else { lerp(start, canvas_min, k) }
    };
    let clip_max = |stage_max: f32, pic_max: f32, thumb_max: f32, canvas_max: f32| -> f32 {
        if thumb_max <= canvas_max {
            return stage_max;
        }
        let start = pic_max.min(stage_max);
        if start <= canvas_max { canvas_max } else { lerp(start, canvas_max, k) }
    };
    let left = clip_min(f32::from(stage.left()), f32::from(picture_box.left()), f32::from(thumb.left()), f32::from(canvas_clip.left()));
    let top = clip_min(f32::from(stage.top()), f32::from(picture_box.top()), f32::from(thumb.top()), f32::from(canvas_clip.top()));
    let right = clip_max(f32::from(stage.right()), f32::from(picture_box.right()), f32::from(thumb.right()), f32::from(canvas_clip.right()));
    let bottom = clip_max(f32::from(stage.bottom()), f32::from(picture_box.bottom()), f32::from(thumb.bottom()), f32::from(canvas_clip.bottom()));
    Bounds::new(point(px(left), px(top)), size(px((right - left).max(0.)), px((bottom - top).max(0.))))
}

/// What the viewer shares with the tiles: the thumbnail it hides while flying, the list to redraw
/// when that changes, and where each thumbnail was painted last (to fly home to).
#[derive(Default)]
struct Shared {
    /// A screen's zoom for the next session (the zoomed capture).
    initial_scale: Option<f32>,
    hidden: Option<SharedString>,
    list: Option<EntityId>,
    /// The chat canvas clip around the thumbnail that opened the next session (for enter flight).
    origin_clip: Option<Bounds<Pixels>>,
    targets: RefCell<HashMap<SharedString, FlightTarget>>,
}

impl Global for Shared {}

fn shared(cx: &mut App) -> &mut Shared {
    cx.default_global::<Shared>()
}

/// Whether the viewer hides attachment `id`'s thumbnail now (it flies out of / back into it).
pub fn hides(server: Option<ServerId>, id: i64, cx: &App) -> bool {
    server.is_some_and(|s| hides_key(&attachment_key(s, id), cx))
}

pub fn hides_key(key: &str, cx: &App) -> bool {
    cx.try_global::<Shared>().and_then(|s| s.hidden.as_deref()).is_some_and(|hidden| hidden == key)
}

/// Records the chat canvas clip around the thumbnail about to open the viewer.
pub fn record_origin_clip(clip: Bounds<Pixels>, cx: &mut App) {
    shared(cx).origin_clip = has_area(clip).then_some(clip);
}

/// A thumbnail was painted at `bounds` within chat viewport `clip` (the flight home goes there).
pub fn target_drawn(key: SharedString, bounds: Bounds<Pixels>, clip: Bounds<Pixels>, cx: &mut App) {
    if cx.try_global::<Model>().is_some_and(|m| m.chat.viewer.read(cx).is_open()) || cx.try_global::<Shared>().is_some_and(|s| s.hidden.is_some()) {
        shared(cx).targets.borrow_mut().insert(key, FlightTarget { bounds, clip });
    }
}

pub fn attachment_key(server: ServerId, id: i64) -> SharedString {
    format!("a:{}:{id}", server.wire()).into()
}

/// `att:<server>:<id>:<thumb>` → the pipeline's source; anything else is a remote URL.
fn source_of(url: &str) -> Source {
    if let Some(rest) = url.strip_prefix("att:") {
        let mut parts = rest.rsplitn(3, ':');
        let thumb = parts.next().and_then(|t| t.parse().ok()).unwrap_or(0);
        let id = parts.next().and_then(|t| t.parse().ok()).unwrap_or(0);
        let server = parts.next().unwrap_or_default();
        return Source::Attachment { server: server.to_string().into(), id, thumb };
    }
    Source::Remote(url.to_string().into())
}

fn att_url(server: ServerId, id: i64, thumb: u32) -> SharedString {
    format!("att:{}:{id}:{thumb}", server.wire()).into()
}

/// A click on an attachment's picture: the message's pictures (`galleryFor`), from its box.
pub fn open_attachment(req: OpenRequest, cx: &mut App) {
    let Some(model) = cx.try_global::<Model>().cloned() else { return };
    let mut images: Vec<&decibell_model::chat::Attachment> = req
        .message
        .attachments
        .iter()
        .filter(|a| {
            a.kind == decibell_attachments::AttachmentKind::Image
                && a.purged_at == 0
                && (!decibell_model::chat::is_spoiler_filename(&a.filename)
                    || a.id == req.attachment_id
                    || req.revealed_spoilers.contains(&a.id))
        })
        .collect();
    images.sort_by_key(|a| a.position);
    let scale = cx.try_global::<Shared>().map_or(1., |_| 1.);
    let _ = scale;
    let mut items = Vec::new();
    let mut index = 0;
    for a in images {
        if a.id == req.attachment_id {
            index = items.len();
        }
        let preview = crate::sizing::preview_thumb(a.thumbnail_sizes_mask, a.thumbnail_size_bytes, &a.mime, a.width.min(550) as f32, a.height.min(350) as f32, 1.).unwrap_or(0);
        let small = if a.mime.as_ref() != "image/gif" && a.thumbnail_size_bytes > 0 {
            decibell_attachments::thumbs::pick_thumbnail_size(a.thumbnail_sizes_mask, 160).unwrap_or(0)
        } else {
            0
        };
        items.push(ViewerImage {
            key: attachment_key(req.server, a.id),
            url: att_url(req.server, a.id, 0),
            preview_url: Some(att_url(req.server, a.id, preview)),
            thumb_url: Some(att_url(req.server, a.id, small)),
            placeholder: (!a.placeholder.is_empty()).then(|| a.placeholder.clone()),
            filename: decibell_model::chat::strip_spoiler_prefix(&a.filename).to_string().into(),
            width: a.width,
            height: a.height,
            size_bytes: Some(a.size_bytes),
            mime: Some(a.mime.clone()),
            server: Some(req.server),
            attachment_id: Some(a.id),
            channel: Some(req.message.channel.clone()),
            sender_uid: Some(req.message.sender_uid),
            sender: Some(req.message.sender.clone()),
            timestamp: req.message.timestamp,
            page_url: None,
        });
    }
    if items.is_empty() {
        return;
    }
    let origin = ViewerOrigin {
        left: f32::from(req.bounds.left()),
        top: f32::from(req.bounds.top()),
        width: f32::from(req.bounds.size.width),
        height: f32::from(req.bounds.size.height),
        cover: req.cover,
    };
    shared(cx).list = Some(req.list);
    model.chat.viewer.update(cx, |v, cx| v.open(items, index, Some(origin), cx));
}

/// A click on a link picture: that picture alone.
pub fn open_link(req: LinkOpen, cx: &mut App) {
    let Some(model) = cx.try_global::<Model>().cloned() else { return };
    let item = ViewerImage {
        key: req.key.clone(),
        url: req.url.clone(),
        preview_url: None,
        thumb_url: None,
        placeholder: None,
        filename: req.filename.clone(),
        width: req.size.0,
        height: req.size.1,
        size_bytes: None,
        mime: None,
        server: req.server,
        attachment_id: None,
        channel: Some(req.message.channel.clone()),
        sender_uid: Some(req.message.sender_uid),
        sender: Some(req.message.sender.clone()),
        timestamp: req.message.timestamp,
        page_url: Some(req.page_url.clone()),
    };
    let origin = ViewerOrigin {
        left: f32::from(req.bounds.left()),
        top: f32::from(req.bounds.top()),
        width: f32::from(req.bounds.size.width),
        height: f32::from(req.bounds.size.height),
        cover: false,
    };
    shared(cx).list = Some(req.list);
    model.chat.viewer.update(cx, |v, cx| v.open(vec![item], 0, Some(origin), cx));
}

pub fn init(cx: &mut App) {
    decibell_shell::register_overlay(cx, |window, cx| {
        let view = cx.new(ImageViewer::new);
        cx.set_global(Live(view.downgrade()));
        let _ = window;
        view.into()
    });
}

/// The viewer the shell draws (for the self-tests).
struct Live(gpui::WeakEntity<ImageViewer>);

impl Global for Live {}

fn live(cx: &App) -> Option<gpui::Entity<ImageViewer>> {
    cx.try_global::<Live>().and_then(|l| l.0.upgrade())
}

/// The open viewer's zoom (self-tests).
pub fn current_scale(cx: &App) -> Option<f32> {
    let v = live(cx)?;
    let v = v.read(cx);
    v.session.as_ref().map(|s| s.view.scale)
}

/// The open viewer's pan (self-tests).
pub fn current_pan(cx: &App) -> Option<(f32, f32)> {
    let v = live(cx)?;
    let v = v.read(cx);
    v.session.as_ref().map(|s| (s.view.x, s.view.y))
}

/// The open viewer's view: (zoom, pan x, pan y, rotation in degrees) (self-tests).
pub fn current_view(cx: &App) -> Option<(f32, f32, f32, i32)> {
    let v = live(cx)?;
    let v = v.read(cx);
    v.session.as_ref().map(|s| (s.view.scale, s.view.x, s.view.y, s.view.rot))
}

/// Where the open viewer draws its picture now, in window coordinates (self-tests).
pub fn current_picture_bounds(cx: &App) -> Option<Bounds<Pixels>> {
    let v = live(cx)?;
    let v = v.read(cx);
    let view = v.session.as_ref()?.view;
    Some(v.picture_bounds(view, v.natural(cx)))
}

/// The open viewer's stage, in window coordinates (self-tests).
pub fn current_stage(cx: &App) -> Option<Bounds<Pixels>> {
    let v = live(cx)?;
    v.read(cx).session.as_ref().map(|s| s.stage)
}

/// What the open viewer's stage draws now (self-tests): `"original"` (the original's decode),
/// `"preview"` (the chat's thumbnail, scaled), `"placeholder"` (a picture too large to show with no
/// thumbnail) or `"nothing"` (still loading).
pub fn current_stage_picture(cx: &App) -> Option<&'static str> {
    let v = live(cx)?;
    let v = v.read(cx);
    v.session.as_ref()?;
    Some(if v.ready(cx) {
        "original"
    } else if v.level_zero(cx).is_some() {
        "preview"
    } else if v.too_large(cx) {
        "placeholder"
    } else {
        "nothing"
    })
}

/// What the open viewer renders beside the fit decode (self-tests): (a detail render shown, a
/// detail render under way, the original's full decode kept, a turned decode shown).
pub fn current_renders(cx: &App) -> Option<(bool, bool, bool, bool)> {
    let v = live(cx)?;
    let s = v.read(cx).session.as_ref()?;
    Some((s.detail.is_some(), s.detail_job.is_some(), s.full.is_some(), s.turned.is_some()))
}

/// The viewer's overlay view.
pub fn overlay(_window: &mut Window, cx: &mut App) -> AnyView {
    cx.new(ImageViewer::new).into()
}

#[derive(Clone, Copy, PartialEq)]
enum Phase {
    Enter(Instant),
    Open,
    /// Flying home to the thumbnail (`Some`) or fading out (`None`).
    Exit(Instant, Option<FlightTarget>),
}

struct Tween {
    from: View,
    to: View,
    start: Instant,
    length: Duration,
}

struct Drag {
    start: Point<Pixels>,
    view: View,
    on_picture: bool,
    moved: bool,
    samples: Vec<(Instant, Point<Pixels>)>,
}

/// A render of the visible part of the original at the zoom's device pixels.
struct Detail {
    image: Arc<RenderImage>,
    /// The device size it was rendered at (with `region` and `rot`: what a new request compares).
    out: (u32, u32),
    /// The part of the picture it shows, in natural pixels (unrotated): x, y, w, h.
    region: [f32; 4],
    rot: i32,
}

struct Session {
    items: Vec<ViewerImage>,
    index: usize,
    origin: Option<ViewerOrigin>,
    enter_clip: Option<Bounds<Pixels>>,
    phase: Phase,
    view: View,
    tween: Option<Tween>,
    stage: Bounds<Pixels>,
    idle: bool,
    idle_timer: Option<Task<()>>,
    holding: bool,
    drag: Option<Drag>,
    glide: Option<((f32, f32), Instant)>,
    slow: bool,
    slow_timer: Option<Task<()>>,
    shown_key: SharedString,
    step_dir: i32,
    /// The original decoded at full size (CPU only), while zoomed past the fit decode.
    full: Option<(SharedString, Arc<image::DynamicImage>)>,
    detail: Option<Detail>,
    detail_job: Option<Task<()>>,
    detail_wanted: Option<(View, Bounds<Pixels>)>,
    /// The fit decode turned a quarter (or more), keyed by the decode's image id and the turn.
    turned: Option<(u64, i32, Arc<RenderImage>)>,
    turn_job: Option<Task<()>>,
    wash: Option<stage::Wash>,
    focused: bool,
}

impl Session {
    fn new(items: Vec<ViewerImage>, index: usize, origin: Option<ViewerOrigin>, enter_clip: Option<Bounds<Pixels>>, phase: Phase) -> Session {
        Session {
            items,
            index,
            origin,
            enter_clip,
            phase,
            view: View { scale: 1., x: 0., y: 0., rot: 0 },
            tween: None,
            stage: Bounds::default(),
            idle: false,
            idle_timer: None,
            holding: false,
            drag: None,
            glide: None,
            slow: false,
            slow_timer: None,
            shown_key: SharedString::default(),
            step_dir: 0,
            full: None,
            detail: None,
            detail_job: None,
            detail_wanted: None,
            turned: None,
            turn_job: None,
            wash: None,
            focused: false,
        }
    }
}

/// See the module doc.
pub struct ImageViewer {
    session: Option<Session>,
    focus: FocusHandle,
    /// The minimap held down (its size): the view follows the pointer until the release, as the
    /// renderer's pointer capture does.
    minimap_drag: Option<(f32, f32)>,
    _watch: Watch,
}

impl ImageViewer {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let mut watch = Watch::new();
        if let Some(model) = cx.try_global::<Model>().cloned() {
            watch.store(&model.chat.viewer, cx);
            watch.store(&model.settings, cx);
        }
        if let Some(pictures) = Pictures::global(cx) {
            // A picture of the session arrived: redraw (the pipeline notifies its owners; this
            // view is one, through `set_wants`).
            let _ = pictures;
        }
        Self { session: None, focus: cx.focus_handle(), minimap_drag: None, _watch: watch }
    }

    fn item(&self) -> Option<&ViewerImage> {
        let s = self.session.as_ref()?;
        s.items.get(s.index.min(s.items.len().saturating_sub(1)))
    }

    /// Follows the store: a session starts, steps, or starts closing.
    fn follow(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(model) = cx.try_global::<Model>().cloned() else { return };
        let store = model.chat.viewer.read(cx);
        let open = store.is_open();
        let (items, index, origin) = (store.items.clone(), store.index, store.origin);
        let reduce = cx.reduce_motion();
        match (&mut self.session, open) {
            (None, true) => {
                let now = Instant::now();
                let key = items.get(index).map(|i| i.key.clone()).unwrap_or_default();
                let enter_clip = if cx.has_global::<Shared>() { shared(cx).origin_clip.take() } else { None }.filter(|_| origin.is_some());
                let flies = origin.is_some() && !reduce;
                self.session = Some(Session::new(items, index, origin, enter_clip, if flies { Phase::Enter(now) } else { Phase::Open }));
                if flies {
                    set_hidden(Some(key), cx);
                }
                self.wake(cx);
            }
            (Some(session), true) => {
                if session.index != index || session.items.len() != items.len() {
                    session.step_dir = (index as i32 - session.index as i32).signum();
                }
                session.items = items;
                session.index = index;
            }
            (Some(session), false) => {
                if !matches!(session.phase, Phase::Exit(..)) {
                    let key = session.shown_key.clone();
                    let target = cx.try_global::<Shared>().and_then(|s| s.targets.borrow().get(&key).copied());
                    let window_bounds = window.viewport_size();
                    let visible = target.filter(|t| {
                        let clipped = if has_area(t.clip) { t.bounds.intersect(&t.clip) } else { t.bounds };
                        has_area(clipped)
                            && f32::from(clipped.bottom()) > f32::from(session.stage.top())
                            && f32::from(clipped.top()) < f32::from(window_bounds.height)
                            && f32::from(clipped.right()) > 0.
                            && f32::from(clipped.left()) < f32::from(window_bounds.width)
                    });
                    let fly = visible.filter(|_| !reduce);
                    if fly.is_some() {
                        // The picture unwinds (zoom, pan) while it flies home.
                        let rot = (session.view.rot as f32 / 360.).round() as i32 * 360;
                        session.tween = None;
                        session.view = View { x: 0., y: 0., rot, ..session.view };
                        set_hidden(Some(key), cx);
                    }
                    session.phase = Phase::Exit(Instant::now(), fly);
                    session.drag = None;
                    session.glide = None;
                }
            }
            (None, false) => {}
        }
        let _ = window;
    }

    /// Whether the chrome (tools, close, arrows, filmstrip, minimap) takes presses: while it
    /// shows (`live`: `pointer-events-auto` only then). Hidden, a press goes to the stage.
    fn chrome_live(&self) -> bool {
        self.session.as_ref().is_some_and(|s| s.phase == Phase::Open && !s.idle)
    }

    /// A press on a live part of the chrome is that part's: it never reaches the stage's own
    /// press (in the renderer the stage is a sibling under the chrome, not its ancestor).
    fn live_press(&mut self, _: &MouseDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        if self.chrome_live() {
            cx.stop_propagation();
        }
    }

    fn wake(&mut self, cx: &mut Context<Self>) {
        let Some(session) = &mut self.session else { return };
        let was_idle = std::mem::replace(&mut session.idle, false);
        session.idle_timer = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(IDLE).await;
            let _ = this.update(cx, |this, cx| {
                if let Some(s) = &mut this.session
                    && !s.holding
                {
                    s.idle = true;
                    cx.notify();
                }
            });
        }));
        if was_idle {
            cx.notify();
        }
    }

    fn close(&mut self, cx: &mut Context<Self>) {
        if let Some(model) = cx.try_global::<Model>().cloned() {
            model.chat.viewer.update(cx, |v, cx| v.close(cx));
        }
    }

    fn go(&mut self, index: usize, cx: &mut Context<Self>) {
        if let Some(model) = cx.try_global::<Model>().cloned() {
            model.chat.viewer.update(cx, |v, cx| v.go(index, cx));
        }
    }

    // ── Geometry of the current item ─────────────────────────────────────────────────────────

    fn natural(&self, cx: &App) -> Size {
        let Some(item) = self.item() else { return Size { w: 640., h: 480. } };
        if item.width > 0 && item.height > 0 {
            return Size { w: item.width as f32, h: item.height as f32 };
        }
        // Measured from the decode, else the thumbnail's box, else 640 × 480.
        if let Some(pictures) = Pictures::global(cx)
            && let Some(picture) = self.level_zero(cx).or_else(|| match pictures.read(cx).look(&self.keys(cx).0) {
                Look::Ready(p) => Some(p),
                _ => None,
            })
        {
            return Size { w: picture.natural.0 as f32, h: picture.natural.1 as f32 };
        }
        if let Some(origin) = self.session.as_ref().and_then(|s| s.origin) {
            return Size { w: origin.width, h: origin.height };
        }
        Size { w: 640., h: 480. }
    }

    fn stage_size(&self) -> Size {
        let b = self.session.as_ref().map_or(Bounds::default(), |s| s.stage);
        Size { w: f32::from(b.size.width).max(1.), h: f32::from(b.size.height).max(1.) }
    }

    fn area(&self) -> Area {
        let strip = self.session.as_ref().is_some_and(|s| s.items.len() > 1);
        fit_area(self.stage_size(), strip)
    }

    /// The fit box (rotation 0): the decode's box.
    fn fit_box(&self, nat: Size) -> (f32, f32) {
        let base = fit_scale(nat, 0, self.area());
        ((nat.w * base).max(1.), (nat.h * base).max(1.))
    }

    /// (the original's key, the preview's key) for the fit box.
    fn keys(&self, cx: &App) -> (PicKey, Option<PicKey>) {
        let item = self.item().cloned().unwrap_or_else(|| ViewerImage {
            key: SharedString::default(),
            url: SharedString::default(),
            preview_url: None,
            thumb_url: None,
            placeholder: None,
            filename: SharedString::default(),
            width: 0,
            height: 0,
            size_bytes: None,
            mime: None,
            server: None,
            attachment_id: None,
            channel: None,
            sender_uid: None,
            sender: None,
            timestamp: None,
            page_url: None,
        });
        let nat = if item.width > 0 { Size { w: item.width as f32, h: item.height as f32 } } else { self.stage_size() };
        let (w, h) = self.fit_box(nat);
        let scale = self.session.as_ref().map_or(1., |_| cx.try_global::<ScaleHint>().map_or(1., |s| s.0));
        let spec = Spec { width: w, height: h, scale, fit: Fit::Contain, upscale: false };
        let full = PicKey::new(source_of(&item.url), spec);
        let preview = item.preview_url.as_ref().filter(|p| *p != &item.url).map(|p| PicKey::new(source_of(p), spec));
        (full, preview)
    }

    /// The best decode of the current item for the fit box: the original, else the preview.
    fn level_zero(&self, cx: &App) -> Option<crate::pictures::Picture> {
        let pictures = Pictures::global(cx)?;
        let (full, preview) = self.keys(cx);
        let p = pictures.read(cx);
        match p.look(&full) {
            Look::Ready(picture) => Some(picture),
            _ => preview.and_then(|k| match p.look(&k) {
                Look::Ready(picture) => Some(picture),
                _ => p.stand_in(&k),
            }),
        }
    }

    fn ready(&self, cx: &App) -> bool {
        Pictures::global(cx).is_some_and(|p| matches!(p.read(cx).look(&self.keys(cx).0), Look::Ready(_)))
    }

    fn failed(&self, cx: &App) -> bool {
        Pictures::global(cx).is_some_and(|p| matches!(p.read(cx).look(&self.keys(cx).0), Look::Failed(_)))
    }

    /// Whether the current item's original is too large to show: declared so by its message, or
    /// refused by its header (see the module doc).
    fn too_large(&self, cx: &App) -> bool {
        let Some(item) = self.item() else { return false };
        declared_too_large(item) || Pictures::global(cx).is_some_and(|p| p.read(cx).is_too_large(&source_of(&item.url)))
    }

    /// Copy image: a picture too large to show is too large to copy (said at once, nothing fetched).
    fn copy(&mut self, cx: &mut Context<Self>) {
        if self.too_large(cx) {
            actions::copy_refused(actions::TOO_LARGE_TO_COPY, cx);
            return;
        }
        if let Some(t) = self.target() {
            actions::copy_image(t, cx);
        }
    }

    /// Wants this item's decodes (and its neighbours' originals, so stepping is instant).
    fn want(&self, cx: &mut Context<Self>) {
        let Some(pictures) = Pictures::global(cx) else { return };
        let Some(session) = &self.session else { return };
        let (full, preview) = self.keys(cx);
        // An original the message declares too large to show isn't fetched for viewing.
        let mut wants: Vec<Want> = self.item().filter(|item| !declared_too_large(item)).map(|_| Want { key: full.clone(), visible: true }).into_iter().collect();
        wants.extend(preview.map(|key| Want { key, visible: true }));
        let spec = full.spec();
        for i in [session.index + 1, session.index.wrapping_sub(1)] {
            if let Some(item) = session.items.get(i).filter(|item| !declared_too_large(item)) {
                let nat = if item.width > 0 { Size { w: item.width as f32, h: item.height as f32 } } else { self.stage_size() };
                let (w, h) = self.fit_box(nat);
                wants.push(Want { key: PicKey::new(source_of(&item.url), Spec { width: w, height: h, ..spec }), visible: false });
            }
        }
        let owner = (cx.entity_id(), 9);
        pictures.update(cx, |p, cx| p.set_wants(owner, wants, cx));
    }

    // ── View changes ────────────────────────────────────────────────────────────────────────

    fn current_view(&self, now: Instant) -> View {
        let Some(session) = &self.session else { return View { scale: 1., x: 0., y: 0., rot: 0 } };
        match &session.tween {
            Some(t) => {
                let k = (now.saturating_duration_since(t.start).as_secs_f32() / t.length.as_secs_f32().max(0.001)).min(1.);
                mix(t.from, t.to, ease(k))
            }
            None => session.view,
        }
    }

    fn apply(&mut self, next: View, anim: Duration, cx: &mut Context<Self>) {
        let nat = self.natural(cx);
        let (area, stage) = (self.area(), self.stage_size());
        let now = Instant::now();
        let from = self.current_view(now);
        let s = clamp_scale(next.scale, nat, next.rot, area);
        let to = clamp_view(View { scale: s, ..next }, nat, stage, area);
        let reduce = cx.reduce_motion();
        let Some(session) = &mut self.session else { return };
        session.tween = (!anim.is_zero() && !reduce).then_some(Tween { from, to, start: now, length: anim });
        session.view = to;
        cx.notify();
    }

    fn zoom_toward(&mut self, scale: f32, p: (f32, f32), anim: Duration, cx: &mut Context<Self>) {
        let nat = self.natural(cx);
        let v = self.current_view(Instant::now());
        let s = clamp_scale(scale, nat, v.rot, self.area());
        if (s - v.scale).abs() < 1e-6 {
            return;
        }
        self.apply(zoom_at(v, s, p), anim, cx);
    }

    fn fit(&self, cx: &App) -> f32 {
        let v = self.session.as_ref().map_or(View { scale: 1., x: 0., y: 0., rot: 0 }, |s| s.view);
        fit_scale(self.natural(cx), v.rot, self.area())
    }

    fn toggle_zoom(&mut self, p: (f32, f32), cx: &mut Context<Self>) {
        let fit = self.fit(cx);
        let v = self.current_view(Instant::now());
        if (v.scale - fit).abs() >= 1e-4 {
            self.apply(View { scale: fit, x: 0., y: 0., ..v }, Duration::from_millis(260), cx);
        } else {
            // A big picture goes to its actual pixels; one at (or near) actual size doubles.
            let to = if fit < 0.9 { 1. } else { MAX_SCALE.min(fit * 2.) };
            self.zoom_toward(to, p, Duration::from_millis(220), cx);
        }
    }

    fn rotate(&mut self, cx: &mut Context<Self>) {
        let v = self.current_view(Instant::now());
        let rot = v.rot + 90;
        let scale = fit_scale(self.natural(cx), rot, self.area());
        self.apply(View { rot, scale, x: 0., y: 0. }, Duration::ZERO, cx);
    }

    fn target(&self) -> Option<Target> {
        let item = self.item()?;
        Some(Target {
            server: item.server,
            attachment_id: item.attachment_id,
            filename: item.filename.clone(),
            mime: item.mime.clone(),
            url: (item.attachment_id.is_none()).then(|| item.url.clone()),
            page_url: item.page_url.clone(),
        })
    }

    // ── Input ───────────────────────────────────────────────────────────────────────────────

    fn key_down(&mut self, event: &KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        let Some(session) = &self.session else { return };
        if matches!(session.phase, Phase::Exit(..)) {
            return;
        }
        let (index, len) = (session.index, session.items.len());
        // A right-click menu over the picture closes on its own Esc.
        if cx.try_global::<Model>().is_some_and(|m| m.chat.media_menu.read(cx).open.is_some()) {
            return;
        }
        cx.stop_propagation();
        self.wake(cx);
        let k = &event.keystroke;
        let modifier = k.modifiers.control || k.modifiers.platform;
        let fit = self.fit(cx);
        let v = self.current_view(Instant::now());
        match k.key.as_str() {
            "escape" => self.close(cx),
            "left" => {
                if index > 0 {
                    self.go(index - 1, cx);
                }
            }
            "right" => self.go(index + 1, cx),
            "home" => self.go(0, cx),
            "end" => self.go(len.saturating_sub(1), cx),
            "+" | "=" => self.zoom_toward(step_scale(v.scale, fit, 1), (0., 0.), Duration::from_millis(220), cx),
            "-" => self.zoom_toward(step_scale(v.scale, fit, -1), (0., 0.), Duration::from_millis(220), cx),
            "0" => self.apply(View { scale: fit, x: 0., y: 0., ..v }, Duration::from_millis(220), cx),
            "1" => self.zoom_toward(1., (0., 0.), Duration::from_millis(220), cx),
            "r" if !modifier => self.rotate(cx),
            "c" if modifier => self.copy(cx),
            "s" if modifier => {
                if let Some(t) = self.target().filter(actions::can_save) {
                    actions::save(&t, decibell_attachments::AttachmentKind::Image, false, cx);
                }
            }
            _ => {}
        }
    }

    /// A stage point relative to the fit area's centre.
    fn to_area(&self, p: Point<Pixels>) -> (f32, f32) {
        let s = self.session.as_ref().map_or(Bounds::default(), |s| s.stage);
        let a = self.area();
        (f32::from(p.x - s.left()) - (a.left + a.w / 2.), f32::from(p.y - s.top()) - (a.top + a.h / 2.))
    }

    /// The displayed picture's box in window coordinates for `view`.
    fn picture_bounds(&self, view: View, nat: Size) -> Bounds<Pixels> {
        let s = self.session.as_ref().map_or(Bounds::default(), |s| s.stage);
        let a = self.area();
        let d = shown(nat, view.rot);
        let (w, h) = (d.w * view.scale, d.h * view.scale);
        let cx = f32::from(s.left()) + a.left + a.w / 2. + view.x;
        let cy = f32::from(s.top()) + a.top + a.h / 2. + view.y;
        Bounds::new(point(px(cx - w / 2.), px(cy - h / 2.)), size(px(w), px(h)))
    }

    fn mouse_down(&mut self, event: &MouseDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        let Some(session) = &self.session else { return };
        if event.button != MouseButton::Left || matches!(session.phase, Phase::Exit(..)) {
            return;
        }
        let nat = self.natural(cx);
        let view = self.current_view(Instant::now());
        let on_picture = self.picture_bounds(view, nat).contains(&event.position);
        let session = self.session.as_mut().expect("checked");
        session.glide = None;
        session.drag = Some(Drag { start: event.position, view, on_picture, moved: false, samples: vec![(Instant::now(), event.position)] });
    }

    fn mouse_move(&mut self, event: &MouseMoveEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.wake(cx);
        if let Some(size) = self.minimap_drag {
            if event.pressed_button == Some(MouseButton::Left) {
                self.minimap_move(event.position, size, cx);
                return;
            }
            self.minimap_drag = None;
        }
        let nat = self.natural(cx);
        let stage = self.stage_size();
        let Some(session) = &mut self.session else { return };
        let Some(drag) = &mut session.drag else { return };
        let (dx, dy) = (f32::from(event.position.x - drag.start.x), f32::from(event.position.y - drag.start.y));
        if !drag.moved && dx.hypot(dy) < 4. {
            return;
        }
        drag.moved = true;
        drag.samples.push((Instant::now(), event.position));
        if drag.samples.len() > 6 {
            drag.samples.remove(0);
        }
        let base = drag.view;
        if overflows(base, nat, stage) {
            self.apply(View { x: base.x + dx, y: base.y + dy, ..base }, Duration::ZERO, cx);
        }
    }

    fn mouse_up(&mut self, event: &MouseUpEvent, _: &mut Window, cx: &mut Context<Self>) {
        if self.minimap_drag.take().is_some() {
            return;
        }
        let nat = self.natural(cx);
        let stage = self.stage_size();
        let Some(session) = &mut self.session else { return };
        let Some(drag) = session.drag.take() else { return };
        if !drag.moved {
            if drag.on_picture {
                let p = self.to_area(event.position);
                self.toggle_zoom(p, cx);
            } else {
                self.close(cx);
            }
            return;
        }
        // A flick glides to a stop.
        let (a, b) = (drag.samples[0], *drag.samples.last().expect("one sample"));
        let dt = b.0.saturating_duration_since(a.0).as_secs_f32() * 1000.;
        if dt <= 0. || b.0.elapsed() > Duration::from_millis(60) || !overflows(session.view, nat, stage) {
            return;
        }
        let v = (f32::from(b.1.x - a.1.x) / dt, f32::from(b.1.y - a.1.y) / dt);
        session.glide = Some((v, Instant::now()));
        cx.notify();
    }

    fn scroll(&mut self, event: &ScrollEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.wake(cx);
        let dy = match event.delta {
            ScrollDelta::Lines(lines) => -lines.y * 16. * 3.,
            ScrollDelta::Pixels(p) => -f32::from(p.y),
        };
        if dy == 0. {
            return;
        }
        let k = (-dy * if event.modifiers.control { 0.01 } else { 0.0022 }).exp();
        let v = self.current_view(Instant::now());
        let p = self.to_area(event.position);
        let anim = if dy.abs() >= 40. { Duration::from_millis(120) } else { Duration::ZERO };
        self.zoom_toward(v.scale * k, p, anim, cx);
        cx.stop_propagation();
    }

    /// Advances what moves (flight, tween, glide); asks for the next frame while something does.
    fn tick(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let now = Instant::now();
        let nat = self.natural(cx);
        let (area, stage) = (self.area(), self.stage_size());
        let Some(session) = &mut self.session else { return false };
        let mut moving = false;
        if let Some(t) = &session.tween {
            if now.saturating_duration_since(t.start) >= t.length {
                session.tween = None;
            } else {
                moving = true;
            }
        }
        if let Some(((vx, vy), last)) = session.glide {
            let step = now.saturating_duration_since(last).as_secs_f32() * 1000.;
            let v = clamp_view(View { x: session.view.x + vx * step, y: session.view.y + vy * step, ..session.view }, nat, stage, area);
            session.view = v;
            let decay = (-step / 160.).exp();
            let (vx, vy) = (vx * decay, vy * decay);
            session.glide = (vx.hypot(vy) > 0.02).then_some(((vx, vy), now));
            moving |= session.glide.is_some();
        }
        match session.phase {
            Phase::Enter(start) => {
                if now.saturating_duration_since(start) >= FLY {
                    session.phase = Phase::Open;
                    set_hidden(None, cx);
                } else {
                    moving = true;
                }
            }
            Phase::Exit(start, fly) => {
                let length = if fly.is_some() { FLY } else { Duration::from_millis(200) };
                if now.saturating_duration_since(start) >= length {
                    if let Some(old_session) = self.session.take() {
                        drop_session_images(old_session, cx);
                    }
                    set_hidden(None, cx);
                    if let Some(pictures) = Pictures::global(cx) {
                        let entity_id = cx.entity_id();
                        pictures.update(cx, |p, cx| {
                            p.set_wants((entity_id, 9), Vec::new(), cx);
                            p.set_wants((entity_id, 10), Vec::new(), cx);
                        });
                    }
                    return false;
                }
                moving = true;
            }
            Phase::Open => {}
        }
        if moving {
            window.request_animation_frame();
        }
        moving
    }
}

fn drop_session_images(mut session: Session, cx: &mut App) {
    session.detail_job = None;
    session.turn_job = None;
    let mut images = Vec::new();
    if let Some(detail) = session.detail.take() {
        images.push(detail.image);
    }
    if let Some((_, _, turned)) = session.turned.take() {
        images.push(turned);
    }
    if let Some((_, _, wash)) = session.wash.take() {
        images.push(wash);
    }
    if !images.is_empty() {
        cx.defer(move |cx| {
            for image in images {
                cx.drop_image(image, None);
            }
        });
    }
}

/// Where the minimap was painted (its presses move the view).
struct MinimapAt(Point<Pixels>);

impl Global for MinimapAt {}

/// What the header says about the current item's original.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Original {
    /// Shown, or not slow yet: nothing.
    Shown,
    /// "Loading original" with a spinner (after [`SLOW`]).
    Loading,
    /// "Couldn't load the original · Retry".
    Failed,
    /// "Too large to show at full size · Save original" (see the module doc).
    TooLarge,
}

/// What stands in the picture's box when there is nothing of it to draw: the ThumbHash blur (with
/// its size in texels) when the item has one, over a flat fill.
type StandIn = (Option<(Arc<RenderImage>, (u32, u32))>, Hsla);

/// The header's words for a picture too large to show (owner decision a14).
pub const TOO_LARGE_MESSAGE: &str = "Too large to show at full size";

/// Whether `item`'s message declares a size over the caps: an attachment, whose size the sender's
/// client measured from the file. (A link picture's size is the page's word, and one too large
/// never shows in the chat to be opened: its original is asked for, and its header decides.)
fn declared_too_large(item: &ViewerImage) -> bool {
    item.attachment_id.is_some() && decibell_attachments::picture_limits::over_caps(item.width, item.height)
}

/// The window's scale for the keys (the overlay learns it when it paints).
struct ScaleHint(f32);

impl Global for ScaleHint {}

fn set_hidden(key: Option<SharedString>, cx: &mut App) {
    let s = shared(cx);
    if s.hidden == key {
        return;
    }
    s.hidden = key;
    if s.hidden.is_none() {
        s.targets.borrow_mut().clear();
    }
    if let Some(list) = s.list {
        cx.notify(list);
    }
}

fn host_of(url: &str) -> String {
    url::Url::parse(url).ok().and_then(|u| u.host_str().map(|h| h.trim_start_matches("www.").to_string())).unwrap_or_else(|| url.to_string())
}

impl Render for ImageViewer {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.follow(window, cx);
        cx.set_global(ScaleHint(window.scale_factor()));
        // Before the first layout: the content area under the title bar, as the window has it.
        if let Some(s) = &mut self.session
            && s.stage.size.width <= px(0.)
        {
            let viewport = window.viewport_size();
            let margin = decibell_ui::outer_window_size(size(px(0.), px(0.)));
            let (w, h) = (viewport.width - margin.width, viewport.height - margin.height - decibell_ui::TITLEBAR_HEIGHT);
            s.stage = Bounds::new(point(margin.width / 2., margin.height / 2. + decibell_ui::TITLEBAR_HEIGHT), size(w, h));
        }
        let Some(session) = &self.session else { return div().into_any_element() };
        // The current item changed: start at fit, show "Loading original" after 400 ms.
        let key = self.item().map(|i| i.key.clone()).unwrap_or_default();
        if session.shown_key != key {
            let nat = self.natural(cx);
            let fit = fit_scale(nat, 0, self.area());
            let initial = cx.try_global::<Shared>().and_then(|s| s.initial_scale);
            if initial.is_some() {
                shared(cx).initial_scale = None;
            }
            let s = self.session.as_mut().expect("checked");
            s.shown_key = key.clone();
            s.view = View { scale: initial.unwrap_or(fit), x: 0., y: 0., rot: 0 };
            s.tween = None;
            s.full = None;
            s.detail_job = None;
            s.detail_wanted = None;
            s.turn_job = None;
            let mut stale = Vec::new();
            if let Some(old) = s.detail.take() {
                stale.push(old.image);
            }
            if let Some((_, _, old)) = s.turned.take() {
                stale.push(old);
            }
            if !stale.is_empty() {
                cx.defer(move |cx| {
                    for image in stale {
                        cx.drop_image(image, None);
                    }
                });
            }
            s.slow = false;
            s.slow_timer = Some(cx.spawn(async move |this, cx| {
                cx.background_executor().timer(SLOW).await;
                let _ = this.update(cx, |this, cx| {
                    if let Some(s) = &mut this.session {
                        s.slow = true;
                        cx.notify();
                    }
                });
            }));
            self.want(cx);
        }
        let moving = self.tick(window, cx);
        let Some(session) = &self.session else { return div().into_any_element() };
        if !session.focused {
            self.focus.focus(window, cx);
            if let Some(s) = &mut self.session {
                s.focused = true;
            }
        }
        let session = self.session.as_ref().expect("checked");
        let now = Instant::now();
        let view = self.current_view(now);
        let nat = self.natural(cx);
        let fit = fit_scale(nat, view.rot, self.area());
        let at_fit = (view.scale - fit).abs() < 1e-4;
        let phase = session.phase;
        let chrome_on = phase == Phase::Open && !session.idle;
        let stage_color = stage::stage_color(cx);
        let item = self.item().cloned();
        let strip = session.items.len() > 1;
        let (index, len) = (session.index, session.items.len());
        let style = ContentStyle::get(cx, window.scale_factor());
        let pictures = Pictures::global(cx);
        let level0 = self.level_zero(cx);
        let ready = self.ready(cx);
        let too_large = self.too_large(cx);
        let original = if too_large {
            Original::TooLarge
        } else if self.failed(cx) {
            Original::Failed
        } else if session.slow && !ready {
            Original::Loading
        } else {
            Original::Shown
        };
        // Nothing of a picture too large to show to draw: its placeholder (the blur, else the
        // tile's flat fill) stands in the picture's box.
        let stand_in: Option<StandIn> = (too_large && level0.is_none()).then(|| {
            let blur = item.as_ref().and_then(|i| i.placeholder.clone()).zip(pictures.clone()).and_then(|(hash, p)| p.update(cx, |p, cx| p.placeholder(&hash, cx)));
            (blur, cx.theme().color_bg_secondary)
        });
        let pannable = overflows(view, nat, self.stage_size());
        let origin = session.origin;
        let progress = |start: Instant, length: Duration| ease((now.saturating_duration_since(start).as_secs_f32() / length.as_secs_f32()).min(1.));
        // How much of the stage shows: 0 → 1 entering, 1 → 0 leaving.
        let shown_amount = match phase {
            Phase::Enter(start) => progress(start, FLY),
            Phase::Open => 1.,
            Phase::Exit(start, fly) => 1. - progress(start, if fly.is_some() { FLY } else { Duration::from_millis(200) }),
        };
        let flight: Option<(Bounds<Pixels>, Option<Bounds<Pixels>>, bool, f32)> = match phase {
            Phase::Enter(start) => origin.map(|o| {
                (
                    Bounds::new(point(px(o.left), px(o.top)), size(px(o.width), px(o.height))),
                    session.enter_clip,
                    o.cover,
                    1. - progress(start, FLY),
                )
            }),
            Phase::Exit(start, Some(to)) => {
                Some((to.bounds, has_area(to.clip).then_some(to.clip), origin.is_some_and(|o| o.cover), progress(start, FLY)))
            }
            _ => None,
        };
        let picture_box = self.picture_bounds(view, nat);
        // `shadow-modal` sits on the transformed picture: it scales with the zoom over fit.
        let shadow_scale = view.scale / fit_scale(nat, view.rot, self.area()).max(1e-6);
        let picture_shadow: Vec<gpui::BoxShadow> = cx
            .theme()
            .shadow_modal
            .iter()
            .map(|s| gpui::BoxShadow {
                offset: point(s.offset.x * shadow_scale, s.offset.y * shadow_scale),
                blur_radius: s.blur_radius * shadow_scale,
                spread_radius: s.spread_radius * shadow_scale,
                ..s.clone()
            })
            .collect();
        let wash = stage::wash(&item, &self.session.as_ref().expect("checked").wash, cx);
        match &wash {
            Some(new) => {
                if let Some(s) = &mut self.session
                    && !s.wash.as_ref().is_some_and(|old| Arc::ptr_eq(&old.2, &new.2))
                {
                    // Another picture or theme: the wash it replaces leaves the atlas.
                    if let Some((_, _, old)) = s.wash.replace(new.clone()) {
                        cx.defer(move |cx| cx.drop_image(old, None));
                    }
                }
            }
            None => {
                if let Some(s) = &mut self.session
                    && let Some((_, _, old)) = s.wash.take()
                {
                    cx.defer(move |cx| cx.drop_image(old, None));
                }
            }
        }
        self.request_turn(&level0, view.rot, cx);
        let detail_image = self.session.as_ref().and_then(|s| s.detail.as_ref()).map(|d| (d.image.clone(), d.region, d.rot));
        self.request_detail(view, nat, window, cx);
        let theme = cx.theme();
        let card_bg = Hsla { a: 0.9, ..theme.color_bg_light };
        let (card_border, shadow) = (theme.color_border, theme.shadow_float.clone());
        let entity = cx.entity();
        let wash_opacity = stage::wash_opacity(cx) * shown_amount;
        let wash_layer = wash.clone().map(|(_, _, image)| {
            div()
                .absolute()
                .size_full()
                .opacity(wash_opacity)
                .child(
                    canvas(
                        |_, _, _| {},
                        move |bounds, _, window, _| {
                            let sz = image.size(0);
                            let inner = (sz.width.0 as u32 - 2, sz.height.0 as u32 - 2);
                            let grow = (f32::from(bounds.size.width) * 0.1, f32::from(bounds.size.height) * 0.1);
                            let over = Bounds::new(
                                bounds.origin - point(px(grow.0), px(grow.1)),
                                size(bounds.size.width + px(grow.0 * 2.), bounds.size.height + px(grow.1 * 2.)),
                            );
                            window.with_content_mask(Some(gpui::ContentMask { bounds }), |window| {
                                crate::tile::paint_cover(&image, inner, over, Corners::default(), window);
                            });
                        },
                    )
                    .size_full(),
                )
        });
        let vignette_layer = div().absolute().size_full().opacity(shown_amount).child(
            canvas(|_, _, _| {}, move |bounds, _, window, cx| stage::paint_vignette(bounds, stage_color, 1., window, cx)).size_full(),
        );
        let stage_layer = canvas(
            {
                let entity = entity.clone();
                move |bounds, _, cx| {
                    entity.update(cx, |this, cx| {
                        let Some(s) = &this.session else { return };
                        if s.stage == bounds {
                            return;
                        }
                        // A resize keeps fit at fit and re-clamps anything zoomed.
                        let nat = this.natural(cx);
                        let old_fit = fit_scale(nat, s.view.rot, this.area());
                        let was_fit = (s.view.scale - old_fit).abs() < 1e-4;
                        if let Some(s) = &mut this.session {
                            s.stage = bounds;
                        }
                        let (area, stage) = (this.area(), this.stage_size());
                        if let Some(s) = &mut this.session {
                            let fit = fit_scale(nat, s.view.rot, area);
                            let next = if was_fit { View { scale: fit, x: 0., y: 0., ..s.view } } else { s.view };
                            s.view = clamp_view(next, nat, stage, area);
                        }
                        this.want(cx);
                        cx.notify();
                    });
                }
            },
            move |bounds, _, window, _| {
                window.paint_quad(gpui::fill(bounds, Hsla { a: stage_color.a * shown_amount, ..stage_color }));
            },
        )
        .absolute()
        .size_full();
        let picture_layer = canvas(
            |_, _, _| {},
            move |bounds, _, window, cx| {
                // The picture: in its box, or flying between the thumbnail and its box.
                let mut target = picture_box;
                let mut clip: Option<Bounds<Pixels>> = None;
                let mut outer_clip = bounds;
                if let Some((thumb, canvas_clip, cover, t)) = flight {
                    // `t` = 1 at the thumbnail, 0 at the box.
                    let (tw, th) = (f32::from(thumb.size.width), f32::from(thumb.size.height));
                    let (pw, ph) = (f32::from(picture_box.size.width).max(1.), f32::from(picture_box.size.height).max(1.));
                    let s = if cover { (tw / pw).max(th / ph) } else { (tw / pw).min(th / ph) };
                    let at_thumb = centered(thumb.center(), pw * s, ph * s);
                    target = lerp_bounds(picture_box, at_thumb, t);
                    if cover {
                        clip = Some(lerp_bounds(picture_box, thumb, t));
                    }
                    if let Some(canvas_clip) = canvas_clip {
                        outer_clip = bounds.intersect(&flight_viewport_clip(bounds, picture_box, thumb, canvas_clip, t));
                    }
                } else if let Phase::Exit(start, None) = phase {
                    // Fades out, shrinking to 96 %.
                    let k = 1. - 0.04 * ease((Instant::now().saturating_duration_since(start).as_secs_f32() / 0.2).min(1.));
                    target = centered(picture_box.center(), f32::from(picture_box.size.width) * k, f32::from(picture_box.size.height) * k);
                }
                let picture_clip = clip.map_or(outer_clip, |c| c.intersect(&outer_clip));
                let Some(level0) = &level0 else {
                    if let Some((blur, fill)) = &stand_in {
                        window.with_content_mask(Some(gpui::ContentMask { bounds: picture_clip }), |window| {
                            window.paint_quad(gpui::fill(target, *fill));
                            if let Some((image, inner)) = blur {
                                crate::tile::paint_cover(image, *inner, target, Corners::default(), window);
                            }
                        });
                    }
                    return;
                };
                let turned = entity.read(cx).session.as_ref().and_then(|s| s.turned.clone());
                let (image, out) = match turned.filter(|(id, rot, _)| *id == level0.image.id.0 as u64 && *rot == view.rot.rem_euclid(360)) {
                    Some((_, _, img)) => {
                        let sz = img.size(0);
                        (img, (sz.width.0 as u32 - 2, sz.height.0 as u32 - 2))
                    }
                    None => (level0.image.clone(), level0.placement.out),
                };
                window.with_content_mask(Some(gpui::ContentMask { bounds: outer_clip }), |window| {
                    let shadowed = clip.map_or(target, |c| c.intersect(&target));
                    window.paint_drop_shadows(shadowed, Corners::default(), &picture_shadow);
                });
                window.with_content_mask(Some(gpui::ContentMask { bounds: picture_clip }), |window| {
                    crate::tile::paint_fill(&image, out, target, Corners::default(), window);
                    if let Some((image, region, rot)) = &detail_image
                        && *rot == view.rot
                        && flight.is_none()
                    {
                        let d = detail_bounds(target, nat, view.rot, *region);
                        let sz = image.size(0);
                        crate::tile::paint_fill(image, (sz.width.0 as u32 - 2, sz.height.0 as u32 - 2), d, Corners::default(), window);
                    }
                });
            },
        )
        .absolute()
        .size_full();
        let picture_layer = div().absolute().size_full().when(matches!(phase, Phase::Exit(_, None)), |d| d.opacity(shown_amount)).child(picture_layer);

        // ── Chrome ──
        let chrome_opacity = if chrome_on { 1. } else { 0. };
        let header = item.as_ref().map(|item| self.header(item, original, &style, cx));
        let filmstrip = strip.then(|| self.filmstrip(window, cx));
        let minimap = pannable.then(|| self.minimap(view, nat, cx));
        let theme = cx.theme();
        let tool = |id: &'static str, icon: IconName, title: &'static str, disabled: bool| {
            div()
                .id(id)
                .size_8()
                .flex()
                .items_center()
                .justify_center()
                .rounded(theme.radius_md)
                .when(!disabled, |d| d.cursor_pointer().hover(|s| s.bg(theme.color_surface_hover)))
                .when(disabled, |d| d.opacity(0.35))
                .tooltip(title_tooltip(title))
                .child(Icon::new(icon).size(px(18.)).color(theme.color_text_secondary))
                .when(decibell_harness::probes::enabled(), |d| d.relative().children(decibell_harness::probes::probe(id)))
        };
        let card = |d: gpui::Div| d.rounded(theme.radius_lg).border_1().border_color(card_border).bg(card_bg).shadow(shadow.clone());
        let percent = format!("{}%", (view.scale * 100.).round());
        let can_save = self.target().is_some_and(|t| actions::can_save(&t));
        let toolbar = card(div().flex().items_center().gap(px(2.)).p_1())
            .id("viewer-toolbar")
            .on_mouse_down(MouseButton::Left, cx.listener(Self::live_press))
            .child(tool("viewer-zoom-out", IconName::ViewerZoomOut, "Zoom out (−)", at_fit).on_click(cx.listener(move |this, _, _, cx| {
                if !this.chrome_live() {
                    return;
                }
                let v = this.current_view(Instant::now());
                let fit = this.fit(cx);
                this.zoom_toward(step_scale(v.scale, fit, -1), (0., 0.), Duration::from_millis(220), cx);
            })))
            .child(
                div()
                    .id("viewer-percent")
                    .h_8()
                    .min_w(px(56.))
                    .px(px(6.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(theme.radius_md)
                    .cursor_pointer()
                    .hover(|s| s.bg(theme.color_surface_hover))
                    .tooltip(title_tooltip(if at_fit { "Actual size (1)" } else { "Fit to screen (0)" }))
                    .child(label_in(percent, &style.viewer_zoom, Wrapping::NOWRAP, theme.color_text_secondary))
                    .on_click(cx.listener(|this, _, _, cx| if this.chrome_live() { this.toggle_zoom((0., 0.), cx) })),
            )
            .child(tool("viewer-zoom-in", IconName::ViewerZoomIn, "Zoom in (+)", view.scale >= MAX_SCALE).on_click(cx.listener(move |this, _, _, cx| {
                if !this.chrome_live() {
                    return;
                }
                let v = this.current_view(Instant::now());
                let fit = this.fit(cx);
                this.zoom_toward(step_scale(v.scale, fit, 1), (0., 0.), Duration::from_millis(220), cx);
            })))
            .child(div().mx_1().h_5().w(px(1.)).bg(card_border))
            .child(tool("viewer-rotate", IconName::ViewerRotate, "Rotate (R)", false).on_click(cx.listener(|this, _, _, cx| if this.chrome_live() { this.rotate(cx) })))
            .child(div().mx_1().h_5().w(px(1.)).bg(card_border))
            .child(tool("viewer-copy", IconName::ViewerCopy, "Copy image (Ctrl+C)", false).on_click(cx.listener(|this, _, _, cx| {
                if !this.chrome_live() {
                    return;
                }
                this.copy(cx);
            })))
            .child(if can_save {
                tool("viewer-save", IconName::ViewerDownload, "Save (Ctrl+S)", false)
                    .on_click(cx.listener(|this, _, _, cx| {
                if !this.chrome_live() {
                    return;
                }
                        if let Some(t) = this.target() {
                            actions::save(&t, decibell_attachments::AttachmentKind::Image, false, cx);
                        }
                    }))
                    .into_any_element()
            } else {
                tool("viewer-open", IconName::ViewerExternal, "Open in browser", false)
                    .on_click(cx.listener(|this, _, _, cx| {
                if !this.chrome_live() {
                    return;
                }
                        if let Some(t) = this.target() {
                            actions::open_in_browser(&t, cx);
                        }
                    }))
                    .into_any_element()
            });
        let close_button = card(div().size_10().flex().items_center().justify_center())
            .id("viewer-close")
            .on_mouse_down(MouseButton::Left, cx.listener(Self::live_press))
            .cursor_pointer()
            .tooltip(title_tooltip("Close (Esc)"))
            .child(Icon::new(IconName::ViewerClose).size(px(18.)).color(theme.color_text_secondary))
            .on_click(cx.listener(|this, _, _, cx| if this.chrome_live() { this.close(cx) }));
        let stage_bounds = self.session.as_ref().map_or(Bounds::default(), |s| s.stage);
        let center_y = self.area().top + self.area().h / 2.;
        let arrows = strip.then(|| {
            let mut out = Vec::new();
            for (side, d) in [("left", -1i32), ("right", 1)] {
                let target = index as i32 + d;
                if target < 0 || target >= len as i32 {
                    continue;
                }
                let theme = cx.theme();
                let button = card(div().size_11().flex().items_center().justify_center())
                    .id(SharedString::from(format!("viewer-{side}")))
                    .absolute()
                    .top(px(center_y - 22.))
                    .when(side == "left", |b| b.left_4())
                    .when(side == "right", |b| b.right_4())
                    .cursor_pointer()
                    .on_mouse_down(MouseButton::Left, cx.listener(Self::live_press))
                    .tooltip(title_tooltip(if side == "left" { "Previous (←)" } else { "Next (→)" }))
                    .child(Icon::new(if side == "left" { IconName::ViewerChevronLeft } else { IconName::ViewerChevronRight }).size(px(20.)).color(theme.color_text_secondary))
                    .on_click(cx.listener(move |this, _, _, cx| if this.chrome_live() { this.go(target as usize, cx) }));
                out.push(button);
            }
            out
        });
        let _ = (pictures, stage_bounds, moving);
        div()
            .id("image-viewer")
            .absolute()
            .inset_0()
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::key_down))
            .occlude()
            .on_mouse_down(MouseButton::Left, cx.listener(Self::mouse_down))
            .on_mouse_move(cx.listener(Self::mouse_move))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::mouse_up))
            .on_scroll(cx.listener(Self::scroll))
            .on_mouse_down(MouseButton::Right, cx.listener(|this, event: &MouseDownEvent, _, cx| {
                if let Some(t) = this.target() {
                    match (t.server, t.attachment_id) {
                        (Some(server), Some(id)) => {
                            let a = decibell_model::chat::Attachment {
                                id,
                                filename: t.filename.clone(),
                                mime: t.mime.clone().unwrap_or_default(),
                                ..empty_attachment()
                            };
                            crate::menu::show_for_attachment(server, &a, event.position, decibell_model::chat::viewers::MediaMenuKind::Image, cx);
                        }
                        _ => {
                            if let Some(url) = t.url.clone() {
                                crate::menu::show_for_link(url, t.page_url.clone(), t.filename.clone(), event.position, cx);
                            }
                        }
                    }
                }
            }))
            .child(stage_layer)
            .children(wash_layer)
            .child(vignette_layer)
            .child(picture_layer)
            .child(
                div()
                    .absolute()
                    .left_0()
                    .right_0()
                    .top_0()
                    .flex()
                    .items_start()
                    .gap_3()
                    .px_4()
                    .pt_3()
                    .pb_6()
                    .opacity(chrome_opacity)
                    .bg(gpui::linear_gradient(180., gpui::linear_color_stop(Hsla { a: 0.8 * stage_color.a, ..stage_color }, 0.), gpui::linear_color_stop(Hsla { a: 0., ..stage_color }, 1.)))
                    .child(div().min_w_0().flex_1().pt(px(2.)).children(header))
                    .child(toolbar)
                    .child(close_button),
            )
            .children(arrows.into_iter().flatten().map(|b| b.opacity(chrome_opacity)))
            .children(filmstrip.map(|f| div().absolute().left_0().right_0().bottom_4().flex().justify_center().px_4().opacity(chrome_opacity).child(f)))
            .children(minimap.map(|m| div().absolute().right_4().when(strip, |d| d.bottom(px(96.))).when(!strip, |d| d.bottom_4()).opacity(chrome_opacity).child(m)))
            .into_any_element()
    }
}

/// The chrome colours and radii the viewer's parts use (a `Copy` snapshot).
#[derive(Clone, Copy)]
struct Ink {
    color_bg_lighter: Hsla,
    color_bg_light: Hsla,
    color_text_secondary: Hsla,
    color_text_primary: Hsla,
    color_text_muted: Hsla,
    color_accent: Hsla,
    color_error: Hsla,
    color_border: Hsla,
    radius_md: Pixels,
    radius_lg: Pixels,
}

impl Ink {
    fn of(cx: &App) -> Ink {
        let c = cx.theme();
        Ink {
            color_bg_lighter: c.color_bg_lighter,
            color_bg_light: c.color_bg_light,
            color_text_secondary: c.color_text_secondary,
            color_text_primary: c.color_text_primary,
            color_text_muted: c.color_text_muted,
            color_accent: c.color_accent,
            color_error: c.color_error,
            color_border: c.color_border,
            radius_md: c.radius_md,
            radius_lg: c.radius_lg,
        }
    }
}

fn empty_attachment() -> decibell_model::chat::Attachment {
    decibell_model::chat::Attachment {
        id: 0,
        message_id: 0,
        kind: decibell_attachments::AttachmentKind::Image,
        filename: SharedString::default(),
        mime: SharedString::default(),
        size_bytes: 0,
        url: SharedString::default(),
        position: 0,
        created_at: 0,
        purged_at: 0,
        width: 0,
        height: 0,
        thumbnail_size_bytes: 0,
        thumbnail_sizes_mask: 0,
        duration_ms: 0,
        placeholder: SharedString::default(),
        encrypted: false,
        key_b64: None,
        chunk_bytes: 0,
    }
}

fn centered(center: Point<Pixels>, w: f32, h: f32) -> Bounds<Pixels> {
    Bounds::new(point(center.x - px(w / 2.), center.y - px(h / 2.)), size(px(w), px(h)))
}

fn lerp_bounds(a: Bounds<Pixels>, b: Bounds<Pixels>, t: f32) -> Bounds<Pixels> {
    let l = |x: Pixels, y: Pixels| x + (y - x) * t;
    Bounds::new(point(l(a.left(), b.left()), l(a.top(), b.top())), size(l(a.size.width, b.size.width), l(a.size.height, b.size.height)))
}

/// Where a region (natural px, unrotated) of the picture lands when the picture fills `target`.
fn detail_bounds(target: Bounds<Pixels>, nat: Size, rot: i32, region: [f32; 4]) -> Bounds<Pixels> {
    let d = shown(nat, rot);
    let k = f32::from(target.size.width) / d.w;
    // Rotations map the region's corners; quarter turns swap the axes.
    let [x, y, w, h] = region;
    let (rx, ry, rw, rh) = match rot.rem_euclid(360) {
        90 => (nat.h - (y + h), x, h, w),
        180 => (nat.w - (x + w), nat.h - (y + h), w, h),
        270 => (y, nat.w - (x + w), h, w),
        _ => (x, y, w, h),
    };
    Bounds::new(point(target.left() + px(rx * k), target.top() + px(ry * k)), size(px(rw * k), px(rh * k)))
}

impl ImageViewer {
    /// Who posted it, when, where; then the file (`ViewerHeader`).
    fn header(&self, item: &ViewerImage, original: Original, style: &Rc<ContentStyle>, cx: &mut Context<Self>) -> gpui::AnyElement {
        let has_sender = item.sender.is_some();
        let uid = item.sender_uid.unwrap_or(0);
        let name: SharedString = if has_sender {
            display_name(item.server, uid, item.sender.as_ref().unwrap_or(&SharedString::default()), cx)
        } else {
            host_of(item.page_url.as_deref().unwrap_or(&item.url)).into()
        };
        let format = cx.try_global::<Model>().map_or(decibell_model::stores::settings::TimeFormat::Auto, |m| m.settings.read(cx).time_format());
        let channel = item
            .server
            .zip(item.channel.clone())
            .and_then(|(server, channel)| cx.try_global::<Model>().and_then(|m| m.community(server, cx)).and_then(|c| c.channels.read(cx).get(&channel).map(|c| c.name.clone())));
        let theme = Ink::of(cx);
        let dims = (item.width > 0 && item.height > 0).then(|| format!("{} × {}", item.width, item.height));
        let size_text = item.size_bytes.filter(|b| *b > 0).map(crate::attachments::format_file_size);
        let meta = [dims, size_text].into_iter().flatten().collect::<Vec<_>>().join(" · ");
        let avatar: gpui::AnyElement = if has_sender {
            UserAvatar::new(uid, item.sender.clone().unwrap_or_default(), 36.).into_any_element()
        } else {
            div()
                .size_9()
                .flex_none()
                .flex()
                .items_center()
                .justify_center()
                .rounded(theme.radius_md)
                .bg(theme.color_bg_lighter)
                .child(Icon::new(IconName::ViewerLink).size(px(16.)).color(theme.color_text_secondary))
                .into_any_element()
        };
        let mut top = div().flex().min_w_0().items_baseline().gap_2().child(div().min_w_0().child(label_in(name, &style.viewer_name, Wrapping::TRUNCATE, theme.color_text_primary)));
        if has_sender {
            // `font-meta tabular-nums`, the channel in `font-channel` inside it.
            let when = crate::fmt::posted_at(item.timestamp, format);
            let mut stamp = div().flex_none().flex().child(label_in(when, &style.viewer_numbers, Wrapping::NOWRAP, theme.color_text_muted));
            if let Some(channel) = channel {
                // Its own label: the leading space kept (it isn't a line's start in the span).
                stamp = stamp.child(label_in(format!(" · #{channel}"), &style.viewer_channel, Wrapping::PRE, theme.color_text_muted));
            }
            top = top.child(stamp);
        }
        let mut bottom = div().flex().min_w_0().items_center().gap(px(6.)).child(div().min_w_0().child(label_in(item.filename.clone(), &style.invite_meta, Wrapping::TRUNCATE, theme.color_text_secondary)));
        if !meta.is_empty() {
            bottom = bottom.child(div().flex_none().child(label_in(meta, &style.viewer_numbers, Wrapping::NOWRAP, theme.color_text_muted)));
        }
        use decibell_harness::probes::probe;
        match original {
            Original::Shown => {}
            Original::Loading => {
                bottom = bottom.child(
                    div()
                        .id("viewer-loading")
                        .relative()
                        .flex()
                        .flex_none()
                        .items_center()
                        .gap(px(6.))
                        .child(label_in("·", &style.invite_meta, Wrapping::NOWRAP, theme.color_text_muted))
                        .child(Spinner::new().size(px(12.)))
                        .child(label_in("Loading original", &style.invite_meta, Wrapping::NOWRAP, theme.color_text_muted))
                        .children(probe("viewer-loading")),
                );
            }
            Original::Failed => {
                let (error, accent) = (theme.color_error, theme.color_accent);
                bottom = bottom.child(
                    div()
                        .flex()
                        .flex_none()
                        .items_center()
                        .gap(px(6.))
                        .child(label_in("·", &style.invite_meta, Wrapping::NOWRAP, theme.color_text_muted))
                        .child(label_in("Couldn't load the original", &style.invite_meta, Wrapping::NOWRAP, error))
                        .child(
                            div()
                                .id("viewer-retry")
                                .relative()
                                .cursor_pointer()
                                .child(label_in("Retry", &style.invite_meta, Wrapping::NOWRAP, accent))
                                .children(probe("viewer-retry"))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    let key = this.keys(cx).0;
                                    let view = cx.entity_id();
                                    if let Some(p) = Pictures::global(cx) {
                                        p.update(cx, |p, cx| p.retry(&key, Some(view), cx));
                                    }
                                })),
                        ),
                );
            }
            Original::TooLarge => {
                // Not a failure (muted, not the error colour) and nothing to retry: the file is
                // there to save as it is.
                let (muted, accent) = (theme.color_text_muted, theme.color_accent);
                let message = SharedString::new_static(TOO_LARGE_MESSAGE);
                decibell_harness::probes::text("viewer-too-large", &message);
                let can_save = self.target().is_some_and(|t| actions::can_save(&t));
                bottom = bottom.child(
                    div()
                        .flex()
                        .flex_none()
                        .items_center()
                        .gap(px(6.))
                        .child(label_in("·", &style.invite_meta, Wrapping::NOWRAP, muted))
                        .child(div().relative().child(label_in(message, &style.invite_meta, Wrapping::NOWRAP, muted)).children(probe("viewer-too-large")))
                        .when(can_save, |d| {
                            d.child(
                                div()
                                    .id("viewer-save-original")
                                    .relative()
                                    .cursor_pointer()
                                    .on_mouse_down(MouseButton::Left, cx.listener(Self::live_press))
                                    .child(label_in("Save original", &style.invite_meta, Wrapping::NOWRAP, accent))
                                    .children(probe("viewer-save-original"))
                                    // What the Save tool does: the original file, as stored.
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        if !this.chrome_live() {
                                            return;
                                        }
                                        if let Some(t) = this.target() {
                                            actions::save(&t, decibell_attachments::AttachmentKind::Image, false, cx);
                                        }
                                    })),
                            )
                        }),
                );
            }
        }
        div().flex().min_w_0().items_center().gap_3().child(avatar).child(div().min_w_0().child(top).child(bottom)).into_any_element()
    }

    /// The message's pictures, the current one ringed in the accent (`Filmstrip`).
    fn filmstrip(&self, window: &mut Window, cx: &mut Context<Self>) -> gpui::AnyElement {
        let Some(session) = &self.session else { return div().into_any_element() };
        let theme = Ink::of(cx);
        let card_bg = Hsla { a: 0.9, ..theme.color_bg_light };
        let style = ContentStyle::get(cx, window.scale_factor());
        let mut row = div().flex().items_center().gap(px(6.)).p_1();
        let mut wants = Vec::new();
        for (i, item) in session.items.iter().enumerate() {
            let current = i == session.index;
            let thumb = item.thumb_url.as_ref().or(item.preview_url.as_ref()).unwrap_or(&item.url);
            // A picture without thumbnails thumbs its original: not one declared too large to show
            // (never fetched for viewing), whose placeholder shows instead.
            let key = (!(declared_too_large(item) && thumb == &item.url))
                .then(|| PicKey::new(source_of(thumb), Spec { width: 44., height: 44., scale: window.scale_factor(), fit: Fit::Cover, upscale: true }));
            wants.extend(key.clone().map(|key| Want { key, visible: false }));
            // An `<img>` on `bg-bg-lighter`, no blur. The thumb fades as one layer in CSS; GPUI
            // fades each primitive, so nothing is painted under a picture that is in (the
            // background would show through the faded picture).
            let ready = key.as_ref().is_some_and(|key| Pictures::global(cx).is_some_and(|p| matches!(p.read(cx).look(key), Look::Ready(_))));
            let tile = crate::tile::Tile {
                placeholder: if key.is_none() { item.placeholder.clone().unwrap_or_default() } else { SharedString::default() },
                key,
                corners: Corners::all(theme.radius_md),
                background: (!ready).then_some(theme.color_bg_lighter),
                alt: SharedString::default(),
                veil: None,
            };
            // `ring-2 ring-accent ring-offset-2 ring-offset-bg-light`: two rings outside the
            // thumb that take no room (the strip's `p-1` holds them).
            let ring = |inset: f32, color: Hsla| {
                div()
                    .absolute()
                    .top(px(-inset))
                    .left(px(-inset))
                    .right(px(-inset))
                    .bottom(px(-inset))
                    .rounded(theme.radius_md + px(inset))
                    .border_2()
                    .border_color(color)
            };
            row = row.child(
                div()
                    .id(SharedString::from(format!("viewer-strip-{i}")))
                    .relative()
                    .size_11()
                    .flex_none()
                    .when(current, |d| d.child(ring(4., theme.color_accent)).child(ring(2., theme.color_bg_light)))
                    .when(!current, |d| d.opacity(0.55).hover(|s| s.opacity(1.)))
                    .cursor_pointer()
                    .tooltip(title_tooltip(item.filename.clone()))
                    .child(div().absolute().size_full().rounded(theme.radius_md).overflow_hidden().child(tile.element()))
                    .on_click(cx.listener(move |this, _, _, cx| if this.chrome_live() { this.go(i, cx) })),
            );
        }
        if let Some(pictures) = Pictures::global(cx) {
            let owner = (cx.entity_id(), 10);
            cx.defer(move |cx| pictures.update(cx, |p, cx| p.set_wants(owner, wants, cx)));
        }
        div()
            .id("viewer-filmstrip")
            .on_mouse_down(MouseButton::Left, cx.listener(Self::live_press))
            .flex()
            .items_center()
            .gap_1()
            .p(px(6.))
            .rounded(theme.radius_lg)
            .border_1()
            .border_color(theme.color_border)
            .bg(card_bg)
            .shadow(cx.theme().shadow_float.clone())
            .child(row)
            .child(div().flex_none().px_2().child(label_in(format!("{} / {}", session.index + 1, session.items.len()), &style.viewer_numbers, Wrapping::NOWRAP, theme.color_text_muted)))
            .into_any_element()
    }

    /// Where you are in a zoomed picture; drag or click in it to move (`Minimap`).
    fn minimap(&self, view: View, nat: Size, cx: &mut Context<Self>) -> gpui::AnyElement {
        let d = shown(nat, view.rot);
        let k = (176. / d.w).min(124. / d.h);
        let (w, h) = ((d.w * k).round(), (d.h * k).round());
        let stage = self.stage_size();
        let area = self.area();
        let (dw, dh) = (d.w * view.scale, d.h * view.scale);
        let left = area.left + area.w / 2. + view.x - dw / 2.;
        let top = area.top + area.h / 2. + view.y - dh / 2.;
        let frac = [(-left / dw).max(0.), (-top / dh).max(0.), ((stage.w - left) / dw).min(1.), ((stage.h - top) / dh).min(1.)];
        let level0 = self.level_zero(cx);
        let theme = Ink::of(cx);
        let accent = theme.color_accent;
        // `rounded-sm` on the picture and on the frame of the visible part.
        let small = cx.theme().radius_sm;
        let card_bg = Hsla { a: 0.9, ..theme.color_bg_light };
        let mover = cx.listener(move |this: &mut Self, event: &MouseDownEvent, _, cx| {
            if !this.chrome_live() {
                return;
            }
            cx.stop_propagation();
            this.minimap_move(event.position, (w, h), cx);
            this.minimap_drag = Some((w, h));
        });
        div()
            .id("viewer-minimap-card")
            .on_mouse_down(MouseButton::Left, cx.listener(Self::live_press))
            .shadow(cx.theme().shadow_float.clone())
            .p(px(6.))
            .rounded(theme.radius_lg)
            .border_1()
            .border_color(theme.color_border)
            .bg(card_bg)
            .child(
                div()
                    .id("viewer-minimap")
                    .relative()
                    .w(px(w))
                    .h(px(h))
                    .cursor_grab()
                    .children(decibell_harness::probes::probe("viewer-minimap"))
                    .child(
                        canvas(
                            |_, _, _| {},
                            move |bounds, _, window, cx| {
                                cx.set_global(MinimapAt(bounds.origin));
                                if let Some(p) = &level0 {
                                    let placement = crate::pictures::decode::Placement { x: 0., y: 0., width: w, height: h, crop: (0, 0, p.placement.out.0, p.placement.out.1), out: p.placement.out };
                                    let _ = window.paint_image(placement.bounds(bounds.origin), placement.image_bounds(bounds.origin), Corners::all(small), p.image.clone(), 0, false);
                                }
                                let r = Bounds::new(bounds.origin + point(px(frac[0] * w), px(frac[1] * h)), size(px((frac[2] - frac[0]) * w), px((frac[3] - frac[1]) * h)));
                                // Everything outside the visible part dims (`0 0 0 999px rgb(0 0 0 / .45)`).
                                let dim = Hsla { h: 0., s: 0., l: 0., a: 0.45 };
                                for b in [
                                    Bounds::from_corners(bounds.origin, point(bounds.right(), r.top())),
                                    Bounds::from_corners(point(bounds.left(), r.bottom()), bounds.bottom_right()),
                                    Bounds::from_corners(point(bounds.left(), r.top()), point(r.left(), r.bottom())),
                                    Bounds::from_corners(point(r.right(), r.top()), point(bounds.right(), r.bottom())),
                                ] {
                                    window.paint_quad(gpui::fill(b, dim));
                                }
                                window.paint_quad(gpui::quad(r, Corners::all(small), gpui::transparent_black(), gpui::Edges::all(px(2.)), accent, gpui::BorderStyle::default()));
                            },
                        )
                        .size_full(),
                    )
                    .on_mouse_down(MouseButton::Left, mover),
            )
            .into_any_element()
    }

    /// A press in the minimap: that point of the picture comes to the stage's centre (`moveTo`).
    fn minimap_move(&mut self, position: Point<Pixels>, (w, h): (f32, f32), cx: &mut Context<Self>) {
        let Some(origin) = cx.try_global::<MinimapAt>().map(|m| m.0) else { return };
        let (u, v) = (f32::from(position.x - origin.x) / w.max(1.), f32::from(position.y - origin.y) / h.max(1.));
        let nat = self.natural(cx);
        let view = self.current_view(Instant::now());
        let d = shown(nat, view.rot);
        let (dw, dh) = (d.w * view.scale, d.h * view.scale);
        let (stage, area) = (self.stage_size(), self.area());
        let (l, t) = (stage.w / 2. - u * dw, stage.h / 2. - v * dh);
        let next = View { x: l + dw / 2. - (area.left + area.w / 2.), y: t + dh / 2. - (area.top + area.h / 2.), ..view };
        self.apply(next, Duration::ZERO, cx);
    }

    /// A quarter turn: the fit decode turned in the background (its border turns with it).
    fn request_turn(&mut self, level0: &Option<crate::pictures::Picture>, rot: i32, cx: &mut Context<Self>) {
        let rot = rot.rem_euclid(360);
        let Some(session) = &mut self.session else { return };
        if rot == 0 {
            session.turn_job = None;
            if let Some((_, _, old)) = session.turned.take() {
                cx.defer(move |cx| cx.drop_image(old, None));
            }
            return;
        }
        let Some(level0) = level0 else { return };
        let id = level0.image.id.0 as u64;
        if session.turned.as_ref().is_some_and(|(i, r, _)| *i == id && *r == rot) || session.turn_job.is_some() {
            return;
        }
        let image = level0.image.clone();
        let turn = cx.background_spawn(async move {
            let sz = image.size(0);
            let raw = image.as_bytes(0).map(|b| b.to_vec()).unwrap_or_default();
            let buffer: image::ImageBuffer<image::Rgba<u8>, Vec<u8>> = image::ImageBuffer::from_raw(sz.width.0 as u32, sz.height.0 as u32, raw)?;
            let turned = match rot {
                90 => image::imageops::rotate90(&buffer),
                180 => image::imageops::rotate180(&buffer),
                _ => image::imageops::rotate270(&buffer),
            };
            Some(RenderImage::new(vec![image::Frame::new(turned)]))
        });
        session.turn_job = Some(cx.spawn(async move |this, cx| {
            let turned = turn.await;
            let _ = this.update(cx, |this, cx| {
                if let Some(s) = &mut this.session {
                    s.turn_job = None;
                    if s.view.rot.rem_euclid(360) == 0 {
                        return;
                    }
                    if let Some(turned) = turned {
                        if let Some((_, _, old)) = s.turned.replace((id, rot, Arc::new(turned))) {
                            cx.defer(move |cx| cx.drop_image(old, None));
                        }
                        cx.notify();
                    }
                }
            });
        }));
    }

    /// Starts (or restarts) the detail render for `view` when zoomed past the fit decode.
    fn request_detail(&mut self, view: View, nat: Size, window: &mut Window, cx: &mut Context<Self>) {
        if self.too_large(cx) {
            // Its preview, scaled, is all there is: the original is neither fetched nor decoded.
            if let Some(session) = &mut self.session {
                session.full = None;
                session.detail_job = None;
                session.detail_wanted = None;
                if let Some(old) = session.detail.take() {
                    let old = old.image;
                    cx.defer(move |cx| cx.drop_image(old, None));
                }
            }
            return;
        }
        let Some(level0) = self.level_zero(cx) else { return };
        let scale = window.scale_factor();
        let item_url = self.item().map(|i| i.url.clone()).unwrap_or_default();
        let picture = self.picture_bounds(view, nat);
        let Some(session) = &mut self.session else { return };
        // The fit decode has `out / natural` device px per natural px; past that, detail.
        let level0_density = level0.placement.out.0 as f32 / nat.w.max(1.);
        if view.scale * scale <= level0_density * 1.05 || session.tween.is_some() {
            if view.scale * scale <= level0_density * 1.05 {
                session.full = None;
                session.detail_job = None;
                session.detail_wanted = None;
                if let Some(old) = session.detail.take() {
                    let old = old.image;
                    cx.defer(move |cx| cx.drop_image(old, None));
                }
            }
            return;
        }
        if session.detail_job.is_some() {
            session.detail_wanted = Some((view, picture));
            return;
        }
        if session.detail.as_ref().is_some_and(|d| d.rot == view.rot) && session.detail_wanted.is_none() && session.full.is_some() {
            // Up to date unless the view moved since: compare the region.
        }
        let stage = session.stage;
        let rot = view.rot;
        let full = session.full.clone().filter(|(k, _)| *k == item_url);
        let Some(pictures) = Pictures::global(cx) else { return };
        let bytes = if full.is_none() { Some(pictures.update(cx, |p, cx| p.fetch_now(&source_of(&item_url), cx))) } else { None };
        // The visible part of the picture in natural px (unrotated).
        let vis = picture.intersect(&stage);
        if vis.size.width <= px(0.) || vis.size.height <= px(0.) {
            return;
        }
        let k = nat_per_px(picture, nat, rot);
        let region = unrotate([
            f32::from(vis.left() - picture.left()) * k,
            f32::from(vis.top() - picture.top()) * k,
            f32::from(vis.size.width) * k,
            f32::from(vis.size.height) * k,
        ], nat, rot);
        let out = ((f32::from(vis.size.width) * scale).round().max(1.) as u32, (f32::from(vis.size.height) * scale).round().max(1.) as u32);
        if session.detail.as_ref().is_some_and(|d| {
            d.rot == rot && d.out == out && d.region.iter().zip(region.iter()).all(|(a, b)| (a - b).abs() < 0.5)
        }) {
            return;
        }
        let nearest = view.scale >= 3.;
        let url = item_url.clone();
        session.detail_job = Some(cx.spawn(async move |this, cx| {
            let image = match full {
                Some((_, img)) => Ok(img),
                None => match bytes.expect("fetched when not kept").await {
                    Ok(bytes) => cx
                        .background_spawn(async move { decibell_attachments::picture_limits::decode_network_image(&bytes).map(Arc::new) })
                        .await
                        .map_err(crate::pictures::DecodeError::from),
                    Err(e) => Err(crate::pictures::DecodeError::Failed(e.to_string())),
                },
            };
            let img = match image {
                Ok(img) => img,
                Err(refused) => {
                    let _ = this.update(cx, |this, cx| {
                        if let Some(s) = &mut this.session {
                            s.detail_job = None;
                        }
                        // Over the caps by its header: the pipeline remembers it, so nothing asks
                        // for it again and the header says why.
                        if refused == crate::pictures::DecodeError::TooLarge
                            && let Some(p) = Pictures::global(cx)
                        {
                            p.update(cx, |p, cx| p.refuse(&source_of(&url), cx));
                            cx.notify();
                        }
                    });
                    return;
                }
            };
            let job_img = img.clone();
            let rendered = cx.background_spawn(async move { render_detail(&job_img, region, out, rot, nearest) }).await;
            let _ = this.update(cx, |this, cx| {
                if let Some(s) = &mut this.session {
                    s.full = Some((url.clone(), img));
                    s.detail_job = None;
                    if let Some(old) = s.detail.take() {
                        let old = old.image;
                        cx.defer(move |cx| cx.drop_image(old, None));
                    }
                    s.detail = Some(Detail { image: Arc::new(rendered), out, region, rot });
                    s.detail_wanted = None;
                    cx.notify();
                }
            });
        }));
    }
}

/// Natural px per window px of the displayed picture.
fn nat_per_px(picture: Bounds<Pixels>, nat: Size, rot: i32) -> f32 {
    shown(nat, rot).w / f32::from(picture.size.width).max(0.001)
}

/// A region in displayed (rotated) natural coordinates → the file's own (unrotated) ones.
fn unrotate(r: [f32; 4], nat: Size, rot: i32) -> [f32; 4] {
    let [x, y, w, h] = r;
    match rot.rem_euclid(360) {
        90 => [y, nat.h - (x + w), h, w],
        180 => [nat.w - (x + w), nat.h - (y + h), w, h],
        270 => [nat.w - (y + h), x, h, w],
        _ => [x, y, w, h],
    }
}

/// The part `region` of `img` at `out` device px (turned by `rot`), nearest-neighbour when asked.
fn render_detail(img: &image::DynamicImage, region: [f32; 4], out: (u32, u32), rot: i32, nearest: bool) -> RenderImage {
    let (iw, ih) = (img.width(), img.height());
    let x = (region[0].max(0.) as u32).min(iw.saturating_sub(1));
    let y = (region[1].max(0.) as u32).min(ih.saturating_sub(1));
    let w = (region[2].ceil() as u32).clamp(1, iw - x);
    let h = (region[3].ceil() as u32).clamp(1, ih - y);
    let crop = img.crop_imm(x, y, w, h);
    let (ow, oh) = if rot.rem_euclid(180) == 90 { (out.1, out.0) } else { out };
    let filter = if nearest { image::imageops::FilterType::Nearest } else { image::imageops::FilterType::Triangle };
    let mut rgba = crop.resize_exact(ow.max(1), oh.max(1), filter).into_rgba8();
    rgba = match rot.rem_euclid(360) {
        90 => image::imageops::rotate90(&rgba),
        180 => image::imageops::rotate180(&rgba),
        270 => image::imageops::rotate270(&rgba),
        _ => rgba,
    };
    crate::pictures::decode::render_image(&rgba)
}

/// The viewer's screens: `image-viewer` (at fit, over the attachments channel),
/// `image-viewer-zoomed` (at actual size, with the minimap) and `image-viewer-too-large` (a
/// picture declared over the decode caps: its thumbnail and the header's line).
pub fn screens() -> Vec<decibell_harness::Screen> {
    #[cfg(feature = "fixtures")]
    return vec![
        decibell_harness::Screen { name: "image-viewer", about: "The image viewer at fit over the attachments channel", build: |window, cx| fixture_viewer(false, window, cx) },
        decibell_harness::Screen { name: "image-viewer-zoomed", about: "The image viewer zoomed to actual size, with the minimap", build: |window, cx| fixture_viewer(true, window, cx) },
        decibell_harness::Screen {
            name: "image-viewer-too-large",
            about: "The image viewer on a picture over the decode caps (the gallery's first, declared 9000 × 9000): its thumbnail scaled up, \"Too large to show at full size · Save original\"",
            build: |window, cx| fixture_viewer_with(false, Some((9000, 9000)), true, window, cx),
        },
        decibell_harness::Screen {
            name: "image-viewer-too-large-bare",
            about: "The image viewer on a picture over the decode caps that has no thumbnail: its placeholder in the picture's box, the same line",
            build: |window, cx| fixture_viewer_with(false, Some((9000, 9000)), false, window, cx),
        },
    ];
    #[cfg(not(feature = "fixtures"))]
    Vec::new()
}

#[cfg(feature = "fixtures")]
fn fixture_viewer(zoomed: bool, window: &mut Window, cx: &mut App) -> AnyView {
    fixture_viewer_with(zoomed, None, true, window, cx)
}

/// The viewer over the gallery, its first picture declaring `declared` when given (and without
/// its thumbnails unless `thumbnails`).
#[cfg(feature = "fixtures")]
fn fixture_viewer_with(zoomed: bool, declared: Option<(u32, u32)>, thumbnails: bool, window: &mut Window, cx: &mut App) -> AnyView {
    let pane: gpui::Entity<crate::screens::ContentPane> = cx.new(|cx| crate::screens::ContentPane::new(crate::fixture::ATTACHMENTS, window, cx));
    let model = Model::global(cx).clone();
    let server = ServerId::from_central(decibell_shell::fixture::DAILY_GAMING);
    // The "Two side by side" message: a gallery of two.
    let slice = model.chat.channels.read(cx).get(server, crate::fixture::ATTACHMENTS);
    if let Some(slice) = slice
        && let Some(message) = slice.read(cx).rows().iter().find(|m| m.attachments.len() == 2).cloned()
    {
        let attachment_id = message.attachments[0].id;
        let message = match declared {
            Some((width, height)) => {
                let mut attachments = message.attachments.to_vec();
                attachments[0].width = width;
                attachments[0].height = height;
                if !thumbnails {
                    attachments[0].thumbnail_size_bytes = 0;
                    attachments[0].thumbnail_sizes_mask = 0;
                }
                Arc::new(Message { attachments: attachments.into(), ..(*message).clone() })
            }
            None => message,
        };
        let list = pane.read(cx).list.entity_id();
        open_attachment(
            OpenRequest { server, message, attachment_id, bounds: Bounds::default(), cover: true, list, revealed_spoilers: Default::default() },
            cx,
        );
        if zoomed {
            shared(cx).initial_scale = Some(1.);
        }
    }
    pane.into()
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use decibell_attachments::CancellationToken;
    use gpui::TestAppContext;

    use super::*;
    use crate::pictures::Fetcher;

    /// Records every source asked for; has nothing (the asking is what the tests read).
    struct Recording(Rc<RefCell<Vec<Source>>>);

    impl Fetcher for Recording {
        fn fetch(&self, source: &Source, _: CancellationToken, _: &mut App) -> Task<Result<bytes::Bytes, SharedString>> {
            self.0.borrow_mut().push(source.clone());
            Task::ready(Err(SharedString::new_static("not here")))
        }
    }

    fn picture(id: i64, (width, height): (u32, u32)) -> ViewerImage {
        let server = ServerId::from_central(7);
        ViewerImage {
            key: attachment_key(server, id),
            url: att_url(server, id, 0),
            preview_url: Some(att_url(server, id, 1280)),
            thumb_url: Some(att_url(server, id, 320)),
            placeholder: None,
            filename: "photo.png".into(),
            width,
            height,
            size_bytes: Some(1000),
            mime: Some("image/png".into()),
            server: Some(server),
            attachment_id: Some(id),
            channel: None,
            sender_uid: None,
            sender: None,
            timestamp: None,
            page_url: None,
        }
    }

    /// What the viewer asks the pipeline to fetch for a session on `items` at `index`.
    fn fetched_for(items: Vec<ViewerImage>, index: usize, cx: &mut TestAppContext) -> Vec<Source> {
        let asked: Rc<RefCell<Vec<Source>>> = Rc::default();
        cx.update(|cx| Pictures::install(Rc::new(Recording(asked.clone())), cx));
        let viewer = cx.update(|cx| cx.new(ImageViewer::new));
        viewer.update(cx, |v, cx| {
            v.session = Some(Session::new(items, index, None, None, Phase::Open));
            v.want(cx);
        });
        cx.run_until_parked();
        let mut asked = asked.borrow().clone();
        asked.sort();
        asked
    }

    fn original(id: i64) -> Source {
        source_of(&att_url(ServerId::from_central(7), id, 0))
    }

    fn preview(id: i64) -> Source {
        source_of(&att_url(ServerId::from_central(7), id, 1280))
    }

    /// Owner decision a14: an original whose message declares a size over the caps isn't fetched
    /// for viewing (neither the one shown nor a neighbour's ahead of a step); its preview is.
    #[gpui::test]
    fn an_original_declared_too_large_is_not_fetched(cx: &mut TestAppContext) {
        let asked = fetched_for(vec![picture(1, (9000, 9000)), picture(2, (40_000, 100)), picture(3, (12_000, 9_000))], 1, cx);
        assert_eq!(asked, vec![preview(2)], "asked for {asked:?}");
    }

    /// The control: within the caps (the largest picture they hold, an unknown size), the original
    /// of the one shown and its neighbours' are asked for, as before.
    #[gpui::test]
    fn an_original_within_the_caps_is_fetched(cx: &mut TestAppContext) {
        let asked = fetched_for(vec![picture(1, (8192, 8192)), picture(2, (4000, 3000)), picture(3, (0, 0))], 1, cx);
        assert_eq!(asked, vec![original(1), original(2), preview(2), original(3)], "asked for {asked:?}");
    }

    #[test]
    fn only_an_attachment_declares_its_size() {
        assert!(declared_too_large(&picture(1, (9000, 9000))));
        assert!(!declared_too_large(&picture(1, (8000, 6000))));
        // A link picture's size is the page's word: its original is asked for, its header decides.
        let link = ViewerImage { attachment_id: None, server: None, url: "https://example.invalid/a.png".into(), ..picture(1, (9000, 9000)) };
        assert!(!declared_too_large(&link));
    }

    #[test]
    fn flight_viewport_clip_masks_partially_scrolled_thumbnails() {
        let stage = Bounds::new(point(px(0.), px(36.)), size(px(1280.), px(764.)));
        let canvas_clip = Bounds::new(point(px(300.), px(120.)), size(px(740.), px(600.)));

        // Thumbnail fully inside the canvas area: no extra clipping on any edge.
        let inside_thumb = Bounds::new(point(px(360.), px(260.)), size(px(320.), px(200.)));
        let tall_pic = Bounds::new(point(px(400.), px(72.)), size(px(480.), px(680.)));
        assert_eq!(flight_viewport_clip(stage, tall_pic, inside_thumb, canvas_clip, 0.5), stage);

        // Thumbnail scrolled partially above the channel header + landscape picture below header:
        // top clip locks immediately to canvas_clip.top() from t = 0.
        let top_clipped_thumb = Bounds::new(point(px(360.), px(60.)), size(px(320.), px(200.)));
        let wide_pic = Bounds::new(point(px(240.), px(180.)), size(px(800.), px(450.)));
        let clip_start = flight_viewport_clip(stage, wide_pic, top_clipped_thumb, canvas_clip, 0.0);
        assert_eq!(clip_start.top(), px(120.));
        assert_eq!(clip_start.bottom(), stage.bottom());

        // Tall portrait picture whose top (72) starts above the header (120): starts at 72 at t = 0
        // (no jump) and reaches canvas_clip.top() (120) by t = 0.4 while the backdrop is still dark.
        let clip_t0 = flight_viewport_clip(stage, tall_pic, top_clipped_thumb, canvas_clip, 0.0);
        assert_eq!(clip_t0.top(), px(72.));
        let clip_t20 = flight_viewport_clip(stage, tall_pic, top_clipped_thumb, canvas_clip, 0.2);
        assert_eq!(clip_t20.top(), px(96.));
        let clip_t40 = flight_viewport_clip(stage, tall_pic, top_clipped_thumb, canvas_clip, 0.4);
        assert_eq!(clip_t40.top(), px(120.));

        // Thumbnail scrolled partially below the composer (bottom = 760 > 720): bottom clip locks to 720.
        let bottom_clipped_thumb = Bounds::new(point(px(360.), px(580.)), size(px(320.), px(180.)));
        let clip_bottom = flight_viewport_clip(stage, wide_pic, bottom_clipped_thumb, canvas_clip, 0.0);
        assert_eq!(clip_bottom.bottom(), px(720.));
        assert_eq!(clip_bottom.top(), stage.top());

        // Thumbnail completely scrolled above the header has no visible area inside canvas_clip.
        let offscreen_thumb = Bounds::new(point(px(360.), px(10.)), size(px(320.), px(100.)));
        assert!(!has_area(offscreen_thumb.intersect(&canvas_clip)));
    }
}
