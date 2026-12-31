//! The Go Live dialog (`GoLiveDialog`): a single GPUI Pure Black modal with two views.
//!
//! - **Launch** (default):
//!   - On Windows (`sources::supported()`), shows the Screens / Windows thumbnail grid; clicking
//!     any tile starts streaming that source immediately. A compact footer strip shows the active
//!     saved setup, a quick Sound toggle, and a `Settings` button.
//!   - On Linux / macOS (desktop portal picker), shows a compact prompt with the active saved
//!     setup + `Settings` button, a quick Sound toggle, `Cancel`, and `Go Live` (also `Enter`).
//! - **Stream settings** (in-modal sub-view):
//!   - Quality presets (`Smooth`, `Sharp`, `Slides`, `Data saver`), Options (`Share sound` with
//!     the `All apps` / `Only these` app picker, `Show my cursor`), and collapsible `Advanced`
//!     (resolution, frame rate, video bitrate, codec with encoder/compatibility notes, sound
//!     bitrate). Every change persists immediately to `config.json`.

use std::cell::Cell;
use std::collections::HashSet;
use std::hash::{Hash as _, Hasher as _};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use decibell_common::Watch;
use decibell_model::live::voice::VideoCodec;
use decibell_model::live::voice::go_live::{
    STREAM_PRESETS, StreamAudioMode, StreamPreset, StreamQuality, StreamResolution, StreamSettings, format_bitrate,
    step_bitrate,
};
use decibell_model::live::voice::streams::OwnStreamPhase;
use decibell_model::{Model, actions};
use decibell_ui::{
    ActiveTheme as _, CloseRequest, FontRole, Icon, IconName, Label, Modal, SectionLabel, Segment, SegmentedControl,
    Slider, Spinner, Switch, hsla, motion, title_tooltip,
};
use gpui::{
    AnyElement, App, ClickEvent, Context, Entity, ImageSource, IntoElement, ObjectFit, Render, RenderImage,
    SharedString, Subscription, Task, Window, canvas, div, img, prelude::*, px,
};

use crate::codecs::Encoders;
use crate::sources::{self, ListedSource, SourceKind};
use crate::state::{GoLiveMode, VoiceUi};

const BITRATE_MIN: f32 = 1000.;
const BITRATE_MAX: f32 = 30000.;
/// Shown under Advanced's frame rate when Source at 120 fps plans a 4K-capable hardware encoder.
pub(crate) const FPS_NOTE: &str = "On a 4K screen, this computer may not keep up with 120 fps: viewers would see fewer frames.";
/// The picker re-lists apps this often while it is on screen (apps start and stop playing).
pub const APPS_POLL: Duration = Duration::from_millis(2000);
/// The source grid lists again this often while the dialog is open (`REFRESH_MS`).
pub const SOURCES_POLL: Duration = Duration::from_millis(5000);
/// Fast-start, velvety deceleration curve for dialog morphs and drawer reveals.
const SHEET_EASE: motion::CubicBezier = motion::CubicBezier::new(0.22, 1.0, 0.36, 1.0);
const VIEW_ENTER: motion::Transition = motion::Transition::new(220, SHEET_EASE);
const CARD_WIDTH: motion::Transition = motion::Transition::new(240, SHEET_EASE);
const GRID_HEIGHT: motion::Transition = motion::Transition::new(240, SHEET_EASE);
const TAB_ENTER: motion::Transition = motion::Transition::new(190, SHEET_EASE);
const ADV_DRAWER: motion::Transition = motion::Transition::new(260, SHEET_EASE);
const SOUND_REVEAL: motion::Transition = motion::Transition::new(240, SHEET_EASE);
const APPS_REVEAL: motion::Transition = motion::Transition::new(220, SHEET_EASE);

/// Maps a `0..1` transition onto a sub-window `[start, end]` for subtle staggered entrances.
fn stagger(t: f32, start: f32, end: f32) -> f32 {
    if end <= start {
        return 1.;
    }
    ((t - start) / (end - start)).clamp(0., 1.)
}

/// Non-interactive observer that records the rendered card height for smooth Launch → Settings unfurls.
fn record_height(slot: Rc<Cell<f32>>) -> impl IntoElement {
    canvas(
        move |bounds, _, _| {
            slot.set(f32::from(bounds.size.height));
        },
        |_, _, _, _| {},
    )
    .absolute()
    .top_0()
    .left_0()
    .size_full()
}

/// Non-interactive observer that records the natural height of the source grid content tagged with
/// its `(count, loaded, is_error)` signature so tab resizes know exact pixel targets.
fn record_source_grid_height(
    slot: Rc<Cell<(usize, bool, bool, f32)>>,
    count: usize,
    loaded: bool,
    is_error: bool,
) -> impl IntoElement {
    canvas(
        move |bounds, _, _| {
            slot.set((count, loaded, is_error, f32::from(bounds.size.height)));
        },
        |_, _, _, _| {},
    )
    .absolute()
    .top_0()
    .left_0()
    .size_full()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GoLiveView {
    Launch,
    Settings,
}

/// A screen or window in the grid.
struct GridSource {
    id: SharedString,
    name: SharedString,
    kind: SourceKind,
    still: Option<Arc<RenderImage>>,
    /// A hash of the still's pixels: a listing that brings the same picture changes nothing.
    still_hash: u64,
    icon: Option<Arc<RenderImage>>,
    /// Raw 32×32 icon pixels so clicking a window can hand an independent `RenderImage`
    /// to `OwnStream` (decoupled from this dialog's `drop_image` lifecycle).
    icon_raw: Option<(u32, u32, Vec<u8>)>,
    /// The icon was asked for once (a window without one is not asked every five seconds).
    icon_asked: bool,
}

fn pixels_hash(bitmap: &sources::Bitmap) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    (bitmap.width, bitmap.height).hash(&mut hasher);
    bitmap.bgra.hash(&mut hasher);
    hasher.finish()
}

/// A listed bitmap as an image GPUI draws. `None` for one whose size and bytes disagree.
fn render_image(bitmap: sources::Bitmap) -> Option<Arc<RenderImage>> {
    let buffer = image::RgbaImage::from_raw(bitmap.width, bitmap.height, bitmap.bgra)?;
    Some(Arc::new(RenderImage::new(smallvec::SmallVec::from_elem(image::Frame::new(buffer), 1))))
}

pub struct GoLiveDialog {
    ui: Entity<VoiceUi>,
    open: bool,
    /// Keeps the card mounted briefly while `Modal` plays its close/shrink animation.
    closing: bool,
    close_timer: Option<Task<()>>,
    view: GoLiveView,
    advanced: bool,
    /// The attempt this dialog started (closes when it goes live).
    started: bool,
    /// True after picking a tile in `GoLiveMode::SwitchSource` (closes when swap finishes).
    switching: bool,
    /// Source id currently being switched to (shows spinner on that tile).
    switching_id: Option<SharedString>,
    /// Bumped on every fresh open so width/drawer transitions begin settled.
    open_gen: u64,
    /// Bumped on each Launch ↔ Settings navigation to trigger a directional entrance.
    view_gen: u64,
    /// `+1.0` pushing into Settings, `-1.0` popping back to Launch, `0.0` initial open.
    view_dir: f32,
    /// Last painted outer card height (pixels).
    last_card_h: Rc<Cell<f32>>,
    /// Card height captured when entering Settings, to smoothly unfurl Launch → Settings.
    morph_from_h: f32,
    /// Last painted height of the Share sound picker body, for pixel-exact accordion reveal.
    sound_picker_h: Rc<Cell<f32>>,
    /// Last painted height of the stream-audio apps list, for pixel-exact list reveal.
    apps_list_h: Rc<Cell<f32>>,
    /// Unclipped natural heights of Settings header/footer/left/advanced panes for exact unfurl.
    settings_header_h: Rc<Cell<f32>>,
    settings_footer_h: Rc<Cell<f32>>,
    settings_left_h: Rc<Cell<f32>>,
    settings_adv_h: Rc<Cell<f32>>,
    apps_timer: Option<Task<()>>,
    /// The source grid (Windows): which tab shows, what was listed last, and the task that
    /// lists while the dialog is open.
    source_tab: SourceKind,
    /// Bumped on each Screens ↔ Windows switch for a directional grid settle.
    tab_gen: u64,
    /// `+1.0` Screens → Windows, `-1.0` Windows → Screens, `0.0` initial/settled.
    tab_dir: f32,
    /// Last painted natural height of the source grid per tab (`[Screen, Window]`),
    /// tagged with `(count, loaded, is_error, height)`.
    sources_content_h: [Rc<Cell<(usize, bool, bool, f32)>>; 2],
    sources: Vec<GridSource>,
    sources_loaded: bool,
    sources_error: Option<SharedString>,
    sources_task: Option<Task<()>>,
    _fit: Subscription,
    _watch: Watch,
}

impl GoLiveDialog {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let model = Model::global(cx).clone();
        let ui = VoiceUi::global(cx);
        let encoders = Encoders::global(cx);
        let mut watch = Watch::new();
        watch
            .store_if(&ui, cx, |this: &mut Self, ui, _| this.open != ui.go_live || this.open)
            .store(&model.live.voice.own_stream, cx)
            .store_if(&model.settings, cx, |this: &mut Self, _, _| this.open)
            .store_if(&model.live.voice.codecs, cx, |this: &mut Self, _, _| this.open)
            .store_if(&model.live.voice.stream_audio_apps, cx, |this: &mut Self, _, _| this.open)
            .store_if(&encoders, cx, |this: &mut Self, _, _| this.open)
            .store_if(&model.live.voice.session, cx, |this: &mut Self, _, _| this.open);
        let fit = cx.observe(&encoders, |this, _, cx| {
            if this.open {
                fit_to_encoders(cx);
            }
        });
        Self {
            ui,
            open: false,
            closing: false,
            close_timer: None,
            view: GoLiveView::Launch,
            advanced: false,
            started: false,
            switching: false,
            switching_id: None,
            open_gen: 0,
            view_gen: 0,
            view_dir: 0.,
            last_card_h: Rc::new(Cell::new(0.)),
            morph_from_h: 0.,
            sound_picker_h: Rc::new(Cell::new(0.)),
            apps_list_h: Rc::new(Cell::new(0.)),
            settings_header_h: Rc::new(Cell::new(0.)),
            settings_footer_h: Rc::new(Cell::new(0.)),
            settings_left_h: Rc::new(Cell::new(0.)),
            settings_adv_h: Rc::new(Cell::new(0.)),
            apps_timer: None,
            source_tab: SourceKind::Screen,
            tab_gen: 0,
            tab_dir: 0.,
            sources_content_h: [
                Rc::new(Cell::new((0, false, false, 0.))),
                Rc::new(Cell::new((0, false, false, 0.))),
            ],
            sources: Vec::new(),
            sources_loaded: false,
            sources_error: None,
            sources_task: None,
            _fit: fit,
            _watch: watch,
        }
    }

    /// Lists the sources now and every [`SOURCES_POLL`] while `on` (the dialog is open on a
    /// platform with the grid). While `keep_stills` is true (closing animation), polling stops
    /// immediately while existing thumbnails remain visible until the close finishes.
    fn keep_sources_fresh(&mut self, on: bool, keep_stills: bool, cx: &mut Context<Self>) {
        let on = on && sources::supported();
        if !on {
            self.sources_task = None;
            if !keep_stills {
                for source in std::mem::take(&mut self.sources) {
                    for image in [source.still, source.icon].into_iter().flatten() {
                        cx.drop_image(image, None);
                    }
                }
                self.sources_loaded = false;
                self.sources_error = None;
            }
            return;
        }
        if self.sources_task.is_some() {
            return;
        }
        self.sources_task = Some(cx.spawn(async |this, cx| {
            loop {
                let Ok((tab, asked)) = this.update(cx, |this, _| {
                    let asked: HashSet<String> =
                        this.sources.iter().filter(|s| s.icon_asked).map(|s| s.id.to_string()).collect();
                    (this.source_tab, asked)
                }) else {
                    break;
                };
                let listed = cx
                    .background_spawn(async move { sources::list(tab, &|id| !asked.contains(id)) })
                    .await;
                if this.update(cx, |this, cx| this.sources_listed(listed, cx)).is_err() {
                    break;
                }
                cx.background_executor().timer(SOURCES_POLL).await;
            }
        }));
    }

    /// A listing arrived: update the grid, keeping unchanged stills/icons and releasing dropped ones.
    fn sources_listed(&mut self, listed: Result<Vec<ListedSource>, String>, cx: &mut Context<Self>) {
        let listed = match listed {
            Ok(listed) => listed,
            Err(error) => {
                log::warn!("go live: listing what can be shared failed: {error}");
                let error = Some(SharedString::from(error));
                if self.sources_error != error || !self.sources_loaded {
                    self.sources_error = error;
                    self.sources_loaded = true;
                    cx.notify();
                }
                return;
            }
        };
        let mut changed = !self.sources_loaded || self.sources_error.is_some();
        self.sources_loaded = true;
        self.sources_error = None;
        let mut old = std::mem::take(&mut self.sources);
        let mut dropped: Vec<Arc<RenderImage>> = Vec::new();
        for (position, source) in listed.into_iter().enumerate() {
            let previous = old.iter().position(|o| o.id.as_ref() == source.id).map(|index| old.swap_remove(index));
            changed |= previous.is_none();
            let mut entry = previous.unwrap_or_else(|| GridSource {
                id: source.id.clone().into(),
                name: source.name.clone().into(),
                kind: source.kind,
                still: None,
                still_hash: 0,
                icon: None,
                icon_raw: None,
                icon_asked: false,
            });
            if entry.name.as_ref() != source.name {
                entry.name = source.name.into();
                changed = true;
            }
            if let Some(still) = source.thumbnail {
                let hash = pixels_hash(&still);
                if entry.still.is_none() || entry.still_hash != hash {
                    dropped.extend(entry.still.take());
                    entry.still = render_image(still);
                    entry.still_hash = hash;
                    changed = true;
                }
            }
            if source.kind == SourceKind::Window && !entry.icon_asked {
                entry.icon_asked = true;
                if let Some(icon_bmp) = source.icon {
                    let raw = (icon_bmp.width, icon_bmp.height, icon_bmp.bgra.clone());
                    if let Some(icon) = render_image(icon_bmp) {
                        entry.icon = Some(icon);
                        entry.icon_raw = Some(raw);
                        changed = true;
                    }
                }
            }
            self.sources.push(entry);
            changed |= self.sources.len() - 1 != position;
        }
        changed |= !old.is_empty();
        for gone in old {
            dropped.extend(gone.still);
            dropped.extend(gone.icon);
        }
        for image in dropped {
            cx.drop_image(image, None);
        }
        if changed {
            cx.notify();
        }
    }

    fn show_source_tab(&mut self, tab: SourceKind, cx: &mut Context<Self>) {
        if self.source_tab != tab {
            self.tab_dir = if tab == SourceKind::Window { 1. } else { -1. };
            self.tab_gen = self.tab_gen.wrapping_add(1);
            self.source_tab = tab;
            self.sources_task = None;
            self.keep_sources_fresh(true, false, cx);
            cx.notify();
        }
    }

    fn open_settings(&mut self, cx: &mut Context<Self>) {
        self.view = GoLiveView::Settings;
        self.view_gen = self.view_gen.wrapping_add(1);
        self.view_dir = 1.;
        self.morph_from_h = self.last_card_h.get();
        cx.notify();
    }

    fn back_to_launch(&mut self, cx: &mut Context<Self>) {
        self.view = GoLiveView::Launch;
        self.view_gen = self.view_gen.wrapping_add(1);
        self.view_dir = -1.;
        self.tab_dir = 0.;
        self.morph_from_h = 0.;
        cx.notify();
    }

    fn start_stream(&mut self, cx: &mut Context<Self>) {
        self.started = true;
        actions::voice::go_live(cx);
    }

    fn pick_source(
        &mut self,
        id: String,
        display_name: SharedString,
        is_window: bool,
        icon_raw: Option<(u32, u32, Vec<u8>)>,
        cx: &mut Context<Self>,
    ) {
        let own_icon = icon_raw.and_then(|(width, height, bgra)| render_image(sources::Bitmap { width, height, bgra }));
        let app_name = is_window.then(|| display_name.to_string());
        if self.ui.read(cx).go_live_mode == GoLiveMode::SwitchSource {
            self.switching = true;
            self.switching_id = Some(SharedString::from(id.clone()));
            actions::voice::switch_stream_source(Some(id), Some(display_name), app_name, is_window, own_icon, cx);
            cx.notify();
            return;
        }
        let model = Model::global(cx).clone();
        model.live.voice.own_stream.update(cx, |own, cx| {
            own.set_source(Some(id), cx);
            own.set_source_app(app_name, cx);
            own.set_source_display(Some(display_name), is_window, own_icon, cx);
        });
        self.start_stream(cx);
    }

    fn close(&mut self, cx: &mut Context<Self>) {
        self.ui.update(cx, |u, cx| u.close_go_live(cx));
    }

    /// Re-list the stream-audio apps now and every [`APPS_POLL`] while the settings picker shows.
    fn keep_apps_fresh(&mut self, on: bool, cx: &mut Context<Self>) {
        if on == self.apps_timer.is_some() {
            return;
        }
        self.apps_timer = on.then(|| {
            cx.spawn(async |this, cx| {
                loop {
                    let alive = this.update(cx, |_, cx| refresh_apps(cx)).is_ok();
                    if !alive {
                        break;
                    }
                    cx.background_executor().timer(APPS_POLL).await;
                }
            })
        });
    }
}

/// `streamAudioAppsStore.refresh(sourceId)`.
pub fn refresh_apps(cx: &mut App) {
    let model = Model::global(cx).clone();
    let source = model.live.voice.own_stream.read(cx).source_id.clone();
    model.live.voice.stream_audio_apps.update(cx, |a, cx| a.refresh(source, cx));
}

fn settings(cx: &App) -> StreamSettings {
    StreamSettings::of(Model::global(cx).settings.read(cx).get())
}

/// Fit saved Go Live settings to what this machine's probed encoders can actually run:
/// - If `chroma_444` is saved on a GPU without hardware HEVC 4:4:4, drop back to 4:2:0
///   (or to the best encodable preset if the machine is software-only).
/// - On a software-only machine, settings past its CPU ceiling become the encodable preset
///   with the most pixels a second.
fn fit_to_encoders(cx: &mut App) {
    let entity = Encoders::global(cx);
    enum Action {
        None,
        ClearChroma444,
        ApplyPreset(&'static StreamPreset),
    }
    let action = {
        let encoders = entity.read(cx);
        if !encoders.loaded {
            return;
        }
        let s = settings(cx);
        let needs_sw_clamp = encoders.software_only() && !encoders.can_encode(s.resolution, s.fps);
        let needs_444_clear = s.chroma_444 && !encoders.supports_chroma_444();
        if needs_sw_clamp {
            best_encodable_preset(|p| encoders.can_encode_preset(p))
                .map(Action::ApplyPreset)
                .unwrap_or(if needs_444_clear { Action::ClearChroma444 } else { Action::None })
        } else if needs_444_clear {
            if s.preset().is_some_and(|p| p.chroma_444) {
                Action::ApplyPreset(&STREAM_PRESETS[1]) // Sharp (Full res · 30 fps · 4:2:0)
            } else {
                Action::ClearChroma444
            }
        } else {
            Action::None
        }
    };
    match action {
        Action::None => {}
        Action::ClearChroma444 => {
            log::info!("go live: hardware HEVC 4:4:4 unavailable here; clearing 4:4:4 mode");
            actions::voice::update_stream_settings(|st| st.chroma_444 = false, cx);
        }
        Action::ApplyPreset(preset) => {
            log::info!("go live: {} fits this machine's encoder: chosen", preset.label);
            actions::voice::update_stream_settings(|st| st.apply_preset(preset), cx);
        }
    }
}

/// The encodable preset with the most pixels a second ("Source" judged at 1440p).
fn best_encodable_preset(can_encode: impl Fn(&StreamPreset) -> bool) -> Option<&'static StreamPreset> {
    STREAM_PRESETS.iter().filter(|p| can_encode(p)).max_by_key(|p| {
        let (w, h) = match p.resolution.request_size() {
            (0, 0) => (2560, 1440),
            size => size,
        };
        w as u64 * h as u64 * p.fps as u64
    })
}

/// The preset the settings match.
fn active_preset(s: &StreamSettings) -> Option<&'static StreamPreset> {
    s.preset()
}

fn quality_summary(s: &StreamSettings) -> String {
    match active_preset(s) {
        Some(p) => format!("{} · {}", p.label, p.spec),
        None if s.chroma_444 => format!("Custom · {} · {} fps · 4:4:4", s.resolution.label(), s.fps),
        None => format!("Custom · {} · {} fps", s.resolution.label(), s.fps),
    }
}

fn audio_short(s: &StreamSettings, sound_available: bool) -> String {
    if !sound_available || !s.share_audio {
        return "Sound off".into();
    }
    match s.audio_mode {
        StreamAudioMode::All => "All apps".into(),
        StreamAudioMode::Selected => {
            let n = s.audio_apps.len();
            if n == 0 {
                "Only selected".into()
            } else if n == 1 {
                "1 app".into()
            } else {
                format!("{n} apps")
            }
        }
    }
}

impl Render for GoLiveDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        crate::trace("GoLiveDialog");
        let open = self.ui.read(cx).go_live;
        if open && !self.open {
            self.closing = false;
            self.close_timer = None;
            let forced = self.ui.read(cx).advanced_on_open;
            self.view = if forced == Some(true) { GoLiveView::Settings } else { GoLiveView::Launch };
            self.advanced = forced.unwrap_or_else(|| settings(cx).advanced_open);
            self.started = false;
            self.switching = false;
            self.switching_id = None;
            self.open_gen = self.open_gen.wrapping_add(1);
            self.view_gen = 0;
            self.view_dir = 0.;
            self.tab_gen = 0;
            self.tab_dir = 0.;
            self.morph_from_h = 0.;
            cx.defer(fit_to_encoders);
        } else if !open && self.open {
            if cx.reduce_motion() {
                self.closing = false;
                self.close_timer = None;
            } else {
                self.closing = true;
                self.close_timer = Some(cx.spawn(async move |this, cx| {
                    cx.background_executor().timer(Duration::from_millis(180)).await;
                    let _ = this.update(cx, |this, cx| {
                        this.close_timer = None;
                        if !this.open {
                            this.closing = false;
                            this.keep_sources_fresh(false, false, cx);
                            cx.notify();
                        }
                    });
                }));
            }
        }
        self.open = open;
        decibell_shell::probes::flag("go-live-open", open);
        let model = Model::global(cx).clone();
        let (phase, reconfiguring, error) = {
            let own = model.live.voice.own_stream.read(cx);
            (own.phase.clone(), own.reconfiguring, own.error.clone())
        };
        let switch_mode = self.ui.read(cx).go_live_mode == GoLiveMode::SwitchSource;
        if open && self.started && matches!(phase, OwnStreamPhase::Live(_)) {
            self.started = false;
            let ui = self.ui.clone();
            cx.defer(move |cx| ui.update(cx, |u, cx| u.close_go_live(cx)));
        }
        if open && switch_mode && !matches!(phase, OwnStreamPhase::Live(_)) {
            self.switching = false;
            self.switching_id = None;
            let ui = self.ui.clone();
            cx.defer(move |cx| ui.update(cx, |u, cx| u.close_go_live(cx)));
        } else if open && self.switching && !reconfiguring {
            self.switching = false;
            self.switching_id = None;
            if error.is_none() {
                let ui = self.ui.clone();
                cx.defer(move |cx| ui.update(cx, |u, cx| u.close_go_live(cx)));
            }
        }
        let s = settings(cx);
        let sound_available = actions::voice::can_pick_stream_audio_apps();
        let share_audio = sound_available && s.share_audio;
        let split = sources::supported();
        let starting = phase == OwnStreamPhase::Starting || (switch_mode && reconfiguring);
        self.keep_apps_fresh(open && sound_available, cx);
        self.keep_sources_fresh(open, self.closing, cx);

        let mut modal = Modal::new("go-live", open)
            .padding(24., 24.)
            .on_close(cx.listener(|this, req: &CloseRequest, _, cx| {
                if *req == CloseRequest::Escape && this.view == GoLiveView::Settings {
                    this.back_to_launch(cx);
                } else {
                    this.close(cx);
                }
            }));
        if open && !split && !starting && self.view == GoLiveView::Launch {
            let entity = cx.entity();
            modal = modal.on_enter(move |_, cx| {
                entity.update(cx, |this, cx| this.start_stream(cx));
            });
        }
        if !open && !self.closing {
            return modal.into_any_element();
        }

        let visible = decibell_ui::visible_window_bounds(window, cx);
        let max_h = visible.size.height - px(48.);
        let avail_w = (f32::from(visible.size.width) - 48.).max(320.);
        let pane_w = (avail_w / 2.).min(440.);
        let left_collapsed_w = 440.0_f32.min(avail_w);

        let adv_open = self.view == GoLiveView::Settings && self.advanced;
        let adv_t = motion::transition_flag(
            window,
            cx,
            SharedString::from(format!("go-live-adv-{}", self.open_gen)),
            adv_open,
            ADV_DRAWER,
        );
        let left_w = left_collapsed_w + (pane_w - left_collapsed_w) * adv_t;
        let target_base_w = match self.view {
            GoLiveView::Launch if split => 640.0_f32.min(avail_w),
            GoLiveView::Launch => 404.0_f32.min(avail_w),
            GoLiveView::Settings => left_w,
        };
        let base_w = motion::transition(
            window,
            cx,
            SharedString::from(format!("go-live-w-{}", self.open_gen)),
            target_base_w,
            CARD_WIDTH,
        );
        let card_w = (base_w + pane_w * adv_t).min(avail_w);
        let view_t = if self.view_dir == 0. {
            1.
        } else {
            motion::transition_from(
                window,
                cx,
                SharedString::from(format!("go-live-view-{}-{}", self.open_gen, self.view_gen)),
                0.,
                1.,
                VIEW_ENTER,
            )
        };

        let card = match self.view {
            GoLiveView::Launch if split => self.render_windows_launch(
                &s,
                sound_available,
                share_audio,
                starting,
                error,
                card_w,
                target_base_w,
                max_h,
                view_t,
                window,
                cx,
            ),
            GoLiveView::Launch => {
                self.render_portal_launch(&s, sound_available, share_audio, starting, error, card_w, max_h, view_t, cx)
            }
            GoLiveView::Settings => self.render_settings_view(
                &s,
                split,
                sound_available,
                share_audio,
                starting,
                error,
                card_w,
                pane_w,
                max_h,
                view_t,
                adv_t,
                window,
                cx,
            ),
        };

        modal
            .child(div().flex().w_full().items_center().justify_center().child(card))
            .into_any_element()
    }
}

impl GoLiveDialog {
    /// Windows launch view: recessed source grid where clicking any tile starts streaming at once.
    #[allow(clippy::too_many_arguments)]
    fn render_windows_launch(
        &self,
        s: &StreamSettings,
        sound_available: bool,
        share_audio: bool,
        starting: bool,
        error: Option<SharedString>,
        card_w: f32,
        target_launch_w: f32,
        max_h: gpui::Pixels,
        view_t: f32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let close_click = cx.listener(|this, _: &ClickEvent, _, cx| this.close(cx));
        let open_settings = cx.listener(|this, _: &ClickEvent, _, cx| this.open_settings(cx));
        let mut to_tab = [SourceKind::Screen, SourceKind::Window]
            .map(|kind| Some(cx.listener(move |this, _: &ClickEvent, _, cx| this.show_source_tab(kind, cx))));

        let theme = cx.theme();
        let tab = self.source_tab;
        let count = |kind: SourceKind| self.sources.iter().filter(|src| src.kind == kind).count();
        let mut tab_button = |kind: SourceKind, label: &'static str, icon: IconName| {
            let click = to_tab[kind as usize].take();
            let active = tab == kind;
            let color = if active { theme.color_accent_bright } else { theme.color_text_muted };
            div()
                .id(label)
                .group(label)
                .flex()
                .items_center()
                .gap_1p5()
                .rounded(theme.radius_sm)
                .px_2p5()
                .py_1()
                .when(active, |this| this.bg(theme.color_accent_mid))
                .when(!active, |this| this.cursor_pointer())
                .when_some(click, |this, click| this.on_click(click))
                .relative()
                .children(decibell_shell::probes::probe(format!("source-tab:{label}")))
                .child(Icon::new(icon).size(px(13.)).color(color).when(!active, |ic| ic.group_hover(label, theme.color_text_secondary)))
                .child(Label::new(label).size(11.5).weight(600.).color(color))
                .when(self.sources_loaded, |this| {
                    this.child(
                        div().opacity(0.65).child(
                            Label::new(SharedString::from(count(kind).to_string()))
                                .font(FontRole::Meta)
                                .size(11.5)
                                .weight(500.)
                                .color(color),
                        ),
                    )
                })
        };
        let tabs = div()
            .flex()
            .flex_none()
            .rounded(theme.radius_md)
            .border_1()
            .border_color(theme.color_border_divider)
            .bg(theme.color_bg_darkest)
            .p(px(2.))
            .gap(px(2.))
            .child(tab_button(SourceKind::Screen, "Screens", IconName::SettingsMonitor))
            .child(tab_button(SourceKind::Window, "Windows", IconName::SettingsAppWindow));

        let switch_mode = self.ui.read(cx).go_live_mode == GoLiveMode::SwitchSource;
        let header = div()
            .flex()
            .flex_none()
            .h(px(52.))
            .items_center()
            .justify_between()
            .gap_3()
            .border_b_1()
            .border_color(theme.color_border_divider)
            .px_4()
            .child(
                div()
                    .flex()
                    .min_w_0()
                    .flex_1()
                    .items_baseline()
                    .gap_2p5()
                    .child(
                        Label::new(if switch_mode { "Change stream source" } else { "Go live" })
                            .font(FontRole::Display)
                            .size(15.)
                            .weight(600.)
                            .tracking(theme.palette.tracking_title)
                            .color(theme.color_text_bright),
                    )
                    .children((!switch_mode).then(|| destination_inline(cx)).flatten()),
            )
            .child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap_2()
                    .child(tabs)
                    .child(close_button(close_click, cx)),
            );

        let launch_max_h = f32::from(max_h.min(px(620.)));
        let footer_h = {
            let h = self.settings_footer_h.get();
            if h > 1. { h } else { 52. }
        };
        let max_body_h = (launch_max_h - 52. - footer_h - 2.).max(120.);
        let width_settled = (card_w - target_launch_w).abs() < 1.;
        let shown_count = count(tab);
        let is_error = self.sources_error.is_some();
        let cached = self.sources_content_h[tab as usize].get();
        let natural_body_h = if cached.0 == shown_count
            && cached.1 == self.sources_loaded
            && cached.2 == is_error
            && cached.3 > 1.
        {
            cached.3
        } else {
            self.estimate_source_grid_h(target_launch_w, shown_count)
        };
        let target_body_h = natural_body_h.min(max_body_h);
        let grid_h = motion::transition(
            window,
            cx,
            SharedString::from(format!("go-live-grid-h-{}", self.open_gen)),
            target_body_h,
            GRID_HEIGHT,
        );
        let animating_grid_h = width_settled && (grid_h - target_body_h).abs() >= 0.5;
        let tab_t = if self.tab_dir == 0. {
            1.
        } else {
            motion::transition_from(
                window,
                cx,
                SharedString::from(format!("go-live-tab-{}-{}", self.open_gen, self.tab_gen)),
                0.,
                1.,
                TAB_ENTER,
            )
        };

        let body = self.source_grid(starting, width_settled, tab_t, cx);
        let summary_text = format!(
            "{} · {}",
            quality_summary(s),
            if share_audio { format!("Sound ({})", audio_short(s, sound_available)) } else { "Muted".into() }
        );
        let theme = cx.theme();
        let footer = div()
            .relative()
            .child(record_height(self.settings_footer_h.clone()))
            .flex_none()
            .border_t_1()
            .border_color(theme.color_border_divider)
            .bg(theme.color_bg_secondary)
            .px_4()
            .py_2p5()
            .children(error.map(|e| error_banner(e, cx)))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .child(
                        div()
                            .flex()
                            .min_w_0()
                            .flex_1()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .flex_none()
                                    .size(px(6.))
                                    .rounded_full()
                                    .bg(if share_audio { theme.color_accent } else { theme.color_text_faint }),
                            )
                            .child(
                                Label::new(SharedString::from(summary_text))
                                    .font(FontRole::Meta)
                                    .size(12.)
                                    .color(theme.color_text_secondary)
                                    .truncate(),
                            ),
                    )
                    .child(if switch_mode {
                        let cancel_click = cx.listener(|this, _: &ClickEvent, _, cx| this.close(cx));
                        div()
                            .id("go-live-switch-cancel")
                            .flex()
                            .flex_none()
                            .items_center()
                            .rounded(theme.radius_sm)
                            .border_1()
                            .border_color(theme.color_border)
                            .px_3()
                            .py_1p5()
                            .hover(|st| st.bg(theme.color_surface_hover))
                            .cursor_pointer()
                            .on_click(cancel_click)
                            .child(Label::new("Cancel").size(12.5).weight(500.).color(theme.color_text_primary))
                            .into_any_element()
                    } else {
                        div()
                            .flex()
                            .flex_none()
                            .items_center()
                            .gap_1p5()
                            .child(quick_sound_button(sound_available, share_audio, starting, cx))
                            .child(quick_cursor_button(s.include_cursor, starting, cx))
                            .child(quick_clip_button(s.allow_clipping, starting, cx))
                            .child(settings_button(true, starting, open_settings, cx))
                            .into_any_element()
                    }),
            );

        let slide_x = 16. * self.view_dir * (1. - view_t);
        div()
            .id("go-live-card")
            .relative()
            .children(decibell_shell::probes::probe("go-live-card"))
            .child(record_height(self.last_card_h.clone()))
            .occlude()
            .flex()
            .flex_col()
            .w(px(card_w))
            .max_h(max_h.min(px(620.)))
            .overflow_hidden()
            .rounded(theme.radius_xl)
            .border_1()
            .border_color(theme.color_border)
            .bg(theme.color_bg_secondary)
            .shadow(theme.shadow_modal.clone())
            .child(header)
            .child(
                div()
                    .relative()
                    .left(px(slide_x))
                    .opacity(view_t)
                    .flex()
                    .min_h_0()
                    .flex_col()
                    .when(animating_grid_h, |this| this.flex_none().h(px(grid_h)).overflow_hidden())
                    .when(!animating_grid_h, |this| this.flex_1())
                    .child(body),
            )
            .child(footer)
            .into_any_element()
    }

    /// Linux / macOS launch view: compact prompt triggering the system desktop picker on Go Live.
    #[allow(clippy::too_many_arguments)]
    fn render_portal_launch(
        &self,
        s: &StreamSettings,
        sound_available: bool,
        share_audio: bool,
        starting: bool,
        error: Option<SharedString>,
        card_w: f32,
        max_h: gpui::Pixels,
        view_t: f32,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let close_click = cx.listener(|this, _: &ClickEvent, _, cx| this.close(cx));
        let cancel_click = cx.listener(|this, _: &ClickEvent, _, cx| this.close(cx));
        let open_settings = cx.listener(|this, _: &ClickEvent, _, cx| this.open_settings(cx));
        let go_live_click = cx.listener(|this, _: &ClickEvent, _, cx| this.start_stream(cx));

        let theme = cx.theme();
        let header = div()
            .relative()
            .child(record_height(self.settings_header_h.clone()))
            .flex()
            .flex_none()
            .h(px(52.))
            .items_center()
            .justify_between()
            .gap_3()
            .border_b_1()
            .border_color(theme.color_border_divider)
            .px_4()
            .child(
                div()
                    .flex()
                    .min_w_0()
                    .flex_1()
                    .items_baseline()
                    .gap_2()
                    .child(
                        Label::new("Go live")
                            .font(FontRole::Display)
                            .size(15.)
                            .weight(600.)
                            .tracking(theme.palette.tracking_title)
                            .color(theme.color_text_bright),
                    )
                    .children(destination_inline(cx)),
            )
            .child(close_button(close_click, cx));

        let detail_line = format!(
            "{} · {}",
            if share_audio { format!("Sound: {}", audio_short(s, sound_available)) } else { "Sound off".into() },
            if s.include_cursor { "Cursor shown" } else { "Cursor hidden" }
        );
        let body = div()
            .id("go-live-body")
            .p_4()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .rounded(theme.radius_md)
                    .border_1()
                    .border_color(theme.color_border_divider)
                    .bg(theme.color_bg_light)
                    .px_3p5()
                    .py_3()
                    .child(
                        div()
                            .flex()
                            .min_w_0()
                            .flex_1()
                            .flex_col()
                            .gap_0p5()
                            .child(
                                Label::new(SharedString::from(quality_summary(s)))
                                    .size(13.)
                                    .weight(500.)
                                    .color(theme.color_text_bright)
                                    .truncate(),
                            )
                            .child(
                                Label::new(SharedString::from(detail_line))
                                    .size(12.)
                                    .color(theme.color_text_muted)
                                    .truncate(),
                            ),
                    )
                    .child(settings_button(false, starting, open_settings, cx)),
            );

        let footer = div()
            .relative()
            .child(record_height(self.settings_footer_h.clone()))
            .flex_none()
            .border_t_1()
            .border_color(theme.color_border_divider)
            .px_4()
            .py_3()
            .children(error.map(|e| error_banner(e, cx)))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .flex()
                            .flex_none()
                            .items_center()
                            .gap_1p5()
                            .child(quick_sound_button(sound_available, share_audio, starting, cx))
                            .child(quick_cursor_button(s.include_cursor, starting, cx))
                            .child(quick_clip_button(s.allow_clipping, starting, cx)),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_none()
                            .items_center()
                            .gap_2()
                            .child(cancel_button("Cancel", cancel_click, cx))
                            .child(go_live_primary_button(starting, go_live_click, cx)),
                    ),
            );

        let slide_x = 16. * self.view_dir * (1. - view_t);
        div()
            .id("go-live-card")
            .relative()
            .children(decibell_shell::probes::probe("go-live-card"))
            .child(record_height(self.last_card_h.clone()))
            .occlude()
            .flex()
            .flex_col()
            .w(px(card_w))
            .max_h(max_h)
            .overflow_hidden()
            .rounded(theme.radius_xl)
            .border_1()
            .border_color(theme.color_border)
            .bg(theme.color_bg_secondary)
            .shadow(theme.shadow_modal.clone())
            .child(header)
            .child(div().relative().left(px(slide_x)).opacity(view_t).child(body))
            .child(footer)
            .into_any_element()
    }

    /// Stream settings sub-view: Quality presets, compact Options, sideways-expanding Advanced pane.
    #[allow(clippy::too_many_arguments)]
    fn render_settings_view(
        &self,
        s: &StreamSettings,
        split: bool,
        sound_available: bool,
        share_audio: bool,
        starting: bool,
        error: Option<SharedString>,
        card_w: f32,
        pane_w: f32,
        max_h: gpui::Pixels,
        view_t: f32,
        adv_t: f32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let back_header = cx.listener(|this, _: &ClickEvent, _, cx| this.back_to_launch(cx));
        let back_footer = cx.listener(|this, _: &ClickEvent, _, cx| this.back_to_launch(cx));
        let done_click = cx.listener(|this, _: &ClickEvent, _, cx| this.back_to_launch(cx));
        let close_click = cx.listener(|this, _: &ClickEvent, _, cx| this.close(cx));
        let go_live_click = cx.listener(|this, _: &ClickEvent, _, cx| this.start_stream(cx));
        let this = cx.entity().downgrade();

        let sound_t = motion::transition_flag(
            window,
            cx,
            SharedString::from(format!("go-live-sound-{}-{}", self.open_gen, self.view_gen)),
            share_audio,
            SOUND_REVEAL,
        );

        let presets = quality_presets(s, starting, cx);
        let options = option_rows(
            s,
            sound_available,
            starting,
            sound_t,
            &format!("golive-{}-{}", self.open_gen, self.view_gen),
            self.sound_picker_h.clone(),
            self.apps_list_h.clone(),
            window,
            cx,
        );
        let adv_toggle = advanced_toggle(s, self.advanced, adv_t, this, cx);
        let show_adv = self.advanced || adv_t > 0.001;
        let adv_drawer = if show_adv {
            Some(advanced_panel(
                s,
                share_audio,
                starting || !self.advanced,
                self.advanced,
                pane_w,
                adv_t,
                self.settings_adv_h.clone(),
                cx,
            ))
        } else {
            decibell_shell::probes::text("go-live-fps-note", &SharedString::new_static(""));
            None
        };

        let header_p = stagger(view_t, 0.0, 0.78);
        let q_p = stagger(view_t, 0.0, 0.72);
        let opt_p = stagger(view_t, 0.08, 0.84);
        let adv_btn_p = stagger(view_t, 0.16, 0.96);
        let dir = self.view_dir;

        let theme = cx.theme();
        let header = div()
            .relative()
            .child(record_height(self.settings_header_h.clone()))
            .flex()
            .flex_none()
            .h(px(52.))
            .items_center()
            .justify_between()
            .gap_2()
            .border_b_1()
            .border_color(theme.color_border_divider)
            .px_3p5()
            .child(
                div()
                    .relative()
                    .left(px(10. * dir * (1. - header_p)))
                    .opacity(header_p)
                    .flex()
                    .min_w_0()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .id("go-live-back")
                            .group("go-live-back")
                            .relative()
                            .children(decibell_shell::probes::probe("go-live-back"))
                            .flex()
                            .flex_none()
                            .size_7()
                            .items_center()
                            .justify_center()
                            .rounded(theme.radius_sm)
                            .hover(|st| st.bg(theme.color_surface_hover))
                            .cursor_pointer()
                            .tooltip(title_tooltip("Back"))
                            .on_click(back_header)
                            .child(
                                Icon::new(IconName::SearchChevronLeft)
                                    .size(px(15.))
                                    .color(theme.color_text_muted)
                                    .group_hover("go-live-back", theme.color_text_primary),
                            ),
                    )
                    .child(
                        Label::new("Stream settings")
                            .font(FontRole::Display)
                            .size(15.)
                            .weight(600.)
                            .tracking(theme.palette.tracking_title)
                            .color(theme.color_text_bright),
                    ),
            )
            .child(close_button(close_click, cx));

        let left_content = div()
            .flex_none()
            .relative()
            .child(record_height(self.settings_left_h.clone()))
            .flex()
            .flex_col()
            .gap_4()
            .p_4()
            .child(
                div()
                    .relative()
                    .left(px(14. * dir * (1. - q_p)))
                    .opacity(q_p)
                    .child(field("Quality", None, None, presets, cx)),
            )
            .child(
                div()
                    .relative()
                    .left(px(14. * dir * (1. - opt_p)))
                    .opacity(opt_p)
                    .child(group("Options", options, cx)),
            )
            .child(
                div()
                    .relative()
                    .left(px(14. * dir * (1. - adv_btn_p)))
                    .opacity(adv_btn_p)
                    .child(adv_toggle),
            );

        let left_pane = div()
            .id("go-live-settings-body")
            .relative()
            .children(decibell_shell::probes::probe("go-live-settings"))
            .flex()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .flex_col()
            .overflow_y_scroll()
            .child(left_content);

        let body = div()
            .flex()
            .flex_1()
            .min_h_0()
            .w_full()
            .child(left_pane)
            .when_some(adv_drawer, |this, panel| this.child(panel));

        let right_action: AnyElement = if split {
            div()
                .id("go-live-done")
                .flex()
                .flex_none()
                .items_center()
                .rounded(theme.radius_sm)
                .bg(theme.color_accent)
                .px_4()
                .py_1p5()
                .hover(|st| st.bg(theme.color_accent_hover))
                .cursor_pointer()
                .on_click(done_click)
                .child(Label::new("Done").size(13.).weight(600.).color(theme.color_on_accent))
                .into_any_element()
        } else {
            go_live_primary_button(starting, go_live_click, cx).into_any_element()
        };

        let footer = div()
            .relative()
            .child(record_height(self.settings_footer_h.clone()))
            .flex_none()
            .border_t_1()
            .border_color(theme.color_border_divider)
            .bg(theme.color_bg_secondary)
            .px_4()
            .py_3()
            .children(error.map(|e| error_banner(e, cx)))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .id("go-live-back-footer")
                            .flex()
                            .flex_none()
                            .items_center()
                            .gap_1p5()
                            .rounded(theme.radius_sm)
                            .border_1()
                            .border_color(theme.color_border)
                            .px_3()
                            .py_1p5()
                            .hover(|st| st.bg(theme.color_surface_hover))
                            .cursor_pointer()
                            .on_click(back_footer)
                            .child(Icon::new(IconName::SearchChevronLeft).size(px(14.)).color(theme.color_text_secondary))
                            .child(Label::new("Back").size(13.).weight(500.).color(theme.color_text_primary)),
                    )
                    .child(right_action),
            );

        let natural_body_h = if self.advanced {
            self.settings_left_h.get().max(self.settings_adv_h.get())
        } else {
            self.settings_left_h.get()
        };
        let chrome_h = {
            let h = self.settings_header_h.get() + self.settings_footer_h.get();
            if h > 1. { h } else { 108. }
        };
        let target_card_h = if natural_body_h > 1. {
            (chrome_h + natural_body_h + 2.).min(f32::from(max_h))
        } else {
            440.0_f32.min(f32::from(max_h))
        };
        let card_max_h = if self.view_dir > 0. && self.morph_from_h > 0. && self.morph_from_h < target_card_h && view_t < 1. {
            px(self.morph_from_h + (target_card_h - self.morph_from_h) * view_t).min(max_h)
        } else {
            max_h
        };

        div()
            .id("go-live-card")
            .relative()
            .children(decibell_shell::probes::probe("go-live-card"))
            .child(record_height(self.last_card_h.clone()))
            .occlude()
            .flex()
            .flex_col()
            .w(px(card_w))
            .max_h(card_max_h)
            .overflow_hidden()
            .rounded(theme.radius_xl)
            .border_1()
            .border_color(theme.color_border)
            .bg(theme.color_bg_secondary)
            .shadow(theme.shadow_modal.clone())
            .child(header)
            .child(body)
            .child(footer)
            .into_any_element()
    }

    /// Estimates the natural unclipped height of the padded source grid for the active tab before
    /// its first paint, so the card starts resizing immediately on tab switch without a 1-frame snap.
    fn estimate_source_grid_h(&self, card_w: f32, shown_count: usize) -> f32 {
        let tab = self.source_tab;
        let columns: usize = if tab == SourceKind::Window { 3 } else { 2 };
        let gap = 10.;
        let pad = 32.;
        let inner_w = (card_w - 2. - pad).max(120.);
        let tile_w = (inner_w - gap * (columns as f32 - 1.)) / columns as f32;
        let frame_h = (tile_w - 2.).max(16.) * 9. / 16. + 1.;
        if !self.sources_loaded {
            let tiles: usize = if tab == SourceKind::Screen { 2 } else { 6 };
            let rows = tiles.div_ceil(columns);
            let tile_h = frame_h + 30.;
            return pad + rows as f32 * tile_h + (rows.saturating_sub(1) as f32) * gap;
        }
        if self.sources_error.is_some() {
            return 114.;
        }
        if shown_count == 0 {
            return 158.;
        }
        let rows = shown_count.div_ceil(columns);
        let tile_h = frame_h + 36.;
        pad + rows as f32 * tile_h + (rows.saturating_sub(1) as f32) * gap
    }

    /// Windows source grid: clicking any tile immediately starts streaming that source.
    fn source_grid(
        &self,
        starting: bool,
        record_natural_h: bool,
        tab_t: f32,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let switch_mode = self.ui.read(cx).go_live_mode == GoLiveMode::SwitchSource;
        let theme = cx.theme();
        let style = theme.style;
        let tab = self.source_tab;
        let picked = Model::global(cx).live.voice.own_stream.read(cx).source_id.clone();
        let shown: Vec<&GridSource> = self.sources.iter().filter(|s| s.kind == tab).collect();
        let shown_count = shown.len();
        let columns = if tab == SourceKind::Window { 3 } else { 2 };

        let content: AnyElement = if !self.sources_loaded {
            let tiles = if tab == SourceKind::Screen { 2 } else { 6 };
            div()
                .grid()
                .grid_cols(columns)
                .gap_2p5()
                .children((0..tiles).map(|_| {
                    div()
                        .flex()
                        .flex_col()
                        .overflow_hidden()
                        .rounded(theme.radius_md)
                        .border_1()
                        .border_color(theme.color_border_divider)
                        .bg(theme.color_bg_light)
                        .child(div().w_full().aspect_ratio(16. / 9.).bg(theme.color_bg_darkest))
                        .child(div().p_2().child(div().h_3().w_2_3().rounded(theme.radius_sm).bg(theme.color_bg_lighter)))
                }))
                .into_any_element()
        } else if let Some(error) = &self.sources_error {
            div()
                .py_8()
                .flex()
                .justify_center()
                .child(Label::new(error.clone()).size(12.).color(theme.color_error).clamp(3))
                .into_any_element()
        } else if shown.is_empty() {
            let (icon, text) = match tab {
                SourceKind::Screen => (IconName::SettingsMonitor, "No screens available"),
                SourceKind::Window => (IconName::SettingsAppWindow, "No windows available"),
            };
            div()
                .flex()
                .flex_col()
                .items_center()
                .gap_2()
                .px_6()
                .py_10()
                .child(Icon::new(icon).size(px(20.)).color(theme.color_text_muted))
                .child(Label::new(text).size(13.).weight(500.).color(theme.color_text_secondary))
                .into_any_element()
        } else {
            let hover_bg = hsla(style.server_tile_active_bg);
            let hover_border = hsla(style.server_tile_active_border);
            let accent = theme.color_accent;
            let accent_bright = theme.color_accent_bright;
            let bright = theme.color_text_bright;
            let on_accent = theme.color_text_bright;
            let this_entity = cx.entity().downgrade();

            div()
                .grid()
                .grid_cols(columns)
                .gap_2p5()
                .children(shown.into_iter().map(|source| {
                    let is_current_live = switch_mode && picked.as_deref() == Some(source.id.as_ref());
                    let is_starting_this = starting
                        && if switch_mode {
                            self.switching_id.as_deref() == Some(source.id.as_ref())
                        } else {
                            picked.as_deref() == Some(source.id.as_ref())
                        };
                    let dimmed = starting && !is_starting_this;
                    let id = source.id.clone();
                    let group = SharedString::from(format!("source:{id}"));
                    let this_entity = this_entity.clone();

                    let frame_top_radius = (theme.radius_md - px(1.)).max(px(0.));
                    let frame = div()
                        .relative()
                        .w_full()
                        .aspect_ratio(16. / 9.)
                        .overflow_hidden()
                        .rounded_t(frame_top_radius)
                        .border_b_1()
                        .border_color(theme.color_border_divider)
                        .bg(theme.color_bg_darkest)
                        .when_some(source.still.clone(), |this, still| {
                            this.child(
                                img(ImageSource::Render(still))
                                    .size_full()
                                    .object_fit(ObjectFit::Contain)
                                    .rounded_t(frame_top_radius),
                            )
                        })
                        .when(is_starting_this, |this| {
                            this.child(
                                div()
                                    .absolute()
                                    .inset_0()
                                    .rounded_t(frame_top_radius)
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .gap_2()
                                    .bg(gpui::black().opacity(0.75))
                                    .child(Spinner::ring().size(px(14.)).color(on_accent))
                                    .child(
                                        Label::new(if switch_mode { "Switching…" } else { "Starting…" })
                                            .size(12.)
                                            .weight(500.)
                                            .color(on_accent),
                                    ),
                            )
                        });

                    let mark: AnyElement = match source.icon.clone() {
                        Some(icon) => img(ImageSource::Render(icon)).flex_none().size_4().into_any_element(),
                        None => div()
                            .flex_none()
                            .child(
                                Icon::new(if source.kind == SourceKind::Screen {
                                    IconName::SettingsMonitor
                                } else {
                                    IconName::SettingsAppWindow
                                })
                                .size(px(13.))
                                .color(if is_starting_this || is_current_live { accent } else { theme.color_text_muted }),
                            )
                            .into_any_element(),
                    };

                    let tile_id = id.clone();
                    let tile_name = source.name.clone();
                    let tile_is_window = source.kind == SourceKind::Window;
                    let tile_icon_raw = source.icon_raw.clone();
                    let action_label = if is_current_live {
                        "Live"
                    } else if switch_mode {
                        "Switch"
                    } else {
                        "Share"
                    };
                    div()
                        .id(SharedString::from(format!("source-tile:{id}")))
                        .group(group.clone())
                        .relative()
                        .flex()
                        .min_w_0()
                        .flex_col()
                        .overflow_hidden()
                        .rounded(theme.radius_md)
                        .border_1()
                        .border_color(if is_starting_this || is_current_live { hover_border } else { theme.color_border_divider })
                        .bg(if is_starting_this || is_current_live { hover_bg } else { theme.color_bg_light })
                        .when(dimmed, |this| this.opacity(0.45))
                        .when(!starting, |this| {
                            this.cursor_pointer()
                                .hover(move |st| st.bg(hover_bg).border_color(hover_border))
                                .on_click(move |_: &ClickEvent, _, cx| {
                                    let id = tile_id.to_string();
                                    let name = tile_name.clone();
                                    let icon_raw = tile_icon_raw.clone();
                                    let _ = this_entity.update(cx, |dialog, cx| {
                                        dialog.pick_source(id, name, tile_is_window, icon_raw, cx)
                                    });
                                })
                        })
                        .tooltip(title_tooltip(source.name.clone()))
                        .children(decibell_shell::probes::probe(format!("source:{}", source.id)))
                        .child(frame)
                        .child(
                            div()
                                .flex()
                                .w_full()
                                .min_w_0()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .px_2p5()
                                .py_2()
                                .child(
                                    div()
                                        .flex()
                                        .min_w_0()
                                        .flex_1()
                                        .items_center()
                                        .gap_1p5()
                                        .child(mark)
                                        .child(
                                            div()
                                                .min_w_0()
                                                .text_color(if is_starting_this || is_current_live { bright } else { theme.color_text_primary })
                                                .group_hover(group.clone(), move |st| st.text_color(bright))
                                                .child(Label::new(source.name.clone()).size(12.5).weight(500.).truncate()),
                                        ),
                                )
                                .child(
                                    div()
                                        .flex_none()
                                        .text_color(if is_starting_this || is_current_live { accent_bright } else { theme.color_text_faint })
                                        .group_hover(group.clone(), move |st| st.text_color(accent_bright))
                                        .child(Label::new(action_label).size(11.).weight(500.)),
                                ),
                        )
                        // Flush 2 px bottom accent rail on hover or while starting/live (matching server tiles).
                        .child(
                            div()
                                .absolute()
                                .bottom_0()
                                .left_0()
                                .right_0()
                                .h(px(2.))
                                .bg(accent)
                                .when(!is_starting_this && !is_current_live, |this| {
                                    this.opacity(0.).group_hover(group.clone(), |st| st.opacity(1.))
                                }),
                        )
                }))
                .into_any_element()
        };

        let tab_slide_x = 10. * self.tab_dir * (1. - tab_t);
        let tab_opacity = 0.25 + 0.75 * tab_t;
        let inner = div()
            .flex_none()
            .relative()
            .w_full()
            .p_4()
            .when(record_natural_h, |this| {
                this.child(record_source_grid_height(
                    self.sources_content_h[tab as usize].clone(),
                    shown_count,
                    self.sources_loaded,
                    self.sources_error.is_some(),
                ))
            })
            .child(div().relative().left(px(tab_slide_x)).opacity(tab_opacity).child(content));

        div()
            .id("go-live-sources")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .bg(theme.color_bg_primary)
            .child(inner)
            .into_any_element()
    }
}

fn close_button(on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static, cx: &App) -> impl IntoElement {
    let theme = cx.theme();
    div()
        .id("go-live-close")
        .group("go-live-close")
        .relative()
        .children(decibell_shell::probes::probe("go-live-close"))
        .flex()
        .flex_none()
        .size_7()
        .items_center()
        .justify_center()
        .rounded(theme.radius_sm)
        .hover(|st| st.bg(theme.color_surface_hover))
        .cursor_pointer()
        .tooltip(title_tooltip("Close"))
        .on_click(on_click)
        .child(
            Icon::new(IconName::SettingsX)
                .size(px(15.))
                .color(theme.color_text_muted)
                .group_hover("go-live-close", theme.color_text_primary),
        )
}

fn quick_sound_button(sound_available: bool, share_audio: bool, disabled: bool, cx: &App) -> impl IntoElement {
    let theme = cx.theme();
    let off = !sound_available || disabled;
    let icon = if share_audio { IconName::StageSpeaker } else { IconName::StageSpeakerMuted };
    let icon_color = if share_audio { theme.color_accent } else { theme.color_text_muted };
    let hover_bg = if share_audio { theme.color_accent_mid } else { theme.color_surface_hover };
    div()
        .id("go-live-quick-sound")
        .relative()
        .children(decibell_shell::probes::probe("go-live-quick-sound"))
        .flex()
        .flex_none()
        .size(px(30.))
        .items_center()
        .justify_center()
        .rounded(theme.radius_sm)
        .border_1()
        .border_color(theme.color_border)
        .when(share_audio, |this| this.bg(theme.color_accent_soft))
        .when(off, |this| this.opacity(0.5))
        .when(!sound_available, |this| {
            this.tooltip(title_tooltip(if cfg!(target_os = "macos") {
                "Not available on macOS yet."
            } else {
                "Needs hardware video encoding."
            }))
        })
        .when(!off, |this| {
            this.cursor_pointer()
                .tooltip(title_tooltip(if share_audio {
                    "Mute stream sound"
                } else {
                    "Share stream sound"
                }))
                .hover(move |st| st.bg(hover_bg))
                .on_click(|_: &ClickEvent, _, cx| {
                    actions::voice::update_stream_settings(|st| st.share_audio = !st.share_audio, cx)
                })
        })
        .child(Icon::new(icon).size(px(15.)).color(icon_color))
}

fn quick_cursor_button(include_cursor: bool, disabled: bool, cx: &App) -> impl IntoElement {
    let theme = cx.theme();
    let icon_color = if include_cursor { theme.color_accent } else { theme.color_text_muted };
    let hover_bg = if include_cursor { theme.color_accent_mid } else { theme.color_surface_hover };
    div()
        .id("go-live-quick-cursor")
        .relative()
        .children(decibell_shell::probes::probe("go-live-quick-cursor"))
        .flex()
        .flex_none()
        .size(px(30.))
        .items_center()
        .justify_center()
        .rounded(theme.radius_sm)
        .border_1()
        .border_color(theme.color_border)
        .when(include_cursor, |this| this.bg(theme.color_accent_soft))
        .when(disabled, |this| this.opacity(0.5))
        .when(!disabled, |this| {
            this.cursor_pointer()
                .tooltip(title_tooltip(if include_cursor {
                    "Hide cursor in stream"
                } else {
                    "Show cursor in stream"
                }))
                .hover(move |st| st.bg(hover_bg))
                .on_click(|_: &ClickEvent, _, cx| {
                    actions::voice::update_stream_settings(|st| st.include_cursor = !st.include_cursor, cx)
                })
        })
        .child(Icon::new(IconName::SettingsPointer).size(px(15.)).color(icon_color))
}

fn quick_clip_button(allow_clipping: bool, disabled: bool, cx: &App) -> impl IntoElement {
    let theme = cx.theme();
    let icon_color = if allow_clipping { theme.color_accent } else { theme.color_text_muted };
    let hover_bg = if allow_clipping { theme.color_accent_mid } else { theme.color_surface_hover };
    div()
        .id("go-live-quick-clip")
        .relative()
        .children(decibell_shell::probes::probe("go-live-quick-clip"))
        .flex()
        .flex_none()
        .size(px(30.))
        .items_center()
        .justify_center()
        .rounded(theme.radius_sm)
        .border_1()
        .border_color(theme.color_border)
        .when(allow_clipping, |this| this.bg(theme.color_accent_soft))
        .when(disabled, |this| this.opacity(0.5))
        .when(!disabled, |this| {
            this.cursor_pointer()
                .tooltip(title_tooltip(if allow_clipping {
                    "Allow clipping (on) — click to disable server clipping for this stream"
                } else {
                    "Allow clipping (off) — click to enable server clipping for this stream"
                }))
                .hover(move |st| st.bg(hover_bg))
                .on_click(|_: &ClickEvent, _, cx| {
                    actions::voice::update_stream_settings(|st| st.allow_clipping = !st.allow_clipping, cx)
                })
        })
        .child(Icon::new(IconName::StageClip).size(px(15.)).color(icon_color))
}

fn settings_button(
    chevron: bool,
    disabled: bool,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    cx: &App,
) -> impl IntoElement {
    let theme = cx.theme();
    let hover_bg = theme.color_surface_hover;
    let hover_fg = theme.color_text_primary;
    div()
        .id("go-live-open-settings")
        .relative()
        .children(decibell_shell::probes::probe("go-live-open-settings"))
        .flex()
        .flex_none()
        .items_center()
        .gap_1p5()
        .rounded(theme.radius_sm)
        .border_1()
        .border_color(theme.color_border)
        .px_2p5()
        .py_1p5()
        .text_color(theme.color_text_secondary)
        .when(disabled, |this| this.opacity(0.5))
        .when(!disabled, |this| {
            this.cursor_pointer()
                .hover(move |st| st.bg(hover_bg).text_color(hover_fg))
                .on_click(on_click)
        })
        .child(Icon::new(IconName::SettingsSliders).size(px(13.)).color(theme.color_text_secondary))
        .child(Label::new("Settings").size(12.).weight(500.))
        .when(chevron, |this| this.child(Icon::new(IconName::ChevronRight).size(px(12.)).color(theme.color_text_muted)))
}

fn cancel_button(
    label: &'static str,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    cx: &App,
) -> impl IntoElement {
    let theme = cx.theme();
    div()
        .id("go-live-cancel")
        .flex_none()
        .rounded(theme.radius_sm)
        .border_1()
        .border_color(theme.color_border)
        .px_3p5()
        .py_1p5()
        .hover(|st| st.bg(theme.color_surface_hover))
        .cursor_pointer()
        .on_click(on_click)
        .child(Label::new(label).size(13.).weight(500.).color(theme.color_text_primary))
}

fn go_live_primary_button(
    starting: bool,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    cx: &App,
) -> impl IntoElement {
    let theme = cx.theme();
    div()
        .id("go-live-start")
        .relative()
        .children(decibell_shell::probes::probe("go-live-start"))
        .flex()
        .flex_none()
        .items_center()
        .gap_2()
        .rounded(theme.radius_sm)
        .bg(theme.color_accent)
        .px_3p5()
        .py_1p5()
        .when(starting, |this| this.opacity(0.5))
        .when(!starting, |this| {
            this.hover(|st| st.bg(theme.color_accent_hover)).cursor_pointer().on_click(on_click)
        })
        .child(if starting {
            Spinner::ring().size(px(14.)).color(theme.color_on_accent).into_any_element()
        } else {
            Icon::new(IconName::SettingsBroadcast).size(px(14.)).color(theme.color_on_accent).into_any_element()
        })
        .child(Label::new(if starting { "Starting…" } else { "Go Live" }).size(13.).weight(600.).color(theme.color_on_accent))
}

fn error_banner(error: SharedString, cx: &App) -> impl IntoElement {
    let theme = cx.theme();
    div()
        .id("go-live-error")
        .mb_2p5()
        .flex()
        .items_start()
        .gap_2()
        .rounded(theme.radius_md)
        .bg(theme.color_error.opacity(0.1))
        .px_3()
        .py_2()
        .tooltip(title_tooltip(error.clone()))
        .child(div().mt(px(1.)).child(Icon::new(IconName::SettingsAlert).size(px(14.)).color(theme.color_error)))
        .child(div().min_w_0().child(Label::new(error).size(12.).color(theme.color_error).clamp(3)))
}

/// Quiet inline destination beside the title: "Lounge · Daily Gaming", or the DM call peer.
fn destination_inline(cx: &App) -> Option<impl IntoElement + use<>> {
    let model = Model::global(cx);
    let session = model.live.voice.session.read(cx);
    let theme = cx.theme();
    let text: SharedString = if let Some((server, channel)) = session.connected() {
        let server_name = model.servers.read(cx).get(server).map(|s| s.name.clone());
        let channel_name = model.community(server, cx).and_then(|c| c.channels.read(cx).get(&channel).map(|c| c.name.clone()));
        let parts: Vec<String> = [channel_name, server_name].into_iter().flatten().map(|s| s.to_string()).collect();
        parts.join(" · ").into()
    } else {
        let peer = session.call_peer?;
        let name = model.name_of(peer, &SharedString::default(), cx);
        if name.is_empty() {
            return None;
        }
        format!("Call with {name}").into()
    };
    if text.is_empty() {
        return None;
    }
    Some(
        div()
            .min_w_0()
            .child(Label::new(text).size(12.).color(theme.color_text_muted).truncate()),
    )
}

/// `Field`: a `SectionLabel` (with an optional aside) over the control, and an optional hint.
fn field(label: &'static str, aside: Option<AnyElement>, hint: Option<AnyElement>, child: impl IntoElement, cx: &App) -> impl IntoElement {
    let theme = cx.theme();
    div()
        .child(
            div()
                .mb_2()
                .flex()
                .min_h_3()
                .items_center()
                .justify_between()
                .gap_3()
                .child(SectionLabel::new(label))
                .children(aside),
        )
        .child(child)
        .when_some(hint, |this, hint| this.child(div().mt_2().child(hint)))
        .text_color(theme.color_text_muted)
}

/// `Group`: a labelled card of compact rows split by hairlines.
fn group(label: &'static str, rows: Vec<AnyElement>, cx: &App) -> impl IntoElement {
    let theme = cx.theme();
    div()
        .child(div().mb_2().flex().h_3().items_center().child(SectionLabel::new(label)))
        .child(
            div()
                .overflow_hidden()
                .rounded(theme.radius_md)
                .border_1()
                .border_color(theme.color_border_divider)
                .bg(theme.color_bg_light)
                .children(options_divided(rows, cx)),
        )
}

fn options_divided(rows: Vec<AnyElement>, cx: &App) -> Vec<AnyElement> {
    let divider = cx.theme().color_border_divider;
    rows.into_iter()
        .enumerate()
        .map(|(i, row)| div().when(i > 0, |this| this.border_t_1().border_color(divider)).child(row).into_any_element())
        .collect()
}

fn lh(size: f32, cx: &App) -> f32 {
    size * cx.theme().palette.leading_body
}

fn hint_text(text: impl Into<SharedString>, cx: &App) -> AnyElement {
    Label::new(text).size(12.).line_height(18.0).color(cx.theme().color_text_muted).into_any_element()
}

/// 2×2 quality presets with Pure Black 2 px left accent rail on the active preset.
fn quality_presets(s: &StreamSettings, disabled: bool, cx: &mut Context<GoLiveDialog>) -> impl IntoElement + use<> {
    let encoders = Encoders::global(cx).read(cx);
    let theme = cx.theme();
    let style = theme.style;
    let active = active_preset(s).map(|p| p.id);
    let cards: Vec<AnyElement> = STREAM_PRESETS
        .iter()
        .map(|p| {
            let on = active == Some(p.id);
            let possible = encoders.can_encode_preset(p);
            let off = disabled || !possible;
            let icon = match p.icon {
                "gamepad" => IconName::SettingsGamepad,
                "text" => IconName::SettingsMonitor,
                "crisp444" => IconName::SettingsText,
                _ => IconName::SettingsGauge,
            };
            let unavailable_reason = if p.chroma_444 && !encoders.supports_chroma_444() {
                "Requires hardware HEVC 4:4:4 encoding (NVIDIA or Intel Xe/Arc GPU)."
            } else {
                "This computer can't encode this quality: its only encoder is software."
            };
            let (border, bg) = if on {
                (hsla(style.server_tile_active_border), theme.color_surface_active)
            } else {
                (theme.color_border_divider, theme.color_bg_light)
            };
            let hover = theme.color_bg_lighter;
            let preset: &'static StreamPreset = p;
            div()
                .id(p.id)
                .relative()
                .flex()
                .min_w_0()
                .items_center()
                .gap_2p5()
                .overflow_hidden()
                .rounded(theme.radius_md)
                .border_1()
                .border_color(border)
                .bg(bg)
                .px_3()
                .py_2()
                .when(off, |this| this.opacity(0.6))
                .when(!possible, |this| this.tooltip(title_tooltip(unavailable_reason)))
                .when(!off, |this| {
                    this.cursor_pointer()
                        .when(!on, |this| this.hover(move |st| st.bg(hover)))
                        .on_click(move |_: &ClickEvent, _, cx| actions::voice::update_stream_settings(|st| st.apply_preset(preset), cx))
                })
                .when(on, |this| {
                    this.child(div().absolute().left_0().top(px(5.)).bottom(px(5.)).w(px(2.)).rounded(px(1.)).bg(theme.color_accent))
                })
                .children(decibell_shell::probes::probe(format!("preset:{}", p.id)))
                .child(Icon::new(icon).size(px(16.)).color(if on { theme.color_accent } else { theme.color_text_muted }))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .min_w_0()
                        .child(
                            Label::new(p.label)
                                .size(13.)
                                .line_height(lh(13., cx))
                                .weight(600.)
                                .color(if on { theme.color_text_bright } else { theme.color_text_primary })
                                .truncate(),
                        )
                        .child(Label::new(p.spec).size(11.5).line_height(lh(11.5, cx)).color(theme.color_text_muted).truncate()),
                )
                .into_any_element()
        })
        .collect();
    let mut cards = cards.into_iter();
    let pair = |a: Option<AnyElement>, b: Option<AnyElement>| {
        div().flex().gap_2().child(div().flex_1().min_w_0().children(a)).child(div().flex_1().min_w_0().children(b))
    };
    let first = pair(cards.next(), cards.next());
    let second = pair(cards.next(), cards.next());
    div().flex().flex_col().gap_2().child(first).child(second)
}

/// Compact single-line option row: icon + title on left, control on right; optional body below.
fn compact_option_row(
    icon: IconName,
    icon_color: gpui::Hsla,
    title: &'static str,
    control: AnyElement,
    below: Option<AnyElement>,
    cx: &App,
) -> impl IntoElement {
    let theme = cx.theme();
    div()
        .px_3p5()
        .py_2p5()
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap_3()
                .child(
                    div()
                        .flex()
                        .min_w_0()
                        .flex_1()
                        .items_center()
                        .gap_2p5()
                        .child(Icon::new(icon).size(px(15.)).color(icon_color))
                        .child(Label::new(title).size(13.5).weight(500.).color(theme.color_text_primary).truncate()),
                )
                .child(control),
        )
        .children(below)
}

/// Compact option rows: Share sound (with speaker icon + animated app picker) and Show my cursor (with pointer icon).
#[allow(clippy::too_many_arguments)]
fn option_rows(
    s: &StreamSettings,
    sound_available: bool,
    starting: bool,
    sound_t: f32,
    key: &str,
    sound_picker_h: Rc<Cell<f32>>,
    apps_list_h: Rc<Cell<f32>>,
    window: &mut Window,
    cx: &mut Context<GoLiveDialog>,
) -> Vec<AnyElement> {
    let share_audio = sound_available && s.share_audio;
    let theme = cx.theme();
    let divider = theme.color_border_divider;
    let speaker_color = motion::mix(theme.color_text_secondary, theme.color_accent, sound_t);
    let pointer_color = theme.color_text_secondary;

    let picker_below = (share_audio || sound_t > 0.001).then(|| {
        let picker = audio_app_picker_inner(false, sound_t, share_audio, key, Some(apps_list_h), window, cx);
        let measured = sound_picker_h.get();
        let est_h = {
            let apps = Model::global(cx).live.voice.stream_audio_apps.read(cx);
            let list_est = if s.audio_mode == StreamAudioMode::All {
                0.
            } else {
                let not_running = s.audio_apps.iter().filter(|id| !apps.apps.iter().any(|a| *a.id == **id)).count();
                let total = apps.apps.len() + not_running;
                audio_apps_list_height(false, total)
            };
            58. + list_est
        };
        let target_h = if measured > 1. { measured } else { est_h };
        let inner_reveal = stagger(sound_t, 0.10, 0.96);
        let inner = div()
            .flex_none()
            .relative()
            .child(record_height(sound_picker_h))
            .pt_2p5()
            .child(
                div()
                    .pt_2p5()
                    .border_t_1()
                    .border_color(divider.opacity(sound_t))
                    .child(
                        div()
                            .relative()
                            .top(px(-8. * (1. - inner_reveal)))
                            .opacity(inner_reveal)
                            .child(picker),
                    ),
            );
        if sound_t >= 1. {
            inner.into_any_element()
        } else {
            div()
                .flex()
                .flex_col()
                .h(px(target_h * sound_t))
                .overflow_hidden()
                .child(inner)
                .into_any_element()
        }
    });

    let sound = compact_option_row(
        IconName::SettingsSpeaker,
        speaker_color,
        "Share sound",
        div()
            .relative()
            .children(decibell_shell::probes::probe("go-live-sound"))
            .child(
                Switch::new("go-live-sound", share_audio)
                    .disabled(!sound_available || starting)
                    .on_toggle(|_, _, cx| actions::voice::update_stream_settings(|st| st.share_audio = !st.share_audio, cx)),
            )
            .into_any_element(),
        picker_below,
        cx,
    );
    let cursor = compact_option_row(
        IconName::SettingsPointer,
        pointer_color,
        "Show my cursor",
        Switch::new("go-live-cursor", s.include_cursor)
            .disabled(starting)
            .on_toggle(|on, _, cx| {
                let on = *on;
                actions::voice::update_stream_settings(|st| st.include_cursor = on, cx);
            })
            .into_any_element(),
        None,
        cx,
    );
    let model = Model::global(cx);
    let host_supported = model.live.voice.takeover.read(cx).host_supported();
    let x11_unsupported = model.live.voice.takeover.read(cx).is_x11_host_unsupported();
    let allow_rc = model.settings.read(cx).get().allow_remote_control && host_supported;
    let rc_friends_only = model.settings.read(cx).get().remote_control_friends_only;
    let x11_notice = x11_unsupported.then(|| {
        div()
            .pt_1()
            .child(
                Label::new(crate::takeover::X11_HOST_NOTICE)
                    .size(11.)
                    .color(cx.theme().color_text_muted),
            )
            .into_any_element()
    });
    let remote_control = compact_option_row(
        IconName::SettingsRemoteControl,
        if allow_rc { cx.theme().color_accent } else { cx.theme().color_text_muted },
        "Allow remote control requests",
        Switch::new("go-live-remote-control", allow_rc)
            .disabled(!host_supported || starting)
            .on_toggle(|on, _, cx| {
                let on = *on;
                let settings = Model::global(cx).settings.clone();
                settings.update(cx, |st, cx| st.change(|v| v.allow_remote_control = on, cx));
            })
            .into_any_element(),
        x11_notice,
        cx,
    );
    let remote_control_friends = div()
        .when(!allow_rc, |this| this.opacity(0.55))
        .child(compact_option_row(
            IconName::SettingsUserCheck,
            if allow_rc && rc_friends_only {
                cx.theme().color_accent
            } else {
                cx.theme().color_text_muted
            },
            "Only allow remote control requests from friends",
            Switch::new("go-live-remote-control-friends-only", rc_friends_only)
                .disabled(!allow_rc || starting)
                .on_toggle(|on, _, cx| {
                    let on = *on;
                    let settings = Model::global(cx).settings.clone();
                    settings.update(cx, |st, cx| st.change(|v| v.remote_control_friends_only = on, cx));
                })
                .into_any_element(),
            None,
            cx,
        ));
    let allow_annotations = model.settings.read(cx).get().allow_stream_annotations;
    let annotations = compact_option_row(
        IconName::SettingsPencil,
        if allow_annotations { cx.theme().color_accent } else { cx.theme().color_text_muted },
        "Allow annotations",
        Switch::new("go-live-allow-annotations", allow_annotations)
            .disabled(starting)
            .on_toggle(|on, _, cx| {
                actions::annotations::set_allow_annotations(*on, cx);
            })
            .into_any_element(),
        None,
        cx,
    );
    let allow_clipping_row = compact_option_row(
        IconName::StageClip,
        if s.allow_clipping { cx.theme().color_accent } else { cx.theme().color_text_muted },
        "Allow clipping",
        Switch::new("go-live-allow-clipping", s.allow_clipping)
            .disabled(starting)
            .on_toggle(|on, _, cx| {
                let on = *on;
                actions::voice::update_stream_settings(|st| st.allow_clipping = on, cx);
            })
            .into_any_element(),
        None,
        cx,
    );
    vec![
        sound.into_any_element(),
        cursor.into_any_element(),
        allow_clipping_row.into_any_element(),
        annotations.into_any_element(),
        remote_control.into_any_element(),
        remote_control_friends.into_any_element(),
    ]
}

fn codec_label(c: VideoCodec) -> &'static str {
    match c {
        VideoCodec::Av1 => "AV1",
        VideoCodec::H265 => "H.265",
        VideoCodec::H264Hw => "H.264",
        VideoCodec::H264Sw => "H.264 SW",
        VideoCodec::Unknown => "Auto",
    }
}

/// Toggle row at the bottom of the Settings column that expands the Advanced pane to the right.
fn advanced_toggle(
    s: &StreamSettings,
    open: bool,
    adv_t: f32,
    this: gpui::WeakEntity<GoLiveDialog>,
    cx: &mut Context<GoLiveDialog>,
) -> AnyElement {
    let theme = cx.theme();
    let style = theme.style;
    let forced = s.enforced_codec != VideoCodec::Unknown;
    let first_probed = Model::global(cx).live.voice.codecs.read(cx).encoders.first().map(|e| e.codec);
    let eff_kbps = s.effective_bitrate_kbps(s.start_codecs(first_probed).0);
    let mut parts = vec![s.resolution.label().to_string(), format!("{} fps", s.fps)];
    if s.chroma_444 {
        parts.push("4:4:4".into());
    }
    if s.auto_bitrate {
        parts.push(format!("Auto ({})", format_bitrate(eff_kbps)));
        if s.chroma_444 {
            parts.push("H.265".into());
        } else if forced {
            parts.push(codec_label(s.enforced_codec).to_string());
        }
    } else {
        parts.push(format_bitrate(s.video_bitrate_kbps));
        parts.push(if s.chroma_444 {
            "H.265".into()
        } else if forced {
            codec_label(s.enforced_codec).to_string()
        } else {
            "Auto".into()
        });
    }
    let summary = parts.join(" · ");

    let active_bg = hsla(style.server_tile_active_bg);
    let active_border = hsla(style.server_tile_active_border);
    let bg = motion::mix(theme.color_bg_light, active_bg, adv_t);
    let border = motion::mix(theme.color_border_divider, active_border, adv_t);
    let icon_color = motion::mix(theme.color_text_secondary, theme.color_accent, adv_t);
    let label_color = motion::mix(theme.color_text_primary, theme.color_text_bright, adv_t);

    div()
        .id("go-live-advanced")
        .relative()
        .children(decibell_shell::probes::probe("go-live-advanced"))
        .flex()
        .w_full()
        .items_center()
        .justify_between()
        .gap_3()
        .rounded(theme.radius_md)
        .border_1()
        .border_color(border)
        .bg(bg)
        .px_3p5()
        .py_2p5()
        .hover(|st| st.bg(if open { active_bg } else { theme.color_surface_hover }))
        .cursor_pointer()
        .on_click(move |_: &ClickEvent, _, cx| {
            let mut next = false;
            let _ = this.update(cx, |d, cx| {
                d.advanced = !d.advanced;
                next = d.advanced;
                cx.notify();
            });
            actions::voice::update_stream_settings(|st| st.advanced_open = next, cx);
        })
        .child(
            div()
                .flex()
                .min_w_0()
                .items_center()
                .gap_2p5()
                .child(Icon::new(IconName::SettingsSliders).size(px(15.)).color(icon_color))
                .child(Label::new("Advanced").size(13.5).weight(500.).color(label_color)),
        )
        .child(
            div()
                .flex()
                .min_w_0()
                .items_center()
                .gap_2()
                .child(Label::new(SharedString::from(summary)).font(FontRole::Meta).size(12.).color(theme.color_text_muted).truncate())
                .child(
                    div()
                        .relative()
                        .flex_none()
                        .size(px(14.))
                        .child(
                            div()
                                .absolute()
                                .inset_0()
                                .flex()
                                .items_center()
                                .justify_center()
                                .left(px(3. * adv_t))
                                .opacity((1. - adv_t * 1.4).clamp(0., 1.))
                                .child(Icon::new(IconName::ChevronRight).size(px(14.)).color(theme.color_text_muted)),
                        )
                        .child(
                            div()
                                .absolute()
                                .inset_0()
                                .flex()
                                .items_center()
                                .justify_center()
                                .left(px(-3. * (1. - adv_t)))
                                .opacity(((adv_t - 0.3) / 0.7).clamp(0., 1.))
                                .child(Icon::new(IconName::SearchChevronLeft).size(px(14.)).color(theme.color_accent)),
                        ),
                ),
        )
        .into_any_element()
}

/// Side-by-side Advanced settings pane that clips and sweeps horizontally to the right with zero reflow.
#[allow(clippy::too_many_arguments)]
fn advanced_panel(
    s: &StreamSettings,
    show_sound_bitrate: bool,
    disabled: bool,
    probe_active: bool,
    pane_w: f32,
    adv_t: f32,
    content_h: Rc<Cell<f32>>,
    cx: &mut Context<GoLiveDialog>,
) -> AnyElement {
    let model = Model::global(cx).clone();
    let codecs = model.live.voice.codecs.read(cx);
    let encode_caps = codecs.encode.clone();
    let first_probed = codecs.encoders.first().map(|e| e.codec);
    let preview_codec = s.start_codecs(first_probed).0;
    let eff_kbps = s.effective_bitrate_kbps(preview_codec);
    let encoders = Encoders::global(cx);
    let planned = encoders.read(cx).planned_label(s);
    let supports_444 = encoders.read(cx).supports_chroma_444();
    let may_not_keep_up = probe_active && encoders.read(cx).may_not_keep_up(s);
    decibell_shell::probes::text("go-live-fps-note", &SharedString::new_static(if may_not_keep_up { FPS_NOTE } else { "" }));
    let theme = cx.theme();
    let forced = s.enforced_codec != VideoCodec::Unknown;

    let mut codec_segments = vec![Segment::new(VideoCodec::Unknown, "Auto")];
    for c in &encode_caps {
        let sw = c.codec != VideoCodec::H264Sw && !c.hardware;
        codec_segments.push(Segment::new(
            c.codec,
            SharedString::from(format!("{}{}", codec_label(c.codec), if sw { " SW" } else { "" })),
        ));
    }

    let resolution = SegmentedControl::new(
        "go-live-resolution",
        [StreamResolution::P720, StreamResolution::P1080, StreamResolution::P1440, StreamResolution::Source]
            .into_iter()
            .map(|r| Segment::new(r, r.label()).disabled(!encoders.read(cx).can_encode(r, s.fps)))
            .collect(),
        s.resolution,
    )
    .probe("go-live-resolution")
    .disabled(disabled)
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
        )
    });

    let fps = SegmentedControl::new(
        "go-live-fps",
        [5u32, 15, 30, 60, 120]
            .into_iter()
            .map(|f| Segment::new(f, SharedString::from(f.to_string())).disabled(!encoders.read(cx).can_encode(s.resolution, f)))
            .collect(),
        s.fps,
    )
    .probe("go-live-fps")
    .disabled(disabled)
    .on_change(|v, _, cx| {
        let v = *v;
        actions::voice::update_stream_settings(|st| st.fps = v, cx)
    });

    let fps_note = may_not_keep_up.then(|| hint_text(FPS_NOTE, cx));

    let slider_val = if s.auto_bitrate {
        (eff_kbps as f32).clamp(BITRATE_MIN, BITRATE_MAX)
    } else {
        (s.video_bitrate_kbps as f32).clamp(BITRATE_MIN, BITRATE_MAX)
    };
    let bitrate = Slider::new("go-live-bitrate", slider_val, BITRATE_MIN, BITRATE_MAX)
        .step(500.)
        .fill()
        .disabled(disabled)
        .on_change(|v, _, cx| {
            let v = *v as u32;
            actions::voice::update_stream_settings(
                |st| {
                    st.auto_bitrate = false;
                    st.quality = StreamQuality::Custom;
                    st.video_bitrate_kbps = v;
                },
                cx,
            )
        });
    let bitrate_hint = hint_text(
        if s.auto_bitrate {
            if s.resolution == StreamResolution::Source {
                "Picks the optimal cap for your source and codec, adapting down on congestion."
            } else {
                "Caps at the optimal bitrate for your settings and adapts down on congestion."
            }
        } else {
            "Fixed bitrate — automatic congestion adjustment is off."
        },
        cx,
    );

    let codec_selected = if s.chroma_444 { VideoCodec::H265 } else { s.enforced_codec };
    let codec = SegmentedControl::new("go-live-codec", codec_segments, codec_selected)
        .disabled(disabled || s.chroma_444)
        .on_change(|v, _, cx| {
            let v = *v;
            actions::voice::update_stream_settings(|st| st.enforced_codec = v, cx)
        });

    let chroma_444_row = div()
        .rounded(theme.radius_md)
        .border_1()
        .border_color(theme.color_border_divider)
        .bg(theme.color_bg_light)
        .when(!supports_444, |this| this.opacity(0.6))
        .child(compact_option_row(
            IconName::SettingsText,
            if s.chroma_444 { theme.color_accent } else { theme.color_text_secondary },
            "Full color (4:4:4)",
            Switch::new("go-live-chroma-444", s.chroma_444)
                .disabled(disabled || !supports_444)
                .on_toggle(|on, _, cx| {
                    let on = *on;
                    actions::voice::update_stream_settings(|st| st.chroma_444 = on, cx);
                })
                .into_any_element(),
            Some(
                div()
                    .pt_1()
                    .child(
                        Label::new(if supports_444 {
                            "Unsubsampled 4:4:4 chroma (HEVC) for crisp colored text, code, and art."
                        } else {
                            "Requires hardware HEVC 4:4:4 encoding (NVIDIA or Intel Xe/Arc GPU)."
                        })
                        .size(11.5)
                        .line_height(16.0)
                        .color(theme.color_text_muted),
                    )
                    .into_any_element(),
            ),
            cx,
        ));

    let codec_hint: AnyElement = if s.chroma_444 {
        hint_text("Full color (4:4:4) streams in HEVC Range Extensions.", cx)
    } else if forced {
        div()
            .flex()
            .items_start()
            .gap_1p5()
            .child(div().mt_0p5().child(Icon::new(IconName::SettingsAlert).size(px(13.)).color(theme.color_warning)))
            .child(
                Label::new(SharedString::from(format!(
                    "Viewers who can't play {} won't be able to watch.",
                    codec_label(s.enforced_codec)
                )))
                .size(12.)
                .line_height(18.0)
                .color(theme.color_warning),
            )
            .into_any_element()
    } else {
        hint_text("Auto streams in a codec every viewer can play.", cx)
    };
    let encoder_hint = planned.map(|label| hint_text(format!("Encoder: {label}"), cx));

    let sound_bitrate = show_sound_bitrate.then(|| {
        field(
            "Sound bitrate",
            None,
            None,
            SegmentedControl::new(
                "go-live-sound-bitrate",
                vec![Segment::new(128u32, "128 kbps"), Segment::new(192u32, "192 kbps")],
                s.audio_bitrate_kbps,
            )
            .disabled(disabled)
            .on_change(|v, _, cx| {
                let v = *v;
                actions::voice::update_stream_settings(|st| st.audio_bitrate_kbps = v, cx)
            }),
            cx,
        )
    });

    let theme = cx.theme();
    let auto_on = s.auto_bitrate;
    let seed_manual = ((eff_kbps + 250) / 500 * 500).clamp(BITRATE_MIN as u32, BITRATE_MAX as u32);
    let hover_bg = if auto_on { theme.color_accent_hover } else { theme.color_surface_hover };
    let auto_pill = div()
        .id("go-live-auto-bitrate")
        .flex()
        .flex_none()
        .items_center()
        .rounded_full()
        .border_1()
        .px_2()
        .py(px(1.5))
        .map(|this| {
            if auto_on {
                this.border_color(theme.color_accent).bg(theme.color_accent)
            } else {
                this.border_color(theme.color_border).bg(theme.color_bg_lighter)
            }
        })
        .when(!disabled, |this| {
            this.cursor_pointer()
                .hover(move |st| st.bg(hover_bg))
                .on_click(move |_: &ClickEvent, _, cx| {
                    actions::voice::update_stream_settings(
                        move |st| {
                            if auto_on {
                                st.auto_bitrate = false;
                                st.video_bitrate_kbps = seed_manual;
                            } else {
                                st.auto_bitrate = true;
                            }
                        },
                        cx,
                    )
                })
        })
        .child(
            Label::new("Auto")
                .size(11.)
                .weight(600.)
                .color(if auto_on { theme.color_on_accent } else { theme.color_text_muted }),
        );
    let readout = if auto_on {
        format!("up to {}", format_bitrate(eff_kbps))
    } else {
        format_bitrate(s.video_bitrate_kbps)
    };
    let aside = div()
        .flex()
        .items_center()
        .gap_2()
        .child(
            Label::new(SharedString::from(readout))
                .font(FontRole::Meta)
                .size(12.)
                .weight(600.)
                .color(theme.color_text_secondary),
        )
        .child(auto_pill)
        .into_any_element();
    let border = theme.color_border_divider;

    let reveal = |start: f32, end: f32, child: AnyElement| {
        let p = stagger(adv_t, start, end);
        div().relative().left(px(-10. * (1. - p))).opacity(p).child(child)
    };

    let adv_content = div()
        .flex_none()
        .relative()
        .child(record_height(content_h))
        .flex()
        .flex_col()
        .gap_3p5()
        .p_4()
        .when(disabled, |this| this.opacity(0.6))
        .child(reveal(0.06, 0.72, field("Resolution", None, None, resolution, cx).into_any_element()))
        .child(reveal(0.12, 0.78, field("Frame rate (fps)", None, fps_note, fps, cx).into_any_element()))
        .child(reveal(
            0.18,
            0.84,
            field(
                "Video bitrate",
                Some(aside),
                Some(bitrate_hint),
                div().my_1().when(auto_on, |this| this.opacity(0.6)).child(bitrate),
                cx,
            )
            .into_any_element(),
        ))
        .child(reveal(0.22, 0.88, chroma_444_row.into_any_element()))
        .child(reveal(
            0.26,
            0.92,
            field(
                "Codec",
                None,
                Some(div().flex().flex_col().gap_1().child(codec_hint).children(encoder_hint).into_any_element()),
                codec,
                cx,
            )
            .into_any_element(),
        ))
        .children(sound_bitrate.map(|el| reveal(0.32, 0.98, el.into_any_element())));

    let inner = div()
        .id("go-live-advanced-panel")
        .relative()
        .when(probe_active, |this| this.children(decibell_shell::probes::probe("go-live-advanced-panel")))
        .flex()
        .flex_1()
        .min_h_0()
        .w(px(pane_w))
        .flex_col()
        .overflow_y_scroll()
        .child(adv_content);

    div()
        .flex()
        .flex_none()
        .flex_col()
        .w(px(pane_w * adv_t))
        .min_h_0()
        .overflow_hidden()
        .border_l_1()
        .border_color(border.opacity(adv_t))
        .child(inner)
        .into_any_element()
}

// ── the stream-audio app picker ─────────────────────────────────────────────────────────

/// Fixed row & empty-state heights for the stream-audio app picker so the accordion height is
/// exact from frame 0 with zero end-of-transition snap in both the user-panel popover and Go Live.
const APP_ROW_H: f32 = 32.;
const EMPTY_ROW_H: f32 = 44.;
/// 2 px border (`border_1`) + 8 px vertical padding (`p_1`).
const LIST_CHROME_H: f32 = 10.;

fn audio_apps_inner_height(dense: bool, row_count: usize) -> f32 {
    let max_list_h = if dense { 180. } else { 200. };
    if row_count == 0 {
        LIST_CHROME_H + EMPTY_ROW_H
    } else {
        (LIST_CHROME_H + row_count as f32 * APP_ROW_H + row_count.saturating_sub(1) as f32).min(max_list_h)
    }
}

fn audio_apps_list_height(dense: bool, row_count: usize) -> f32 {
    let gap_top = if dense { 8. } else { 10. };
    gap_top + audio_apps_inner_height(dense, row_count)
}

/// `StreamAudioAppPicker`: `All apps` / `Only these` mode and, in `Only these`, the running apps
/// with checkboxes, the 3-bar active audio indicator, and smooth accordion + staggered row motion.
pub fn audio_app_picker(dense: bool, window: &mut Window, cx: &mut App) -> AnyElement {
    audio_app_picker_inner(dense, 1., true, "popover", None, window, cx)
}

#[allow(clippy::too_many_arguments)]
fn audio_app_picker_inner(
    dense: bool,
    parent_t: f32,
    interactive: bool,
    key: &str,
    list_h: Option<Rc<Cell<f32>>>,
    window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    let model = Model::global(cx);
    let apps = model.live.voice.stream_audio_apps.read(cx);
    if !apps.supported {
        return div().into_any_element();
    }
    let s = StreamSettings::of(model.settings.read(cx).get());
    let own = model.live.voice.own_stream.read(cx);
    let all_mode = s.audio_mode == StreamAudioMode::All;
    let ticked: Vec<String> = own.effective_audio_apps(&s.audio_apps);
    let listed: Vec<String> = apps.apps.iter().map(|a| a.id.to_string()).collect();
    let app_items = apps.apps.clone();

    let list_t = motion::transition_flag(
        window,
        cx,
        SharedString::from(format!("stream-audio-list-{key}")),
        !all_mode,
        APPS_REVEAL,
    );
    let not_running: Vec<String> = if all_mode && list_t <= 0.001 {
        Vec::new()
    } else {
        s.audio_apps.iter().filter(|id| !listed.contains(id)).cloned().collect()
    };
    let row_count = app_items.len() + not_running.len();
    let gap_top = if dense { 8. } else { 10. };
    let inner_h = audio_apps_inner_height(dense, row_count);
    let target_h = if all_mode { 0. } else { gap_top + inner_h };
    let cur_h = motion::transition(
        window,
        cx,
        SharedString::from(format!("stream-audio-list-h-{key}")),
        target_h,
        APPS_REVEAL,
    );

    let theme = cx.theme();
    let mode = SegmentedControl::new(
        "stream-audio-mode",
        vec![
            Segment::new(StreamAudioMode::All, "All apps"),
            Segment::new(StreamAudioMode::Selected, "Only these"),
        ],
        s.audio_mode,
    )
    .disabled(!interactive)
    .probe("stream-audio-mode")
    .on_change(|m, _, cx| actions::voice::set_stream_audio_mode(*m, cx));

    let list_active = interactive && !all_mode;
    let row_reveal = (parent_t * list_t).clamp(0., 1.);
    let row = |index: usize, id: SharedString, name: SharedString, checked: bool, active: bool, owns_window: bool, gone: bool| {
        let app_id = id.clone();
        let probe = list_active.then(|| decibell_shell::probes::probe(format!("stream-audio-{}:{id}", if gone { "gone" } else { "app" }))).flatten();
        let slot = index.min(6) as f32;
        let p = stagger(row_reveal, 0.05 * slot, (0.58 + 0.06 * slot).min(1.0));
        div()
            .id(SharedString::from(format!("app-{id}")))
            .relative()
            .top(px(-6. * (1. - p)))
            .opacity(p)
            .children(probe)
            .flex()
            .flex_none()
            .h(px(APP_ROW_H))
            .items_center()
            .gap_2p5()
            .rounded(theme.radius_sm)
            .px_2()
            .when(list_active, |this| {
                this.hover(|st| st.bg(theme.color_surface_hover))
                    .cursor_pointer()
                    .on_click(move |_: &ClickEvent, _, cx| actions::voice::toggle_stream_audio_app(&app_id, cx))
            })
            .child(
                div()
                    .flex()
                    .flex_none()
                    .size_4()
                    .items_center()
                    .justify_center()
                    .rounded(theme.radius_sm)
                    .border_1()
                    .map(|this| {
                        if checked {
                            this.border_color(theme.color_accent).bg(theme.color_accent)
                        } else {
                            this.border_color(theme.color_text_muted.opacity(0.5)).bg(theme.color_bg_lighter)
                        }
                    })
                    .when(checked, |this| {
                        this.child(Icon::new(IconName::SettingsCheck).size(px(11.)).stroke_width(3.5).color(theme.color_on_accent))
                    }),
            )
            .child(
                div().flex_1().min_w_0().child(
                    Label::new(name)
                        .size(13.)
                        .color(if gone { theme.color_text_muted } else { theme.color_text_primary })
                        .truncate(),
                ),
            )
            .when(owns_window, |this| {
                this.child(
                    div()
                        .flex_none()
                        .rounded(theme.radius_sm)
                        .bg(theme.color_accent_mid)
                        .px_1p5()
                        .py_0p5()
                        .child(Label::new("this window").size(11.).weight(600.).color(theme.color_accent_bright)),
                )
            })
            .map(|this| {
                if gone {
                    this.child(Label::new("not running").size(11.).color(theme.color_text_muted))
                } else {
                    // Three-bar audio activity indicator when the app is actively outputting audio.
                    this.child(div().flex().flex_none().h_3().w(px(14.)).items_end().justify_center().gap_0p5().when(active, |this| {
                        this.children([0.55f32, 1., 0.7].map(|h| div().w_0p5().h(px(12. * h)).rounded_full().bg(theme.color_success)))
                    }))
                }
            })
            .into_any_element()
    };

    let list = (!all_mode || cur_h > 0.5 || list_t > 0.001).then(|| {
        let mut rows: Vec<AnyElement> = app_items
            .iter()
            .enumerate()
            .map(|(i, a)| row(i, a.id.clone(), a.name.clone(), ticked.iter().any(|t| *t == *a.id), a.active, a.owns_window_source, false))
            .collect();
        let base_idx = rows.len();
        rows.extend(
            not_running
                .iter()
                .enumerate()
                .map(|(i, id)| row(base_idx + i, id.clone().into(), id.clone().into(), true, false, false, true)),
        );
        let empty = rows.is_empty();
        let list_box = div()
            .id("stream-audio-apps")
            .flex()
            .flex_col()
            .gap(px(1.))
            .h(px(inner_h))
            .overflow_y_scroll()
            .rounded(theme.radius_md)
            .border_1()
            .border_color(theme.color_border_divider)
            .bg(theme.color_bg_mid)
            .p_1()
            .when(empty, |this| {
                this.child(
                    div()
                        .h(px(EMPTY_ROW_H))
                        .px_2()
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(Label::new("No apps playing sound").size(12.).color(theme.color_text_muted)),
                )
            })
            .children(rows);

        let list_fade = stagger(list_t, 0.08, 0.95);

        let wrapped = div()
            .flex_none()
            .relative()
            .when_some(list_h, |this, slot| this.child(record_height(slot)))
            .pt(px(gap_top))
            .child(
                div()
                    .relative()
                    .top(px(-6. * (1. - list_fade)))
                    .opacity(list_fade)
                    .child(list_box)
                    .when(list_active, |this| this.children(decibell_shell::probes::probe("stream-audio-apps"))),
            );

        div()
            .flex()
            .flex_col()
            .h(px(cur_h.max(0.)))
            .overflow_hidden()
            .child(wrapped)
            .into_any_element()
    });

    div()
        .flex()
        .flex_col()
        .child(mode)
        .children(list)
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_software_only_machine_gets_the_encodable_preset_with_the_most_pixels() {
        let mut e = Encoders::default();
        e.loaded = true;
        e.caps = vec![crate::codecs::EncoderCap {
            codec: decibell_model::live::voice::VideoCodec::Av1,
            hardware: false,
            backend: "software".into(),
            label: "Software (SVT-AV1)".into(),
            max_width: 3840,
            max_height: 2160,
            max_fps: 60,
            max_pixel_rate: 1920 * 1080 * 30,
            chroma_444: false,
            chroma_444_label: None,
        }];
        assert!(!e.can_encode(StreamResolution::P1080, 60), "Smooth is past the ceiling");
        let best = best_encodable_preset(|p| e.can_encode_preset(p)).map(|p| p.id);
        assert_eq!(best, Some("saver"), "Data saver (720p30) is the only preset encodable in software");
        assert!(best_encodable_preset(|_| false).is_none());
        assert_eq!(best_encodable_preset(|_| true).map(|p| p.id), Some("smooth"));
    }
}
